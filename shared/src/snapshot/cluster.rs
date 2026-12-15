use crate::events::{ClusterChunkRef, ClusterDeltaEvent, ClusterRef};
use crate::models::{ClusterChunk, vsize_from_weight};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use time::OffsetDateTime;

/// In-memory view of the current active (unconfirmed, non-empty) cluster set,
/// keyed by cluster id. Used to diff each cluster mutation round and to seed the
/// initial frame sent to new websocket subscribers.
#[derive(Clone, Default)]
pub struct ClusterSnapshot {
    inner: Arc<RwLock<HashMap<i64, ClusterState>>>,
}

/// An active cluster as the api tracks it.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveCluster {
    pub id: i64,
    /// In mining order.
    pub chunks: Vec<ClusterChunk>,
    pub total_weight: i64,
    pub total_fee: i64,
    pub first_seen_at: OffsetDateTime,
}

impl From<&ActiveCluster> for ClusterRef {
    fn from(cluster: &ActiveCluster) -> Self {
        reference(cluster.id, &cluster.state())
    }
}

impl ActiveCluster {
    pub fn at_version(id: i64, first_seen_at: OffsetDateTime, chunks: Vec<ClusterChunk>) -> Self {
        Self {
            id,
            total_weight: chunks.iter().map(|chunk| chunk.weight as i64).sum(),
            total_fee: chunks.iter().map(|chunk| chunk.fee_sats as i64).sum(),
            chunks,
            first_seen_at,
        }
    }

    pub fn txids(&self) -> impl Iterator<Item = &String> {
        self.chunks.iter().flat_map(|chunk| chunk.txids.iter())
    }

    pub fn ref_without_txids(&self) -> ClusterRef {
        let mut reference = ClusterRef::from(self);
        for chunk in &mut reference.chunks {
            chunk.txids = None;
        }
        reference
    }

    fn state(&self) -> ClusterState {
        ClusterState {
            chunks: self.chunks.clone(),
            total_weight: self.total_weight,
            total_fee: self.total_fee,
            first_seen_at: self.first_seen_at,
        }
    }
}

#[derive(Clone, PartialEq)]
struct ClusterState {
    chunks: Vec<ClusterChunk>,
    total_weight: i64,
    total_fee: i64,
    first_seen_at: OffsetDateTime,
}

impl ClusterState {
    fn txids(&self) -> impl Iterator<Item = &String> {
        self.chunks.iter().flat_map(|chunk| chunk.txids.iter())
    }
}

fn reference(id: i64, state: &ClusterState) -> ClusterRef {
    ClusterRef {
        id,
        chunks: state
            .chunks
            .iter()
            .map(|chunk| ClusterChunkRef {
                txids: Some(chunk.txids.clone()),
                tx_count: chunk.txids.len(),
                fee: chunk.fee_sats as i64,
                vsize: vsize_from_weight(chunk.weight as i64),
            })
            .collect(),
        total_vsize: vsize_from_weight(state.total_weight),
        total_fee: state.total_fee,
        first_seen_at: state.first_seen_at,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClusterStats {
    pub cluster_count: usize,
    pub tx_count: usize,
    pub total_weight: i64,
    pub total_fee: i64,
}

impl ClusterSnapshot {
    pub fn seed(&self, clusters: impl IntoIterator<Item = ActiveCluster>) {
        let map = clusters
            .into_iter()
            .map(|c| {
                (
                    c.id,
                    ClusterState {
                        chunks: c.chunks,
                        total_weight: c.total_weight,
                        total_fee: c.total_fee,
                        first_seen_at: c.first_seen_at,
                    },
                )
            })
            .collect();
        *self.inner.write().expect("cluster snapshot poisoned") = map;
    }

    /// Records an upserted cluster. Returns `Some(ClusterRef)` if it is new or
    /// changed (membership, chunks, weight or fee), updating the tracked state;
    /// `None` if it matches what we already had.
    pub fn upsert(&self, cluster: ActiveCluster) -> Option<ClusterRef> {
        let state = cluster.state();
        let mut map = self.inner.write().expect("cluster snapshot poisoned");
        match map.get(&cluster.id) {
            Some(prev) if *prev == state => None,
            _ => {
                let changed = reference(cluster.id, &state);
                map.insert(cluster.id, state);
                Some(changed)
            }
        }
    }

    /// Drops a cluster from the active set. Returns `true` if it was tracked
    /// (i.e. the removal is worth telling clients about).
    pub fn remove(&self, id: i64) -> bool {
        self.inner
            .write()
            .expect("cluster snapshot poisoned")
            .remove(&id)
            .is_some()
    }

    /// Number of active clusters currently tracked.
    pub fn len(&self) -> usize {
        self.inner.read().expect("cluster snapshot poisoned").len()
    }

    /// Whether no active clusters are tracked.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Cluster totals in one lock pass; no cloning.
    pub fn stats(&self) -> ClusterStats {
        let map = self.inner.read().expect("cluster snapshot poisoned");
        let mut stats = ClusterStats {
            cluster_count: map.len(),
            ..Default::default()
        };
        for state in map.values() {
            stats.tx_count += state.txids().count();
            stats.total_weight += state.total_weight;
            stats.total_fee += state.total_fee;
        }
        stats
    }

    /// Member txids of active clusters that are absent from `live_txids`.
    /// Compares if there are any missing members of the actual live txids.
    pub fn missing_member_count(&self, live_txids: &HashSet<String>) -> usize {
        let map = self.inner.read().expect("cluster snapshot poisoned");
        map.values()
            .flat_map(ClusterState::txids)
            .filter(|txid| !live_txids.contains(*txid))
            .count()
    }

    /// The full active set as initial `upserted`-only change events, at most
    /// `chunk_size` clusters each.
    pub fn get_current_chunked(&self, chunk_size: usize) -> Vec<ClusterDeltaEvent> {
        let chunk_size = chunk_size.max(1);
        let map = self.inner.read().expect("cluster snapshot poisoned");

        let mut events = Vec::with_capacity(map.len().div_ceil(chunk_size));
        let mut upserted = Vec::with_capacity(chunk_size.min(map.len()));
        for (id, state) in map.iter() {
            upserted.push(reference(*id, state));
            if upserted.len() == chunk_size {
                events.push(ClusterDeltaEvent {
                    upserted: std::mem::take(&mut upserted),
                    removed: Vec::new(),
                });
            }
        }
        if !upserted.is_empty() {
            events.push(ClusterDeltaEvent {
                upserted,
                removed: Vec::new(),
            });
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use testkit::fixtures::fixed_time;

    fn txids(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| s.to_string()).collect()
    }

    fn current(snap: &ClusterSnapshot) -> ClusterDeltaEvent {
        let mut chunks = snap.get_current_chunked(usize::MAX);
        assert!(chunks.len() <= 1);
        chunks.pop().unwrap_or_default()
    }

    fn chunk(txids: &[&str], fee_sats: u64, weight: u64) -> ClusterChunk {
        ClusterChunk {
            txids: txids.iter().map(|s| s.to_string()).collect(),
            fee_sats,
            weight,
        }
    }

    fn chunked(id: i64, chunks: Vec<ClusterChunk>) -> ActiveCluster {
        ActiveCluster {
            id,
            total_weight: chunks.iter().map(|chunk| chunk.weight as i64).sum(),
            total_fee: chunks.iter().map(|chunk| chunk.fee_sats as i64).sum(),
            chunks,
            first_seen_at: fixed_time(),
        }
    }

    /// One chunk holding every tx.
    fn cluster(id: i64, txids: Vec<String>, total_weight: i64, total_fee: i64) -> ActiveCluster {
        ActiveCluster {
            id,
            chunks: vec![ClusterChunk {
                txids,
                fee_sats: total_fee as u64,
                weight: total_weight as u64,
            }],
            total_weight,
            total_fee,
            first_seen_at: fixed_time(),
        }
    }

    #[test]
    fn upsert_reports_new_cluster() {
        let snap = ClusterSnapshot::default();
        let reference = snap
            .upsert(cluster(1, txids(&["a", "b"]), 197, 100))
            .expect("new");
        assert_eq!(reference.id, 1);
        assert_eq!(reference.chunks.len(), 1);
        assert_eq!(reference.chunks[0].txids, Some(txids(&["a", "b"])));
        assert_eq!(reference.chunks[0].tx_count, 2);
        assert_eq!(reference.total_vsize, 50, "weight rounded up to vbytes");
        assert_eq!(reference.total_fee, 100);
    }

    #[test]
    fn upsert_is_silent_when_unchanged() {
        let snap = ClusterSnapshot::default();
        snap.upsert(cluster(1, txids(&["a", "b"]), 50, 100));
        assert!(
            snap.upsert(cluster(1, txids(&["a", "b"]), 50, 100))
                .is_none()
        );
    }

    #[test]
    fn upsert_reports_membership_and_fee_changes() {
        let snap = ClusterSnapshot::default();
        snap.upsert(cluster(1, txids(&["a", "b"]), 50, 100));
        assert!(
            snap.upsert(cluster(1, txids(&["a", "b", "c"]), 50, 100))
                .is_some()
        ); // grew
        assert!(
            snap.upsert(cluster(1, txids(&["a", "b", "c"]), 70, 100))
                .is_some()
        ); // weight changed
        assert!(
            snap.upsert(cluster(1, txids(&["a", "b", "c"]), 70, 150))
                .is_some()
        ); // fee changed
        assert!(
            snap.upsert(cluster(1, txids(&["a", "b", "c"]), 70, 150))
                .is_none()
        ); // stable again
    }

    #[test]
    fn upsert_reports_a_change_in_chunks_alone() {
        let snap = ClusterSnapshot::default();
        snap.upsert(chunked(1, vec![chunk(&["a", "b"], 300, 800)]));
        let reference = snap
            .upsert(chunked(
                1,
                vec![chunk(&["a"], 200, 400), chunk(&["b"], 100, 400)],
            ))
            .expect("same members and totals, split into two chunks");
        assert_eq!(reference.chunks.len(), 2);
    }

    #[test]
    fn reference_carries_each_chunk_in_mining_order() {
        let snap = ClusterSnapshot::default();
        let reference = snap
            .upsert(chunked(
                1,
                vec![chunk(&["b", "a"], 1_000, 801), chunk(&["c"], 50, 400)],
            ))
            .expect("new");
        let chunks: Vec<_> = reference
            .chunks
            .iter()
            .map(|chunk| (chunk.txids.clone(), chunk.fee, chunk.vsize))
            .collect();
        assert_eq!(
            chunks,
            vec![
                (Some(txids(&["b", "a"])), 1_000, 201),
                (Some(txids(&["c"])), 50, 100)
            ],
            "vsize rounds each chunk's weight up"
        );
    }

    #[test]
    fn ref_without_txids_keeps_everything_but_the_member_txids() {
        let cluster = chunked(
            1,
            vec![chunk(&["b", "a"], 1_000, 801), chunk(&["c"], 50, 400)],
        );
        let full = ClusterRef::from(&cluster);
        let without = cluster.ref_without_txids();

        assert!(without.chunks.iter().all(|chunk| chunk.txids.is_none()));
        let shape = |r: &ClusterRef| {
            (
                r.id,
                r.chunks
                    .iter()
                    .map(|chunk| (chunk.tx_count, chunk.fee, chunk.vsize))
                    .collect::<Vec<_>>(),
                r.total_vsize,
                r.total_fee,
                r.first_seen_at,
            )
        };
        assert_eq!(shape(&without), shape(&full));
        assert_eq!(
            without
                .chunks
                .iter()
                .map(|chunk| chunk.tx_count)
                .collect::<Vec<_>>(),
            vec![2, 1]
        );
    }

    #[test]
    fn len_tracks_the_active_cluster_count() {
        let snap = ClusterSnapshot::default();
        assert_eq!(snap.len(), 0);
        assert!(snap.is_empty());

        snap.upsert(cluster(1, txids(&["a"]), 10, 20));
        snap.upsert(cluster(2, txids(&["b"]), 10, 20));
        assert_eq!(snap.len(), 2);
        assert!(!snap.is_empty());

        snap.remove(1);
        assert_eq!(snap.len(), 1);
    }

    #[test]
    fn remove_reports_only_tracked_clusters() {
        let snap = ClusterSnapshot::default();
        snap.upsert(cluster(1, txids(&["a"]), 50, 100));
        assert!(snap.remove(1));
        assert!(!snap.remove(1)); // already gone
        assert!(!snap.remove(2)); // never tracked
    }

    #[test]
    fn get_active_returns_full_set_then_seed_replaces() {
        let snap = ClusterSnapshot::default();
        snap.upsert(cluster(1, txids(&["a"]), 50, 100));
        snap.upsert(cluster(2, txids(&["b"]), 60, 200));
        let active = current(&snap);
        assert_eq!(active.upserted.len(), 2);
        assert!(active.removed.is_empty());

        snap.seed([cluster(9, txids(&["z"]), 90, 900)]);
        let active = current(&snap);
        assert_eq!(active.upserted.len(), 1);
        assert_eq!(active.upserted[0].id, 9);
    }

    #[test]
    fn first_seen_at_survives_upsert_and_seed() {
        let seen = OffsetDateTime::UNIX_EPOCH + time::Duration::days(1);
        let snap = ClusterSnapshot::default();

        let mut fresh = cluster(1, txids(&["a"]), 50, 100);
        fresh.first_seen_at = seen;
        assert_eq!(snap.upsert(fresh).unwrap().first_seen_at, seen);
        assert_eq!(current(&snap).upserted[0].first_seen_at, seen);

        let mut seeded = cluster(9, txids(&["z"]), 90, 900);
        seeded.first_seen_at = seen;
        snap.seed([seeded]);
        assert_eq!(current(&snap).upserted[0].first_seen_at, seen);
    }

    #[test]
    fn get_current_chunked_splits_the_set_without_losing_clusters() {
        let snap = ClusterSnapshot::default();
        for id in 1..=5i64 {
            snap.upsert(cluster(id, txids(&["a"]), 50, 100));
        }

        let chunks = snap.get_current_chunked(2);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.upserted.len() <= 2));
        assert!(chunks.iter().all(|c| c.removed.is_empty()));

        let mut ids: Vec<i64> = chunks
            .iter()
            .flat_map(|c| c.upserted.iter().map(|r| r.id))
            .collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn get_current_chunked_on_empty_snapshot_yields_no_frames() {
        assert!(ClusterSnapshot::default().get_current_chunked(2).is_empty());
    }

    #[test]
    fn stats_on_empty_snapshot_is_zero() {
        let snap = ClusterSnapshot::default();
        assert_eq!(snap.stats(), ClusterStats::default());
    }

    #[test]
    fn stats_sums_across_clusters() {
        let snap = ClusterSnapshot::default();
        snap.upsert(cluster(1, txids(&["a", "b"]), 50, 100));
        snap.upsert(cluster(2, txids(&["c", "d", "e"]), 30, 60));

        let stats = snap.stats();
        assert_eq!(stats.cluster_count, 2);
        assert_eq!(stats.tx_count, 5);
        assert_eq!(stats.total_weight, 80);
        assert_eq!(stats.total_fee, 160);
    }

    #[test]
    fn stats_reflects_upsert_remove_and_seed() {
        let snap = ClusterSnapshot::default();
        snap.upsert(cluster(1, txids(&["a"]), 10, 20));
        snap.upsert(cluster(2, txids(&["b", "c"]), 15, 25));
        assert_eq!(snap.stats().cluster_count, 2);

        snap.remove(1);
        let stats = snap.stats();
        assert_eq!(
            stats,
            ClusterStats {
                cluster_count: 1,
                tx_count: 2,
                total_weight: 15,
                total_fee: 25,
            }
        );

        snap.seed([cluster(9, txids(&["z", "y", "x"]), 90, 900)]);
        let stats = snap.stats();
        assert_eq!(
            stats,
            ClusterStats {
                cluster_count: 1,
                tx_count: 3,
                total_weight: 90,
                total_fee: 900,
            }
        );
    }

    fn live(slice: &[&str]) -> HashSet<String> {
        slice.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn missing_member_count_is_zero_when_all_members_are_live() {
        let snap = ClusterSnapshot::default();
        snap.upsert(cluster(1, txids(&["a", "b"]), 50, 100));
        snap.upsert(cluster(2, txids(&["c"]), 30, 60));

        assert_eq!(snap.missing_member_count(&live(&["a", "b", "c"])), 0);
    }

    #[test]
    fn missing_member_count_sums_missing_members_across_clusters() {
        let snap = ClusterSnapshot::default();
        snap.upsert(cluster(1, txids(&["a", "b"]), 50, 100));
        snap.upsert(cluster(2, txids(&["c", "d"]), 30, 60));

        // three missing across two clusters: counting clusters that have a
        // missing member, or stopping at the first one, would both read 2
        assert_eq!(snap.missing_member_count(&live(&["c"])), 3);
    }

    #[test]
    fn missing_member_count_on_empty_snapshot_is_zero() {
        let snap = ClusterSnapshot::default();
        assert_eq!(snap.missing_member_count(&live(&["a"])), 0);
        assert_eq!(snap.missing_member_count(&HashSet::new()), 0);
    }
}
