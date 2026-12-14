DROP INDEX clusters_closed_at_idx;
CREATE INDEX clusters_closed_at_idx ON clusters (closed_at) INCLUDE (first_seen_at, id);
