//! Generic append-only **event log** — the library's history + debugging
//! backbone. Every device appends to its OWN log in the synced tree, so logs
//! merge across peers with zero conflict (one writer per file); their union,
//! time-sorted, is a full cross-peer history.
//!
//! Pure layout, rotation, JSONL formatting, coalescing, and push-debounce
//! rules live in [`riftpipe_core::sync::events`]; this module is the browser
//! shell owning OPFS persistence, timers, single-tab writer serialization,
//! `riftpipe:event` DOM dispatch, and `#[wasm_bindgen]` exports.
//!
//! Layout per device: logs live in `events/` (tree-level) or `<dir>/events/`
//! (one per top-level dir that logs), with the same segment rules in each. In
//! each, the active `<device-id>.jsonl` takes new lines; once it would pass
//! [`SEGMENT_MAX_BYTES`] it is frozen into an immutable segment
//! `<device-id>.NNNNNN.jsonl` and the active file restarts. So an append
//! re-sends at most one small file, never the whole history.
//!
//! **Log dirs.** `logEvent(kind, data, dir)` appends to `<dir>/events/`; the
//! lib's own merge/delete events go to the owning top-level dir's log when it
//! has one, else the tree-level log; auth events are tree-level.
//! `readEvents(dir)` reads one dir's log; with no dir it merges all of them.
//! Each returned event carries `scope`, the dir it was read from.
//!
//! Event files are whole-file LWW over best-effort gossip. If a segment's one
//! push is dropped but the restarted (short) active file lands, a live peer
//! would lose those lines until it reconnects — so for
//! [`SEGMENT_REPUSH_WINDOW_MS`] after a rotation, pushes re-send the recent
//! segments too (at most once per [`REPUSH_MS`] each), and one re-push is
//! scheduled that long after each rotation.
//!
//! Pushes are **batched**: an append writes OPFS (and fires `riftpipe:event`)
//! at once, but the active file goes to the mesh on a trailing [`DEBOUNCE_MS`]
//! timer (at most [`EVENT_PUSH_MAX_WAIT_MS`] after the oldest unpushed line).
//! `mesh.merge` lines don't trigger a push of their own; they ride along with
//! the next one, or go out after [`MERGE_PUSH_DELAY_MS`]. Without this every
//! remote merge made every peer re-broadcast its log — N² multi-chunk traffic
//! per board write, crowding out the board files themselves on best-effort
//! gossip. A push that finds no session for its board goes nowhere; a starting
//! session takes what its Syncer lacks ([`push_unsynced`]).
//!
//! Appends within a tab go through one writer queue, so concurrent `log` /
//! `logEvent` calls never lose lines to each other's read-modify-write. Sibling
//! tabs of one profile can still race (each has its own queue).
//!
//! App-agnostic: the library records what *it* uniquely knows — remote merges
//! (which file arrived) and auth transitions (claim/grant/request) — while apps
//! append their own semantic events (`logEvent("card.move", …)`). Each layer
//! logs what only it can see; the merged log tells the whole story. Every event
//! also fires a `riftpipe:event` CustomEvent on `window` for live debugging.

use std::cell::RefCell;
use std::collections::HashMap;

use futures_util::StreamExt;
use riftpipe_core::sync::events::{
    delete_log_data, due_repushes, event_line, events_dir, flush_params_for_kind, flush_wake,
    is_device_event_file, log_path, next_segment_seq, path_log_dir, plan_append, plan_flush,
    record_active_log, segment_path, should_log_merge, take_due_active_logs, valid_log_dir,
    ActiveLog, AppendPlan, FlushPlan, FlushWake, RecentSegment,
};
pub use riftpipe_core::sync::events::{
    DEBOUNCE_MS, DELETE_LOG_BATCH_MS, EVENTS_DIR, EVENT_PUSH_MAX_WAIT_MS, MERGE_LOG_COALESCE_MS,
    MERGE_PUSH_DELAY_MS, REPUSH_MS, SEGMENT_MAX_BYTES, SEGMENT_REPUSH_WINDOW_MS,
};
use wasm_bindgen::prelude::*;

/// Current wall-clock timestamp in whole milliseconds (`Date.now()`).
fn now_ms() -> u64 {
    js_sys::Date::now().max(0.0) as u64
}

/// This device's stable id (hex) — the same signing identity that authors writes.
fn device_hex() -> String {
    crate::sync::tree_sync::load_or_create_device().id().iter().map(|b| format!("{b:02x}")).collect()
}

thread_local! {
    /// Segments this tab rotated within the re-push window.
    static RECENT_SEGMENTS: RefCell<Vec<RecentSegment>> = const { RefCell::new(Vec::new()) };
    static FLUSH: RefCell<Option<FlushPlan>> = const { RefCell::new(None) };
    static ACTIVE: RefCell<Vec<ActiveLog>> = const { RefCell::new(Vec::new()) };
    /// Last `mesh.merge` log time (ms) per path, for [`should_log_merge`].
    static LAST_MERGE: RefCell<HashMap<String, u64>> = RefCell::new(HashMap::new());
    /// Last `mesh.delete` log time (ms) per path, for [`should_log_merge`]-style coalescing.
    static LAST_DELETE: RefCell<HashMap<String, u64>> = RefCell::new(HashMap::new());
    /// Remote deletes gathered for the next batched `mesh.delete` event.
    static PENDING_DELETES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Plan a push after an append and arm a timer for it.
fn schedule_flush(now: u64, kind: &str) {
    let (delay, trailing) = flush_params_for_kind(kind);
    let plan = FLUSH.with(|f| {
        let p = plan_flush(*f.borrow(), now, delay, trailing, EVENT_PUSH_MAX_WAIT_MS);
        *f.borrow_mut() = Some(p);
        p
    });
    let mut wait = plan.due_ms.saturating_sub(now);
    wasm_bindgen_futures::spawn_local(async move {
        loop {
            gloo_timers::future::TimeoutFuture::new(wait.min(u32::MAX as u64) as u32).await;
            let wake = FLUSH.with(|f| flush_wake(&mut f.borrow_mut(), plan.due_ms, now_ms()));
            match wake {
                FlushWake::Push => {
                    push_pending(false).await;
                    return;
                }
                FlushWake::Sleep(ms) => wait = ms,
                FlushWake::Stop => return,
            }
        }
    });
}

/// Push what's pending: recent segments due a re-push, then every active log
/// that changed since its last push (or, with `force`, regardless). Dropped if
/// the page has switched boards since — another board's log must never reach
/// this board's mesh.
async fn push_pending(force: bool) {
    let board = crate::storage::opfs::active_board();
    let now = now_ms();
    let segs = RECENT_SEGMENTS.with(|r| {
        let mut r = r.borrow_mut();
        r.retain(|s| s.board == board);
        due_repushes(&mut r, now, SEGMENT_REPUSH_WINDOW_MS, REPUSH_MS)
    });
    for seg in &segs {
        if let Some(bytes) = crate::storage::opfs::read_path(seg).await {
            crate::sync::tree_sync::push(seg, bytes.as_bytes());
        }
    }
    let force = force || !segs.is_empty();
    let due = ACTIVE.with(|a| take_due_active_logs(&mut a.borrow_mut(), board, force));
    for (path, content) in due {
        crate::sync::tree_sync::push(&path, content.as_bytes());
    }
}

/// Log a `mesh.merge` event for `path`, coalesced per [`MERGE_LOG_COALESCE_MS`].
pub fn log_merge(path: &str) {
    if LAST_MERGE.with(|m| should_log_merge(&mut m.borrow_mut(), path, now_ms(), MERGE_LOG_COALESCE_MS)) {
        log_for_path(path, "mesh.merge", serde_json::json!({ "path": path }));
    }
}

/// Log that a peer's delete removed `path` (never for event-log paths; a path already logged in
/// the last [`MERGE_LOG_COALESCE_MS`] is skipped). Deletes landing within
/// [`DELETE_LOG_BATCH_MS`] share ONE `mesh.delete` event ([`delete_log_data`]), so a card delete
/// costs each peer one event, not one per file.
pub fn log_delete(path: &str) {
    if !LAST_DELETE.with(|m| should_log_merge(&mut m.borrow_mut(), path, now_ms(), MERGE_LOG_COALESCE_MS)) {
        return;
    }
    let first = PENDING_DELETES.with(|p| {
        let mut p = p.borrow_mut();
        p.push(path.to_string());
        p.len() == 1
    });
    if first {
        wasm_bindgen_futures::spawn_local(async {
            gloo_timers::future::TimeoutFuture::new(DELETE_LOG_BATCH_MS as u32).await;
            let batch = PENDING_DELETES.with(|p| std::mem::take(&mut *p.borrow_mut()));
            if let Some(d) = delete_log_data(&batch) {
                // A batch is logged under its first path's dir.
                let data = serde_json::from_str(&d.to_json()).unwrap_or(serde_json::Value::Null);
                log_for_path(&d.path, "mesh.delete", data);
            }
        });
    }
}

/// Which log an append goes to.
enum LogDir {
    /// This log dir (`""` = tree-level); an invalid one drops the event.
    At(String),
    /// The log of the top-level dir owning this synced path, if that dir already has an
    /// `events/` here; else the tree-level log.
    ForPath(String),
}

/// The log dir `d` resolves to now on `board`, or `None` to drop the event (an invalid dir).
async fn resolve_log_dir(board: &[u8; 32], d: LogDir) -> Option<String> {
    match d {
        LogDir::At(s) => valid_log_dir(&s).then_some(s),
        LogDir::ForPath(p) => Some(match path_log_dir(&p) {
            Some(head) if !crate::storage::opfs::list_path_in(board, &events_dir(head)).await.is_empty() => head.to_string(),
            _ => String::new(),
        }),
    }
}

/// What a writer job does.
enum JobOp {
    /// Append one event line to the log `dir` resolves to (on `board`, or the active board if `None`).
    Append { board: Option<[u8; 32]>, dir: LogDir, kind: String, data: serde_json::Value },
    /// Push this device's event files on a board that its live Syncer lacks ([`push_unsynced_files`]).
    PushUnsynced([u8; 32]),
}

/// One queued writer job; `done` fires once it has run (an append's line written, or dropped).
struct Job {
    op: JobOp,
    done: Option<futures_channel::oneshot::Sender<()>>,
}

thread_local! {
    /// This tab's single event writer; jobs run strictly one after another.
    static QUEUE: RefCell<Option<futures_channel::mpsc::UnboundedSender<Job>>> = const { RefCell::new(None) };
}

/// Hand `job` to this tab's writer, starting the writer loop on first use.
fn enqueue(job: Job) {
    QUEUE.with(|q| {
        let mut q = q.borrow_mut();
        let tx = q.get_or_insert_with(|| {
            let (tx, mut rx) = futures_channel::mpsc::unbounded::<Job>();
            wasm_bindgen_futures::spawn_local(async move {
                while let Some(j) = rx.next().await {
                    match j.op {
                        JobOp::Append { board, dir, kind, data } => write_one(board, dir, &kind, data).await,
                        JobOp::PushUnsynced(topic) => push_unsynced_files(topic).await,
                    }
                    if let Some(d) = j.done {
                        let _ = d.send(());
                    }
                }
            });
            tx
        });
        let _ = tx.unbounded_send(job);
    });
}

/// Write one `{ts, device, kind, …data}` event to the log `dir` resolves to: archive the active
/// log into a segment first if it's full, then persist the active log to OPFS and sync both to
/// peers. Never fails loudly — logging is additive history.
async fn write_one(board: Option<[u8; 32]>, dir: LogDir, kind: &str, data: serde_json::Value) {
    let board = board.unwrap_or_else(crate::storage::opfs::active_board);
    let Some(dir) = resolve_log_dir(&board, dir).await else { return };
    let ts = js_sys::Date::new_0().to_iso_string().as_string().unwrap_or_default();
    let device = device_hex();
    let line = event_line(&ts, &device, kind, &data.to_string());
    let path = log_path(&dir, &device);

    let current = crate::storage::opfs::read_path_in(&board, &path).await.unwrap_or_default();
    let now = now_ms();
    let active = match plan_append(&current, &line, SEGMENT_MAX_BYTES) {
        AppendPlan::AppendActive { active } => active,
        AppendPlan::Rotate { archive, active } => {
            let names = crate::storage::opfs::list_path_in(&board, &events_dir(dir.as_str())).await;
            let Some(seg) = write_segment(board, &dir, &device, &names, &archive).await else { return };
            if board == crate::storage::opfs::active_board() {
                // A segment goes out at once (the restarted active file must not land
                // first and shrink a peer's copy), then once more after the re-push gap.
                crate::sync::tree_sync::push(&seg, archive.as_bytes());
                RECENT_SEGMENTS.with(|r| {
                    r.borrow_mut().push(RecentSegment { board, path: seg, rotated_ms: now, pushed_ms: now });
                });
                wasm_bindgen_futures::spawn_local(async {
                    gloo_timers::future::TimeoutFuture::new(REPUSH_MS as u32 + 50).await;
                    push_pending(true).await;
                });
            }
            active
        }
    };
    if crate::storage::opfs::write_path_in(&board, &path, active.as_bytes()).await.is_ok() {
        ACTIVE.with(|a| record_active_log(&mut a.borrow_mut(), board, path, active));
        if board == crate::storage::opfs::active_board() {
            schedule_flush(now, kind);
            dispatch_event(&line);
        }
    }
}

/// Whether segment `path` on board `topic` is taken in a way OPFS doesn't show yet: a merged write
/// of it queued for OPFS, or a record (live or tombstone) in the board's mesh Syncer, which holds a
/// peer's file before it lands.
fn segment_held(topic: [u8; 32], path: &str) -> bool {
    crate::storage::opfs::write_queued(topic, path)
        || matches!(crate::network::gossip::try_held_disk(topic, path), Some(Some(_)))
        || crate::network::gossip::try_is_tombstoned(topic, path) == Some(true)
}

/// Write `archive` as `device`'s segment in log dir `dir` on board `topic`, at the first number
/// from [`next_segment_seq`] of `names` (a listing taken just before) that is free: one whose file
/// is in OPFS or [`segment_held`] is skipped, so a segment missing from the listing (a peer's or a
/// moved one, still landing) is never overwritten. The path written, or `None` if the write failed.
async fn write_segment(topic: [u8; 32], dir: &str, device: &str, names: &[String], archive: &str) -> Option<String> {
    let first = next_segment_seq(names, device);
    for seq in first..first.saturating_add(10_000) {
        let seg = segment_path(dir, device, seq);
        // Held is checked again after the OPFS await: the Syncer holds a merge from the moment it
        // arrives, so one that arrives during the await is caught there.
        if segment_held(topic, &seg) || crate::storage::opfs::path_is_file_in(&topic, &seg).await || segment_held(topic, &seg) {
            continue;
        }
        return crate::storage::opfs::write_path_in(&topic, &seg, archive.as_bytes()).await.ok().map(|_| seg);
    }
    None
}

/// Push this device's event files — in every log dir — on board `topic` whose OPFS content the live mesh Syncer doesn't
/// hold. A batched push that fires while no session for the board is up goes nowhere: e.g. a line
/// appended while connecting, after [`crate::storage::opfs::restore_syncer`] read the tree. Runs on the
/// writer queue, so no append is mid-write and each file read is its newest content.
async fn push_unsynced_files(topic: [u8; 32]) {
    let device = device_hex();
    let Ok(root) = crate::storage::opfs::board_root(&topic).await else { return };
    let mut dirs = vec![String::new()];
    dirs.extend(crate::storage::opfs::list(&root).await.into_iter().filter(|n| !n.is_empty() && valid_log_dir(n)));
    for d in dirs {
        let Ok(base) = (if d.is_empty() { Ok(root.clone()) } else { crate::storage::opfs::subdir(&root, &d, false).await }) else {
            continue;
        };
        let Ok(dir) = crate::storage::opfs::subdir(&base, EVENTS_DIR, false).await else { continue };
        for name in crate::storage::opfs::list(&dir).await {
            if !is_device_event_file(&name, &device) {
                continue;
            }
            let path = format!("{}/{name}", events_dir(&d));
            crate::storage::opfs::writes_settled(topic, Some(&path)).await;
            let Some(text) = crate::storage::opfs::read_text(&dir, &name).await else { continue };
            let disk = *blake3::hash(text.as_bytes()).as_bytes();
            match crate::network::gossip::try_held_disk(topic, &path) {
                None => return, // the session ended, or the page switched boards
                Some(held) if held == Some(disk) => {}
                Some(_) => {
                    crate::sync::tree_sync::push(&path, text.as_bytes());
                }
            }
        }
    }
}

/// Run [`push_unsynced_files`] for board `topic` on this tab's writer queue (after any queued
/// appends); resolves once it has run. Called when a mesh session for the board starts.
pub(crate) async fn push_unsynced(topic: [u8; 32]) {
    let (tx, rx) = futures_channel::oneshot::channel();
    enqueue(Job { op: JobOp::PushUnsynced(topic), done: Some(tx) });
    let _ = rx.await;
}

/// Append one event to this device's tree-level log via the tab's writer queue; resolves
/// once it has been written.
pub async fn append(kind: &str, data: serde_json::Value) {
    append_in("", kind, data).await
}

/// Append one event to this device's log in log dir `dir` (`""` = tree-level); resolves once
/// written (or dropped, for an invalid dir).
pub async fn append_in(dir: &str, kind: &str, data: serde_json::Value) {
    let (tx, rx) = futures_channel::oneshot::channel();
    enqueue(Job { op: JobOp::Append { board: None, dir: LogDir::At(dir.into()), kind: kind.into(), data }, done: Some(tx) });
    let _ = rx.await;
}

/// Append one event to `board`'s log in log dir `dir` (`""` = tree-level); resolves once written.
pub(crate) async fn append_on_board(board: [u8; 32], dir: &str, kind: &str, data: serde_json::Value) {
    let (tx, rx) = futures_channel::oneshot::channel();
    enqueue(Job { op: JobOp::Append { board: Some(board), dir: LogDir::At(dir.into()), kind: kind.into(), data }, done: Some(tx) });
    let _ = rx.await;
}

/// Fire-and-forget tree-level append usable from sync contexts (queues the write).
pub fn log(kind: &str, data: serde_json::Value) {
    log_in("", kind, data)
}

/// Fire-and-forget append to log dir `dir`.
pub fn log_in(dir: &str, kind: &str, data: serde_json::Value) {
    enqueue(Job { op: JobOp::Append { board: None, dir: LogDir::At(dir.into()), kind: kind.into(), data }, done: None });
}

/// Fire-and-forget append to `board`'s log in log dir `dir`.
pub(crate) fn log_on_board(board: [u8; 32], dir: &str, kind: &str, data: serde_json::Value) {
    enqueue(Job { op: JobOp::Append { board: Some(board), dir: LogDir::At(dir.into()), kind: kind.into(), data }, done: None });
}

/// Fire-and-forget append to the log owning synced `path` ([`LogDir::ForPath`]).
fn log_for_path(path: &str, kind: &str, data: serde_json::Value) {
    enqueue(Job { op: JobOp::Append { board: None, dir: LogDir::ForPath(path.into()), kind: kind.into(), data }, done: None });
}

/// Fire a `riftpipe:event` CustomEvent (detail: the JSON line) so a debug view
/// can tail the log live — nothing app-specific here.
fn dispatch_event(line: &str) {
    if let Some(w) = web_sys::window() {
        let init = web_sys::CustomEventInit::new();
        init.set_detail(&JsValue::from_str(line));
        if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict("riftpipe:event", &init) {
            let _ = w.dispatch_event(&ev);
        }
    }
}

/// App-facing: append a semantic event to log dir `dir` (`undefined`/`""` = the tree-level
/// log; an invalid dir drops the event). `data_json` is a JSON object string (e.g.
/// `{"id":"tk_1","to":"Done"}`); its fields join ts/device/kind on the line.
#[wasm_bindgen(js_name = logEvent)]
pub async fn log_event(kind: String, data_json: String, dir: Option<String>) {
    let data = serde_json::from_str(&data_json).unwrap_or(serde_json::Value::Null);
    append_in(&dir.unwrap_or_default(), &kind, data).await;
}

/// The JSON-object lines of one log file. Anyone with the link can write
/// `events/*` on an open board, so non-JSON lines and non-object values
/// (`null`, `7`, `[…]`) are skipped; apps still validate field types.
pub(crate) fn parse_event_lines(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v.is_object())
        .collect()
}

/// The log dirs present here: `""` (tree-level) plus every top-level dir with an `events/`.
async fn log_dirs() -> Vec<String> {
    let mut out = vec![String::new()];
    for name in crate::storage::opfs::list_path("").await {
        if !name.is_empty() && valid_log_dir(&name) && !crate::storage::opfs::list_path(&events_dir(&name)).await.is_empty() {
            out.push(name);
        }
    }
    out
}

/// The time-sorted history as a JSON array string, oldest first: log dir `dir`'s
/// `events/*.jsonl` (`""` = tree-level; an invalid dir gives `[]`), or with no dir, every log
/// dir's merged. Each event gets `scope` = the dir it was read from.
#[wasm_bindgen(js_name = readEvents)]
pub async fn read_events(dir: Option<String>) -> String {
    let dirs = match dir {
        Some(d) if valid_log_dir(&d) => vec![d],
        Some(_) => Vec::new(),
        None => log_dirs().await,
    };
    let mut events: Vec<serde_json::Value> = Vec::new();
    for d in dirs {
        let base = events_dir(&d);
        for fname in crate::storage::opfs::list_path(&base).await {
            if !fname.ends_with(".jsonl") {
                continue;
            }
            let text = crate::storage::opfs::read_path(&format!("{base}/{fname}")).await.unwrap_or_default();
            for mut v in parse_event_lines(&text) {
                if let Some(m) = v.as_object_mut() {
                    m.insert("scope".into(), serde_json::json!(d));
                }
                events.push(v);
            }
        }
    }
    events.sort_by(|a, b| {
        let ka = a.get("ts").and_then(|v| v.as_str()).unwrap_or("");
        let kb = b.get("ts").and_then(|v| v.as_str()).unwrap_or("");
        ka.cmp(kb)
    });
    serde_json::to_string(&events).unwrap_or_else(|_| "[]".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::*;

    /// Prove that `riftpipe_core::sync::events::{event_line, delete_log_data}` produces
    /// byte-identical JSON to `serde_json` across reserved fields, nested values, unicode,
    /// escapes, control characters, and delete batches.
    #[wasm_bindgen_test]
    fn core_json_output_is_byte_identical_to_serde_json() {
        let reference_event_line = |ts: &str, device: &str, kind: &str, data: serde_json::Value| {
            let mut obj = serde_json::Map::new();
            obj.insert("ts".into(), serde_json::json!(ts));
            obj.insert("device".into(), serde_json::json!(device));
            obj.insert("kind".into(), serde_json::json!(kind));
            if let serde_json::Value::Object(m) = data {
                for (k, v) in m {
                    if riftpipe_core::sync::events::RESERVED_FIELDS.contains(&k.as_str()) {
                        continue;
                    }
                    obj.insert(k, v);
                }
            }
            serde_json::Value::Object(obj).to_string()
        };

        let cases = [
            serde_json::json!({}),
            serde_json::json!(null),
            serde_json::json!([1, 2]),
            serde_json::json!({"ts":"x","device":"evil","kind":"y","scope":"evil","id":"tk_1"}),
            serde_json::json!({
                "z": [true, false, null, -42, 12.5, "a/b"],
                "a": { "b": "hi\n\"there\"\\", "c": "\u{0000}\u{0008}\u{000c}\r\t\u{001f}😀" }
            }),
        ];
        for data in cases {
            let got = event_line("2026-01-01T00:00:00.000Z", "dev\"1", "card.move\\2", &data.to_string());
            let want = reference_event_line("2026-01-01T00:00:00.000Z", "dev\"1", "card.move\\2", data);
            assert_eq!(got, want);
        }

        let one = delete_log_data(&["tickets/t/card.md".to_string()]).unwrap();
        assert_eq!(one.to_json(), serde_json::json!({ "path": "tickets/t/card.md" }).to_string());

        let card: Vec<String> = ["tickets/t/meta.toml", "tickets/t/card.md", "tickets/t/comments/c1.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let multi = delete_log_data(&card).unwrap();
        let want_multi = serde_json::json!({
            "path": "tickets/t/card.md",
            "paths": ["tickets/t/card.md", "tickets/t/comments/c1.md", "tickets/t/meta.toml"],
            "dir": "tickets/t"
        })
        .to_string();
        assert_eq!(multi.to_json(), want_multi);
    }

    /// A segment the listing missed — in OPFS already, or a merge still queued for OPFS — is
    /// skipped, never overwritten.
    #[wasm_bindgen_test]
    async fn write_segment_skips_segments_the_listing_missed() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(topic);
        let (s1, s2) = (segment_path("", "dev", 1), segment_path("", "dev", 2));
        crate::storage::opfs::write_path_in(&topic, &s1, b"moved\n").await.unwrap();
        crate::storage::opfs::queue_merged_file(topic, s2.clone(), b"merged\n".to_vec(), || {});
        let seg = write_segment(topic, "", "dev", &[], "archive\n").await;
        assert_eq!(seg.as_deref(), Some("events/dev.000003.jsonl"));
        crate::storage::opfs::writes_settled(topic, None).await;
        assert_eq!(crate::storage::opfs::read_path(&s1).await.as_deref(), Some("moved\n"));
        assert_eq!(crate::storage::opfs::read_path(&s2).await.as_deref(), Some("merged\n"));
        assert_eq!(crate::storage::opfs::read_path("events/dev.000003.jsonl").await.as_deref(), Some("archive\n"));
    }

    /// tk_eae61782: a flatten moved this device's `000001` segment into `events/` just before this
    /// device's active log there rotated; the rotation numbered from an OPFS listing that lacked
    /// it and archived over it, its newer write winning everywhere. Here the moved segment is held
    /// by the mesh Syncer but hasn't landed in OPFS: the rotation must take `000002`.
    #[wasm_bindgen_test]
    async fn rotation_never_archives_over_a_segment_the_syncer_holds() {
        use crate::network::gossip::{clear_active, gossip_agent, set_active, try_held_disk, Auth, GossipTreeSync, Mesh};
        let secret = riftpipe_core::security::crypto::generate_secret();
        let topic = riftpipe_core::security::crypto::topic_from_secret(&secret);
        clear_active();
        crate::storage::opfs::set_active_board(topic);
        let dev = device_hex();
        let full = format!("{}\n", "x".repeat(SEGMENT_MAX_BYTES - 10));
        crate::storage::opfs::write_path_in(&topic, &log_path("", &dev), full.as_bytes()).await.unwrap();
        let mesh = Mesh::join(iroh::SecretKey::generate(), riftpipe_core::security::crypto::BoardSecret::Legacy(secret), None).await.expect("mesh");
        let syncer = riftpipe_core::sync::Syncer::new(gossip_agent());
        let device = crate::sync::tree_sync::load_or_create_device();
        set_active(GossipTreeSync::new(mesh, syncer, std::rc::Rc::new(|_| {}), Auth::load(device, riftpipe_core::security::identity::BoardBinding::legacy(topic))));
        let s1 = segment_path("", &dev, 1);
        let moved = "{\"kind\":\"mesh.merge\",\"path\":\"riftpipe/board.md\"}\n";
        crate::sync::tree_sync::push(&s1, moved.as_bytes()); // held by the Syncer, not in OPFS
        append("mesh.merge", serde_json::json!({ "path": "tickets/t/card.md" })).await;
        let held = try_held_disk(topic, &s1);
        clear_active();
        assert_eq!(held, Some(Some(*blake3::hash(moved.as_bytes()).as_bytes())), "the moved segment is untouched");
        assert_eq!(crate::storage::opfs::read_path(&s1).await, None, "nothing was archived at 000001");
        assert_eq!(crate::storage::opfs::read_path(&segment_path("", &dev, 2)).await.as_deref(), Some(full.as_str()));
        assert!(crate::storage::opfs::read_path(&log_path("", &dev)).await.unwrap().contains("tickets/t/card.md"));
    }

    #[wasm_bindgen_test]
    async fn append_in_writes_the_dirs_log_and_read_events_stamps_scope() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(topic);
        append("auth.test", serde_json::json!({})).await;
        append_in("alpha", "card.create", serde_json::json!({ "id": "tk_a" })).await;
        append_in("../x", "card.create", serde_json::json!({ "id": "tk_bad" })).await; // dropped
        let dev = device_hex();
        assert!(crate::storage::opfs::read_path(&log_path("alpha", &dev)).await.unwrap().contains("tk_a"));
        let alpha: Vec<serde_json::Value> = serde_json::from_str(&read_events(Some("alpha".into())).await).unwrap();
        assert_eq!(alpha.len(), 1);
        assert_eq!(alpha[0]["scope"], "alpha");
        let all: Vec<serde_json::Value> = serde_json::from_str(&read_events(None).await).unwrap();
        assert!(all.iter().any(|e| e["kind"] == "auth.test" && e["scope"] == ""));
        assert!(all.iter().any(|e| e["id"] == "tk_a" && e["scope"] == "alpha"));
        assert!(!all.iter().any(|e| e["id"] == "tk_bad"));
        assert_eq!(read_events(Some("../x".into())).await, "[]");
    }

    #[wasm_bindgen_test]
    async fn merge_logs_go_to_the_owning_dirs_log() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(topic);
        append_in("alpha", "x", serde_json::json!({})).await; // creates alpha/events/
        log_merge("alpha/tickets/t/card.md");
        log_merge("beta/tickets/t/card.md");
        append("flush", serde_json::json!({})).await; // the queue is FIFO: both merges are written
        let alpha: Vec<serde_json::Value> = serde_json::from_str(&read_events(Some("alpha".into())).await).unwrap();
        assert!(alpha.iter().any(|e| e["kind"] == "mesh.merge" && e["path"] == "alpha/tickets/t/card.md"));
        let tree: Vec<serde_json::Value> = serde_json::from_str(&read_events(Some("".into())).await).unwrap();
        assert!(
            tree.iter().any(|e| e["kind"] == "mesh.merge" && e["path"] == "beta/tickets/t/card.md"),
            "beta has no log yet: {tree:?}"
        );
    }

    #[wasm_bindgen_test]
    async fn two_dirty_logs_both_push() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(topic);
        append("a", serde_json::json!({})).await;
        append_in("alpha", "b", serde_json::json!({})).await;
        assert_eq!(ACTIVE.with(|a| a.borrow().iter().filter(|l| l.dirty).count()), 2);
        push_pending(false).await;
        assert_eq!(ACTIVE.with(|a| a.borrow().iter().filter(|l| l.dirty).count()), 0);
    }

    #[wasm_bindgen_test]
    fn parse_event_lines_keeps_only_objects() {
        let text = "null\n7\n[1]\n\"s\"\nnot json\n{}\n{\"ts\":\"T\",\"device\":\"d\",\"kind\":\"k\"}\n";
        let v = parse_event_lines(text);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], serde_json::json!({}));
        assert_eq!(v[1]["kind"], "k");
    }

    /// A line whose batched push fired with no session up (appended while connecting, after the
    /// restore read the tree) reaches the Syncer once a session for its board starts.
    #[wasm_bindgen_test]
    async fn push_unsynced_pushes_event_lines_the_session_lacks() {
        use crate::network::gossip::{clear_active, gossip_agent, set_active, try_held_disk, Auth, GossipTreeSync, Mesh};
        let secret = riftpipe_core::security::crypto::generate_secret();
        let topic = riftpipe_core::security::crypto::topic_from_secret(&secret);
        clear_active();
        crate::storage::opfs::set_active_board(topic);
        append("card.create", serde_json::json!({ "id": "tk_unsynced" })).await;
        append_in("alpha", "card.create", serde_json::json!({ "id": "tk_unsynced_a" })).await;
        // Its push fires with no session up and goes nowhere.
        gloo_timers::future::TimeoutFuture::new(DEBOUNCE_MS as u32 + 300).await;
        let path = log_path("", &device_hex());
        let text = crate::storage::opfs::read_path(&path).await.expect("the line is on disk");
        let apath = log_path("alpha", &device_hex());
        let atext = crate::storage::opfs::read_path(&apath).await.expect("the dir's line is on disk");
        let mesh = Mesh::join(iroh::SecretKey::generate(), riftpipe_core::security::crypto::BoardSecret::Legacy(secret), None).await.expect("mesh");
        let syncer = riftpipe_core::sync::Syncer::new(gossip_agent());
        let device = crate::sync::tree_sync::load_or_create_device();
        set_active(GossipTreeSync::new(mesh, syncer, std::rc::Rc::new(|_| {}), Auth::load(device, riftpipe_core::security::identity::BoardBinding::legacy(topic))));
        assert_eq!(try_held_disk(topic, &path), Some(None), "the new session's Syncer lacks the log");
        push_unsynced(topic).await;
        let held = try_held_disk(topic, &path);
        let aheld = try_held_disk(topic, &apath);
        clear_active();
        assert_eq!(held, Some(Some(*blake3::hash(text.as_bytes()).as_bytes())), "the session holds the log");
        assert_eq!(aheld, Some(Some(*blake3::hash(atext.as_bytes()).as_bytes())), "the session holds the dir's log");
    }

    /// The flush timer runs on setTimeout's monotonic clock, plans on `Date.now()`, which can lag it
    /// (the OS slewing the wall clock made 15 s merge-push timers wake ~10 ms early in
    /// `host-reload.mjs`). A timer that wakes before its plan is due must still push.
    #[wasm_bindgen_test]
    async fn flush_timer_woken_before_due_still_pushes() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(topic);
        FLUSH.with(|f| *f.borrow_mut() = None);
        let path = "events/early-wake.jsonl".to_string();
        ACTIVE.with(|a| *a.borrow_mut() = vec![ActiveLog { board: topic, path, content: "x\n".into(), dirty: true }]);
        // Plan as if the wall clock read 300 ms ahead: the timer wakes after the debounce,
        // while `Date.now()` is still 300 ms short of the plan's due time.
        schedule_flush(now_ms() + 300, "card.create");
        gloo_timers::future::TimeoutFuture::new(DEBOUNCE_MS as u32 + 800).await;
        assert_eq!(FLUSH.with(|f| *f.borrow()), None, "the plan was taken");
        assert_eq!(
            ACTIVE.with(|a| a.borrow().iter().map(|l| l.dirty).collect::<Vec<_>>()),
            vec![false],
            "the active log was pushed"
        );
    }

    /// A burst of remote deletes (a card's files) is logged as ONE `mesh.delete` event.
    #[wasm_bindgen_test]
    async fn remote_delete_burst_logs_one_event() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(topic);
        let seen = std::rc::Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = seen.clone();
        let cb = Closure::<dyn FnMut(web_sys::CustomEvent)>::new(move |e: web_sys::CustomEvent| {
            if let Some(line) = e.detail().as_string() {
                sink.borrow_mut().push(line);
            }
        });
        let w = web_sys::window().unwrap();
        w.add_event_listener_with_callback("riftpipe:event", cb.as_ref().unchecked_ref()).unwrap();
        for p in ["tickets/burst/card.md", "tickets/burst/comments/c.md", "tickets/burst/meta.toml"] {
            log_delete(p);
        }
        log_delete("tickets/burst/card.md"); // a duplicate: coalesced away
        gloo_timers::future::TimeoutFuture::new(DELETE_LOG_BATCH_MS as u32 + 1_500).await;
        w.remove_event_listener_with_callback("riftpipe:event", cb.as_ref().unchecked_ref()).unwrap();
        let deletes: Vec<serde_json::Value> = seen
            .borrow()
            .iter()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["kind"] == "mesh.delete" && v["path"].as_str().is_some_and(|p| p.starts_with("tickets/burst/")))
            .collect();
        assert_eq!(deletes.len(), 1, "one event for the burst: {deletes:?}");
        assert_eq!(deletes[0]["dir"], "tickets/burst");
        assert_eq!(deletes[0]["paths"].as_array().unwrap().len(), 3);
    }
}
