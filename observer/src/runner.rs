use crate::{
    clients::Clients,
    infra::config::Config,
    retrievers::{ChainRpcRetriever, MempoolRpcRetriever},
    watchers::{
        block::BlockWatcher,
        feerate_diagram::FeerateDiagramWatcher,
        mempool::MempoolWatcher,
        node_status::NodeStatusWatcher,
        watcher_trait::{WatcherRPC, WatcherZMQ},
    },
};
use shared::snapshot::{FeerateDiagramSnapshot, MempoolLedger};
use std::time::Duration;

pub async fn run(
    config: &Config,
    clients: Clients,
    mempool_ledger: MempoolLedger,
    feerate_diagram_snapshot: FeerateDiagramSnapshot,
) {
    let mempool = MempoolWatcher::new(
        clients.zmq.clone(),
        MempoolRpcRetriever::new(clients.rpc.clone()),
        Duration::from_secs(config.mempool_backfill_interval_secs),
        mempool_ledger,
    );
    tokio::spawn(mempool.run());

    let feerate_diagram = FeerateDiagramWatcher::new(
        clients.rpc.clone(),
        config.poll_interval_secs as u32,
        feerate_diagram_snapshot,
    );
    tokio::spawn(feerate_diagram.run(clients.pubsub.clone()));

    let block = BlockWatcher::new(clients.zmq.clone());
    tokio::spawn(block.run(clients.pubsub.clone()));

    let node_status = NodeStatusWatcher::new(
        ChainRpcRetriever::new(clients.rpc.clone()),
        config.poll_interval_secs as u32,
    );
    tokio::spawn(node_status.run(clients.pubsub.clone()));
}
