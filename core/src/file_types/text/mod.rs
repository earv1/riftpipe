//! The real eg-walker text document (DESIGN.md §2, §3), backed by
//! **diamond-types** — the optimized event-graph-walker text CRDT.
//!
//! Architectural note (resolves the §5 "one engine" tension): a high-performance
//! text CRDT does its *own* deterministic event-graph replay internally, so plain
//! text does NOT go through the generic guard engine (`engine.rs`). Two paths:
//!   - **text** (this file): diamond-types owns ordering/merge; input is the §3
//!     snapshot diff-to-ops; no guard (rule-set "always accept").
//!   - **ruled** (`engine.rs` + `log.rs`): the generic guard engine over coarse
//!     ops, for turn-based games / permissions where a guard must intercept.
//!
//! Both are "deterministic event-graph replay" — one specialized, one generic.

use std::ops::Range;

use diamond_types::list::encoding::{ENCODE_FULL, ENCODE_PATCH};
use diamond_types::list::remote_ids::RemoteId;
use diamond_types::list::OpLog;
use diamond_types::AgentId;
use similar::{capture_diff_slices, Algorithm, DiffOp};

/// A single-writer-local view onto a shared text CRDT. Local edits enter as
/// whole-snapshot updates (`edit_to`); convergence with peers happens by
/// exchanging encoded oplog deltas (`encode_delta` / `merge`).
pub struct EgWalkerText {
    oplog: OpLog,
    agent: AgentId,
}

impl EgWalkerText {
    pub fn new(agent_name: &str) -> Self {
        let mut oplog = OpLog::new();
        let agent = oplog.get_or_create_agent_id(agent_name);
        Self { oplog, agent }
    }

    /// Current materialized text (checkout at the oplog tip).
    pub fn content(&self) -> String {
        self.oplog
            .checkout(self.oplog.local_version_ref())
            .content()
            .to_string()
    }

    /// DESIGN.md §3 — diff-to-ops. Recover the edits that turn the current
    /// content into `new_text` (Myers diff over chars) and feed them to the CRDT
    /// as anchored insert/delete ops. Positions are unicode-scalar indices, which
    /// is the coordinate frame diamond-types uses.
    ///
    /// NOTE: this diffs against *current local content*. The full §3 design
    /// diffs against the producer's **base** (a moving target under concurrency);
    /// that bookkeeping lands when this is wired to a live producer/watcher.
    pub fn edit_to(&mut self, new_text: &str) {
        let current = self.content();
        if current == new_text {
            return;
        }
        let old: Vec<char> = current.chars().collect();
        let new: Vec<char> = new_text.chars().collect();

        // Apply the edit script left-to-right; `pos` tracks the position in the
        // evolving document (don't advance on delete, do on insert).
        let mut pos = 0usize;
        for op in capture_diff_slices(Algorithm::Myers, &old, &new) {
            match op {
                DiffOp::Equal { len, .. } => pos += len,
                DiffOp::Delete { old_len, .. } => {
                    self.delete(pos..pos + old_len);
                }
                DiffOp::Insert {
                    new_index, new_len, ..
                } => {
                    self.insert(pos, &new[new_index..new_index + new_len]);
                    pos += new_len;
                }
                DiffOp::Replace {
                    old_len,
                    new_index,
                    new_len,
                    ..
                } => {
                    self.delete(pos..pos + old_len);
                    self.insert(pos, &new[new_index..new_index + new_len]);
                    pos += new_len;
                }
            }
        }
    }

    fn insert(&mut self, pos: usize, chars: &[char]) {
        let s: String = chars.iter().collect();
        self.oplog.add_insert(self.agent, pos, &s);
    }

    fn delete(&mut self, range: Range<usize>) {
        self.oplog.add_delete_without_content(self.agent, range);
    }

    /// Granular insert at a char offset (clamped to the document length). Used by
    /// the pipe protocol / editor bridges.
    pub fn insert_at(&mut self, pos: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        let len = self.content().chars().count();
        let pos = pos.min(len);
        self.oplog.add_insert(self.agent, pos, text);
    }

    /// Granular delete of `len` chars at a char offset (clamped to the document).
    pub fn delete_at(&mut self, pos: usize, len: usize) {
        let total = self.content().chars().count();
        let pos = pos.min(total);
        let end = (pos + len).min(total);
        if end > pos {
            self.oplog.add_delete_without_content(self.agent, pos..end);
        }
    }

    /// The text as of `version` (a checkout from ROOT — O(history)).
    pub fn content_at(&self, version: &[usize]) -> String {
        self.oplog.checkout(version).content().to_string()
    }

    /// Insert `text` at char `pos` **as of `parents`** (clamped to that version's
    /// length) — concurrent with anything after `parents`. Returns the new
    /// version (`[lv]`), or `parents` unchanged when `text` is empty.
    pub fn insert_at_version(&mut self, parents: &[usize], pos: usize, text: &str) -> Vec<usize> {
        if text.is_empty() {
            return parents.to_vec();
        }
        let len = self.content_at(parents).chars().count();
        vec![self.oplog.add_insert_at(self.agent, parents, pos.min(len), text)]
    }

    /// Delete `len` chars at `pos` **as of `parents`** (clamped). Returns the new
    /// version, or `parents` when nothing is deleted.
    pub fn delete_at_version(&mut self, parents: &[usize], pos: usize, len: usize) -> Vec<usize> {
        let total = self.content_at(parents).chars().count();
        let pos = pos.min(total);
        let end = pos.saturating_add(len).min(total);
        if end <= pos {
            return parents.to_vec();
        }
        vec![self.oplog.add_delete_at(self.agent, parents, pos..end)]
    }

    /// DESIGN.md §3 done right: diff against the producer's **base** version, not
    /// the live tip. Diffs `content_at(parents)` → `new_text` and chains the ops
    /// from `parents`; returns the resulting version (`parents` if unchanged).
    pub fn edit_to_at_version(&mut self, parents: &[usize], new_text: &str) -> Vec<usize> {
        let current = self.content_at(parents);
        if current == new_text {
            return parents.to_vec();
        }
        let old: Vec<char> = current.chars().collect();
        let new: Vec<char> = new_text.chars().collect();
        let mut v = parents.to_vec();
        let mut pos = 0usize;
        for op in capture_diff_slices(Algorithm::Myers, &old, &new) {
            match op {
                DiffOp::Equal { len, .. } => pos += len,
                DiffOp::Delete { old_len, .. } => {
                    v = vec![self.oplog.add_delete_at(self.agent, &v, pos..pos + old_len)];
                }
                DiffOp::Insert { new_index, new_len, .. } => {
                    let s: String = new[new_index..new_index + new_len].iter().collect();
                    v = vec![self.oplog.add_insert_at(self.agent, &v, pos, &s)];
                    pos += new_len;
                }
                DiffOp::Replace { old_len, new_index, new_len, .. } => {
                    v = vec![self.oplog.add_delete_at(self.agent, &v, pos..pos + old_len)];
                    let s: String = new[new_index..new_index + new_len].iter().collect();
                    v = vec![self.oplog.add_insert_at(self.agent, &v, pos, &s)];
                    pos += new_len;
                }
            }
        }
        v
    }

    /// The local version (causal frontier) — capture before concurrent edits to
    /// later encode just the delta since this point.
    pub fn version(&self) -> Vec<usize> {
        self.oplog.local_version_ref().to_vec()
    }

    /// Encode operations since `since` for the wire (DESIGN.md §5). Uses
    /// ENCODE_PATCH so the delta carries ONLY the new ops + their inserted text —
    /// not the whole document (ENCODE_FULL stores the start-branch content, which
    /// would bloat every delta with the full file). The receiver must already
    /// hold `since`'s ancestors (a shared seed / prior deltas).
    pub fn encode_delta(&self, since: &[usize]) -> Vec<u8> {
        self.oplog.encode_from(ENCODE_PATCH, since)
    }

    /// Encode the entire history — used to seed a brand-new peer.
    pub fn encode_full(&self) -> Vec<u8> {
        self.oplog.encode(ENCODE_FULL)
    }

    /// The document's **origin** — the remote id of its root op (the first edit).
    /// Two replicas that share history have the same origin; independently-created
    /// documents have different origins. This is the reliable "same document?"
    /// signal (the frontier is not — a shared-history doc's tips can name a
    /// different agent than the root). `None` before any edit.
    pub fn origin(&self) -> Option<(String, usize)> {
        if self.oplog.local_version_ref().is_empty() {
            return None;
        }
        let r = self.oplog.local_to_remote_time(0);
        Some((r.agent.to_string(), r.seq))
    }

    /// The version frontier as portable `(agent, seq)` pairs — the compact
    /// "state vector" peers exchange to reconcile after a drop/reconnect
    /// (DESIGN.md §16). Usually just one or two entries (the tips).
    pub fn version_vector(&self) -> Vec<(String, usize)> {
        self.oplog
            .remote_version()
            .iter()
            .map(|r| (r.agent.to_string(), r.seq))
            .collect()
    }

    /// Portable IDs at an arbitrary local frontier produced by this document.
    pub(crate) fn portable_frontier(&self, version: &[usize]) -> crate::sync::recovery::Frontier {
        version
            .iter()
            .map(|&t| {
                let id = self.oplog.local_to_remote_time(t);
                (id.agent.to_string(), id.seq as u64)
            })
            .collect()
    }

    /// Resolve a saved checkout exactly: no unknown, duplicate or causally redundant IDs.
    pub fn resolve_frontier(&self, frontier: &[(String, u64)]) -> Option<Vec<usize>> {
        let mut times = frontier
            .iter()
            .map(|(agent, seq)| {
                let seq = usize::try_from(*seq).ok()?;
                if seq == usize::MAX {
                    return None;
                }
                let t = self
                    .oplog
                    .try_remote_to_local_time(&RemoteId {
                        agent: agent.as_str().into(),
                        seq,
                    })
                    .ok()?;
                (t < self.op_count()).then_some(t)
            })
            .collect::<Option<Vec<_>>>()?;
        times.sort_unstable();
        for (i, &t) in times.iter().enumerate() {
            let newer = &times[i + 1..];
            if !newer.is_empty() && self.oplog.version_contains_time(newer, t) {
                return None;
            }
        }
        Some(times)
    }

    /// Every ID in every half-open span must exist, including IDs between the endpoints.
    pub fn contains_op_spans(&self, spans: &[crate::sync::recovery::OpSpan]) -> bool {
        let mappings = self.op_spans();
        spans.iter().all(|span| {
            span.valid()
                && mappings
                    .iter()
                    .any(|m| m.agent == span.agent && m.start <= span.start && m.end >= span.end)
        })
    }

    pub(crate) fn op_spans(&self) -> Vec<crate::sync::recovery::OpSpan> {
        use crate::sync::recovery::OpSpan;
        let mut mapped: Vec<_> = self
            .oplog
            .iter_mappings()
            .map(|s| OpSpan {
                agent: self.oplog.get_agent_name(s.agent).to_string(),
                start: s.seq_range.start as u64,
                end: s.seq_range.end as u64,
            })
            .collect();
        mapped.sort_unstable();
        let mut spans: Vec<OpSpan> = Vec::new();
        for m in mapped {
            if let Some(last) = spans
                .last_mut()
                .filter(|s| s.agent == m.agent && s.end == m.start)
            {
                last.end = m.end;
            } else {
                spans.push(m);
            }
        }
        spans
    }

    /// Encode exactly the ops a peer is missing, given THEIR version vector. We
    /// map their frontier into our frame best-effort (tips we don't have are ops
    /// *they* have and we lack — irrelevant to what we send) and encode
    /// everything after it. `None` when they're already caught up (so we send
    /// nothing); the full history when their vector is empty (a fresh peer). This
    /// is what makes reconciliation recover from any missed delta.
    ///
    /// `theirs` need not be a frontier: a merged peer vector (per-agent max over
    /// several reports) can name an op AND one of its ancestors. diamond-types'
    /// encoder requires a valid frontier (sorted, no entry in another's history),
    /// so dominated entries are dropped — the set of ops they name is unchanged.
    ///
    /// One containment walk per entry (k for k entries, not k²): an op's ancestors
    /// have lower local times, so scanning newest-first, an entry is dominated iff
    /// the entries kept so far (all newer) contain it — and a kept entry can never
    /// contain a newer one. `theirs` grows with every agent ever reported for the
    /// path (one per browser tab), and this runs on every `local_text`.
    fn frontier_of(&self, theirs: &[(String, usize)]) -> Vec<usize> {
        let mut times: Vec<usize> = theirs
            .iter()
            .filter_map(|(agent, seq)| {
                let id = RemoteId {
                    agent: agent.as_str().into(),
                    seq: *seq,
                };
                self.oplog.try_remote_to_local_time(&id).ok()
            })
            .collect();
        times.sort_unstable_by(|a, b| b.cmp(a));
        times.dedup();
        let mut kept: Vec<usize> = Vec::with_capacity(times.len());
        for t in times {
            // (`version_contains_time(&[], _)` is true — the empty version is ROOT.)
            if kept.is_empty() || !self.oplog.version_contains_time(&kept, t) {
                kept.push(t);
            }
        }
        kept.reverse();
        kept
    }

    pub fn ops_since(&self, theirs: &[(String, usize)]) -> Option<Vec<u8>> {
        let frontier = self.frontier_of(theirs);
        // An encode always carries header bytes even with zero ops, so check for
        // actual ops rather than byte-emptiness.
        self.oplog.iter_range_since(&frontier).next()?;
        // A PATCH assumes the receiver holds the ancestors of `frontier`. A peer
        // with an *empty* frontier (brand new, or none of their tips are in our
        // history) holds nothing, so send a self-contained FULL encode — otherwise
        // they can't reconstruct the document. A non-empty frontier means a shared
        // base, so a PATCH delta is safe (and small).
        if frontier.is_empty() {
            Some(self.oplog.encode(ENCODE_FULL))
        } else {
            Some(self.oplog.encode_from(ENCODE_PATCH, &frontier))
        }
    }

    /// `ops_since(theirs).is_some()` without encoding.
    pub fn has_ops_since(&self, theirs: &[(String, usize)]) -> bool {
        let f = self.frontier_of(theirs);
        self.oplog.iter_range_since(&f).next().is_some()
    }

    /// Whether we hold the op `(agent, seq)` in our local history.
    pub fn knows(&self, agent: &str, seq: usize) -> bool {
        self.oplog
            .try_remote_to_local_time(&RemoteId {
                agent: agent.into(),
                seq,
            })
            .is_ok()
    }

    /// Merge encoded ops from a peer. diamond-types dedupes by global op id, so
    /// this is idempotent and order-independent — the CRDT guarantee. Returns
    /// `false` if the bytes couldn't be applied — most importantly when a delta
    /// (`ENCODE_PATCH`) references ancestors we don't hold — so the caller can ask
    /// for a full self-contained resync instead of panicking.
    #[must_use]
    pub fn merge(&mut self, bytes: &[u8]) -> bool {
        self.oplog.decode_and_add(bytes).is_ok()
    }

    /// Number of ops in the history (local versions `0..op_count()`).
    pub fn op_count(&self) -> usize {
        self.oplog.len()
    }

    /// The agent this doc authors local edits under.
    pub fn agent_name(&self) -> String {
        self.oplog.get_agent_name(self.agent).to_string()
    }

    /// Next seq `agent` would use here: the largest seq end over its ops, 0 if it has none.
    pub fn next_seq(&self, agent: &str) -> u64 {
        self.oplog
            .iter_mappings()
            .filter(|s| self.oplog.get_agent_name(s.agent) == agent)
            .map(|s| s.seq_range.end as u64)
            .max()
            .unwrap_or(0)
    }

    /// Per agent whose [`crate::security::provenance::agent_tag`] is `tag`: the seq end of its ops here.
    pub fn agent_seq_ends(&self, tag: &str) -> std::collections::BTreeMap<String, u64> {
        let mut out = std::collections::BTreeMap::new();
        for s in self.oplog.iter_mappings() {
            let name = self.oplog.get_agent_name(s.agent);
            if crate::security::provenance::agent_tag(name) == Some(tag) {
                let e = out.entry(name.to_string()).or_insert(0u64);
                *e = (*e).max(s.seq_range.end as u64);
            }
        }
        out
    }

    /// Flag in `late` (indexed by local version, `late.len() == op_count()`) every op of an agent
    /// tagged `tag` whose seq is ≥ `held[agent]` (missing = 0). `true` if any op was flagged.
    pub fn flag_late(
        &self,
        tag: &str,
        held: Option<&std::collections::BTreeMap<String, u64>>,
        late: &mut [bool],
    ) -> bool {
        let mut lv = 0usize;
        let mut any = false;
        for s in self.oplog.iter_mappings() {
            let len = s.seq_range.end - s.seq_range.start;
            let name = self.oplog.get_agent_name(s.agent);
            if crate::security::provenance::agent_tag(name) == Some(tag) {
                let from = held.and_then(|h| h.get(name)).copied().unwrap_or(0) as usize;
                for k in 0..len {
                    if s.seq_range.start + k >= from {
                        if let Some(slot) = late.get_mut(lv + k) {
                            *slot = true;
                            any = true;
                        }
                    }
                }
            }
            lv += len;
        }
        any
    }

    /// The text as if every op flagged in `late` never happened: late inserts are absent, chars
    /// that late ops deleted are present. `None` if the replay doesn't reproduce `content()`.
    pub fn content_without(&self, late: &[bool]) -> Option<String> {
        Some(self.late_cells(late)?.iter().filter(|c| c.keep).map(|c| c.ch).collect())
    }

    /// Edit the doc (as its own agent) to [`content_without`](Self::content_without), built from
    /// the cells rather than a text diff: it deletes exactly the visible chars late ops inserted
    /// and re-inserts the chars late ops deleted at their own positions — so of two equal
    /// adjacent chars, the late one is the one removed. `Some(true)` if the doc changed, `None`
    /// if the replay doesn't reproduce `content()` (then nothing is edited).
    pub fn undo_late(&mut self, late: &[bool]) -> Option<bool> {
        let cells = self.late_cells(late)?;
        let mut pos = 0usize;
        let mut changed = false;
        let mut i = 0;
        while i < cells.len() {
            let c = &cells[i];
            match (c.real, c.keep) {
                (true, true) => {
                    pos += 1;
                    i += 1;
                }
                (false, false) => i += 1,
                (true, false) => {
                    let mut n = 0;
                    while i < cells.len() && cells[i].real && !cells[i].keep {
                        n += 1;
                        i += 1;
                    }
                    self.oplog.add_delete_without_content(self.agent, pos..pos + n);
                    changed = true;
                }
                (false, true) => {
                    let mut s = String::new();
                    while i < cells.len() && !cells[i].real && cells[i].keep {
                        s.push(cells[i].ch);
                        i += 1;
                    }
                    let n = s.chars().count();
                    self.oplog.add_insert(self.agent, pos, &s);
                    pos += n;
                    changed = true;
                }
            }
        }
        Some(changed)
    }

    /// Replay the transformed history (`iter_xf_operations`) into cells tracking "visible in the
    /// real doc" (`real`) and "visible were the `late` ops never made" (`keep`), in document
    /// order. `None` if the replay doesn't reproduce `content()` (never expected; callers then
    /// skip). A char that a late op deleted and a non-late op deleted afterwards (a no-op delete
    /// in the history) comes back.
    fn late_cells(&self, late: &[bool]) -> Option<Vec<LateCell>> {
        use diamond_types::list::operation::OpKind;
        // Index of the `n`-th cell visible in the real doc; `cells.len()` past the end.
        fn nth_real(cells: &[LateCell], n: usize) -> usize {
            let mut seen = 0;
            for (i, c) in cells.iter().enumerate() {
                if c.real {
                    if seen == n {
                        return i;
                    }
                    seen += 1;
                }
            }
            cells.len()
        }
        let is_late = |lv: usize| late.get(lv).copied().unwrap_or(false);
        let mut cells: Vec<LateCell> = Vec::new();
        for (lvs, op) in self.oplog.iter_xf_operations() {
            let Some(op) = op else { continue };
            let (start, end) = (op.loc.span.start, op.loc.span.end);
            match op.kind {
                OpKind::Ins => {
                    let text = op.content.as_deref()?;
                    let at = nth_real(&cells, start);
                    for (i, ch) in text.chars().enumerate() {
                        cells.insert(at + i, LateCell { ch, real: true, keep: !is_late(lvs.start + i) });
                    }
                }
                OpKind::Del => {
                    let len = end - start;
                    let mut idx = Vec::with_capacity(len);
                    let mut i = nth_real(&cells, start);
                    while idx.len() < len && i < cells.len() {
                        if cells[i].real {
                            idx.push(i);
                        }
                        i += 1;
                    }
                    if idx.len() != len {
                        return None;
                    }
                    for k in 0..len {
                        let cell = if op.loc.fwd { idx[k] } else { idx[len - 1 - k] };
                        cells[cell].real = false;
                        if !is_late(lvs.start + k) {
                            cells[cell].keep = false;
                        }
                    }
                }
            }
        }
        let real: String = cells.iter().filter(|c| c.real).map(|c| c.ch).collect();
        if real != self.content() {
            return None;
        }
        Some(cells)
    }
}

/// One char ever inserted, for [`EgWalkerText::late_cells`].
struct LateCell {
    ch: char,
    real: bool,
    keep: bool,
}

/// Text CRDT strategy adapter onto [`EgWalkerText`].
///
/// The mapping is 1:1 with `sync::pipe`/`sync::mirror`:
///   observe      -> diff a new local snapshot into the CRDT (§3 diff-to-ops)
///   push_delta   -> encode ops since the watermark, advance it
///   state_vector -> the portable `(agent, seq)` version vector (JSON array wire format)
///   delta_since  -> the ops a peer is missing, given their vector
///   merge        -> fold remote ops, hand back the new materialized text
pub struct TextCrdtSyncer {
    doc: EgWalkerText,
    /// Version of everything already shipped to the peer.
    last_sent: Vec<usize>,
    /// Last content we read from / wrote to the backing, so a real local edit is
    /// told apart from an echo of what we just materialized.
    last_known: String,
}

impl TextCrdtSyncer {
    pub fn new(name: &str) -> Self {
        let doc = EgWalkerText::new(name);
        let last_sent = doc.version();
        Self {
            doc,
            last_sent,
            last_known: String::new(),
        }
    }
}

impl crate::file_types::strategy::SyncStrategy for TextCrdtSyncer {
    fn kind(&self) -> crate::file_types::strategy::Kind {
        crate::file_types::strategy::Kind::TextCrdt
    }

    fn observe(&mut self, current: &[u8]) -> bool {
        let text = String::from_utf8_lossy(current);
        if text.as_ref() == self.last_known {
            return false;
        }
        let before = self.doc.version();
        self.doc.edit_to(&text); // §3 diff-to-ops
        self.last_known = text.into_owned();
        self.doc.version() != before
    }

    fn push_delta(&mut self) -> Option<Vec<u8>> {
        let delta = self.doc.encode_delta(&self.last_sent);
        self.last_sent = self.doc.version();
        Some(delta)
    }

    fn state_vector(&self) -> Vec<u8> {
        encode_version_vector_json(&self.doc.version_vector())
    }

    fn delta_since(&self, theirs: &[u8]) -> Option<Vec<u8>> {
        let theirs = decode_version_vector_json(theirs)?;
        self.doc.ops_since(&theirs)
    }

    fn merge(&mut self, delta: &[u8]) -> Option<Vec<u8>> {
        let before = self.doc.content();
        let _ = self.doc.merge(delta);
        // Advancing the watermark past merged ops keeps us from echoing them back.
        self.last_sent = self.doc.version();
        let after = self.doc.content();
        if after != before {
            self.last_known = after.clone();
            Some(after.into_bytes())
        } else {
            None
        }
    }

    fn fingerprint(&self) -> [u8; 32] {
        *blake3::hash(self.doc.content().as_bytes()).as_bytes()
    }
}

fn push_json_str(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    for ch in s.chars() {
        match ch {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\x08' => out.extend_from_slice(b"\\b"),
            '\x0c' => out.extend_from_slice(b"\\f"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            c if (c as u32) < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let b = c as u8;
                out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(b >> 4) as usize], HEX[(b & 0x0f) as usize]]);
            }
            c => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    out.push(b'"');
}

/// Wire-compatible JSON serialization for `Vec<(String, usize)>` (matches `serde_json::to_vec`
/// without pulling `serde_json` into `riftpipe-core`).
fn encode_version_vector_json(vv: &[(String, usize)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(b'[');
    for (i, (agent, seq)) in vv.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.push(b'[');
        push_json_str(&mut out, agent);
        out.push(b',');
        out.extend_from_slice(seq.to_string().as_bytes());
        out.push(b']');
    }
    out.push(b']');
    out
}

/// Parse a JSON-encoded `Vec<(String, usize)>` (RFC 8259 subset for `[[agent, seq], ...]`).
fn decode_version_vector_json(bytes: &[u8]) -> Option<Vec<(String, usize)>> {
    let s = std::str::from_utf8(bytes).ok()?;
    let mut cur = JsonCursor { s: s.as_bytes(), pos: 0 };
    cur.skip_ws();
    cur.expect(b'[')?;
    cur.skip_ws();
    let mut out = Vec::new();
    if cur.peek() == Some(b']') {
        cur.pos += 1;
    } else {
        loop {
            cur.skip_ws();
            cur.expect(b'[')?;
            cur.skip_ws();
            let agent = cur.parse_string()?;
            cur.skip_ws();
            cur.expect(b',')?;
            cur.skip_ws();
            let seq = cur.parse_usize()?;
            cur.skip_ws();
            cur.expect(b']')?;
            out.push((agent, seq));
            cur.skip_ws();
            match cur.peek()? {
                b',' => cur.pos += 1,
                b']' => {
                    cur.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
    }
    cur.skip_ws();
    (cur.pos == cur.s.len()).then_some(out)
}

struct JsonCursor<'a> {
    s: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn expect(&mut self, b: u8) -> Option<()> {
        if self.peek() == Some(b) {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.s.get(self.pos..self.pos + 4)?;
        let hex = std::str::from_utf8(slice).ok()?;
        let val = u16::from_str_radix(hex, 16).ok()?;
        self.pos += 4;
        Some(val)
    }

    fn parse_string(&mut self) -> Option<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while self.pos < self.s.len() {
            let b = self.s[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek()?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0c'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let u1 = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&u1) {
                                self.expect(b'\\')?;
                                self.expect(b'u')?;
                                let u2 = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&u2) {
                                    return None;
                                }
                                let cp = 0x10000 + (((u1 as u32 - 0xD800) << 10) | (u2 as u32 - 0xDC00));
                                out.push(char::from_u32(cp)?);
                            } else if (0xDC00..=0xDFFF).contains(&u1) {
                                return None;
                            } else {
                                out.push(char::from_u32(u1 as u32)?);
                            }
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None,
                _ => {
                    let rest = std::str::from_utf8(&self.s[self.pos..]).ok()?;
                    let ch = rest.chars().next()?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        None
    }

    fn parse_usize(&mut self) -> Option<usize> {
        let start = self.pos;
        match self.peek()? {
            b'0' => {
                self.pos += 1;
                if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return None;
                }
            }
            b'1'..=b'9' => {
                self.pos += 1;
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        std::str::from_utf8(&self.s[start..self.pos]).ok()?.parse().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_edits_converge_and_lose_nothing() {
        // Seed both replicas with a shared starting point.
        let mut a = EgWalkerText::new("alice");
        a.edit_to("hello world");
        let seed = a.encode_full();

        let mut b = EgWalkerText::new("bob");
        assert!(b.merge(&seed));
        assert_eq!(b.content(), "hello world");

        // Concurrent edits from the same base, in each replica's local frame.
        let base_a = a.version();
        let base_b = b.version();
        a.edit_to("hello brave world"); // alice inserts "brave "
        b.edit_to("hello world!!!"); // bob appends "!!!"

        // Exchange deltas both ways.
        let da = a.encode_delta(&base_a);
        let db = b.encode_delta(&base_b);
        assert!(a.merge(&db));
        assert!(b.merge(&da));

        // Strong eventual consistency: identical content, both edits survive.
        assert_eq!(a.content(), b.content());
        let merged = a.content();
        assert!(merged.contains("brave"), "lost alice's edit: {merged:?}");
        assert!(merged.contains("!!!"), "lost bob's edit: {merged:?}");
    }

    #[test]
    fn delta_carries_only_the_change_not_the_whole_doc() {
        // High-entropy content so it doesn't just compress away (the encoder has
        // compress_content: true).
        let mut s = String::with_capacity(2000);
        let mut x: u32 = 0x9e3779b9;
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            s.push(char::from(33 + (x % 94) as u8)); // printable ASCII
        }
        let mut d = EgWalkerText::new("a");
        d.edit_to(&s);
        let v = d.version();
        let full = d.encode_full();
        d.insert_at(2000, "Y"); // one tiny edit
        let delta = d.encode_delta(&v);

        assert!(
            full.len() > 1000,
            "sanity: a full encode of 2000 random chars should be large ({} bytes)",
            full.len()
        );
        // The delta must be a tiny fraction of the document — it carries only the
        // change, not the whole file (the ENCODE_FULL-vs-ENCODE_PATCH bug).
        assert!(
            delta.len() < full.len() / 10,
            "delta should carry only the change: {} bytes vs full doc {} bytes",
            delta.len(),
            full.len()
        );
    }

    #[test]
    fn mid_document_edit_via_diff() {
        let mut d = EgWalkerText::new("a");
        d.edit_to("the quick fox");
        d.edit_to("the quick brown fox"); // mid-document insert recovered by diff
        assert_eq!(d.content(), "the quick brown fox");
        d.edit_to("the brown fox"); // mid-document delete
        assert_eq!(d.content(), "the brown fox");
    }

    #[test]
    fn insert_at_version_is_concurrent_with_later_ops() {
        let mut a = EgWalkerText::new("a");
        a.insert_at(0, "ab");
        let v1 = a.version();
        let mut b = EgWalkerText::new("b");
        assert!(b.merge(&a.encode_full()));
        b.insert_at(1, "R");
        assert!(a.merge(&b.encode_delta(&v1))); // a = "aRb"
        let v = a.insert_at_version(&v1, 2, "L"); // typed at the old version
        assert_eq!(a.content(), "aRbL");
        assert_eq!(a.content_at(&v1), "ab");
        assert_eq!(a.content_at(&v), "abL");
        let tip = a.version();
        let v2 = a.insert_at_version(&tip, 0, "z");
        assert_eq!(a.version(), v2, "an edit at the tip returns the new tip");
    }

    #[test]
    fn edit_to_at_version_diffs_against_the_base_not_the_tip() {
        let mut a = EgWalkerText::new("a");
        a.edit_to("hello");
        let base = a.version();
        let mut b = EgWalkerText::new("b");
        assert!(b.merge(&a.encode_full()));
        b.insert_at(0, "X");
        assert!(a.merge(&b.encode_delta(&base))); // a = "Xhello"
        let mut legacy = EgWalkerText::new("l");
        assert!(legacy.merge(&a.encode_full()));
        legacy.edit_to("hello!"); // diff vs tip: clobbers X
        assert_eq!(legacy.content(), "hello!");
        a.edit_to_at_version(&base, "hello!"); // diff vs base: X survives
        assert_eq!(a.content(), "Xhello!");
    }

    #[test]
    fn version_anchored_edits_clamp_to_that_versions_length() {
        let mut a = EgWalkerText::new("a");
        a.insert_at(0, "é😀");
        let v = a.version();
        a.insert_at_version(&v, 999, "Z");
        assert_eq!(a.content(), "é😀Z");
        let v = a.version();
        assert_eq!(a.delete_at_version(&v, 50, 3), v);
        a.delete_at_version(&v, 1, 99);
        assert_eq!(a.content(), "é");
    }

    #[test]
    fn delta_missing_ancestors_is_rejected_then_full_recovers() {
        // A delta whose parent (edit 1) the receiver doesn't hold must be refused,
        // not panic — so the sync layer can fall back to a full resync.
        let mut src = EgWalkerText::new("s");
        src.edit_to("one\n");
        let v1 = src.version();
        src.edit_to("one\ntwo\n");
        let orphan = src.encode_delta(&v1); // ops whose ancestor a fresh peer lacks

        let mut dst = EgWalkerText::new("d");
        assert!(!dst.merge(&orphan), "delta with missing ancestors must be rejected");

        // A full, self-contained encode recovers.
        assert!(dst.merge(&src.encode_full()));
        assert_eq!(dst.content(), "one\ntwo\n");
    }

    #[test]
    fn knows_own_ops_not_foreign() {
        let mut a = EgWalkerText::new("a");
        a.edit_to("ab");
        assert!(a.knows("a", 0));
        assert!(!a.knows("zz", 0));
        assert!(!a.knows("a", 999));
    }

    #[test]
    fn has_ops_since_matches_ops_since() {
        let mut a = EgWalkerText::new("a");
        a.edit_to("hello world");
        let seed = a.encode_full();
        let mut b = EgWalkerText::new("b");
        assert!(b.merge(&seed));
        a.edit_to("hello brave world");

        for theirs in [Vec::new(), a.version_vector(), b.version_vector()] {
            assert_eq!(
                a.has_ops_since(&theirs),
                a.ops_since(&theirs).is_some(),
                "mismatch for {theirs:?}"
            );
        }
    }

    /// A merged peer vector can name an op and its own ancestor (`b`'s tip was
    /// built on `a`'s); `ops_since` must treat that as the frontier `{b tip}`
    /// rather than hand diamond-types an invalid frontier (a debug-build panic).
    #[test]
    fn ops_since_accepts_a_vector_naming_an_ancestor() {
        let mut a = EgWalkerText::new("a");
        a.edit_to("one\n");
        let mut b = EgWalkerText::new("b");
        assert!(b.merge(&a.encode_full()));
        b.edit_to("one\ntwo\n");
        assert!(a.merge(&b.encode_full()));
        a.edit_to("one\ntwo\nthree\n");

        // b's tip, then a's first op (an ancestor of b's tip): unsorted + dominated.
        let mut merged = b.version_vector();
        merged.push(("a".to_string(), 0));
        let mut c = EgWalkerText::new("c");
        assert!(c.merge(&b.encode_full()));
        let delta = a.ops_since(&merged).expect("a holds ops past the merged vector");
        assert!(c.merge(&delta));
        assert_eq!(c.content(), "one\ntwo\nthree\n");
        assert!(a.has_ops_since(&merged));
    }

    /// `frontier_of`'s one-walk-per-entry pruning equals the pairwise definition
    /// (keep an entry iff no other entry contains it) on a branchy history.
    #[test]
    fn frontier_of_matches_pairwise_pruning() {
        let mut docs: Vec<EgWalkerText> = (0..4).map(|i| EgWalkerText::new(&format!("g{i}"))).collect();
        let mut seen: Vec<(String, usize)> = Vec::new();
        for round in 0..12usize {
            for (i, doc) in docs.iter_mut().enumerate() {
                let text = format!("{}{round}-{i}\n", doc.content());
                doc.edit_to(&text);
                seen.extend(doc.version_vector());
            }
            // Partial, uneven merging keeps the history branchy.
            let (src, dst) = (round % 4, (round * 3 + 1) % 4);
            if src != dst {
                let full = docs[src].encode_full();
                assert!(docs[dst].merge(&full));
            }
        }
        let mut all = EgWalkerText::new("all");
        for d in &docs {
            assert!(all.merge(&d.encode_full()));
        }
        seen.sort();
        seen.dedup();
        for start in 0..seen.len() {
            let theirs: Vec<(String, usize)> = seen.iter().skip(start).step_by(3).cloned().collect();
            let mut times: Vec<usize> = theirs
                .iter()
                .filter_map(|(agent, seq)| {
                    all.oplog.try_remote_to_local_time(&RemoteId { agent: agent.as_str().into(), seq: *seq }).ok()
                })
                .collect();
            times.sort_unstable();
            times.dedup();
            let pairwise: Vec<usize> = times
                .iter()
                .copied()
                .filter(|&t| !times.iter().any(|&o| o != t && all.oplog.version_contains_time(&[o], t)))
                .collect();
            assert_eq!(all.frontier_of(&theirs), pairwise, "subset starting at {start}");
        }
    }

    fn revokee() -> (crate::security::identity::DeviceId, String) {
        let c = crate::security::identity::DeviceKey::from_seed(&[3; 32]).id();
        let ca = crate::security::provenance::device_agent(&c, 1);
        (c, ca)
    }

    /// Steps 1–4 of `flag_late_matches_each_ops_remote_id`: `a` (legacy agent) and `cd` (the
    /// revokee's device agent) interleave edits and end with `a` holding everything.
    fn interleaved() -> (EgWalkerText, EgWalkerText) {
        let (_, ca) = revokee();
        let mut a = EgWalkerText::new("n00000000000000aa");
        a.edit_to("one\n");
        let mut cd = EgWalkerText::new(&ca);
        assert!(cd.merge(&a.encode_full()));
        cd.edit_to("one\ntwo\n");
        assert!(a.merge(&cd.encode_full()));
        a.edit_to("zero\none\ntwo\n");
        assert!(cd.merge(&a.encode_full()));
        cd.edit_to("zero\none\ntwo\nthree\n");
        assert!(a.merge(&cd.encode_full()));
        (a, cd)
    }

    #[test]
    fn flag_late_matches_each_ops_remote_id() {
        let (c, ca) = revokee();
        let (a, _) = interleaved();
        let held = std::collections::BTreeMap::from([(ca.clone(), 2u64)]);
        let mut late = vec![false; a.op_count()];
        assert!(a.flag_late(&crate::security::provenance::device_tag(&c), Some(&held), &mut late));
        for (lv, &is_late) in late.iter().enumerate() {
            let r = a.oplog.local_to_remote_time(lv);
            assert_eq!(is_late, r.agent.as_str() == ca && r.seq >= 2, "lv {lv}");
        }
    }

    /// A base doc `"hello world\n"` by `n1`, then the revokee's `cd` edits it to `edited` and the
    /// base merges that back.
    fn late_edit(edited: &str) -> EgWalkerText {
        let (_, ca) = revokee();
        let mut base = EgWalkerText::new("n1");
        base.edit_to("hello world\n");
        let mut cd = EgWalkerText::new(&ca);
        assert!(cd.merge(&base.encode_full()));
        cd.edit_to(edited);
        assert!(base.merge(&cd.encode_full()));
        base
    }

    fn all_late(doc: &EgWalkerText) -> Vec<bool> {
        let (c, _) = revokee();
        let mut late = vec![false; doc.op_count()];
        doc.flag_late(&crate::security::provenance::device_tag(&c), None, &mut late);
        late
    }

    #[test]
    fn content_without_removes_late_inserts() {
        let base = late_edit("hello evil world\n");
        assert_eq!(base.content(), "hello evil world\n");
        assert_eq!(base.content_without(&all_late(&base)), Some("hello world\n".into()));
    }

    #[test]
    fn content_without_restores_late_deletes() {
        let base = late_edit("world\n");
        assert_eq!(base.content(), "world\n");
        assert_eq!(base.content_without(&all_late(&base)), Some("hello world\n".into()));
    }

    #[test]
    fn content_without_keeps_edits_made_on_top_of_late_text() {
        let mut base = late_edit("hello evil world\n");
        base.edit_to("hello evil world\nmine\n");
        assert_eq!(base.content_without(&all_late(&base)), Some("hello world\nmine\n".into()));
    }

    #[test]
    fn content_without_is_identity_without_late_ops() {
        let base = late_edit("hello evil world\n");
        let late = vec![false; base.op_count()];
        assert_eq!(base.content_without(&late), Some(base.content()));
    }

    /// "hello" by `n1`, then the revokee inserts an "h" at 0 ("hhello"). The undo must remove
    /// the revokee's "h": a member that concurrently deletes the late "h" too then converges on
    /// "hello", not "ello" (a text diff would keep the late "h" and delete the honest one).
    #[test]
    fn undo_late_removes_the_late_copy_of_a_repeated_char() {
        let (_, ca) = revokee();
        let mut base = EgWalkerText::new("n1");
        base.edit_to("hello");
        let mut cd = EgWalkerText::new(&ca);
        assert!(cd.merge(&base.encode_full()));
        cd.insert_at(0, "h");
        assert!(base.merge(&cd.encode_full()));
        let mut member = EgWalkerText::new("n2");
        assert!(member.merge(&base.encode_full()));
        assert_eq!(base.content(), "hhello");
        assert_eq!(base.undo_late(&all_late(&base)), Some(true));
        assert_eq!(base.content(), "hello");
        member.delete_at(0, 1); // the late "h" (cd's insert sits before n1's)
        assert_eq!(member.content(), "hello");
        assert!(base.merge(&member.encode_full()));
        assert!(member.merge(&base.encode_full()));
        assert_eq!(base.content(), "hello");
        assert_eq!(member.content(), "hello");
    }

    #[test]
    fn undo_late_restores_deletes_in_place_and_is_a_no_op_without_late_ops() {
        let mut base = late_edit("world\n");
        assert_eq!(base.undo_late(&all_late(&base)), Some(true));
        assert_eq!(base.content(), "hello world\n");
        let mut clean = late_edit("hello evil world\n");
        let late = vec![false; clean.op_count()];
        assert_eq!(clean.undo_late(&late), Some(false));
        assert_eq!(clean.content(), "hello evil world\n");
    }

    #[test]
    fn agent_seq_ends_and_next_seq() {
        let (c, ca) = revokee();
        let (a, cd) = interleaved();
        let ends = a.agent_seq_ends(&crate::security::provenance::device_tag(&c));
        assert_eq!(ends.len(), 1);
        assert_eq!(ends.get(&ca).copied(), Some(cd.next_seq(&ca)));
        assert_eq!(a.next_seq("nope"), 0);
    }

    #[test]
    fn text_syncer_concurrent_text_converges_through_the_adapter() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = TextCrdtSyncer::new("a");
        let mut b = TextCrdtSyncer::new("b");

        assert!(a.observe(b"cat"));
        assert!(b.observe(b"dog"));
        let da = a.push_delta().unwrap();
        let db = b.push_delta().unwrap();

        a.merge(&db);
        b.merge(&da);

        let ca = a.doc.content();
        let cb = b.doc.content();
        assert_eq!(ca, cb, "diverged: {ca:?} vs {cb:?}");
        assert!(ca.contains("cat") && ca.contains("dog"), "lost an edit: {ca:?}");
    }

    #[test]
    fn text_syncer_fingerprint_tracks_content() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = TextCrdtSyncer::new("a");
        let mut b = TextCrdtSyncer::new("b");
        a.observe(b"hi");
        let da = a.push_delta().unwrap();
        b.merge(&da);
        assert_eq!(a.fingerprint(), b.fingerprint());
        a.observe(b"hi!");
        assert_ne!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn text_syncer_reconcile_recovers_a_missed_push() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = TextCrdtSyncer::new("a");
        let mut b = TextCrdtSyncer::new("b");
        a.observe(b"one ");
        let _d1 = a.push_delta();
        a.observe(b"one two");
        let _d2 = a.push_delta();

        let missing = a.delta_since(&b.state_vector()).expect("A has ops B lacks");
        let merged = b.merge(&missing).expect("B materializes new content");
        assert_eq!(String::from_utf8(merged).unwrap(), "one two");

        assert!(a.delta_since(&b.state_vector()).is_none());
    }

    #[test]
    fn version_vector_json_round_trips_escapes_and_whitespace() {
        let vv = vec![
            ("a\"b\\c\n\t\x01".to_string(), 0usize),
            ("日本語🚀".to_string(), 42usize),
        ];
        let enc = encode_version_vector_json(&vv);
        assert_eq!(decode_version_vector_json(&enc), Some(vv));
        assert_eq!(
            decode_version_vector_json(br#" [ [ "hi\u0020\uD83D\uDE80" , 7 ] ] "#),
            Some(vec![("hi 🚀".to_string(), 7)])
        );
        assert_eq!(decode_version_vector_json(b"[]"), Some(vec![]));
        assert_eq!(decode_version_vector_json(b"not json"), None);
        assert_eq!(decode_version_vector_json(b"[[\"a\",01]]"), None);
    }
}
