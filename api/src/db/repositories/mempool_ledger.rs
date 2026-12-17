use super::{MEMPOOL_DELTA_INSERT_CHUNK_SIZE, RepoResult, TRANSACTION_INSERT_CHUNK_SIZE};
use crate::db::instrument::query;
use crate::db::models::{
    DeltaDirection, DeltaReason, NewMempoolDelta, NewTransaction, StoredTxFill,
};
use crate::db::pool::DbPool;
use crate::db::schema::{mempool_deltas, transactions};
use diesel::prelude::*;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use shared::snapshot::{JournalEntry, distinct_txids};
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;

const REPO_LABEL: &str = "mempool_ledger";

pub struct FlushOutcome {
    pub new_txids: Vec<String>,
    pub existing: Vec<(String, StoredTxFill)>,
    pub confirmed: Vec<String>,
    pub evicted: Vec<String>,
}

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
            return Ok(Some(FlushOutcome {
                new_txids: Vec::new(),
                existing: Vec::new(),
                confirmed: Vec::new(),
                evicted: Vec::new(),
            }));
        }

        query(&self.pool, REPO_LABEL, "write_batch", async |conn| {
            let written = conn
                .transaction::<_, diesel::result::Error, _>(async |conn| {
                    let removed = write_deltas(conn, entries, preempted).await?;
                    let (new_txids, existing) =
                        insert_hollow_transactions(conn, entries, preempted).await?;
                    bail_if(preempted)?;

                    Ok(FlushOutcome {
                        new_txids,
                        existing,
                        confirmed: removed.confirmed,
                        evicted: removed.evicted,
                    })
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

struct Removals {
    confirmed: Vec<String>,
    evicted: Vec<String>,
}

/// One `mempool_deltas` row per journal entry.
async fn write_deltas(
    conn: &mut AsyncPgConnection,
    entries: &[JournalEntry],
    preempted: &(dyn Fn() -> bool + Sync),
) -> Result<Removals, diesel::result::Error> {
    let remove_txids = distinct_txids(entries, DeltaDirection::Remove);

    let mut mined: HashSet<String> = HashSet::new();
    for chunk in remove_txids.chunks(MEMPOOL_DELTA_INSERT_CHUNK_SIZE) {
        bail_if(preempted)?;
        let found: Vec<String> = transactions::table
            .filter(transactions::txid.eq_any(chunk))
            .filter(transactions::confirmed_at.is_not_null())
            .select(transactions::txid)
            .load(conn)
            .await?;
        mined.extend(found);
    }

    let mut confirmed: HashSet<String> = HashSet::new();
    let mut evicted: HashSet<String> = HashSet::new();
    let mut rows: Vec<NewMempoolDelta> = Vec::with_capacity(entries.len());
    for entry in entries {
        let reason = match entry.direction {
            DeltaDirection::Add => DeltaReason::AddMempool,
            DeltaDirection::Remove => {
                DeltaReason::of_removal(entry.evicted, mined.contains(&entry.txid))
            }
        };
        match reason {
            DeltaReason::AddMempool => {}
            DeltaReason::RemoveConfirmed => {
                confirmed.insert(entry.txid.clone());
            }
            DeltaReason::RemoveEvicted => {
                evicted.insert(entry.txid.clone());
            }
        }
        rows.push(NewMempoolDelta {
            txid: entry.txid.clone(),
            reason,
            created_at: entry.observed_at,
        });
    }

    for chunk in rows.chunks(MEMPOOL_DELTA_INSERT_CHUNK_SIZE) {
        bail_if(preempted)?;
        diesel::insert_into(mempool_deltas::table)
            .values(chunk)
            .execute(conn)
            .await?;
    }

    Ok(Removals {
        confirmed: confirmed.into_iter().collect(),
        evicted: evicted.into_iter().collect(),
    })
}

/// A hollow `transactions` row for every added txid with no row yet.
/// Returns those txids, and the added txids that already had a row.
async fn insert_hollow_transactions(
    conn: &mut AsyncPgConnection,
    entries: &[JournalEntry],
    preempted: &(dyn Fn() -> bool + Sync),
) -> Result<(Vec<String>, Vec<(String, StoredTxFill)>), diesel::result::Error> {
    let add_txids = distinct_txids(entries, DeltaDirection::Add);

    let mut existing: Vec<(String, StoredTxFill)> = Vec::new();
    for chunk in add_txids.chunks(MEMPOOL_DELTA_INSERT_CHUNK_SIZE) {
        bail_if(preempted)?;
        let found: Vec<(String, StoredTxFill)> = transactions::table
            .filter(transactions::txid.eq_any(chunk))
            .select((
                transactions::txid,
                (
                    transactions::input_txids.is_not_null(),
                    transactions::weight,
                    transactions::fee.is_not_null(),
                ),
            ))
            .load(conn)
            .await?;
        existing.extend(found);
    }

    let existing_txids: HashSet<&str> = existing.iter().map(|(txid, _)| txid.as_str()).collect();
    let new_txids: Vec<String> = add_txids
        .into_iter()
        .filter(|txid| !existing_txids.contains(txid.as_str()))
        .collect();

    let first_added_at = first_added_at(entries);
    let rows: Vec<NewTransaction> = new_txids
        .iter()
        .map(|txid| NewTransaction {
            first_seen_at: first_added_at[txid.as_str()],
            ..NewTransaction::hollow(txid)
        })
        .collect();
    let rows = NewTransaction::sorted_by_txid(&rows);
    for chunk in rows.chunks(TRANSACTION_INSERT_CHUNK_SIZE) {
        bail_if(preempted)?;
        diesel::insert_into(transactions::table)
            .values(chunk.to_vec())
            .on_conflict(transactions::txid)
            .do_nothing()
            .execute(conn)
            .await?;
    }

    Ok((new_txids, existing))
}

/// When each added txid was first observed in this batch, so a row written
/// after a held gate still says when the tx arrived.
fn first_added_at(entries: &[JournalEntry]) -> HashMap<&str, OffsetDateTime> {
    let mut first: HashMap<&str, OffsetDateTime> = HashMap::new();
    for entry in entries {
        if entry.direction == DeltaDirection::Add {
            first
                .entry(entry.txid.as_str())
                .or_insert(entry.observed_at);
        }
    }
    first
}
