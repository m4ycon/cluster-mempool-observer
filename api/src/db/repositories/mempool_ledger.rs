use super::RepoResult;
use crate::db::instrument::query;
use crate::db::models::{DeltaReason, StoredTxFill};
use crate::db::pool::DbPool;
use crate::db::schema::sql_types;
use diesel::prelude::*;
use diesel::sql_types::{Array, BigInt, Bool, Text, Timestamptz};
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use shared::snapshot::JournalEntry;
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;

const REPO_LABEL: &str = "mempool_ledger";

/// How many entries one statement writes. A block that arrives during a flush
/// can only interrupt it between two statements, so the more entries in each,
/// the longer the block waits.
const ENTRIES_PER_PREEMPTION_CHECK: usize = 1000;

#[derive(Clone)]
pub struct MempoolLedgerRepository {
    pool: DbPool,
}

impl MempoolLedgerRepository {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    /// Writes one journal batch: an `mempool_deltas` row per entry, plus hollow
    /// `transactions` rows for adds not already stored.
    ///
    /// `preempted` is asked before every statement and once more before commit.
    /// Once it says yes, the batch is rolled back and `None` returned: a block
    /// arrived mid-flush, so the removals were classified before its
    /// `confirmed_at` landed and may be labelled evicted when they were mined.
    pub async fn write_batch(
        &self,
        entries: &[JournalEntry],
        preempted: &(dyn Fn() -> bool + Sync),
    ) -> RepoResult<Option<FlushOutcome>> {
        if entries.is_empty() {
            return Ok(Some(FlushOutcome::default()));
        }

        query(&self.pool, REPO_LABEL, "write_batch", async |conn| {
            let written = conn
                .transaction::<_, diesel::result::Error, _>(async |conn| {
                    let outcome = write_entries(conn, entries, preempted).await?;
                    bail_if(preempted)?;
                    Ok(outcome)
                })
                .await;
            match written {
                Ok(outcome) => Ok(Some(outcome)),
                Err(diesel::result::Error::RollbackTransaction) => Ok(None),
                Err(e) => Err(e),
            }
        })
        .await
    }
}

fn bail_if(preempted: &(dyn Fn() -> bool + Sync)) -> Result<(), diesel::result::Error> {
    if preempted() {
        return Err(diesel::result::Error::RollbackTransaction);
    }
    Ok(())
}

/// One `mempool_deltas` row per journal entry, and a hollow `transactions` row
/// for every added txid with no row yet.
async fn write_entries(
    conn: &mut AsyncPgConnection,
    entries: &[JournalEntry],
    preempted: &(dyn Fn() -> bool + Sync),
) -> Result<FlushOutcome, diesel::result::Error> {
    let mut outcome = FlushOutcome::default();
    let mut seen: HashSet<(&str, DeltaReason)> = HashSet::new();
    for chunk in entries.chunks(ENTRIES_PER_PREEMPTION_CHECK) {
        bail_if(preempted)?;
        let rows: HashMap<String, ExistingTxRow> = write_chunk(conn, chunk)
            .await?
            .into_iter()
            .map(|row| (row.txid.clone(), row))
            .collect();

        for entry in chunk {
            let row = rows.get(&entry.txid);
            let reason = DeltaReason::of_entry(entry, row.is_some_and(|row| row.mined));
            if seen.insert((&entry.txid, reason)) {
                outcome.record(&entry.txid, reason, row);
            }
        }
    }
    Ok(outcome)
}

/// Returns the rows the chunk's txids already had.
async fn write_chunk(
    conn: &mut AsyncPgConnection,
    chunk: &[JournalEntry],
) -> Result<Vec<ExistingTxRow>, diesel::result::Error> {
    let txids: Vec<&str> = chunk.iter().map(|entry| entry.txid.as_str()).collect();
    let observed_at: Vec<OffsetDateTime> = chunk.iter().map(|entry| entry.observed_at).collect();
    // only the statement knows which txids are mined, so each entry brings both answers
    let if_mined: Vec<DeltaReason> = chunk
        .iter()
        .map(|entry| DeltaReason::of_entry(entry, true))
        .collect();
    let if_not_mined: Vec<DeltaReason> = chunk
        .iter()
        .map(|entry| DeltaReason::of_entry(entry, false))
        .collect();

    // rows go in by txid, as every other insert of several txs does, so two of
    // them cannot deadlock; "C" is the order of `NewTransaction::sorted_by_txid`
    diesel::sql_query(
        "WITH entry AS ( \
             SELECT * FROM unnest($1, $2, $3, $4) WITH ORDINALITY \
                 AS e(txid, if_mined, if_not_mined, observed_at, n) \
         ), existing AS ( \
             SELECT t.txid, t.input_txids IS NOT NULL AS has_parents, t.weight, \
                    t.fee IS NOT NULL AS has_fee, t.confirmed_at IS NOT NULL AS mined \
               FROM (SELECT DISTINCT txid FROM entry) e \
               JOIN transactions t ON t.txid = e.txid \
         ), delta AS ( \
             INSERT INTO mempool_deltas (txid, reason, created_at) \
             SELECT e.txid, CASE WHEN x.mined THEN e.if_mined ELSE e.if_not_mined END, \
                    e.observed_at \
               FROM entry e LEFT JOIN existing x ON x.txid = e.txid \
              ORDER BY e.n \
         ), hollow AS ( \
             INSERT INTO transactions (txid, weight, first_seen_at) \
             SELECT DISTINCT ON (e.txid COLLATE \"C\") e.txid, 0, e.observed_at \
               FROM entry e \
              WHERE e.if_mined = $5 \
                AND NOT EXISTS (SELECT FROM existing x WHERE x.txid = e.txid) \
              ORDER BY e.txid COLLATE \"C\", e.n \
             ON CONFLICT (txid) DO NOTHING \
         ) \
         SELECT * FROM existing",
    )
    .bind::<Array<Text>, _>(txids)
    .bind::<Array<sql_types::DeltaReason>, _>(if_mined)
    .bind::<Array<sql_types::DeltaReason>, _>(if_not_mined)
    .bind::<Array<Timestamptz>, _>(observed_at)
    .bind::<sql_types::DeltaReason, _>(DeltaReason::AddMempool)
    .load(conn)
    .await
}

#[derive(Default)]
pub struct FlushOutcome {
    pub new_txids: Vec<String>,
    pub existing: Vec<(String, StoredTxFill)>,
    pub confirmed: Vec<String>,
    pub evicted: Vec<String>,
}

impl FlushOutcome {
    fn record(&mut self, txid: &str, reason: DeltaReason, row: Option<&ExistingTxRow>) {
        let txid = txid.to_string();
        match (reason, row) {
            (DeltaReason::AddMempool, None) => self.new_txids.push(txid),
            (DeltaReason::AddMempool, Some(row)) => self.existing.push((
                txid,
                StoredTxFill {
                    has_parents: row.has_parents,
                    weight: row.weight,
                    has_fee: row.has_fee,
                },
            )),
            (DeltaReason::RemoveConfirmed, _) => self.confirmed.push(txid),
            (DeltaReason::RemoveEvicted, _) => self.evicted.push(txid),
        }
    }
}

#[derive(QueryableByName)]
struct ExistingTxRow {
    #[diesel(sql_type = Text)]
    txid: String,
    #[diesel(sql_type = Bool)]
    has_parents: bool,
    #[diesel(sql_type = BigInt)]
    weight: i64,
    #[diesel(sql_type = Bool)]
    has_fee: bool,
    #[diesel(sql_type = Bool)]
    mined: bool,
}
