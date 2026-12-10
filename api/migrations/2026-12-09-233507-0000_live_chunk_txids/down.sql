DROP TRIGGER live_chunk_txids_truncate ON cluster_chunks;
DROP TRIGGER live_chunk_txids_delete ON cluster_chunks;
DROP TRIGGER live_chunk_txids_update ON cluster_chunks;
DROP TRIGGER live_chunk_txids_insert ON cluster_chunks;
DROP FUNCTION live_chunk_txids_sync();
DROP TABLE live_chunk_txids;
