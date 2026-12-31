use crate::clients::custom_corepc_client::Batch;
use crate::clients::rpc_client::RpcClient;
use crate::error::ObserverError;
use corepc_client::bitcoin::Txid;
use corepc_client::client_sync::Error;
use shared::models::GetMempoolClusterModel;
use std::future::Future;

pub trait ClusterRetriever: Clone + Send + Sync {
    /// Fetches the cluster each transaction belongs to via one batch of
    /// `getmempoolcluster`. The results are in the order of `txids`. The node
    /// answers one request at a time, so its mempool can change between two
    /// of them.
    fn get_mempool_clusters(
        &self,
        txids: &[String],
    ) -> impl Future<Output = Vec<Result<GetMempoolClusterModel, ObserverError>>> + Send;
}

#[derive(Clone)]
pub struct ClusterRpcRetriever {
    rpc: RpcClient,
}

impl ClusterRpcRetriever {
    pub fn new(rpc: RpcClient) -> Self {
        Self { rpc }
    }
}

impl ClusterRetriever for ClusterRpcRetriever {
    async fn get_mempool_clusters(
        &self,
        txids: &[String],
    ) -> Vec<Result<GetMempoolClusterModel, ObserverError>> {
        let mut batch = Batch::default();
        let slots: Vec<_> = txids
            .iter()
            .map(|txid| {
                txid.parse::<Txid>()
                    .map(|txid| batch.get_mempool_cluster(txid))
                    .map_err(|e| ObserverError::InvalidParams(e.to_string()))
            })
            .collect();

        let mut replies = self.rpc.call_batch("getmempoolcluster_batch", batch).await;

        slots
            .into_iter()
            .map(|slot| {
                let slot = slot?;
                let response = replies
                    .as_mut()
                    .map_err(|e| e.clone())?
                    .take(slot)
                    .map_err(not_found_as_missing)?;
                GetMempoolClusterModel::try_from(response)
                    .map_err(|e| ObserverError::FailedToFetch(e.to_string()))
            })
            .collect()
    }
}

fn not_found_as_missing(e: Error) -> ObserverError {
    let message = e.to_string();
    if message.contains("Transaction not in mempool") {
        ObserverError::TxNotFoundInMempool(message)
    } else {
        ObserverError::Other(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corepc_client::bitcoin::hashes::Hash;
    use corepc_client::types::v31::{Chunk, GetMempoolCluster};
    use shared::models::ClusterChunk;

    fn txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    fn chunk(txids: &[Txid], fee_sat: u64, weight: u64) -> Chunk {
        Chunk {
            // the RPC reports chunkfee in BTC
            chunk_fee: fee_sat as f64 / 1_0000_0000.0,
            chunk_weight: weight,
            txs: txids.iter().map(Txid::to_string).collect(),
        }
    }

    fn strings(txids: &[Txid]) -> Vec<String> {
        txids.iter().map(Txid::to_string).collect()
    }

    #[test]
    fn getmempoolcluster_model_keeps_chunks_in_mining_order() {
        let (a, b, c) = (txid(1), txid(2), txid(3));
        let response = GetMempoolCluster {
            cluster_weight: 1600,
            tx_count: 3,
            chunks: vec![chunk(&[a, b], 1000, 1000), chunk(&[c], 500, 600)],
        };

        let model = GetMempoolClusterModel::try_from(response).unwrap();

        assert_eq!(model.cluster_weight, 1600);
        assert_eq!(model.tx_count, 3);
        assert_eq!(
            model.chunks,
            vec![
                ClusterChunk {
                    txids: strings(&[a, b]),
                    fee_sats: 1000,
                    weight: 1000,
                },
                ClusterChunk {
                    txids: strings(&[c]),
                    fee_sats: 500,
                    weight: 600,
                },
            ]
        );
        assert_eq!(
            model.txids().cloned().collect::<Vec<_>>(),
            strings(&[a, b, c])
        );
        assert_eq!(model.total_fee_sats(), 1500);
    }

    #[test]
    fn getmempoolcluster_model_fails_on_an_unparseable_chunk_fee_instead_of_zeroing_it() {
        let mut bad = chunk(&[txid(2)], 0, 400);
        bad.chunk_fee = -0.0001;
        let response = GetMempoolCluster {
            cluster_weight: 800,
            tx_count: 2,
            chunks: vec![chunk(&[txid(1)], 500, 400), bad],
        };

        assert!(GetMempoolClusterModel::try_from(response).is_err());
    }
}
