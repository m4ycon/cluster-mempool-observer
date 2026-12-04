use super::custom_corepc_client::{Batch, BatchReplies, Client};
use crate::error::ObserverError;
use crate::infra::config::RpcConfig;
use shared::metrics::record_elapsed;
use std::sync::Arc;
use std::time::Instant;

/// Round trip of one RPC call, labelled by the node method it invokes, or of
/// one batch, labelled by the name its caller gives it.
const RPC_CALL_SECONDS: &str = "rpc_call_seconds";

/// Calls that failed, whether the node rejected them or the blocking task died.
/// A batch counts each failed request under its own method.
const RPC_CALL_ERRORS_TOTAL: &str = "rpc_call_errors_total";

#[derive(Clone)]
pub struct RpcClient {
    client: Arc<Client>,
}

impl RpcClient {
    pub fn new(config: &RpcConfig) -> Result<Self, ObserverError> {
        let client = Client::new(
            &format!("http://{}", config.host),
            &config.user,
            &config.pass,
        );
        Ok(Self {
            client: Arc::new(client),
        })
    }

    pub async fn call<F, T>(&self, method: &'static str, rpc_call: F) -> Result<T, ObserverError>
    where
        F: FnOnce(&Client) -> Result<T, corepc_client::client_sync::Error> + Send + 'static,
        T: Send + 'static,
    {
        let client = Arc::clone(&self.client);
        let started = Instant::now();
        let joined = tokio::task::spawn_blocking(move || rpc_call(&client)).await;

        let result = match joined {
            Ok(response) => response.map_err(|e| ObserverError::FailedToFetch(e.to_string())),
            Err(e) => Err(ObserverError::FailedToFetch(e.to_string())),
        };

        record_elapsed(RPC_CALL_SECONDS, &[("method", method)], started);
        if result.is_err() {
            metrics::counter!(RPC_CALL_ERRORS_TOTAL, "method" => method).increment(1);
        }
        result
    }

    pub async fn call_batch(
        &self,
        label: &'static str,
        batch: Batch,
    ) -> Result<BatchReplies, ObserverError> {
        let methods: Vec<&'static str> = batch.methods().collect();
        let client = Arc::clone(&self.client);
        let started = Instant::now();
        let joined = tokio::task::spawn_blocking(move || client.send_batch(&batch)).await;

        let result = match joined {
            Ok(replies) => replies.map_err(|e| ObserverError::FailedToFetch(e.to_string())),
            Err(e) => Err(ObserverError::FailedToFetch(e.to_string())),
        };

        record_elapsed(RPC_CALL_SECONDS, &[("method", label)], started);
        let failed: Vec<usize> = match &result {
            Ok(replies) => replies.failed().collect(),
            Err(_) => (0..methods.len()).collect(),
        };
        for index in failed {
            metrics::counter!(RPC_CALL_ERRORS_TOTAL, "method" => methods[index]).increment(1);
        }
        result
    }
}
