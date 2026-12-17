use crate::clients::zmq_client::ZmqClient;
use crate::error::ObserverError;
use crate::retrievers::{MempoolRetriever, MempoolRpcRetriever};
use crate::watchers::mempool_tracker::{MempoolTracker, MergeOutcome};
use crate::watchers::watcher_trait::{
    WATCHER_POLL_ERRORS_TOTAL, WATCHER_POLL_SECONDS, ZMQ_ERRORS_TOTAL, ZMQ_MESSAGE_HANDLE_SECONDS,
    ZMQ_MESSAGES_TOTAL, ZMQ_RECONNECTS_TOTAL, ZMQ_WATCHER_TRY_RECONNECT_AFTER,
};
use bitcoincore_zmq::subscribe_async_monitor_stream::MessageStream;
use bitcoincore_zmq::{Message, SocketEvent, SocketMessage};
use futures::future::{BoxFuture, Fuse, FusedFuture};
use futures::{FutureExt, StreamExt};
use shared::metrics::record_elapsed;
use shared::models::GetRawMempoolSequenceModel;
use shared::snapshot::MempoolLedger;
use shared::subjects::Subject;
use std::time::{Duration, Instant};
use tokio::time::{MissedTickBehavior, interval, sleep};

/// `subject` of the stream's own metrics. It is not a bus subject: the events go
/// to the ledger, and the reconciler publishes their net result.
const STREAM_SUBJECT: &str = "zmq.sequence";

/// Times the stream's message count jumped, each one at least one lost message.
pub const MEMPOOL_STREAM_GAPS_TOTAL: &str = "mempool_stream_gaps_total";

/// Txids a snapshot had to add or remove because the stream never did. Leaves out
/// what changed before the subscription.
pub const MEMPOOL_BACKFILL_REPAIRED_TOTAL: &str = "mempool_backfill_repaired_total";
pub const MEMPOOL_BACKFILL_DIRECTIONS: [&str; 2] = ["added", "removed"];

type FetchResult = Result<GetRawMempoolSequenceModel, ObserverError>;

/// The node side: the `sequence` subscription and the `getrawmempool` snapshots.
/// What they change in the ledger is the tracker's call.
pub struct MempoolWatcher {
    zmq: ZmqClient,
    retriever: MempoolRpcRetriever,
    backfill_interval: Duration,
    tracker: MempoolTracker,
}

impl MempoolWatcher {
    pub fn new(
        zmq: ZmqClient,
        retriever: MempoolRpcRetriever,
        backfill_interval: Duration,
        ledger: MempoolLedger,
    ) -> Self {
        Self {
            zmq,
            retriever,
            backfill_interval,
            tracker: MempoolTracker::new(ledger),
        }
    }

    /// Follows the stream forever. Spawn it on its own task.
    pub async fn run(mut self) {
        loop {
            match self.zmq.sequence().await {
                Ok(stream) => {
                    self.follow(stream).await;
                    tracing::warn!("mempool watcher: zmq stream ended, reconnecting");
                }
                Err(e) => {
                    tracing::error!("mempool watcher: zmq sequence subscribe failed: {e}");
                    // no stream to wait for, so snapshots are all there is
                    self.tracker.snapshot_requested();
                    let snapshot = fetch(self.retriever.clone()).await;
                    self.merge(snapshot);
                }
            }
            metrics::counter!(ZMQ_RECONNECTS_TOTAL, "subject" => STREAM_SUBJECT).increment(1);
            sleep(ZMQ_WATCHER_TRY_RECONNECT_AFTER).await;
        }
    }

    async fn follow(&mut self, mut stream: MessageStream) {
        self.tracker.resubscribed();
        let mut due = interval(self.backfill_interval);
        due.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut snapshot: Fuse<BoxFuture<'static, FetchResult>> = Fuse::terminated();

        loop {
            let needs_snapshot = tokio::select! {
                // Messages first (biased): a snapshot merged ahead of events
                // already received would count them as lost.
                biased;
                message = stream.next() => match message {
                    Some(Ok(SocketMessage::Message(message))) => self.handle_message(message),
                    Some(Ok(SocketMessage::Event(event))) => self.handle_socket_event(event.event),
                    Some(Err(e)) => {
                        count_message();
                        count_error("decode");
                        tracing::error!("mempool watcher: zmq decode error: {e}");
                        false
                    }
                    None => return,
                },
                result = &mut snapshot => self.merge(result),
                _ = due.tick(), if snapshot.is_terminated() => {
                    self.tracker.snapshot_requested();
                    snapshot = fetch(self.retriever.clone()).boxed().fuse();
                    false
                }
            };
            if needs_snapshot {
                due.reset_immediately();
            }
        }
    }

    /// Returns whether a snapshot is needed, as do the handlers below.
    fn handle_message(&mut self, message: Message) -> bool {
        count_message();
        let started = Instant::now();

        let Message::Sequence(event, count) = message else {
            count_error("handle");
            tracing::error!("mempool watcher: unexpected zmq message type: {message}");
            return false;
        };
        let in_order = self.tracker.apply(event, count);
        if !in_order {
            metrics::counter!(MEMPOOL_STREAM_GAPS_TOTAL).increment(1);
            tracing::warn!("mempool watcher: zmq messages lost before number {count}");
        }

        record_elapsed(
            ZMQ_MESSAGE_HANDLE_SECONDS,
            &[("subject", STREAM_SUBJECT)],
            started,
        );
        !in_order
    }

    fn handle_socket_event(&mut self, event: SocketEvent) -> bool {
        match event {
            SocketEvent::Disconnected { .. } => {
                metrics::counter!(ZMQ_RECONNECTS_TOTAL, "subject" => STREAM_SUBJECT).increment(1);
                tracing::warn!("mempool watcher: zmq disconnected, libzmq is retrying");
                false
            }
            SocketEvent::HandshakeSucceeded => {
                tracing::info!("mempool watcher: zmq reconnected");
                self.tracker.resubscribed();
                true
            }
            _ => false,
        }
    }

    /// A failed call waits for the next interval instead of asking again now.
    fn merge(&mut self, snapshot: FetchResult) -> bool {
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(e) => {
                let subject = Subject::MempoolDelta;
                metrics::counter!(WATCHER_POLL_ERRORS_TOTAL, "subject" => subject.as_str())
                    .increment(1);
                tracing::error!("mempool watcher: snapshot failed: {e}");
                return false;
            }
        };
        match self.tracker.merge(&snapshot) {
            MergeOutcome::Stale => true,
            MergeOutcome::CaughtUp => false,
            MergeOutcome::Repaired { added, removed } => {
                metrics::counter!(MEMPOOL_BACKFILL_REPAIRED_TOTAL, "direction" => "added")
                    .increment(added as u64);
                metrics::counter!(MEMPOOL_BACKFILL_REPAIRED_TOTAL, "direction" => "removed")
                    .increment(removed as u64);
                false
            }
        }
    }
}

fn count_message() {
    metrics::counter!(ZMQ_MESSAGES_TOTAL, "subject" => STREAM_SUBJECT).increment(1);
}

fn count_error(kind: &'static str) {
    metrics::counter!(ZMQ_ERRORS_TOTAL, "subject" => STREAM_SUBJECT, "kind" => kind).increment(1);
}

async fn fetch(retriever: MempoolRpcRetriever) -> FetchResult {
    let started = Instant::now();
    let snapshot = fetch_loaded(&retriever).await;
    record_elapsed(
        WATCHER_POLL_SECONDS,
        &[("subject", Subject::MempoolDelta.as_str())],
        started,
    );
    snapshot
}

async fn fetch_loaded(retriever: &MempoolRpcRetriever) -> FetchResult {
    // A node that just restarted answers with a partly filled mempool, and
    // everything it has not loaded yet would read as gone.
    if !retriever.get_mempool_info().await?.loaded {
        return Err(ObserverError::FailedToFetch(
            "the node is still loading its mempool".into(),
        ));
    }
    retriever.get_raw_mempool_sequence().await
}
