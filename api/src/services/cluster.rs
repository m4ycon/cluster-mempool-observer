use crate::db::models::{Cluster, ClusterStatus, NewCluster, Transaction};
use crate::db::repositories::RepoResult;
use crate::db::{
    ClusterClosedAt, ClusterMembershipRepository, ClusterRepository, ClusterVersionUpdate,
    FlushOutcome, TransactionRepository,
};
use crate::error::ApiError;
use crate::services::cluster_delta::ClusterDeltaService;
use futures::{Stream, StreamExt, TryStreamExt, stream};
use observer::error::ObserverError;
use observer::retrievers::{ClusterRetriever, ClusterRpcRetriever};
use shared::events::{ClusterDeltaEvent, ClusterRef, ClusterSnapshotEvent};
use shared::metrics::{record_duration, timed_async_with};
use shared::models::{ClusterChunk, GetMempoolClusterModel};
use shared::snapshot::{ActiveCluster, MempoolLedger, TxTimes};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};
use time::OffsetDateTime;

/// Stages of one cluster resync round.
const CLUSTER_SYNC_SECONDS: &str = "cluster_sync_seconds";

/// Time to reconcile clusters against a newly mined block.
const CLUSTER_CONFIRM_MINED_SECONDS: &str = "cluster_confirm_mined_seconds";

/// Breakdown of the `reconcile` stage.
const CLUSTER_CONFIRM_MINED_STAGE_SECONDS: &str = "cluster_confirm_mined_stage_seconds";

/// Clusters a block's reconcile handled, by whether the block mined all of
/// their members (`full`) or only some (`partial`).
const CLUSTER_CONFIRM_MINED_CLUSTERS_TOTAL: &str = "cluster_confirm_mined_clusters_total";

/// Errors that closing mined clusters logs and carries on past, by `stage`.
/// The cluster stays active until a later flush closes it.
pub(crate) const CLUSTER_CONFIRM_MINED_ERRORS_TOTAL: &str = "cluster_confirm_mined_errors_total";

pub(crate) const CONFIRM_MINED_ERROR_STAGES: [&str; 4] = ["lookup", "load", "trim", "confirm"];

/// Clusters a flush closed because the block that mined them did not.
const CLUSTER_CLOSED_BY_FLUSH_TOTAL: &str = "cluster_closed_by_flush_total";

/// From the observation (or block arrival) behind a cluster write to its
/// commit, by `path`. The rows carry the observation's instant, so this is the
/// only place the pipeline's lag still shows.
const CLUSTER_WRITE_LAG_SECONDS: &str = "cluster_write_lag_seconds";

/// Cluster writes dated at their commit because nothing the pass or the
/// journal holds explains them, by `path`.
const CLUSTER_WRITE_FALLBACK_TOTAL: &str = "cluster_write_fallback_total";

#[derive(Clone)]
pub struct ClusterService<CR: ClusterRetriever = ClusterRpcRetriever> {
    cluster_repository: ClusterRepository,
    cluster_membership_repository: ClusterMembershipRepository,
    transaction_repository: TransactionRepository,
    cluster_retriever: CR,
    cluster_delta_service: ClusterDeltaService,
    mempool_ledger: MempoolLedger,
}

impl<CR: ClusterRetriever> ClusterService<CR> {
    pub fn new(
        cluster_repository: ClusterRepository,
        cluster_membership_repository: ClusterMembershipRepository,
        transaction_repository: TransactionRepository,
        cluster_retriever: CR,
        cluster_delta_service: ClusterDeltaService,
        mempool_ledger: MempoolLedger,
    ) -> Self {
        Self {
            cluster_repository,
            cluster_membership_repository,
            transaction_repository,
            cluster_retriever,
            cluster_delta_service,
            mempool_ledger,
        }
    }

    pub async fn get_delta_stream(&self) -> impl Stream<Item = ClusterDeltaEvent> + use<CR> {
        self.cluster_delta_service.stream().await
    }

    pub fn get_current_snapshot(&self) -> Vec<ClusterDeltaEvent> {
        self.cluster_delta_service.get_current_snapshot()
    }

    pub fn snapshot_at(
        &self,
        at: OffsetDateTime,
    ) -> Result<impl Stream<Item = RepoResult<ClusterSnapshotEvent>> + use<CR>, ApiError> {
        reject_future(at)?;
        let repository = self.cluster_repository.clone();
        let events = stream::once(async move { repository.find_active_at(at).await })
            .map_ok(|(total, batches)| {
                let clusters = batches.map_ok(|batch| {
                    ClusterSnapshotEvent::Clusters(
                        batch.iter().map(ActiveCluster::ref_without_txids).collect(),
                    )
                });
                stream::iter([Ok(ClusterSnapshotEvent::Total(total))])
                    .chain(clusters)
                    .chain(stream::iter([Ok(ClusterSnapshotEvent::Done)]))
            })
            .try_flatten();
        Ok(events)
    }

    pub async fn cluster_at(&self, id: i64, at: OffsetDateTime) -> Result<ClusterRef, ApiError> {
        reject_future(at)?;
        match self.cluster_repository.find_active_by_id_at(id, at).await? {
            Some(cluster) => Ok(ClusterRef::from(&cluster)),
            None => Err(ApiError::NotFound(format!(
                "cluster {id} was not active at {at}"
            ))),
        }
    }

    pub fn active_cluster_count(&self) -> usize {
        self.cluster_delta_service.active_count()
    }

    pub async fn seed_snapshot(&self) {
        match self.cluster_repository.find_active().await {
            Ok(rows) => self
                .cluster_delta_service
                .seed(rows.into_iter().map(ActiveCluster::from)),
            Err(e) => tracing::error!("failed to seed cluster snapshot: {e}"),
        }
    }

    pub async fn sync_clusters_for(&self, candidate_txids: &[String], evicted_txids: &[String]) {
        self.sync_clusters(
            candidate_txids,
            &[],
            evicted_txids,
            TxEventTimes::new(self.mempool_ledger.clone()),
        )
        .await;
    }

    pub async fn sync_clusters_after_flush(
        &self,
        added_txids: &[String],
        outcome: &FlushOutcome,
        last_observed_at: TxTimes,
    ) {
        self.sync_clusters(
            added_txids,
            &outcome.confirmed,
            &outcome.evicted,
            TxEventTimes::after_flush(last_observed_at, self.mempool_ledger.clone()),
        )
        .await;
    }

    async fn sync_clusters(
        &self,
        candidate_txids: &[String],
        confirmed_txids: &[String],
        evicted_txids: &[String],
        mut event_times: TxEventTimes,
    ) {
        let mut changes = ClusterDeltaSet::default();

        if !confirmed_txids.is_empty() {
            changes.merge(
                timed_async_with(
                    CLUSTER_SYNC_SECONDS,
                    &[("stage", "confirmed")],
                    self.handle_confirmed(confirmed_txids),
                )
                .await,
            );
        }

        if !evicted_txids.is_empty() {
            changes.merge(
                timed_async_with(
                    CLUSTER_SYNC_SECONDS,
                    &[("stage", "evicted")],
                    self.handle_evicted(evicted_txids, &mut event_times),
                )
                .await,
            );
        }

        if !candidate_txids.is_empty() {
            changes.merge(
                timed_async_with(
                    CLUSTER_SYNC_SECONDS,
                    &[("stage", "candidates")],
                    self.handle_candidates(candidate_txids, &mut event_times),
                )
                .await,
            );
        }

        if changes.is_empty() {
            return;
        }

        timed_async_with(
            CLUSTER_SYNC_SECONDS,
            &[("stage", "publish")],
            self.publish_delta(changes),
        )
        .await;
    }

    /// Fetches and persists the clusters that the given candidate txids belong to.
    ///
    /// Runs as a work queue instead of a plain loop: an upsert can detach txs
    /// that the node no longer groups here, and every unconfirmed tx must end up
    /// in a cluster of its own. Detached txs go back into the queue so the node
    /// tells us where they belong now. This terminates because the cluster the
    /// node reports for a detached tx cannot detach anyone else - the tx already
    /// left its previous group.
    async fn handle_candidates(
        &self,
        candidate_txids: &[String],
        event_times: &mut TxEventTimes,
    ) -> ClusterDeltaSet {
        self.handle_candidates_covering(candidate_txids, HashSet::new(), event_times)
            .await
    }

    /// Same as [`Self::handle_candidates`], but seeded with txids already known
    /// to be out of the mempool, so the queue never spends an RPC call asking
    /// the node about them.
    async fn handle_candidates_covering(
        &self,
        candidate_txids: &[String],
        mut out_of_mempool: HashSet<String>,
        event_times: &mut TxEventTimes,
    ) -> ClusterDeltaSet {
        let mut changes = ClusterDeltaSet::default();
        let mut pending: VecDeque<String> = candidate_txids.iter().cloned().collect();
        // goal of this map is to batch insert the txids, less expensive, it's expected to be many singletons
        let mut fresh_singletons: HashMap<String, (NewCluster, Stamp)> = HashMap::new();

        while let Some(txid) = pending.pop_front() {
            if out_of_mempool.contains(&txid) {
                continue;
            }

            let cluster = match self.cluster_retriever.get_mempool_cluster(&txid).await {
                Ok(cluster) => cluster,
                // Not a removal to journal: this answer cannot tell a mined tx
                // from an evicted one, and it can come before the block's own
                // notification. The mempool stream and the block do say which.
                Err(ObserverError::TxNotFoundInMempool(_)) => {
                    out_of_mempool.insert(txid);
                    continue;
                }
                Err(e) => {
                    tracing::warn!("failed to fetch mempool cluster for {txid}: {e:?}");
                    continue;
                }
            };
            let txids: Vec<String> = cluster.txids().cloned().collect();
            if txids.is_empty() {
                out_of_mempool.insert(txid);
                continue;
            }
            out_of_mempool.extend(txids.iter().cloned());
            // the node just answered with this group, so every member is
            // proven resident right now, regardless of how it was discovered
            self.mempool_ledger.assert_present(&txids);

            let existing_ids = match self
                .cluster_repository
                .find_active_ids_by_txids(&txids)
                .await
            {
                Ok(ids) => ids,
                Err(e) => {
                    tracing::error!("failed to look up existing clusters: {e}");
                    continue;
                }
            };

            if existing_ids.is_empty() && txids.len() == 1 {
                let stamp = event_times.stamp(&txids, &[]);
                fresh_singletons.insert(txids[0].clone(), (new_cluster(&cluster, stamp), stamp));
                continue;
            }

            // the node grew a group past a buffered singleton, ensure we don't try to insert it as a new cluster
            for txid in &txids {
                fresh_singletons.remove(txid);
            }

            let outcome = self.upsert(cluster, existing_ids, event_times).await;
            changes.merge(outcome.changes);
            pending.extend(
                outcome
                    .detached
                    .into_iter()
                    .filter(|txid| !out_of_mempool.contains(txid)),
            );
        }

        // batch-insert the singletons that never merged with anything else, to avoid opening a transaction per cluster
        if !fresh_singletons.is_empty() {
            let (batch, stamps): (Vec<NewCluster>, Vec<Stamp>) =
                fresh_singletons.into_values().unzip();
            match self
                .cluster_membership_repository
                .insert_many_with_members(&batch)
                .await
            {
                Ok(rows) => {
                    for row in &rows {
                        changes.mark_upserted(row);
                    }
                    for stamp in stamps {
                        stamp.record_write("insert");
                    }
                }
                Err(e) => tracing::error!("failed to insert {} new clusters: {e}", batch.len()),
            }
        }

        changes
    }

    pub async fn confirm_mined(
        &self,
        txids: &[String],
        fees: &HashMap<String, i64>,
        weights: &HashMap<String, i64>,
        confirmed_at: OffsetDateTime,
        received_at: Option<OffsetDateTime>,
    ) {
        let changes = timed_async_with(
            CLUSTER_CONFIRM_MINED_SECONDS,
            &[("stage", "reconcile")],
            self.confirm_mined_inner(&MinedBlock::new(
                txids,
                fees,
                weights,
                confirmed_at,
                received_at,
            )),
        )
        .await;
        timed_async_with(
            CLUSTER_CONFIRM_MINED_SECONDS,
            &[("stage", "publish")],
            self.publish_delta(changes),
        )
        .await;
    }

    async fn confirm_mined_inner(&self, block: &MinedBlock<'_>) -> ClusterDeltaSet {
        let mut changes = ClusterDeltaSet::default();
        let clusters = timed_async_with(
            CLUSTER_CONFIRM_MINED_STAGE_SECONDS,
            &[("stage", "lookup")],
            self.find_active_clusters_containing(block.txids),
        )
        .await;

        let (full, partial): (Vec<Cluster>, Vec<Cluster>) = clusters
            .into_iter()
            .partition(|cluster| cluster.txids().all(|txid| block.contains(txid)));

        let mut confirm_full = StageClock::default();
        let mut confirm_partial = StageClock::default();
        let mut partial_resync = StageClock::default();

        let full_ids: Vec<i64> = full.iter().map(|cluster| cluster.id).collect();
        if !full_ids.is_empty() {
            match confirm_full
                .time(self.cluster_membership_repository.confirm_many(
                    &full_ids,
                    block.confirmed_at,
                    block.closed_at,
                ))
                .await
            {
                Ok(_) => {
                    for id in &full_ids {
                        changes.mark_removed(*id);
                    }
                }
                Err(e) => {
                    count_confirm_mined_error("confirm");
                    tracing::error!("failed to confirm {} mined clusters: {e}", full_ids.len())
                }
            }
        }

        if !partial.is_empty() {
            let trims: Vec<MinedTrim> = partial
                .iter()
                .map(|cluster| MinedTrim::new(cluster, block))
                .collect();
            let updates: Vec<ClusterVersionUpdate> = trims
                .iter()
                .map(|trim| trim.as_update(block.closed_at))
                .collect();
            match confirm_partial
                .time(self.cluster_membership_repository.trim_and_confirm_many(
                    &updates,
                    block.confirmed_at,
                    block.closed_at,
                ))
                .await
            {
                Ok(_) => {
                    for trim in &trims {
                        changes.mark_removed(trim.cluster_id);
                    }
                    let mut event_times = TxEventTimes::new(self.mempool_ledger.clone());
                    for (trim, cluster) in trims.iter().zip(&partial) {
                        // a tick in flight when the block arrived can have
                        // written the version they left after the arrival
                        let left_at = cluster
                            .version_created_at
                            .map_or(block.closed_at, |version| version.max(block.closed_at));
                        event_times.record_left(&trim.pending, left_at);
                    }
                    // let sync handle possible existing clusters for the still-pending txs
                    let pending: Vec<String> =
                        trims.into_iter().flat_map(|trim| trim.pending).collect();
                    let sync_changes = partial_resync
                        .time(self.handle_candidates(&pending, &mut event_times))
                        .await;
                    changes.merge(sync_changes);
                }
                Err(e) => {
                    count_confirm_mined_error("trim");
                    tracing::error!(
                        "failed to keep confirmed txs on {} partly mined clusters: {e}",
                        partial.len()
                    )
                }
            }
        }

        metrics::counter!(CLUSTER_CONFIRM_MINED_CLUSTERS_TOTAL, "kind" => "full")
            .increment(full_ids.len() as u64);
        metrics::counter!(CLUSTER_CONFIRM_MINED_CLUSTERS_TOTAL, "kind" => "partial")
            .increment(partial.len() as u64);
        confirm_full.record("confirm_full");
        confirm_partial.record("confirm_partial");
        partial_resync.record("partial_resync");

        changes
    }

    async fn find_active_clusters_containing(&self, txids: &[String]) -> Vec<Cluster> {
        let cluster_ids = match self
            .cluster_repository
            .find_active_ids_by_txids(txids)
            .await
        {
            Ok(ids) => ids,
            Err(e) => {
                count_confirm_mined_error("lookup");
                tracing::error!("failed to look up clusters for mined txs: {e}");
                return Vec::new();
            }
        };
        if cluster_ids.is_empty() {
            return Vec::new();
        }

        match self.cluster_repository.find_by_ids(&cluster_ids).await {
            Ok(rows) => rows,
            Err(e) => {
                count_confirm_mined_error("load");
                tracing::error!("failed to load mined clusters: {e}");
                Vec::new()
            }
        }
    }

    /// Closes the still-active clusters of txids the flush recorded as mined.
    ///
    /// Theorically, apply_block should have already confirmed them, this is a
    /// defense-in-depth measure in case the node's cluster view is stale.
    async fn handle_confirmed(&self, confirmed_txids: &[String]) -> ClusterDeltaSet {
        let mut changes = ClusterDeltaSet::default();
        let ids = match self
            .cluster_repository
            .find_active_ids_by_txids(confirmed_txids)
            .await
        {
            Ok(ids) if ids.is_empty() => return changes,
            Ok(ids) => ids,
            Err(e) => {
                count_confirm_mined_error("lookup");
                tracing::error!("failed to look up clusters for confirmed txs: {e}");
                return changes;
            }
        };

        // Ensure every member of the clusters are included, so the following
        // operations can shrink them to the mined members and confirm that.
        let members: Vec<String> = match self.cluster_repository.find_by_ids(&ids).await {
            Ok(clusters) => clusters.iter().flat_map(|c| c.txids().cloned()).collect(),
            Err(e) => {
                count_confirm_mined_error("load");
                tracing::error!("failed to load clusters of confirmed txs: {e}");
                return changes;
            }
        };

        let rows = match self
            .transaction_repository
            .find_mined_by_txids(&members)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                count_confirm_mined_error("load");
                tracing::error!("failed to load confirmed txs: {e}");
                return changes;
            }
        };

        for block in MinedTxs::by_block(rows) {
            changes.merge(self.confirm_mined_inner(&block.as_mined_block()).await);
        }
        count_closed_by_flush(&ids, &changes);
        changes
    }

    /// Closes the clusters that mempool eviction emptied out, and re-syncs the
    /// survivors of the ones that only shrank.
    async fn handle_evicted(
        &self,
        evicted_txids: &[String],
        event_times: &mut TxEventTimes,
    ) -> ClusterDeltaSet {
        let mut changes = ClusterDeltaSet::default();
        if evicted_txids.is_empty() {
            return changes;
        }

        let cluster_ids = match self
            .cluster_repository
            .find_active_ids_by_txids(evicted_txids)
            .await
        {
            Ok(ids) => ids,
            Err(e) => {
                tracing::error!("failed to look up clusters for evicted txs: {e}");
                return changes;
            }
        };
        if cluster_ids.is_empty() {
            return changes;
        }

        let clusters = match self.cluster_repository.find_by_ids(&cluster_ids).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!("failed to load evicted clusters: {e}");
                return changes;
            }
        };

        let evicted: HashSet<String> = evicted_txids.iter().cloned().collect();
        // A cluster's members can leave across several flushes, so this batch
        // alone cannot tell whether anyone is left; the ledger can.
        let (emptied, survivors) = self.mempool_ledger.with_live(|live| {
            let mut emptied: Vec<&Cluster> = Vec::new();
            let mut survivors: Vec<String> = Vec::new();
            for cluster in &clusters {
                if cluster.status != ClusterStatus::Active {
                    continue;
                }
                if !cluster.txids().any(|txid| evicted.contains(txid)) {
                    continue;
                }
                let remaining: Vec<String> = cluster
                    .txids()
                    .filter(|txid| !evicted.contains(*txid) && live.contains(*txid))
                    .cloned()
                    .collect();

                if remaining.is_empty() {
                    emptied.push(cluster);
                } else {
                    survivors.extend(remaining);
                }
            }
            (emptied, survivors)
        });

        if !emptied.is_empty() {
            let stamps: Vec<(i64, Stamp)> = emptied
                .iter()
                .map(|cluster| {
                    (
                        cluster.id,
                        event_times.stamp(&[], std::slice::from_ref(*cluster)),
                    )
                })
                .collect();
            let closings: Vec<ClusterClosedAt> =
                stamps.iter().map(|(id, stamp)| (*id, stamp.at)).collect();
            match self
                .cluster_membership_repository
                .mark_evicted(&closings)
                .await
            {
                Ok(_) => {
                    for (id, stamp) in stamps {
                        changes.mark_removed(id);
                        stamp.record_write("close");
                    }
                }
                Err(e) => tracing::error!("failed to close emptied clusters: {e}"),
            }
        }

        if !survivors.is_empty() {
            changes.merge(
                self.handle_candidates_covering(&survivors, evicted, event_times)
                    .await,
            );
        }
        changes
    }

    /// Inserts a new cluster or updates the existing one(s) covering this group.
    ///
    /// `existing_ids` comes from the caller, which already looked it up to pick
    /// between this path and the batched insert.
    async fn upsert(
        &self,
        cluster: GetMempoolClusterModel,
        existing_ids: Vec<i64>,
        event_times: &mut TxEventTimes,
    ) -> UpsertOutcome {
        let mut changes = ClusterDeltaSet::default();
        let txids: Vec<String> = cluster.txids().cloned().collect();
        let mut detached: Vec<String> = Vec::new();
        let updated = if existing_ids.is_empty() {
            // no existing cluster, insert a new one
            let stamp = event_times.stamp(&txids, &[]);
            match self
                .cluster_membership_repository
                .insert_with_members(&new_cluster(&cluster, stamp))
                .await
            {
                Ok(row) => {
                    stamp.record_write("insert");
                    row
                }
                Err(e) => {
                    tracing::error!("failed to insert cluster: {e}");
                    return UpsertOutcome::untouched(changes);
                }
            }
        } else {
            // existing cluster(s) exist, merge them into one and update it
            let existing = match self.cluster_repository.find_by_ids(&existing_ids).await {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::error!("failed to load existing clusters: {e}");
                    return UpsertOutcome::untouched(changes);
                }
            };
            let Some(keep) = existing.iter().min_by_key(|c| c.first_seen_at) else {
                return UpsertOutcome::untouched(changes);
            };

            // members of the old cluster(s) that the node no longer groups here:
            // they are about to be unlinked and need a cluster of their own
            let members: HashSet<&String> = txids.iter().collect();
            detached = existing
                .iter()
                .flat_map(|c| c.txids())
                .filter(|txid| !members.contains(*txid))
                .cloned()
                .collect();

            // one instant for the keeper's new version and every merged close,
            // so no member is in two clusters in between
            let stamp = event_times.stamp(&txids, &existing);
            event_times.record_left(&detached, stamp.at);

            let keep_id = keep.id;
            let keep_version = keep.version;
            let clusters_to_remove: Vec<i64> = existing
                .iter()
                .map(|c| c.id)
                .filter(|id| *id != keep_id)
                .collect();
            if !clusters_to_remove.is_empty() {
                if let Err(e) = self
                    .cluster_membership_repository
                    .mark_merged(&clusters_to_remove, stamp.at)
                    .await
                {
                    tracing::error!("failed to close merged clusters: {e}");
                    return UpsertOutcome::untouched(changes);
                }
                for removed in &clusters_to_remove {
                    changes.mark_removed(*removed);
                }
            }

            match self
                .cluster_membership_repository
                .replace_chunks(ClusterVersionUpdate {
                    cluster_id: keep_id,
                    chunks: &cluster.chunks,
                    created_at: stamp.at,
                })
                .await
            {
                Ok(row) => {
                    if row.version != keep_version {
                        stamp.record_write("version");
                    }
                    row
                }
                Err(e) => {
                    tracing::error!("failed to update cluster: {e}");
                    // close_many may already have unlinked txs; re-queue them
                    return UpsertOutcome { changes, detached };
                }
            }
        };

        changes.mark_upserted(&updated);
        UpsertOutcome { changes, detached }
    }

    /// Hands the post-mutation state of the touched clusters, plus the removed
    /// ids, to the change service to diff against the snapshot and publish.
    async fn publish_delta(&self, changes: ClusterDeltaSet) {
        self.cluster_delta_service
            .publish(changes.upserted.into_values(), changes.removed)
            .await;
    }
}

fn reject_future(at: OffsetDateTime) -> Result<(), ApiError> {
    if at > OffsetDateTime::now_utc() {
        return Err(ApiError::BadRequest(
            "`at` must not be in the future".to_string(),
        ));
    }
    Ok(())
}

fn new_cluster(cluster: &GetMempoolClusterModel, stamp: Stamp) -> NewCluster {
    NewCluster {
        chunks: cluster.chunks.clone(),
        first_seen_at: stamp.at,
    }
}

/// Dates a sync pass's cluster writes by when their txs changed, not when the
/// writes land, so our clusters at any past instant are the node's.
struct TxEventTimes {
    /// When the flush behind the pass last saw the tx enter or leave the
    /// mempool.
    last_observed_at: TxTimes,
    /// When the pass, or the block behind it, took the tx out of its cluster.
    left_at: TxTimes,
    /// Its journal holds the sightings the next flush will carry: the node can
    /// already group a tx the poller saw after this pass's batch was taken.
    ledger: MempoolLedger,
}

impl TxEventTimes {
    fn new(ledger: MempoolLedger) -> Self {
        Self::after_flush(TxTimes::new(), ledger)
    }

    fn after_flush(last_observed_at: TxTimes, ledger: MempoolLedger) -> Self {
        Self {
            last_observed_at,
            left_at: TxTimes::new(),
            ledger,
        }
    }

    fn record_left(&mut self, txids: &[String], at: OffsetDateTime) {
        for txid in txids {
            self.left_at.insert(txid.clone(), at);
        }
    }

    /// The instant a cluster of `members` takes effect, replacing `touched`:
    ///
    /// - the latest change among their txs, the journal's pending sightings
    ///   included;
    /// - now, if nothing knows of a member;
    /// - never before a touched cluster's current version, or a member would be
    ///   in two clusters at once.
    fn stamp(&self, members: &[String], touched: &[Cluster]) -> Stamp {
        let held: HashSet<&str> = touched
            .iter()
            .flat_map(Cluster::txids)
            .map(String::as_str)
            .collect();
        let unknowns: Vec<String> = members
            .iter()
            .filter(|txid| {
                !self.last_observed_at.contains_key(*txid)
                    && !held.contains(txid.as_str())
                    && !self.left_at.contains_key(*txid)
            })
            .cloned()
            .collect();
        let pending_to_flush = if unknowns.is_empty() {
            TxTimes::new()
        } else {
            self.ledger.last_observed_at(&unknowns)
        };
        let cause = if unknowns
            .iter()
            .any(|txid| !pending_to_flush.contains_key(txid))
        {
            None
        } else {
            let observed = members
                .iter()
                .map(String::as_str)
                .chain(held.iter().copied())
                .filter_map(|txid| self.last_observed_at.get(txid).copied());
            let left = members
                .iter()
                .filter_map(|txid| self.left_at.get(txid).copied());
            observed
                .chain(left)
                .chain(pending_to_flush.into_values())
                .max()
        };
        let floor = touched
            .iter()
            .filter_map(|cluster| cluster.version_created_at)
            .max();
        let at = cause.unwrap_or_else(OffsetDateTime::now_utc);
        Stamp {
            at: floor.map_or(at, |floor| at.max(floor)),
            cause,
        }
    }
}

/// The instant a cluster write takes effect, and the cause it came from.
#[derive(Clone, Copy)]
struct Stamp {
    at: OffsetDateTime,
    /// `None` when neither the pass nor the journal explains the change, so
    /// `at` is just when we wrote it.
    cause: Option<OffsetDateTime>,
}

impl Stamp {
    fn record_write(&self, path: &'static str) {
        match self.cause {
            Some(cause) => {
                let lag = OffsetDateTime::now_utc() - cause;
                record_duration(
                    CLUSTER_WRITE_LAG_SECONDS,
                    &[("path", path)],
                    lag.try_into().unwrap_or_default(),
                );
            }
            None => metrics::counter!(CLUSTER_WRITE_FALLBACK_TOTAL, "path" => path).increment(1),
        }
    }
}

struct MinedBlock<'a> {
    txids: &'a [String],
    txid_set: HashSet<&'a str>,
    fees: &'a HashMap<String, i64>,
    weights: &'a HashMap<String, i64>,
    confirmed_at: OffsetDateTime,
    closed_at: OffsetDateTime,
}

impl<'a> MinedBlock<'a> {
    fn new(
        txids: &'a [String],
        fees: &'a HashMap<String, i64>,
        weights: &'a HashMap<String, i64>,
        confirmed_at: OffsetDateTime,
        received_at: Option<OffsetDateTime>,
    ) -> Self {
        Self {
            txids,
            txid_set: txids.iter().map(String::as_str).collect(),
            fees,
            weights,
            confirmed_at,
            closed_at: received_at.unwrap_or_else(OffsetDateTime::now_utc),
        }
    }

    fn contains(&self, txid: &str) -> bool {
        self.txid_set.contains(txid)
    }

    /// The node valued the chunk as a whole, so the part this block mined is
    /// valued by the block instead: base fee and raw weight of each tx.
    fn split_chunk(&self, txids: Vec<String>) -> ClusterChunk {
        let fee: i64 = txids.iter().filter_map(|txid| self.fees.get(txid)).sum();
        let weight: i64 = txids.iter().filter_map(|txid| self.weights.get(txid)).sum();
        ClusterChunk {
            txids,
            fee_sats: fee as u64,
            weight: weight as u64,
        }
    }
}

/// A partly mined cluster split into the chunks its block mined, which it
/// keeps, and the members still pending, which need a cluster of their own.
struct MinedTrim {
    cluster_id: i64,
    mined: Vec<ClusterChunk>,
    pending: Vec<String>,
}

impl MinedTrim {
    fn new(cluster: &Cluster, block: &MinedBlock<'_>) -> Self {
        let mut mined: Vec<ClusterChunk> = Vec::new();
        let mut pending: Vec<String> = Vec::new();
        for chunk in &cluster.chunks {
            let (in_block, left): (Vec<String>, Vec<String>) = chunk
                .txids
                .iter()
                .cloned()
                .partition(|txid| block.contains(txid));
            if left.is_empty() {
                mined.push(chunk.clone());
            } else if !in_block.is_empty() {
                mined.push(block.split_chunk(in_block));
            }
            pending.extend(left);
        }
        Self {
            cluster_id: cluster.id,
            mined,
            pending,
        }
    }

    fn as_update(&self, closed_at: OffsetDateTime) -> ClusterVersionUpdate<'_> {
        ClusterVersionUpdate {
            cluster_id: self.cluster_id,
            chunks: &self.mined,
            created_at: closed_at,
        }
    }
}

struct MinedTxs {
    txids: Vec<String>,
    fees: HashMap<String, i64>,
    weights: HashMap<String, i64>,
    confirmed_at: OffsetDateTime,
}

impl MinedTxs {
    /// In height order, the order `apply_block` confirms them in.
    fn by_block(rows: Vec<(Transaction, i64, OffsetDateTime)>) -> Vec<MinedTxs> {
        let mut blocks: BTreeMap<(i64, String), MinedTxs> = BTreeMap::new();
        for (tx, height, mined_at) in rows {
            let Some(hash) = tx.confirmed_at_block else {
                continue;
            };
            let block = blocks.entry((height, hash)).or_insert_with(|| MinedTxs {
                txids: Vec::new(),
                fees: HashMap::new(),
                weights: HashMap::new(),
                confirmed_at: mined_at,
            });
            if let Some(fee) = tx.fee {
                block.fees.insert(tx.txid.clone(), fee);
            }
            block.weights.insert(tx.txid.clone(), tx.weight);
            block.txids.push(tx.txid);
        }
        blocks.into_values().collect()
    }

    fn as_mined_block(&self) -> MinedBlock<'_> {
        MinedBlock::new(
            &self.txids,
            &self.fees,
            &self.weights,
            self.confirmed_at,
            None,
        )
    }
}

/// Time one block spends in a stage of `confirm_mined_inner`, summed over its
/// clusters and recorded once, so a sample reads as that stage's share of the
/// block rather than the cost of one cluster.
#[derive(Default)]
struct StageClock {
    spent: Duration,
    runs: u64,
}

impl StageClock {
    async fn time<T>(&mut self, f: impl Future<Output = T>) -> T {
        let start = Instant::now();
        let out = f.await;
        self.spent += start.elapsed();
        self.runs += 1;
        out
    }

    fn record(&self, stage: &'static str) {
        if self.runs > 0 {
            record_duration(
                CLUSTER_CONFIRM_MINED_STAGE_SECONDS,
                &[("stage", stage)],
                self.spent,
            );
        }
    }
}

/// Result of one `upsert`: the clusters it touched, plus the txids it unlinked
/// from their previous cluster and that still need one.
struct UpsertOutcome {
    changes: ClusterDeltaSet,
    detached: Vec<String>,
}

impl UpsertOutcome {
    fn untouched(changes: ClusterDeltaSet) -> Self {
        Self {
            changes,
            detached: Vec::new(),
        }
    }
}

/// Clusters touched during one mutation round, handed to the cluster change service
/// to diff against the snapshot and emit a single `ClusterDeltaEvent`.
#[derive(Default)]
struct ClusterDeltaSet {
    upserted: HashMap<i64, ActiveCluster>,
    removed: HashSet<i64>,
}

impl ClusterDeltaSet {
    fn mark_upserted(&mut self, cluster: &Cluster) {
        if cluster.status != ClusterStatus::Active {
            self.mark_removed(cluster.id);
            return;
        }
        self.removed.remove(&cluster.id);
        self.upserted
            .insert(cluster.id, ActiveCluster::from(cluster.clone()));
    }

    fn mark_removed(&mut self, id: i64) {
        self.upserted.remove(&id);
        self.removed.insert(id);
    }

    fn is_empty(&self) -> bool {
        self.upserted.is_empty() && self.removed.is_empty()
    }

    fn merge(&mut self, other: ClusterDeltaSet) {
        for (id, row) in other.upserted {
            self.removed.remove(&id);
            self.upserted.insert(id, row);
        }
        for id in other.removed {
            self.mark_removed(id);
        }
    }
}

fn count_confirm_mined_error(stage: &'static str) {
    metrics::counter!(CLUSTER_CONFIRM_MINED_ERRORS_TOTAL, "stage" => stage).increment(1);
}

fn count_closed_by_flush(ids: &[i64], changes: &ClusterDeltaSet) {
    let closed = ids
        .iter()
        .filter(|id| changes.removed.contains(*id))
        .count();
    metrics::counter!(CLUSTER_CLOSED_BY_FLUSH_TOTAL).increment(closed as u64);
}

#[cfg(test)]
mod tests {
    use super::{Cluster, ClusterDeltaSet, ClusterStatus};
    use testkit::fixtures::fixed_time;

    fn sorted(set: impl IntoIterator<Item = i64>) -> Vec<i64> {
        let mut v: Vec<i64> = set.into_iter().collect();
        v.sort();
        v
    }

    fn cluster(id: i64) -> Cluster {
        Cluster {
            id,
            status: ClusterStatus::Active,
            version: 1,
            total_weight: 0,
            total_fee: 0,
            first_seen_at: fixed_time(),
            confirmed_at: None,
            closed_at: None,
            chunks: Vec::new(),
            version_created_at: None,
        }
    }

    #[test]
    fn marking_a_closed_cluster_upserted_removes_it() {
        let mut changes = ClusterDeltaSet::default();
        let mut closed = cluster(1);
        closed.status = ClusterStatus::Evicted;
        changes.mark_upserted(&closed);
        assert!(changes.upserted.is_empty());
        assert_eq!(sorted(changes.removed), vec![1]);
    }

    #[test]
    fn marking_upserted_then_removed_keeps_only_removed() {
        let mut changes = ClusterDeltaSet::default();
        changes.mark_upserted(&cluster(1));
        changes.mark_removed(1);
        assert!(changes.upserted.is_empty());
        assert_eq!(sorted(changes.removed), vec![1]);
    }

    #[test]
    fn marking_removed_then_upserted_keeps_only_upserted() {
        let mut changes = ClusterDeltaSet::default();
        changes.mark_removed(1);
        changes.mark_upserted(&cluster(1));
        assert!(changes.removed.is_empty());
        assert_eq!(sorted(changes.upserted.into_keys()), vec![1]);
    }

    #[test]
    fn merge_unions_disjoint_ids() {
        let mut base = ClusterDeltaSet::default();
        base.mark_upserted(&cluster(1));
        base.mark_removed(2);

        let mut other = ClusterDeltaSet::default();
        other.mark_upserted(&cluster(3));
        other.mark_removed(4);

        base.merge(other);
        assert_eq!(sorted(base.upserted.into_keys()), vec![1, 3]);
        assert_eq!(sorted(base.removed), vec![2, 4]);
    }

    #[test]
    fn merge_lets_other_win_on_conflicts() {
        let mut base = ClusterDeltaSet::default();
        base.mark_upserted(&cluster(1)); // base upserts 1
        base.mark_removed(2); // base removes 2

        let mut other = ClusterDeltaSet::default();
        other.mark_removed(1); // other removed it later
        other.mark_upserted(&cluster(2)); // other brought it back later

        base.merge(other);
        assert_eq!(sorted(base.upserted.into_keys()), vec![2]);
        assert_eq!(sorted(base.removed), vec![1]);
    }
}
