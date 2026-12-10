-- One row per txid of a live chunk. Only the trigger below writes it.
CREATE TABLE live_chunk_txids (
    txid       TEXT     NOT NULL,
    cluster_id BIGINT   NOT NULL,
    version    INT      NOT NULL,
    position   SMALLINT NOT NULL,
    PRIMARY KEY (cluster_id, version, position, txid)
);
CREATE INDEX live_chunk_txids_txid_idx ON live_chunk_txids (txid);

CREATE FUNCTION live_chunk_txids_sync() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'TRUNCATE' THEN
        TRUNCATE live_chunk_txids;
        RETURN NULL;
    END IF;
    IF TG_OP IN ('UPDATE', 'DELETE') THEN
        DELETE FROM live_chunk_txids l
         USING old_chunks o
         WHERE o.live
           AND l.cluster_id = o.cluster_id
           AND l.version = o.version
           AND l.position = o.position;
    END IF;
    IF TG_OP IN ('INSERT', 'UPDATE') THEN
        INSERT INTO live_chunk_txids (txid, cluster_id, version, position)
        SELECT m.txid, n.cluster_id, n.version, n.position
          FROM new_chunks n
         CROSS JOIN LATERAL unnest(n.txids) AS m(txid)
         WHERE n.live;
    END IF;
    RETURN NULL;
END
$$;

CREATE TRIGGER live_chunk_txids_insert AFTER INSERT ON cluster_chunks
    REFERENCING NEW TABLE AS new_chunks
    FOR EACH STATEMENT EXECUTE FUNCTION live_chunk_txids_sync();
CREATE TRIGGER live_chunk_txids_update AFTER UPDATE ON cluster_chunks
    REFERENCING OLD TABLE AS old_chunks NEW TABLE AS new_chunks
    FOR EACH STATEMENT EXECUTE FUNCTION live_chunk_txids_sync();
CREATE TRIGGER live_chunk_txids_delete AFTER DELETE ON cluster_chunks
    REFERENCING OLD TABLE AS old_chunks
    FOR EACH STATEMENT EXECUTE FUNCTION live_chunk_txids_sync();
CREATE TRIGGER live_chunk_txids_truncate AFTER TRUNCATE ON cluster_chunks
    FOR EACH STATEMENT EXECUTE FUNCTION live_chunk_txids_sync();

INSERT INTO live_chunk_txids (txid, cluster_id, version, position)
SELECT m.txid, c.cluster_id, c.version, c.position
  FROM cluster_chunks c
 CROSS JOIN LATERAL unnest(c.txids) AS m(txid)
 WHERE c.live;
