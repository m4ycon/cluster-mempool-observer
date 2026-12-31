#![cfg(feature = "db_integration_tests")]

//! A cluster's rows are dated by when we observed what changed it, not by when
//! the write landed: `find_active_chunks_at` rebuilds our feerate diagram at the
//! node diagram's instant, and a write dated later counts its txs as missing.

use api::db::FlushOutcome;
use api::db::models::{Cluster, ClusterStatus};
use api::db::schema::transactions;
use api::infra::deps::Deps;
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use observer::retrievers::{
    BlockRetriever, BlockRpcRetriever, ClusterRetriever, TransactionRetriever,
};
use shared::api::MempoolFeerateDiagram;
use shared::events::BlockConnectedEvent;
use shared::feerate_comparison::{DiagramComparison, DiagramSegment, FeerateDiagramDiffUnit};
use shared::models::GetMempoolClusterModel;
use shared::snapshot::TxTimes;
use std::collections::HashMap;
use testkit::deps::deps;
use testkit::fixtures::{BlockFixture, ClusterFixture, TX_FEE, TX_WEIGHT, fixed_time};
use testkit::metrics::{assert_series, capture};
use testkit::mocks::{MockBlockRetriever, MockClusterRetriever, MockTransactionRetriever};
use testkit::postgres::isolated_pool;
use time::{Duration, OffsetDateTime};

type TestDeps = Deps<MockTransactionRetriever, MockClusterRetriever, BlockRpcRetriever>;

fn t(secs: i64) -> OffsetDateTime {
    fixed_time() + Duration::seconds(secs)
}

fn ids(txids: &[&str]) -> Vec<String> {
    txids.iter().map(|txid| txid.to_string()).collect()
}

/// The node's clusters, each one by its txids.
type Groups<'a> = &'a [&'a [&'a str]];

fn node(clusters: Groups<'_>) -> Vec<GetMempoolClusterModel> {
    clusters
        .iter()
        .map(|txids| ClusterFixture::new(txids).build())
        .collect()
}

/// A container whose node answers from `retriever`, kept by the caller so a
/// test can change the node's answer between passes.
fn setup(pool: api::db::DbPool, retriever: &MockClusterRetriever) -> TestDeps {
    deps(pool)
        .with_transaction_retriever(MockTransactionRetriever::default())
        .with_cluster_retriever(retriever.clone())
}

/// One sync pass after a flush, as the reconciler runs it: `observed` is when
/// the batch last saw each txid.
async fn flush(
    deps: &TestDeps,
    added: &[&str],
    evicted: &[&str],
    observed: &[(&str, OffsetDateTime)],
) {
    deps.mempool_ledger.assert_absent(&ids(evicted));
    let observed: TxTimes = observed
        .iter()
        .map(|(txid, at)| (txid.to_string(), *at))
        .collect();
    let service = deps.cluster_service();
    let fetch = service.fetch_clusters(&ids(added), &ids(evicted)).await;
    service
        .sync_clusters_after_flush(
            fetch,
            &FlushOutcome {
                new_txids: Vec::new(),
                existing: Vec::new(),
                confirmed: Vec::new(),
                evicted: ids(evicted),
            },
            observed,
        )
        .await;
}

async fn cluster_of<TR, CR, BR>(deps: &Deps<TR, CR, BR>, txid: &str) -> Cluster
where
    TR: TransactionRetriever,
    CR: ClusterRetriever,
    BR: BlockRetriever,
{
    deps.repos
        .cluster
        .find_by_txid(txid)
        .await
        .expect("lookup")
        .unwrap_or_else(|| panic!("no cluster holds {txid}"))
}

async fn cluster_by_id(deps: &TestDeps, id: i64) -> Cluster {
    deps.repos
        .cluster
        .find_by_ids(&[id])
        .await
        .expect("load")
        .pop()
        .expect("cluster exists")
}

#[tokio::test]
async fn a_new_cluster_is_dated_when_its_last_member_was_observed() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a", "b"], &["c"]]));
    let deps = setup(pool, &retriever);

    flush(
        &deps,
        &["a", "b", "c"],
        &[],
        &[("a", t(1)), ("b", t(3)), ("c", t(2))],
    )
    .await;

    let ab = cluster_of(&deps, "a").await;
    assert_eq!(
        ab.first_seen_at,
        t(3),
        "the node grouped them once b arrived"
    );
    assert_eq!(ab.version_created_at, Some(t(3)));
    let c = cluster_of(&deps, "c").await;
    assert_eq!((c.first_seen_at, c.version_created_at), (t(2), Some(t(2))));
}

#[tokio::test]
async fn a_grown_cluster_takes_its_new_version_when_the_newcomer_was_observed() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a"]]));
    let deps = setup(pool, &retriever);
    flush(&deps, &["a"], &[], &[("a", t(1))]).await;

    retriever.set_clusters(node(&[&["a", "b"]]));
    flush(&deps, &["b"], &[], &[("b", t(5))]).await;

    let cluster = cluster_of(&deps, "b").await;
    assert_eq!(cluster.version, 2);
    assert_eq!(cluster.version_created_at, Some(t(5)));
    assert_eq!(cluster.first_seen_at, t(1), "first seen does not move");
}

#[tokio::test]
async fn a_merge_closes_the_merged_cluster_when_the_keeper_takes_its_new_version() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a"], &["b"]]));
    let deps = setup(pool, &retriever);
    flush(&deps, &["a", "b"], &[], &[("a", t(1)), ("b", t(2))]).await;
    let merged = cluster_of(&deps, "b").await.id;

    retriever.set_clusters(node(&[&["a", "b", "c"]]));
    flush(&deps, &["c"], &[], &[("c", t(6))]).await;

    let keeper = cluster_of(&deps, "c").await;
    assert_eq!(keeper.first_seen_at, t(1), "the oldest cluster is kept");
    assert_eq!(keeper.version_created_at, Some(t(6)));
    let merged = cluster_by_id(&deps, merged).await;
    assert_eq!(merged.status, ClusterStatus::Merged);
    assert_eq!(
        merged.closed_at,
        Some(t(6)),
        "closed at the keeper's new version, so b is never in both or neither"
    );
}

#[tokio::test]
async fn an_evicted_cluster_closes_when_its_last_member_was_seen_leaving() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a", "b"], &["c"]]));
    let deps = setup(pool, &retriever);
    flush(
        &deps,
        &["a", "b", "c"],
        &[],
        &[("a", t(1)), ("b", t(1)), ("c", t(1))],
    )
    .await;
    let c = cluster_of(&deps, "c").await.id;

    retriever.set_clusters(node(&[&["a"]]));
    flush(&deps, &[], &["b", "c"], &[("b", t(4)), ("c", t(7))]).await;

    let shrunk = cluster_of(&deps, "a").await;
    assert_eq!(shrunk.version, 2);
    assert_eq!(shrunk.txids().cloned().collect::<Vec<_>>(), ids(&["a"]));
    assert_eq!(
        shrunk.version_created_at,
        Some(t(4)),
        "the cluster lost b when b was seen leaving"
    );
    let emptied = cluster_by_id(&deps, c).await;
    assert_eq!(emptied.status, ClusterStatus::Evicted);
    assert_eq!(emptied.closed_at, Some(t(7)));
}

#[tokio::test]
async fn a_member_this_pass_did_not_observe_dates_the_write_when_it_lands() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a", "unseen"]]));
    let deps = setup(pool, &retriever);
    let before = OffsetDateTime::now_utc();

    flush(&deps, &["a"], &[], &[("a", t(1))]).await;

    let cluster = cluster_of(&deps, "a").await;
    let at = cluster.version_created_at.expect("dated");
    assert_ne!(at, t(1), "the node's group holds a tx newer than the batch");
    assert!(
        at >= before - Duration::minutes(1), // "unseen" caused that
        "dated {at}, far before the write; fixed_time is {}",
        t(0)
    );
}

#[tokio::test]
async fn a_new_version_is_never_dated_before_the_current_one() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a"]]));
    let deps = setup(pool, &retriever);
    flush(&deps, &["a"], &[], &[("a", t(10))]).await;

    retriever.set_clusters(node(&[&["a", "b"]]));
    // b's sighting predates the version it joins, as a late-flushed batch can
    flush(&deps, &["b"], &[], &[("b", t(5))]).await;

    let cluster = cluster_of(&deps, "b").await;
    assert_eq!(cluster.version, 2);
    assert_eq!(cluster.version_created_at, Some(t(10)));
}

#[tokio::test]
async fn a_tx_detached_from_its_cluster_gets_its_own_when_it_left() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a", "b"]]));
    let deps = setup(pool, &retriever);
    flush(&deps, &["a", "b"], &[], &[("a", t(1)), ("b", t(1))]).await;

    // c spends b only, so the node splits a off
    retriever.set_clusters(node(&[&["b", "c"], &["a"]]));
    flush(&deps, &["c"], &[], &[("c", t(3))]).await;

    let bc = cluster_of(&deps, "c").await;
    assert_eq!(bc.version_created_at, Some(t(3)));
    let a = cluster_of(&deps, "a").await;
    assert_ne!(a.id, bc.id);
    assert_eq!(
        (a.first_seen_at, a.version_created_at),
        (t(3), Some(t(3))),
        "a left the old group at the instant c's arrival regrouped it"
    );
}

#[tokio::test]
async fn the_pending_members_of_a_partly_mined_cluster_regroup_at_the_blocks_arrival() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a", "b"]]));
    let deps = setup(pool, &retriever);
    flush(&deps, &["a", "b"], &[], &[("a", t(1)), ("b", t(1))]).await;
    let mined = cluster_of(&deps, "a").await.id;

    retriever.set_clusters(node(&[&["b"]]));
    deps.cluster_service()
        .confirm_mined(
            &ids(&["a"]),
            &HashMap::from([("a".to_string(), TX_FEE)]),
            &HashMap::from([("a".to_string(), TX_WEIGHT)]),
            t(8),
            Some(t(9)),
        )
        .await;

    let trimmed = cluster_by_id(&deps, mined).await;
    assert_eq!(trimmed.status, ClusterStatus::Confirmed);
    assert_eq!(trimmed.closed_at, Some(t(9)));
    let b = cluster_of(&deps, "b").await;
    assert_eq!(
        (b.first_seen_at, b.version_created_at),
        (t(9), Some(t(9))),
        "b left the mined cluster when the block arrived"
    );
}

/// A tick in flight when the block arrived can date the version it writes
/// after the arrival: the pending members must not leave that version before
/// it took effect, or they sit in two clusters in between.
#[tokio::test]
async fn pending_members_never_leave_a_version_written_after_the_block_arrived() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["m"], &["p"]]));
    let deps = setup(pool, &retriever);
    flush(&deps, &["m", "p"], &[], &[("m", t(1)), ("p", t(2))]).await;
    // `unseen` is not in the batch, so the merge is dated when it lands
    retriever.set_clusters(node(&[&["m", "p", "y", "unseen"]]));
    flush(&deps, &["y"], &[], &[("y", t(5))]).await;

    retriever.set_clusters(node(&[&["p", "y", "unseen"]]));
    deps.cluster_service()
        .confirm_mined(
            &ids(&["m"]),
            &HashMap::from([("m".to_string(), TX_FEE)]),
            &HashMap::from([("m".to_string(), TX_WEIGHT)]),
            t(9),
            Some(t(10)),
        )
        .await;

    assert_eq!(
        ours_at(&deps, t(15)).await,
        node_segments(&[&["p"]]),
        "until the merge took effect p is in its own cluster only"
    );
}

/// The node's feerate diagram for the given groups, each one chunk as
/// `ClusterFixture` builds it.
fn node_segments(groups: Groups<'_>) -> Vec<DiagramSegment> {
    groups
        .iter()
        .map(|txids| DiagramSegment {
            fee_sats: TX_FEE * txids.len() as i64,
            weight: TX_WEIGHT as u64 * txids.len() as u64,
        })
        .collect()
}

async fn ours_at(deps: &TestDeps, at: OffsetDateTime) -> Vec<DiagramSegment> {
    deps.repos
        .cluster
        .find_active_chunks_at(at)
        .await
        .expect("rebuild")
        .into_iter()
        .map(DiagramSegment::from)
        .collect()
}

/// Every write lands after every instant checked here, as it does when a
/// held gate delays the flush, so only the stamps can put a tx where the
/// node had it. A tx counted in two clusters would show up as extra.
#[tokio::test]
async fn the_rebuild_matches_the_node_at_every_instant_of_a_dated_history() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a"], &["b"]]));
    let deps = setup(pool, &retriever);

    flush(&deps, &["a", "b"], &[], &[("a", t(10)), ("b", t(20))]).await;
    // c joins both: a merge
    retriever.set_clusters(node(&[&["a", "b", "c"]]));
    flush(&deps, &["c"], &[], &[("c", t(30))]).await;
    // b is evicted, which splits a and c apart
    retriever.set_clusters(node(&[&["a"], &["c"]]));
    flush(&deps, &[], &["b"], &[("b", t(40))]).await;
    // a block mines c at its arrival
    deps.cluster_service()
        .confirm_mined(
            &ids(&["c"]),
            &HashMap::from([("c".to_string(), TX_FEE)]),
            &HashMap::from([("c".to_string(), TX_WEIGHT)]),
            t(45),
            Some(t(50)),
        )
        .await;

    let history: [(i64, Groups); 6] = [
        (0, &[]),
        (10, &[&["a"]]),
        (20, &[&["a"], &["b"]]),
        (30, &[&["a", "b", "c"]]),
        (40, &[&["a"], &["c"]]),
        (50, &[&["a"]]),
    ];
    let unit = FeerateDiagramDiffUnit::ChunkCount;
    for at in (5..=55).step_by(5) {
        let groups = history
            .iter()
            .rev()
            .find(|(from, _)| *from <= at)
            .map(|(_, groups)| *groups)
            .expect("history starts at 0");
        let node_points = DiagramSegment::to_points(&node_segments(groups));
        let comparison = DiagramComparison::new(&node_points, &ours_at(&deps, t(at)).await);
        assert_eq!(
            (comparison.missing(unit), comparison.extra(unit)),
            (0, 0),
            "at t+{at}s the node had {groups:?}"
        );
    }
}

/// The node can group a tx the poller saw after the batch was taken: the
/// cluster still dates from that sighting, which the next flush carries.
#[tokio::test]
async fn a_member_the_next_flush_carries_dates_the_cluster_at_its_sighting() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a", "x"]]));
    let deps = setup(pool, &retriever);
    deps.mempool_ledger.assert_present(&ids(&["a"]));
    let batch = deps.mempool_ledger.begin_flush().expect("journalled");
    let outcome = deps
        .repos
        .mempool_ledger
        .write_batch(batch.entries(), &|| false)
        .await
        .expect("write batch")
        .expect("not preempted");
    let observed = batch.last_observed_at();
    batch.commit();

    deps.mempool_ledger.assert_present(&ids(&["x"]));
    let x_seen = micros(deps.mempool_ledger.last_observed_at(&ids(&["x"]))["x"]);
    let service = deps.cluster_service();
    let fetch = service.fetch_clusters(&ids(&["a"]), &[]).await;
    service
        .sync_clusters_after_flush(fetch, &outcome, observed)
        .await;
    deps.mempool_reconciler().tick().await;

    let cluster = cluster_of(&deps, "x").await;
    assert_eq!(
        (cluster.version, cluster.first_seen_at),
        (1, x_seen),
        "dated when x was seen, and the next flush left it alone"
    );
}

/// Postgres keeps microseconds.
fn micros(at: OffsetDateTime) -> OffsetDateTime {
    at.replace_nanosecond(at.nanosecond() / 1_000 * 1_000)
        .expect("in range")
}

async fn first_seen_at(pool: &api::db::DbPool, txid: &str) -> OffsetDateTime {
    let mut conn = pool.get().await.expect("conn");
    transactions::table
        .filter(transactions::txid.eq(txid))
        .select(transactions::first_seen_at)
        .first(&mut conn)
        .await
        .expect("tx row")
}

/// The flush a block held back writes later, yet every row it writes is dated
/// by the polling that saw the tx while the block was being applied.
#[tokio::test]
async fn txs_polled_while_a_block_is_applied_keep_their_sighting_through_the_late_flush() {
    let pool = isolated_pool().await;
    let block = BlockFixture::new("block-hash", 1)
        .with_txs(&[("mined", 500)])
        .build();
    let (blocks, pause) = MockBlockRetriever::with_blocks(vec![block]).pausing();
    let retriever = MockClusterRetriever::strict(node(&[&["a"]]));
    let deps = deps(pool.clone())
        .with_cluster_retriever(retriever.clone())
        .with_block_retriever(blocks);
    let reconciler = deps.mempool_reconciler();
    deps.mempool_ledger.assert_present(&ids(&["a"]));
    reconciler.tick().await;

    let block_service = deps.block_service();
    let applying = tokio::spawn(async move {
        block_service
            .apply_block(BlockConnectedEvent::new("block-hash"))
            .await
            .expect("apply block");
    });
    pause.wait_entered().await;

    // the polling keeps running while the block holds the gate
    deps.mempool_ledger.assert_present(&ids(&["b", "c"]));
    retriever.set_clusters(node(&[&["a", "b"], &["c"]]));
    let observed: TxTimes = deps
        .mempool_ledger
        .begin_flush()
        .expect("journalled")
        .last_observed_at()
        .into_iter()
        .map(|(txid, at)| (txid, micros(at)))
        .collect();
    reconciler.tick().await;
    assert_eq!(
        deps.mempool_ledger.pending_len(),
        2,
        "the block holds the flush back"
    );

    pause.release();
    applying.await.expect("apply_block panicked");
    reconciler.tick().await;

    assert_eq!(first_seen_at(&pool, "b").await, observed["b"]);
    assert_eq!(first_seen_at(&pool, "c").await, observed["c"]);
    let ab = cluster_of(&deps, "b").await;
    assert_eq!(ab.version, 2);
    assert_eq!(ab.version_created_at, Some(observed["b"]));
    let c = cluster_of(&deps, "c").await;
    assert_eq!(
        (c.first_seen_at, c.version_created_at),
        (observed["c"], Some(observed["c"]))
    );
}

/// The gauge's own path: a node diagram sampled between a sighting and the
/// late write that records it compares equal to our rebuild.
#[tokio::test]
async fn a_sample_between_a_sighting_and_its_late_write_finds_nothing_missing() {
    let pool = isolated_pool().await;
    let retriever = MockClusterRetriever::strict(node(&[&["a"]]));
    let deps = setup(pool, &retriever);
    let now = OffsetDateTime::now_utc();

    flush(&deps, &["a"], &[], &[("a", now - Duration::seconds(50))]).await;
    retriever.set_clusters(node(&[&["a", "b"]]));
    flush(&deps, &["b"], &[], &[("b", now - Duration::seconds(40))]).await;

    let samples: [(i64, Groups); 2] = [(45, &[&["a"]]), (30, &[&["a", "b"]])];
    for (age, groups) in samples {
        deps.feerate_diagram_snapshot.store(MempoolFeerateDiagram {
            sampled_at: Some(now - Duration::seconds(age)),
            points: DiagramSegment::to_points(&node_segments(groups)),
        });
        deps.gauge_sample_service().sample().await;
        let comparison = deps.feerate_comparison_snapshot.get().expect("a reading");
        assert_eq!(comparison.sampled_at, now - Duration::seconds(age));
        assert_eq!(
            (comparison.missing, comparison.extra),
            (0, 0),
            "{age}s ago the node had {groups:?}"
        );
    }
}

/// The rows no longer show how late a write landed, so the lag goes to a
/// histogram instead, and a write nothing explains is counted on its own.
#[test]
fn a_write_records_its_lag_or_that_nothing_explained_it() {
    let rendered = capture(async {
        let pool = isolated_pool().await;
        let retriever = MockClusterRetriever::strict(node(&[&["a"], &["x", "flushed"]]));
        let deps = setup(pool, &retriever);
        // live, already flushed, and in no cluster: nothing dates it
        deps.mempool_ledger.assert_present(&ids(&["flushed"]));
        deps.mempool_ledger
            .begin_flush()
            .expect("journalled")
            .commit();
        flush(&deps, &["a", "x"], &[], &[("a", t(1)), ("x", t(1))]).await;
        retriever.set_clusters(node(&[&["a", "b"]]));
        flush(&deps, &["b"], &[], &[("b", t(2))]).await;
        // a second answer with nothing new is not a write
        flush(&deps, &["b"], &[], &[("b", t(3))]).await;
        retriever.set_clusters(node(&[]));
        flush(&deps, &[], &["a", "b"], &[("a", t(4)), ("b", t(4))]).await;
    });

    assert_series(
        &rendered,
        r#"cluster_write_lag_seconds_count{path="insert"} 1"#,
    );
    assert_series(
        &rendered,
        r#"cluster_write_lag_seconds_count{path="version"} 1"#,
    );
    assert_series(
        &rendered,
        r#"cluster_write_lag_seconds_count{path="close"} 1"#,
    );
    assert_series(
        &rendered,
        r#"cluster_write_fallback_total{path="insert"} 1"#,
    );
}
