-- One row per txid whose last delta is an add. Only the trigger below writes it.
CREATE TABLE live_mempool_txids (
    txid TEXT PRIMARY KEY
);

CREATE FUNCTION live_mempool_txids_sync() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- One statement can carry several deltas of a txid; only the last one counts.
    WITH last_deltas AS (
        SELECT DISTINCT ON (txid) txid, reason
          FROM new_deltas
         ORDER BY txid, id DESC
    ), removed AS (
        DELETE FROM live_mempool_txids l
         USING last_deltas d
         WHERE l.txid = d.txid
           AND d.reason <> 'add_mempool'
    )
    INSERT INTO live_mempool_txids (txid)
    SELECT txid FROM last_deltas WHERE reason = 'add_mempool'
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END
$$;

CREATE TRIGGER live_mempool_txids_insert AFTER INSERT ON mempool_deltas
    REFERENCING NEW TABLE AS new_deltas
    FOR EACH STATEMENT EXECUTE FUNCTION live_mempool_txids_sync();

-- Core expires a tx after 14 days by default, so 15 days of deltas hold the live set.
INSERT INTO live_mempool_txids (txid)
SELECT txid
  FROM (
        SELECT DISTINCT ON (txid) txid, reason
          FROM mempool_deltas
         WHERE created_at >= now() - INTERVAL '15 days'
         ORDER BY txid, id DESC
       ) last_deltas
 WHERE reason = 'add_mempool';

CREATE FUNCTION tx_is_incomplete(fee BIGINT, input_txids TEXT[], weight BIGINT) RETURNS boolean
    LANGUAGE sql IMMUTABLE
    RETURN fee IS NULL OR input_txids IS NULL OR weight = 0;

-- Txids whose stored row is incomplete. Only the triggers below write it.
CREATE TABLE incomplete_txids (
    txid TEXT PRIMARY KEY
);

CREATE FUNCTION incomplete_txids_sync() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF tx_is_incomplete(NEW.fee, NEW.input_txids, NEW.weight) THEN
        INSERT INTO incomplete_txids (txid) VALUES (NEW.txid) ON CONFLICT DO NOTHING;
    ELSE
        DELETE FROM incomplete_txids WHERE txid = NEW.txid;
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER incomplete_txids_insert AFTER INSERT ON transactions
    FOR EACH ROW
    WHEN (tx_is_incomplete(NEW.fee, NEW.input_txids, NEW.weight))
    EXECUTE FUNCTION incomplete_txids_sync();
CREATE TRIGGER incomplete_txids_update AFTER UPDATE OF fee, input_txids, weight ON transactions
    FOR EACH ROW
    WHEN (
        tx_is_incomplete(OLD.fee, OLD.input_txids, OLD.weight)
        <> tx_is_incomplete(NEW.fee, NEW.input_txids, NEW.weight)
    )
    EXECUTE FUNCTION incomplete_txids_sync();

-- Without statistics the planner may scan all of `transactions` for the fill below.
ANALYZE live_mempool_txids;

-- Only live txs, to avoid reading all of `transactions`. A row incomplete here but
-- not live stays unlisted even if its tx comes back.
INSERT INTO incomplete_txids (txid)
SELECT t.txid
  FROM live_mempool_txids l
  JOIN transactions t USING (txid)
 WHERE tx_is_incomplete(t.fee, t.input_txids, t.weight);
