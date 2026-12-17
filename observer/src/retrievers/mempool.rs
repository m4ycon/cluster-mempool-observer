use crate::clients::rpc_client::RpcClient;
use crate::error::ObserverError;
use shared::models::{GetMempoolInfoModel, GetRawMempoolSequenceModel, GetRawMempoolVerboseModel};
use std::future::Future;

/// On-demand mempool retrievals.
pub trait MempoolRetriever: Clone + Send + Sync {
    /// Fetches the full mempool via `getrawmempool` with verbose set to true.
    fn get_raw_mempool_verbose(
        &self,
    ) -> impl Future<Output = Result<GetRawMempoolVerboseModel, ObserverError>> + Send;

    /// Fetches the mempool's txids via `getrawmempool` with mempool_sequence set to true.
    fn get_raw_mempool_sequence(
        &self,
    ) -> impl Future<Output = Result<GetRawMempoolSequenceModel, ObserverError>> + Send;

    /// Mempool state via `getmempoolinfo`.
    fn get_mempool_info(
        &self,
    ) -> impl Future<Output = Result<GetMempoolInfoModel, ObserverError>> + Send;
}

#[derive(Clone)]
pub struct MempoolRpcRetriever {
    rpc: RpcClient,
}

impl MempoolRpcRetriever {
    pub fn new(rpc: RpcClient) -> Self {
        Self { rpc }
    }
}

impl MempoolRetriever for MempoolRpcRetriever {
    async fn get_raw_mempool_verbose(&self) -> Result<GetRawMempoolVerboseModel, ObserverError> {
        let response = self
            .rpc
            .call("getrawmempoolverbose", |client| {
                client.get_raw_mempool_verbose()
            })
            .await?
            .into_model()
            .map_err(|e| ObserverError::FailedToFetch(e.to_string()))?;

        Ok(GetRawMempoolVerboseModel::from(&response))
    }

    async fn get_raw_mempool_sequence(&self) -> Result<GetRawMempoolSequenceModel, ObserverError> {
        let response = self
            .rpc
            .call("getrawmempool", |client| client.get_raw_mempool_sequence())
            .await?;

        Ok(GetRawMempoolSequenceModel {
            txids: response.txids.into_iter().collect(),
            mempool_sequence: response.mempool_sequence,
        })
    }

    async fn get_mempool_info(&self) -> Result<GetMempoolInfoModel, ObserverError> {
        let info = self
            .rpc
            .call("getmempoolinfo", |client| client.get_mempool_info())
            .await?;

        Ok(GetMempoolInfoModel {
            loaded: info.loaded,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corepc_client::bitcoin::hashes::Hash;
    use corepc_client::bitcoin::{Amount, Txid, Wtxid};
    use corepc_client::types::model::GetRawMempoolVerbose;
    use corepc_client::types::model::{MempoolEntry, MempoolEntryFees};
    use std::collections::BTreeMap;

    fn dummy_response(seed: [u8; 32], base_sat: u64) -> GetRawMempoolVerbose {
        let entry = MempoolEntry {
            vsize: Some(140),
            size: None,
            weight: Some(557),
            chunk_weight: Some(557),
            time: 1_700_000_000,
            height: 800_000,
            descendant_count: 1,
            descendant_size: 140,
            ancestor_count: 2,
            ancestor_size: 280,
            wtxid: Wtxid::from_byte_array(seed),
            fees: MempoolEntryFees {
                base: Amount::from_sat(base_sat),
                modified: Amount::from_sat(base_sat),
                ancestor: Amount::from_sat(base_sat),
                descendant: Amount::from_sat(base_sat),
                chunk: Some(Amount::from_sat(base_sat)),
            },
            depends: vec![],
            spent_by: vec![],
            bip125_replaceable: Some(true),
            unbroadcast: Some(false),
        };

        let mut map = BTreeMap::new();
        map.insert(Txid::from_byte_array(seed), entry);
        GetRawMempoolVerbose(map)
    }

    #[test]
    fn getrawmempoolverbose_model_maps_entry_fields() {
        let response = dummy_response([7u8; 32], 1234);
        let model = GetRawMempoolVerboseModel::from(&response);

        assert_eq!(model.entries.len(), 1);
        let summary = &model.entries[0];
        assert_eq!(summary.txid, Txid::from_byte_array([7u8; 32]).to_string());
        assert_eq!(summary.fee_in_sats, 1234);
        assert_eq!(summary.weight, 557);
        assert_eq!(summary.ancestor_count, 2);
        assert_eq!(summary.descendant_count, 1);
        assert_eq!(summary.time, 1_700_000_000);
        assert_eq!(summary.height, 800_000);
    }
}
