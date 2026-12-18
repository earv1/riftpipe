//! Pipe mode — the editor-stream protocol (DESIGN.md §15). This is the Unix
//! boundary: riftpipe becomes a CRDT-sync daemon that reads local edits on
//! stdin and writes remote edits on stdout, both as line-delimited JSON. Any
//! frontend (a neovim Lua bridge, a script, a test) drives it the same way; the
//! core never knows what an editor is.
//!
//! Protocol v1 (char-offset coordinates = Unicode scalar values into the whole
//! document; lines joined by "\n"):
//!   {"op":"snapshot","text":"..."}   full state (init / resync)
//!   {"op":"insert","pos":N,"text":"..."}
//!   {"op":"delete","pos":N,"len":M}
//!
//! Protocol v2 (opt-in: env RIFTPIPE_PIPE_PROTO=2; DESIGN.md §15/§16): first
//! stdout line {"op":"hello","proto":2}; remote changes as atomic
//! {"op":"batch","seq":S,"lseq":L,"ops":[insert|delete…]}; stdin ops carry
//! "ack":K (seq of the last batch the frontend applied). The core applies each
//! frontend edit at the version the frontend saw and re-sends a correcting
//! batch when needed; the frontend drops a batch whose lseq != its sent count.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use iroh::{Endpoint, EndpointAddr};
use serde::{Deserialize, Serialize};
use similar::{capture_diff_slices, Algorithm, DiffOp};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{interval, sleep_until, Instant, MissedTickBehavior};

use crate::file_types::text::EgWalkerText;
use crate::net::negotiate::negotiate_session_halves;
use crate::security::secure::authenticate;
use crate::net::transport::{accept_link, connect_link};
use crate::net::{Counters, Result, Sink, Source};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum EditOp {
    Snapshot { text: String },
    Insert { pos: usize, text: String },
    Delete { pos: usize, len: usize },
}

/// Pipe-protocol version a frontend opts into via [`PIPE_PROTO_ENV`].
pub const PIPE_PROTO: u32 = 2;
/// Env var a frontend sets on the spawned `riftpipe … --pipe` to opt into v2.
pub const PIPE_PROTO_ENV: &str = "RIFTPIPE_PIPE_PROTO";
/// Cap on remembered per-batch versions (a frontend that never types). Small
/// under test so the overflow path is exercised.
const MAX_EMITTED: usize = if cfg!(test) { 64 } else { 65_536 };

/// Parse the opt-in value: a number ≥ 2 → v2; absent/garbage → 1.
pub fn pipe_proto(val: Option<&str>) -> u32 {
    val.and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(1)
}

/// One stdin line: an [`EditOp`] plus (v2) the frontend's `ack`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum FrontendMsg {
    Snapshot {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ack: Option<u64>,
    },
    Insert {
        pos: usize,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ack: Option<u64>,
    },
    Delete {
        pos: usize,
        len: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ack: Option<u64>,
    },
    /// A line the core can't parse (an unknown op, bad JSON); `ack` if readable.
    /// Never on the wire — see [`parse_frontend_line`].
    #[serde(skip)]
    Unparsed { ack: Option<u64> },
}

impl FrontendMsg {
    /// The edit (`None` for [`FrontendMsg::Unparsed`]) and the frontend's `ack`.
    pub fn into_parts(self) -> (Option<EditOp>, Option<u64>) {
        match self {
            FrontendMsg::Snapshot { text, ack } => (Some(EditOp::Snapshot { text }), ack),
            FrontendMsg::Insert { pos, text, ack } => (Some(EditOp::Insert { pos, text }), ack),
            FrontendMsg::Delete { pos, len, ack } => (Some(EditOp::Delete { pos, len }), ack),
            FrontendMsg::Unparsed { ack } => (None, ack),
        }
    }
}

/// Parse one stdin line. An unparseable line is kept as [`FrontendMsg::Unparsed`]
/// rather than dropped: the v2 frontend counted it as sent, so it must bump `lseq`.
pub fn parse_frontend_line(line: &str) -> FrontendMsg {
    serde_json::from_str::<FrontendMsg>(line).unwrap_or_else(|_| FrontendMsg::Unparsed {
        ack: serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|v| v.get("ack").and_then(|a| a.as_u64())),
    })
}

impl From<EditOp> for FrontendMsg {
    fn from(op: EditOp) -> Self {
        match op {
            EditOp::Snapshot { text } => FrontendMsg::Snapshot { text, ack: None },
            EditOp::Insert { pos, text } => FrontendMsg::Insert { pos, text, ack: None },
            EditOp::Delete { pos, len } => FrontendMsg::Delete { pos, len, ack: None },
        }
    }
}

/// v2 stdout messages.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum CoreMsg {
    Hello { proto: u32 },
    Batch { seq: u64, lseq: u64, ops: Vec<EditOp> },
}

/// The core's model of a v2 frontend's buffer (DESIGN §16 "bridge snapshot race").
#[derive(Default)]
struct FrontendView {
    /// Frontend messages applied so far (the `lseq` stamped on batches).
    lseq: u64,
    /// `seq` of the last batch emitted (0 = none).
    out_seq: u64,
    /// Version the frontend's buffer equals right after its last message
    /// (before any batch emitted since). ROOT (`[]`) initially.
    base: Vec<usize>,
    /// `out_seq` when `base` was set: `ack <= base_seq` ⇒ "no batch since my last edit".
    base_seq: u64,
    /// Batches emitted since `base`: (seq, doc version after it).
    emitted: VecDeque<(u64, Vec<usize>)>,
}

impl FrontendView {
    /// Where the frontend will be once it applies every batch it won't drop.
    fn model(&self) -> Vec<usize> {
        self.emitted
            .back()
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| self.base.clone())
    }

    /// The version the frontend's buffer was at when it made an edit stamped `ack`.
    fn version_for_ack(&self, ack: u64) -> Vec<usize> {
        if ack <= self.base_seq {
            return self.base.clone();
        }
        self.emitted
            .iter()
            .find(|(s, _)| *s == ack)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| self.model())
    }
}

fn emit_batch(fe: &mut FrontendView, doc: &EgWalkerText, ops: Vec<EditOp>) -> Option<CoreMsg> {
    if ops.is_empty() {
        return None;
    }
    fe.out_seq += 1;
    fe.emitted.push_back((fe.out_seq, doc.version()));
    if fe.emitted.len() > MAX_EMITTED {
        fe.emitted.pop_front();
    }
    Some(CoreMsg::Batch {
        seq: fe.out_seq,
        lseq: fe.lseq,
        ops,
    })
}

async fn write_msg<W: AsyncWrite + Unpin, T: Serialize>(out: &mut W, msg: &T) -> std::io::Result<()> {
    let mut line = serde_json::to_string(msg).map_err(std::io::Error::other)?;
    line.push('\n');
    out.write_all(line.as_bytes()).await?;
    out.flush().await
}

/// Translate the difference between two document states into edit ops that, when
/// applied left-to-right to `before`, reproduce `after`. Used to tell a frontend
/// what the *remote* peer changed.
pub fn diff_to_ops(before: &str, after: &str) -> Vec<EditOp> {
    if before == after {
        return vec![];
    }
    let old: Vec<char> = before.chars().collect();
    let new: Vec<char> = after.chars().collect();
    let mut ops = Vec::new();
    let mut pos = 0usize;
    for d in capture_diff_slices(Algorithm::Myers, &old, &new) {
        match d {
            DiffOp::Equal { len, .. } => pos += len,
            DiffOp::Delete { old_len, .. } => ops.push(EditOp::Delete { pos, len: old_len }),
            DiffOp::Insert { new_index, new_len, .. } => {
                ops.push(EditOp::Insert {
                    pos,
                    text: new[new_index..new_index + new_len].iter().collect(),
                });
                pos += new_len;
            }
            DiffOp::Replace {
                old_len,
                new_index,
                new_len,
                ..
            } => {
                ops.push(EditOp::Delete { pos, len: old_len });
                ops.push(EditOp::Insert {
                    pos,
                    text: new[new_index..new_index + new_len].iter().collect(),
                });
                pos += new_len;
            }
        }
    }
    ops
}

pub struct PipePeer {
    doc: EgWalkerText,
    last_sent: Vec<usize>,
    /// `Some` = protocol v2: the core's model of the frontend's buffer.
    fe: Option<FrontendView>,
}

impl PipePeer {
    pub fn new(name: &str) -> Self {
        let doc = EgWalkerText::new(name);
        let last_sent = doc.version();
        PipePeer {
            doc,
            last_sent,
            fe: None,
        }
    }

    pub fn new_v2(name: &str) -> Self {
        let mut p = Self::new(name);
        p.fe = Some(FrontendView::default());
        p
    }

    pub fn with_proto(name: &str, proto: u32) -> Self {
        if proto >= PIPE_PROTO {
            Self::new_v2(name)
        } else {
            Self::new(name)
        }
    }

    pub fn is_v2(&self) -> bool {
        self.fe.is_some()
    }

    /// Apply one frontend message. v1: at the current doc (today's behaviour).
    /// v2: at the version the frontend saw (`ack`; absent = its latest), then a
    /// correcting batch if the frontend now lacks anything. EVERY message bumps
    /// `lseq` (the frontend counts every message it sends), even a no-op or an
    /// unparseable line.
    pub fn apply_frontend(&mut self, msg: FrontendMsg) -> Option<CoreMsg> {
        let (op, ack) = msg.into_parts();
        let Some(fe) = self.fe.as_mut() else {
            if let Some(op) = op {
                self.apply_local(&op);
            }
            return None;
        };
        let parents = fe.version_for_ack(ack.unwrap_or(fe.out_seq));
        let new_v = match &op {
            Some(EditOp::Snapshot { text }) => self.doc.edit_to_at_version(&parents, text),
            Some(EditOp::Insert { pos, text }) => self.doc.insert_at_version(&parents, *pos, text),
            Some(EditOp::Delete { pos, len }) => self.doc.delete_at_version(&parents, *pos, *len),
            None => parents,
        };
        fe.lseq += 1;
        fe.base = new_v;
        fe.base_seq = fe.out_seq;
        fe.emitted.clear();
        if self.doc.version() == fe.base {
            return None;
        }
        let have = self.doc.content_at(&fe.base);
        let ops = diff_to_ops(&have, &self.doc.content());
        emit_batch(fe, &self.doc, ops)
    }

    /// v2 `merge_remote`: diff from the frontend's model (not merely the pre-merge
    /// tip) to the merged tip, as one batch. `None` if nothing visible changed
    /// (or not v2).
    pub fn merge_remote_v2(&mut self, bytes: &[u8]) -> Option<CoreMsg> {
        let pre = self.doc.version();
        let fe = self.fe.as_mut()?;
        let model = fe.model();
        let before = if model == pre {
            self.doc.content()
        } else {
            self.doc.content_at(&model)
        };
        let _ = self.doc.merge(bytes);
        self.last_sent = self.doc.version();
        let after = self.doc.content();
        emit_batch(fe, &self.doc, diff_to_ops(&before, &after))
    }

    pub fn apply_local(&mut self, op: &EditOp) {
        match op {
            EditOp::Snapshot { text } => self.doc.edit_to(text),
            EditOp::Insert { pos, text } => self.doc.insert_at(*pos, text),
            EditOp::Delete { pos, len } => self.doc.delete_at(*pos, *len),
        }
    }

    pub fn content(&self) -> String {
        self.doc.content()
    }

    pub fn version(&self) -> Vec<usize> {
        self.doc.version()
    }

    /// Encode the ops added since we last sent, and advance the sent watermark.
    /// (Setting the watermark to the full version also means merged remote ops
    /// are never echoed back.)
    pub fn encode_since_sent(&mut self) -> Vec<u8> {
        let delta = self.doc.encode_delta(&self.last_sent);
        self.last_sent = self.doc.version();
        delta
    }

    /// Merge a remote delta and return the edit ops the frontend should apply
    /// (diffed BEFORE/AFTER, so they reflect only the remote change).
    pub fn merge_remote(&mut self, bytes: &[u8]) -> Vec<EditOp> {
        let before = self.doc.content();
        let _ = self.doc.merge(bytes);
        self.last_sent = self.doc.version();
        let after = self.doc.content();
        diff_to_ops(&before, &after)
    }

    /// Our version vector as `(agent, seq)` pairs (for reconciliation/tests).
    pub fn version_vector_pairs(&self) -> Vec<(String, usize)> {
        self.doc.version_vector()
    }

    /// Our version vector (for reconciliation), JSON-encoded for the wire.
    pub fn version_json(&self) -> Vec<u8> {
        serde_json::to_vec(&self.doc.version_vector()).unwrap_or_default()
    }

    /// Ops the peer is missing, given their version vector (None if caught up).
    pub fn ops_since(&self, theirs: &[(String, usize)]) -> Option<Vec<u8>> {
        self.doc.ops_since(theirs)
    }
}

/// A CRDT agent name unique to this process. diamond-types identifies ops by
/// (agent name, seq): two peers sharing a name treat each other's ops as
/// already-known and silently diverge.
pub fn pipe_agent_name() -> String {
    format!("pipe-{:016x}", rand::random::<u64>())
}

// Wire message tags (prefix byte before the payload). The link otherwise carries
// opaque bytes; this multiplexes ops vs. reconciliation.
const TAG_DELTA: u8 = 0; // CRDT ops (push or sync response) -> merge
const TAG_SYNC: u8 = 1; // sender's version vector -> reply with the missing ops

fn frame(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(payload.len() + 1);
    v.push(tag);
    v.extend_from_slice(payload);
    v
}

/// Why a session ended.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionOutcome {
    /// The link dropped — reconnect and resume (the doc state persists).
    LinkClosed,
    /// stdin closed (the frontend is gone) — quit.
    StdinClosed,
}

/// Spawn a task reading edit ops from stdin into a channel. Runs once for the
/// process lifetime, independent of sessions — so edits typed *during* a
/// reconnect gap queue up and are applied when the next session resumes.
pub fn stdin_ops() -> UnboundedReceiver<FrontendMsg> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let msg = parse_frontend_line(line);
            if matches!(msg, FrontendMsg::Unparsed { .. }) {
                let shown: String = line.chars().take(120).collect();
                eprintln!("riftpipe: unparseable --pipe line (counted, not applied): {shown}");
            }
            if tx.send(msg).is_err() {
                break;
            }
        }
    });
    rx
}

/// One sync session over a single link. `peer`/`rx`/`out` are owned by the
/// reconnect loop and **persist across sessions**, so a dropped+re-established
/// link resumes from the same document. Returns when the link drops
/// (`LinkClosed`) or stdin ends (`StdinClosed`). A link error is reported as
/// `LinkClosed`, never a hard error — so the loop reconnects.
pub async fn session(
    peer: &mut PipePeer,
    rx: &mut UnboundedReceiver<FrontendMsg>,
    out: &mut (impl AsyncWrite + Unpin),
    sink: &mut dyn Sink,
    source: &mut dyn Source,
) -> Result<SessionOutcome> {
    let mut heartbeat = interval(Duration::from_secs(5));
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let idle = || Instant::now() + Duration::from_secs(3600);
    let mut settle_at = idle();

    // Reconcile on connect — recovers anything missed since the last session.
    if sink.send(frame(TAG_SYNC, &peer.version_json())).await.is_err() {
        return Ok(SessionOutcome::LinkClosed);
    }

    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    None => return Ok(SessionOutcome::StdinClosed), // frontend gone
                    Some(msg) => {
                        let before = peer.version();
                        let reply = peer.apply_frontend(msg);
                        if peer.version() != before {
                            if sink.send(frame(TAG_DELTA, &peer.encode_since_sent())).await.is_err() {
                                return Ok(SessionOutcome::LinkClosed);
                            }
                            settle_at = Instant::now() + Duration::from_millis(500);
                        }
                        if let Some(m) = reply {
                            if write_msg(out, &m).await.is_err() {
                                return Ok(SessionOutcome::StdinClosed);
                            }
                        }
                    }
                }
            }
            msg = source.recv() => {
                match msg {
                    Err(_) | Ok(None) => return Ok(SessionOutcome::LinkClosed),
                    Ok(Some(bytes)) if !bytes.is_empty() => {
                        let (tag, payload) = (bytes[0], &bytes[1..]);
                        match tag {
                            TAG_DELTA => {
                                if peer.is_v2() {
                                    if let Some(m) = peer.merge_remote_v2(payload) {
                                        if write_msg(out, &m).await.is_err() {
                                            return Ok(SessionOutcome::StdinClosed);
                                        }
                                    }
                                } else {
                                    for op in peer.merge_remote(payload) {
                                        if write_msg(out, &op).await.is_err() {
                                            return Ok(SessionOutcome::StdinClosed);
                                        }
                                    }
                                }
                                settle_at = Instant::now() + Duration::from_millis(500);
                            }
                            TAG_SYNC => {
                                if let Ok(theirs) =
                                    serde_json::from_slice::<Vec<(String, usize)>>(payload)
                                {
                                    if let Some(missing) = peer.ops_since(&theirs) {
                                        if sink.send(frame(TAG_DELTA, &missing)).await.is_err() {
                                            return Ok(SessionOutcome::LinkClosed);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Ok(Some(_)) => {} // empty frame
                }
            }
            _ = sleep_until(settle_at) => {
                if sink.send(frame(TAG_SYNC, &peer.version_json())).await.is_err() {
                    return Ok(SessionOutcome::LinkClosed);
                }
                settle_at = idle();
            }
            _ = heartbeat.tick() => {
                if sink.send(frame(TAG_SYNC, &peer.version_json())).await.is_err() {
                    return Ok(SessionOutcome::LinkClosed);
                }
            }
        }
    }
}

/// Whether this peer dials out or waits for connections.
pub enum Role {
    Accept,
    Connect(EndpointAddr),
}

/// Run `--pipe` with **reconnection**: keep one document + stdin/stdout pipe for
/// the process lifetime, and repeatedly (re)establish a link. On a drop, resume
/// the same document — the on-connect SYNC reconciles whatever was missed.
/// Returns only when stdin closes (the frontend quit).
pub async fn run_pipe_reconnecting(
    endpoint: Endpoint,
    role: Role,
    secret: [u8; 32],
    counters: Arc<Counters>,
    metrics: Option<(String, String)>, // (path, title)
) -> Result<()> {
    let proto = pipe_proto(std::env::var(PIPE_PROTO_ENV).ok().as_deref());
    let mut peer = PipePeer::with_proto(&pipe_agent_name(), proto);
    let mut rx = stdin_ops();
    let mut out = tokio::io::stdout();
    if peer.is_v2() {
        let _ = write_msg(&mut out, &CoreMsg::Hello { proto: PIPE_PROTO }).await;
    }
    let mut metrics_started = false;
    let base = Duration::from_millis(200);
    let mut backoff = base;

    loop {
        let link = match &role {
            Role::Accept => accept_link(&endpoint).await,
            Role::Connect(addr) => connect_link(&endpoint, addr.clone()).await,
        };
        if let Ok(mut link) = link {
            if authenticate(&mut link, &secret).await.is_ok() {
                backoff = base; // reset on a good connection
                if !metrics_started {
                    if let Some((path, title)) = &metrics {
                        crate::monitor::metrics::spawn(
                            endpoint.clone(),
                            link.remote_id(),
                            counters.clone(),
                            path.clone(),
                            title.clone(),
                        );
                        metrics_started = true;
                    }
                }
                // Negotiate the transport + maybe upgrade to WebRTC. `s` (and its
                // keepalive) stays in scope for the session's lifetime.
                let mut s = negotiate_session_halves(link, counters.clone()).await;
                eprintln!("[riftpipe] connected — syncing ({:?})", s.transport);
                match session(&mut peer, &mut rx, &mut out, &mut *s.sink, &mut *s.source).await? {
                    SessionOutcome::StdinClosed => {
                        s.sink.finish().await;
                        return Ok(());
                    }
                    SessionOutcome::LinkClosed => {
                        eprintln!("[riftpipe] disconnected — reconnecting…");
                    }
                }
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Apply edit ops to a naive "editor buffer" (char-offset based), exactly as
    /// a frontend would.
    fn apply_ops(buf: &mut String, ops: &[EditOp]) {
        let char_to_byte = |s: &str, c: usize| -> usize {
            s.char_indices().nth(c).map(|(i, _)| i).unwrap_or(s.len())
        };
        for op in ops {
            match op {
                EditOp::Snapshot { text } => *buf = text.clone(),
                EditOp::Insert { pos, text } => {
                    let i = char_to_byte(buf, *pos);
                    buf.insert_str(i, text);
                }
                EditOp::Delete { pos, len } => {
                    let start = char_to_byte(buf, *pos);
                    let end = char_to_byte(buf, *pos + *len);
                    buf.replace_range(start..end, "");
                }
            }
        }
    }

    #[test]
    fn event_driven_exchange_keeps_editor_buffers_in_sync() {
        let mut a = PipePeer::new("a");
        let mut b = PipePeer::new("b");
        let mut buf_a = String::new();
        let mut buf_b = String::new();

        // Each "editor" applies its own local edit and pushes the resulting delta
        // (what `run_pipe`'s stdin arm does).
        let la = EditOp::Insert { pos: 0, text: "hello ".into() };
        apply_ops(&mut buf_a, std::slice::from_ref(&la));
        a.apply_local(&la);
        let delta_a = a.encode_since_sent();

        let lb = EditOp::Insert { pos: 0, text: "world".into() };
        apply_ops(&mut buf_b, std::slice::from_ref(&lb));
        b.apply_local(&lb);
        let delta_b = b.encode_since_sent();

        // Deltas arrive (the recv arm): merge and apply the emitted ops.
        apply_ops(&mut buf_b, &b.merge_remote(&delta_a));
        apply_ops(&mut buf_a, &a.merge_remote(&delta_b));

        assert_eq!(buf_a, a.content(), "editor A out of sync with its CRDT");
        assert_eq!(buf_b, b.content(), "editor B out of sync with its CRDT");
        assert_eq!(buf_a, buf_b, "editors diverged: {buf_a:?} vs {buf_b:?}");
        assert!(buf_a.contains("hello") && buf_a.contains("world"));
    }

    #[test]
    fn pipe_agent_names_are_unique_so_concurrent_edits_converge() {
        let (na, nb) = (pipe_agent_name(), pipe_agent_name());
        assert_ne!(na, nb);
        assert!(na.starts_with("pipe-") && na.len() == 21);
        let mut a = PipePeer::new(&na);
        let mut b = PipePeer::new(&nb);
        a.apply_local(&EditOp::Insert { pos: 0, text: "hello".into() });
        let da = a.encode_since_sent();
        b.apply_local(&EditOp::Insert { pos: 0, text: "world".into() });
        let db = b.encode_since_sent();
        b.merge_remote(&da);
        a.merge_remote(&db);
        assert_eq!(a.content(), b.content());
        assert!(a.content().contains("hello") && a.content().contains("world"));
    }

    #[test]
    fn version_vector_resync_recovers_a_dropped_delta() {
        let mut a = PipePeer::new("a");
        let mut b = PipePeer::new("b");

        // A makes two edits; B receives only the FIRST (the second delta is
        // "lost", e.g. across a reconnect).
        a.apply_local(&EditOp::Insert { pos: 0, text: "one ".into() });
        let d1 = a.encode_since_sent();
        a.apply_local(&EditOp::Insert { pos: 4, text: "two".into() });
        let _dropped = a.encode_since_sent();
        b.merge_remote(&d1);
        assert_ne!(a.content(), b.content(), "B should be behind after the drop");

        // Reconcile: B advertises its version, A sends exactly what B is missing.
        let bv = b.version_vector_pairs();
        let missing = a.ops_since(&bv).expect("A should have ops B lacks");
        b.merge_remote(&missing);

        assert_eq!(a.content(), b.content(), "resync must re-converge");
        assert!(b.content().contains("one") && b.content().contains("two"));
    }

    #[test]
    fn resync_sends_nothing_when_already_in_sync() {
        let mut a = PipePeer::new("a");
        let mut b = PipePeer::new("b");
        a.apply_local(&EditOp::Insert { pos: 0, text: "hello".into() });
        let d = a.encode_since_sent();
        b.merge_remote(&d);
        assert_eq!(a.content(), b.content());
        // B is caught up -> A has nothing to send.
        assert!(a.ops_since(&b.version_vector_pairs()).is_none());
    }

    // --- reconnection (session) tests ---
    use async_trait::async_trait;
    use std::collections::VecDeque;

    struct MockSink {
        sent: Vec<Vec<u8>>,
    }
    #[async_trait]
    impl Sink for MockSink {
        async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
            self.sent.push(msg);
            Ok(())
        }
        async fn finish(&mut self) {}
    }
    /// Yields queued frames, then `None` forever — simulating a link that
    /// delivers some data and then drops.
    struct DroppingSource {
        queue: VecDeque<Vec<u8>>,
    }
    #[async_trait]
    impl Source for DroppingSource {
        async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
            Ok(self.queue.pop_front())
        }
    }
    /// Never yields — a live but quiet link.
    struct PendingSource;
    #[async_trait]
    impl Source for PendingSource {
        async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn session_resumes_same_doc_across_a_reconnect() {
        // Peer A produces a delta to deliver to B.
        let mut a = PipePeer::new("a");
        a.apply_local(&EditOp::Insert { pos: 0, text: "hello".into() });
        let delta = a.encode_since_sent();

        let mut b = PipePeer::new("b");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<FrontendMsg>();
        let mut out: Vec<u8> = Vec::new();

        // Session 1: deliver the delta, then the link drops.
        let mut sink = MockSink { sent: vec![] };
        let mut src = DroppingSource {
            queue: VecDeque::from(vec![frame(TAG_DELTA, &delta)]),
        };
        let outcome = session(&mut b, &mut rx, &mut out, &mut sink, &mut src)
            .await
            .unwrap();
        assert_eq!(outcome, SessionOutcome::LinkClosed);
        assert_eq!(b.content(), "hello", "delta applied");

        // Session 2 (reconnect) with a fresh, quiet link: state persists, and on
        // a real drop it would reconcile via the on-connect SYNC (recorded here).
        let mut sink2 = MockSink { sent: vec![] };
        let mut src2 = DroppingSource {
            queue: VecDeque::new(),
        };
        let outcome2 = session(&mut b, &mut rx, &mut out, &mut sink2, &mut src2)
            .await
            .unwrap();
        assert_eq!(outcome2, SessionOutcome::LinkClosed);
        assert_eq!(b.content(), "hello", "doc state persists across reconnect");
        assert!(!sink2.sent.is_empty(), "a reconnect sends an on-connect SYNC");
        drop(tx);
    }

    #[tokio::test]
    async fn session_quits_when_stdin_closes() {
        let mut b = PipePeer::new("b");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<FrontendMsg>();
        drop(tx); // frontend gone
        let mut out: Vec<u8> = Vec::new();
        let mut sink = MockSink { sent: vec![] };
        let mut src = PendingSource; // link stays up, so only stdin can end it
        let outcome = session(&mut b, &mut rx, &mut out, &mut sink, &mut src)
            .await
            .unwrap();
        assert_eq!(outcome, SessionOutcome::StdinClosed);
    }

    #[test]
    fn protocol_round_trips_as_json() {
        let op = EditOp::Insert {
            pos: 5,
            text: "hi".into(),
        };
        let line = serde_json::to_string(&op).unwrap();
        assert_eq!(line, r#"{"op":"insert","pos":5,"text":"hi"}"#);
        assert_eq!(serde_json::from_str::<EditOp>(&line).unwrap(), op);
    }

    // --- protocol v2 (DESIGN §16 bridge snapshot race) ---

    /// A v2 frontend, following the rules `nvim/riftpipe.lua` implements: local
    /// edits land at once and are stamped with `ack` = last applied batch seq; a
    /// batch applies only if its `lseq` equals the number of messages sent.
    #[derive(Default)]
    struct FrontSim {
        text: Vec<char>,
        sent: u64,
        applied: u64,
        stale: u64,
    }

    impl FrontSim {
        fn text(&self) -> String {
            self.text.iter().collect()
        }

        fn apply(&mut self, op: &EditOp) {
            match op {
                EditOp::Insert { pos, text } => {
                    assert!(*pos <= self.text.len(), "insert out of range");
                    let v: Vec<char> = text.chars().collect();
                    self.text.splice(*pos..*pos, v);
                }
                EditOp::Delete { pos, len } => {
                    assert!(pos + len <= self.text.len(), "delete out of range");
                    self.text.drain(*pos..pos + len);
                }
                EditOp::Snapshot { text } => self.text = text.chars().collect(),
            }
        }

        /// A local edit: lands in the buffer at once; sent stamped with `ack`.
        fn local(&mut self, op: EditOp) -> FrontendMsg {
            self.apply(&op);
            self.sent += 1;
            let ack = Some(self.applied);
            match op {
                EditOp::Snapshot { text } => FrontendMsg::Snapshot { text, ack },
                EditOp::Insert { pos, text } => FrontendMsg::Insert { pos, text, ack },
                EditOp::Delete { pos, len } => FrontendMsg::Delete { pos, len, ack },
            }
        }

        fn receive(&mut self, msg: CoreMsg) {
            if let CoreMsg::Batch { seq, lseq, ops } = msg {
                if lseq != self.sent {
                    self.stale += 1;
                    return;
                }
                for op in &ops {
                    self.apply(op);
                }
                self.applied = seq;
            }
        }
    }

    /// A remote edit merged while the frontend was typing, then the frontend's
    /// edit: the in-flight batch is stale and dropped, the correction applies.
    fn race_setup(stale_edit: EditOp) {
        let mut remote = PipePeer::new("remote");
        let mut core = PipePeer::new_v2("core");
        let mut fe = FrontSim::default();
        assert!(core
            .apply_frontend(fe.local(EditOp::Snapshot { text: "hello".into() }))
            .is_none());
        remote.merge_remote(&core.encode_since_sent());

        remote.apply_local(&EditOp::Insert { pos: 0, text: "R".into() });
        let in_flight = core.merge_remote_v2(&remote.encode_since_sent()).expect("batch");
        let correction = core
            .apply_frontend(fe.local(stale_edit))
            .expect("core corrects the stale frontend");
        remote.merge_remote(&core.encode_since_sent());

        fe.receive(in_flight);
        assert_eq!(fe.text(), "helloX");
        assert_eq!(fe.stale, 1);
        fe.receive(correction);
        assert_eq!(fe.text(), "RhelloX");
        assert_eq!(core.content(), "RhelloX");
        assert_eq!(remote.content(), "RhelloX");
    }

    #[test]
    fn v2_typing_between_merge_and_apply_keeps_the_remote_edit() {
        race_setup(EditOp::Insert { pos: 5, text: "X".into() });
    }

    #[test]
    fn v2_stale_snapshot_is_diffed_against_the_frontends_base() {
        race_setup(EditOp::Snapshot { text: "helloX".into() });
    }

    /// The bridge's desync recovery: a batch fails to apply, the bridge rolls it
    /// back and resends its text acked at the last batch it fully applied (0).
    /// The core then re-sends the batch; acking the failed batch instead would
    /// make the snapshot delete the remote insert.
    #[test]
    fn v2_resync_at_the_last_applied_ack_redraws_the_failed_batch() {
        let resync = |ack: u64| {
            let mut remote = PipePeer::new("remote");
            let mut core = PipePeer::new_v2("core");
            let snap = |ack| FrontendMsg::Snapshot { text: "ab".into(), ack: Some(ack) };
            assert!(core.apply_frontend(snap(0)).is_none());
            remote.merge_remote(&core.encode_since_sent());
            remote.apply_local(&EditOp::Insert { pos: 0, text: "R".into() });
            let failed = core.merge_remote_v2(&remote.encode_since_sent()).expect("batch");
            assert!(matches!(failed, CoreMsg::Batch { seq: 1, lseq: 1, .. }));
            let reply = core.apply_frontend(snap(ack));
            (core.content(), reply)
        };
        let (content, reply) = resync(0);
        assert_eq!(content, "Rab");
        assert_eq!(
            reply,
            Some(CoreMsg::Batch { seq: 2, lseq: 2, ops: vec![EditOp::Insert { pos: 0, text: "R".into() }] })
        );
        let (content, _) = resync(1);
        assert_eq!(content, "ab", "acking the failed batch reverts it");
    }

    /// The frontend counts every line it sends; a line the core can't parse (an
    /// unknown future op, bad JSON) must still count, or every later batch
    /// carries a too-low `lseq` and is dropped as stale forever.
    #[test]
    fn v2_unparseable_frontend_line_still_counts_toward_lseq() {
        let mut remote = PipePeer::new("remote");
        let mut core = PipePeer::new_v2("core");
        let mut fe = FrontSim::default();
        assert!(core.apply_frontend(fe.local(EditOp::Snapshot { text: "ab".into() })).is_none());
        remote.merge_remote(&core.encode_since_sent());
        for line in [r#"{"op":"cursor","pos":1,"ack":0}"#, "not json"] {
            fe.sent += 1;
            assert!(core.apply_frontend(parse_frontend_line(line)).is_none());
        }
        assert_eq!(
            parse_frontend_line(r#"{"op":"cursor","pos":1,"ack":3}"#),
            FrontendMsg::Unparsed { ack: Some(3) }
        );
        assert_eq!(parse_frontend_line("{"), FrontendMsg::Unparsed { ack: None });
        remote.apply_local(&EditOp::Insert { pos: 0, text: "R".into() });
        fe.receive(core.merge_remote_v2(&remote.encode_since_sent()).expect("batch"));
        assert_eq!(fe.stale, 0);
        assert_eq!(fe.text(), "Rab");
        assert_eq!(core.content(), "Rab");
    }

    #[test]
    fn v1_snapshot_race_still_clobbers() {
        let mut c = PipePeer::new("c");
        c.apply_local(&EditOp::Snapshot { text: "hello".into() });
        let mut remote = PipePeer::new("remote");
        remote.merge_remote(&c.encode_since_sent());
        remote.apply_local(&EditOp::Insert { pos: 0, text: "R".into() });
        c.merge_remote(&remote.encode_since_sent());
        assert_eq!(c.content(), "Rhello");
        // The frontend never saw "R": its snapshot is diffed against the tip.
        c.apply_local(&EditOp::Snapshot { text: "helloX".into() });
        assert_eq!(c.content(), "helloX");
    }

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            if n == 0 {
                0
            } else {
                self.0 % n
            }
        }
    }

    const TOKENS: [&str; 7] = ["a", "é", "😀", "e\u{301}", "\n", "xy", "漢"];

    /// Two v2 cores, each with a frontend, and the queues between them; every
    /// step is one arm of `session` or one frontend action.
    struct Sim {
        cores: [PipePeer; 2],
        fronts: [FrontSim; 2],
        to_core: [VecDeque<FrontendMsg>; 2],
        to_front: [VecDeque<CoreMsg>; 2],
        net: [VecDeque<Vec<u8>>; 2],
    }

    impl Sim {
        fn new() -> Self {
            Sim {
                cores: [PipePeer::new_v2("A"), PipePeer::new_v2("B")],
                fronts: [FrontSim::default(), FrontSim::default()],
                to_core: [VecDeque::new(), VecDeque::new()],
                to_front: [VecDeque::new(), VecDeque::new()],
                net: [VecDeque::new(), VecDeque::new()],
            }
        }

        fn random_local(&mut self, i: usize, r: &mut Rng) {
            let len = self.fronts[i].text.len() as u64;
            let op = if len > 0 && r.below(3) == 0 {
                let pos = r.below(len) as usize;
                let n = 1 + r.below((len - pos as u64).min(5)) as usize;
                EditOp::Delete { pos, len: n }
            } else {
                let pos = r.below(len + 1) as usize;
                let mut s = String::new();
                for _ in 0..1 + r.below(3) {
                    s.push_str(TOKENS[r.below(TOKENS.len() as u64) as usize]);
                }
                EditOp::Insert { pos, text: s }
            };
            let m = self.fronts[i].local(op);
            self.to_core[i].push_back(m);
        }

        /// The session's stdin arm.
        fn core_local(&mut self, i: usize) -> bool {
            let Some(m) = self.to_core[i].pop_front() else {
                return false;
            };
            let before = self.cores[i].version();
            let reply = self.cores[i].apply_frontend(m);
            if self.cores[i].version() != before {
                let d = self.cores[i].encode_since_sent();
                self.net[1 - i].push_back(d);
            }
            if let Some(r) = reply {
                self.to_front[i].push_back(r);
            }
            true
        }

        /// The session's TAG_DELTA arm.
        fn core_remote(&mut self, i: usize) -> bool {
            let Some(d) = self.net[i].pop_front() else {
                return false;
            };
            if let Some(r) = self.cores[i].merge_remote_v2(&d) {
                self.to_front[i].push_back(r);
            }
            true
        }

        fn front_recv(&mut self, i: usize) -> bool {
            let Some(m) = self.to_front[i].pop_front() else {
                return false;
            };
            self.fronts[i].receive(m);
            true
        }

        fn drain(&mut self) {
            loop {
                let mut any = false;
                for i in 0..2 {
                    while self.core_local(i) {
                        any = true;
                    }
                    while self.core_remote(i) {
                        any = true;
                    }
                    while self.front_recv(i) {
                        any = true;
                    }
                }
                if !any {
                    break;
                }
            }
        }
    }

    #[test]
    fn v2_random_interleavings_converge_with_multibyte_text() {
        let mut stale = 0;
        for seed in 1..=8u64 {
            let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut sim = Sim::new();
            let m = sim.fronts[0].local(EditOp::Snapshot {
                text: "seed\nline".into(),
            });
            sim.to_core[0].push_back(m);
            for _ in 0..400 {
                let i = r.below(2) as usize;
                match r.below(4) {
                    0 => sim.random_local(i, &mut r),
                    1 => {
                        sim.core_local(i);
                    }
                    2 => {
                        sim.front_recv(i);
                    }
                    _ => {
                        sim.core_remote(i);
                    }
                }
            }
            sim.drain();
            assert_eq!(sim.cores[0].content(), sim.cores[1].content(), "cores diverged (seed {seed})");
            assert_eq!(sim.fronts[0].text(), sim.cores[0].content(), "frontend A != core A (seed {seed})");
            assert_eq!(sim.fronts[1].text(), sim.cores[1].content(), "frontend B != core B (seed {seed})");
            stale += sim.fronts[0].stale + sim.fronts[1].stale;
        }
        assert!(stale > 0, "schedule never exercised the race");
    }

    #[test]
    fn protocol_v2_wire_shapes() {
        assert_eq!(
            serde_json::to_string(&CoreMsg::Hello { proto: 2 }).unwrap(),
            r#"{"op":"hello","proto":2}"#
        );
        let batch = CoreMsg::Batch {
            seq: 1,
            lseq: 0,
            ops: vec![EditOp::Insert { pos: 0, text: "R".into() }],
        };
        assert_eq!(
            serde_json::to_string(&batch).unwrap(),
            r#"{"op":"batch","seq":1,"lseq":0,"ops":[{"op":"insert","pos":0,"text":"R"}]}"#
        );
        assert_eq!(
            serde_json::from_str::<FrontendMsg>(r#"{"op":"insert","pos":5,"text":"hi"}"#).unwrap(),
            FrontendMsg::Insert { pos: 5, text: "hi".into(), ack: None }
        );
        assert_eq!(
            serde_json::from_str::<FrontendMsg>(r#"{"op":"delete","pos":1,"len":2,"ack":7}"#).unwrap(),
            FrontendMsg::Delete { pos: 1, len: 2, ack: Some(7) }
        );
        assert_eq!(pipe_proto(None), 1);
        assert_eq!(pipe_proto(Some("2")), 2);
        assert_eq!(pipe_proto(Some("x")), 1);
        assert!(PipePeer::with_proto("p", 2).is_v2());
    }

    #[tokio::test]
    async fn session_v2_writes_a_batch_for_a_remote_delta() {
        let mut a = PipePeer::new("a");
        a.apply_local(&EditOp::Insert { pos: 0, text: "R".into() });
        let delta = a.encode_since_sent();

        let mut b = PipePeer::new_v2("b");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<FrontendMsg>();
        let mut out: Vec<u8> = Vec::new();
        let mut sink = MockSink { sent: vec![] };
        let mut src = DroppingSource {
            queue: VecDeque::from(vec![frame(TAG_DELTA, &delta)]),
        };
        let outcome = session(&mut b, &mut rx, &mut out, &mut sink, &mut src)
            .await
            .unwrap();
        assert_eq!(outcome, SessionOutcome::LinkClosed);
        let msgs: Vec<CoreMsg> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            msgs,
            vec![CoreMsg::Batch {
                seq: 1,
                lseq: 0,
                ops: vec![EditOp::Insert { pos: 0, text: "R".into() }],
            }]
        );
        drop(tx);
    }

    /// v1 output is exactly today's: bare edit ops, never `hello`/`batch`.
    #[tokio::test]
    async fn session_v1_writes_plain_ops_never_hello_or_batch() {
        let mut a = PipePeer::new("a");
        a.apply_local(&EditOp::Insert { pos: 0, text: "R".into() });
        let delta = a.encode_since_sent();

        let mut b = PipePeer::with_proto("b", pipe_proto(None));
        assert!(!b.is_v2());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<FrontendMsg>();
        let mut out: Vec<u8> = Vec::new();
        let mut sink = MockSink { sent: vec![] };
        let mut src = DroppingSource {
            queue: VecDeque::from(vec![frame(TAG_DELTA, &delta)]),
        };
        let outcome = session(&mut b, &mut rx, &mut out, &mut sink, &mut src)
            .await
            .unwrap();
        assert_eq!(outcome, SessionOutcome::LinkClosed);
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, "{\"op\":\"insert\",\"pos\":0,\"text\":\"R\"}\n");
        assert!(serde_json::from_str::<CoreMsg>(out.trim()).is_err());
        drop(tx);
    }

    /// Past MAX_EMITTED batches without a frontend edit the oldest versions are
    /// dropped; an edit acking a retained batch still anchors exactly.
    #[test]
    fn v2_emitted_versions_are_capped_and_recent_acks_still_anchor() {
        let mut remote = PipePeer::new("remote");
        let mut core = PipePeer::new_v2("core");
        let mut fe = FrontSim::default();
        assert!(core.apply_frontend(fe.local(EditOp::Snapshot { text: "ab".into() })).is_none());
        remote.merge_remote(&core.encode_since_sent());
        let mut batches = VecDeque::new();
        for i in 0..MAX_EMITTED + 8 {
            let op = if i % 2 == 0 {
                EditOp::Insert { pos: 0, text: "x".into() }
            } else {
                EditOp::Delete { pos: 0, len: 1 }
            };
            remote.apply_local(&op);
            batches.push_back(core.merge_remote_v2(&remote.encode_since_sent()).expect("batch"));
        }
        assert_eq!(core.fe.as_ref().unwrap().emitted.len(), MAX_EMITTED);
        // Apply all but the last three, then type: those three are in flight.
        let in_flight = batches.split_off(batches.len() - 3);
        for m in batches {
            fe.receive(m);
        }
        assert_eq!(fe.applied, (MAX_EMITTED + 5) as u64);
        let correction = core
            .apply_frontend(fe.local(EditOp::Insert { pos: 2, text: "Z".into() }))
            .expect("correction for the in-flight batches");
        remote.merge_remote(&core.encode_since_sent());
        for m in in_flight {
            fe.receive(m);
        }
        assert_eq!(fe.stale, 3);
        fe.receive(correction);
        assert_eq!(fe.text(), core.content());
        assert_eq!(core.content(), remote.content());
        assert!(core.content().contains('Z'));
    }
}
