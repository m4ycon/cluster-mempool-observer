use bitcoincore_zmq::SequenceMessage;
use shared::models::GetRawMempoolSequenceModel;
use shared::snapshot::MempoolLedger;
use std::collections::{HashMap, HashSet};

#[derive(Debug, PartialEq, Eq)]
pub enum MergeOutcome {
    /// Nothing: a block or a lost message makes the snapshot unsafe to apply.
    /// Another one is needed.
    Stale,
    /// The first snapshot of a subscription, which brings what happened before it.
    CaughtUp,
    /// Txids the stream should have told us about.
    Repaired { added: usize, removed: usize },
}

/// Decides what each message and snapshot changes in the ledger.
pub struct MempoolTracker {
    ledger: MempoolLedger,
    /// The stream's own message count. Unlike the mempool sequence, which also
    /// skips a number per mined tx, a jump here always means loss.
    last_count: Option<u32>,
    /// Mempool sequence of each txid's last event since the snapshot was requested.
    since_request: HashMap<String, u64>,
    /// A block or a lost message came after the snapshot was requested.
    stale: bool,
    /// Snapshots merged since subscribing. The first two still carry changes from
    /// before it.
    merged_since_subscribing: u32,
    /// Live txids the previous snapshot did not have.
    missing: HashSet<String>,
}

impl MempoolTracker {
    pub fn new(ledger: MempoolLedger) -> Self {
        Self {
            ledger,
            last_count: None,
            since_request: HashMap::new(),
            stale: false,
            merged_since_subscribing: 0,
            missing: HashSet::new(),
        }
    }

    /// The stream (re)started: there is no telling what was sent in between.
    pub fn resubscribed(&mut self) {
        self.last_count = None;
        self.merged_since_subscribing = 0;
        self.lost_messages();
    }

    /// Forgets the misses: a loss asks for a snapshot right away, too soon after the
    /// previous one for a second miss to mean the tx is gone.
    fn lost_messages(&mut self) {
        self.stale = true;
        self.missing.clear();
    }

    /// Applies one message. Returns false when others were lost before it.
    pub fn apply(&mut self, message: SequenceMessage, count: u32) -> bool {
        let in_order = self
            .last_count
            .is_none_or(|last| last.wrapping_add(1) == count);
        self.last_count = Some(count);
        if !in_order {
            self.lost_messages();
        }

        match message {
            SequenceMessage::MempoolAcceptance {
                txid,
                mempool_sequence,
            } => {
                let txid = txid.to_string();
                self.ledger.assert_present(std::slice::from_ref(&txid));
                self.since_request.insert(txid, mempool_sequence);
            }
            SequenceMessage::MempoolRemoval {
                txid,
                mempool_sequence,
            } => {
                let txid = txid.to_string();
                self.ledger.assert_evicted(&txid);
                self.since_request.insert(txid, mempool_sequence);
            }
            // The snapshot may still hold the block's txs, and merging it after the
            // block removed them would bring them back.
            SequenceMessage::BlockConnect { .. } => self.stale = true,
            SequenceMessage::BlockDisconnect { .. } => {}
        }
        in_order
    }

    pub fn snapshot_requested(&mut self) {
        self.since_request.clear();
        self.stale = false;
    }

    pub fn merge(&mut self, snapshot: &GetRawMempoolSequenceModel) -> MergeOutcome {
        if self.stale {
            return MergeOutcome::Stale;
        }

        let changed_after_snapshot = |txid: &String| {
            self.since_request
                .get(txid)
                .is_some_and(|sequence| *sequence >= snapshot.mempool_sequence)
        };
        let (unseen, missing) = self.ledger.with_live(|live| {
            let unseen: Vec<String> = snapshot
                .txids
                .difference(live)
                .filter(|txid| !changed_after_snapshot(txid))
                .cloned()
                .collect();
            let missing: HashSet<String> = live
                .difference(&snapshot.txids)
                .filter(|txid| !changed_after_snapshot(txid))
                .cloned()
                .collect();
            (unseen, missing)
        });

        self.ledger.assert_present(&unseen);

        // Missing once can be a block the api has not applied yet. By the next
        // snapshot that block has removed its own txs.
        let (gone, missing): (HashSet<String>, HashSet<String>) = missing
            .into_iter()
            .partition(|txid| self.missing.contains(txid));
        self.missing = missing;
        let gone: Vec<String> = gone.into_iter().collect();
        self.ledger.assert_absent(&gone);

        self.merged_since_subscribing += 1;
        match self.merged_since_subscribing {
            1 => MergeOutcome::CaughtUp,
            // Gone already in the first one, so before the subscription.
            2 => MergeOutcome::Repaired {
                added: unseen.len(),
                removed: 0,
            },
            _ => MergeOutcome::Repaired {
                added: unseen.len(),
                removed: gone.len(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corepc_client::bitcoin::hashes::Hash;
    use corepc_client::bitcoin::{BlockHash, Txid};
    use shared::models::DeltaDirection;

    fn txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    fn added(byte: u8, mempool_sequence: u64) -> SequenceMessage {
        SequenceMessage::MempoolAcceptance {
            txid: txid(byte),
            mempool_sequence,
        }
    }

    fn removed(byte: u8, mempool_sequence: u64) -> SequenceMessage {
        SequenceMessage::MempoolRemoval {
            txid: txid(byte),
            mempool_sequence,
        }
    }

    fn snapshot(bytes: &[u8], mempool_sequence: u64) -> GetRawMempoolSequenceModel {
        GetRawMempoolSequenceModel {
            txids: bytes.iter().map(|byte| txid(*byte).to_string()).collect(),
            mempool_sequence,
        }
    }

    /// A tracker past its first snapshot, holding `bytes` with an empty journal.
    fn caught_up_with(bytes: &[u8]) -> (MempoolTracker, MempoolLedger) {
        let ledger = MempoolLedger::default();
        ledger.seed(snapshot(bytes, 0).txids);
        let mut tracker = MempoolTracker::new(ledger.clone());
        tracker.snapshot_requested();
        assert_eq!(tracker.merge(&snapshot(bytes, 0)), MergeOutcome::CaughtUp);
        (tracker, ledger)
    }

    fn journal(ledger: &MempoolLedger) -> Vec<(String, DeltaDirection, bool)> {
        ledger.begin_flush().map_or_else(Vec::new, |batch| {
            batch
                .entries()
                .iter()
                .map(|e| (e.txid.clone(), e.direction, e.evicted))
                .collect()
        })
    }

    #[test]
    fn events_reach_the_ledger_and_a_removal_is_an_eviction() {
        let (mut tracker, ledger) = caught_up_with(&[]);

        assert!(tracker.apply(added(1, 10), 0));
        assert!(tracker.apply(removed(1, 11), 1));

        assert_eq!(
            journal(&ledger),
            vec![
                (txid(1).to_string(), DeltaDirection::Add, false),
                (txid(1).to_string(), DeltaDirection::Remove, true),
            ]
        );
    }

    /// #22: the snapshot was taken before the tx arrived, but answered after.
    #[test]
    fn a_snapshot_older_than_an_event_does_not_undo_it() {
        let (mut tracker, ledger) = caught_up_with(&[1]);

        for round in 0..2 {
            tracker.snapshot_requested();
            tracker.apply(added(2, 10), 2 * round);
            tracker.apply(removed(1, 11), 2 * round + 1);
            assert_eq!(
                tracker.merge(&snapshot(&[1], 10)),
                MergeOutcome::Repaired {
                    added: 0,
                    removed: 0
                }
            );
        }

        assert_eq!(ledger.clone_live_snapshot(), snapshot(&[2], 0).txids);
    }

    #[test]
    fn a_snapshot_adds_what_the_stream_never_sent() {
        let (mut tracker, ledger) = caught_up_with(&[1]);

        tracker.snapshot_requested();

        assert_eq!(
            tracker.merge(&snapshot(&[1, 2], 10)),
            MergeOutcome::Repaired {
                added: 1,
                removed: 0
            }
        );
        assert!(ledger.contains(&txid(2).to_string()));
    }

    #[test]
    fn a_tx_leaves_only_when_two_snapshots_in_a_row_miss_it() {
        let (mut tracker, ledger) = caught_up_with(&[1, 2]);
        let mut merge = |bytes: &[u8]| {
            tracker.snapshot_requested();
            tracker.merge(&snapshot(bytes, 10))
        };
        let nothing = MergeOutcome::Repaired {
            added: 0,
            removed: 0,
        };

        assert_eq!(merge(&[1]), nothing);
        assert_eq!(merge(&[1, 2]), nothing);
        assert_eq!(merge(&[1]), nothing);
        assert!(ledger.contains(&txid(2).to_string()));

        assert_eq!(
            merge(&[1]),
            MergeOutcome::Repaired {
                added: 0,
                removed: 1
            }
        );
        assert_eq!(
            journal(&ledger),
            vec![(txid(2).to_string(), DeltaDirection::Remove, false)],
            "the snapshot does not know why it left"
        );
    }

    #[test]
    fn what_left_before_the_subscription_is_removed_but_is_not_a_repair() {
        let (mut tracker, ledger) = caught_up_with(&[1, 2]);

        tracker.resubscribed();
        tracker.snapshot_requested();
        assert_eq!(tracker.merge(&snapshot(&[1], 10)), MergeOutcome::CaughtUp);
        tracker.snapshot_requested();

        assert_eq!(
            tracker.merge(&snapshot(&[1], 11)),
            MergeOutcome::Repaired {
                added: 0,
                removed: 0
            }
        );
        assert!(!ledger.contains(&txid(2).to_string()));
    }

    #[test]
    fn the_snapshot_a_gap_calls_for_is_not_a_second_miss() {
        let (mut tracker, ledger) = caught_up_with(&[1]);
        tracker.apply(added(2, 10), 0);
        tracker.snapshot_requested();
        tracker.merge(&snapshot(&[2], 11));

        assert!(!tracker.apply(added(3, 15), 2));
        tracker.snapshot_requested();
        tracker.merge(&snapshot(&[2, 3], 16));
        assert!(ledger.contains(&txid(1).to_string()));

        tracker.snapshot_requested();
        tracker.merge(&snapshot(&[2, 3], 16));
        assert!(!ledger.contains(&txid(1).to_string()));
    }

    #[test]
    fn a_block_connected_while_the_snapshot_is_in_flight_discards_it() {
        let (mut tracker, ledger) = caught_up_with(&[1]);

        tracker.snapshot_requested();
        tracker.apply(
            SequenceMessage::BlockConnect {
                blockhash: BlockHash::all_zeros(),
            },
            0,
        );
        ledger.assert_absent(&[txid(1).to_string()]); // the block's own removal

        assert_eq!(tracker.merge(&snapshot(&[1], 10)), MergeOutcome::Stale);
        assert!(!ledger.contains(&txid(1).to_string()));

        tracker.snapshot_requested();
        assert_eq!(
            tracker.merge(&snapshot(&[2], 11)),
            MergeOutcome::Repaired {
                added: 1,
                removed: 0
            }
        );
    }

    #[test]
    fn a_jump_in_the_message_count_is_reported_and_makes_the_snapshot_stale() {
        let (mut tracker, _ledger) = caught_up_with(&[]);
        assert!(tracker.apply(added(1, 10), u32::MAX));
        assert!(tracker.apply(added(2, 11), 0), "the count wraps");

        tracker.snapshot_requested();
        assert!(!tracker.apply(added(3, 15), 2));

        assert_eq!(
            tracker.merge(&snapshot(&[1, 2, 3], 16)),
            MergeOutcome::Stale
        );
    }

    #[test]
    fn a_new_subscription_accepts_any_count_and_wants_a_fresh_snapshot() {
        let (mut tracker, _ledger) = caught_up_with(&[]);
        tracker.apply(added(1, 10), 500);
        tracker.snapshot_requested();

        tracker.resubscribed();

        assert_eq!(tracker.merge(&snapshot(&[1], 11)), MergeOutcome::Stale);
        assert!(tracker.apply(added(2, 1), 0));
        tracker.snapshot_requested();
        assert_eq!(tracker.merge(&snapshot(&[1, 2], 2)), MergeOutcome::CaughtUp);
    }
}
