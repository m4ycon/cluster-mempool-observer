use super::RepoResult;
use crate::db::instrument::query;
use crate::db::models::{
    ChunkFeeWeightRow, Cluster, ClusterChunkRow, ClusterRow, ClusterSeenRow, ClusterStatus,
};
use crate::db::pool::DbPool;
use crate::db::schema::{cluster_chunks, clusters, live_chunk_txids};
use diesel::prelude::*;
use diesel::sql_types::{Array, BigInt, Timestamptz};
use diesel_async::{AsyncPgConnection, RunQueryDsl};
use futures::{Stream, StreamExt, stream};
use shared::models::ClusterChunk;
use shared::snapshot::ActiveCluster;
use std::collections::BTreeMap;
use time::OffsetDateTime;

const REPO_LABEL: &str = "cluster";

const ACTIVE_AT_CLUSTERS_BATCH_SIZE: usize = 500;

#[derive(Clone)]
pub struct ClusterRepository {
    pool: DbPool,
}

impl ClusterRepository {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// The cluster whose current version holds `txid`: the active one, else the
    /// one that closed last. Closed clusters keep their last version, so several
    /// can match.
    pub async fn find_by_txid(&self, txid: &str) -> RepoResult<Option<Cluster>> {
        query(&self.pool, REPO_LABEL, "find_by_txid", async |conn| {
            let id: Option<i64> = clusters::table
                .inner_join(
                    cluster_chunks::table.on(cluster_chunks::cluster_id
                        .eq(clusters::id)
                        .and(cluster_chunks::version.eq(clusters::version))),
                )
                .filter(cluster_chunks::txids.contains(vec![txid]))
                .select(clusters::id)
                .order((
                    cluster_chunks::live.desc(),
                    clusters::closed_at.desc().nulls_last(),
                    clusters::id.desc(),
                ))
                .first(conn)
                .await
                .optional()?;
            let Some(id) = id else {
                return Ok(None);
            };
            Ok(load_clusters(conn, ClusterFilter::Ids(&[id])).await?.pop())
        })
        .await
    }

    pub async fn find_by_ids(&self, ids: &[i64]) -> RepoResult<Vec<Cluster>> {
        query(&self.pool, REPO_LABEL, "find_by_ids", async |conn| {
            load_clusters(conn, ClusterFilter::Ids(ids)).await
        })
        .await
    }

    /// The active clusters that hold any of `txids`, in id order.
    pub async fn find_active_by_txids(&self, txids: &[String]) -> RepoResult<Vec<Cluster>> {
        if txids.is_empty() {
            return Ok(Vec::new());
        }
        query(
            &self.pool,
            REPO_LABEL,
            "find_active_by_txids",
            async |conn| load_clusters(conn, ClusterFilter::Holding(txids)).await,
        )
        .await
    }

    pub async fn find_active(&self) -> RepoResult<Vec<Cluster>> {
        query(&self.pool, REPO_LABEL, "find_active", async |conn| {
            load_clusters(conn, ClusterFilter::Active).await
        })
        .await
    }

    pub async fn count(&self) -> RepoResult<i64> {
        query(&self.pool, REPO_LABEL, "count", async |conn| {
            clusters::table.count().get_result(conn).await
        })
        .await
    }

    pub async fn find_active_ids_by_txids(&self, txids: &[String]) -> RepoResult<Vec<i64>> {
        if txids.is_empty() {
            return Ok(Vec::new());
        }
        query(
            &self.pool,
            REPO_LABEL,
            "find_active_ids_by_txids",
            async |conn| {
                live_chunk_txids::table
                    .filter(live_chunk_txids::txid.eq_any(txids))
                    .select(live_chunk_txids::cluster_id)
                    .distinct()
                    .load(conn)
                    .await
            },
        )
        .await
    }

    /// The chunks each cluster held at `at`: clusters seen by then and not yet
    /// closed, each at the newest version written by then.
    pub async fn find_active_chunks_at(
        &self,
        at: OffsetDateTime,
    ) -> RepoResult<Vec<ChunkFeeWeightRow>> {
        query(
            &self.pool,
            REPO_LABEL,
            "find_active_chunks_at",
            async |conn| {
                diesel::sql_query(
                    "WITH active AS ( \
                         SELECT c.id FROM clusters c \
                          WHERE c.first_seen_at <= $1 \
                            AND (c.closed_at IS NULL OR c.closed_at > $1) \
                     ), \
                     versions AS ( \
                         SELECT a.id, \
                                (SELECT max(ch.version) FROM cluster_chunks ch \
                                  WHERE ch.cluster_id = a.id AND ch.created_at <= $1) AS version \
                           FROM active a \
                     ) \
                     SELECT ch.fee, ch.weight \
                       FROM versions v \
                       JOIN cluster_chunks ch \
                         ON ch.cluster_id = v.id AND ch.version = v.version",
                )
                .bind::<Timestamptz, _>(at)
                .load(conn)
                .await
            },
        )
        .await
    }

    /// Every cluster active at `at` (seen by then and not yet closed), each
    /// at the newest version written by then: how many there are, then the
    /// clusters in batches, each queried only when the stream is polled for it.
    pub async fn find_active_at(
        &self,
        at: OffsetDateTime,
    ) -> RepoResult<(
        usize,
        impl Stream<Item = RepoResult<Vec<ActiveCluster>>> + use<>,
    )> {
        let mut seen: Vec<ClusterSeenRow> =
            query(&self.pool, REPO_LABEL, "find_active_at", async |conn| {
                // Index-only on clusters_closed_at_idx: read no column it lacks.
                diesel::sql_query(
                    "SELECT id, first_seen_at FROM clusters \
                      WHERE closed_at > $1 AND first_seen_at <= $1 \
                     UNION ALL \
                     SELECT id, first_seen_at FROM clusters \
                      WHERE closed_at IS NULL AND first_seen_at <= $1",
                )
                .bind::<Timestamptz, _>(at)
                .load(conn)
                .await
            })
            .await?;
        // Clusters created together have their chunks close on disk.
        seen.sort_unstable_by_key(|row| row.id);

        let total = seen.len();
        let pool = self.pool.clone();
        let batches = stream::iter(seen).chunks(ACTIVE_AT_CLUSTERS_BATCH_SIZE);
        let clusters = batches.then(move |batch| {
            let pool = pool.clone();
            async move {
                query(
                    &pool,
                    REPO_LABEL,
                    "find_active_at_batch",
                    async move |conn| load_chunks_at(conn, at, batch).await,
                )
                .await
            }
        });
        Ok((total, clusters))
    }

    /// Cluster `id` as `find_active_at` would return it, or `None` when it was
    /// not active at `at`.
    pub async fn find_active_by_id_at(
        &self,
        id: i64,
        at: OffsetDateTime,
    ) -> RepoResult<Option<ActiveCluster>> {
        query(
            &self.pool,
            REPO_LABEL,
            "find_active_by_id_at",
            async |conn| {
                let seen: Vec<ClusterSeenRow> = diesel::sql_query(
                    "SELECT id, first_seen_at FROM clusters \
                    WHERE id = $2 AND first_seen_at <= $1 \
                      AND (closed_at IS NULL OR closed_at > $1)",
                )
                .bind::<Timestamptz, _>(at)
                .bind::<BigInt, _>(id)
                .load(conn)
                .await?;
                Ok(load_chunks_at(conn, at, seen).await?.pop())
            },
        )
        .await
    }
}

/// Each cluster in `seen` at the newest version written by `at`.
async fn load_chunks_at(
    conn: &mut AsyncPgConnection,
    at: OffsetDateTime,
    seen: Vec<ClusterSeenRow>,
) -> QueryResult<Vec<ActiveCluster>> {
    let ids: Vec<i64> = seen.iter().map(|row| row.id).collect();
    let chunks: Vec<ClusterChunkRow> = diesel::sql_query(
        "SELECT ch.* \
           FROM unnest($2) AS a(id) \
          CROSS JOIN LATERAL ( \
                SELECT max(v.version) AS version FROM cluster_chunks v \
                 WHERE v.cluster_id = a.id AND v.created_at <= $1) ver \
           JOIN cluster_chunks ch \
             ON ch.cluster_id = a.id AND ch.version = ver.version \
          ORDER BY ch.cluster_id, ch.position",
    )
    .bind::<Timestamptz, _>(at)
    .bind::<Array<BigInt>, _>(&ids)
    .load(conn)
    .await?;
    Ok(assemble_at_version(seen, chunks))
}

/// Pairs each cluster with its chunks (ordered by cluster, then position).
fn assemble_at_version(
    seen: Vec<ClusterSeenRow>,
    chunks: Vec<ClusterChunkRow>,
) -> Vec<ActiveCluster> {
    let mut by_id: BTreeMap<i64, Vec<ClusterChunk>> = BTreeMap::new();
    for chunk in chunks {
        by_id
            .entry(chunk.cluster_id)
            .or_default()
            .push(chunk.into());
    }
    seen.into_iter()
        .filter_map(|row| {
            let chunks = by_id.remove(&row.id)?;
            Some(ActiveCluster::at_version(row.id, row.first_seen_at, chunks))
        })
        .collect()
}

pub(super) enum ClusterFilter<'a> {
    Ids(&'a [i64]),
    Holding(&'a [String]),
    Active,
}

/// Loads clusters with the chunks of their current version, in one statement so
/// the row and its chunks come from the same snapshot.
pub(super) async fn load_clusters(
    conn: &mut AsyncPgConnection,
    filter: ClusterFilter<'_>,
) -> QueryResult<Vec<Cluster>> {
    let mut statement = clusters::table
        .left_join(
            cluster_chunks::table.on(cluster_chunks::cluster_id
                .eq(clusters::id)
                .and(cluster_chunks::version.eq(clusters::version))),
        )
        .select((
            ClusterRow::as_select(),
            Option::<ClusterChunkRow>::as_select(),
        ))
        .order((clusters::id.asc(), cluster_chunks::position.asc()))
        .into_boxed();
    statement = match filter {
        ClusterFilter::Ids(ids) => statement.filter(clusters::id.eq_any(ids)),
        ClusterFilter::Holding(txids) => statement.filter(
            clusters::id.eq_any(
                live_chunk_txids::table
                    .filter(live_chunk_txids::txid.eq_any(txids))
                    .select(live_chunk_txids::cluster_id),
            ),
        ),
        ClusterFilter::Active => statement.filter(clusters::status.eq(ClusterStatus::Active)),
    };
    let rows: Vec<(ClusterRow, Option<ClusterChunkRow>)> = statement.load(conn).await?;

    let mut out: Vec<Cluster> = Vec::new();
    for (row, chunk) in rows {
        if out.last().is_none_or(|last| last.id != row.id) {
            out.push(Cluster::from_row(row, Vec::new()));
        }
        if let (Some(chunk), Some(last)) = (chunk, out.last_mut()) {
            last.version_created_at = last.version_created_at.max(Some(chunk.created_at));
            last.chunks.push(chunk.into());
        }
    }
    Ok(out)
}
