use super::cluster::{ClusterFilter, load_clusters};
use super::{MEMPOOL_DELTA_INSERT_CHUNK_SIZE, RepoResult, TRANSACTION_INSERT_CHUNK_SIZE};
use crate::db::instrument::query;
use crate::db::models::{
    Cluster, ClusterRow, ClusterStatus, NewCluster, NewClusterChunk, NewClusterRow, NewTransaction,
};
use crate::db::pool::DbPool;
use crate::db::schema::{cluster_chunks, clusters, sql_types, transactions};
use diesel::prelude::*;
use diesel::sql_types::{Array, BigInt, Integer, Nullable, Text, Timestamptz};
use diesel::upsert::excluded;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use shared::models::ClusterChunk;
use std::collections::{BTreeMap, HashMap, HashSet};
use time::OffsetDateTime;

/// `(cluster id, closed_at)`.
pub type ClusterClosedAt = (i64, OffsetDateTime);

pub struct ClusterVersionUpdate<'a> {
    pub cluster_id: i64,
    pub chunks: &'a [ClusterChunk],
    pub created_at: OffsetDateTime,
}

/// Gives a stored cluster new chunks, as its next version.
pub struct ClusterReplacement<'a> {
    pub current: &'a Cluster,
    pub chunks: &'a [ClusterChunk],
    pub created_at: OffsetDateTime,
}

/// Ends a stored cluster, as merged or evicted.
pub struct ClusterClosure<'a> {
    pub current: &'a Cluster,
    pub status: ClusterStatus,
    pub closed_at: OffsetDateTime,
}

/// Cluster writes that land together, or not at all. No tx may join two of
/// them, and no cluster may be in two of them.
///
/// `current` is the cluster as we last read it from the database. If one of
/// them has changed since, nothing is written.
pub struct ClusterWrites<'a> {
    pub new: &'a [NewCluster],
    pub replaced: &'a [ClusterReplacement<'a>],
    pub closed: &'a [ClusterClosure<'a>],
}

/// `(cluster id, status, closed_at)`.
type ClosingRow = (i64, ClusterStatus, OffsetDateTime);

const REPO_LABEL: &str = "cluster_membership";

/// Postgres caps a statement at 65535 bind params; `NewClusterChunk` has 8 columns.
const CLUSTER_CHUNK_INSERT_CHUNK_SIZE: usize = 8_000;

/// The two ways a cluster's active life can end without being mined.
#[derive(Clone, Copy)]
enum ClusterClosing {
    /// Every member of the cluster has left the mempool without being confirmed.
    Evicted,
    /// This cluster has been merged into another cluster.
    Merged,
}

impl From<ClusterClosing> for ClusterStatus {
    fn from(closing: ClusterClosing) -> Self {
        match closing {
            ClusterClosing::Evicted => ClusterStatus::Evicted,
            ClusterClosing::Merged => ClusterStatus::Merged,
        }
    }
}

#[derive(QueryableByName)]
struct AllocatedId {
    #[diesel(sql_type = BigInt)]
    id: i64,
}

#[derive(QueryableByName)]
struct LinkedTxid {
    #[diesel(sql_type = Text)]
    txid: String,
}

/// Where each tx whose membership changed belongs now, by txid. Kept aside and
/// written last, so the rows the backfill also writes stay locked briefly.
#[derive(Default)]
struct MemberLinks(BTreeMap<String, Option<i64>>);

impl MemberLinks {
    /// A tx that also joins another cluster in the same write stays joined.
    fn leave(&mut self, txid: &str) {
        self.0.entry(txid.to_string()).or_insert(None);
    }

    fn join(&mut self, txid: &str, cluster_id: i64) {
        self.0.insert(txid.to_string(), Some(cluster_id));
    }
}

#[derive(Clone)]
pub struct ClusterMembershipRepository {
    pool: DbPool,
}

impl ClusterMembershipRepository {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// Inserts a brand-new cluster as its version 1 and links its member txs.
    pub async fn insert_with_members(&self, new: &NewCluster) -> RepoResult<Cluster> {
        query(
            &self.pool,
            REPO_LABEL,
            "insert_with_members",
            async |conn| {
                conn.transaction::<_, diesel::result::Error, _>(async |conn| {
                    let mut links = MemberLinks::default();
                    let mut inserted =
                        Self::insert_in(conn, std::slice::from_ref(new), &mut links).await?;
                    Self::write_links(conn, links).await?;
                    Ok(inserted.remove(0))
                })
                .await
            },
        )
        .await
    }

    /// Inserts a batch of brand-new clusters and links their member txs, one
    /// database transaction per chunk instead of one per cluster.
    pub async fn insert_many_with_members(&self, new: &[NewCluster]) -> RepoResult<Vec<Cluster>> {
        if new.is_empty() {
            return Ok(Vec::new());
        }

        query(
            &self.pool,
            REPO_LABEL,
            "insert_many_with_members",
            async |conn| {
                let mut inserted: Vec<Cluster> = Vec::with_capacity(new.len());
                for batch in new.chunks(MEMPOOL_DELTA_INSERT_CHUNK_SIZE) {
                    let rows = conn
                        .transaction::<_, diesel::result::Error, _>(async |conn| {
                            let mut links = MemberLinks::default();
                            let rows = Self::insert_in(conn, batch, &mut links).await?;
                            Self::write_links(conn, links).await?;
                            Ok(rows)
                        })
                        .await?;
                    inserted.extend(rows);
                }
                Ok(inserted)
            },
        )
        .await
    }

    /// Closes clusters, gives others their next version and inserts new ones: all
    /// of them or none. Returns the replaced and the new ones, or `None` when
    /// nothing was written because a cluster changed since it was read.
    pub async fn write_many(&self, writes: &ClusterWrites<'_>) -> RepoResult<Option<Vec<Cluster>>> {
        let closed = writes.closed.iter().map(|closure| closure.current);
        let replaced = writes.replaced.iter().map(|replaced| replaced.current);
        let read_versions: BTreeMap<i64, i32> = closed
            .chain(replaced)
            .map(|cluster| (cluster.id, cluster.version))
            .collect();
        let read_ids: Vec<i64> = read_versions.keys().copied().collect();

        let closings: Vec<ClosingRow> = writes
            .closed
            .iter()
            .map(|closure| (closure.current.id, closure.status, closure.closed_at))
            .collect();
        let updates: Vec<ClusterVersionUpdate> = writes
            .replaced
            .iter()
            .map(|replaced| ClusterVersionUpdate {
                cluster_id: replaced.current.id,
                chunks: replaced.chunks,
                created_at: replaced.created_at,
            })
            .collect();

        query(&self.pool, REPO_LABEL, "write_many", async |conn| {
            conn.transaction::<_, diesel::result::Error, _>(async |conn| {
                if Self::lock_active(conn, &read_ids).await? != read_versions {
                    return Ok(None);
                }

                let mut links = MemberLinks::default();
                Self::close_in(conn, &closings, &mut links).await?;
                let mut written = Self::replace_chunks_in(conn, &updates, true, &mut links).await?;
                written.extend(Self::insert_in(conn, writes.new, &mut links).await?);
                Self::write_links(conn, links).await?;
                Ok(Some(written))
            })
            .await
        })
        .await
    }

    /// Locks the clusters among `ids` that are still active, and returns the
    /// version of each.
    async fn lock_active(
        conn: &mut AsyncPgConnection,
        ids: &[i64],
    ) -> Result<BTreeMap<i64, i32>, diesel::result::Error> {
        // id order, so two writers locking overlapping sets cannot deadlock
        let active = clusters::table
            .filter(clusters::id.eq_any(ids))
            .filter(clusters::status.eq(ClusterStatus::Active))
            .order(clusters::id.asc())
            .select((clusters::id, clusters::version))
            .for_update()
            .load(conn)
            .await?;
        Ok(active.into_iter().collect())
    }

    async fn insert_in(
        conn: &mut AsyncPgConnection,
        new: &[NewCluster],
        links: &mut MemberLinks,
    ) -> Result<Vec<Cluster>, diesel::result::Error> {
        if new.is_empty() {
            return Ok(Vec::new());
        }
        // ids up front, so each chunk row knows its cluster without relying on
        // the order RETURNING hands rows back in
        let ids: Vec<i64> = diesel::sql_query(
            "SELECT nextval('clusters_id_seq') AS id FROM generate_series(1, $1)",
        )
        .bind::<BigInt, _>(new.len() as i64)
        .load::<AllocatedId>(conn)
        .await?
        .into_iter()
        .map(|row| row.id)
        .collect();

        let cluster_rows: Vec<NewClusterRow> = ids
            .iter()
            .zip(new)
            .map(|(&id, cluster)| {
                let sums = totals(&cluster.chunks);
                NewClusterRow {
                    id,
                    total_weight: sums.weight,
                    total_fee: sums.fee,
                    first_seen_at: cluster.first_seen_at,
                }
            })
            .collect();
        let rows: Vec<ClusterRow> = diesel::insert_into(clusters::table)
            .values(&cluster_rows)
            .returning(ClusterRow::as_returning())
            .get_results(conn)
            .await?;

        let chunk_rows: Vec<NewClusterChunk> = ids
            .iter()
            .zip(new)
            .flat_map(|(&id, cluster)| {
                chunk_rows(id, 1, &cluster.chunks, true, cluster.first_seen_at)
            })
            .collect();
        Self::insert_chunks(conn, &chunk_rows).await?;

        for (&id, cluster) in ids.iter().zip(new) {
            for txid in cluster.chunks.iter().flat_map(|chunk| &chunk.txids) {
                links.join(txid, id);
            }
        }

        let mut new_by_id: HashMap<i64, &NewCluster> = ids.iter().copied().zip(new).collect();
        Ok(rows
            .into_iter()
            .map(|row| {
                let new = new_by_id
                    .remove(&row.id)
                    .expect("RETURNING hands back the ids allocated above");
                Cluster {
                    version_created_at: Some(new.first_seen_at),
                    ..Cluster::from_row(row, new.chunks.clone())
                }
            })
            .collect())
    }

    /// Records the cluster's chunks as a new version, detaches any tx still
    /// linked to the cluster that is no longer a member, and links the current
    /// members. A cluster that is no longer active, or whose chunks did not
    /// change, is returned as it is.
    pub async fn replace_chunks(&self, update: ClusterVersionUpdate<'_>) -> RepoResult<Cluster> {
        query(&self.pool, REPO_LABEL, "replace_chunks", async |conn| {
            conn.transaction::<_, diesel::result::Error, _>(async |conn| {
                Self::lock_active(conn, &[update.cluster_id]).await?;
                let mut links = MemberLinks::default();
                let cluster = Self::replace_chunks_in(conn, &[update], true, &mut links)
                    .await?
                    .pop()
                    .ok_or(diesel::result::Error::NotFound)?;
                Self::write_links(conn, links).await?;
                Ok(cluster)
            })
            .await
        })
        .await
    }

    /// [`Self::replace_chunks`] on clusters the caller locked. The caller also
    /// writes `links`.
    async fn replace_chunks_in(
        conn: &mut AsyncPgConnection,
        updates: &[ClusterVersionUpdate<'_>],
        live: bool,
        links: &mut MemberLinks,
    ) -> Result<Vec<Cluster>, diesel::result::Error> {
        if updates.is_empty() {
            return Ok(Vec::new());
        }
        let by_id: HashMap<i64, &ClusterVersionUpdate<'_>> = updates
            .iter()
            .map(|update| (update.cluster_id, update))
            .collect();
        let ids: Vec<i64> = by_id.keys().copied().collect();
        let mut current = load_clusters(conn, ClusterFilter::Ids(&ids)).await?;

        let mut changed: Vec<i64> = Vec::new();
        let mut versions: Vec<i32> = Vec::new();
        let mut weights: Vec<i64> = Vec::new();
        let mut fees: Vec<i64> = Vec::new();
        let mut rows: Vec<NewClusterChunk> = Vec::new();
        for cluster in &mut current {
            let &ClusterVersionUpdate {
                chunks, created_at, ..
            } = by_id[&cluster.id];
            if cluster.status != ClusterStatus::Active || cluster.chunks == chunks {
                continue;
            }

            let old = std::mem::replace(&mut cluster.chunks, chunks.to_vec());
            let before: HashSet<&String> = old.iter().flat_map(|chunk| &chunk.txids).collect();
            let after: HashSet<&String> = cluster.txids().collect();
            for txid in before.difference(&after) {
                links.leave(txid);
            }
            for txid in after.difference(&before) {
                links.join(txid, cluster.id);
            }

            let sums = totals(chunks);
            cluster.version += 1;
            cluster.total_weight = sums.weight;
            cluster.total_fee = sums.fee;
            cluster.version_created_at = Some(created_at);

            changed.push(cluster.id);
            versions.push(cluster.version);
            weights.push(sums.weight);
            fees.push(sums.fee);
            rows.extend(chunk_rows(
                cluster.id,
                cluster.version,
                chunks,
                live,
                created_at,
            ));
        }
        if changed.is_empty() {
            return Ok(current);
        }

        Self::retire_chunks(conn, &changed).await?;
        Self::insert_chunks(conn, &rows).await?;
        diesel::sql_query(
            "UPDATE clusters c \
                SET version = u.version, total_weight = u.total_weight, total_fee = u.total_fee \
               FROM unnest($1, $2, $3, $4) AS u(id, version, total_weight, total_fee) \
              WHERE c.id = u.id",
        )
        .bind::<Array<BigInt>, _>(&changed)
        .bind::<Array<Integer>, _>(&versions)
        .bind::<Array<BigInt>, _>(&weights)
        .bind::<Array<BigInt>, _>(&fees)
        .execute(conn)
        .await?;

        Ok(current)
    }

    /// Closes each cluster at its own instant: the last of its members left
    /// when its own removal was observed.
    pub async fn mark_evicted(&self, closings: &[ClusterClosedAt]) -> RepoResult<usize> {
        self.close_many(closings, ClusterClosing::Evicted).await
    }

    /// Closes the clusters at `at`, the instant the cluster they merged into
    /// took its new version.
    pub async fn mark_merged(&self, ids: &[i64], at: OffsetDateTime) -> RepoResult<usize> {
        let closings: Vec<ClusterClosedAt> = ids.iter().map(|&id| (id, at)).collect();
        self.close_many(&closings, ClusterClosing::Merged).await
    }

    /// Ends the active life of clusters that merged away or lost their members.
    async fn close_many(
        &self,
        closings: &[ClusterClosedAt],
        closing: ClusterClosing,
    ) -> RepoResult<usize> {
        if closings.is_empty() {
            return Ok(0);
        }
        let ids: Vec<i64> = closings.iter().map(|&(id, _)| id).collect();

        query(&self.pool, REPO_LABEL, "close_many", async |conn| {
            conn.transaction::<_, diesel::result::Error, _>(async |conn| {
                let active = Self::lock_active(conn, &ids).await?;
                let closings: Vec<ClosingRow> = closings
                    .iter()
                    .filter(|(id, _)| active.contains_key(id))
                    .map(|&(id, at)| (id, closing.into(), at))
                    .collect();
                let mut links = MemberLinks::default();
                Self::close_in(conn, &closings, &mut links).await?;
                Self::write_links(conn, links).await?;
                Ok(closings.len())
            })
            .await
        })
        .await
    }

    /// Closes clusters the caller locked. The caller also writes `links`.
    async fn close_in(
        conn: &mut AsyncPgConnection,
        closings: &[ClosingRow],
        links: &mut MemberLinks,
    ) -> Result<(), diesel::result::Error> {
        if closings.is_empty() {
            return Ok(());
        }

        let ids: Vec<i64> = closings.iter().map(|&(id, ..)| id).collect();
        let statuses: Vec<ClusterStatus> = closings.iter().map(|&(_, status, _)| status).collect();
        let closed_at: Vec<OffsetDateTime> = closings.iter().map(|&(.., at)| at).collect();
        diesel::sql_query(
            "UPDATE clusters c \
                SET status = u.status, closed_at = u.closed_at \
               FROM unnest($1, $2, $3) AS u(id, status, closed_at) \
              WHERE c.id = u.id",
        )
        .bind::<Array<BigInt>, _>(&ids)
        .bind::<Array<sql_types::ClusterStatus>, _>(&statuses)
        .bind::<Array<Timestamptz>, _>(&closed_at)
        .execute(conn)
        .await?;

        let members: Vec<Vec<String>> = diesel::update(
            cluster_chunks::table
                .filter(cluster_chunks::cluster_id.eq_any(&ids))
                .filter(cluster_chunks::live),
        )
        .set(cluster_chunks::live.eq(false))
        .returning(cluster_chunks::txids)
        .get_results(conn)
        .await?;
        for txid in members.iter().flatten() {
            links.leave(txid);
        }

        Ok(())
    }

    /// Marks the still-active clusters among `ids` as confirmed, in one
    /// transaction: all of them or none. The rows keep their current version so
    /// confirmed member txs stay linked. Returns how many were newly confirmed.
    pub async fn confirm_many(
        &self,
        ids: &[i64],
        confirmed_at: OffsetDateTime,
        closed_at: OffsetDateTime,
    ) -> RepoResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }

        query(&self.pool, REPO_LABEL, "confirm_many", async |conn| {
            conn.transaction::<_, diesel::result::Error, _>(async |conn| {
                Self::confirm_many_in(conn, ids, confirmed_at, closed_at).await
            })
            .await
        })
        .await
    }

    async fn confirm_many_in(
        conn: &mut AsyncPgConnection,
        ids: &[i64],
        confirmed_at: OffsetDateTime,
        closed_at: OffsetDateTime,
    ) -> Result<usize, diesel::result::Error> {
        let pending: Vec<i64> = Self::lock_active(conn, ids).await?.into_keys().collect();
        if pending.is_empty() {
            return Ok(0);
        }

        diesel::update(clusters::table.filter(clusters::id.eq_any(&pending)))
            .set((
                clusters::confirmed_at.eq(confirmed_at),
                clusters::status.eq(ClusterStatus::Confirmed),
                clusters::closed_at.eq(closed_at),
            ))
            .execute(conn)
            .await?;
        Self::retire_chunks(conn, &pending).await?;

        Ok(pending.len())
    }

    /// [`Self::replace_chunks`] on each cluster, then [`Self::confirm_many`]
    /// on all of them, in one transaction: all of them or none. The new
    /// versions are born closed, so their chunks are never live. Returns how
    /// many were newly confirmed.
    pub async fn trim_and_confirm_many(
        &self,
        updates: &[ClusterVersionUpdate<'_>],
        confirmed_at: OffsetDateTime,
        closed_at: OffsetDateTime,
    ) -> RepoResult<usize> {
        if updates.is_empty() {
            return Ok(0);
        }
        let ids: Vec<i64> = updates.iter().map(|update| update.cluster_id).collect();

        query(
            &self.pool,
            REPO_LABEL,
            "trim_and_confirm_many",
            async |conn| {
                conn.transaction::<_, diesel::result::Error, _>(async |conn| {
                    Self::lock_active(conn, &ids).await?;
                    let mut links = MemberLinks::default();
                    Self::replace_chunks_in(conn, updates, false, &mut links).await?;
                    let confirmed =
                        Self::confirm_many_in(conn, &ids, confirmed_at, closed_at).await?;
                    Self::write_links(conn, links).await?;
                    Ok(confirmed)
                })
                .await
            },
        )
        .await
    }

    /// Takes the chunks of closing clusters out of the by-txid lookup (live=false).
    async fn retire_chunks(
        conn: &mut AsyncPgConnection,
        cluster_ids: &[i64],
    ) -> Result<(), diesel::result::Error> {
        diesel::update(
            cluster_chunks::table
                .filter(cluster_chunks::cluster_id.eq_any(cluster_ids))
                .filter(cluster_chunks::live),
        )
        .set(cluster_chunks::live.eq(false))
        .execute(conn)
        .await?;
        Ok(())
    }

    async fn insert_chunks(
        conn: &mut AsyncPgConnection,
        rows: &[NewClusterChunk],
    ) -> Result<(), diesel::result::Error> {
        for batch in rows.chunks(CLUSTER_CHUNK_INSERT_CHUNK_SIZE) {
            diesel::insert_into(cluster_chunks::table)
                .values(batch)
                .execute(conn)
                .await?;
        }
        Ok(())
    }

    /// Points each tx at its cluster, inserting a hollow row for a member that
    /// has none.
    async fn write_links(
        conn: &mut AsyncPgConnection,
        MemberLinks(links): MemberLinks,
    ) -> Result<(), diesel::result::Error> {
        if links.is_empty() {
            return Ok(());
        }

        let (txids, cluster_ids): (Vec<&String>, Vec<Option<i64>>) =
            links.iter().map(|(txid, id)| (txid, *id)).unzip();
        let stored: HashSet<String> = diesel::sql_query(
            "UPDATE transactions t \
                SET cluster_id = l.cluster_id \
               FROM unnest($1, $2) AS l(txid, cluster_id) \
              WHERE t.txid = l.txid \
             RETURNING t.txid",
        )
        .bind::<Array<Text>, _>(&txids)
        .bind::<Array<Nullable<BigInt>>, _>(&cluster_ids)
        .load::<LinkedTxid>(conn)
        .await?
        .into_iter()
        .map(|row| row.txid)
        .collect();

        let missing: Vec<NewTransaction> = links
            .iter()
            .filter(|(txid, id)| id.is_some() && !stored.contains(*txid))
            .map(|(txid, &cluster_id)| NewTransaction {
                cluster_id,
                ..NewTransaction::hollow(txid)
            })
            .collect();
        for chunk in missing.chunks(TRANSACTION_INSERT_CHUNK_SIZE) {
            diesel::insert_into(transactions::table)
                .values(chunk)
                .on_conflict(transactions::txid)
                .do_update()
                .set(transactions::cluster_id.eq(excluded(transactions::cluster_id)))
                .execute(conn)
                .await?;
        }
        Ok(())
    }
}

struct ChunkSums {
    weight: i64,
    fee: i64,
}

fn totals(chunks: &[ClusterChunk]) -> ChunkSums {
    ChunkSums {
        weight: chunks.iter().map(|chunk| chunk.weight as i64).sum(),
        fee: chunks.iter().map(|chunk| chunk.fee_sats as i64).sum(),
    }
}

fn chunk_rows(
    cluster_id: i64,
    version: i32,
    chunks: &[ClusterChunk],
    live: bool,
    created_at: OffsetDateTime,
) -> Vec<NewClusterChunk> {
    chunks
        .iter()
        .enumerate()
        .map(|(position, chunk)| NewClusterChunk {
            cluster_id,
            version,
            position: position as i16,
            fee: chunk.fee_sats as i64,
            weight: chunk.weight as i64,
            txids: chunk.txids.clone(),
            live,
            created_at,
        })
        .collect()
}
