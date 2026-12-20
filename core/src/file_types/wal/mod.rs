//! `wal-db` core: append-only **frames** + a deterministic **linearizer**
//! (`docs/planned/wal-db.md`). The log-native multi-writer primitive — where text
//! uses a CRDT, a WAL keeps whole frames intact and agrees on their *order*.
//!
//! `linearize()` folds the causal DAG of frames into one total order: causality
//! first (a frame after its `deps`), concurrency ties broken by `(writer, seq)`.
//! It's order-independent + idempotent, so two replicas holding the same frame set
//! produce the identical sequence — convergence for N writers, like the CRDT.

pub mod segments;

pub use segments::{
    combined_frame_seq, inspect_replica, inspect_wal_bytes, is_segment_confirmed,
    is_segment_layer1_confirmed, is_segment_layer2_confirmed, is_valid_utc_date,
    parse_wal_date, parse_wal_segment, plan_wal_retention, utc_date_from_ms,
    wal_segment_filename, wal_segment_path, wal_telemetry_stats, EvictionReason,
    ParsedWalSegment, PlannedEviction, RetentionPlan, WalProgress, WalSegmentEntry,
    WalSegmentInspection, DEFAULT_LOCAL_WAL_CAP_BYTES, DEFAULT_WAL_SEGMENT_MAX_BYTES,
    DEFAULT_WEB_WAL_CAP_BYTES,
};

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// A frame's identity: which writer produced it, and its seq in that writer's log.
pub type FrameId = (String, u64);

/// One append-only entry. `deps` is what the writer had seen when it appended (its
/// frontier), giving the causal DAG; `payload` is opaque app bytes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Frame {
    pub writer: String,
    pub seq: u64,
    pub deps: Vec<FrameId>,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn id(&self) -> FrameId {
        (self.writer.clone(), self.seq)
    }
}

/// Largest tree-dialect payload, in bytes (one `.wal` line).
pub const WAL_MAX_PAYLOAD: usize = 16 * 1024;
/// Most deps a frame may list (`append` keeps the last `WAL_MAX_DEPS` tips).
pub const WAL_MAX_DEPS: usize = 64;
/// Longest writer id, in bytes.
pub const WAL_MAX_WRITER_LEN: usize = 64;
/// Highest seq: watermarks ride `Hello` as `usize`, 32-bit on wasm32.
pub const WAL_MAX_SEQ: u64 = u32::MAX as u64;

/// A tree-dialect writer id: `[A-Za-z0-9_.~-]{1,64}` (it heads a `.wal` line).
pub fn valid_writer(w: &str) -> bool {
    !w.is_empty()
        && w.len() <= WAL_MAX_WRITER_LEN
        && w.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'~'))
}

/// A tree-dialect payload: UTF-8, one line (no `\n`/`\r`), at most [`WAL_MAX_PAYLOAD`] bytes.
pub fn valid_payload(p: &[u8]) -> bool {
    p.len() <= WAL_MAX_PAYLOAD && std::str::from_utf8(p).is_ok() && !p.contains(&b'\n') && !p.contains(&b'\r')
}

/// A frame valid under the tree-dialect rules; `Replica` itself accepts any frame
/// (folder mode carries binary payloads).
pub fn valid_frame(f: &Frame) -> bool {
    valid_writer(&f.writer)
        && f.seq <= WAL_MAX_SEQ
        && f.deps.len() <= WAL_MAX_DEPS
        && valid_payload(&f.payload)
        && f.deps.iter().all(|(w, s)| valid_writer(w) && *s <= WAL_MAX_SEQ && !(*w == f.writer && *s >= f.seq))
}

/// `f.deps` plus the implicit `(writer, seq - 1)`, sorted and deduped.
fn effective_deps(f: &Frame) -> Vec<FrameId> {
    let mut deps = f.deps.clone();
    if f.seq > 0 {
        deps.push((f.writer.clone(), f.seq - 1));
    }
    deps.sort();
    deps.dedup();
    deps
}

/// Result of applying a batch of remote frames to a [`Replica`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalApplyDelta {
    /// Every incoming frame was already present or only added pending (unlinearizable)
    /// frames; the canonical linearized output did not change.
    NoOp,
    /// All newly accepted frames causally follow the previous linearized tail
    /// (with zero pending frames prior and no slot equivocation).
    /// `bytes` contains only the newly encoded canonical lines (each ending in `\n`).
    Append { bytes: Vec<u8> },
    /// Replica was previously empty, cache was cold, pending frames existed, or at least
    /// one frame could not be appended purely after the previous tail (out-of-order,
    /// concurrent, or equivocation). `bytes` is the full canonical `encode_lines()` output.
    FullRewrite { bytes: Vec<u8> },
}

#[derive(Clone)]
struct LinearizeCache {
    tail: Option<FrameId>,
    len: usize,
    hasher: blake3::Hasher,
}

#[derive(Clone)]
struct WriterPrefixCache {
    hasher: blake3::Hasher,
    hashes: Vec<u32>,
}

/// The union of frames from every writer — a causal DAG that linearizes
/// deterministically.
#[derive(Default)]
pub struct Replica {
    frames: BTreeMap<FrameId, Frame>,
    lin_cache: Option<LinearizeCache>,
    prefix_cache: BTreeMap<String, WriterPrefixCache>,
}

impl Replica {
    pub fn new() -> Self {
        Self::default()
    }

    fn update_prefix_cache(&mut self, writer: &str, inserted_seq: u64) {
        let cache = match self.prefix_cache.get_mut(writer) {
            Some(c) => c,
            None => {
                if inserted_seq > 0 {
                    return;
                }
                let mut hasher = blake3::Hasher::new();
                hasher.update(writer.as_bytes());
                self.prefix_cache
                    .entry(writer.to_string())
                    .or_insert(WriterPrefixCache { hasher, hashes: Vec::new() })
            }
        };
        let needs_advance = if inserted_seq < cache.hashes.len() as u64 {
            cache.hasher = blake3::Hasher::new();
            cache.hasher.update(writer.as_bytes());
            cache.hashes.clear();
            true
        } else {
            inserted_seq == cache.hashes.len() as u64
        };
        if needs_advance {
            let mut key = (writer.to_string(), cache.hashes.len() as u64);
            while let Some(f) = self.frames.get(&key) {
                let enc = postcard::to_allocvec(f).unwrap_or_default();
                cache.hasher.update(&enc);
                let hash = u32::from_le_bytes(
                    cache.hasher.finalize().as_bytes()[..4].try_into().expect("4 bytes"),
                );
                cache.hashes.push(hash);
                match key.1.checked_add(1) {
                    Some(next) => key.1 = next,
                    None => break,
                }
            }
        }
    }

    /// Merge a frame in (idempotent — re-adding is a no-op). Returns `true` iff
    /// the replica changed, so callers can tell "changed" from "already had it".
    /// Equivocation: two frames claiming one id — the smaller encoding wins on every
    /// replica, whatever the arrival order.
    pub fn add(&mut self, frame: Frame) -> bool {
        let id = frame.id();
        match self.frames.get(&id) {
            None => {
                self.frames.insert(id.clone(), frame);
                self.lin_cache = None;
                self.update_prefix_cache(&id.0, id.1);
                true
            }
            Some(held) if *held == frame => false,
            Some(held) => {
                let held_enc = postcard::to_allocvec(held).unwrap_or_default();
                let new_enc = postcard::to_allocvec(&frame).unwrap_or_default();
                if new_enc < held_enc {
                    self.frames.insert(id.clone(), frame);
                    self.lin_cache = None;
                    self.update_prefix_cache(&id.0, id.1);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Append a new local frame for `writer`, depending on the causally complete
    /// frontier (so one missing frame can't block later local appends).
    pub fn append(&mut self, writer: &str, payload: Vec<u8>) -> Frame {
        let seq = self.next_seq(writer);
        let frame = Frame { writer: writer.to_string(), seq, deps: self.ready_frontier(), payload };
        self.add(frame.clone());
        frame
    }

    /// Append several local frames for `writer` in order, computing the frontier once: the
    /// first depends on the causally complete frontier, each later one on the frame before it
    /// (exactly what repeated [`append`](Self::append)s produce, without re-linearizing the
    /// log per frame).
    pub fn append_batch(&mut self, writer: &str, payloads: Vec<Vec<u8>>) -> Vec<Frame> {
        let mut deps = self.ready_frontier();
        let mut seq = self.next_seq(writer);
        let mut out = Vec::with_capacity(payloads.len());
        // reason: keep explicit seq increment alongside deps update in WAL batch append
        #[allow(clippy::explicit_counter_loop)]
        for payload in payloads {
            let frame = Frame { writer: writer.to_string(), seq, deps, payload };
            self.add(frame.clone());
            deps = vec![frame.id()];
            seq += 1;
            out.push(frame);
        }
        out
    }

    /// The seq `writer`'s next append takes: one past its contiguous prefix (0 if it has none).
    /// Frames held above a gap don't count, so a forged far-future frame can't push the
    /// writer's own appends behind a gap nobody fills. (Tree-dialect callers refuse to go past
    /// [`WAL_MAX_SEQ`].)
    pub fn next_seq(&self, writer: &str) -> u64 {
        self.prefix_cache.get(writer).map_or(0, |c| c.hashes.len() as u64)
    }

    /// The tips of the linearizable frames — ids no ready frame depends on — capped
    /// at the last [`WAL_MAX_DEPS`].
    fn ready_frontier(&self) -> Vec<FrameId> {
        let ready = self.linearize();
        let mut is_dep: BTreeSet<FrameId> = BTreeSet::new();
        for f in &ready {
            is_dep.extend(effective_deps(f));
        }
        let mut tips: Vec<FrameId> = ready.iter().map(|f| f.id()).filter(|id| !is_dep.contains(id)).collect();
        tips.sort();
        if tips.len() > WAL_MAX_DEPS {
            tips.drain(..tips.len() - WAL_MAX_DEPS);
        }
        tips
    }

    /// Frame ids this replica is missing relative to `have` (a per-writer high-water
    /// map) — for catching a neighbor up over the mesh.
    pub fn missing_for(&self, have: &BTreeMap<String, u64>) -> Vec<&Frame> {
        self.frames
            .values()
            .filter(|f| have.get(&f.writer).map(|&hw| f.seq > hw).unwrap_or(true))
            .collect()
    }

    /// Per-writer contiguous watermark — the highest seq `s` with every seq `0..=s`
    /// held (a writer missing seq 0 is absent). The compact "what I have" to
    /// exchange: a frame lost above a gap is re-sent until the gap fills.
    pub fn watermarks(&self) -> BTreeMap<String, u64> {
        let mut wm: BTreeMap<String, u64> = BTreeMap::new();
        for (w, cache) in &self.prefix_cache {
            if let Some(last) = cache.hashes.len().checked_sub(1) {
                wm.insert(w.clone(), last as u64);
            }
        }
        wm
    }

    /// The frame held under `id`, if any.
    pub fn get(&self, id: &FrameId) -> Option<&Frame> {
        self.frames.get(id)
    }

    /// Whether a frame with id `id` is held (whatever its content).
    pub fn contains(&self, id: &FrameId) -> bool {
        self.frames.contains_key(id)
    }

    /// A 32-bit fingerprint of `writer`'s frames `0..=upto` (their postcard encodings, in
    /// seq order); `None` unless every one is held. Two replicas with equal watermarks but
    /// different frames for one id (equivocation) disagree here.
    pub fn prefix_hash(&self, writer: &str, upto: u64) -> Option<u32> {
        let idx = usize::try_from(upto).ok()?;
        self.prefix_cache.get(writer)?.hashes.get(idx).copied()
    }

    /// Number of frames held (linearizable or not).
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Frames held but not yet linearizable (waiting on a missing dep).
    pub fn pending(&self) -> usize {
        self.len() - self.linearize().len()
    }

    /// Every frame held, in id order.
    pub fn frames(&self) -> Vec<&Frame> {
        self.frames.values().collect()
    }

    /// Deterministic total order of only causally complete frames; the rest wait
    /// (`pending`). Causal, ties broken by `(writer, seq)`: Kahn's algorithm with a
    /// `(writer, seq)`-ordered ready set → order-independent. A frame is complete
    /// once every dep, plus the implicit `(writer, seq - 1)`, is held and emitted.
    pub fn linearize(&self) -> Vec<&Frame> {
        let mut indegree: BTreeMap<FrameId, usize> = BTreeMap::new();
        let mut dependents: BTreeMap<FrameId, Vec<FrameId>> = BTreeMap::new();
        for (id, f) in &self.frames {
            let deps = effective_deps(f);
            indegree.insert(id.clone(), deps.len());
            for d in deps {
                dependents.entry(d).or_default().push(id.clone());
            }
        }
        let mut ready: BTreeSet<FrameId> =
            indegree.iter().filter(|(_, d)| **d == 0).map(|(id, _)| id.clone()).collect();
        let mut out = Vec::with_capacity(self.frames.len());
        while let Some(id) = ready.pop_first() {
            out.push(&self.frames[&id]);
            if let Some(deps) = dependents.get(&id) {
                for dep in deps {
                    let e = indegree.get_mut(dep).unwrap();
                    *e -= 1;
                    if *e == 0 {
                        ready.insert(dep.clone());
                    }
                }
            }
        }
        out
    }

    /// Linearize, encode canonical lines, and warm the internal linearization cache.
    pub(crate) fn encode_lines_and_cache(&mut self) -> String {
        let ordered = self.linearize();
        let encoded = encode_lines(&ordered);
        let mut hasher = blake3::Hasher::new();
        hasher.update(encoded.as_bytes());
        self.lin_cache = Some(LinearizeCache {
            tail: ordered.last().map(|f| f.id()),
            len: ordered.len(),
            hasher,
        });
        encoded
    }

    /// Apply a batch of remote frames, returning whether the canonical linearized
    /// representation was unchanged (`NoOp`), extended purely at the tail (`Append`),
    /// or requires a full rewrite (`FullRewrite`).
    pub fn apply_remote_frames(&mut self, frames: Vec<Frame>) -> WalApplyDelta {
        self.apply_remote_frames_tracked(frames).1
    }

    /// Same as [`Self::apply_remote_frames`], also returning whether `self.frames`
    /// mutated (including pending-only insertions).
    pub(crate) fn apply_remote_frames_tracked(&mut self, frames: Vec<Frame>) -> (bool, WalApplyDelta) {
        let prior_len = self.frames.len();
        let mut new_set: BTreeSet<FrameId> = BTreeSet::new();
        let mut equivocated = false;
        let mut any_changed = false;

        for frame in frames {
            let id = frame.id();
            match self.frames.get(&id) {
                None => {
                    self.frames.insert(id.clone(), frame);
                    self.update_prefix_cache(&id.0, id.1);
                    new_set.insert(id);
                    any_changed = true;
                }
                Some(held) if *held == frame => {}
                Some(held) => {
                    let held_enc = postcard::to_allocvec(held).unwrap_or_default();
                    let new_enc = postcard::to_allocvec(&frame).unwrap_or_default();
                    if new_enc < held_enc {
                        self.frames.insert(id.clone(), frame);
                        self.update_prefix_cache(&id.0, id.1);
                        equivocated = true;
                        any_changed = true;
                    }
                }
            }
        }

        if !any_changed {
            return (false, WalApplyDelta::NoOp);
        }

        // Fast path: O(k log k) local Kahn when zero prior pending frames existed,
        // no existing slot equivocated, and every newly inserted frame causally
        // follows `last_id` directly or transitively through `new_set`.
        let fast_last_id = if !equivocated && !new_set.is_empty() {
            self.lin_cache
                .as_ref()
                .filter(|c| c.len == prior_len)
                .and_then(|c| c.tail.clone())
        } else {
            None
        };
        if let Some(last_id) = fast_last_id {
            let mut local_indegree: BTreeMap<FrameId, usize> = BTreeMap::new();
            let mut local_dependents: BTreeMap<FrameId, Vec<FrameId>> = BTreeMap::new();
            let mut can_fast = true;

            for id in &new_set {
                let deps = effective_deps(&self.frames[id]);
                let mut deg = 0usize;
                for d in deps {
                    if !self.frames.contains_key(&d) {
                        can_fast = false;
                        break;
                    }
                    if d == last_id || new_set.contains(&d) {
                        deg += 1;
                        local_dependents.entry(d).or_default().push(id.clone());
                    }
                }
                if !can_fast || deg == 0 {
                    can_fast = false;
                    break;
                }
                local_indegree.insert(id.clone(), deg);
            }

            if can_fast {
                let mut ready: BTreeSet<FrameId> = BTreeSet::new();
                if let Some(deps) = local_dependents.get(&last_id) {
                    for dep in deps {
                        let e = local_indegree.get_mut(dep).unwrap();
                        *e -= 1;
                        if *e == 0 {
                            ready.insert(dep.clone());
                        }
                    }
                }
                let mut appended_ids = Vec::with_capacity(new_set.len());
                while let Some(id) = ready.pop_first() {
                    appended_ids.push(id.clone());
                    if let Some(deps) = local_dependents.get(&id) {
                        for dep in deps {
                            let e = local_indegree.get_mut(dep).unwrap();
                            *e -= 1;
                            if *e == 0 {
                                ready.insert(dep.clone());
                            }
                        }
                    }
                }
                if appended_ids.len() == new_set.len() {
                    let appended_refs: Vec<&Frame> = appended_ids.iter().map(|id| &self.frames[id]).collect();
                    let bytes = encode_lines(&appended_refs).into_bytes();
                    if let Some(cache) = self.lin_cache.as_mut() {
                        cache.hasher.update(&bytes);
                        cache.len += appended_ids.len();
                        cache.tail = appended_ids.last().cloned();
                    }
                    return (true, WalApplyDelta::Append { bytes });
                }
            }
        }

        // Fallback: single full linearize().
        let prev_hash: Option<[u8; 32]> = self.lin_cache.as_ref().map(|c| *c.hasher.finalize().as_bytes());
        let ordered = self.linearize();
        if !equivocated && !ordered.iter().any(|f| new_set.contains(&f.id())) {
            // None of the newly inserted frames became linearizable, so the output
            // is guaranteed identical to before (even if `lin_cache` was cold).
            return (true, WalApplyDelta::NoOp);
        }
        let encoded = encode_lines(&ordered);
        let bytes = encoded.into_bytes();
        let mut hasher = blake3::Hasher::new();
        hasher.update(&bytes);
        let new_hash = *hasher.finalize().as_bytes();
        self.lin_cache = Some(LinearizeCache {
            tail: ordered.last().map(|f| f.id()),
            len: ordered.len(),
            hasher,
        });
        if bytes.is_empty() || prev_hash == Some(new_hash) {
            (true, WalApplyDelta::NoOp)
        } else {
            (true, WalApplyDelta::FullRewrite { bytes })
        }
    }
}

/// One `.wal` line: `@<writer> <seq> <deps> <payload>` — `deps` is `-` or
/// `w:s` joined by `,`. Always four fields (an empty payload ends with a space).
pub fn encode_line(f: &Frame) -> String {
    let deps = if f.deps.is_empty() {
        "-".to_string()
    } else {
        f.deps.iter().map(|(w, s)| format!("{w}:{s}")).collect::<Vec<_>>().join(",")
    };
    format!("@{} {} {} {}", f.writer, f.seq, deps, String::from_utf8_lossy(&f.payload))
}

/// Each frame's [`encode_line`], newline-terminated.
pub fn encode_lines(frames: &[&Frame]) -> String {
    let mut out = String::new();
    for f in frames {
        out.push_str(&encode_line(f));
        out.push('\n');
    }
    out
}

/// Parse one `@` line (see [`encode_line`]); `None` if malformed or not a
/// [`valid_frame`].
pub fn decode_line(line: &str) -> Option<Frame> {
    let rest = line.strip_prefix('@')?;
    let (writer, rest) = rest.split_once(' ')?;
    let (seq, rest) = rest.split_once(' ')?;
    let (deps, payload) = rest.split_once(' ')?;
    let seq: u64 = seq.parse().ok()?;
    let deps = if deps == "-" {
        Vec::new()
    } else {
        deps.split(',')
            .map(|d| d.rsplit_once(':').and_then(|(w, s)| Some((w.to_string(), s.parse::<u64>().ok()?))))
            .collect::<Option<Vec<FrameId>>>()?
    };
    let f = Frame { writer: writer.to_string(), seq, deps, payload: payload.as_bytes().to_vec() };
    valid_frame(&f).then_some(f)
}

/// A payload as a raw (unframed) `.wal` line: `\`-escaped if it starts with `@` or `\`.
pub fn raw_line(payload: &str) -> String {
    if payload.starts_with('@') || payload.starts_with('\\') {
        format!("\\{payload}")
    } else {
        payload.to_string()
    }
}

/// A `.wal` file's text, split: framed lines, raw (local-append) payloads with the
/// escape removed, the unterminated tail kept verbatim, and the count of malformed
/// `@` lines dropped.
#[derive(Debug, Default, PartialEq)]
pub struct ParsedLog {
    pub frames: Vec<Frame>,
    pub raw: Vec<String>,
    pub tail: String,
    pub junk: usize,
}

/// Split a `.wal` file's text into [`ParsedLog`].
pub fn parse_lines(text: &str) -> ParsedLog {
    let mut out = ParsedLog::default();
    let mut lines: Vec<&str> = text.split('\n').collect();
    out.tail = lines.pop().unwrap_or_default().to_string();
    for line in lines {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with('@') {
            match decode_line(line) {
                Some(f) => out.frames.push(f),
                None => out.junk += 1,
            }
        } else {
            out.raw.push(line.strip_prefix('\\').unwrap_or(line).to_string());
        }
    }
    out
}

/// Decode a length-prefixed frame log (`u32`-LE length + postcard [`Frame`]).
/// Stops (without erroring) at a truncated or undecodable tail, so a torn local
/// append never poisons the whole file.
fn decode_log(bytes: &[u8]) -> Vec<Frame> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while rest.len() >= 4 {
        let len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        let Some(body) = rest.get(4..4 + len) else {
            break; // torn tail: length says more than the file holds
        };
        match postcard::from_bytes::<Frame>(body) {
            Ok(f) => out.push(f),
            Err(_) => break,
        }
        rest = &rest[4 + len..];
    }
    out
}

/// Encode frames as the on-disk log: `u32`-LE length + postcard, per frame.
fn encode_log(frames: &[&Frame]) -> Vec<u8> {
    let mut out = Vec::new();
    for f in frames {
        let body = postcard::to_allocvec(f).unwrap_or_default();
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
    }
    out
}

/// Write-ahead-log database sync strategy adapter onto [`Replica`] / [`Frame`].
///
/// The on-disk encoding is a sequence of `u32`-LE length-prefixed postcard
/// [`Frame`]s; a truncated or garbled tail is tolerated without error.
pub struct WalDbSyncer {
    replica: Replica,
    /// Per-writer watermarks of everything already shipped via `push_delta`.
    last_pushed: BTreeMap<String, u64>,
    /// Last bytes read from / written to the backing, so re-observing our own
    /// materialized write-back short-circuits without re-decoding.
    last_known: Vec<u8>,
}

impl WalDbSyncer {
    pub fn new(_name: &str) -> Self {
        Self {
            replica: Replica::new(),
            last_pushed: BTreeMap::new(),
            last_known: Vec::new(),
        }
    }
}

impl crate::file_types::strategy::SyncStrategy for WalDbSyncer {
    fn kind(&self) -> crate::file_types::strategy::Kind {
        crate::file_types::strategy::Kind::WalDb
    }

    fn observe(&mut self, current: &[u8]) -> bool {
        if current == self.last_known.as_slice() {
            return false;
        }
        self.last_known = current.to_vec();
        let mut changed = false;
        for frame in decode_log(current) {
            changed |= self.replica.add(frame);
        }
        changed
    }

    fn push_delta(&mut self) -> Option<Vec<u8>> {
        let missing = self.replica.missing_for(&self.last_pushed);
        if missing.is_empty() {
            return None;
        }
        let delta = postcard::to_allocvec(&missing).ok()?;
        self.last_pushed = self.replica.watermarks();
        Some(delta)
    }

    fn state_vector(&self) -> Vec<u8> {
        postcard::to_allocvec(&self.replica.watermarks()).unwrap_or_default()
    }

    fn delta_since(&self, theirs: &[u8]) -> Option<Vec<u8>> {
        let theirs: BTreeMap<String, u64> = postcard::from_bytes(theirs).ok()?;
        let missing = self.replica.missing_for(&theirs);
        if missing.is_empty() {
            return None;
        }
        postcard::to_allocvec(&missing).ok()
    }

    fn merge(&mut self, delta: &[u8]) -> Option<Vec<u8>> {
        let frames: Vec<Frame> = postcard::from_bytes(delta).ok()?;
        let mut changed = false;
        for f in frames {
            changed |= self.replica.add(f);
        }
        if !changed {
            return None;
        }
        self.last_pushed = self.replica.watermarks();
        let bytes = encode_log(&self.replica.linearize());
        self.last_known = bytes.clone();
        Some(bytes)
    }

    fn fingerprint(&self) -> [u8; 32] {
        *blake3::hash(&encode_log(&self.replica.linearize())).as_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(r: &Replica) -> Vec<FrameId> {
        r.linearize().iter().map(|f| f.id()).collect()
    }

    #[test]
    fn two_writers_converge_on_one_order() {
        // A and B append concurrently, then exchange; a later frame builds on both.
        let mut a = Replica::new();
        let mut b = Replica::new();
        let a1 = a.append("a", b"a1".to_vec());
        let b1 = b.append("b", b"b1".to_vec());
        a.add(b1.clone());
        b.add(a1.clone());
        let a2 = a.append("a", b"a2".to_vec()); // deps = {a1, b1}
        b.add(a2.clone());

        assert_eq!(order(&a), order(&b), "replicas converge on the identical order");
        // Causality holds: a1 and b1 precede a2.
        let ord = order(&a);
        let pos = |id: FrameId| ord.iter().position(|x| *x == id).unwrap();
        assert!(pos(("a".into(), 0)) < pos(("a".into(), 1)), "a1 before a2");
        assert!(pos(("b".into(), 0)) < pos(("a".into(), 1)), "b1 before a2");
    }

    #[test]
    fn linearization_is_order_independent() {
        // Build the same frame set by adding in two different orders → same result.
        let mut src = Replica::new();
        let f1 = src.append("a", b"1".to_vec());
        let f2 = src.append("b", b"2".to_vec());
        let f3 = src.append("a", b"3".to_vec());

        let mut x = Replica::new();
        for f in [&f1, &f2, &f3] {
            x.add(f.clone());
        }
        let mut y = Replica::new();
        for f in [&f3, &f1, &f2] {
            y.add(f.clone());
        }
        assert_eq!(order(&x), order(&y), "arrival order doesn't change the linearization");
    }

    #[test]
    fn add_reports_new_vs_already_held() {
        let mut src = Replica::new();
        let f = src.append("a", b"x".to_vec());

        let mut r = Replica::new();
        assert!(r.add(f.clone()), "first add is new");
        assert!(!r.add(f), "re-adding the same frame is a no-op");
    }

    #[test]
    fn watermarks_and_missing_drive_catch_up() {
        let mut full = Replica::new();
        full.append("a", b"a1".to_vec());
        full.append("a", b"a2".to_vec());
        full.append("b", b"b1".to_vec());

        // A peer that only has a's first frame asks for the rest.
        let mut have = BTreeMap::new();
        have.insert("a".to_string(), 0u64); // has a seq 0
        let missing: Vec<FrameId> = full.missing_for(&have).iter().map(|f| f.id()).collect();
        assert!(missing.contains(&("a".into(), 1)), "missing a2");
        assert!(missing.contains(&("b".into(), 0)), "missing b1");
        assert!(!missing.contains(&("a".into(), 0)), "already has a1");
    }

    fn frame(writer: &str, seq: u64, deps: &[(&str, u64)], payload: &[u8]) -> Frame {
        Frame {
            writer: writer.into(),
            seq,
            deps: deps.iter().map(|(w, s)| (w.to_string(), *s)).collect(),
            payload: payload.to_vec(),
        }
    }

    #[test]
    fn watermarks_are_contiguous() {
        let mut r = Replica::new();
        for f in [frame("a", 0, &[], b""), frame("a", 1, &[], b""), frame("a", 3, &[], b""), frame("b", 1, &[], b"")] {
            r.add(f);
        }
        let wm = r.watermarks();
        assert_eq!(wm.get("a"), Some(&1), "a3 sits above the a2 gap");
        assert!(!wm.contains_key("b"), "b is missing seq 0");
    }

    #[test]
    fn gapped_frames_wait_then_linearize() {
        let mut src = Replica::new();
        let a0 = src.append("a", b"0".to_vec());
        let a1 = src.append("a", b"1".to_vec());
        let a2 = src.append("a", b"2".to_vec());
        let mut r = Replica::new();
        r.add(a0.clone());
        r.add(a2.clone());
        assert_eq!(order(&r), vec![a0.id()]);
        assert_eq!(r.pending(), 1);
        r.add(a1.clone());
        assert_eq!(order(&r), vec![a0.id(), a1.id(), a2.id()]);
        assert_eq!(r.pending(), 0);
    }

    #[test]
    fn missing_dep_blocks_dependents() {
        let mut r = Replica::new();
        r.add(frame("b", 0, &[("x", 0)], b"b0"));
        r.add(frame("b", 1, &[], b"b1"));
        assert!(order(&r).is_empty(), "b0 waits on x0, b1 on b0");
        assert_eq!(r.pending(), 2);
        r.add(frame("x", 0, &[], b"x0"));
        assert_eq!(order(&r), vec![("x".into(), 0), ("b".into(), 0), ("b".into(), 1)]);
    }

    #[test]
    fn equivocation_resolves_identically() {
        let p = frame("a", 0, &[], b"p");
        let q = frame("a", 0, &[], b"q");
        let mut x = Replica::new();
        let mut y = Replica::new();
        assert!(x.add(p.clone()));
        let x2 = x.add(q.clone());
        assert!(y.add(q.clone()));
        let y2 = y.add(p.clone());
        assert_ne!(x2, y2, "exactly one replica swaps to the winner");
        assert_eq!(x.frames(), y.frames());
        assert_eq!(encode_lines(&x.linearize()), encode_lines(&y.linearize()));
    }

    #[test]
    fn append_depends_only_on_complete_frames() {
        let mut r = Replica::new();
        r.add(frame("b", 1, &[], b"gapped"));
        let f = r.append("a", b"x".to_vec());
        assert!(!f.deps.contains(&("b".into(), 1)), "a gapped frame is not a dep");
        assert!(order(&r).contains(&f.id()), "the new frame linearizes");
    }

    #[test]
    fn append_ignores_frames_above_its_own_gap() {
        // A forged frame far above a writer's contiguous prefix must not push that writer's next
        // append behind a gap nobody can fill.
        let mut r = Replica::new();
        r.add(frame("a", 5, &[], b"forged"));
        let f = r.append("a", b"mine".to_vec());
        assert_eq!(f.seq, 0);
        assert!(order(&r).contains(&f.id()), "the new frame linearizes");
        assert_eq!(r.next_seq("a"), 1);
    }

    #[test]
    fn append_batch_matches_repeated_appends() {
        let mut one = Replica::new();
        let mut batch = Replica::new();
        for r in [&mut one, &mut batch] {
            r.add(frame("b", 0, &[], b"b0"));
        }
        let singles: Vec<Frame> = ["x", "y", "z"].iter().map(|p| one.append("a", p.as_bytes().to_vec())).collect();
        let batched = batch.append_batch("a", vec![b"x".to_vec(), b"y".to_vec(), b"z".to_vec()]);
        assert_eq!(singles, batched);
    }

    #[test]
    fn append_caps_deps() {
        let mut r = Replica::new();
        for i in 0..70 {
            r.add(frame(&format!("w{i}"), 0, &[], b"x"));
        }
        let f = r.append("z", b"z".to_vec());
        assert_eq!(f.deps.len(), WAL_MAX_DEPS);
        assert!(valid_frame(&f));
    }

    #[test]
    fn line_codec_round_trips() {
        let frames = vec![
            frame("a", 0, &[], b"{\"card\":\"x\"}"),
            frame("b", 2, &[("a", 0), ("c.d", 7)], b"two deps"),
            frame("a", 1, &[("a", 0)], b""),
            frame("c", 0, &[], b"@starts with at"),
        ];
        let refs: Vec<&Frame> = frames.iter().collect();
        let parsed = parse_lines(&encode_lines(&refs));
        assert_eq!(parsed.frames, frames);
        assert!(parsed.raw.is_empty());
        assert!(parsed.tail.is_empty());
        assert_eq!(parsed.junk, 0);
    }

    #[test]
    fn parse_lines_splits_raw_junk_and_tail() {
        let p = parse_lines("@bad\nhello\r\n\\@at\n\n@a 0 - x\npartial");
        assert_eq!(p.frames.len(), 1);
        assert_eq!(p.raw, vec!["hello".to_string(), "@at".to_string()]);
        assert_eq!(p.junk, 1);
        assert_eq!(p.tail, "partial");
    }

    #[test]
    fn validation_rules() {
        assert!(valid_writer("g1a2"));
        assert!(!valid_writer("a b"));
        assert!(!valid_writer(""));
        assert!(!valid_writer(&"a".repeat(65)));
        assert!(!valid_payload(b"x\ny"));
        assert!(!valid_payload(&vec![b'x'; WAL_MAX_PAYLOAD + 1]));
        assert!(valid_payload(&vec![b'x'; WAL_MAX_PAYLOAD]));
        assert!(!valid_frame(&frame("a", 3, &[("a", 3)], b"x")), "self-dep");
        assert!(!valid_frame(&frame("a", u32::MAX as u64 + 1, &[], b"x")), "seq over u32");
        assert!(valid_frame(&frame("a", 3, &[("a", 2)], b"x")));
    }

    fn append_local(wal: &mut Replica, log: &mut Vec<u8>, writer: &str, payload: &[u8]) {
        let frame = wal.append(writer, payload.to_vec());
        log.extend_from_slice(&encode_log(&[&frame]));
    }

    fn ids(log: &[u8]) -> Vec<(String, u64)> {
        decode_log(log).iter().map(|f| f.id()).collect()
    }

    #[test]
    fn wal_syncer_concurrent_appends_converge_on_one_linearized_log() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = WalDbSyncer::new("a");
        let mut b = WalDbSyncer::new("b");

        let (mut wa, mut la) = (Replica::new(), Vec::new());
        let (mut wb, mut lb) = (Replica::new(), Vec::new());
        append_local(&mut wa, &mut la, "a", b"a1");
        append_local(&mut wa, &mut la, "a", b"a2");
        append_local(&mut wb, &mut lb, "b", b"b1");
        assert!(a.observe(&la), "new local frames change A's state");
        assert!(b.observe(&lb), "new local frames change B's state");

        let for_b = a.delta_since(&b.state_vector()).expect("B lacks A's frames");
        let mb = b.merge(&for_b).expect("B materializes the merged log");
        let for_a = b.delta_since(&a.state_vector()).expect("A lacks B's frames");
        let ma = a.merge(&for_a).expect("A materializes the merged log");

        assert_eq!(ids(&ma), ids(&mb), "replicas diverged");
        assert_eq!(ma, mb, "materialized bytes differ");
        assert_eq!(ids(&ma).len(), 3, "a frame went missing");
        let ord = ids(&ma);
        let pos = |w: &str, s: u64| ord.iter().position(|x| *x == (w.to_string(), s)).unwrap();
        assert!(pos("a", 0) < pos("a", 1), "a1 must precede a2");
    }

    #[test]
    fn wal_syncer_fresh_joiner_gets_the_whole_log() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = WalDbSyncer::new("a");
        let (mut wa, mut la) = (Replica::new(), Vec::new());
        append_local(&mut wa, &mut la, "a", b"one");
        append_local(&mut wa, &mut la, "a", b"two");
        a.observe(&la);

        let mut joiner = WalDbSyncer::new("j");
        assert!(!joiner.observe(b""), "an empty file is not a change");

        let delta = a.delta_since(&joiner.state_vector()).expect("joiner lacks everything");
        let log = joiner.merge(&delta).expect("joiner materializes the log");
        assert_eq!(ids(&log), vec![("a".to_string(), 0), ("a".to_string(), 1)]);
        assert!(!joiner.observe(&log));
    }

    #[test]
    fn wal_syncer_no_op_reconcile_sends_nothing() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = WalDbSyncer::new("a");
        let mut b = WalDbSyncer::new("b");
        let (mut wa, mut la) = (Replica::new(), Vec::new());
        append_local(&mut wa, &mut la, "a", b"x");
        a.observe(&la);

        let delta = a.delta_since(&b.state_vector()).unwrap();
        assert!(b.merge(&delta).is_some());

        assert!(a.delta_since(&b.state_vector()).is_none(), "B is caught up");
        assert!(b.delta_since(&a.state_vector()).is_none(), "A is caught up");
        assert!(b.merge(&delta).is_none(), "replayed delta changes nothing");
    }

    #[test]
    fn wal_syncer_push_delta_advances_the_watermark() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = WalDbSyncer::new("a");
        let mut b = WalDbSyncer::new("b");
        let (mut wa, mut la) = (Replica::new(), Vec::new());

        assert!(a.push_delta().is_none(), "nothing to push yet");
        append_local(&mut wa, &mut la, "a", b"first");
        a.observe(&la);
        let push = a.push_delta().expect("new frame to push");
        assert!(a.push_delta().is_none(), "watermark advanced — no re-push");

        let log = b.merge(&push).expect("push lands on B");
        assert_eq!(ids(&log), vec![("a".to_string(), 0)]);
        assert!(b.push_delta().is_none(), "merged frames aren't echoed back");
    }

    #[test]
    fn wal_syncer_torn_tail_is_tolerated() {
        use crate::file_types::strategy::SyncStrategy;
        let mut wa = Replica::new();
        let mut la = Vec::new();
        append_local(&mut wa, &mut la, "a", b"good");
        la.extend_from_slice(&99u32.to_le_bytes());
        la.extend_from_slice(b"junk");

        let mut a = WalDbSyncer::new("a");
        assert!(a.observe(&la), "the intact frame is ingested");
        let wm = a.replica.watermarks();
        assert_eq!(wm.get("a"), Some(&0));
    }

    #[test]
    fn wal_syncer_fingerprint_matches_after_merge() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = WalDbSyncer::new("a");
        let mut b = WalDbSyncer::new("b");
        let (mut wa, mut la) = (Replica::new(), Vec::new());
        append_local(&mut wa, &mut la, "a", b"one");
        a.observe(&la);
        let push = a.push_delta().expect("new frame to push");
        b.merge(&push).expect("push lands on B");
        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn apply_remote_frames_empty_and_duplicate_returns_noop() {
        let mut r = Replica::new();
        assert_eq!(r.apply_remote_frames(vec![]), WalApplyDelta::NoOp);

        let f0 = frame("a", 0, &[], b"hello");
        assert!(matches!(r.apply_remote_frames(vec![f0.clone()]), WalApplyDelta::FullRewrite { .. }));
        assert_eq!(r.apply_remote_frames(vec![f0]), WalApplyDelta::NoOp);
    }

    #[test]
    fn apply_remote_frames_first_batch_returns_full_rewrite() {
        let mut r = Replica::new();
        let f0 = frame("a", 0, &[], b"first");
        let f1 = frame("a", 1, &[], b"second");
        let delta = r.apply_remote_frames(vec![f0, f1]);
        let expected = encode_lines(&r.linearize()).into_bytes();
        assert_eq!(delta, WalApplyDelta::FullRewrite { bytes: expected });
    }

    #[test]
    fn apply_remote_frames_tail_append_matches_full_encode() {
        let mut r = Replica::new();
        let f0 = frame("a", 0, &[], b"zero");
        let WalApplyDelta::FullRewrite { bytes: mut disk } = r.apply_remote_frames(vec![f0]) else {
            panic!("first batch must full-rewrite");
        };

        // Single-writer monotonic tail append (even when batch arrives out-of-order internally).
        let f1 = frame("a", 1, &[], b"one");
        let f2 = frame("a", 2, &[], b"two");
        let WalApplyDelta::Append { bytes } = r.apply_remote_frames(vec![f2, f1]) else {
            panic!("monotonic tail must append");
        };
        disk.extend_from_slice(&bytes);
        assert_eq!(disk, encode_lines(&r.linearize()).into_bytes());

        // Multi-writer causal tail depending on last_id ("a", 2).
        let b0 = frame("b", 0, &[("a", 2)], b"b-zero");
        let c0 = frame("c", 0, &[("a", 2)], b"c-zero");
        let WalApplyDelta::Append { bytes } = r.apply_remote_frames(vec![c0, b0]) else {
            panic!("causal multi-writer tail must append");
        };
        disk.extend_from_slice(&bytes);
        assert_eq!(disk, encode_lines(&r.linearize()).into_bytes());
    }

    #[test]
    fn apply_remote_frames_concurrent_or_out_of_order_returns_full_rewrite() {
        let mut r = Replica::new();
        let a0 = frame("a", 0, &[], b"a0");
        assert!(matches!(r.apply_remote_frames(vec![a0]), WalApplyDelta::FullRewrite { .. }));

        // Concurrent writer with no dep on ("a", 0) -> cannot tail-append.
        let b0 = frame("b", 0, &[], b"b0");
        let delta = r.apply_remote_frames(vec![b0]);
        assert_eq!(delta, WalApplyDelta::FullRewrite { bytes: encode_lines(&r.linearize()).into_bytes() });
    }

    #[test]
    fn apply_remote_frames_equivocation_returns_full_rewrite() {
        let mut r = Replica::new();
        let long = frame("a", 0, &[], b"a longer payload");
        assert!(matches!(r.apply_remote_frames(vec![long]), WalApplyDelta::FullRewrite { .. }));

        // Smaller encoding wins -> must full-rewrite.
        let short = frame("a", 0, &[], b"q");
        let delta = r.apply_remote_frames(vec![short]);
        assert_eq!(delta, WalApplyDelta::FullRewrite { bytes: encode_lines(&r.linearize()).into_bytes() });

        // Larger encoding loses -> NoOp.
        let bigger = frame("a", 0, &[], b"zzzzzzzzzzzzzzzzzzzz");
        assert_eq!(r.apply_remote_frames(vec![bigger]), WalApplyDelta::NoOp);
    }

    #[test]
    fn apply_remote_frames_pending_only_returns_noop() {
        let mut r = Replica::new();
        // Gapped frame into empty replica -> NoOp.
        assert_eq!(r.apply_remote_frames(vec![frame("a", 2, &[], b"gapped")]), WalApplyDelta::NoOp);
        // Add a0 via add() (leaving lin_cache cold), then add another gapped frame -> still NoOp!
        r.add(frame("a", 0, &[], b"a0"));
        assert_eq!(r.apply_remote_frames(vec![frame("b", 5, &[], b"b-gapped")]), WalApplyDelta::NoOp);
    }

    #[test]
    fn apply_remote_frames_randomized_batches_match_full_linearize() {
        // Deterministic LCG PRNG for reproducible property testing.
        let mut seed: u64 = 0x5EED_CAFE_1234_5678;
        let mut next_u64 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed
        };

        let writers = ["w0", "w1", "w2", "w3"];
        for _trial in 0..40 {
            // Generate a rich causal DAG of frames from multiple writers.
            let mut src = Replica::new();
            let mut pool: Vec<Frame> = Vec::new();
            for step in 0..25 {
                let w = writers[(next_u64() as usize) % writers.len()];
                let mode = next_u64() % 4;
                let f = match mode {
                    0 => src.append(w, format!("p{step}").into_bytes()),
                    1 => {
                        // Concurrent frame depending only on a random subset of earlier frames.
                        let seq = src.next_seq(w);
                        let mut deps = Vec::new();
                        if !pool.is_empty() && (next_u64() % 2 == 0) {
                            let d = &pool[(next_u64() as usize) % pool.len()];
                            if !(d.writer == w && d.seq >= seq) {
                                deps.push(d.id());
                            }
                        }
                        let f = Frame {
                            writer: w.to_string(),
                            seq,
                            deps,
                            payload: format!("c{step}").into_bytes(),
                        };
                        src.add(f.clone());
                        f
                    }
                    2 => {
                        // Equivocation candidate on an existing frame.
                        if let Some(existing) = pool.get((next_u64() as usize) % pool.len().max(1)).cloned() {
                            Frame {
                                payload: format!("eq{step}").into_bytes(),
                                ..existing
                            }
                        } else {
                            src.append(w, format!("p{step}").into_bytes())
                        }
                    }
                    _ => src.append(w, format!("m{step}").into_bytes()),
                };
                pool.push(f);
            }

            // Deliver in random shuffled batches with duplicates.
            let mut receiver = Replica::new();
            let mut disk: Vec<u8> = Vec::new();
            let mut idx = 0;
            let mut stream = pool.clone();
            for i in (1..stream.len()).rev() {
                let j = (next_u64() as usize) % (i + 1);
                stream.swap(i, j);
            }
            while idx < stream.len() {
                let batch_len = ((next_u64() as usize) % 4) + 1;
                let end = (idx + batch_len).min(stream.len());
                let mut batch = stream[idx..end].to_vec();
                if idx > 0 && (next_u64() % 3 == 0) {
                    batch.push(stream[idx - 1].clone()); // duplicate
                }
                idx = end;

                match receiver.apply_remote_frames(batch) {
                    WalApplyDelta::NoOp => {}
                    WalApplyDelta::Append { bytes } => disk.extend_from_slice(&bytes),
                    WalApplyDelta::FullRewrite { bytes } => disk = bytes,
                }
                let expected = encode_lines(&receiver.linearize()).into_bytes();
                assert_eq!(disk, expected, "incremental disk bytes diverged from full linearize()");
            }
        }
    }
    fn naive_prefix_hash(r: &Replica, writer: &str, upto: u64) -> Option<u32> {
        let mut h = blake3::Hasher::new();
        h.update(writer.as_bytes());
        for seq in 0..=upto {
            let f = r.frames.get(&(writer.to_string(), seq))?;
            h.update(&postcard::to_allocvec(f).unwrap_or_default());
        }
        Some(u32::from_le_bytes(h.finalize().as_bytes()[..4].try_into().expect("4 bytes")))
    }

    fn naive_watermarks(r: &Replica) -> BTreeMap<String, u64> {
        let mut wm: BTreeMap<String, u64> = BTreeMap::new();
        for (w, s) in r.frames.keys() {
            if *s == 0 {
                wm.insert(w.clone(), 0);
            } else if wm.get(w) == Some(&(s - 1)) {
                wm.insert(w.clone(), *s);
            }
        }
        wm
    }

    fn naive_next_seq(r: &Replica, writer: &str) -> u64 {
        let mut next = 0;
        for ((_, s), _) in r.frames.range((writer.to_string(), 0)..=(writer.to_string(), u64::MAX)) {
            if *s != next {
                break;
            }
            next += 1;
        }
        next
    }

    fn assert_prefix_cache_matches_oracle(r: &Replica, writers: &[&str], max_seq: u64) {
        assert_eq!(r.watermarks(), naive_watermarks(r), "watermarks mismatch");
        for &w in writers {
            assert_eq!(r.next_seq(w), naive_next_seq(r, w), "next_seq mismatch for {w}");
            for upto in 0..=max_seq {
                assert_eq!(
                    r.prefix_hash(w, upto),
                    naive_prefix_hash(r, w, upto),
                    "prefix_hash mismatch for writer={w} upto={upto}"
                );
            }
            assert_eq!(r.prefix_hash(w, u64::MAX), None, "u64::MAX must return None without panic");
        }
    }

    #[test]
    fn prefix_cache_monotonic_appends_and_batches_match_oracle() {
        let mut r = Replica::new();
        assert_prefix_cache_matches_oracle(&r, &["a", "b"], 5);

        r.append("a", b"zero".to_vec());
        r.append("a", b"one".to_vec());
        assert_prefix_cache_matches_oracle(&r, &["a", "b"], 5);

        r.append_batch("b", vec![b"b0".to_vec(), b"b1".to_vec(), b"b2".to_vec()]);
        assert_prefix_cache_matches_oracle(&r, &["a", "b"], 5);

        let f2 = frame("a", 2, &[("b", 2)], b"a2");
        assert!(r.add(f2.clone()));
        assert!(!r.add(f2), "duplicate add is a no-op");
        assert_prefix_cache_matches_oracle(&r, &["a", "b"], 5);

        let f3 = frame("a", 3, &[], b"a3");
        let f4 = frame("a", 4, &[], b"a4");
        let (changed, _) = r.apply_remote_frames_tracked(vec![f3.clone(), f4, f3]);
        assert!(changed);
        assert_prefix_cache_matches_oracle(&r, &["a", "b"], 6);
    }

    #[test]
    fn prefix_cache_out_of_order_and_gap_fill_match_oracle() {
        // Via add(): seq 2, then 1, then 4, then 0 (fills 0..=2), then 3 (fills 0..=4).
        let mut r = Replica::new();
        r.add(frame("a", 2, &[], b"a2"));
        assert_prefix_cache_matches_oracle(&r, &["a"], 5);

        r.add(frame("a", 1, &[], b"a1"));
        assert_prefix_cache_matches_oracle(&r, &["a"], 5);

        r.add(frame("a", 4, &[], b"a4"));
        assert_prefix_cache_matches_oracle(&r, &["a"], 5);

        r.add(frame("a", 0, &[], b"a0"));
        assert_eq!(r.next_seq("a"), 3);
        assert_prefix_cache_matches_oracle(&r, &["a"], 5);

        r.add(frame("a", 3, &[], b"a3"));
        assert_eq!(r.next_seq("a"), 5);
        assert_prefix_cache_matches_oracle(&r, &["a"], 5);

        // Via apply_remote_frames_tracked(): gaps closed across separate batches and within one batch.
        let mut r2 = Replica::new();
        r2.apply_remote_frames_tracked(vec![frame("b", 3, &[], b"b3"), frame("b", 1, &[], b"b1")]);
        assert_prefix_cache_matches_oracle(&r2, &["b"], 4);

        r2.apply_remote_frames_tracked(vec![frame("b", 0, &[], b"b0")]);
        assert_eq!(r2.next_seq("b"), 2);
        assert_prefix_cache_matches_oracle(&r2, &["b"], 4);

        r2.apply_remote_frames_tracked(vec![frame("b", 2, &[], b"b2")]);
        assert_eq!(r2.next_seq("b"), 4);
        assert_prefix_cache_matches_oracle(&r2, &["b"], 4);
    }

    #[test]
    fn prefix_cache_equivocation_overwrites_match_oracle() {
        let mut r = Replica::new();
        r.add(frame("a", 0, &[], b"long-payload-zero"));
        r.add(frame("a", 1, &[], b"long-payload-one"));
        r.add(frame("a", 2, &[], b"long-payload-two"));
        assert_prefix_cache_matches_oracle(&r, &["a"], 4);

        // Larger encoding rejected via add().
        assert!(!r.add(frame("a", 1, &[], b"zzzzzzzzzzzzzzzzzzzzzzzzzz")));
        assert_prefix_cache_matches_oracle(&r, &["a"], 4);

        // Smaller encoding wins at middle seq via add() -> must rebuild hashes for 1 and 2.
        assert!(r.add(frame("a", 1, &[], b"x")));
        assert_prefix_cache_matches_oracle(&r, &["a"], 4);

        // Smaller encoding wins at seq 0 via apply_remote_frames_tracked().
        let (changed, _) = r.apply_remote_frames_tracked(vec![frame("a", 0, &[], b"0")]);
        assert!(changed);
        assert_prefix_cache_matches_oracle(&r, &["a"], 4);

        // Larger encoding rejected via apply_remote_frames_tracked().
        let (changed, _) = r.apply_remote_frames_tracked(vec![frame("a", 0, &[], b"zzzzzzzzzzzzzzzzzzzz")]);
        assert!(!changed);
        assert_prefix_cache_matches_oracle(&r, &["a"], 4);

        // Equivocation above an open gap, then gap closes.
        r.add(frame("a", 4, &[], b"long-gapped-payload"));
        assert!(r.add(frame("a", 4, &[], b"s")));
        assert_prefix_cache_matches_oracle(&r, &["a"], 5);
        r.add(frame("a", 3, &[], b"a3"));
        assert_eq!(r.next_seq("a"), 5);
        assert_prefix_cache_matches_oracle(&r, &["a"], 5);
    }

    #[test]
    fn prefix_cache_randomized_multi_writer_matches_oracle() {
        let mut seed: u64 = 0xCAFE_BABE_9876_5432;
        let mut next_u64 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            seed
        };

        let writers = ["w0", "w1", "w2"];
        for _trial in 0..25 {
            let mut r_add = Replica::new();
            let mut r_batch = Replica::new();
            let mut pool = Vec::new();
            for step in 0..24 {
                let w = writers[(next_u64() as usize) % writers.len()];
                let seq = next_u64() % 8;
                let payload = format!("p{step}_{}", next_u64() % 1000).into_bytes();
                pool.push(frame(w, seq, &[], &payload));
            }
            // Shuffle and apply via both add() and apply_remote_frames_tracked().
            for i in (1..pool.len()).rev() {
                let j = (next_u64() as usize) % (i + 1);
                pool.swap(i, j);
            }
            for f in &pool {
                r_add.add(f.clone());
                assert_prefix_cache_matches_oracle(&r_add, &writers, 8);
            }
            let mut idx = 0;
            while idx < pool.len() {
                let end = (idx + ((next_u64() as usize) % 4) + 1).min(pool.len());
                r_batch.apply_remote_frames_tracked(pool[idx..end].to_vec());
                assert_prefix_cache_matches_oracle(&r_batch, &writers, 8);
                idx = end;
            }
            assert_eq!(r_add.watermarks(), r_batch.watermarks());
            for &w in &writers {
                for upto in 0..=8 {
                    assert_eq!(r_add.prefix_hash(w, upto), r_batch.prefix_hash(w, upto));
                }
            }
        }
    }
}
