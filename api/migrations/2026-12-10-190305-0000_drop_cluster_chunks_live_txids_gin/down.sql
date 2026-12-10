CREATE INDEX cluster_chunks_live_txids_idx ON cluster_chunks USING GIN (txids)
    WHERE live;
