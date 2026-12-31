#![cfg(all(feature = "db_integration_tests", feature = "node_integration_tests"))]

use api::db::schema::cluster_chunks;
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use std::collections::HashSet;
use testkit::deps::deps_for_node;
use testkit::fixtures::seed_txs;
use testkit::node::{send_to_address, setup_node_with_args};
use testkit::postgres::isolated_pool;

#[tokio::test]
async fn cluster_sync_of_a_fresh_mempool_clusters_every_tx() {
    const TXS: usize = 12;

    // TXS mature coinbases and no spending of unconfirmed change, so each send
    // spends a coinbase of its own and stays a singleton
    let node = setup_node_with_args(&["-spendzeroconfchange=0"]);
    let address = node.client.new_address().expect("new address");
    node.client
        .generate_to_address(100 + TXS, &address)
        .expect("mature one coinbase per tx");
    let txids: Vec<String> = (0..TXS)
        .map(|_| send_to_address(&node, &address).to_string())
        .collect();

    let pool = isolated_pool().await;
    let deps = deps_for_node(pool.clone(), &node);
    let seeded: Vec<&str> = txids.iter().map(String::as_str).collect();
    seed_txs(&deps.repos.transaction, &seeded).await;

    deps.cluster_service().sync_clusters_for(&txids, &[]).await;

    let mut conn = pool.get().await.expect("conn");
    let clustered: HashSet<String> = cluster_chunks::table
        .filter(cluster_chunks::live.eq(true))
        .select(cluster_chunks::txids)
        .load::<Vec<String>>(&mut conn)
        .await
        .expect("load live chunks")
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(clustered, txids.into_iter().collect::<HashSet<_>>());
}
