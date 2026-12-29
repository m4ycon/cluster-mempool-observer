use crate::db::schema::{
    blocks, cluster_chunks, clusters, mempool_counter_samples, mempool_deltas,
    mempool_gauge_samples, system_events, transactions,
};
use diesel::prelude::*;
use shared::feerate_comparison::DiagramSegment;
use shared::models::ClusterChunk;
use shared::snapshot::JournalEntry;
use time::OffsetDateTime;

// region: blocks
#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = blocks)]
pub struct NewBlock {
    pub hash: String,
    pub height: i64,
    pub mined_at: OffsetDateTime,
    pub tx_count: i64,
    pub total_bytes: i64,
    pub total_fee: i64,
    pub difficulty: f64,
    pub created_at: OffsetDateTime,
}
// endregion: blocks

// region: transactions
#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = transactions)]
pub struct NewTransaction {
    pub txid: String,
    pub fee: Option<i64>,
    pub weight: i64,
    pub first_seen_at: OffsetDateTime,
    pub confirmed_at: Option<OffsetDateTime>,
    pub cluster_id: Option<i64>,
    pub confirmed_at_block: Option<String>,
    /// Parent txids spent by this tx. `None` means never learned; `Some(vec![])`
    /// means it spends nothing (coinbase).
    pub input_txids: Option<Vec<String>>,
}

impl NewTransaction {
    /// Placeholder for a txid we know is in the mempool but could not retrieve.
    pub fn hollow(txid: &str) -> Self {
        Self {
            txid: txid.to_string(),
            fee: None,
            weight: 0,
            first_seen_at: OffsetDateTime::now_utc(),
            confirmed_at: None,
            cluster_id: None,
            confirmed_at_block: None,
            input_txids: None,
        }
    }

    pub fn sorted_by_txid(txs: &[Self]) -> Vec<&Self> {
        let mut sorted: Vec<&Self> = txs.iter().collect();
        sorted.sort_by(|a, b| a.txid.cmp(&b.txid));
        sorted
    }
}

#[derive(Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = transactions)]
pub struct Transaction {
    pub txid: String,
    pub fee: Option<i64>,
    pub weight: i64,
    pub first_seen_at: OffsetDateTime,
    pub confirmed_at: Option<OffsetDateTime>,
    pub cluster_id: Option<i64>,
    pub confirmed_at_block: Option<String>,
    /// `diesel print-schema` reverts this to `Array<Nullable<Text>>` and must be hand-repatched.
    pub input_txids: Option<Vec<String>>,
}

impl Transaction {
    pub fn is_complete(&self) -> bool {
        StoredTxFill {
            has_parents: self.input_txids.is_some(),
            weight: self.weight,
            has_fee: self.fee.is_some(),
        }
        .backfill_needs()
        .is_none()
    }
}

/// What a stored row already carries of the data only the node can supply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Queryable)]
pub struct StoredTxFill {
    pub has_parents: bool,
    pub weight: i64,
    pub has_fee: bool,
}

impl StoredTxFill {
    /// What the row still lacks, or `None` once it is complete.
    pub fn backfill_needs(&self) -> Option<BackfillNeeds> {
        let needs = BackfillNeeds {
            parents_and_weight: !self.has_parents || self.weight == 0,
            fee: !self.has_fee,
        };
        (needs.parents_and_weight || needs.fee).then_some(needs)
    }
}

/// The parts of a row a backfill still has to fetch from the node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackfillNeeds {
    pub parents_and_weight: bool,
    pub fee: bool,
}

impl BackfillNeeds {
    pub const ALL: Self = Self {
        parents_and_weight: true,
        fee: true,
    };

    /// Named after `getrawtransaction`, the fetch that fills parents and weight.
    pub const RAW_ONLY: Self = Self {
        parents_and_weight: true,
        fee: false,
    };

    pub const FEE_ONLY: Self = Self {
        parents_and_weight: false,
        fee: true,
    };

    pub fn as_str(self) -> &'static str {
        match (self.parents_and_weight, self.fee) {
            (true, true) => "parents, weight and fee",
            (true, false) => "parents and weight",
            (false, true) => "fee",
            (false, false) => "nothing",
        }
    }
}

/// What the node answered about one row, to fill whatever the row still lacks.
#[derive(Debug, Clone)]
pub struct TxBackfill {
    pub txid: String,
    pub parents_and_weight: Option<(Vec<String>, i64)>,
    pub fee: Option<i64>,
}

/// The parts a [`TxBackfill`] filled. A part the row already had is `false`.
#[derive(Debug, Clone, PartialEq, Eq, QueryableByName)]
pub struct BackfilledParts {
    #[diesel(sql_type = diesel::sql_types::Text)]
    pub txid: String,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub parents_and_weight: bool,
    #[diesel(sql_type = diesel::sql_types::Bool)]
    pub fee: bool,
}
// endregion: transactions

// region: mempool_deltas
pub use shared::models::DeltaDirection;

/// Why a txid entered or left the mempool
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, diesel_derive_enum::DbEnum)]
#[ExistingTypePath = "crate::db::schema::sql_types::DeltaReason"]
#[DbValueStyle = "snake_case"]
pub enum DeltaReason {
    /// New tx entered the mempool
    AddMempool,
    /// Tx that was in our mempool, confirmed in a mined block
    RemoveConfirmed,
    /// Tx that was in our mempool, left without a block including it. Stays so
    /// even if it is mined later.
    RemoveEvicted,
}

impl DeltaReason {
    pub const ALL: [DeltaReason; 3] = [
        DeltaReason::AddMempool,
        DeltaReason::RemoveConfirmed,
        DeltaReason::RemoveEvicted,
    ];

    pub fn direction(self) -> DeltaDirection {
        match self {
            DeltaReason::AddMempool => DeltaDirection::Add,
            DeltaReason::RemoveConfirmed | DeltaReason::RemoveEvicted => DeltaDirection::Remove,
        }
    }

    pub fn of_entry(entry: &JournalEntry, mined: bool) -> Self {
        match entry.direction {
            DeltaDirection::Add => DeltaReason::AddMempool,
            DeltaDirection::Remove if mined && !entry.evicted => DeltaReason::RemoveConfirmed,
            DeltaDirection::Remove => DeltaReason::RemoveEvicted,
        }
    }

    pub fn with_direction(direction: DeltaDirection) -> impl Iterator<Item = DeltaReason> {
        Self::ALL
            .into_iter()
            .filter(move |reason| reason.direction() == direction)
    }
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = mempool_deltas)]
pub struct NewMempoolDelta {
    pub txid: String,
    pub reason: DeltaReason,
    pub created_at: OffsetDateTime,
}
// endregion: mempool_deltas

// region: mempool_counter_samples
#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = mempool_counter_samples)]
pub struct NewMempoolCounterSampleRow {
    pub sampled_at: OffsetDateTime,
    pub period_secs: i64,
    pub added_txs: Option<i64>,
    pub confirmed_txs: Option<i64>,
    pub evicted_txs: Option<i64>,
}

#[derive(Debug, Clone, Queryable, Selectable, QueryableByName)]
#[diesel(table_name = mempool_counter_samples)]
pub struct MempoolCounterSampleRow {
    pub sampled_at: OffsetDateTime,
    pub period_secs: i64,
    pub added_txs: Option<i64>,
    pub confirmed_txs: Option<i64>,
    pub evicted_txs: Option<i64>,
}
// endregion: mempool_counter_samples

// region: clusters
/// A cluster's lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, diesel_derive_enum::DbEnum)]
#[ExistingTypePath = "crate::db::schema::sql_types::ClusterStatus"]
#[DbValueStyle = "snake_case"]
pub enum ClusterStatus {
    /// In the mempool.
    Active,
    /// Confirmed in a mined block.
    Confirmed,
    /// Every member of the cluster has left the mempool without being confirmed.
    Evicted,
    /// This cluster has been merged into another cluster.
    Merged,
}

impl ClusterStatus {
    pub const ALL: [ClusterStatus; 4] = [
        ClusterStatus::Active,
        ClusterStatus::Confirmed,
        ClusterStatus::Evicted,
        ClusterStatus::Merged,
    ];
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = clusters)]
pub struct NewClusterRow {
    pub id: i64,
    pub total_weight: i64,
    pub total_fee: i64,
    pub first_seen_at: OffsetDateTime,
}

#[derive(Debug, Clone, Queryable, Selectable)]
#[diesel(table_name = clusters)]
pub struct ClusterRow {
    pub id: i64,
    pub status: ClusterStatus,
    /// The version whose chunks are the cluster's current state.
    pub version: i32,
    pub total_weight: i64,
    pub total_fee: i64,
    pub first_seen_at: OffsetDateTime,
    /// The block's header time (nTime), which miners set, so not a clock.
    pub confirmed_at: Option<OffsetDateTime>,
    /// When the cluster left `active`, whatever the status.
    pub closed_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Copy, QueryableByName)]
#[diesel(table_name = clusters)]
pub struct ClusterSeenRow {
    pub id: i64,
    pub first_seen_at: OffsetDateTime,
}

#[derive(Debug, Clone)]
pub struct NewCluster {
    pub chunks: Vec<ClusterChunk>,
    pub first_seen_at: OffsetDateTime,
}

/// A cluster with the chunks of its current version.
#[derive(Debug, Clone)]
pub struct Cluster {
    pub id: i64,
    pub status: ClusterStatus,
    pub version: i32,
    pub total_weight: i64,
    pub total_fee: i64,
    pub first_seen_at: OffsetDateTime,
    pub confirmed_at: Option<OffsetDateTime>,
    pub closed_at: Option<OffsetDateTime>,
    pub chunks: Vec<ClusterChunk>,
    /// When the current version took effect; `None` for a cluster read back
    /// without chunks.
    pub version_created_at: Option<OffsetDateTime>,
}

impl Cluster {
    pub fn from_row(row: ClusterRow, chunks: Vec<ClusterChunk>) -> Self {
        Self {
            id: row.id,
            status: row.status,
            version: row.version,
            total_weight: row.total_weight,
            total_fee: row.total_fee,
            first_seen_at: row.first_seen_at,
            confirmed_at: row.confirmed_at,
            closed_at: row.closed_at,
            chunks,
            version_created_at: None,
        }
    }

    pub fn txids(&self) -> impl Iterator<Item = &String> {
        self.chunks.iter().flat_map(|chunk| chunk.txids.iter())
    }
}
// endregion: clusters

// region: cluster_chunks
#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = cluster_chunks)]
pub struct NewClusterChunk {
    pub cluster_id: i64,
    pub version: i32,
    pub position: i16,
    pub fee: i64,
    pub weight: i64,
    pub txids: Vec<String>,
    pub live: bool,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Queryable, Selectable, QueryableByName)]
#[diesel(table_name = cluster_chunks)]
pub struct ClusterChunkRow {
    pub cluster_id: i64,
    pub version: i32,
    pub position: i16,
    pub fee: i64,
    pub weight: i64,
    pub txids: Vec<String>,
    pub live: bool,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, QueryableByName)]
#[diesel(table_name = cluster_chunks)]
pub struct ChunkFeeWeightRow {
    pub fee: i64,
    pub weight: i64,
}

impl From<ChunkFeeWeightRow> for DiagramSegment {
    fn from(row: ChunkFeeWeightRow) -> Self {
        Self {
            fee_sats: row.fee,
            weight: row.weight as u64,
        }
    }
}

impl From<ClusterChunkRow> for ClusterChunk {
    fn from(row: ClusterChunkRow) -> Self {
        Self {
            txids: row.txids,
            fee_sats: row.fee as u64,
            weight: row.weight as u64,
        }
    }
}
// endregion: cluster_chunks

// region: mempool_gauge_samples
#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = mempool_gauge_samples)]
pub struct NewMempoolGaugeSampleRow {
    pub sampled_at: OffsetDateTime,
    pub cluster_count: i32,
    pub clustered_tx_count: i32,
    pub mempool_tx_count: i32,
    pub total_weight: i64,
    pub total_fee: i64,
    pub feerate_diagram_missing: Option<i64>,
    pub feerate_diagram_extra: Option<i64>,
    pub feerate_diagram_node_total: Option<i64>,
}

#[derive(Debug, Clone, Queryable, Selectable, QueryableByName)]
#[diesel(table_name = mempool_gauge_samples)]
pub struct MempoolGaugeSampleRow {
    pub sampled_at: OffsetDateTime,
    pub cluster_count: i32,
    pub clustered_tx_count: i32,
    pub mempool_tx_count: i32,
    pub total_weight: i64,
    pub total_fee: i64,
    pub feerate_diagram_missing: Option<i64>,
    pub feerate_diagram_extra: Option<i64>,
    pub feerate_diagram_node_total: Option<i64>,
}
// endregion: mempool_gauge_samples

// region: system_events
#[derive(Debug, Clone, Copy, PartialEq, Eq, diesel_derive_enum::DbEnum)]
#[ExistingTypePath = "crate::db::schema::sql_types::SystemEventKind"]
#[DbValueStyle = "snake_case"]
pub enum SystemEventKind {
    ServerStarted,
    ServerStopped,
    BootstrapStarted,
    BootstrapCompleted,
    NodeConnected,
    NodeDisconnected,
    NodeVersionChanged,
}

impl SystemEventKind {
    pub const ALL: [SystemEventKind; 7] = [
        SystemEventKind::ServerStarted,
        SystemEventKind::ServerStopped,
        SystemEventKind::BootstrapStarted,
        SystemEventKind::BootstrapCompleted,
        SystemEventKind::NodeConnected,
        SystemEventKind::NodeDisconnected,
        SystemEventKind::NodeVersionChanged,
    ];
}

#[derive(Debug, Clone, Insertable)]
#[diesel(table_name = system_events)]
pub struct NewSystemEvent {
    pub kind: SystemEventKind,
    pub details: serde_json::Value,
}

#[derive(Debug, Clone, Queryable, Selectable, QueryableByName)]
#[diesel(table_name = system_events)]
pub struct SystemEventRow {
    pub id: i64,
    pub kind: SystemEventKind,
    pub details: serde_json::Value,
    pub created_at: OffsetDateTime,
}
// endregion: system_events

#[cfg(test)]
mod tests {
    use super::{
        BackfillNeeds, ClusterStatus, DeltaDirection, DeltaReason, StoredTxFill, SystemEventKind,
    };

    #[test]
    fn backfill_needs_each_part_the_row_lacks() {
        let fill = |has_parents, weight, has_fee| StoredTxFill {
            has_parents,
            weight,
            has_fee,
        };
        let needs = |parents_and_weight, fee| {
            Some(BackfillNeeds {
                parents_and_weight,
                fee,
            })
        };
        assert_eq!(fill(false, 0, false).backfill_needs(), needs(true, true));
        assert_eq!(fill(false, 561, true).backfill_needs(), needs(true, false));
        assert_eq!(fill(true, 0, true).backfill_needs(), needs(true, false));
        assert_eq!(fill(true, 561, false).backfill_needs(), needs(false, true));
        assert_eq!(fill(true, 561, true).backfill_needs(), None);
    }

    #[test]
    fn all_covers_every_variant() {
        assert_eq!(DeltaReason::ALL.len(), 3);
    }

    #[test]
    fn system_event_kind_all_covers_every_variant() {
        assert_eq!(SystemEventKind::ALL.len(), 7);
    }

    #[test]
    fn cluster_status_all_covers_every_variant() {
        assert_eq!(ClusterStatus::ALL.len(), 4);
    }

    #[test]
    fn with_direction_selects_matching_reasons() {
        let adds: Vec<DeltaReason> = DeltaReason::with_direction(DeltaDirection::Add).collect();
        assert_eq!(adds, vec![DeltaReason::AddMempool]);

        let removes: Vec<DeltaReason> =
            DeltaReason::with_direction(DeltaDirection::Remove).collect();
        assert_eq!(
            removes,
            vec![DeltaReason::RemoveConfirmed, DeltaReason::RemoveEvicted]
        );
    }
}
