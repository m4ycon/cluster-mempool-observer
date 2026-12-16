#![cfg(feature = "db_integration_tests")]

use api::db::models::{BackfillNeeds, DeltaReason, NewTransaction, Transaction};
use api::db::schema::transactions;
use api::db::{
    BlockRepository, DbPool, MempoolDeltaRepository, TRANSACTION_INSERT_CHUNK_SIZE,
    TransactionRepository,
};
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use testkit::fixtures::{
    MempoolDeltaFixture, MempoolEntryFixture, NewBlockFixture, RawTxFixture, TX_FEE, TX_WEIGHT,
    TxFixture, seed_txs,
};
use testkit::postgres::isolated_pool;
use time::OffsetDateTime;

#[tokio::test]
async fn existing_txids_finds_inserted_and_ignores_duplicates() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);

    let tx = NewTransaction::from(&RawTxFixture::new("deadbeef").build());
    let inserted = repo.insert(&tx).await.expect("insert");
    assert_eq!(inserted, 1);

    let found = repo
        .existing_txids(&["deadbeef".to_string(), "missing".to_string()])
        .await
        .expect("query existing");
    assert_eq!(found, vec!["deadbeef".to_string()]);

    // on conflict do nothing
    let again = repo.insert(&tx).await.expect("re-insert");
    assert_eq!(again, 0);
}

#[tokio::test]
async fn find_by_txids_returns_only_rows_that_exist() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);
    seed_txs(&repo, &["a", "b", "c"]).await;

    let found = repo
        .find_by_txids(&[
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
            "missing".to_string(),
        ])
        .await
        .expect("query by txids");

    let mut txids: Vec<String> = found.into_iter().map(|tx| tx.txid).collect();
    txids.sort();
    assert_eq!(
        txids,
        vec!["a".to_string(), "b".to_string(), "c".to_string()]
    );
}

#[tokio::test]
async fn find_by_txids_preserves_the_none_vs_empty_input_txids_distinction() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);

    repo.insert(&TxFixture::new("unknown").build())
        .await
        .expect("insert unknown-ancestry tx");
    repo.insert(&TxFixture::new("coinbase").with_input_txids(&[]).build())
        .await
        .expect("insert coinbase tx");
    repo.insert(&TxFixture::new("child").with_input_txids(&["p"]).build())
        .await
        .expect("insert tx with a parent");

    let found = repo
        .find_by_txids(&[
            "unknown".to_string(),
            "coinbase".to_string(),
            "child".to_string(),
        ])
        .await
        .expect("query by txids");

    let by_txid: std::collections::HashMap<String, Option<Vec<String>>> = found
        .into_iter()
        .map(|tx| (tx.txid, tx.input_txids))
        .collect();

    assert_eq!(by_txid["unknown"], None);
    assert_eq!(by_txid["coinbase"], Some(vec![]));
    assert_eq!(by_txid["child"], Some(vec!["p".to_string()]));
}

#[tokio::test]
async fn find_by_txids_on_an_empty_slice_returns_no_rows() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);
    seed_txs(&repo, &["a", "b"]).await;

    let found = repo.find_by_txids(&[]).await.expect("query empty slice");

    assert!(found.is_empty());
}

#[tokio::test]
async fn first_seen_at_is_persisted_as_our_clock() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool.clone());

    let raw = RawTxFixture::new("deadbeef")
        .with_time(Some(OffsetDateTime::UNIX_EPOCH))
        .build();
    let before = OffsetDateTime::now_utc();
    repo.insert(&NewTransaction::from(&raw))
        .await
        .expect("insert");

    let mut conn = pool.get().await.expect("conn");
    let stored: OffsetDateTime = transactions::table
        .filter(transactions::txid.eq("deadbeef"))
        .select(transactions::first_seen_at)
        .first(&mut conn)
        .await
        .expect("load first_seen_at");

    assert!(stored >= before);
}

async fn stored(repo: &TransactionRepository, txid: &str) -> Transaction {
    repo.find_by_txids(&[txid.to_string()])
        .await
        .expect("query")
        .pop()
        .expect("row exists")
}

#[tokio::test]
async fn backfill_raw_sets_parents_and_weight_and_reports_the_fee_still_owed() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);

    repo.insert(&TxFixture::new("deadbeef").build())
        .await
        .expect("insert hollow tx");

    let fill = repo
        .backfill_raw(
            "deadbeef",
            &["parent-a".to_string(), "parent-b".to_string()],
            797,
        )
        .await
        .expect("backfill raw")
        .expect("the hollow row was filled");
    assert_eq!(fill.backfill_needs(), Some(BackfillNeeds::FEE_ONLY));

    let row = stored(&repo, "deadbeef").await;
    assert_eq!(
        row.input_txids,
        Some(vec!["parent-a".to_string(), "parent-b".to_string()])
    );
    assert_eq!(row.weight, 797);
    assert_eq!(row.fee, None);
    assert!(!row.is_complete(), "incomplete while the fee is missing");
}

#[tokio::test]
async fn backfill_raw_completes_a_row_whose_fee_is_already_known() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);

    // what bootstrap writes: fee and weight from the verbose entry, no parents
    repo.insert(&NewTransaction::from(
        &MempoolEntryFixture::new("deadbeef").build(),
    ))
    .await
    .expect("insert bootstrap row");

    let fill = repo
        .backfill_raw("deadbeef", &["parent".to_string()], 200)
        .await
        .expect("backfill raw")
        .expect("the row lacking parents was filled");
    assert_eq!(fill.backfill_needs(), None);

    let row = stored(&repo, "deadbeef").await;
    assert_eq!(row.fee, Some(TX_FEE));
    assert!(row.is_complete());
}

#[tokio::test]
async fn backfill_raw_is_a_no_op_when_row_already_has_parents() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);

    repo.insert(
        &TxFixture::new("deadbeef")
            .sized()
            .with_input_txids(&["already-known"])
            .with_fee(Some(500))
            .build(),
    )
    .await
    .expect("insert confirmed tx with parents");

    let fill = repo
        .backfill_raw("deadbeef", &["late-parent".to_string()], 999)
        .await
        .expect("backfill raw");
    assert_eq!(fill, None);

    let row = stored(&repo, "deadbeef").await;
    assert_eq!(row.input_txids, Some(vec!["already-known".to_string()]));
    assert_eq!(row.weight, TX_WEIGHT);
    assert_eq!(row.fee, Some(500));
}

#[tokio::test]
async fn backfill_fee_completes_a_row_that_already_has_parents_and_weight() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);

    repo.insert(
        &TxFixture::new("deadbeef")
            .with_weight(TX_WEIGHT)
            .with_input_txids(&["parent"])
            .build(),
    )
    .await
    .expect("insert row missing only the fee");

    let fill = repo
        .backfill_fee("deadbeef", 1234)
        .await
        .expect("backfill fee")
        .expect("the row lacking a fee was filled");
    assert_eq!(fill.backfill_needs(), None);

    let row = stored(&repo, "deadbeef").await;
    assert_eq!(row.fee, Some(1234));
    assert!(row.is_complete());
}

#[tokio::test]
async fn backfill_fee_leaves_a_row_incomplete_while_its_parents_are_missing() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);

    repo.insert(&TxFixture::new("deadbeef").build())
        .await
        .expect("insert hollow tx");

    let fill = repo
        .backfill_fee("deadbeef", 1234)
        .await
        .expect("backfill fee")
        .expect("the row lacking a fee was filled");
    assert_eq!(fill.backfill_needs(), Some(BackfillNeeds::RAW_ONLY));

    let row = stored(&repo, "deadbeef").await;
    assert_eq!(row.fee, Some(1234));
    assert!(row.input_txids.is_none(), "parents are still missing");
    assert!(!row.is_complete());
}

#[tokio::test]
async fn backfill_fee_never_overwrites_a_stored_fee() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);

    repo.insert(&TxFixture::new("deadbeef").with_fee(Some(500)).build())
        .await
        .expect("insert row with a fee");

    let fill = repo
        .backfill_fee("deadbeef", 999)
        .await
        .expect("backfill fee");
    assert_eq!(fill, None);
    assert_eq!(stored(&repo, "deadbeef").await.fee, Some(500));
}

#[tokio::test]
async fn insert_many_fills_only_the_missing_fee_of_a_row_already_stored() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool);

    for seed in [
        TxFixture::new("hollow").build(),
        TxFixture::new("no_fee")
            .with_weight(TX_WEIGHT)
            .with_input_txids(&["parent"])
            .build(),
        TxFixture::new("has_fee")
            .with_fee(Some(500))
            .with_weight(TX_WEIGHT)
            .build(),
    ] {
        repo.insert(&seed).await.expect("seed row");
    }

    // what bootstrap sends: a verbose entry per live txid
    let entry = |txid: &str, fee: u64| {
        NewTransaction::from(
            &MempoolEntryFixture::new(txid)
                .with_fee_in_sats(fee)
                .with_weight(1_000)
                .build(),
        )
    };
    let written = repo
        .insert_many(&[
            entry("hollow", 10),
            entry("no_fee", 20),
            entry("has_fee", 30),
            entry("new", 40),
        ])
        .await
        .expect("insert many");
    assert_eq!(written, 3, "two fees filled, one row inserted");

    let hollow = stored(&repo, "hollow").await;
    assert_eq!(hollow.fee, Some(10));
    assert_eq!(hollow.weight, 0, "only the fee is filled");
    assert!(
        !hollow.is_complete(),
        "parents and weight are still missing"
    );

    let no_fee = stored(&repo, "no_fee").await;
    assert_eq!(no_fee.fee, Some(20));
    assert_eq!(no_fee.weight, TX_WEIGHT);
    assert!(no_fee.is_complete());

    let has_fee = stored(&repo, "has_fee").await;
    assert_eq!(has_fee.fee, Some(500));
    assert_eq!(has_fee.weight, TX_WEIGHT);

    let new = stored(&repo, "new").await;
    assert_eq!((new.fee, new.weight), (Some(40), 1_000));
}

async fn incomplete_live(repo: &TransactionRepository) -> Vec<String> {
    let mut txids = repo
        .find_incomplete_live_txids()
        .await
        .expect("find incomplete live txids");
    txids.sort();
    txids
}

async fn enter_mempool(pool: &DbPool, txids: &[&str]) {
    let deltas: Vec<_> = txids
        .iter()
        .map(|txid| MempoolDeltaFixture::added(txid).build())
        .collect();
    MempoolDeltaRepository::new(pool.clone())
        .insert_many(&deltas)
        .await
        .expect("insert adds");
}

#[tokio::test]
async fn incomplete_live_txids_agree_with_backfill_needs_for_every_stored_shape() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool.clone());

    let mut txids = Vec::new();
    for fee in [None, Some(0), Some(TX_FEE)] {
        for weight in [0, TX_WEIGHT] {
            for parents in [None, Some(&[][..]), Some(&["parent"][..])] {
                let txid = format!("{fee:?}-{weight}-{parents:?}");
                let mut tx = TxFixture::new(&txid).with_fee(fee).with_weight(weight);
                if let Some(parents) = parents {
                    tx = tx.with_input_txids(parents);
                }
                repo.insert(&tx.build()).await.expect("insert row");
                txids.push(txid);
            }
        }
    }
    let borrowed: Vec<&str> = txids.iter().map(String::as_str).collect();
    enter_mempool(&pool, &borrowed).await;

    let mut expected: Vec<String> = repo
        .find_fills_by_txids(&txids)
        .await
        .expect("find fills")
        .into_iter()
        .filter(|(_, fill)| fill.backfill_needs().is_some())
        .map(|(txid, _)| txid)
        .collect();
    expected.sort();

    assert_eq!(
        incomplete_live(&repo).await,
        expected,
        "`tx_is_incomplete` no longer matches `backfill_needs`: redefine it and refill \
         `incomplete_txids` in a new migration"
    );
}

#[tokio::test]
async fn incomplete_live_txids_drop_a_row_only_once_it_lacks_nothing() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool.clone());
    seed_txs(&repo, &["backfilled", "mined", "upserted"]).await;
    enter_mempool(&pool, &["backfilled", "mined", "upserted"]).await;

    repo.backfill_raw("backfilled", &["parent".to_string()], TX_WEIGHT)
        .await
        .expect("backfill raw");
    repo.insert_many(&[NewTransaction::from(
        &MempoolEntryFixture::new("upserted").build(),
    )])
    .await
    .expect("upsert a fee");
    assert_eq!(
        incomplete_live(&repo).await,
        ["backfilled", "mined", "upserted"],
        "each row still lacks something"
    );

    repo.backfill_fee("backfilled", TX_FEE)
        .await
        .expect("backfill fee");
    BlockRepository::new(pool.clone())
        .insert_with_transactions(
            &NewBlockFixture::new("block", 1).build(),
            &[TxFixture::new("mined")
                .sized()
                .with_input_txids(&["parent"])
                .with_confirmed_at_block("block")
                .build()],
        )
        .await
        .expect("confirm in a block");
    // the upsert only filled its fee: parents and weight are still missing
    assert_eq!(incomplete_live(&repo).await, ["upserted"]);
}

#[tokio::test]
async fn incomplete_live_txids_leave_out_a_tx_that_left_the_mempool() {
    let pool = isolated_pool().await;
    let repo = TransactionRepository::new(pool.clone());
    seed_txs(&repo, &["evicted", "live", "never_entered"]).await;
    enter_mempool(&pool, &["evicted", "live"]).await;

    MempoolDeltaRepository::new(pool)
        .insert_many(&[MempoolDeltaFixture::new("evicted", DeltaReason::RemoveEvicted).build()])
        .await
        .expect("evict");

    assert_eq!(incomplete_live(&repo).await, ["live"]);
}

#[tokio::test]
async fn insert_many_rolls_back_earlier_chunks_when_a_later_one_fails() {
    let pool = testkit::postgres::autocommit_pool().await;
    let repo = TransactionRepository::new(pool.clone());

    let batch_size = TRANSACTION_INSERT_CHUNK_SIZE + 1;
    // zero-padded so txid order matches insertion order: insert_many sorts by
    // txid, and this test needs the invalid row to land in the second chunk.
    let mut txs: Vec<NewTransaction> = (0..batch_size)
        .map(|i| TxFixture::new(&format!("atomicity-chunked-{i:04}")).build())
        .collect();
    // no `blocks` row exists for this hash, so the FK on `confirmed_at_block`
    // rejects this row -- the only row in the second chunk.
    txs.last_mut().unwrap().confirmed_at_block = Some("missing-block".to_string());

    repo.insert_many(&txs)
        .await
        .expect_err("confirmed_at_block with no matching blocks row violates the FK");

    let mut conn = pool.get().await.expect("conn");
    let count: i64 = transactions::table
        .filter(transactions::txid.like("atomicity-chunked-%"))
        .count()
        .get_result(&mut conn)
        .await
        .expect("count transactions");

    // clean up before asserting, so a failed assertion does not leave real,
    // committed rows behind for the next test to run against this slot.
    diesel::delete(transactions::table.filter(transactions::txid.like("atomicity-chunked-%")))
        .execute(&mut conn)
        .await
        .expect("clean up inserted rows");

    assert_eq!(
        count, 0,
        "a failure in the second chunk must roll back the first chunk too"
    );
}
