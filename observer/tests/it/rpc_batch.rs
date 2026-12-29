#![cfg(feature = "node_integration_tests")]

use corepc_client::bitcoin::Txid;
use corepc_client::bitcoin::hashes::Hash;
use observer::clients::custom_corepc_client::Batch;
use observer::error::ObserverError;
use observer::retrievers::{TransactionRetriever, TransactionRpcRetriever};
use testkit::metrics::{assert_no_series, assert_series, local_recorder};
use testkit::node::{maturate_coinbase, send_to_address, setup_node_and_rpc_client};

#[tokio::test]
async fn raw_transaction_and_mempool_entry_come_back_from_one_batch() {
    // scenario
    let (node, rpc) = setup_node_and_rpc_client();
    let node_address = node.client.new_address().expect("new address");
    maturate_coinbase(&node, &node_address);
    let txid = send_to_address(&node, &node_address);
    let retriever = TransactionRpcRetriever::new(rpc);

    // execution
    let (recorder, handle) = local_recorder();
    let guard = metrics::set_default_local_recorder(&recorder);
    let txid = txid.to_string();
    let (mut raws, mut entries) = retriever
        .get_raw_transactions_and_mempool_entries(&[&txid], &[&txid])
        .await;
    drop(guard);

    // assertion
    let raw = raws.remove(0).expect("raw tx");
    let entry = entries.remove(0).expect("mempool entry");
    assert_eq!(raw.txid, txid);
    assert_eq!(entry.txid, txid);
    assert!(!raw.input_txids.is_empty(), "a wallet send spends an input");
    assert!(entry.fee_in_sats > 0, "a wallet send pays a fee");
    assert_eq!(raw.weight, u64::from(entry.weight));

    let rendered = handle.render();
    assert_series(
        &rendered,
        r#"rpc_call_seconds_count{method="getrawtransaction+getmempoolentry"} 1"#,
    );
    assert_no_series(
        &rendered,
        r#"rpc_call_seconds_count{method="getrawtransaction"}"#,
    );
    assert_no_series(
        &rendered,
        r#"rpc_call_seconds_count{method="getmempoolentry"}"#,
    );
}

#[tokio::test]
async fn raw_transaction_and_mempool_entry_report_a_mined_tx_as_missing_in_both() {
    // scenario
    let (node, rpc) = setup_node_and_rpc_client();
    let node_address = node.client.new_address().expect("new address");
    maturate_coinbase(&node, &node_address);
    let txid = send_to_address(&node, &node_address);
    node.client
        .generate_to_address(1, &node_address)
        .expect("mine the tx");
    let retriever = TransactionRpcRetriever::new(rpc);

    // execution
    let txid = txid.to_string();
    let (mut raws, mut entries) = retriever
        .get_raw_transactions_and_mempool_entries(&[&txid], &[&txid])
        .await;

    // assertion
    for err in [raws.remove(0).err(), entries.remove(0).err()] {
        let err = err.expect("a mined tx is not in the mempool");
        assert!(
            matches!(err, ObserverError::TxNotFoundInMempool(_)),
            "expected TxNotFoundInMempool, got {err}"
        );
    }
}

#[tokio::test]
async fn a_failed_request_in_a_batch_leaves_the_others_answered() {
    // scenario
    let (node, rpc) = setup_node_and_rpc_client();
    let node_address = node.client.new_address().expect("new address");
    maturate_coinbase(&node, &node_address);
    let txid = send_to_address(&node, &node_address);

    let mut batch = Batch::default();
    let known = batch.get_mempool_entry(txid);
    let unknown = batch.get_mempool_entry(Txid::all_zeros());

    // execution
    let (recorder, handle) = local_recorder();
    let guard = metrics::set_default_local_recorder(&recorder);
    let mut replies = rpc
        .call_batch("getmempoolentry+getmempoolentry", batch)
        .await
        .expect("the batch itself goes through");
    drop(guard);

    // assertion
    assert_eq!(replies.failed().collect::<Vec<_>>(), vec![1]);
    assert!(replies.take(known).is_ok());
    let err = replies.take(unknown).expect_err("no such tx");
    assert!(
        err.to_string().contains("Transaction not in mempool"),
        "unexpected error: {err}"
    );
    assert_series(
        &handle.render(),
        r#"rpc_call_errors_total{method="getmempoolentry"} 1"#,
    );
}
