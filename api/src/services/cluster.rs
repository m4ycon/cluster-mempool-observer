use crate::db::models::{Cluster, ClusterStatus, NewCluster, Transaction};
use crate::db::repositories::RepoResult;
use crate::db::{
    ClusterClosure, ClusterMembershipRepository, ClusterReplacement, ClusterRepository,
    ClusterVersionUpdate, ClusterWrites, FlushOutcome, TransactionRepository,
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

/// The node answers a batch in sequence, so this bounds how long one can take
/// against the RPC client's timeout, and how old a reply is when written.
const CLUSTERS_PER_ROUND: usize = 100;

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
        let fetch = self.fetch_clusters(candidate_txids, evicted_txids).await;
        self.sync_clusters(
            fetch,
            &[],
            evicted_txids,
            TxEventTimes::new(self.mempool_ledger.clone()),
        )
        .await;
    }

    pub async fn sync_clusters_after_flush(
        &self,
        fetch: ClusterFetch,
        outcome: &FlushOutcome,
        last_observed_at: TxTimes,
    ) {
        self.sync_clusters(
            fetch,
            &outcome.confirmed,
            &outcome.evicted,
            TxEventTimes::after_flush(last_observed_at, self.mempool_ledger.clone()),
        )
        .await;
    }

    /// Asks the node about the txs a flush added, and about what is left of the
    /// clusters it removed txs from. Writes nothing, so it can run beside the
    /// flush.
    pub async fn fetch_clusters(
        &self,
        added_txids: &[String],
        removed_txids: &[String],
    ) -> ClusterFetch {
        let mut groups = Vec::new();
        if !removed_txids.is_empty() {
            groups = self.find_shrunk(removed_txids).await.survivors;
        }
        groups.extend(added_txids.iter().map(|txid| vec![txid.clone()]));
        if groups.is_empty() {
            return ClusterFetch::default();
        }

        // a tx that left and came back in the same flush is in the mempool
        let mut out_of_mempool: HashSet<String> = removed_txids.iter().cloned().collect();
        for txid in added_txids {
            out_of_mempool.remove(txid);
        }

        timed_async_with(
            CLUSTER_SYNC_SECONDS,
            &[("stage", "ask")],
            self.fetch_first_round(groups, out_of_mempool),
        )
        .await
    }

    async fn sync_clusters(
        &self,
        fetch: ClusterFetch,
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

        let mut emptied: Vec<EmptiedCluster> = Vec::new();
        if !evicted_txids.is_empty() {
            // Of what the flush removed, only the evicted txs close a cluster
            // here: the block closes those of the mined ones.
            emptied = timed_async_with(
                CLUSTER_SYNC_SECONDS,
                &[("stage", "evicted")],
                self.find_shrunk(evicted_txids),
            )
            .await
            .emptied
            .into_iter()
            .map(|cluster| EmptiedCluster {
                stamp: event_times.stamp(&[], std::slice::from_ref(&cluster)),
                cluster,
            })
            .collect();
        }

        if !fetch.is_empty() || !emptied.is_empty() {
            changes.merge(
                timed_async_with(
                    CLUSTER_SYNC_SECONDS,
                    &[("stage", "candidates")],
                    self.handle_fetched(fetch, emptied, &mut event_times),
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

    /// Writes the clusters of `fetch`, round by round, until none is left to fetch.
    ///
    /// Runs as a work queue instead of a plain loop: an upsert can detach txs
    /// that the node no longer groups here, and every unconfirmed tx must end up
    /// in a cluster of its own. Detached txs go back into the queue so the node
    /// tells us where they belong now. This terminates because the cluster the
    /// node reports for a detached tx cannot detach anyone else - the tx already
    /// left its previous group.
    ///
    /// The `emptied` clusters close along with the first round's writes.
    async fn handle_fetched(
        &self,
        mut fetch: ClusterFetch,
        mut emptied: Vec<EmptiedCluster>,
        event_times: &mut TxEventTimes,
    ) -> ClusterDeltaSet {
        let mut changes = ClusterDeltaSet::default();
        while !fetch.is_empty() || !emptied.is_empty() {
            let outcome = self
                .write_round(&fetch.clusters, std::mem::take(&mut emptied), event_times)
                .await;
            changes.merge(outcome.changes);
            if !outcome.detached.is_empty() {
                fetch.pending.push_back(outcome.detached);
            }
            fetch.clusters = self
                .fetch_round(&mut fetch.pending, &mut fetch.out_of_mempool)
                .await;
        }
        changes
    }

    /// Asks the node about the first round of `groups`.
    ///
    /// Each group holds txids that were last in one cluster, so that a round
    /// does not ask about the same cluster many times. The txids known to be out
    /// of the mempool are never asked about.
    async fn fetch_first_round(
        &self,
        groups: impl IntoIterator<Item = Vec<String>>,
        mut out_of_mempool: HashSet<String>,
    ) -> ClusterFetch {
        let mut pending: VecDeque<Vec<String>> = groups.into_iter().collect();
        let clusters = self.fetch_round(&mut pending, &mut out_of_mempool).await;
        ClusterFetch {
            clusters,
            pending,
            out_of_mempool,
        }
    }

    /// Asks the node about one tx of each queued group, in one batch. No tx is
    /// in two of the clusters returned.
    ///
    /// The txs of a group that its answer did not cover are queued again as two
    /// groups, so a cluster that broke into many takes few rounds, and one that
    /// is still whole is asked about once.
    async fn fetch_round(
        &self,
        pending: &mut VecDeque<Vec<String>>,
        out_of_mempool: &mut HashSet<String>,
    ) -> Vec<GetMempoolClusterModel> {
        let mut asked: Vec<String> = Vec::new();
        let mut unasked: Vec<Vec<String>> = Vec::new();
        while asked.len() < CLUSTERS_PER_ROUND {
            let Some(mut group) = pending.pop_front() else {
                break;
            };
            group.retain(|txid| !out_of_mempool.contains(txid));
            if group.is_empty() {
                continue;
            }
            asked.push(group.remove(0));
            unasked.push(group);
        }
        if asked.is_empty() {
            return Vec::new();
        }
        let replies = self.cluster_retriever.get_mempool_clusters(&asked).await;

        let mut clusters: Vec<GetMempoolClusterModel> = Vec::new();
        let mut in_round: HashSet<String> = HashSet::new();
        for (txid, reply) in asked.into_iter().zip(replies) {
            if out_of_mempool.contains(&txid) {
                continue;
            }

            let cluster = match reply {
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
            // the mempool changed between the two replies, so ask again
            if txids.iter().any(|txid| in_round.contains(txid)) {
                pending.push_back(vec![txid]);
                continue;
            }
            out_of_mempool.extend(txids.iter().cloned());
            in_round.extend(txids);
            clusters.push(cluster);
        }
        self.admit_unseen_members(&clusters);

        for mut group in unasked {
            group.retain(|txid| !out_of_mempool.contains(txid));
            let half = group.split_off(group.len().div_ceil(2));
            pending.extend([group, half].into_iter().filter(|group| !group.is_empty()));
        }
        clusters
    }

    /// The node can group a tx before its own message reaches the ledger, or
    /// after that message was lost. What the journal still holds about a tx can
    /// be newer than the node's answer, so it stands.
    fn admit_unseen_members(&self, clusters: &[GetMempoolClusterModel]) {
        let mut members: Vec<String> = clusters
            .iter()
            .flat_map(|cluster| cluster.txids().cloned())
            .collect();
        let pending_to_flush = self.mempool_ledger.last_observed_at(&members);
        members.retain(|txid| !pending_to_flush.contains_key(txid));
        self.mempool_ledger.assert_present(&members);
    }

    /// Closes the emptied clusters and writes those of one round, no two of
    /// which share a tx, all together. If that fails, each cluster is written on
    /// its own, so a bad one does not take the others with it.
    async fn write_round(
        &self,
        clusters: &[GetMempoolClusterModel],
        emptied: Vec<EmptiedCluster>,
        event_times: &mut TxEventTimes,
    ) -> UpsertOutcome {
        let mut outcome = UpsertOutcome::default();
        if clusters.is_empty() && emptied.is_empty() {
            return outcome;
        }
        match self.upsert_many(clusters, &emptied, event_times).await {
            Ok(Some(written)) => return written,
            Ok(None) => tracing::warn!("clusters changed under a round of {}", clusters.len()),
            Err(e) => tracing::error!("failed to write {} clusters: {e}", clusters.len()),
        }
        let alone = emptied
            .iter()
            .map(|emptied| (&[][..], std::slice::from_ref(emptied)))
            .chain(
                clusters
                    .iter()
                    .map(|cluster| (std::slice::from_ref(cluster), &[][..])),
            );
        for (cluster, emptied) in alone {
            match self.upsert_many(cluster, emptied, event_times).await {
                Ok(Some(written)) => outcome.merge(written),
                Ok(None) => tracing::error!("a cluster changed again under its own write"),
                Err(e) => tracing::error!("failed to write a cluster on its own: {e}"),
            }
        }
        outcome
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
                    let pending = trims.into_iter().map(|trim| trim.pending);
                    let sync_changes = partial_resync
                        .time(async {
                            let fetch = self.fetch_first_round(pending, HashSet::new()).await;
                            self.handle_fetched(fetch, Vec::new(), &mut event_times)
                                .await
                        })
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

    /// The clusters that the removed txs left empty, and the survivors of each
    /// one that only shrank.
    async fn find_shrunk(&self, removed_txids: &[String]) -> ShrunkClusters {
        let clusters = match self
            .cluster_repository
            .find_active_by_txids(removed_txids)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!("failed to look up clusters for removed txs: {e}");
                return ShrunkClusters::default();
            }
        };
        let removed: HashSet<String> = removed_txids.iter().cloned().collect();
        // A cluster's members can leave across several flushes, so this batch
        // alone cannot tell whether anyone is left; the ledger can.
        self.mempool_ledger.with_live(|live| {
            let mut emptied: Vec<Cluster> = Vec::new();
            let mut survivors: Vec<Vec<String>> = Vec::new();
            for cluster in clusters {
                if cluster.status != ClusterStatus::Active {
                    continue;
                }
                if !cluster.txids().any(|txid| removed.contains(txid)) {
                    continue;
                }
                let remaining: Vec<String> = cluster
                    .txids()
                    .filter(|txid| !removed.contains(*txid) && live.contains(*txid))
                    .cloned()
                    .collect();

                if remaining.is_empty() {
                    emptied.push(cluster);
                } else {
                    survivors.push(remaining);
                }
            }
            ShrunkClusters { emptied, survivors }
        })
    }

    /// Inserts a new cluster or updates the existing one(s) covering each group,
    /// and closes the emptied ones: all of them, or none. `None` when a stored
    /// cluster changed between the lookup and the write.
    async fn upsert_many(
        &self,
        clusters: &[GetMempoolClusterModel],
        emptied: &[EmptiedCluster],
        event_times: &mut TxEventTimes,
    ) -> RepoResult<Option<UpsertOutcome>> {
        let txids: Vec<String> = clusters
            .iter()
            .flat_map(|cluster| cluster.txids().cloned())
            .collect();
        let stored = self.cluster_repository.find_active_by_txids(&txids).await?;
        let plan = UpsertPlan::new(clusters, stored, emptied, event_times);
        if plan.writes_nothing() {
            return Ok(Some(plan.into_outcome(&[])));
        }

        let replaced: Vec<ClusterReplacement> = plan
            .regrouped
            .iter()
            .map(Regrouped::as_replacement)
            .collect();
        let closed: Vec<ClusterClosure> = plan.closures().collect();
        let Some(written) = self
            .cluster_membership_repository
            .write_many(&ClusterWrites {
                new: &plan.new,
                replaced: &replaced,
                closed: &closed,
            })
            .await?
        else {
            return Ok(None);
        };

        plan.record_writes();
        Ok(Some(plan.into_outcome(&written)))
    }

    /// Hands the post-mutation state of the touched clusters, plus the removed
    /// ids, to the change service to diff against the snapshot and publish.
    async fn publish_delta(&self, changes: ClusterDeltaSet) {
        self.cluster_delta_service
            .publish(changes.upserted.into_values(), changes.removed)
            .await;
    }
}

/// Clusters being fetched from the node.
#[derive(Default)]
pub struct ClusterFetch {
    clusters: Vec<GetMempoolClusterModel>,
    /// The groups of txids still to ask about.
    pending: VecDeque<Vec<String>>,
    out_of_mempool: HashSet<String>,
}

impl ClusterFetch {
    fn is_empty(&self) -> bool {
        self.clusters.is_empty() && self.pending.is_empty()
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

#[derive(Default)]
struct ShrunkClusters {
    emptied: Vec<Cluster>,
    survivors: Vec<Vec<String>>,
}

struct EmptiedCluster {
    cluster: Cluster,
    stamp: Stamp,
}

impl EmptiedCluster {
    fn as_closure(&self) -> ClusterClosure<'_> {
        ClusterClosure {
            current: &self.cluster,
            status: ClusterStatus::Evicted,
            closed_at: self.stamp.at,
        }
    }
}

struct UpsertPlan<'a> {
    unchanged: Vec<Cluster>,
    new: Vec<NewCluster>,
    new_stamps: Vec<Stamp>,
    regrouped: Vec<Regrouped<'a>>,
    emptied: &'a [EmptiedCluster],
}

impl<'a> UpsertPlan<'a> {
    fn new(
        clusters: &'a [GetMempoolClusterModel],
        stored: Vec<Cluster>,
        emptied: &'a [EmptiedCluster],
        event_times: &mut TxEventTimes,
    ) -> Self {
        let mut plan = Self {
            unchanged: Vec::new(),
            new: Vec::new(),
            new_stamps: Vec::new(),
            regrouped: Vec::new(),
            emptied,
        };
        let mut unclaimed = UnclaimedClusters::new(stored, emptied);

        for cluster in clusters {
            let txids: Vec<String> = cluster.txids().cloned().collect();
            let existing = unclaimed.claim(&txids);

            match existing.as_slice() {
                [] => {
                    let stamp = event_times.stamp(&txids, &[]);
                    plan.new.push(new_cluster(cluster, stamp));
                    plan.new_stamps.push(stamp);
                }
                [only] if only.chunks == cluster.chunks => plan.unchanged.extend(existing),
                _ => {
                    let group = Regrouped::new(&cluster.chunks, &txids, existing, event_times);
                    // a later group can take in what this one let go
                    event_times.record_left(&group.detached, group.stamp.at);
                    plan.regrouped.push(group);
                }
            }
        }

        plan
    }

    fn writes_nothing(&self) -> bool {
        self.new.is_empty() && self.regrouped.is_empty() && self.emptied.is_empty()
    }

    fn closures(&self) -> impl Iterator<Item = ClusterClosure<'_>> {
        let merged = self.regrouped.iter().flat_map(Regrouped::merged_closures);

        self.emptied
            .iter()
            .map(EmptiedCluster::as_closure)
            .chain(merged)
    }

    fn record_writes(&self) {
        for emptied in self.emptied {
            emptied.stamp.record_write("close");
        }
        for stamp in &self.new_stamps {
            stamp.record_write("insert");
        }
        for group in &self.regrouped {
            group.stamp.record_write("version");
        }
    }

    fn into_outcome(self, written: &[Cluster]) -> UpsertOutcome {
        let mut changes = ClusterDeltaSet::default();
        for closure in self.closures() {
            changes.mark_removed(closure.current.id);
        }
        for cluster in self.unchanged.iter().chain(written) {
            changes.mark_upserted(cluster);
        }

        UpsertOutcome {
            changes,
            detached: self
                .regrouped
                .into_iter()
                .flat_map(|group| group.detached)
                .collect(),
        }
    }
}

/// The stored clusters no group of the round has taken yet. The first group to
/// touch one takes it, and the members it leaves out are free from then on, as
/// if it had been written. So are those of an emptied cluster, back in the
/// mempool in the same flush.
struct UnclaimedClusters {
    clusters: HashMap<i64, Cluster>,
    /// More than one id when past writes left a tx in two clusters: a group
    /// that holds it takes both, which makes them one again.
    ids_by_txid: HashMap<String, Vec<i64>>,
}

impl UnclaimedClusters {
    fn new(stored: Vec<Cluster>, emptied: &[EmptiedCluster]) -> Self {
        let mut ids_by_txid: HashMap<String, Vec<i64>> = HashMap::new();
        for cluster in &stored {
            for txid in cluster.txids() {
                ids_by_txid
                    .entry(txid.clone())
                    .or_default()
                    .push(cluster.id);
            }
        }

        let clusters = stored
            .into_iter()
            .filter(|stored| emptied.iter().all(|e| e.cluster.id != stored.id))
            .map(|cluster| (cluster.id, cluster))
            .collect();

        Self {
            clusters,
            ids_by_txid,
        }
    }

    /// Takes the clusters that hold any of `txids`, the oldest first.
    fn claim(&mut self, txids: &[String]) -> Vec<Cluster> {
        let mut claimed: Vec<Cluster> = txids
            .iter()
            .filter_map(|txid| self.ids_by_txid.get(txid))
            .flatten()
            .filter_map(|id| self.clusters.remove(id))
            .collect();
        claimed.sort_by_key(|cluster| (cluster.first_seen_at, cluster.id));

        claimed
    }
}

/// Stored clusters the node now reports as one: `keep` takes its chunks and the
/// others merge into it.
struct Regrouped<'a> {
    keep: Cluster,
    merged: Vec<Cluster>,
    chunks: &'a [ClusterChunk],
    /// Members the node no longer groups here: the write unlinks them, and they
    /// need a cluster of their own.
    detached: Vec<String>,
    /// One instant for the keeper's new version and every merged close, so no
    /// member is in two clusters in between.
    stamp: Stamp,
}

impl<'a> Regrouped<'a> {
    fn new(
        chunks: &'a [ClusterChunk],
        txids: &[String],
        mut oldest_first: Vec<Cluster>,
        event_times: &TxEventTimes,
    ) -> Self {
        let members: HashSet<&String> = txids.iter().collect();
        let detached: Vec<String> = oldest_first
            .iter()
            .flat_map(Cluster::txids)
            .filter(|txid| !members.contains(*txid))
            .cloned()
            .collect();
        let stamp = event_times.stamp(txids, &oldest_first);

        Self {
            keep: oldest_first.remove(0),
            merged: oldest_first,
            chunks,
            detached,
            stamp,
        }
    }

    fn as_replacement(&self) -> ClusterReplacement<'_> {
        ClusterReplacement {
            current: &self.keep,
            chunks: self.chunks,
            created_at: self.stamp.at,
        }
    }

    fn merged_closures(&self) -> impl Iterator<Item = ClusterClosure<'_>> {
        self.merged.iter().map(|current| ClusterClosure {
            current,
            status: ClusterStatus::Merged,
            closed_at: self.stamp.at,
        })
    }
}

/// Result of one round of writes: the clusters it touched, plus the txids it unlinked
/// from their previous cluster and that still need one.
#[derive(Default)]
struct UpsertOutcome {
    changes: ClusterDeltaSet,
    detached: Vec<String>,
}

impl UpsertOutcome {
    fn merge(&mut self, other: UpsertOutcome) {
        self.changes.merge(other.changes);
        self.detached.extend(other.detached);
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
    use super::{Cluster, ClusterDeltaSet, ClusterService, ClusterStatus};
    use crate::db::Repos;
    use crate::infra::deps::Deps;
    use shared::models::GetMempoolClusterModel;
    use std::collections::{HashSet, VecDeque};
    use testkit::fixtures::{ClusterFixture, fixed_time};
    use testkit::mocks::MockClusterRetriever;

    fn service(retriever: &MockClusterRetriever) -> ClusterService<MockClusterRetriever> {
        Deps::new(
            Repos::new(testkit::postgres::inert_pool()),
            &testkit::deps::inert_clients(),
        )
        .with_cluster_retriever(retriever.clone())
        .cluster_service()
    }

    fn node(clusters: &[&[&str]]) -> MockClusterRetriever {
        MockClusterRetriever::strict(
            clusters
                .iter()
                .map(|txids| ClusterFixture::new(txids).build())
                .collect(),
        )
    }

    fn queue(groups: &[&[&str]]) -> VecDeque<Vec<String>> {
        groups
            .iter()
            .map(|group| group.iter().map(|txid| txid.to_string()).collect())
            .collect()
    }

    fn members(clusters: &[GetMempoolClusterModel]) -> Vec<Vec<&str>> {
        clusters
            .iter()
            .map(|cluster| cluster.txids().map(String::as_str).collect())
            .collect()
    }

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

    #[tokio::test]
    async fn a_round_asks_about_one_tx_of_each_group() {
        let node = node(&[&["a", "b", "c"], &["d", "e"]]);
        let mut pending = queue(&[&["a", "b", "c"], &["d", "e"]]);

        let round = service(&node)
            .fetch_round(&mut pending, &mut HashSet::new())
            .await;

        assert_eq!(members(&round), [vec!["a", "b", "c"], vec!["d", "e"]]);
        assert_eq!(node.clusters_fetched(), ["a", "d"]);
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn the_txs_an_answer_left_out_are_queued_as_two_groups() {
        let node = node(&[&["a", "b"]]);
        let mut pending = queue(&[&["a", "b", "c", "d", "e"]]);

        service(&node)
            .fetch_round(&mut pending, &mut HashSet::new())
            .await;

        assert_eq!(pending, queue(&[&["c", "d"], &["e"]]));
    }

    #[tokio::test]
    async fn a_round_never_has_a_tx_in_two_clusters() {
        // b arrived between the answer for a and the answer for b
        let node = node(&[&["a", "b"], &["a"]]);
        let mut pending = queue(&[&["a"], &["b"]]);

        let round = service(&node)
            .fetch_round(&mut pending, &mut HashSet::new())
            .await;

        assert_eq!(members(&round), [vec!["a"]]);
        assert_eq!(pending, queue(&[&["b"]]));
    }

    #[tokio::test]
    async fn an_answer_does_not_bring_back_a_tx_that_just_left() {
        let node = node(&[&["a", "left", "unseen"]]);
        let service = service(&node);
        let ledger = &service.mempool_ledger;
        ledger.assert_present(&["a".into(), "left".into()]);
        ledger.begin_flush().expect("entries").commit();
        ledger.assert_evicted("left");

        service
            .fetch_round(&mut queue(&[&["a"]]), &mut HashSet::new())
            .await;

        assert_eq!(
            ledger.clone_live_snapshot(),
            HashSet::from(["a".into(), "unseen".into()])
        );
    }

    #[tokio::test]
    async fn a_pass_ends_when_nothing_is_detached() {
        let node = node(&[&["a", "b"]]);

        service(&node).sync_clusters_for(&["a".into()], &[]).await;

        assert_eq!(node.clusters_fetched(), ["a"]);
    }
}
