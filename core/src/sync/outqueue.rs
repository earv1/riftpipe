//! The mesh drivers' single outbound queue: whole messages, FIFO, so one message's
//! chunk frames go out back-to-back (no cross-message interleaving at receivers);
//! a queued, not-yet-sent LWW update for a path is replaced by a newer one, and a
//! queued re-assert of the same tombstone is replaced by a later one (it only grows);
//! over a byte budget the oldest sheddable message is dropped (anti-entropy
//! repairs it) — auth messages (Trust/Epoch/Request) and the tiny protocol
//! `Version` announce are never shed.
use crate::sync::telemetry::OutQueueStats;
use crate::sync::{encode_mesh_frames, MeshMsg, SyncMsg};
use std::collections::VecDeque;

pub const OUT_QUEUE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Dedicated byte budget for the lowest-priority [`Priority::Bulk`] lane, strictly below
/// [`OUT_QUEUE_MAX_BYTES`] so bulk catch-up/resend bursts can never starve or cause shedding
/// of [`Priority::Control`] or [`Priority::Live`] traffic.
pub const OUT_QUEUE_BULK_MAX_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Swarm,
    Neighbors,
}

/// Outbound queue priority lane, drained in strict order: `Control` -> `Live` -> `Bulk`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Protocol version and auth/trust/epoch messages: drained first, never shed.
    Control,
    /// Interactive live edits, `Hello`, `Resync`, `StateDigest`, `ResyncRequest`, `Presence`.
    Live,
    /// Paced bulk catch-up replies and full resends: isolated byte cap, drained last.
    Bulk,
}

/// The coalescing key for a not-yet-wrapped sync message: `Some("lww:<path>")` for `Lww` (a newer
/// version supersedes it for every receiver); `Some("rec:<path>")` for a `Record` (it always carries
/// the row's FULL field state, which only grows by join, so a full record supersedes a queued older
/// one; the newer one goes to the back, so it never jumps ahead of a later `Delete`);
/// `Some("del:<path>:<first id>")` for a `Delete` (a
/// later re-assert of the same tombstone — same first id; `tomb_msg` only ever grows ids, `seen`,
/// `vv` and `version` — supersedes a queued older one); `None` for everything else, including
/// `Restore` (never moved or dropped by coalescing, so it can't be reordered after a `Delete` it
/// overrules) and `TextDelta`.
pub fn coalesce_key(msg: &SyncMsg) -> Option<String> {
    match msg {
        SyncMsg::Lww { path, .. } | SyncMsg::BlobManifest { path, .. } => Some(format!("lww:{path}")),
        SyncMsg::Record { path, .. } => Some(format!("rec:{path}")),
        SyncMsg::Delete { path, ids, .. } => ids.first().map(|id| format!("del:{path}:{id:016x}")),
        SyncMsg::StateDigest { .. } => Some("__state_digest".into()),
        SyncMsg::ResyncRequest => Some("__resync_request".into()),
        _ => None,
    }
}

struct Item {
    scope: Scope,
    key: Option<String>,
    frames: Vec<Vec<u8>>,
    bytes: usize,
}

pub struct OutQueue {
    control: VecDeque<Item>,
    live: VecDeque<Item>,
    bulk: VecDeque<Item>,
    control_bytes: usize,
    live_bytes: usize,
    bulk_bytes: usize,
    max_bytes: usize,
    bulk_max_bytes: usize,
    shed: u64,
    coalesced: u64,
}

impl Default for OutQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl OutQueue {
    pub fn new() -> Self {
        OutQueue {
            control: VecDeque::new(),
            live: VecDeque::new(),
            bulk: VecDeque::new(),
            control_bytes: 0,
            live_bytes: 0,
            bulk_bytes: 0,
            max_bytes: OUT_QUEUE_MAX_BYTES,
            bulk_max_bytes: OUT_QUEUE_BULK_MAX_BYTES,
            shed: 0,
            coalesced: 0,
        }
    }

    pub fn with_max_bytes(n: usize) -> Self {
        OutQueue {
            control: VecDeque::new(),
            live: VecDeque::new(),
            bulk: VecDeque::new(),
            control_bytes: 0,
            live_bytes: 0,
            bulk_bytes: 0,
            max_bytes: n,
            bulk_max_bytes: OUT_QUEUE_BULK_MAX_BYTES.min(n),
            shed: 0,
            coalesced: 0,
        }
    }

    pub fn push(&mut self, scope: Scope, key: Option<String>, msg: &MeshMsg) {
        // Not `Version`: shedding it while the `Presence` pushed right after it
        // survives makes peers report a pre-versioning peer (`theirs=0`).
        let sheddable = matches!(
            msg,
            MeshMsg::Sync(_) | MeshMsg::SignedSync(_) | MeshMsg::Sealed(_) | MeshMsg::Presence { .. }
        );
        let priority = if sheddable { Priority::Live } else { Priority::Control };
        self.push_with_priority(scope, key, msg, priority);
    }

    pub fn push_bulk(&mut self, scope: Scope, key: Option<String>, msg: &MeshMsg) {
        self.push_with_priority(scope, key, msg, Priority::Bulk);
    }

    pub fn push_with_priority(
        &mut self,
        scope: Scope,
        key: Option<String>,
        msg: &MeshMsg,
        priority: Priority,
    ) {
        let frames = encode_mesh_frames(msg);
        if frames.is_empty() {
            return;
        }
        if let Some(k) = &key {
            match priority {
                Priority::Control => {
                    let (removed_bytes, removed_count) = retain_coalesced(&mut self.control, k, scope);
                    self.control_bytes -= removed_bytes;
                    self.coalesced += removed_count;
                }
                Priority::Live => {
                    let (removed_live_bytes, removed_live_count) = retain_coalesced(&mut self.live, k, scope);
                    self.live_bytes -= removed_live_bytes;
                    self.coalesced += removed_live_count;
                    // A live update for `k` supersedes any stale queued bulk item for `k`.
                    let (removed_bulk_bytes, removed_bulk_count) = retain_coalesced(&mut self.bulk, k, scope);
                    self.bulk_bytes -= removed_bulk_bytes;
                    self.coalesced += removed_bulk_count;
                }
                Priority::Bulk => {
                    let (removed_bytes, removed_count) = retain_coalesced(&mut self.bulk, k, scope);
                    self.bulk_bytes -= removed_bytes;
                    self.coalesced += removed_count;
                }
            }
        }
        let bytes: usize = frames.iter().map(Vec::len).sum();
        let item = Item { scope, key, frames, bytes };
        match priority {
            Priority::Control => {
                self.control_bytes += bytes;
                self.control.push_back(item);
            }
            Priority::Live => {
                self.live_bytes += bytes;
                self.live.push_back(item);
                while self.control_bytes + self.live_bytes > self.max_bytes && self.live.len() > 1 {
                    let removed = self.live.pop_front().expect("live.len() > 1");
                    self.live_bytes -= removed.bytes;
                    self.shed += 1;
                }
            }
            Priority::Bulk => {
                self.bulk_bytes += bytes;
                self.bulk.push_back(item);
                while self.bulk_bytes > self.bulk_max_bytes && self.bulk.len() > 1 {
                    let removed = self.bulk.pop_front().expect("bulk.len() > 1");
                    self.bulk_bytes -= removed.bytes;
                    self.shed += 1;
                }
            }
        }
    }

    pub fn pop(&mut self) -> Option<(Scope, Vec<Vec<u8>>)> {
        if let Some(item) = self.control.pop_front() {
            self.control_bytes -= item.bytes;
            return Some((item.scope, item.frames));
        }
        if let Some(item) = self.live.pop_front() {
            self.live_bytes -= item.bytes;
            return Some((item.scope, item.frames));
        }
        if let Some(item) = self.bulk.pop_front() {
            self.bulk_bytes -= item.bytes;
            return Some((item.scope, item.frames));
        }
        None
    }

    pub fn len(&self) -> usize {
        self.control.len() + self.live.len() + self.bulk.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn bytes(&self) -> usize {
        self.control_bytes + self.live_bytes + self.bulk_bytes
    }

    pub fn queued_bytes(&self) -> usize {
        self.bytes()
    }

    pub fn bulk_bytes(&self) -> usize {
        self.bulk_bytes
    }

    pub fn shed(&self) -> u64 {
        self.shed
    }

    pub fn coalesced(&self) -> u64 {
        self.coalesced
    }

    /// Read-only snapshot of queue depth, byte usage, capacity buildup percentage,
    /// and cumulative shed/coalesce counters.
    pub fn stats(&self) -> OutQueueStats {
        let bytes = self.bytes();
        let max_bytes = self.max_bytes;
        let buildup_pct = if max_bytes == 0 {
            0.0
        } else {
            (bytes as f64 / max_bytes as f64) * 100.0
        };
        OutQueueStats {
            len: self.len(),
            bytes,
            bulk_bytes: self.bulk_bytes(),
            max_bytes,
            buildup_pct,
            shed_total: self.shed(),
            coalesced_total: self.coalesced(),
        }
    }
}

fn retain_coalesced(lane: &mut VecDeque<Item>, key: &str, scope: Scope) -> (usize, u64) {
    let mut removed_bytes = 0usize;
    let mut removed_count = 0u64;
    lane.retain(|item| {
        let matches = item.key.as_deref() == Some(key)
            && (scope == Scope::Swarm || item.scope == Scope::Neighbors);
        if matches {
            removed_bytes += item.bytes;
            removed_count += 1;
        }
        !matches
    });
    (removed_bytes, removed_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::identity::DeviceKey;

    fn lww(path: &str, version: u64) -> MeshMsg {
        MeshMsg::Sync(SyncMsg::Lww { path: path.into(), version, bytes: vec![0; 10] })
    }

    fn unkeyed(path: &str) -> MeshMsg {
        MeshMsg::Sync(SyncMsg::Resync { path: path.into() })
    }

    #[test]
    fn fifo_order() {
        let mut q = OutQueue::new();
        q.push(Scope::Swarm, None, &unkeyed("a"));
        q.push(Scope::Swarm, None, &unkeyed("b"));
        q.push(Scope::Swarm, None, &unkeyed("c"));
        for p in ["a", "b", "c"] {
            let (scope, frames) = q.pop().unwrap();
            assert_eq!(scope, Scope::Swarm);
            assert_eq!(frames, encode_mesh_frames(&unkeyed(p)));
        }
        assert!(q.pop().is_none());
    }

    #[test]
    fn newer_lww_replaces_queued_one() {
        let mut q = OutQueue::new();
        q.push(Scope::Swarm, Some("lww:a".into()), &lww("a", 1));
        q.push(Scope::Swarm, None, &unkeyed("x"));
        q.push(Scope::Swarm, Some("lww:a".into()), &lww("a", 2));

        let (_, f1) = q.pop().unwrap();
        assert_eq!(f1, encode_mesh_frames(&unkeyed("x")));
        let (_, f2) = q.pop().unwrap();
        assert_eq!(f2, encode_mesh_frames(&lww("a", 2)));
        assert!(q.pop().is_none());
        assert_eq!(q.coalesced(), 1);
    }

    #[test]
    fn scope_rules() {
        let mut q = OutQueue::new();
        // Swarm then Neighbors: both stay (a Neighbors-scoped update doesn't
        // reach every Swarm receiver, so it can't supersede a swarm-wide one).
        q.push(Scope::Swarm, Some("lww:a".into()), &lww("a", 1));
        q.push(Scope::Neighbors, Some("lww:a".into()), &lww("a", 2));
        assert_eq!(q.len(), 2);

        let mut q = OutQueue::new();
        // Neighbors then Swarm: the swarm-wide update supersedes the
        // neighbors-only one (it reaches at least as far).
        q.push(Scope::Neighbors, Some("lww:a".into()), &lww("a", 1));
        q.push(Scope::Swarm, Some("lww:a".into()), &lww("a", 2));
        assert_eq!(q.len(), 1);
        let (_, frames) = q.pop().unwrap();
        assert_eq!(frames, encode_mesh_frames(&lww("a", 2)));
    }

    #[test]
    fn chunked_message_pops_whole() {
        let big = MeshMsg::Sync(SyncMsg::Lww { path: "big.bin".into(), version: 1, bytes: vec![7; 20_000] });
        let mut q = OutQueue::new();
        q.push(Scope::Swarm, Some("lww:big.bin".into()), &big);
        let (_, frames) = q.pop().unwrap();
        assert!(frames.len() > 1, "a 20 KB Lww must chunk");
        assert!(q.pop().is_none());
    }

    #[test]
    fn sheds_oldest_content_never_auth() {
        let mut q = OutQueue::with_max_bytes(10_000);
        q.push(Scope::Swarm, None, &MeshMsg::Trust(DeviceKey::from_seed(&[1; 32]).genesis()));
        for i in 0..4 {
            q.push(
                Scope::Swarm,
                None,
                &MeshMsg::Sync(SyncMsg::Lww { path: format!("f{i}"), version: 1, bytes: vec![0; 3_000] }),
            );
        }
        assert!(q.shed() >= 1);
        let (first_scope, first_frames) = q.pop().unwrap();
        assert_eq!(first_scope, Scope::Swarm);
        assert_eq!(
            first_frames,
            encode_mesh_frames(&MeshMsg::Trust(DeviceKey::from_seed(&[1; 32]).genesis())),
            "the Trust message is still first"
        );
        // The last-pushed item is still present.
        let remaining: Vec<_> = std::iter::from_fn(|| q.pop()).collect();
        assert!(
            remaining
                .iter()
                .any(|(_, frames)| *frames
                    == encode_mesh_frames(&MeshMsg::Sync(SyncMsg::Lww {
                        path: "f3".into(),
                        version: 1,
                        bytes: vec![0; 3_000]
                    }))),
            "the last-pushed item must survive shedding"
        );
    }

    fn delete(path: &str, ids: &[u64]) -> SyncMsg {
        SyncMsg::Delete { path: path.into(), ids: ids.to_vec(), seen: vec![], origin: None, vv: vec![], version: 1 }
    }

    /// Push `msg` keyed by [`coalesce_key`], as the drivers do.
    fn push_keyed(q: &mut OutQueue, msg: SyncMsg) {
        let key = coalesce_key(&msg);
        q.push(Scope::Swarm, key, &MeshMsg::Sync(msg));
    }

    #[test]
    fn newer_delete_replaces_queued_one_but_never_crosses_kinds() {
        let text = SyncMsg::TextDelta { path: "a".into(), ops: vec![1, 2, 3], vv: vec![], origin: None };
        let mut q = OutQueue::new();
        push_keyed(&mut q, SyncMsg::Lww { path: "a".into(), version: 1, bytes: vec![0; 10] });
        push_keyed(&mut q, delete("a", &[7]));
        push_keyed(&mut q, SyncMsg::TextDelta { path: "a".into(), ops: vec![1, 2, 3], vv: vec![], origin: None });
        push_keyed(&mut q, delete("a", &[7, 9]));

        let popped: Vec<_> = std::iter::from_fn(|| q.pop().map(|(_, f)| f)).collect();
        assert_eq!(
            popped,
            vec![
                encode_mesh_frames(&lww("a", 1)),
                encode_mesh_frames(&MeshMsg::Sync(text)),
                encode_mesh_frames(&MeshMsg::Sync(delete("a", &[7, 9]))),
            ],
            "the re-assert replaced the older Delete; the Lww and TextDelta stay, in order"
        );
        assert_eq!(q.coalesced(), 1);
    }

    #[test]
    fn newer_record_replaces_queued_one() {
        let rec = |v: u64| SyncMsg::Record {
            path: "p".into(),
            fields: vec![("k".into(), crate::file_types::record::Field { value: Some("v".into()), version: v })],
        };
        assert_eq!(coalesce_key(&rec(1)).as_deref(), Some("rec:p"));
        let mut q = OutQueue::new();
        push_keyed(&mut q, rec(1));
        push_keyed(&mut q, delete("p", &[7]));
        push_keyed(&mut q, rec(2));
        let popped: Vec<_> = std::iter::from_fn(|| q.pop().map(|(_, f)| f)).collect();
        assert_eq!(
            popped,
            vec![encode_mesh_frames(&MeshMsg::Sync(delete("p", &[7]))), encode_mesh_frames(&MeshMsg::Sync(rec(2)))],
            "the newer full record replaced the older one at the back, after the Delete"
        );
        assert_eq!(q.coalesced(), 1);
    }

    #[test]
    fn restore_is_never_coalesced_or_reordered() {
        let mut q = OutQueue::new();
        push_keyed(&mut q, delete("p", &[1]));
        push_keyed(&mut q, SyncMsg::Restore { path: "p".into(), ids: vec![1] });
        push_keyed(&mut q, delete("p", &[2]));

        let popped: Vec<_> = std::iter::from_fn(|| q.pop().map(|(_, f)| f)).collect();
        assert_eq!(
            popped,
            vec![
                encode_mesh_frames(&MeshMsg::Sync(delete("p", &[1]))),
                encode_mesh_frames(&MeshMsg::Sync(SyncMsg::Restore { path: "p".into(), ids: vec![1] })),
                encode_mesh_frames(&MeshMsg::Sync(delete("p", &[2]))),
            ],
        );
        assert_eq!(q.coalesced(), 0, "a fresh deletion (new first id) never coalesces with the old one");
    }

    #[test]
    fn deletes_are_sheddable() {
        let mut q = OutQueue::with_max_bytes(3_000);
        let big_delete = |i: u64| SyncMsg::Delete {
            path: format!("f{i}"),
            ids: vec![i],
            seen: vec![[0; 32]; 16],
            origin: None,
            vv: (0..40).map(|n| (format!("agent-{n:04}"), n)).collect(),
            version: 1,
        };
        for i in 0..6 {
            push_keyed(&mut q, big_delete(i));
        }
        assert!(q.shed() >= 1, "over budget, a queued Delete is shed like any content");
        assert!(q.bytes() <= 3_000);
    }

    #[test]
    fn version_is_never_shed() {
        let mut q = OutQueue::with_max_bytes(5_000);
        let version = MeshMsg::Version { id: [7; 32], proto: 5 };
        q.push(Scope::Swarm, None, &version);
        q.push(Scope::Swarm, None, &MeshMsg::Presence { id: [7; 32], neighbors: vec![] });
        for i in 0..4 {
            q.push(
                Scope::Swarm,
                None,
                &MeshMsg::Sync(SyncMsg::Lww { path: format!("f{i}"), version: 1, bytes: vec![0; 3_000] }),
            );
        }
        assert!(q.shed() >= 1, "over budget, something went");
        assert_eq!(q.pop().unwrap().1, encode_mesh_frames(&version), "the Version announce survives, first");
    }

    #[test]
    fn only_auth_over_budget_is_kept() {
        let mut q = OutQueue::with_max_bytes(10);
        q.push(Scope::Swarm, None, &MeshMsg::Trust(DeviceKey::from_seed(&[1; 32]).genesis()));
        q.push(Scope::Swarm, None, &MeshMsg::Trust(DeviceKey::from_seed(&[2; 32]).genesis()));
        assert!(q.pop().is_some());
        assert!(q.pop().is_some());
        assert!(q.pop().is_none());
        assert_eq!(q.shed(), 0);
    }

    #[test]
    fn bulk_flood_never_sheds_control_or_live_and_drains_last() {
        let mut q = OutQueue::new();
        let ver = MeshMsg::Version { id: [1; 32], proto: 9 };
        let live = MeshMsg::Sync(SyncMsg::Lww { path: "live.bin".into(), version: 1, bytes: vec![7; 64] });
        q.push(Scope::Swarm, None, &ver);
        q.push(Scope::Swarm, Some("lww:live.bin".into()), &live);

        // Flood 8 MiB into Bulk lane.
        let chunk = vec![0xABu8; 256 * 1024];
        for i in 0..32 {
            let m = MeshMsg::Sync(SyncMsg::Lww {
                path: format!("bulk-{i}.bin"),
                version: 1,
                bytes: chunk.clone(),
            });
            q.push_bulk(Scope::Swarm, Some(format!("lww:bulk-{i}.bin")), &m);
        }

        assert!(q.bulk_bytes() <= OUT_QUEUE_BULK_MAX_BYTES);
        assert!(q.shed() > 0, "bulk flood must shed excess bulk items");

        // Control drains first, then Live, then Bulk.
        assert_eq!(q.pop().unwrap().1, encode_mesh_frames(&ver));
        assert_eq!(q.pop().unwrap().1, encode_mesh_frames(&live));
        assert!(q.pop().is_some(), "some bulk items remain");
    }

    #[test]
    fn live_update_supersedes_queued_bulk_for_same_key() {
        let mut q = OutQueue::new();
        let bulk_old = MeshMsg::Sync(SyncMsg::Lww { path: "a.bin".into(), version: 1, bytes: vec![1; 16] });
        let live_new = MeshMsg::Sync(SyncMsg::Lww { path: "a.bin".into(), version: 2, bytes: vec![2; 16] });
        q.push_bulk(Scope::Swarm, Some("lww:a.bin".into()), &bulk_old);
        assert_eq!(q.len(), 1);
        assert!(q.bulk_bytes() > 0);

        q.push(Scope::Swarm, Some("lww:a.bin".into()), &live_new);
        assert_eq!(q.len(), 1, "stale bulk item must be coalesced away");
        assert_eq!(q.bulk_bytes(), 0);
        assert_eq!(q.coalesced(), 1);
        assert_eq!(q.pop().unwrap().1, encode_mesh_frames(&live_new));
        assert!(q.pop().is_none());
    }
}
