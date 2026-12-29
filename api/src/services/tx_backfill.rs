use crate::db::TransactionRepository;
use crate::db::models::{BackfillNeeds, BackfilledParts, TxBackfill};
use futures::future::join_all;
use observer::error::ObserverError;
use observer::retrievers::{TransactionRetriever, TransactionRpcRetriever};
use shared::backoff::jittered;
use shared::snapshot::MempoolLedger;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;

/// The node answers a batch in sequence, so its size has to stay well inside
/// the RPC client's timeout.
const MAX_BACKFILL_BATCH: usize = 100;

const MAX_CONCURRENT_BACKFILLS: usize = 4;

/// Transient-failure retries before a request whose tx has left our mempool
/// ledger is given up on. While the tx is still there the node still has it, so
/// the request is retried for as long as that stays true and no cap applies.
/// backoff = min(0.25 * 2^n, 60). With n = 8, the backoff hits the ceiling of 60s.
/// To reach 30min, we need 8 retries (63.75s) + 29 (29*60s).
/// `RETRY_JITTER` is symmetric, so 30min is the mean window, not a bound.
const MAX_ATTEMPTS: u8 = 37;

/// Backoff before the first retry; doubles per attempt up to `MAX_RETRY_BACKOFF`.
const RETRY_BACKOFF_BASE: Duration = Duration::from_millis(250);

/// Ceiling on the retry backoff -- a down node should not be polled harder than this.
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// Requests that fail together (a node outage fails the whole backlog at once)
/// share an attempt count; jittering each backoff keeps their retries from
/// requeueing as one wave.
const RETRY_JITTER: f64 = 0.2;

/// metrics: Txids sent for enrichment; retries are not counted again.
const TX_BACKFILL_ENQUEUED_TOTAL: &str = "tx_backfill_enqueued_total";

/// metrics: Rows successfully enriched from a node fetch, labelled by the RPC
/// that supplied the data (`raw` or `entry`).
const TX_BACKFILL_TOTAL: &str = "tx_backfill_total";

/// metrics: Backfill requests, first tries and retries alike, dropped because the queue was full.
const TX_BACKFILL_QUEUE_DROPPED_TOTAL: &str = "tx_backfill_queue_dropped_total";

/// One txid queued for enrichment from the node, of the parts it `needs`.
pub struct BackfillRequest {
    pub txid: String,
    pub attempts: u8,
    pub needs: BackfillNeeds,
}

impl BackfillRequest {
    pub fn new(txid: String, needs: BackfillNeeds) -> Self {
        Self {
            txid,
            attempts: 0,
            needs,
        }
    }
}

/// The tx backfill queue, owning both ends of the channel.
#[derive(Clone)]
pub struct TxBackfillQueue {
    sender: mpsc::Sender<BackfillRequest>,
    receiver: Arc<Mutex<Option<mpsc::Receiver<BackfillRequest>>>>,
}

impl TxBackfillQueue {
    pub fn new(capacity: usize) -> Self {
        let (sender, receiver) = mpsc::channel(capacity);
        Self {
            sender,
            receiver: Arc::new(Mutex::new(Some(receiver))),
        }
    }

    pub fn enqueue(&self, txid: String, needs: BackfillNeeds) {
        if self.send(BackfillRequest::new(txid, needs)) {
            metrics::counter!(TX_BACKFILL_ENQUEUED_TOTAL).increment(1);
        }
    }

    /// Hands the consuming end over; yields it exactly once.
    pub fn take_receiver(&self) -> Option<mpsc::Receiver<BackfillRequest>> {
        self.receiver
            .lock()
            .expect("tx backfill queue poisoned")
            .take()
    }

    /// Re-enqueues a retry, preserving its attempt count.
    fn requeue(&self, req: BackfillRequest) {
        self.send(req);
    }

    /// Returns whether the request made it onto the queue.
    fn send(&self, req: BackfillRequest) -> bool {
        match self.sender.try_send(req) {
            Ok(()) => true,
            Err(TrySendError::Full(req)) => {
                tracing::warn!(
                    "tx_backfill_queue: queue full, dropping backfill request for {} (attempts: {})",
                    req.txid,
                    req.attempts
                );
                metrics::counter!(TX_BACKFILL_QUEUE_DROPPED_TOTAL).increment(1);
                false
            }
            // only once shutdown has closed the consuming end
            Err(TrySendError::Closed(req)) => {
                tracing::debug!(
                    "tx_backfill_queue: shutting down, dropping backfill request for {}",
                    req.txid
                );
                false
            }
        }
    }

    /// Resolves once the consuming end is closed, i.e. shutdown has begun and any
    /// further requeue would be dropped anyway.
    async fn closed(&self) {
        self.sender.closed().await;
    }
}

/// Event-driven consumer of the tx backfill queue: re-fetches each tx from the
/// node the moment it is enqueued -- while the node still has it in mempool --
/// and fills in whatever the mempool add path could not supply.
#[derive(Clone)]
pub struct TxBackfillConsumer<TR: TransactionRetriever = TransactionRpcRetriever> {
    transaction_repository: TransactionRepository,
    transaction_retriever: TR,
    queue: TxBackfillQueue,
    mempool_ledger: MempoolLedger,
}

impl<TR: TransactionRetriever + 'static> TxBackfillConsumer<TR> {
    pub fn new(
        transaction_repository: TransactionRepository,
        transaction_retriever: TR,
        queue: TxBackfillQueue,
        mempool_ledger: MempoolLedger,
    ) -> Self {
        Self {
            transaction_repository,
            transaction_retriever,
            queue,
            mempool_ledger,
        }
    }

    /// Drains the queue forever, in batches of whatever is queued, capping
    /// concurrent ones at `MAX_CONCURRENT_BACKFILLS`. On `shutdown`, stops accepting
    /// new sends but finishes the buffered backlog (and any in-flight fetches)
    /// before returning.
    pub async fn consume(&self, mut rx: mpsc::Receiver<BackfillRequest>, shutdown: Arc<Notify>) {
        let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_BACKFILLS));
        let mut in_flight = JoinSet::new();

        loop {
            let mut batch = Vec::new();
            tokio::select! {
                _ = shutdown.notified() => {
                    // stop accepting new sends; already-buffered items keep
                    // coming out of recv_many() until the backlog is empty
                    rx.close();
                }
                received = rx.recv_many(&mut batch, MAX_BACKFILL_BATCH) => {
                    if received == 0 {
                        break;
                    }
                    let permit = semaphore
                        .clone()
                        .acquire_owned()
                        .await
                        .expect("semaphore is never closed");
                    in_flight.spawn(self.clone().process(batch, permit));
                }
                Some(_) = in_flight.join_next(), if !in_flight.is_empty() => {}
            }
        }

        while in_flight.join_next().await.is_some() {}
    }

    /// Fills one batch; releases `permit` before any retry backoff so a retrying
    /// request never holds a fetch slot hostage for the delay.
    async fn process(self, batch: Vec<BackfillRequest>, permit: OwnedSemaphorePermit) {
        let failed = self.fill(batch).await;
        drop(permit);
        join_all(
            failed
                .into_iter()
                .map(|(req, missing, e)| self.retry(req, missing, e)),
        )
        .await;
    }

    /// Requeues the parts of a request that failed, after a backoff, unless it
    /// is time to give up on them.
    async fn retry(&self, req: BackfillRequest, missing: BackfillNeeds, e: ObserverError) {
        let attempts_made = req.attempts.saturating_add(1);
        let in_mempool = self.mempool_ledger.contains(&req.txid);
        if !should_retry(attempts_made, in_mempool) {
            tracing::warn!(
                "tx_backfill: giving up on the {} of {} after {attempts_made} attempts: {e}",
                missing.as_str(),
                req.txid,
            );
            return;
        }

        if attempts_made == MAX_ATTEMPTS {
            tracing::warn!(
                "tx_backfill: still failing to fetch the {} of {} after {attempts_made} attempts, \
                 retrying while it stays in the mempool: {e}",
                missing.as_str(),
                req.txid
            );
        } else {
            tracing::debug!(
                "tx_backfill: transient failure fetching the {} of {}, retrying: {e}",
                missing.as_str(),
                req.txid
            );
        }

        let backoff = jittered(
            retry_backoff(req.attempts),
            RETRY_JITTER,
            &(&req.txid, req.attempts),
        );
        // shutdown closes the queue, so a backoff still running then can
        // only end in a dropped requeue -- abandon it and let the drain finish
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {
                self.queue.requeue(BackfillRequest {
                    txid: req.txid,
                    attempts: attempts_made,
                    needs: missing,
                });
            }
            _ = self.queue.closed() => {
                tracing::debug!(
                    "tx_backfill: shutting down, dropping retry for {}",
                    req.txid
                );
            }
        }
    }

    /// Fetches what the requests need and persists whatever came back. Returns
    /// the requests with parts worth fetching again, those parts, and the last
    /// error that made them so.
    async fn fill(
        &self,
        requests: Vec<BackfillRequest>,
    ) -> Vec<(BackfillRequest, BackfillNeeds, ObserverError)> {
        let txids_needing = |part: fn(&BackfillNeeds) -> bool| -> Vec<&str> {
            requests
                .iter()
                .filter(|req| part(&req.needs))
                .map(|req| req.txid.as_str())
                .collect()
        };
        let (raws, entries) = self
            .transaction_retriever
            .get_raw_transactions_and_mempool_entries(
                &txids_needing(|needs| needs.parents_and_weight),
                &txids_needing(|needs| needs.fee),
            )
            .await;
        let (mut raws, mut entries) = (raws.into_iter(), entries.into_iter());

        let mut fetched = Vec::with_capacity(requests.len());
        let mut failed = Vec::new();
        for req in requests {
            let raw = req.needs.parents_and_weight.then(|| raws.next()).flatten();
            let entry = req.needs.fee.then(|| entries.next()).flatten();

            let mut tx = TxBackfill {
                txid: req.txid.clone(),
                parents_and_weight: None,
                fee: None,
            };
            let mut missing = BackfillNeeds::default();
            let mut error = None;
            match raw {
                Some(Ok(raw)) => tx.parents_and_weight = Some((raw.input_txids, raw.weight as i64)),
                Some(Err(e)) => {
                    if let Some(e) = retryable(&req.txid, "parents and weight", e) {
                        missing.parents_and_weight = true;
                        error = Some(e);
                    }
                }
                None => {}
            }
            match entry {
                Some(Ok(entry)) => tx.fee = Some(entry.fee_in_sats as i64),
                Some(Err(e)) => {
                    if let Some(e) = retryable(&req.txid, "fee", e) {
                        missing.fee = true;
                        error = Some(e);
                    }
                }
                None => {}
            }

            if tx.parents_and_weight.is_some() || tx.fee.is_some() {
                fetched.push(tx);
            }
            if let Some(e) = error {
                failed.push((req, missing, e));
            }
        }

        self.persist(fetched).await;
        failed
    }

    /// Writes the batch, going row by row only for what it leaves out.
    async fn persist(&self, mut pending: Vec<TxBackfill>) {
        let mut in_batch = true;
        while !pending.is_empty() {
            if in_batch {
                match self
                    .transaction_repository
                    .backfill_unlocked(&pending)
                    .await
                {
                    Ok(written) => {
                        written.iter().for_each(count_filled);
                        let written: HashMap<&str, &BackfilledParts> = written
                            .iter()
                            .map(|parts| (parts.txid.as_str(), parts))
                            .collect();
                        pending.retain(|tx| match written.get(tx.txid.as_str()) {
                            Some(parts) => {
                                warn_if_already_filled(tx, parts);
                                false
                            }
                            None => true,
                        });
                    }
                    Err(e) => {
                        tracing::warn!("tx_backfill: batch write failed, going one by one: {e}");
                        in_batch = false;
                    }
                }
            }

            // What is left is locked, has no row, or was in a batch that failed.
            // Waiting for one locked row is enough to try the batch again: its
            // holder has likely released the others by then.
            let Some(tx) = pending.pop() else { break };
            match self.transaction_repository.backfill_one(&tx).await {
                Ok(Some(parts)) => {
                    count_filled(&parts);
                    warn_if_already_filled(&tx, &parts);
                }
                Ok(None) => {
                    tracing::warn!("tx_backfill: fetched {} but it has no row to fill", tx.txid);
                }
                Err(e) => tracing::error!("tx_backfill: failed to persist {}: {e}", tx.txid),
            }
        }
    }
}

fn count_filled(parts: &BackfilledParts) {
    if parts.parents_and_weight {
        metrics::counter!(TX_BACKFILL_TOTAL, "stage" => "raw").increment(1);
    }
    if parts.fee {
        metrics::counter!(TX_BACKFILL_TOTAL, "stage" => "entry").increment(1);
    }
}

fn warn_if_already_filled(tx: &TxBackfill, parts: &BackfilledParts) {
    let raw_wasted = tx.parents_and_weight.is_some() && !parts.parents_and_weight;
    let fee_wasted = tx.fee.is_some() && !parts.fee;
    if raw_wasted || fee_wasted {
        // legitimate only if the block path got there first
        tracing::warn!(
            "tx_backfill: fetched data its row already had for {} (raw: {raw_wasted}, fee: {fee_wasted})",
            tx.txid
        );
    }
}

/// `None` when no retry can change the node's answer about this part.
fn retryable(txid: &str, part: &str, e: ObserverError) -> Option<ObserverError> {
    match e {
        ObserverError::TxNotFoundInMempool(_) => {
            // confirmed or evicted before we got to it. The block path, if
            // any, already wrote the complete row -- nothing to do.
            tracing::info!(
                "tx_backfill: {txid} no longer in the node's mempool when fetching its {part}, \
                 leaving it incomplete"
            );
            None
        }
        ObserverError::InvalidParams(e) => {
            // the txid does not parse, so no amount of retrying makes the node
            // answer. Whatever put it on the queue is the bug.
            tracing::warn!(
                "tx_backfill: refusing to fetch the {part} of malformed txid {txid}: {e}"
            );
            None
        }
        e => Some(e),
    }
}

/// Whether a transiently-failed request is worth another fetch. A tx still in our
/// mempool ledger is still on the node, so no attempt cap applies to it -- only a
/// terminal answer from the node, or the tx leaving the ledger, ends the retries.
fn should_retry(attempts_made: u8, in_mempool: bool) -> bool {
    in_mempool || attempts_made < MAX_ATTEMPTS
}

/// Doubles per attempt up to the ceiling: 250ms, 500ms, 1s, 2s ... 60s.
fn retry_backoff(attempts: u8) -> Duration {
    let factor = 1u32.checked_shl(attempts as u32).unwrap_or(u32::MAX);
    RETRY_BACKOFF_BASE
        .saturating_mul(factor)
        .min(MAX_RETRY_BACKOFF)
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn backfill_request_new_starts_at_zero_attempts() {
        assert_eq!(
            BackfillRequest::new("a".to_string(), BackfillNeeds::ALL).attempts,
            0
        );
    }

    #[test]
    fn retry_backoff_doubles_then_caps() {
        assert_eq!(retry_backoff(0), Duration::from_millis(250));
        assert_eq!(retry_backoff(1), Duration::from_millis(500));
        assert_eq!(retry_backoff(2), Duration::from_secs(1));
        assert_eq!(retry_backoff(7), Duration::from_secs(32));
        assert_eq!(retry_backoff(8), MAX_RETRY_BACKOFF);
        // no overflow past the shift width
        assert_eq!(retry_backoff(u8::MAX), MAX_RETRY_BACKOFF);
    }

    #[test]
    fn max_attempts_spans_half_an_hour_of_backoff() {
        // the final attempt is not followed by a backoff, so the window stops one short
        let window: Duration = (0..MAX_ATTEMPTS - 1).map(retry_backoff).sum();
        let half_hour = Duration::from_secs(30 * 60);
        assert!(window <= half_hour, "retry window overshoots: {window:?}");
        assert!(
            half_hour - window < MAX_RETRY_BACKOFF,
            "retry window falls more than one backoff step short: {window:?}"
        );
    }

    #[test]
    fn should_retry_respects_max_attempts_once_the_tx_left_the_mempool() {
        assert!(should_retry(MAX_ATTEMPTS - 1, false));
        assert!(!should_retry(MAX_ATTEMPTS, false));
    }

    #[test]
    fn should_retry_never_gives_up_while_the_tx_is_still_in_the_mempool() {
        assert!(should_retry(MAX_ATTEMPTS, true));
        assert!(should_retry(u8::MAX, true));
    }

    #[test]
    fn enqueue_never_blocks_and_drops_past_capacity() {
        let queue = TxBackfillQueue::new(1);
        let mut rx = queue.take_receiver().expect("receiver");

        let rendered = testkit::metrics::capture(async {
            queue.enqueue("a".to_string(), BackfillNeeds::ALL);
            queue.enqueue("b".to_string(), BackfillNeeds::ALL); // queue full, dropped rather than blocked
        });
        testkit::metrics::assert_series(&rendered, "tx_backfill_enqueued_total 1");
        testkit::metrics::assert_series(&rendered, "tx_backfill_queue_dropped_total 1");

        let first = rx.try_recv().expect("first enqueued txid available");
        assert_eq!(first.txid, "a");
        assert!(
            rx.try_recv().is_err(),
            "second txid should have been dropped, not queued"
        );
    }

    #[test]
    fn requeue_never_blocks_and_drops_past_capacity() {
        let queue = TxBackfillQueue::new(1);
        let mut rx = queue.take_receiver().expect("receiver");

        let rendered = testkit::metrics::capture(async {
            queue.requeue(BackfillRequest {
                txid: "a".to_string(),
                attempts: 3,
                needs: BackfillNeeds::FEE_ONLY,
            });
            queue.requeue(BackfillRequest {
                txid: "b".to_string(),
                attempts: 1,
                needs: BackfillNeeds::ALL,
            });
        });
        testkit::metrics::assert_series(&rendered, "tx_backfill_queue_dropped_total 1");

        let first = rx.try_recv().expect("first requeued txid available");
        assert_eq!(
            (first.txid.as_str(), first.attempts, first.needs),
            ("a", 3, BackfillNeeds::FEE_ONLY)
        );
        assert!(
            rx.try_recv().is_err(),
            "second retry should have been dropped, not queued"
        );
    }
}
