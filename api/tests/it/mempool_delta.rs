//! `MempoolDeltaRepository` integration tests (the live set and delta counts).
#![cfg(feature = "db_integration_tests")]

use api::db::models::DeltaReason;
use api::db::schema::mempool_deltas;
use api::db::{DbPool, MempoolDeltaRepository};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use testkit::fixtures::MempoolDeltaFixture;
use testkit::postgres::isolated_pool;
use time::{Duration, OffsetDateTime};

#[tokio::test]
async fn live_txids_follow_the_last_reason_across_batches() {
    let pool = isolated_pool().await;
    let mempool_repo = MempoolDeltaRepository::new(pool);

    // add a, add b, evict b, add c => {a, c}
    mempool_repo
        .insert_many(&[
            MempoolDeltaFixture::new("a", DeltaReason::AddMempool).build(),
            MempoolDeltaFixture::new("b", DeltaReason::AddMempool).build(),
        ])
        .await
        .expect("insert batch 1");
    mempool_repo
        .insert_many(&[
            MempoolDeltaFixture::new("b", DeltaReason::RemoveEvicted).build(),
            MempoolDeltaFixture::new("c", DeltaReason::AddMempool).build(),
        ])
        .await
        .expect("insert batch 2");

    let mut live: Vec<String> = mempool_repo
        .find_live_txids()
        .await
        .expect("find live txids")
        .into_iter()
        .collect();
    live.sort();

    assert_eq!(live, vec!["a".to_string(), "c".to_string()]);
}

#[tokio::test]
async fn live_txids_drop_a_txid_confirmed_in_the_batch_that_added_it() {
    let pool = isolated_pool().await;
    let mempool_repo = MempoolDeltaRepository::new(pool);

    // add a & b, then b is confirmed out of the mempool => {a}
    mempool_repo
        .insert_many(&[
            MempoolDeltaFixture::new("a", DeltaReason::AddMempool).build(),
            MempoolDeltaFixture::new("b", DeltaReason::AddMempool).build(),
            MempoolDeltaFixture::new("b", DeltaReason::RemoveConfirmed).build(),
        ])
        .await
        .expect("insert batch");

    let live = mempool_repo
        .find_live_txids()
        .await
        .expect("find live txids");

    assert_eq!(live, std::collections::HashSet::from(["a".to_string()]));
}

#[tokio::test]
async fn live_txids_keep_a_txid_readded_after_removal() {
    let pool = isolated_pool().await;
    let mempool_repo = MempoolDeltaRepository::new(pool);

    // a is evicted and re-enters; b re-enters and is then confirmed; c is a
    // remove with no add => {a}
    for batch in [
        [
            MempoolDeltaFixture::new("a", DeltaReason::AddMempool).build(),
            MempoolDeltaFixture::new("b", DeltaReason::AddMempool).build(),
        ],
        [
            MempoolDeltaFixture::new("a", DeltaReason::RemoveEvicted).build(),
            MempoolDeltaFixture::new("b", DeltaReason::RemoveEvicted).build(),
        ],
        [
            MempoolDeltaFixture::new("a", DeltaReason::AddMempool).build(),
            MempoolDeltaFixture::new("b", DeltaReason::AddMempool).build(),
        ],
        [
            MempoolDeltaFixture::new("b", DeltaReason::RemoveConfirmed).build(),
            MempoolDeltaFixture::new("c", DeltaReason::RemoveEvicted).build(),
        ],
    ] {
        mempool_repo
            .insert_many(&batch)
            .await
            .expect("insert batch");
    }

    let live = mempool_repo
        .find_live_txids()
        .await
        .expect("find live txids");

    assert_eq!(live, std::collections::HashSet::from(["a".to_string()]));
}

#[tokio::test]
async fn live_txids_obey_the_last_of_several_deltas_in_one_insert() {
    let pool = isolated_pool().await;
    let mempool_repo = MempoolDeltaRepository::new(pool);

    mempool_repo
        .insert_many(&[
            MempoolDeltaFixture::new("was_live", DeltaReason::AddMempool).build(),
            MempoolDeltaFixture::new("also_live", DeltaReason::AddMempool).build(),
        ])
        .await
        .expect("seed live txids");
    mempool_repo
        .insert_many(&[
            MempoolDeltaFixture::new("was_live", DeltaReason::RemoveEvicted).build(),
            MempoolDeltaFixture::new("was_live", DeltaReason::AddMempool).build(),
            MempoolDeltaFixture::new("also_live", DeltaReason::RemoveEvicted).build(),
            MempoolDeltaFixture::new("also_live", DeltaReason::AddMempool).build(),
            MempoolDeltaFixture::new("also_live", DeltaReason::RemoveConfirmed).build(),
            MempoolDeltaFixture::new("new", DeltaReason::AddMempool).build(),
            MempoolDeltaFixture::new("new", DeltaReason::RemoveEvicted).build(),
            MempoolDeltaFixture::new("new", DeltaReason::AddMempool).build(),
        ])
        .await
        .expect("insert batch");

    let live = mempool_repo
        .find_live_txids()
        .await
        .expect("find live txids");

    assert_eq!(
        live,
        std::collections::HashSet::from(["was_live".to_string(), "new".to_string()])
    );
}

#[tokio::test]
async fn live_txids_are_empty_with_no_history() {
    let pool = isolated_pool().await;
    let mempool_repo = MempoolDeltaRepository::new(pool);

    let set = mempool_repo
        .find_live_txids()
        .await
        .expect("find live txids");

    assert!(set.is_empty());
}

/// Overrides the DB-set `created_at` so the window boundary can be exercised.
async fn backdate(pool: &DbPool, txid: &str, at: OffsetDateTime) {
    let mut conn = pool.get().await.expect("conn");
    diesel::update(mempool_deltas::table.filter(mempool_deltas::txid.eq(txid)))
        .set(mempool_deltas::created_at.eq(at))
        .execute(&mut conn)
        .await
        .expect("backdate created_at");
}

#[tokio::test]
async fn count_adds_since_counts_only_in_window_adds() {
    let pool = isolated_pool().await;
    let repo = MempoolDeltaRepository::new(pool.clone());

    repo.insert_many(&[
        MempoolDeltaFixture::new("old_add", DeltaReason::AddMempool).build(),
        MempoolDeltaFixture::new("recent_add", DeltaReason::AddMempool).build(),
        MempoolDeltaFixture::new("recent_remove", DeltaReason::RemoveEvicted).build(),
    ])
    .await
    .expect("insert deltas");

    let now = OffsetDateTime::now_utc();
    backdate(&pool, "old_add", now - Duration::seconds(90)).await;
    backdate(&pool, "recent_add", now - Duration::seconds(30)).await;
    backdate(&pool, "recent_remove", now - Duration::seconds(10)).await;

    // cutoff at 60s
    let count = repo
        .count_adds_since(now - Duration::seconds(60))
        .await
        .expect("count adds");
    assert_eq!(count, 1);
}
