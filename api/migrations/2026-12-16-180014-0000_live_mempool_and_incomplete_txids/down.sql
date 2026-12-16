DROP TRIGGER incomplete_txids_update ON transactions;
DROP TRIGGER incomplete_txids_insert ON transactions;
DROP FUNCTION incomplete_txids_sync();
DROP TABLE incomplete_txids;
DROP FUNCTION tx_is_incomplete(BIGINT, TEXT[], BIGINT);

DROP TRIGGER live_mempool_txids_insert ON mempool_deltas;
DROP FUNCTION live_mempool_txids_sync();
DROP TABLE live_mempool_txids;
