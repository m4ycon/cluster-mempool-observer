//! A Bitcoin Core client over [`PooledJsonRpcTransport`].
//!
//! corepc's own `Client` always sends through a transport that opens a TCP
//! connection per call and cannot be given another. Its per-method macros only
//! need a type named `Client` with a `call` method, so this module defines one
//! and invokes the macros for the RPCs the observer makes. Each macro body
//! names its types unqualified, which is why the imports below look unused.

use super::pooled_json_rpc_transport::PooledJsonRpcTransport;
use corepc_client::bitcoin::{self, Block, BlockHash, Txid};
use corepc_client::client_sync::{Error, Result};
use corepc_client::types::v31::*;
use jsonrpc::Response;
use serde_json::value::RawValue;
use std::marker::PhantomData;
use std::time::Duration;

/// Matches the timeout corepc gives its own client.
const TIMEOUT: Duration = Duration::from_secs(60);

pub struct Client {
    inner: jsonrpc::Client,
}

impl Client {
    pub fn new(url: &str, user: &str, pass: &str) -> Self {
        let transport = PooledJsonRpcTransport::new(url.into(), user.into(), pass.into(), TIMEOUT);
        Self {
            inner: jsonrpc::Client::with_transport(transport),
        }
    }

    pub fn call<T: for<'a> serde::de::Deserialize<'a>>(
        &self,
        method: &str,
        args: &[serde_json::Value],
    ) -> Result<T> {
        let raw = serde_json::value::to_raw_value(args)?;
        let req = self.inner.build_request(method, Some(&*raw));
        let resp = self.inner.send_request(req).map_err(Error::from)?;
        Ok(resp.result()?)
    }

    /// Sends every request of `batch` in one HTTP round trip. Only a transport
    /// failure fails the whole call; each request's own error waits in its slot.
    pub fn send_batch(&self, batch: &Batch) -> Result<BatchReplies> {
        let requests: Vec<_> = batch
            .calls
            .iter()
            .map(|(method, params)| self.inner.build_request(method, Some(params)))
            .collect();
        let replies = self.inner.send_batch(&requests)?;
        Ok(BatchReplies { replies })
    }
}

/// Requests to send together through [`Client::send_batch`].
#[derive(Default)]
pub struct Batch {
    calls: Vec<(&'static str, Box<RawValue>)>,
}

/// Where one request's reply sits in [`BatchReplies`], and what it decodes to.
pub struct Slot<T> {
    index: usize,
    decodes_to: PhantomData<fn() -> T>,
}

impl Batch {
    pub fn get_raw_transaction_verbose(&mut self, txid: Txid) -> Slot<GetRawTransactionVerbose> {
        self.push("getrawtransaction", &[txid.to_string().into(), true.into()])
    }

    pub fn get_mempool_entry(&mut self, txid: Txid) -> Slot<GetMempoolEntry> {
        self.push("getmempoolentry", &[txid.to_string().into()])
    }

    pub fn get_mempool_cluster(&mut self, txid: Txid) -> Slot<GetMempoolCluster> {
        self.push("getmempoolcluster", &[txid.to_string().into()])
    }

    /// The method of each request, in the order the slots index them.
    pub fn methods(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.calls.iter().map(|(method, _)| *method)
    }

    fn push<T>(&mut self, method: &'static str, args: &[serde_json::Value]) -> Slot<T> {
        // only a map with non-string keys fails to serialize, and a Value has none
        let params = serde_json::value::to_raw_value(args).expect("JSON values always serialize");
        self.calls.push((method, params));
        Slot {
            index: self.calls.len() - 1,
            decodes_to: PhantomData,
        }
    }
}

/// The replies to a [`Batch`], matched to their requests by id.
pub struct BatchReplies {
    replies: Vec<Option<Response>>,
}

impl BatchReplies {
    pub fn take<T: for<'a> serde::de::Deserialize<'a>>(&mut self, slot: Slot<T>) -> Result<T> {
        let reply = self
            .replies
            .get_mut(slot.index)
            .and_then(Option::take)
            .ok_or_else(|| Error::Returned("the node sent no reply to this request".into()))?;
        Ok(reply.result()?)
    }

    /// Indices of the requests the node answered with an error, or not at all.
    pub fn failed(&self) -> impl Iterator<Item = usize> + '_ {
        self.replies
            .iter()
            .enumerate()
            .filter(|(_, reply)| reply.as_ref().is_none_or(|r| r.error.is_some()))
            .map(|(index, _)| index)
    }
}

/// corepc's own helper of this name is crate-private, and the macros call it
/// unqualified.
fn into_json<T: serde::Serialize>(
    val: T,
) -> std::result::Result<serde_json::Value, serde_json::Error> {
    serde_json::to_value(val)
}

corepc_client::impl_client_v17__get_block_count!();
corepc_client::impl_client_v17__get_block_hash!();
corepc_client::impl_client_v29__get_block!();
corepc_client::impl_client_v17__get_blockchain_info!();
corepc_client::impl_client_v17__get_mempool_entry!();
corepc_client::impl_client_v31__get_mempool_feerate_diagram!();
corepc_client::impl_client_v17__get_mempool_info!();
corepc_client::impl_client_v17__get_network_info!();
corepc_client::impl_client_v21__get_raw_mempool!();
corepc_client::impl_client_v17__get_raw_transaction!();
