use crate::api::FeerateDiagramPoint;
use corepc_client::bitcoin::{Amount, Txid, Weight};
use corepc_client::types::model::{GetRawMempoolVerbose, MempoolEntry};
use corepc_client::types::v31::{
    GetBlockVerboseTwo, GetMempoolCluster, GetMempoolClusterError, GetMempoolFeerateDiagram,
    GetMempoolFeerateDiagramError, GetRawTransactionVerbose, RawTransactionInput,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use time::OffsetDateTime;

/// BIP141 vsize, which is what the api serves wherever storage holds weight.
pub fn vsize_from_weight(weight: i64) -> i64 {
    Weight::from_wu(weight as u64).to_vbytes_ceil() as i64
}

/// The full mempool fetched via `getrawmempool` with verbose set to true.
#[derive(Serialize, Deserialize)]
pub struct GetRawMempoolVerboseModel {
    pub entries: Vec<MempoolEntrySummary>,
}

/// A summary of a single mempool entry from `getrawmempool` verbose.
#[derive(Serialize, Deserialize)]
pub struct MempoolEntrySummary {
    pub txid: String,
    pub fee_in_sats: u64,
    pub vsize: u32,
    pub weight: u32,
    pub ancestor_count: u32,
    pub descendant_count: u32,
    pub time: u32,
    pub height: u32,
}

impl std::fmt::Debug for GetRawMempoolVerboseModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "GetRawMempoolVerboseModel {{ entries: {} }}",
            self.entries.len()
        )
    }
}

impl From<&GetRawMempoolVerbose> for GetRawMempoolVerboseModel {
    fn from(response: &GetRawMempoolVerbose) -> Self {
        let entries = response
            .0
            .iter()
            .map(|(txid, entry)| MempoolEntrySummary::new(txid, entry))
            .collect();

        Self { entries }
    }
}

impl MempoolEntrySummary {
    /// Shared by `getrawmempool` verbose and `getmempoolentry`, which return the same entry.
    pub fn new(txid: &Txid, entry: &MempoolEntry) -> Self {
        Self {
            txid: txid.to_string(),
            fee_in_sats: entry.fees.base.to_sat(),
            vsize: entry.vsize.unwrap_or_default(),
            weight: entry.weight.unwrap_or_default(),
            ancestor_count: entry.ancestor_count,
            descendant_count: entry.descendant_count,
            time: entry.time,
            height: entry.height,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct GetMempoolClusterModel {
    pub cluster_weight: u64,
    pub tx_count: u32,
    /// In mining order.
    pub chunks: Vec<ClusterChunk>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterChunk {
    /// In mining order.
    pub txids: Vec<String>,
    /// Modified fee, unlike `fees.base` stored per transaction. A chunk a
    /// block split carries the base fees of its mined txs instead.
    pub fee_sats: u64,
    /// Sigops-adjusted, unlike the raw BIP141 weight stored per transaction.
    /// A chunk a block split carries the raw weights of its mined txs instead.
    pub weight: u64,
}

impl GetMempoolClusterModel {
    pub fn txids(&self) -> impl Iterator<Item = &String> {
        self.chunks.iter().flat_map(|chunk| chunk.txids.iter())
    }

    pub fn total_fee_sats(&self) -> u64 {
        self.chunks.iter().map(|chunk| chunk.fee_sats).sum()
    }
}

impl std::fmt::Debug for GetMempoolClusterModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "GetMempoolClusterModel {{ tx_count: {}, chunks: {}, total_fee_sats: {} }}",
            self.tx_count,
            self.chunks.len(),
            self.total_fee_sats()
        )
    }
}

impl TryFrom<GetMempoolCluster> for GetMempoolClusterModel {
    type Error = GetMempoolClusterError;

    fn try_from(response: GetMempoolCluster) -> Result<Self, Self::Error> {
        let cluster = response.into_model()?;
        let chunks = cluster
            .chunks
            .into_iter()
            .map(|chunk| ClusterChunk {
                txids: chunk.txs.iter().map(Txid::to_string).collect(),
                fee_sats: chunk.chunk_fee.to_sat(),
                weight: chunk.chunk_weight,
            })
            .collect();

        Ok(Self {
            cluster_weight: cluster.cluster_weight,
            tx_count: cluster.tx_count as u32,
            chunks,
        })
    }
}

/// Fallible because the points are cumulative: defaulting an unparseable fee to
/// zero would break monotonicity and read downstream as a negative feerate. A bad
/// point fails the whole poll instead, leaving the last good diagram in place.
pub fn feerate_diagram_points(
    response: GetMempoolFeerateDiagram,
) -> Result<Vec<FeerateDiagramPoint>, GetMempoolFeerateDiagramError> {
    Ok(response
        .into_model()?
        .0
        .into_iter()
        .map(|point| FeerateDiagramPoint {
            weight: point.weight,
            fee_sats: point.fee.to_sat() as i64,
        })
        .collect())
}

#[derive(Clone, Serialize, Deserialize)]
pub struct GetBlockModel {
    pub hash: String,
    pub height: i64,
    pub mined_at: OffsetDateTime,
    /// Total block size in bytes
    pub size: i64,
    pub difficulty: f64,
    pub txs: Vec<BlockTxSummary>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BlockTxSummary {
    pub txid: String,
    pub vsize: i64,
    pub weight: i64,
    pub fee_sats: i64,
    pub input_txids: Vec<String>,
}

impl GetBlockModel {
    pub fn tx_count(&self) -> i64 {
        self.txs.len() as i64
    }

    pub fn total_fee_sats(&self) -> i64 {
        self.txs.iter().map(|tx| tx.fee_sats).sum()
    }
}

impl std::fmt::Debug for GetBlockModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "GetBlockModel {{ hash: {}, height: {}, tx_count: {} }}",
            self.hash,
            self.height,
            self.txs.len()
        )
    }
}

impl From<&GetBlockVerboseTwo> for GetBlockModel {
    fn from(response: &GetBlockVerboseTwo) -> Self {
        let mined_at = OffsetDateTime::from_unix_timestamp(response.time)
            .unwrap_or_else(|_| OffsetDateTime::now_utc());
        let txs = response
            .tx
            .iter()
            .map(|tx| BlockTxSummary {
                txid: tx.transaction.txid.clone(),
                vsize: tx.transaction.vsize as i64,
                weight: tx.transaction.weight as i64,
                fee_sats: tx
                    .fee
                    .and_then(|btc| Amount::from_btc(btc).ok())
                    .map(|amount| amount.to_sat() as i64)
                    .unwrap_or(0),
                input_txids: parent_txids(&tx.transaction.inputs),
            })
            .collect();

        Self {
            hash: response.hash.clone(),
            height: response.height,
            mined_at,
            size: response.size,
            difficulty: response.difficulty,
            txs,
        }
    }
}

fn parent_txids(inputs: &[RawTransactionInput]) -> Vec<String> {
    inputs
        .iter()
        .filter_map(|input| input.txid.clone())
        .collect()
}

/// A summary of a single transaction fetched via `getrawtransaction` verbose.
#[derive(Serialize, Deserialize)]
pub struct GetRawTransactionModel {
    pub txid: String,
    pub version: i32,
    pub lock_time: u32,
    pub vsize: u32,
    pub weight: u64,
    pub input_count: u32,
    pub input_txids: Vec<String>,
    pub output_count: u32,
    pub confirmations: u64,
    #[serde(with = "time::serde::rfc3339::option")]
    pub time: Option<OffsetDateTime>,
}

impl std::fmt::Debug for GetRawTransactionModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GetRawTransactionModel {{ txid: {} }}", self.txid)
    }
}

impl From<&GetRawTransactionVerbose> for GetRawTransactionModel {
    fn from(response: &GetRawTransactionVerbose) -> Self {
        Self {
            txid: response.txid.clone(),
            version: response.version,
            lock_time: response.lock_time,
            vsize: response.vsize as u32,
            weight: response.weight,
            input_count: response.inputs.len() as u32,
            input_txids: parent_txids(&response.inputs),
            output_count: response.outputs.len() as u32,
            confirmations: response.confirmations.unwrap_or_default(),
            time: response
                .transaction_time
                .and_then(|secs| OffsetDateTime::from_unix_timestamp(secs as i64).ok()),
        }
    }
}

/// Chain state from `getblockchaininfo`, limited to what startup readiness and
/// the health endpoint report.
#[derive(Clone, Serialize, Deserialize)]
pub struct GetBlockchainInfoModel {
    pub blocks: i64,
    pub headers: i64,
    /// Fraction between 0 and 1.
    pub verification_progress: f64,
    /// Whether the node is still in initial block download.
    pub initial_block_download: bool,
}

/// The mempool's txids from `getrawmempool`, placed among the events of ZMQ's
/// `sequence` topic.
#[derive(Debug, Clone)]
pub struct GetRawMempoolSequenceModel {
    pub txids: HashSet<String>,
    /// The number the node will give its next mempool event: every event below it
    /// is already reflected in `txids`.
    pub mempool_sequence: u64,
}

/// Mempool state from `getmempoolinfo`, limited to what startup readiness needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetMempoolInfoModel {
    /// Whether the node finished its attempt to load `mempool.dat`. The RPC
    /// server answers before that, with the mempool only partly filled.
    pub loaded: bool,
}

/// Node version from `getnetworkinfo`, limited to what node-health tracking needs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetNetworkInfoModel {
    pub version: usize,
    pub subversion: String,
}

/// Direction of a mempool residency transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaDirection {
    Add,
    Remove,
}

#[cfg(test)]
mod block_tests {
    use super::*;
    use corepc_client::types::v31::{
        CoinbaseTransaction, GetBlockVerboseTwoTransaction, GetRawTransactionVerbose,
    };

    /// A vin entry. `None` is what the node sends for a coinbase input.
    fn input(txid: Option<&str>) -> RawTransactionInput {
        RawTransactionInput {
            coinbase: txid.is_none().then(|| "00".to_string()),
            txid: txid.map(|t| t.to_string()),
            vout: Some(0),
            script_sig: None,
            txin_witness: None,
            sequence: 0xffff_ffff,
        }
    }

    fn block_tx_spending(txid: &str, parents: &[Option<&str>]) -> GetBlockVerboseTwoTransaction {
        let mut tx = block_tx(txid, 140, None);
        tx.transaction.inputs = parents.iter().map(|p| input(*p)).collect();
        tx
    }

    fn raw_tx(txid: &str, vsize: u64) -> GetRawTransactionVerbose {
        GetRawTransactionVerbose {
            in_active_chain: None,
            hex: String::new(),
            txid: txid.to_string(),
            hash: String::new(),
            size: vsize,
            vsize,
            weight: vsize * 4,
            version: 2,
            lock_time: 0,
            inputs: vec![],
            outputs: vec![],
            block_hash: None,
            confirmations: Some(1),
            transaction_time: None,
            block_time: None,
        }
    }

    fn block_tx(txid: &str, vsize: u64, fee: Option<f64>) -> GetBlockVerboseTwoTransaction {
        GetBlockVerboseTwoTransaction {
            transaction: raw_tx(txid, vsize),
            fee,
        }
    }

    fn raw_block(txs: Vec<GetBlockVerboseTwoTransaction>) -> GetBlockVerboseTwo {
        GetBlockVerboseTwo {
            hash: "block_hash".to_string(),
            confirmations: 1,
            size: 1234,
            stripped_size: None,
            weight: 4000,
            coinbase_tx: CoinbaseTransaction {
                version: 2,
                locktime: 0,
                sequence: u32::MAX,
                coinbase: String::new(),
                witness: None,
            },
            height: 850_000,
            version: 1,
            version_hex: String::new(),
            merkle_root: String::new(),
            n_tx: txs.len() as i64,
            tx: txs,
            time: 1_700_000_000,
            median_time: None,
            nonce: 0,
            bits: String::new(),
            target: String::new(),
            difficulty: 42.5,
            chain_work: String::new(),
            previous_block_hash: None,
            next_block_hash: None,
        }
    }

    #[test]
    fn maps_block_header_fields() {
        let model = GetBlockModel::from(&raw_block(vec![block_tx("a", 100, None)]));

        assert_eq!(model.hash, "block_hash");
        assert_eq!(model.height, 850_000);
        assert_eq!(model.size, 1234);
        assert_eq!(model.difficulty, 42.5);
        assert_eq!(
            model.mined_at,
            OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap()
        );
    }

    #[test]
    fn converts_fee_btc_to_sats_and_zeroes_coinbase() {
        // first tx is the coinbase (no fee -> 0), second pays 0.0001 BTC = 10_000 sats
        let model = GetBlockModel::from(&raw_block(vec![
            block_tx("coinbase", 200, None),
            block_tx("b", 140, Some(0.0001)),
        ]));

        assert_eq!(model.txs.len(), 2);
        assert_eq!(model.txs[0].txid, "coinbase");
        assert_eq!(model.txs[0].vsize, 200);
        assert_eq!(model.txs[0].fee_sats, 0);
        assert_eq!(model.txs[1].fee_sats, 10_000);
    }

    #[test]
    fn block_txs_carry_their_vsize_and_raw_weight() {
        let mut tx = block_tx("b", 140, Some(0.0001));
        tx.transaction.weight = 557;

        let model = GetBlockModel::from(&raw_block(vec![tx]));

        assert_eq!(model.txs[0].vsize, 140);
        assert_eq!(model.txs[0].weight, 557);
    }

    #[test]
    fn block_txs_carry_their_parent_txids_and_a_coinbase_carries_none() {
        let model = GetBlockModel::from(&raw_block(vec![
            block_tx_spending("coinbase", &[None]),
            block_tx_spending("b", &[Some("p1"), Some("p2")]),
        ]));

        assert!(model.txs[0].input_txids.is_empty());
        assert_eq!(model.txs[1].input_txids, vec!["p1", "p2"]);
    }

    #[test]
    fn aggregates_tx_count_and_total_fee() {
        let model = GetBlockModel::from(&raw_block(vec![
            block_tx("coinbase", 200, None),
            block_tx("b", 140, Some(0.0001)),
            block_tx("c", 150, Some(0.0002)),
        ]));

        assert_eq!(model.tx_count(), 3);
        assert_eq!(model.total_fee_sats(), 30_000);
    }
}

#[cfg(test)]
mod mempool_entry_tests {
    use super::*;
    use corepc_client::bitcoin::Wtxid;
    use corepc_client::bitcoin::hashes::Hash;
    use corepc_client::types::model::MempoolEntryFees;

    #[test]
    fn keeps_the_nodes_vsize_even_when_sigops_push_it_past_the_weight() {
        let fee = Amount::from_sat(1_000);
        let entry = MempoolEntry {
            vsize: Some(400),
            size: Some(300),
            weight: Some(561),
            chunk_weight: Some(561),
            time: 0,
            height: 0,
            descendant_count: 1,
            descendant_size: 400,
            ancestor_count: 1,
            ancestor_size: 400,
            wtxid: Wtxid::all_zeros(),
            fees: MempoolEntryFees {
                base: fee,
                modified: fee,
                ancestor: fee,
                descendant: fee,
                chunk: Some(fee),
            },
            depends: vec![],
            spent_by: vec![],
            bip125_replaceable: None,
            unbroadcast: None,
        };

        let summary = MempoolEntrySummary::new(&Txid::all_zeros(), &entry);

        assert_eq!(summary.vsize, 400);
        assert_eq!(summary.weight, 561);
    }
}

#[cfg(test)]
mod vsize_tests {
    use super::vsize_from_weight;

    #[test]
    fn vsize_rounds_a_partial_vbyte_up() {
        assert_eq!(vsize_from_weight(0), 0);
        assert_eq!(vsize_from_weight(561), 141);
        assert_eq!(vsize_from_weight(564), 141);
        assert_eq!(vsize_from_weight(565), 142);
    }
}

#[cfg(test)]
mod feerate_diagram_tests {
    use super::*;
    use corepc_client::types::v31::FeerateDiagramEntry;

    fn try_convert(
        points: Vec<(i64, f64)>,
    ) -> Result<Vec<FeerateDiagramPoint>, GetMempoolFeerateDiagramError> {
        feerate_diagram_points(GetMempoolFeerateDiagram(
            points
                .into_iter()
                .map(|(weight, fee)| FeerateDiagramEntry { weight, fee })
                .collect(),
        ))
    }

    fn convert(points: Vec<(i64, f64)>) -> Vec<FeerateDiagramPoint> {
        try_convert(points).expect("points convert")
    }

    #[test]
    fn converts_btc_fee_to_integer_sats() {
        let points = convert(vec![(441, 2.712e-05), (878, 0.03708523)]);

        assert_eq!(points[0].weight, 441);
        assert_eq!(points[0].fee_sats, 2712);
        assert_eq!(points[1].weight, 878);
        assert_eq!(points[1].fee_sats, 370_8523);
    }

    #[test]
    fn origin_point_survives_conversion() {
        let points = convert(vec![(0, 0.0)]);

        assert_eq!(points.len(), 1);
        assert_eq!(points[0].weight, 0);
        assert_eq!(points[0].fee_sats, 0);
    }

    #[test]
    fn empty_raw_array_converts_to_empty_points() {
        assert!(convert(vec![]).is_empty());
    }

    #[test]
    fn unrepresentable_fee_fails_instead_of_zeroing_the_point() {
        assert!(try_convert(vec![(441, f64::NAN)]).is_err());
        assert!(try_convert(vec![(441, -1.0)]).is_err());
    }

    #[test]
    fn negative_weight_fails_instead_of_wrapping() {
        assert!(try_convert(vec![(-1, 0.0)]).is_err());
    }
}
