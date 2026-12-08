//! HTTP request/response DTOs served by the `api` crate, as the counterpart
//! to `ws.rs`'s websocket surface.
use crate::TS_EXPORT_DIR;
use crate::feerate_comparison::FeerateDiagramDiffUnit;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Clone, Debug, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct TransactionRef {
    pub txid: String,
    #[ts(type = "number | null")]
    pub fee: Option<i64>,
    #[ts(type = "number")]
    pub vsize: i64,
    #[serde(with = "time::serde::rfc3339")]
    #[ts(type = "string")]
    pub first_seen_at: OffsetDateTime,
    #[ts(type = "number | null")]
    pub cluster_id: Option<i64>,
    #[ts(type = "Array<string> | null")]
    pub input_txids: Option<Vec<String>>,
    pub complete: bool,
}

/// A partial-success lookup: `found` comes back in the order requested, `missing` lists
/// txids this node has no row for -- a miss is not an error, since the client already
/// holds the txid.
#[derive(Serialize, Deserialize, Clone, Debug, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct TransactionLookup {
    pub found: Vec<TransactionRef>,
    pub missing: Vec<String>,
}

/// A single `mempool_gauge_samples` column a client can request as its own series.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, TS)]
#[serde(rename_all = "kebab-case")]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub enum GaugeMetric {
    ClusterCount,
    ClusteredTxCount,
    MempoolTxCount,
    TotalVsize,
    TotalFee,
    FeerateDiagramMissingPercentage,
    FeerateDiagramExtraPercentage,
}

/// One sampled point of a single-metric series.
#[derive(Serialize, Deserialize, Debug, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct GaugePoint {
    #[serde(with = "time::serde::rfc3339")]
    #[ts(type = "string")]
    pub sampled_at: OffsetDateTime,
    /// `None` when the sample has no reading, not zero.
    #[ts(type = "number | null")]
    pub value: Option<f64>,
}

/// A single-metric projection of `mempool_gauge_samples`, at the resolution the server picked.
#[derive(Serialize, Deserialize, Debug, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct GaugeSeries {
    pub metric: GaugeMetric,
    #[ts(type = "number")]
    pub resolution_secs: i64,
    pub points: Vec<GaugePoint>,
}

/// One sampled point of `mempool_counter_samples`, carrying all three series so
/// they cannot desync -- a `None` count means that window was not measured
/// (first sample ever, or a window straddling a restart), not zero activity.
#[derive(Serialize, Deserialize, Debug, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct CounterPoint {
    #[serde(with = "time::serde::rfc3339")]
    #[ts(type = "string")]
    pub sampled_at: OffsetDateTime,
    #[ts(type = "number | null")]
    pub added_txs: Option<i64>,
    #[ts(type = "number | null")]
    pub confirmed_txs: Option<i64>,
    #[ts(type = "number | null")]
    pub evicted_txs: Option<i64>,
}

/// The full `mempool_counter_samples` projection, at the resolution the server
/// picked, with all three series bucketed on the same set of points.
#[derive(Serialize, Deserialize, Debug, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct CounterSeries {
    #[ts(type = "number")]
    pub resolution_secs: i64,
    pub points: Vec<CounterPoint>,
}

/// One point of the cumulative feerate diagram from `getmempoolfeeratediagram`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct FeerateDiagramPoint {
    #[ts(type = "number")]
    pub weight: u64,
    #[ts(type = "number")]
    pub fee_sats: i64,
}

/// Raw cumulative feerate diagram from `getmempoolfeeratediagram`, served as-is.
#[derive(Serialize, Deserialize, Default, Clone, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct MempoolFeerateDiagram {
    #[serde(with = "time::serde::rfc3339::option")]
    #[ts(type = "string | null")]
    pub sampled_at: Option<OffsetDateTime>,
    pub points: Vec<FeerateDiagramPoint>,
}

/// Our feerate diagram, rebuilt from stored chunks at the instant the node's was
/// sampled, next to the node's.
#[derive(Serialize, Deserialize, Clone, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct FeerateDiagramComparison {
    #[serde(with = "time::serde::rfc3339")]
    #[ts(type = "string")]
    pub sampled_at: OffsetDateTime,
    pub node: Vec<FeerateDiagramPoint>,
    pub ours: Vec<FeerateDiagramPoint>,
    #[ts(type = "number")]
    pub missing: u64,
    #[ts(type = "number")]
    pub extra: u64,
    #[ts(type = "number")]
    pub node_total: u64,
    pub unit: FeerateDiagramDiffUnit,
    /// Chunks only the node has, each as the index in `node`.
    pub missing_chunks: Vec<u32>,
    /// Chunks only we have, each as the index in `ours`.
    pub extra_chunks: Vec<u32>,
}

impl std::fmt::Debug for MempoolFeerateDiagram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "MempoolFeerateDiagram {{ points: {}, sampled_at: {:?} }}",
            self.points.len(),
            self.sampled_at
        )
    }
}

/// The lifecycle event kinds recorded in the `system_events` table.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub enum SystemEventKind {
    ServerStarted,
    ServerStopped,
    BootstrapStarted,
    BootstrapCompleted,
    NodeConnected,
    NodeDisconnected,
    NodeVersionChanged,
}

/// A row from the `system_events` append-only lifecycle log.
#[derive(Serialize, Deserialize, Debug, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct SystemEvent {
    #[ts(type = "number")]
    pub id: i64,
    pub kind: SystemEventKind,
    #[ts(type = "Record<string, unknown>")]
    pub details: serde_json::Value,
    #[serde(with = "time::serde::rfc3339")]
    #[ts(type = "string")]
    pub created_at: OffsetDateTime,
}

/// How far the api's startup has got, as `/health` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub enum StartupPhase {
    /// Node unreachable, still in initial block download, or still loading its mempool.
    WaitingForNode,
    /// Node is good; reconciling mempool and blocks.
    Bootstrapping,
    /// Bootstrap finished, watchers running.
    Ready,
}

/// What the node last told us, or why it did not.
#[derive(Debug, Clone, Default, Serialize, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct NodeReport {
    pub reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub blocks: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub headers: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub verification_progress: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub initial_block_download: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mempool_loaded: Option<bool>,
}

#[derive(Debug, Clone, Serialize, TS)]
#[ts(export, export_to = TS_EXPORT_DIR)]
pub struct HealthReport {
    pub ready: bool,
    pub phase: StartupPhase,
    pub node: NodeReport,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transaction_ref_distinguishes_none_from_empty_input_txids() {
        let unknown = TransactionRef {
            txid: "a".repeat(64),
            fee: None,
            vsize: 0,
            first_seen_at: OffsetDateTime::UNIX_EPOCH,
            cluster_id: None,
            complete: false,
            input_txids: None,
        };
        let coinbase = TransactionRef {
            input_txids: Some(vec![]),
            ..unknown.clone()
        };

        let unknown_value = serde_json::to_value(&unknown).unwrap();
        let coinbase_value = serde_json::to_value(&coinbase).unwrap();
        let unknown_obj = unknown_value.as_object().unwrap();

        assert!(unknown_obj.contains_key("input_txids"));
        assert_eq!(unknown_value["input_txids"], serde_json::Value::Null);
        assert!(unknown_obj.contains_key("fee"));
        assert_eq!(unknown_value["fee"], serde_json::Value::Null);
        assert!(unknown_obj.contains_key("cluster_id"));
        assert_eq!(unknown_value["cluster_id"], serde_json::Value::Null);
        assert_eq!(coinbase_value["input_txids"], serde_json::json!([]));
    }

    #[test]
    fn default_is_unsampled_and_empty() {
        let diagram = MempoolFeerateDiagram::default();

        assert_eq!(diagram.sampled_at, None);
        assert!(diagram.points.is_empty());
    }
}
