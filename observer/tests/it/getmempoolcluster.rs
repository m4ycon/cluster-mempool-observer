#![cfg(feature = "node_integration_tests")]

use observer::error::ObserverError;
use observer::retrievers::{
    ClusterRetriever, ClusterRpcRetriever, TransactionRetriever, TransactionRpcRetriever,
};
use testkit::node::{maturate_coinbase, send_to_address, setup_node_and_rpc_client};

#[tokio::test]
async fn getmempoolcluster_should_answer_with_the_txs_singleton_cluster() {
    // scenario
    let (node, rpc) = setup_node_and_rpc_client();
    let node_address = node.client.new_address().expect("new address");
    maturate_coinbase(&node, &node_address);
    let txid = send_to_address(&node, &node_address);
    let entry = TransactionRpcRetriever::new(rpc.clone())
        .get_mempool_entry(&txid.to_string())
        .await
        .expect("retrieve mempool entry");

    // execution
    let cluster = ClusterRpcRetriever::new(rpc)
        .get_mempool_clusters(&[txid.to_string()])
        .await
        .remove(0)
        .expect("retrieve mempool cluster");

    // assertion
    assert_eq!(cluster.tx_count, 1);
    assert_eq!(
        cluster.txids().cloned().collect::<Vec<_>>(),
        vec![txid.to_string()]
    );
    assert!(
        cluster.cluster_weight > 0,
        "cluster should carry its weight"
    );
    assert_eq!(
        cluster.total_fee_sats(),
        entry.fee_in_sats,
        "without prioritisetransaction the chunk fee is the base fee"
    );
}

#[tokio::test]
async fn getmempoolcluster_should_report_a_mined_tx_as_missing_from_the_mempool() {
    // scenario
    let (node, rpc) = setup_node_and_rpc_client();
    let node_address = node.client.new_address().expect("new address");
    maturate_coinbase(&node, &node_address);
    let txid = send_to_address(&node, &node_address);
    node.client
        .generate_to_address(1, &node_address)
        .expect("mine the tx");

    // execution
    let err = ClusterRpcRetriever::new(rpc)
        .get_mempool_clusters(&[txid.to_string()])
        .await
        .remove(0)
        .expect_err("a mined tx has no cluster");

    // assertion
    assert!(
        matches!(err, ObserverError::TxNotFoundInMempool(_)),
        "expected TxNotFoundInMempool, got {err}"
    );
}

#[tokio::test]
async fn getmempoolcluster_should_answer_a_batch_in_order_when_one_tx_is_unknown() {
    // scenario
    let (node, rpc) = setup_node_and_rpc_client();
    let node_address = node.client.new_address().expect("new address");
    maturate_coinbase(&node, &node_address);
    let txid = send_to_address(&node, &node_address).to_string();
    let unknown = "0".repeat(64);

    // execution
    let clusters = ClusterRpcRetriever::new(rpc)
        .get_mempool_clusters(&[unknown, txid.clone()])
        .await;

    // assertion
    assert_eq!(clusters.len(), 2);
    assert!(matches!(
        clusters[0],
        Err(ObserverError::TxNotFoundInMempool(_))
    ));
    let known = clusters[1].as_ref().expect("retrieve mempool cluster");
    assert_eq!(known.txids().collect::<Vec<_>>(), vec![&txid]);
}
