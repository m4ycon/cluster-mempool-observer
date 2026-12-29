use super::RepoResult;
use crate::db::instrument::query;
use crate::db::models::{BackfilledParts, NewTransaction, StoredTxFill, Transaction, TxBackfill};
use crate::db::pool::DbPool;
use crate::db::schema::{blocks, incomplete_txids, live_mempool_txids, transactions};
use diesel::prelude::*;
use diesel::sql_types::{Array, BigInt, Nullable, Text};
use diesel::upsert::excluded;
use diesel_async::{AsyncConnection, AsyncPgConnection, RunQueryDsl};
use time::OffsetDateTime;

const REPO_LABEL: &str = "transaction";

#[derive(Clone)]
pub struct TransactionRepository {
    pool: DbPool,
}

impl TransactionRepository {
    pub fn new(pool: DbPool) -> Self {
        Self { pool }
    }

    pub async fn existing_txids(&self, ids: &[String]) -> RepoResult<Vec<String>> {
        query(&self.pool, REPO_LABEL, "existing_txids", async |conn| {
            transactions::table
                .filter(transactions::txid.eq_any(ids))
                .select(transactions::txid)
                .load(conn)
                .await
        })
        .await
    }

    pub async fn find_by_txids(&self, txids: &[String]) -> RepoResult<Vec<Transaction>> {
        query(&self.pool, REPO_LABEL, "find_by_txids", async |conn| {
            transactions::table
                .filter(transactions::txid.eq_any(txids))
                .select(Transaction::as_select())
                .load(conn)
                .await
        })
        .await
    }

    pub async fn find_fills_by_txids(
        &self,
        txids: &[String],
    ) -> RepoResult<Vec<(String, StoredTxFill)>> {
        query(
            &self.pool,
            REPO_LABEL,
            "find_fills_by_txids",
            async |conn| {
                transactions::table
                    .filter(transactions::txid.eq_any(txids))
                    .select((
                        transactions::txid,
                        (
                            transactions::input_txids.is_not_null(),
                            transactions::weight,
                            transactions::fee.is_not_null(),
                        ),
                    ))
                    .load(conn)
                    .await
            },
        )
        .await
    }

    pub async fn find_incomplete_live_txids(&self) -> RepoResult<Vec<String>> {
        query(
            &self.pool,
            REPO_LABEL,
            "find_incomplete_live_txids",
            async |conn| {
                incomplete_txids::table
                    .inner_join(
                        live_mempool_txids::table
                            .on(live_mempool_txids::txid.eq(incomplete_txids::txid)),
                    )
                    .select(incomplete_txids::txid)
                    .load(conn)
                    .await
            },
        )
        .await
    }

    /// The mined txs among `txids`, each with its block's height and time.
    pub async fn find_mined_by_txids(
        &self,
        txids: &[String],
    ) -> RepoResult<Vec<(Transaction, i64, OffsetDateTime)>> {
        query(
            &self.pool,
            REPO_LABEL,
            "find_mined_by_txids",
            async |conn| {
                transactions::table
                    .inner_join(blocks::table)
                    .filter(transactions::txid.eq_any(txids))
                    .select((Transaction::as_select(), blocks::height, blocks::mined_at))
                    .load(conn)
                    .await
            },
        )
        .await
    }

    pub async fn insert(&self, tx: &NewTransaction) -> RepoResult<usize> {
        query(&self.pool, REPO_LABEL, "insert", async |conn| {
            diesel::insert_into(transactions::table)
                .values(tx)
                .on_conflict(transactions::txid)
                .do_nothing()
                .execute(conn)
                .await
        })
        .await
    }

    /// Inserts `txs`. A txid already stored keeps its row, except that a fee it
    /// lacks is filled from the incoming one.
    pub async fn insert_many(&self, txs: &[NewTransaction]) -> RepoResult<usize> {
        if txs.is_empty() {
            return Ok(0);
        }
        let txs = NewTransaction::sorted_by_txid(txs);
        query(&self.pool, REPO_LABEL, "insert_many", async |conn| {
            conn.transaction::<_, diesel::result::Error, _>(async |conn| {
                let mut written = 0;
                for chunk in txs.chunks(super::TRANSACTION_INSERT_CHUNK_SIZE) {
                    let upsert = diesel::insert_into(transactions::table)
                        .values(chunk.to_vec())
                        .on_conflict(transactions::txid)
                        .do_update()
                        .set(transactions::fee.eq(excluded(transactions::fee)));
                    written += diesel::query_dsl::methods::FilterDsl::filter(
                        upsert,
                        transactions::fee
                            .is_null()
                            .and(excluded(transactions::fee).is_not_null()),
                    )
                    .execute(conn)
                    .await?;
                }
                Ok(written)
            })
            .await
        })
        .await
    }

    /// Reads the `cluster_id` back-link, a denormalization: not the source of truth for cluster identity.
    pub async fn get_cluster_ids_by_txids(&self, txids: &[String]) -> RepoResult<Vec<i64>> {
        let ids = query(
            &self.pool,
            REPO_LABEL,
            "get_cluster_ids_by_txids",
            async |conn| {
                transactions::table
                    .filter(transactions::txid.eq_any(txids))
                    .filter(transactions::cluster_id.is_not_null())
                    .select(transactions::cluster_id)
                    .distinct()
                    .load::<Option<i64>>(conn)
                    .await
            },
        )
        .await?;
        Ok(ids.into_iter().flatten().collect())
    }

    /// Fills what each row lacks from `fetched`, never over data already there.
    /// A row another transaction has locked is left out of the result, and so
    /// is a txid with no row.
    ///
    /// Waiting for a locked row while holding others could deadlock with the
    /// cluster writes, which lock the same rows in another order.
    pub async fn backfill_unlocked(
        &self,
        fetched: &[TxBackfill],
    ) -> RepoResult<Vec<BackfilledParts>> {
        query(&self.pool, REPO_LABEL, "backfill_unlocked", async |conn| {
            backfill(conn, fetched, true).await
        })
        .await
    }

    /// As [`Self::backfill_unlocked`] for one row, waiting for it if locked.
    /// `None` when there is no such row.
    pub async fn backfill_one(&self, fetched: &TxBackfill) -> RepoResult<Option<BackfilledParts>> {
        query(&self.pool, REPO_LABEL, "backfill_one", async |conn| {
            backfill(conn, std::slice::from_ref(fetched), false).await
        })
        .await
        .map(|mut parts| parts.pop())
    }
}

async fn backfill(
    conn: &mut AsyncPgConnection,
    fetched: &[TxBackfill],
    skip_locked: bool,
) -> Result<Vec<BackfilledParts>, diesel::result::Error> {
    let txids: Vec<&str> = fetched.iter().map(|tx| tx.txid.as_str()).collect();
    // unnest cannot take arrays of different lengths as rows, so each travels joined
    let parents: Vec<Option<String>> = fetched
        .iter()
        .map(|tx| {
            tx.parents_and_weight
                .as_ref()
                .map(|(parents, _)| parents.join(","))
        })
        .collect();
    let weights: Vec<Option<i64>> = fetched
        .iter()
        .map(|tx| tx.parents_and_weight.as_ref().map(|&(_, weight)| weight))
        .collect();
    let fees: Vec<Option<i64>> = fetched.iter().map(|tx| tx.fee).collect();

    let lock_clause = if skip_locked { "SKIP LOCKED" } else { "" };
    // grouped because one batch can carry a txid twice, each with a different part
    diesel::sql_query(format!(
        "WITH fetched AS ( \
             SELECT txid, max(parents) AS parents, max(weight) AS weight, max(fee) AS fee \
               FROM unnest($1, $2, $3, $4) AS f(txid, parents, weight, fee) \
              GROUP BY txid \
         ), owed AS ( \
             SELECT t.txid, f.parents, f.weight, f.fee, \
                    f.weight IS NOT NULL AND (t.input_txids IS NULL OR t.weight = 0) \
                        AS fills_raw, \
                    f.fee IS NOT NULL AND t.fee IS NULL AS fills_fee \
               FROM fetched f JOIN transactions t ON t.txid = f.txid \
                FOR NO KEY UPDATE OF t {lock_clause} \
         ), filled AS ( \
             UPDATE transactions t \
                SET input_txids = CASE WHEN o.fills_raw \
                        THEN string_to_array(o.parents, ',') ELSE t.input_txids END, \
                    weight = CASE WHEN o.fills_raw THEN o.weight ELSE t.weight END, \
                    fee = CASE WHEN o.fills_fee THEN o.fee ELSE t.fee END \
               FROM owed o \
              WHERE t.txid = o.txid AND (o.fills_raw OR o.fills_fee) \
         ) \
         SELECT txid, fills_raw AS parents_and_weight, fills_fee AS fee FROM owed"
    ))
    .bind::<Array<Text>, _>(txids)
    .bind::<Array<Nullable<Text>>, _>(parents)
    .bind::<Array<Nullable<BigInt>>, _>(weights)
    .bind::<Array<Nullable<BigInt>>, _>(fees)
    .load(conn)
    .await
}
