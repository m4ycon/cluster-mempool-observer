#![cfg(feature = "node_integration_tests")]

use observer::clients::Clients;
use observer::infra::config::Config;
use observer::runner::run;
use shared::models::DeltaDirection;
use shared::snapshot::{FeerateDiagramSnapshot, JournalEntry, MempoolLedger};
use std::time::Duration;
use testkit::config::{get_config_with_rpc_config, get_config_with_zmq};
use testkit::node::{
    BitcoinD, maturate_coinbase, send_to_address, setup_node, setup_node_with_zmq,
};
use testkit::wait::wait_for;
use tokio::task::JoinHandle;

fn start(config: Config) -> (MempoolLedger, JoinHandle<()>) {
    let clients = Clients::new(&config).expect("init node clients");
    let ledger = MempoolLedger::default();
    let runner = tokio::spawn({
        let ledger = ledger.clone();
        async move { run(&config, clients, ledger, FeerateDiagramSnapshot::default()).await }
    });
    (ledger, runner)
}

async fn wait_until_live(ledger: &MempoolLedger, txid: &str) {
    wait_for(Duration::from_secs(10), || async {
        ledger.contains(txid).then_some(())
    })
    .await
    .unwrap_or_else(|| panic!("ledger should hold {txid}"));
}

fn send(node: &BitcoinD) -> String {
    let address = node.client.new_address().expect("new address");
    send_to_address(node, &address).to_string()
}

fn journal_of(ledger: &MempoolLedger, txid: &str) -> Vec<(DeltaDirection, bool)> {
    let batch = ledger.begin_flush().expect("entries queued");
    batch
        .entries()
        .iter()
        .filter(|entry| entry.txid == txid)
        .map(|entry: &JournalEntry| (entry.direction, entry.evicted))
        .collect()
}

/// A running watcher past its first snapshot, with the next one an hour away: from
/// here on, only the stream can change the ledger.
async fn follow_stream() -> (BitcoinD, MempoolLedger, JoinHandle<()>) {
    let (node, zmq) = setup_node_with_zmq();
    maturate_coinbase(&node, &node.client.new_address().expect("new address"));
    let before_subscribing = send(&node);

    let (ledger, runner) = start(Config {
        mempool_backfill_interval_secs: 3600,
        ..get_config_with_zmq(&node, zmq)
    });
    wait_until_live(&ledger, &before_subscribing).await;
    (node, ledger, runner)
}

#[tokio::test]
async fn a_replaced_tx_leaves_as_evicted_and_its_replacement_enters() {
    let (node, ledger, runner) = follow_stream().await;

    let original = send(&node);
    wait_until_live(&ledger, &original).await;
    let bumped: serde_json::Value = node
        .client
        .call("bumpfee", &[original.as_str().into()])
        .expect("bump fee");
    let replacement = bumped["txid"].as_str().expect("replacement txid");
    wait_until_live(&ledger, replacement).await;

    assert_eq!(
        journal_of(&ledger, &original),
        vec![(DeltaDirection::Add, false), (DeltaDirection::Remove, true)]
    );
    runner.abort();
}

#[tokio::test]
async fn the_stream_does_not_remove_a_mined_tx() {
    let (node, ledger, runner) = follow_stream().await;

    let mined = send(&node);
    wait_until_live(&ledger, &mined).await;
    let address = node.client.new_address().expect("new address");
    node.client
        .generate_to_address(1, &address)
        .expect("mine 1 block");
    // the stream keeps order, so once this one is in, the block has been seen
    wait_until_live(&ledger, &send(&node)).await;

    assert_eq!(
        journal_of(&ledger, &mined),
        vec![(DeltaDirection::Add, false)],
        "the block path is what removes it, as confirmed"
    );
    runner.abort();
}

#[tokio::test]
async fn without_a_stream_the_snapshots_still_feed_the_ledger() {
    let node = setup_node();
    maturate_coinbase(&node, &node.client.new_address().expect("new address"));

    let (ledger, runner) = start(get_config_with_rpc_config(&node));

    wait_until_live(&ledger, &send(&node)).await;
    runner.abort();
}
