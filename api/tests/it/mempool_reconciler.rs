#![cfg(feature = "db_integration_tests")]

//! `MempoolReconciler` is the single writer of `mempool_deltas` (step 3 of
//! `docs/plano-mempool-ledger.md`). These tests drive it directly through the
//! `MempoolLedger` it consumes, never through a generator -- that wiring is
//! step 4.

use api::db::models::{BackfillNeeds, ClusterStatus, DeltaReason, NewTransaction};
use api::db::schema::{mempool_deltas, transactions};
use api::db::{MempoolLedgerRepository, TRANSACTION_INSERT_CHUNK_SIZE};
use api::infra::deps::Deps;
use diesel::prelude::*;
use diesel_async::RunQueryDsl;
use futures::StreamExt;
use observer::retrievers::{BlockRetriever, ClusterRetriever, TransactionRetriever};
use shared::events::MempoolDeltaEvent;
use shared::models::DeltaDirection;
use shared::snapshot::JournalEntry;
use shared::subjects::Subject;
use testkit::deps::deps;
use testkit::fixtures::{
    ClusterFixture, MempoolEntryFixture, NewBlockFixture, RawTxFixture, TX_WEIGHT, TxFixture,
    fixed_time,
};
use testkit::mocks::{MockClusterRetriever, MockTransactionRetriever};
use testkit::postgres::isolated_pool;

/// Drains every txid currently queued for backfill, with what it needs, in
/// FIFO order.
fn drain_enqueued<TR: TransactionRetriever, CR: ClusterRetriever, BR: BlockRetriever>(
    deps: &Deps<TR, CR, BR>,
) -> Vec<(String, BackfillNeeds)> {
    let mut rx = deps
        .tx_backfill_queue
        .take_receiver()
        .expect("receiver taken exactly once");
    let mut queued = Vec::new();
    while let Ok(req) = rx.try_recv() {
        queued.push((req.txid, req.needs));
    }
    queued
}

/// All `mempool_deltas` rows for `txid`, oldest first -- `id` order is the
/// journal order, which is what the ordering-trap tests below assert on.
async fn delta_reasons_in_order(pool: &api::db::DbPool, txid: &str) -> Vec<DeltaReason> {
    let mut conn = pool.get().await.expect("checkout connection");
    mempool_deltas::table
        .filter(mempool_deltas::txid.eq(txid))
        .order(mempool_deltas::id.asc())
        .select(mempool_deltas::reason)
        .load(&mut conn)
        .await
        .expect("load deltas")
}

fn base_deps(
    pool: api::db::DbPool,
) -> Deps<MockTransactionRetriever, MockClusterRetriever, observer::retrievers::BlockRpcRetriever> {
    deps(pool)
        .with_transaction_retriever(MockTransactionRetriever::default())
        .with_cluster_retriever(MockClusterRetriever::default())
}

#[tokio::test]
async fn one_add_writes_a_row_a_hollow_tx_and_enqueues_backfill() {
    let pool = isolated_pool().await;
    let deps = base_deps(pool.clone());
    let reconciler = deps.mempool_reconciler();

    deps.mempool_ledger.assert_present(&["a".to_string()]);
    reconciler.tick().await;

    assert_eq!(
        delta_reasons_in_order(&pool, "a").await,
        vec![DeltaReason::AddMempool]
    );

    let mut conn = pool.get().await.expect("checkout connection");
    let rows: Vec<(Option<Vec<String>>, Option<i64>)> = transactions::table
        .filter(transactions::txid.eq("a"))
        .select((transactions::input_txids, transactions::fee))
        .load(&mut conn)
        .await
        .expect("load transactions");
    assert_eq!(
        rows,
        vec![(None, None)],
        "a hollow row, parents and fee unknown"
    );

    assert_eq!(
        drain_enqueued(&deps),
        vec![("a".to_string(), BackfillNeeds::ALL)]
    );
    assert_eq!(deps.mempool_ledger.pending_len(), 0);
}

#[tokio::test]
async fn add_of_a_tx_that_already_exists_writes_no_new_tx_row_and_enqueues_nothing() {
    let pool = isolated_pool().await;
    let deps = base_deps(pool.clone());

    deps.repos
        .transaction
        .insert(
            &TxFixture::new("known")
                .sized()
                .with_input_txids(&["parent"])
                .build(),
        )
        .await
        .expect("seed complete tx");

    let reconciler = deps.mempool_reconciler();
    deps.mempool_ledger.assert_present(&["known".to_string()]);
    reconciler.tick().await;

    assert_eq!(
        delta_reasons_in_order(&pool, "known").await,
        vec![DeltaReason::AddMempool]
    );

    let mut conn = pool.get().await.expect("checkout connection");
    let row_count: i64 = transactions::table
        .filter(transactions::txid.eq("known"))
        .count()
        .get_result(&mut conn)
        .await
        .expect("count transactions");
    assert_eq!(row_count, 1, "no second row for the already-known tx");

    assert!(
        drain_enqueued(&deps).is_empty(),
        "an already-complete tx needs no backfill"
    );
}

#[tokio::test]
async fn add_of_a_tx_whose_row_is_still_incomplete_enqueues_backfill_of_the_missing_parts() {
    let pool = isolated_pool().await;
    let deps = base_deps(pool.clone());

    // hollow: e.g. written by a cluster sync that saw the tx before its own add
    let hollow = NewTransaction::hollow("hollow");
    // fee and weight but no parents: what bootstrap writes from a verbose entry
    let no_parents = NewTransaction::from(&MempoolEntryFixture::new("no_parents").build());
    let no_weight = TxFixture::new("no_weight")
        .with_fee(Some(500))
        .with_input_txids(&["parent"])
        .build();
    // parents and weight from an earlier raw fetch, fee never learned
    let no_fee = TxFixture::new("no_fee")
        .with_weight(TX_WEIGHT)
        .with_input_txids(&["parent"])
        .build();
    deps.repos
        .transaction
        .insert_many(&[hollow, no_parents, no_weight, no_fee])
        .await
        .expect("seed incomplete txs");

    let reconciler = deps.mempool_reconciler();
    let txids = ["hollow", "no_parents", "no_weight", "no_fee"].map(String::from);
    deps.mempool_ledger.assert_present(&txids);
    reconciler.tick().await;

    let mut enqueued = drain_enqueued(&deps);
    enqueued.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        enqueued,
        vec![
            ("hollow".to_string(), BackfillNeeds::ALL),
            ("no_fee".to_string(), BackfillNeeds::FEE_ONLY),
            ("no_parents".to_string(), BackfillNeeds::RAW_ONLY),
            ("no_weight".to_string(), BackfillNeeds::RAW_ONLY),
        ]
    );
}

#[tokio::test]
async fn remove_reason_follows_confirmed_at_and_each_reason_closes_its_cluster() {
    let pool = isolated_pool().await;
    let deps = deps(pool.clone())
        .with_transaction_retriever(MockTransactionRetriever::default())
        .with_cluster_retriever(MockClusterRetriever::with_clusters(vec![
            ClusterFixture::new(&["confirmed_tx"]).build(),
            ClusterFixture::new(&["evicted_tx"]).build(),
        ]));
    let reconciler = deps.mempool_reconciler();

    // both enter and get their own single-tx cluster
    deps.mempool_ledger
        .assert_present(&["confirmed_tx".to_string(), "evicted_tx".to_string()]);
    reconciler.tick().await;

    // the block path confirms one of them before it leaves the mempool
    let mut confirmed = NewTransaction::from(&RawTxFixture::new("confirmed_tx").build());
    confirmed.confirmed_at = Some(fixed_time());
    confirmed.confirmed_at_block = Some("blk".to_string());
    deps.repos
        .block
        .insert_with_transactions(&NewBlockFixture::new("blk", 1).build(), &[confirmed])
        .await
        .expect("confirm tx");

    deps.mempool_ledger
        .assert_absent(&["confirmed_tx".to_string(), "evicted_tx".to_string()]);
    reconciler.tick().await;

    assert_eq!(
        delta_reasons_in_order(&pool, "confirmed_tx").await,
        vec![DeltaReason::AddMempool, DeltaReason::RemoveConfirmed]
    );
    assert_eq!(
        delta_reasons_in_order(&pool, "evicted_tx").await,
        vec![DeltaReason::AddMempool, DeltaReason::RemoveEvicted]
    );

    // the block's own cluster confirmation never ran here, so the flush that
    // records the confirmed removal closes that cluster as confirmed
    let confirmed_cluster = deps
        .repos
        .cluster
        .find_by_txid("confirmed_tx")
        .await
        .expect("query")
        .expect("cluster exists");
    assert_eq!(confirmed_cluster.status, ClusterStatus::Confirmed);
    assert_eq!(confirmed_cluster.confirmed_at, Some(fixed_time()));

    let evicted_cluster = deps
        .repos
        .cluster
        .find_by_txid("evicted_tx")
        .await
        .expect("query")
        .expect("cluster exists");
    assert_eq!(evicted_cluster.status, ClusterStatus::Evicted);
}

/// #7: a replaced tx whose original a miner takes anyway left because of the
/// replacement, whichever of the flush and the block lands first.
#[tokio::test]
async fn a_tx_the_node_evicted_stays_evicted_when_a_block_mines_it_before_the_flush() {
    let pool = isolated_pool().await;
    let deps = base_deps(pool.clone());
    let reconciler = deps.mempool_reconciler();
    deps.mempool_ledger
        .assert_present(&["replaced".to_string()]);
    reconciler.tick().await;

    // ZMQ can ensure this was evicted and not confirmed, although it can be confirmed later
    deps.mempool_ledger.assert_evicted("replaced");

    let mut mined = NewTransaction::from(&RawTxFixture::new("replaced").build());
    mined.confirmed_at = Some(fixed_time());
    mined.confirmed_at_block = Some("blk".to_string());
    deps.repos
        .block
        .insert_with_transactions(&NewBlockFixture::new("blk", 1).build(), &[mined])
        .await
        .expect("confirm tx");
    reconciler.tick().await;

    assert_eq!(
        delta_reasons_in_order(&pool, "replaced").await,
        vec![DeltaReason::AddMempool, DeltaReason::RemoveEvicted]
    );
}

#[tokio::test]
async fn add_then_remove_within_one_tick_is_written_in_that_order() {
    let pool = isolated_pool().await;
    // strict, unlike base_deps: this tick's own sync_clusters_for asks the
    // retriever about "t" again after the batch commits, and by then "t" is
    // absent
    let deps = base_deps(pool.clone()).with_cluster_retriever(MockClusterRetriever::strict(vec![]));
    let reconciler = deps.mempool_reconciler();

    deps.mempool_ledger.assert_present(&["t".to_string()]);
    deps.mempool_ledger.assert_absent(&["t".to_string()]);
    reconciler.tick().await;

    assert_eq!(
        delta_reasons_in_order(&pool, "t").await,
        vec![DeltaReason::AddMempool, DeltaReason::RemoveEvicted],
        "must land in journal order, not grouped by direction"
    );
    assert_eq!(deps.mempool_ledger.pending_len(), 0);
}

#[tokio::test]
async fn remove_then_add_within_one_tick_is_written_in_that_order() {
    let pool = isolated_pool().await;
    let deps = base_deps(pool.clone());
    let reconciler = deps.mempool_reconciler();

    deps.mempool_ledger.assert_present(&["t".to_string()]);
    reconciler.tick().await; // commits the initial Add

    // both will be written in the same tick, but the Remove must be first in the journal
    deps.mempool_ledger.assert_absent(&["t".to_string()]);
    deps.mempool_ledger.assert_present(&["t".to_string()]);
    reconciler.tick().await;

    assert_eq!(
        delta_reasons_in_order(&pool, "t").await,
        vec![
            DeltaReason::AddMempool,
            DeltaReason::RemoveEvicted,
            DeltaReason::AddMempool,
        ],
        "must land in journal order: Remove before the re-Add, not the other way round"
    );
    assert_eq!(deps.mempool_ledger.pending_len(), 0);
}

#[tokio::test]
async fn the_journal_is_empty_after_a_successful_tick() {
    let pool = isolated_pool().await;
    let deps = base_deps(pool.clone());
    let reconciler = deps.mempool_reconciler();

    deps.mempool_ledger
        .assert_present(&["a".to_string(), "b".to_string()]);
    assert!(deps.mempool_ledger.pending_len() > 0);

    reconciler.tick().await;

    assert_eq!(deps.mempool_ledger.pending_len(), 0);
}

#[tokio::test]
async fn remove_then_add_within_one_tick_publishes_the_txid_in_neither_list() {
    let pool = isolated_pool().await;
    let deps = base_deps(pool.clone());
    let reconciler = deps.mempool_reconciler();

    deps.mempool_ledger.assert_present(&["x".to_string()]);
    reconciler.tick().await; // commits the initial add; x is resident

    let delta_stream = deps
        .pubsub
        .subscribe::<MempoolDeltaEvent>(Subject::MempoolDelta)
        .await;
    futures::pin_mut!(delta_stream);

    deps.mempool_ledger.assert_absent(&["x".to_string()]);
    deps.mempool_ledger.assert_present(&["x".to_string()]);
    reconciler.tick().await;

    let event = tokio::time::timeout(std::time::Duration::from_millis(200), delta_stream.next())
        .await
        .expect("event published within timeout")
        .expect("stream not closed");

    assert!(
        !event.added.contains(&"x".to_string()) && !event.removed.contains(&"x".to_string()),
        "x never actually changed residency across the batch: {event:?}"
    );
}

/// The chunk loops must sit inside `write_batch`'s transaction, not around it.
/// A refactor that opened one transaction per chunk would still pass every test
/// above -- they all fit in a single chunk -- and would only come apart in
/// production, on the first batch big enough to split, leaving `mempool_deltas`
/// rows whose `transactions` rows were never written.
#[tokio::test]
async fn a_failure_in_the_second_chunk_rolls_back_the_first_and_the_deltas() {
    // Autocommit, unlike the isolated pool the other tests use: the rollback
    // being asserted has to be write_batch's own, not a test transaction's.
    let pool = testkit::postgres::autocommit_pool().await;
    let repo = MempoolLedgerRepository::new(pool.clone());

    let entries: Vec<JournalEntry> = (0..=TRANSACTION_INSERT_CHUNK_SIZE)
        .map(|i| JournalEntry {
            txid: format!("chunk-atomicity-{i}"),
            direction: DeltaDirection::Add,
            evicted: false,
            observed_at: time::OffsetDateTime::now_utc(),
        })
        .collect();

    // A sequence, not a row count: sequences ignore transaction visibility, so
    // the 1001st insert trips regardless of which chunk the hasher put a txid
    // in. `distinct_txids` iterates a HashSet, so the order is not ours to pick.
    {
        let mut conn = pool.get().await.expect("checkout connection");
        diesel::sql_query("CREATE SEQUENCE chunk_atomicity_counter")
            .execute(&mut conn)
            .await
            .expect("create sequence");
        diesel::sql_query(format!(
            "CREATE FUNCTION chunk_atomicity_guard() RETURNS trigger AS $$ \
             BEGIN \
               IF nextval('chunk_atomicity_counter') > {TRANSACTION_INSERT_CHUNK_SIZE} THEN \
                 RAISE EXCEPTION 'second chunk rejected'; \
               END IF; \
               RETURN NEW; \
             END $$ LANGUAGE plpgsql"
        ))
        .execute(&mut conn)
        .await
        .expect("create guard function");
        diesel::sql_query(
            "CREATE TRIGGER chunk_atomicity_trigger BEFORE INSERT ON transactions \
             FOR EACH ROW WHEN (NEW.txid LIKE 'chunk-atomicity-%') \
             EXECUTE FUNCTION chunk_atomicity_guard()",
        )
        .execute(&mut conn)
        .await
        .expect("create trigger");
    }

    let result = repo.write_batch(&entries, &|| false).await;

    let mut conn = pool.get().await.expect("checkout connection");
    let tx_count: i64 = transactions::table
        .filter(transactions::txid.like("chunk-atomicity-%"))
        .count()
        .get_result(&mut conn)
        .await
        .expect("count transactions");
    let delta_count: i64 = mempool_deltas::table
        .filter(mempool_deltas::txid.like("chunk-atomicity-%"))
        .count()
        .get_result(&mut conn)
        .await
        .expect("count deltas");

    // Tear down before asserting: on a real pool a failed assertion would
    // otherwise leave the trigger armed for whatever runs in this slot next.
    for stmt in [
        "DROP TRIGGER chunk_atomicity_trigger ON transactions",
        "DROP FUNCTION chunk_atomicity_guard",
        "DROP SEQUENCE chunk_atomicity_counter",
    ] {
        diesel::sql_query(stmt)
            .execute(&mut conn)
            .await
            .expect("tear down guard");
    }
    diesel::delete(transactions::table.filter(transactions::txid.like("chunk-atomicity-%")))
        .execute(&mut conn)
        .await
        .expect("clean up transactions");
    diesel::delete(mempool_deltas::table.filter(mempool_deltas::txid.like("chunk-atomicity-%")))
        .execute(&mut conn)
        .await
        .expect("clean up deltas");

    assert!(result.is_err(), "the guarded insert must surface its error");
    assert_eq!(
        tx_count, 0,
        "a failure in the second chunk must roll back the rows the first one wrote"
    );
    assert_eq!(
        delta_count, 0,
        "and the mempool_deltas rows written before it, or the log claims txids no \
         transactions row backs"
    );
}

#[tokio::test]
async fn a_preempted_write_batch_leaves_nothing_behind_whichever_check_trips() {
    let pool = isolated_pool().await;
    let repo = MempoolLedgerRepository::new(pool.clone());
    let entries: Vec<JournalEntry> = [
        ("preempt-add-1", DeltaDirection::Add),
        ("preempt-add-2", DeltaDirection::Add),
        ("preempt-gone-1", DeltaDirection::Remove),
    ]
    .into_iter()
    .map(|(txid, direction)| JournalEntry {
        txid: txid.to_string(),
        direction,
        evicted: false,
        observed_at: fixed_time(),
    })
    .collect();

    // Trips at the n-th check and stays tripped, as the gate does once a block
    // arrives. Walks n upward until the batch finally commits, so every check,
    // the last one before commit included, gets its turn to roll back.
    let mut trips_at = 0;
    loop {
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let preempted = || checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= trips_at;
        let written = repo
            .write_batch(&entries, &preempted)
            .await
            .expect("write_batch");

        let mut conn = pool.get().await.expect("checkout connection");
        let deltas: i64 = mempool_deltas::table
            .filter(mempool_deltas::txid.like("preempt-%"))
            .count()
            .get_result(&mut conn)
            .await
            .expect("count deltas");
        let txs: i64 = transactions::table
            .filter(transactions::txid.like("preempt-%"))
            .count()
            .get_result(&mut conn)
            .await
            .expect("count transactions");

        if written.is_some() {
            assert_eq!(
                trips_at, 5,
                "one check before each of this batch's four statements, and one before commit"
            );
            assert_eq!((deltas, txs), (3, 2), "once nothing trips, the batch lands");
            break;
        }
        assert_eq!(
            (deltas, txs),
            (0, 0),
            "preempted at check {trips_at}, yet rows survived the rollback"
        );
        trips_at += 1;
    }
}

#[tokio::test]
async fn a_new_tx_row_is_first_seen_when_its_first_add_was_observed() {
    let pool = isolated_pool().await;
    let repo = MempoolLedgerRepository::new(pool.clone());
    let deps = base_deps(pool.clone());
    deps.repos
        .transaction
        .insert(&TxFixture::new("known").sized().build())
        .await
        .expect("seed tx");
    let entry = |txid: &str, direction, secs| JournalEntry {
        txid: txid.to_string(),
        direction,
        evicted: false,
        observed_at: fixed_time() + time::Duration::seconds(secs),
    };

    repo.write_batch(
        &[
            entry("returning", DeltaDirection::Add, 1),
            entry("returning", DeltaDirection::Remove, 2),
            entry("returning", DeltaDirection::Add, 3),
            entry("known", DeltaDirection::Add, 4),
        ],
        &|| false,
    )
    .await
    .expect("write batch")
    .expect("not preempted");

    let mut conn = pool.get().await.expect("checkout connection");
    let first_seen = |txid: &'static str| {
        transactions::table
            .filter(transactions::txid.eq(txid))
            .select(transactions::first_seen_at)
    };
    let returning: time::OffsetDateTime = first_seen("returning")
        .get_result(&mut conn)
        .await
        .expect("returning row");
    assert_eq!(returning, fixed_time() + time::Duration::seconds(1));
    let known: time::OffsetDateTime = first_seen("known")
        .get_result(&mut conn)
        .await
        .expect("known row");
    assert_ne!(
        known,
        fixed_time() + time::Duration::seconds(4),
        "a row that already existed keeps its first_seen_at"
    );
}
