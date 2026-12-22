//! OPFS (Origin Private File System) helpers — the browser's private, serverless
//! filesystem, wrapped as a small path/tree API. App-agnostic: any file-based app
//! (a folder of documents) persists and syncs through these.
//!
//! The synced tree is **scoped per board**: board `topic`'s files live under
//! `.boards/<hex topic>/` (dot-prefixed, so never synced itself). OPFS is one
//! per origin but trust is per board, so one shared tree would let a claimed
//! board's files be primed or pushed into whatever other board this browser
//! opens next — scoping makes that impossible by construction, in any number of
//! tabs. The path API ([`read_path`] / [`write_path`] / [`list_path`]) addresses
//! the active board's tree.

use std::{cell::{Cell, RefCell}, collections::BTreeSet};

use crate::sync::recovery::{with_recovery_lock, SessionRebirths, TextInput, TextOutcome};

use riftpipe_core::sync::recovery::{valid_text_path, Lookup};
use riftpipe_core::sync::{is_text_path, is_wal_path, DurablePath, Restored, Syncer};

use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    File, FileSystemDirectoryHandle, FileSystemFileHandle, FileSystemGetDirectoryOptions,
    FileSystemGetFileOptions, FileSystemWritableFileStream,
};

/// Parent of every board's tree: `.boards/<hex topic>/`.
const BOARDS_DIR: &str = ".boards";
/// Never-synced dot-dir holding one durable sync record per path (see
/// [`queue_record`] / [`restore_syncer`]) — a dot-dir, so `tree_files` already
/// skips it.
const SYNC_DIR: &str = ".riftpipe-sync";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct BoardActivation {
    pub(crate) topic: [u8; 32],
    generation: u64,
}

thread_local! {
    /// Set on connect; before then the path API uses the board this page will connect to.
    static ACTIVE_BOARD: Cell<Option<BoardActivation>> = const { Cell::new(None) };
}

/// Scope the path API to board `topic` (on connect).
pub(crate) fn set_active_board(topic: [u8; 32]) {
    let prev_board = ACTIVE_BOARD.with(|board| {
        let current = board.get();
        if current.is_some_and(|active| active.topic == topic) {
            return None;
        }
        let prev = current
            .map(|active| active.topic)
            .unwrap_or_else(crate::sync::tree_sync::page_board_topic);
        // A return to a previously opened topic is a new activation.
        let generation = current.map_or(1, |active| active.generation.wrapping_add(1));
        board.set(Some(BoardActivation { topic, generation }));
        (prev != topic).then_some(prev)
    });
    if let Some(prev) = prev_board {
        crate::storage::capture::on_board_switch(Some(prev), topic);
    }
}

pub(crate) fn active_board_activation() -> BoardActivation {
    ACTIVE_BOARD.with(Cell::get).unwrap_or_else(|| BoardActivation {
        topic: crate::sync::tree_sync::page_board_topic(),
        generation: 0,
    })
}

/// The board the path API currently addresses.
pub(crate) fn active_board() -> [u8; 32] {
    active_board_activation().topic
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The root of board `topic`'s synced tree (created on demand).
pub async fn board_root(topic: &[u8; 32]) -> Result<FileSystemDirectoryHandle, JsValue> {
    let boards = subdir(&opfs_root().await?, BOARDS_DIR, true).await?;
    subdir(&boards, &hex(topic), true).await
}

/// The root of board `topic`'s synced tree, if it already exists (never creates a directory).
async fn board_root_existing(topic: &[u8; 32]) -> Option<FileSystemDirectoryHandle> {
    let boards = subdir(&opfs_root().await.ok()?, BOARDS_DIR, false).await.ok()?;
    subdir(&boards, &hex(topic), false).await.ok()
}

/// The OPFS root directory for this origin.
pub async fn opfs_root() -> Result<FileSystemDirectoryHandle, JsValue> {
    let nav = web_sys::window().ok_or_else(|| JsValue::from_str("no window"))?.navigator();
    Ok(JsFuture::from(nav.storage().get_directory()).await?.unchecked_into())
}

/// A child directory handle (optionally created).
pub async fn subdir(parent: &FileSystemDirectoryHandle, name: &str, create: bool) -> Result<FileSystemDirectoryHandle, JsValue> {
    let opts = FileSystemGetDirectoryOptions::new();
    opts.set_create(create);
    Ok(JsFuture::from(parent.get_directory_handle_with_options(name, &opts)).await?.unchecked_into())
}

/// Read a file in `dir` as text, or `None` if it doesn't exist (or isn't UTF-8).
pub async fn read_text(dir: &FileSystemDirectoryHandle, name: &str) -> Option<String> {
    String::from_utf8(read_bytes(dir, name).await?).ok()
}

/// Read a file in `dir` as raw bytes, or `None` if it doesn't exist (or can't be read: see
/// [`read_bytes_checked`]).
pub async fn read_bytes(dir: &FileSystemDirectoryHandle, name: &str) -> Option<Vec<u8>> {
    read_bytes_checked(dir, name).await.ok().flatten()
}

/// How many times [`read_bytes_checked`] reads a file that is there before it gives up.
const READ_ATTEMPTS: u32 = 20;
/// The pause between those reads, in ms.
const READ_RETRY_MS: u32 = 10;

/// Read file `name` in `dir` as raw bytes: `Ok(None)` only when there is no file by that name
/// ([`no_file_there`]). A file that is there but fails to read is read again, up to
/// [`READ_ATTEMPTS`] times: a write to it that closes while a read is between `getFile()` and
/// `arrayBuffer()` makes that `File` snapshot unreadable (`NotReadableError`), and a fresh
/// snapshot reads the new bytes. `Err` (the last error) once every attempt failed.
pub(crate) async fn read_bytes_checked(dir: &FileSystemDirectoryHandle, name: &str) -> Result<Option<Vec<u8>>, JsValue> {
    let mut attempt = 1;
    loop {
        let error = match JsFuture::from(dir.get_file_handle(name)).await {
            Ok(handle) => match read_file_handle(&handle.unchecked_into()).await {
                Ok(bytes) => return Ok(Some(bytes)),
                Err(error) => error,
            },
            Err(error) if no_file_there(&error) => return Ok(None),
            Err(error) => error,
        };
        if attempt == READ_ATTEMPTS {
            return Err(error);
        }
        attempt += 1;
        gloo_timers::future::TimeoutFuture::new(READ_RETRY_MS).await;
    }
}

async fn read_file_handle(handle: &FileSystemFileHandle) -> Result<Vec<u8>, JsValue> {
    let file: File = JsFuture::from(handle.get_file()).await?.unchecked_into();
    let buf = JsFuture::from(file.array_buffer()).await?;
    Ok(js_sys::Uint8Array::new(&buf).to_vec())
}

/// An OPFS lookup error that means there is no file at that name: nothing there
/// (`NotFoundError`), or a directory, or a file where a directory was asked for (`TypeMismatchError`).
fn no_file_there(error: &JsValue) -> bool {
    error.dyn_ref::<web_sys::DomException>().is_some_and(|e| matches!(e.name().as_str(), "NotFoundError" | "TypeMismatchError"))
}

/// Write text to a file in `dir` (created if absent).
pub async fn write_text(dir: &FileSystemDirectoryHandle, name: &str, content: &str) -> Result<(), JsValue> {
    write_bytes(dir, name, content.as_bytes()).await
}

/// Write bytes to a file in `dir` (created if absent). A failed write aborts its stream, so it
/// leaves no browser swap file ([`is_browser_swap_file`]) behind.
pub async fn write_bytes(dir: &FileSystemDirectoryHandle, name: &str, bytes: &[u8]) -> Result<(), JsValue> {
    write_bytes_with_close(dir, name, bytes, false).await
}

async fn write_bytes_with_close(dir: &FileSystemDirectoryHandle, name: &str, bytes: &[u8], fail_close: bool) -> Result<(), JsValue> {
    let handle = create_file_handle(dir, name).await?;
    write_handle_with_close(&handle, bytes, fail_close).await
}

async fn create_file_handle(dir: &FileSystemDirectoryHandle, name: &str) -> Result<FileSystemFileHandle, JsValue> {
    let opts = FileSystemGetFileOptions::new();
    opts.set_create(true);
    Ok(JsFuture::from(dir.get_file_handle_with_options(name, &opts)).await?.unchecked_into())
}

async fn write_handle_with_close(handle: &FileSystemFileHandle, bytes: &[u8], fail_close: bool) -> Result<(), JsValue> {
    let w: FileSystemWritableFileStream =
        JsFuture::from(handle.create_writable()).await?.unchecked_into();
    let written = write_and_close(&w, bytes, fail_close).await;
    if written.is_err() {
        let _ = JsFuture::from(w.abort()).await;
    }
    written
}

async fn write_and_close(w: &FileSystemWritableFileStream, bytes: &[u8], fail_close: bool) -> Result<(), JsValue> {
    JsFuture::from(w.write_with_u8_array(bytes)?).await?;
    if fail_close {
        return Err(JsValue::from_str("injected OPFS close failure"));
    }
    JsFuture::from(w.close()).await?;
    Ok(())
}

/// The older raw helpers skip empty components. A path cannot use that
/// spelling to bypass the text fence (e.g. `card.md/` aliases `card.md`).
pub(crate) fn addresses_text(path: &str) -> bool {
    is_text_path(path.trim_end_matches('/'))
}

/// Write bytes to a path like `notes/<id>/doc.md` on the active board's tree,
/// creating dirs as needed. An app (local) write: it first lets any queued merged
/// write of the same path land, so the older merge can't overwrite it afterwards.
pub async fn write_path(path: &str, bytes: &[u8]) -> Result<(), JsValue> {
    let topic = active_board();
    writes_settled(topic, Some(path)).await;
    write_path_in(&topic, path, bytes).await
}

/// Write bytes to `path` on board `topic`'s tree — the sync layer lands a peer's
/// merged file in the board it arrived on, even if the page has since switched.
pub async fn write_path_in(topic: &[u8; 32], path: &str, bytes: &[u8]) -> Result<(), JsValue> {
    write_path_under(&board_root(topic).await?, path, bytes).await
}

/// Write bytes to `path` under directory `root`, creating dirs as needed.
async fn write_path_under(root: &FileSystemDirectoryHandle, path: &str, bytes: &[u8]) -> Result<(), JsValue> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let Some((file, dirs)) = parts.split_last() else { return Ok(()) };
    let mut dir = root.clone();
    for d in dirs {
        dir = subdir(&dir, d, true).await?;
    }
    write_bytes(&dir, file, bytes).await
}

/// Delete the file at `path` under `root`, then remove the directories it leaves
/// empty (never `root` itself). `Ok(false)` — nothing removed — if there was no
/// file there (a directory isn't one), or `path` has a dot-prefixed part.
async fn remove_path_under(root: &FileSystemDirectoryHandle, path: &str) -> Result<bool, JsValue> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.iter().any(|p| p.starts_with('.')) {
        return Ok(false);
    }
    let Some((file, dirs)) = parts.split_last() else { return Ok(false) };
    let mut chain = vec![root.clone()];
    for d in dirs {
        match subdir(chain.last().expect("chain starts at the root"), d, false).await {
            Ok(sub) => chain.push(sub),
            Err(_) => return Ok(false),
        }
    }
    let parent = chain.last().expect("chain starts at the root");
    if JsFuture::from(parent.get_file_handle(file)).await.is_err() {
        return Ok(false);
    }
    if JsFuture::from(parent.remove_entry(file)).await.is_err() {
        return Ok(false);
    }
    for i in (1..chain.len()).rev() {
        if !list(&chain[i]).await.is_empty() {
            break;
        }
        if JsFuture::from(chain[i - 1].remove_entry(dirs[i - 1])).await.is_err() {
            break;
        }
    }
    Ok(true)
}

/// Delete the file at `path` on board `topic`'s tree, then remove the directories
/// it leaves empty (never the board root). `Ok(false)` — nothing removed — if there
/// was no file there (a directory isn't one), or `path` has a dot-prefixed part:
/// machine-local entries (`.claimed`, `.riftpipe-sync`) are never deleted this way.
pub async fn remove_path_in(topic: &[u8; 32], path: &str) -> Result<bool, JsValue> {
    remove_path_under(&board_root(topic).await?, path).await
}

/// Delete the file at `path` on the active board's tree ([`remove_path_in`]). An app
/// (local) delete: it first lets any queued merged write of the same path land, so
/// the older merge can't bring the file back afterwards (mirrors [`write_path`]).
pub async fn remove_path(path: &str) -> Result<bool, JsValue> {
    let topic = active_board();
    writes_settled(topic, Some(path)).await;
    remove_path_in(&topic, path).await
}

/// Whether `path`'s durable record on the active board is a tombstone (`DurableKind::Deleted`),
/// once any queued write for it has landed.
pub async fn record_is_deleted(path: &str) -> bool {
    let topic = active_board();
    writes_settled(topic, Some(path)).await;
    matches!(read_record(&topic, path).await.map(|r| r.kind), Some(riftpipe_core::sync::DurableKind::Deleted { .. }))
}

pub(crate) async fn read_record(topic: &[u8; 32], path: &str) -> Option<DurablePath> {
    let root = board_root_existing(topic).await?;
    let dir = subdir(&root, SYNC_DIR, false).await.ok()?;
    let bytes = read_bytes(&dir, &format!("{}.rec", riftpipe_core::sync::record_name(path))).await?;
    postcard::from_bytes::<DurablePath>(&bytes).ok().filter(|rec| rec.path == path)
}

/// An expected missing handle is the only OPFS error that can establish absence.
fn missing_handle(error: &JsValue) -> bool {
    error.dyn_ref::<web_sys::DomException>().is_some_and(|e| e.name() == "NotFoundError")
}

fn lookup_result<T>(result: Result<Option<T>, JsValue>) -> Lookup<T> {
    match result {
        Ok(Some(value)) => Lookup::Found(value),
        Ok(None) => Lookup::Missing,
        Err(error) => Lookup::Unreadable(crate::sync::recovery::describe_error(&error)),
    }
}

async fn checked_dir(parent: &FileSystemDirectoryHandle, name: &str) -> Result<Option<FileSystemDirectoryHandle>, JsValue> {
    match subdir(parent, name, false).await {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if missing_handle(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn checked_board_root(topic: &[u8; 32]) -> Result<Option<FileSystemDirectoryHandle>, JsValue> {
    let Some(boards) = checked_dir(&opfs_root().await?, BOARDS_DIR).await? else { return Ok(None) };
    checked_dir(&boards, &hex(topic)).await
}

async fn checked_parent(topic: &[u8; 32], path: &str) -> Result<Option<FileSystemDirectoryHandle>, JsValue> {
    let Some(mut parent) = checked_board_root(topic).await? else { return Ok(None) };
    if let Some((dirs, _)) = path.rsplit_once('/') {
        for name in dirs.split('/') {
            let Some(dir) = checked_dir(&parent, name).await? else { return Ok(None) };
            parent = dir;
        }
    }
    Ok(Some(parent))
}

fn text_leaf(path: &str) -> Result<&str, JsValue> {
    if !valid_text_path(path) {
        return Err(JsValue::from_str("invalid recovery text path"));
    }
    Ok(path.rsplit('/').next().expect("validated nonempty path"))
}

async fn checked_file(parent: &FileSystemDirectoryHandle, name: &str) -> Result<Option<FileSystemFileHandle>, JsValue> {
    match JsFuture::from(parent.get_file_handle(name)).await {
        Ok(handle) => Ok(Some(handle.unchecked_into())),
        Err(error) if missing_handle(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn read_checked_bytes(parent: &FileSystemDirectoryHandle, name: &str) -> Result<Option<Vec<u8>>, JsValue> {
    let Some(handle) = checked_file(parent, name).await? else { return Ok(None) };
    let file: File = JsFuture::from(handle.get_file()).await?.unchecked_into();
    let buf = JsFuture::from(file.array_buffer()).await?;
    Ok(Some(js_sys::Uint8Array::new(&buf).to_vec()))
}

pub(crate) async fn read_text_path_checked(topic: &[u8; 32], path: &str) -> Lookup<String> {
    let t = crate::perf::start();
    let lookup = read_text_path_unmeasured(topic, path).await;
    crate::perf::measure("opfs:read-text", t);
    lookup
}

/// Strict, single-attempt byte read for an unlocked app text read (`valid_text_path` checked):
/// walks `checked_parent` (no empty-component skipping) and calls [`read_checked_bytes`]
/// (`getFile` + `arrayBuffer`) with no `NotReadableError` retry loop so concurrent writes
/// fall back to `RecoveryLock` immediately.
/// Returns `Ok(None)` only when the board/parent/file is absent (`NotFoundError`),
/// `Ok(Some(bytes))` once `arrayBuffer` resolves, or `Err(e)` on any read error
/// (including `NotReadableError`).
pub(crate) async fn read_text_bytes_unlocked(
    topic: &[u8; 32],
    path: &str,
) -> Result<Option<Vec<u8>>, JsValue> {
    let t = crate::perf::start();
    let result = async {
        let name = text_leaf(path)?;
        if fail_recovery_io(topic, path, RecoveryIo::ReadText) {
            return Err(web_sys::DomException::new_with_message_and_name(
                "injected OPFS read failure",
                "NotReadableError",
            )
            .map(JsValue::from)
            .unwrap_or_else(|_| JsValue::from_str("NotReadableError")));
        }
        let Some(parent) = checked_parent(topic, path).await? else {
            return Ok(None);
        };
        read_checked_bytes(&parent, name).await
    }
    .await;
    crate::perf::measure("opfs:read-text", t);
    result
}

async fn read_text_path_unmeasured(topic: &[u8; 32], path: &str) -> Lookup<String> {
    lookup_result(async {
        let name = text_leaf(path)?;
        if fail_recovery_io(topic, path, RecoveryIo::ReadText) {
            return Err(JsValue::from_str("injected OPFS read failure"));
        }
        let Some(parent) = checked_parent(topic, path).await? else { return Ok(None) };
        read_checked_bytes(&parent, name).await?
            .map(|bytes| String::from_utf8(bytes).map_err(|e| JsValue::from_str(&e.to_string())))
            .transpose()
    }.await)
}

/// The text records this tab last read or wrote, per board, as of the board's text-record token
/// `token` (kept in the recovery store, see [`crate::sync::recovery::bump_record_token`]). Every text-record
/// write or removal by this build sets a fresh token before and after it, under the board's
/// cross-tab recovery lock, so the records stay trustworthy while the token is unchanged. Older
/// builds don't set the token: a sibling wake or the 30 s sweep forgets the records instead.
#[derive(Default)]
struct KnownRecords {
    token: Option<String>,
    records: std::collections::BTreeMap<String, DurablePath>,
}

thread_local! {
    static KNOWN_RECORDS: RefCell<std::collections::HashMap<[u8; 32], KnownRecords>> = RefCell::default();
}

/// Run `f` on this board's known records, emptied first unless they were kept as of `token`.
fn with_known_records<T>(topic: &[u8; 32], token: &str, f: impl FnOnce(&mut KnownRecords) -> T) -> T {
    KNOWN_RECORDS.with(|known| {
        let mut known = known.borrow_mut();
        let board = known.entry(*topic).or_default();
        if board.token.as_deref() != Some(token) {
            board.records.clear();
            board.token = Some(token.to_owned());
        }
        f(board)
    })
}

/// Before a text-record write or removal (under the recovery lock): a fresh token, so no tab keeps
/// trusting its known records across the write even if this tab dies before it finishes. This tab
/// keeps its own except `path`'s. A failure here fails the write.
async fn record_write_starts(topic: &[u8; 32], path: &str) -> Result<(), JsValue> {
    match crate::sync::recovery::bump_record_token(topic).await {
        Ok(change) => {
            rekey_known_records(topic, &change, path, None);
            Ok(())
        }
        Err(e) => {
            forget_known_records(topic);
            Err(e)
        }
    }
}

/// After a text-record write or removal: another fresh token, with `written` as `path`'s known
/// record (`None`: not known).
async fn record_write_ends(topic: &[u8; 32], path: &str, written: Option<&DurablePath>) {
    match crate::sync::recovery::bump_record_token(topic).await {
        Ok(change) => rekey_known_records(topic, &change, path, written),
        // The token already changed before the write, so other tabs forgot theirs.
        Err(e) => {
            forget_known_records(topic);
            web_sys::console::warn_1(&e);
        }
    }
}

/// Move this board's known records to `change`'s fresh token, with `path`'s set to `written`. The
/// others carry over only if they were known as of the token the change replaced: then no record
/// was written since they were read, and this write touched only `path`.
fn rekey_known_records(
    topic: &[u8; 32],
    change: &crate::sync::recovery::RecordTokenChange,
    path: &str,
    written: Option<&DurablePath>,
) {
    KNOWN_RECORDS.with(|known| {
        let mut known = known.borrow_mut();
        let board = known.entry(*topic).or_default();
        if board.token != change.previous {
            board.records.clear();
        }
        board.token = Some(change.fresh.clone());
        match written {
            Some(record) => board.records.insert(path.to_owned(), record.clone()),
            None => board.records.remove(path),
        };
    });
}

/// Forget this tab's known records for `topic`, so the next [`read_record_known`] reads OPFS.
pub(crate) fn forget_known_records(topic: &[u8; 32]) {
    KNOWN_RECORDS.with(|known| known.borrow_mut().remove(topic));
}

/// [`read_record_checked`], answered from this tab's known records while the board's record token
/// is still `token`, which the caller read in the same recovery-lock hold with no record write
/// since (`None`: no token yet, always read OPFS). Only for a check that a cached record is still
/// canonical: anything that decides what to write reads OPFS.
pub(crate) async fn read_record_known(topic: &[u8; 32], path: &str, token: Option<&str>) -> Lookup<DurablePath> {
    let Some(token) = token else {
        return read_record_checked(topic, path).await;
    };
    if let Some(record) = with_known_records(topic, token, |board| board.records.get(path).cloned()) {
        // A zero-length span: `opfs:known-record-hit` counts the hits.
        crate::perf::measure("opfs:known-record-hit", crate::perf::start());
        return Lookup::Found(record);
    }
    // A miss: the record wasn't known as of `token` (`opfs:known-record-miss` counts them).
    let t = crate::perf::start();
    let lookup = read_record_checked(topic, path).await;
    crate::perf::measure("opfs:known-record-miss", t);
    with_known_records(topic, token, |board| match &lookup {
        Lookup::Found(record) => {
            board.records.insert(path.to_owned(), record.clone());
        }
        _ => {
            board.records.remove(path);
        }
    });
    lookup
}

pub(crate) async fn read_record_checked(topic: &[u8; 32], path: &str) -> Lookup<DurablePath> {
    let t = crate::perf::start();
    let lookup = read_record_unknown(topic, path).await;
    crate::perf::measure("opfs:read-record", t);
    // What OPFS says now outranks a known record that disagrees.
    KNOWN_RECORDS.with(|known| {
        if let Some(board) = known.borrow_mut().get_mut(topic) {
            if !matches!((&lookup, board.records.get(path)), (Lookup::Found(read), Some(kept)) if read == kept) {
                board.records.remove(path);
            }
        }
    });
    lookup
}

async fn read_record_unknown(topic: &[u8; 32], path: &str) -> Lookup<DurablePath> {
    #[cfg(test)]
    RECORD_READS.with(|n| *n.borrow_mut().entry(*topic).or_default() += 1);
    lookup_result(async {
        text_leaf(path)?;
        if fail_recovery_io(topic, path, RecoveryIo::ReadRecord) {
            return Err(JsValue::from_str("injected OPFS read failure"));
        }
        let Some(root) = checked_board_root(topic).await? else { return Ok(None) };
        let Some(parent) = checked_dir(&root, SYNC_DIR).await? else { return Ok(None) };
        let name = format!("{}.rec", riftpipe_core::sync::record_name(path));
        let Some(bytes) = read_checked_bytes(&parent, &name).await? else { return Ok(None) };
        let (record, rest) = postcard::take_from_bytes::<DurablePath>(&bytes)
            .map_err(|e| JsValue::from_str(&e.to_string()))?;
        if record.path != path || !rest.is_empty() {
            return Err(JsValue::from_str("invalid recovery record path or trailing data"));
        }
        Ok(Some(record))
    }.await)
}

pub(crate) async fn write_record_checked(topic: &[u8; 32], record: &DurablePath) -> Result<(), JsValue> {
    text_leaf(&record.path)?;
    record_write_starts(topic, &record.path).await?;
    let t = crate::perf::start();
    let result = write_record_unmarked(topic, record).await;
    crate::perf::measure("opfs:write-record", t);
    record_write_ends(topic, &record.path, result.is_ok().then_some(record)).await;
    result
}

/// A record write as a build from before the record token makes it: no token change.
#[cfg(test)]
pub(crate) async fn write_record_as_older_build(topic: &[u8; 32], record: &DurablePath) -> Result<(), JsValue> {
    write_record_unmarked(topic, record).await
}

async fn write_record_unmarked(topic: &[u8; 32], record: &DurablePath) -> Result<(), JsValue> {
    let dir = subdir(&board_root(topic).await?, SYNC_DIR, true).await?;
    let bytes = postcard::to_allocvec(record).map_err(|e| JsValue::from_str(&e.to_string()))?;
    let name = format!("{}.rec", riftpipe_core::sync::record_name(&record.path));
    let temporary = format!("{RECOVERY_RECORD_TEMP}{}", hex(&riftpipe_core::security::crypto::generate_secret()));
    let handle = create_file_handle(&dir, &temporary).await?;
    let result = async {
        // Refuse unsupported atomic installation before writing the payload.
        let move_file: js_sys::Function = js_sys::Reflect::get(&handle, &"move".into())?.dyn_into()?;
        write_handle_with_close(&handle, &bytes, fail_recovery_io(topic, &record.path, RecoveryIo::WriteRecord)).await?;
        if fail_recovery_io(topic, &record.path, RecoveryIo::MoveRecord) {
            // Model an interrupted tab: ordinary retries reclaim this temp.
            return Ok(false);
        }
        let moved = move_file.call1(&handle, &name.into())?;
        JsFuture::from(js_sys::Promise::resolve(&moved)).await?;
        Ok(true)
    }.await;
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(JsValue::from_str("injected interruption before OPFS record move")),
        Err(error) => {
            if let Err(cleanup) = JsFuture::from(dir.remove_entry(&temporary)).await {
                if !missing_handle(&cleanup) { web_sys::console::warn_1(&cleanup); }
            }
            Err(error)
        }
    }
}

const RECOVERY_RECORD_TEMP: &str = ".recovery-record-";

/// Only call while holding the board operation lock; no live temp can then belong to a sibling.
pub(crate) async fn clear_recovery_record_temps(topic: &[u8; 32]) -> Result<(), JsValue> {
    let t = crate::perf::start();
    let cleared = clear_recovery_record_temps_unmeasured(topic).await;
    crate::perf::measure("opfs:clear-record-temps", t);
    cleared
}

async fn clear_recovery_record_temps_unmeasured(topic: &[u8; 32]) -> Result<(), JsValue> {
    let Some(root) = checked_board_root(topic).await? else { return Ok(()) };
    let Some(dir) = checked_dir(&root, SYNC_DIR).await? else { return Ok(()) };
    for name in list(&dir).await {
        if let Some(suffix) = name.strip_prefix(RECOVERY_RECORD_TEMP) {
            if suffix.len() == 64 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
                JsFuture::from(dir.remove_entry(&name)).await?;
            }
        }
    }
    Ok(())
}

pub(crate) async fn write_text_path_checked(topic: &[u8; 32], path: &str, content: &str) -> Result<(), JsValue> {
    let t = crate::perf::start();
    let written = write_text_path_unmeasured(topic, path, content).await;
    crate::perf::measure("opfs:write-text", t);
    written
}

async fn write_text_path_unmeasured(topic: &[u8; 32], path: &str, content: &str) -> Result<(), JsValue> {
    let name = text_leaf(path)?;
    let mut parent = board_root(topic).await?;
    if let Some((dirs, _)) = path.rsplit_once('/') {
        for dir in dirs.split('/') {
            parent = subdir(&parent, dir, true).await?;
        }
    }
    write_bytes_with_close(&parent, name, content.as_bytes(), fail_recovery_io(topic, path, RecoveryIo::WriteText)).await
}

pub(crate) async fn remove_text_path_checked(topic: &[u8; 32], path: &str) -> Result<bool, JsValue> {
    let name = text_leaf(path)?;
    let Some(parent) = checked_parent(topic, path).await? else { return Ok(false) };
    let Some(_) = checked_file(&parent, name).await? else { return Ok(false) };
    if fail_recovery_io(topic, path, RecoveryIo::RemoveText) {
        return Err(JsValue::from_str("injected OPFS remove failure"));
    }
    JsFuture::from(parent.remove_entry(name)).await?;
    // Directory cleanup is not part of the projection witness. Only remove
    // empty ancestors; another file (or a browser swap) keeps the directory.
    if let Some((dirs, _)) = path.rsplit_once('/') {
        let Ok(Some(mut parent)) = checked_board_root(topic).await else { return Ok(true) };
        let mut chain = Vec::new();
        for name in dirs.split('/') {
            let Ok(Some(child)) = checked_dir(&parent, name).await else { break };
            chain.push((parent, name));
            parent = child;
        }
        for (parent, name) in chain.into_iter().rev() {
            if JsFuture::from(parent.remove_entry(name)).await.is_err() { break; }
        }
    }
    Ok(true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryIo { ReadText, ReadRecord, WriteText, WriteRecord, MoveRecord, RemoveText }

#[cfg(test)]
thread_local! {
    static FAIL_RECOVERY_IO: RefCell<Option<([u8; 32], String, RecoveryIo)>> = const { RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static RECORD_READS: RefCell<std::collections::HashMap<[u8; 32], usize>> = RefCell::default();
}

/// How many text records of board `topic` this tab has read from OPFS.
#[cfg(test)]
pub(crate) fn record_reads(topic: &[u8; 32]) -> usize {
    RECORD_READS.with(|n| n.borrow().get(topic).copied().unwrap_or(0))
}

#[cfg(test)]
pub(crate) fn inject_recovery_io(topic: [u8; 32], path: &str, effect: RecoveryIo) {
    FAIL_RECOVERY_IO.with(|fail| assert!(fail.replace(Some((topic, path.into(), effect))).is_none()));
}

fn fail_recovery_io(_topic: &[u8; 32], _path: &str, _effect: RecoveryIo) -> bool {
    #[cfg(test)]
    return FAIL_RECOVERY_IO.with(|fail| {
        let mut fail = fail.borrow_mut();
        fail.as_ref().is_some_and(|(topic, path, effect)| (topic, path.as_str(), *effect) == (_topic, _path, _effect))
            && fail.take().is_some()
    });
    #[cfg(not(test))]
    false
}

/// Is there (still) a file at `path` on board `topic`'s tree?
async fn file_still_there(topic: &[u8; 32], path: &str) -> bool {
    match board_root(topic).await {
        Ok(root) => file_exists_in(&root, path).await,
        Err(_) => false,
    }
}

/// Is there a file at `path` on the active board's tree?
pub async fn path_is_file(path: &str) -> bool {
    match board_root(&active_board()).await {
        Ok(root) => file_exists_in(&root, path).await,
        Err(_) => false,
    }
}

/// Is there a file at `path` on board `topic`'s tree (never creates the board's directory)?
pub(crate) async fn path_is_file_in(topic: &[u8; 32], path: &str) -> bool {
    match board_root_existing(topic).await {
        Some(root) => file_exists_in(&root, path).await,
        None => false,
    }
}

/// Is there a file at `path` under `root`?
pub(crate) async fn file_exists_in(root: &FileSystemDirectoryHandle, path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let Some((file, dirs)) = parts.split_last() else { return false };
    let mut dir = root.clone();
    for d in dirs {
        match subdir(&dir, d, false).await {
            Ok(sub) => dir = sub,
            Err(_) => return false,
        }
    }
    JsFuture::from(dir.get_file_handle(file)).await.is_ok()
}

/// Read an OPFS file at a nested `path` like `tickets/<id>/card.md` under `root`
/// as text, or `None` if it doesn't exist (or isn't UTF-8).
async fn read_path_under(root: &FileSystemDirectoryHandle, path: &str) -> Option<String> {
    String::from_utf8(read_path_bytes_under(root, path).await?).ok()
}

/// Read an OPFS file at a nested `path` under `root` as raw bytes, or `None` if it
/// doesn't exist (or can't be read: see [`read_path_bytes_under_checked`]).
pub(crate) async fn read_path_bytes_under(root: &FileSystemDirectoryHandle, path: &str) -> Option<Vec<u8>> {
    read_path_bytes_under_checked(root, path).await.ok().flatten()
}

/// Read an OPFS file at a nested `path` under `root` as raw bytes: `Ok(None)` only when there is
/// no file there, `Err` when there is one that can't be read ([`read_bytes_checked`]).
async fn read_path_bytes_under_checked(root: &FileSystemDirectoryHandle, path: &str) -> Result<Option<Vec<u8>>, JsValue> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let Some((file, dirs)) = parts.split_last() else { return Ok(None) };
    let mut dir = root.clone();
    for d in dirs {
        dir = match subdir(&dir, d, false).await {
            Ok(sub) => sub,
            Err(error) if no_file_there(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
    }
    read_bytes_checked(&dir, file).await
}

/// Read an OPFS file at a nested `path` like `tickets/<id>/card.md` as text, or
/// `None` if it doesn't exist (or isn't UTF-8). The path-addressed read that the
/// generic file API (`readFile`) exposes to JS.
pub async fn read_path(path: &str) -> Option<String> {
    read_path_under(&board_root(&active_board()).await.ok()?, path).await
}

/// Read an OPFS file at a nested `path` on the active board as raw bytes, or `None`
/// if it doesn't exist — the binary-safe read behind `readFileBytes`.
pub async fn read_path_bytes(path: &str) -> Option<Vec<u8>> {
    read_path_bytes_under(&board_root(&active_board()).await.ok()?, path).await
}

/// Read an OPFS file at a nested `path` on board `topic` as raw bytes, or `None`
/// if the board or file doesn't exist (never creates the board's directory).
pub(crate) async fn read_path_bytes_in(topic: &[u8; 32], path: &str) -> Option<Vec<u8>> {
    read_path_bytes_under(&board_root_existing(topic).await?, path).await
}

/// [`read_path_bytes_in`] that tells absent from unreadable: `Ok(None)` only when the board or
/// the file doesn't exist, `Err` when the file is there but can't be read ([`read_bytes_checked`]).
/// The read behind the file API's `readFile`/`readFileBytes` for non-text paths.
pub(crate) async fn read_path_bytes_in_checked(topic: &[u8; 32], path: &str) -> Result<Option<Vec<u8>>, JsValue> {
    let Some(root) = board_root_existing(topic).await else { return Ok(None) };
    read_path_bytes_under_checked(&root, path).await
}

/// Entry names directly under a nested directory `path` (`""` = root). Empty if
/// the directory doesn't exist. Powers the generic `listDir` JS export.
pub async fn list_path(path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let Ok(mut dir) = board_root(&active_board()).await else { return Vec::new() };
    for d in parts {
        match subdir(&dir, d, false).await {
            Ok(sub) => dir = sub,
            Err(_) => return Vec::new(),
        }
    }
    list(&dir).await
}

/// Entry names directly under a nested directory `path` (`""` = root) on board `topic`.
/// Empty if the board or directory doesn't exist (never creates the board's directory).
pub(crate) async fn list_path_in(topic: &[u8; 32], path: &str) -> Vec<String> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let Some(mut dir) = board_root_existing(topic).await else { return Vec::new() };
    for d in parts {
        match subdir(&dir, d, false).await {
            Ok(sub) => dir = sub,
            Err(_) => return Vec::new(),
        }
    }
    list(&dir).await
}

/// Suffix of the swap file Chrome writes a `createWritable()` stream into (`<name>.crswap`) until
/// `close()` moves it over `<name>` (or `abort()` deletes it).
const BROWSER_SWAP_SUFFIX: &str = ".crswap";

/// Is `name` a browser's swap file for an in-flight write? Never a file of the tree: [`list`]
/// skips it, so no listing, tree walk ([`tree_files`]) or sync ever sees one.
fn is_browser_swap_file(name: &str) -> bool {
    name.ends_with(BROWSER_SWAP_SUFFIX)
}

/// Entry names in a directory, minus browser swap files ([`is_browser_swap_file`]).
pub async fn list(dir: &FileSystemDirectoryHandle) -> Vec<String> {
    let mut names = entry_names(dir).await;
    names.retain(|name| !is_browser_swap_file(name));
    names
}

/// Every entry name in a directory, as OPFS reports it (drives the `keys()` async iterator).
async fn entry_names(dir: &FileSystemDirectoryHandle) -> Vec<String> {
    let mut names = Vec::new();
    let iter = dir.keys();
    while let Ok(promise) = iter.next() {
        let Ok(res) = JsFuture::from(promise).await else { break };
        let done = js_sys::Reflect::get(&res, &"done".into()).ok().and_then(|v| v.as_bool()).unwrap_or(true);
        if done {
            break;
        }
        if let Some(name) = js_sys::Reflect::get(&res, &"value".into()).ok().and_then(|v| v.as_string()) {
            names.push(name);
        }
    }
    names
}

/// Never-synced marker in a board's tree: the board is claimed.
const CLAIMED_MARKER: &str = ".claimed";

/// Record next to board `topic`'s files that it is claimed — so a browser that
/// loses its localStorage (trust log) but keeps OPFS still treats it as claimed.
pub async fn mark_board_claimed(topic: &[u8; 32]) {
    if let Ok(root) = board_root(topic).await {
        let _ = write_text(&root, CLAIMED_MARKER, "claimed\n").await;
    }
}

/// Is board `topic` marked claimed ([`mark_board_claimed`])?
pub async fn board_claimed(topic: &[u8; 32]) -> bool {
    match board_root(topic).await {
        Ok(root) => read_text(&root, CLAIMED_MARKER).await.is_some(),
        Err(_) => false,
    }
}

/// Prime non-text channels after the pair link is installed. The link observes
/// text separately from checked storage under the operation lock.
pub(crate) async fn prime_pair_nontext(topic: [u8; 32]) {
    let Ok(root) = board_root(&topic).await else { return };
    for (path, bytes) in tree_files(root).await {
        if active_board() != topic { break; }
        if !is_text_path(&path) { crate::sync::tree_sync::push(&path, &bytes); }
    }
}

/// What a queued entry does to its file: write these bytes, or delete it.
enum FileOp {
    Write(Vec<u8>),
    Remove,
}

/// What a queued entry does to its durable record: write these bytes, or delete it.
enum RecordOp {
    Write(Vec<u8>),
    Remove,
}

/// One path's not-yet-applied durable state: the merged file write/removal and/or
/// its record write/removal, plus what to run once the file op has landed.
#[derive(Default)]
struct PendingWrite {
    file: Option<FileOp>,
    record: Option<RecordOp>,
    after: Vec<Box<dyn FnOnce()>>,
}

/// Ordinary (non-mesh-text) writes go through one serialized queue, latest-wins
/// per `(board, path)`. Mesh text uses the recovery lane instead. Each entry
/// writes/removes its file BEFORE its record. So a record never lands ahead of the
/// file it describes: a reload mid-write can only see the new file with the old record
/// (restore treats it as a local edit = the merge again: duplication, never loss),
/// never the new record with the old file (restore would author a revert of the
/// merge and broadcast it mesh-wide). Rapid merges to one file can't land out of
/// order either.
#[derive(Default)]
struct WriteQueue {
    pending: std::collections::BTreeMap<([u8; 32], String), PendingWrite>,
    /// The entry being written right now (already popped from `pending`).
    in_flight: Option<([u8; 32], String)>,
    on_settled: std::collections::HashMap<[u8; 32], Settle>,
    draining: bool,
}
struct Settle {
    /// Each path can have both a queued and an in-flight entry.
    remaining: std::collections::BTreeMap<String, u8>,
    after: Box<dyn FnOnce()>,
}

thread_local! {
    static WRITES: RefCell<WriteQueue> = RefCell::new(WriteQueue::default());
}

/// Add to `key`'s pending entry via `f` and make sure the drain runs.
fn enqueue(key: ([u8; 32], String), f: impl FnOnce(&mut PendingWrite, bool)) {
    let spawn = WRITES.with(|q| {
        let mut q = q.borrow_mut();
        let in_flight = q.in_flight.as_ref() == Some(&key);
        f(q.pending.entry(key).or_default(), in_flight);
        !std::mem::replace(&mut q.draining, true)
    });
    if spawn {
        wasm_bindgen_futures::spawn_local(drain_writes());
    }
}

/// Queue a merged file for board `topic` (replacing any not-yet-written bytes for
/// that path); `after` runs once it has landed (change events, UI nudges). Queue
/// its record with [`queue_record`] right after, so the pair is written in order.
pub(crate) fn queue_merged_file(topic: [u8; 32], path: String, bytes: Vec<u8>, after: impl FnOnce() + 'static) {
    if UNDECODABLE.with(|u| u.borrow().contains(&(topic, path.clone()))) {
        // The app wrote an undecodable `.png` there: keep it (the merged state waits in the
        // syncer and lands once a decodable version is written).
        return;
    }
    enqueue((topic, path), |e, _| {
        e.file = Some(FileOp::Write(bytes));
        e.after.push(Box::new(after));
    });
}

/// Install a pair projection under the board operation lock.
pub(crate) async fn install_pair_text(
    lock: &crate::sync::recovery::RecoveryLock,
    topic: [u8; 32],
    change: &riftpipe_core::sync::Change,
    before: &Lookup<String>,
) -> Result<(), JsValue> {
    use riftpipe_core::sync::Change;
    let path = change.path();
    let current = read_text_path_checked(&topic, path).await;
    if &current != before || matches!(current, Lookup::Unreadable(_)) {
        return Err(JsValue::from_str("pair merge has a stale checkout"));
    }
    lock.with_direct_text_write(path, async {
        match change {
            Change::Write { bytes, .. } => {
                let text = std::str::from_utf8(bytes).map_err(|e| JsValue::from_str(&e.to_string()))?;
                write_text_path_checked(&topic, path, text).await
            }
            Change::WalAppend { .. } => {
                Err(JsValue::from_str("unexpected WalAppend in pair text install"))
            }
            Change::Remove { .. } => remove_text_path_checked(&topic, path).await.map(|_| ()),
        }
    })
    .await
}

thread_local! {
    /// `(board, path)`s whose `.png` the app last wrote as undecodable bytes — merges aren't
    /// written over them until a decodable version is written (see `tree_sync::push_image`).
    static UNDECODABLE: std::cell::RefCell<std::collections::HashSet<([u8; 32], String)>> = Default::default();
}

/// Record whether the app's latest write of image `path` on board `topic` was a decodable
/// PNG, warning on the console when it isn't.
pub(crate) fn note_image_decodable(topic: [u8; 32], path: &str, decodable: bool) {
    UNDECODABLE.with(|u| {
        let mut u = u.borrow_mut();
        if decodable {
            u.remove(&(topic, path.to_string()));
        } else if u.insert((topic, path.to_string())) {
            web_sys::console::warn_1(
                &format!(
                    "riftpipe: {path} is not a decodable PNG (≤16384 px a side, ≤16.7 MP, not animated) — \
                     kept here, not synced"
                )
                .into(),
            );
        }
    });
}

/// After a local `.png` write on board `topic`: note whether it decoded, THEN land the merged
/// bytes a stale re-save is answered with (`write_back`) — in that order, so a decodable save
/// following an undecodable one isn't skipped as "over an undecodable file".
pub(crate) fn land_local_image(topic: [u8; 32], path: &str, decodable: bool, write_back: Option<Vec<u8>>) {
    note_image_decodable(topic, path, decodable);
    if let Some(merged) = write_back {
        let p = path.to_string();
        queue_merged_file(topic, p.clone(), merged, move || crate::sync::tree_sync::dispatch_file_changed(&p));
    }
}

/// Queue `rec` for board `topic`: the record of a merged file queued just before
/// it, or of a file restore found on disk.
pub(crate) fn queue_record(topic: [u8; 32], rec: &DurablePath) {
    let bytes = postcard::to_allocvec(rec).unwrap_or_default();
    enqueue((topic, rec.path.clone()), |e, _| e.record = Some(RecordOp::Write(bytes)));
}

/// Queue the removal of a peer-deleted file for board `topic` (replacing any
/// not-yet-written bytes for that path); `after` runs once it is gone. Queue its
/// (tombstone) record with [`queue_record`] right after, as for a merged file.
pub(crate) fn queue_removed_file(topic: [u8; 32], path: String, after: impl FnOnce() + 'static) {
    enqueue((topic, path), |e, _| {
        e.file = Some(FileOp::Remove);
        e.after.push(Box::new(after));
    });
}

/// Queue the deletion of `path`'s durable record on board `topic` (its state is gone:
/// a restore found the record unusable, or the syncer holds nothing for it).
pub(crate) fn queue_record_removal(topic: [u8; 32], path: String) {
    enqueue((topic, path), |e, _| e.record = Some(RecordOp::Remove));
}

/// Queue `rec` (the tombstone) after a LOCAL delete (the app removed the file itself,
/// then pushed): an older queued merged write must not bring the file back, so a
/// merged file still queued or being written for that path is replaced by a removal.
pub(crate) fn queue_local_delete_record(topic: [u8; 32], rec: &DurablePath) {
    let bytes = postcard::to_allocvec(rec).unwrap_or_default();
    enqueue((topic, rec.path.clone()), |e, in_flight| {
        if in_flight || e.file.is_some() {
            e.file = Some(FileOp::Remove);
        }
        e.record = Some(RecordOp::Write(bytes));
    });
}

/// Queue `rec` after a LOCAL write of `written` to its path (the app wrote the
/// file itself, then pushed). If a merged file for that path is still queued or
/// being written, it is older than this write — re-queue `written` so the file
/// ends as what the record describes.
pub(crate) fn queue_local_record(topic: [u8; 32], rec: &DurablePath, written: &[u8]) {
    let bytes = postcard::to_allocvec(rec).unwrap_or_default();
    enqueue((topic, rec.path.clone()), |e, in_flight| {
        if in_flight || e.file.is_some() {
            e.file = Some(FileOp::Write(written.to_vec()));
        }
        e.record = Some(RecordOp::Write(bytes));
    });
}

/// Wait for writes already queued for this topic, not future writes. A newer digest can
/// replace the callback and take a fresh snapshot without accumulating callbacks.
pub(crate) fn after_pending_writes(topic: [u8; 32], after: impl FnOnce() + 'static) {
    let immediate = WRITES.with(|q| {
        let mut q = q.borrow_mut();
        let mut remaining = std::collections::BTreeMap::new();
        for (_, path) in q.pending.keys().chain(q.in_flight.iter()).filter(|(t, _)| *t == topic) {
            *remaining.entry(path.clone()).or_default() += 1;
        }
        if remaining.is_empty() {
            q.on_settled.remove(&topic);
            Some(after)
        } else {
            q.on_settled.insert(topic, Settle { remaining, after: Box::new(after) });
            None
        }
    });
    if let Some(after) = immediate {
        after();
    }
}

/// Drain [`WRITES`] one entry at a time until it's empty: file op, then record op.
async fn drain_writes() {
    loop {
        let next = WRITES.with(|q| {
            let mut q = q.borrow_mut();
            let next = q.pending.pop_first();
            q.in_flight = next.as_ref().map(|(k, _)| k.clone());
            if next.is_none() {
                q.draining = false;
            }
            next
        });
        let Some(((topic, path), w)) = next else { break };
        if addresses_text(&path) {
            // Legacy record maintenance must not touch a mesh intent. Inbound
            // text commits in the pair or mesh receive lane, not this queue.
            let device = crate::sync::tree_sync::load_or_create_device().id();
            let text_path = path.clone();
            let (file_op, record_op, after) = (w.file, w.record, w.after);
            let has_file_op = file_op.is_some();
            let result = with_recovery_lock(topic, move |lock| async move {
                if !valid_text_path(&text_path) {
                    return Err(JsValue::from_str("invalid recovery text path"));
                }
                lock.require_unreserved_text(device, &text_path).await?;
                let apply_ops = async {
                    match file_op {
                        Some(FileOp::Write(bytes)) => write_path_in(&topic, &text_path, &bytes).await?,
                        Some(FileOp::Remove) => { remove_text_path_checked(&topic, &text_path).await?; }
                        None => {}
                    }
                    match record_op {
                        Some(RecordOp::Write(bytes)) => {
                            let record: DurablePath = postcard::from_bytes(&bytes).map_err(|e| JsValue::from_str(&e.to_string()))?;
                            write_record_checked(&topic, &record).await?;
                        }
                        Some(RecordOp::Remove) => {
                            let root = board_root(&topic).await?;
                            if let Ok(dir) = subdir(&root, SYNC_DIR, false).await {
                                record_write_starts(&topic, &text_path).await?;
                                let removed = JsFuture::from(dir.remove_entry(&format!("{}.rec", riftpipe_core::sync::record_name(&text_path)))).await;
                                record_write_ends(&topic, &text_path, None).await;
                                removed?;
                            }
                        }
                        None => {}
                    }
                    Ok::<_, JsValue>(())
                };
                if has_file_op {
                    lock.with_direct_text_write(&text_path, apply_ops).await?;
                } else {
                    apply_ops.await?;
                }
                Ok(after)
            }).await;
            match result {
                Ok(after) => for f in after { f(); },
                Err(e) => web_sys::console::warn_1(&e),
            }
            settle_queued_write(topic, &path);
            continue;
        }
        let mut record = w.record;
        match &w.file {
            Some(FileOp::Write(bytes)) => {
                if write_path_in(&topic, &path, bytes).await.is_err() {
                    web_sys::console::warn_1(&format!("[opfs] could not write {path}; keeping its record").into());
                    record = None;
                }
            }
            Some(FileOp::Remove)
                if !matches!(remove_path_in(&topic, &path).await, Ok(true))
                    && file_still_there(&topic, &path).await =>
            {
                // The file couldn't be removed: keep its live record (a `Deleted` record next
                // to a present file would restore as a re-creation, overruling the delete for
                // every peer). A restart re-learns the delete from peers.
                web_sys::console::warn_1(&format!("[opfs] could not delete {path}; keeping its record").into());
                record = None;
            }
            Some(FileOp::Remove) => {}
            None => {}
        }
        for f in w.after {
            f();
        }
        let name = format!("{}.rec", riftpipe_core::sync::record_name(&path));
        match &record {
            Some(RecordOp::Write(rec)) => {
                if let Ok(root) = board_root(&topic).await {
                    if let Ok(dir) = subdir(&root, SYNC_DIR, true).await {
                        let _ = write_bytes(&dir, &name, rec).await;
                    }
                }
            }
            Some(RecordOp::Remove) => {
                if let Ok(root) = board_root(&topic).await {
                    if let Ok(dir) = subdir(&root, SYNC_DIR, false).await {
                        let _ = JsFuture::from(dir.remove_entry(&name)).await;
                    }
                }
            }
            None => {}
        }
        settle_queued_write(topic, &path);
    }
}

fn settle_queued_write(topic: [u8; 32], path: &str) {
    let settled = WRITES.with(|q| {
        let mut q = q.borrow_mut();
        q.in_flight = None;
        let settle = q.on_settled.get_mut(&topic)?;
        if let Some(count) = settle.remaining.get_mut(path) {
            *count -= 1;
            if *count == 0 {
                settle.remaining.remove(path);
            }
        }
        settle.remaining.is_empty().then(|| q.on_settled.remove(&topic).unwrap().after)
    });
    if let Some(after) = settled {
        after();
    }
}

/// Whether a merged write (or removal) of `path` on board `topic` is queued or being written.
pub(crate) fn write_queued(topic: [u8; 32], path: &str) -> bool {
    WRITES.with(|q| {
        let q = q.borrow();
        let key = (topic, path.to_string());
        q.in_flight.as_ref() == Some(&key) || q.pending.contains_key(&key)
    })
}

/// Wait until no write for board `topic` (only for `path`, if given) is queued or
/// in flight — so a restore (e.g. a fast in-tab switch back to this board) reads
/// settled file/record pairs, and a local write lands after any older merge.
/// Bounded: a wedged OPFS write can't hang the caller forever.
pub(crate) async fn writes_settled(topic: [u8; 32], path: Option<&str>) {
    let hit = |k: &([u8; 32], String)| k.0 == topic && path.is_none_or(|p| k.1 == p);
    for _ in 0..1_000 {
        let busy = WRITES.with(|q| {
            let q = q.borrow();
            q.in_flight.as_ref().is_some_and(hit) || q.pending.keys().any(hit)
        });
        if !busy {
            return;
        }
        gloo_timers::future::TimeoutFuture::new(10).await;
    }
}

thread_local! {
    /// Boards whose `.wal` files someone is reading-then-rewriting (see [`wal_lock`]).
    static WAL_LOCKS: RefCell<std::collections::HashSet<[u8; 32]>> = RefCell::new(Default::default());
}

/// Held while a task reads a board's `.wal` file(s) and rewrites them (until the write has
/// landed): an offline `walAppend`, a restore, the re-observe when a sync goes live, a merge
/// landing, a `writeFile`. Without it a raw line appended between one task's read and its
/// rewrite is erased, or framed twice. Released on drop. One tab only (not across tabs).
pub(crate) struct WalLock([u8; 32]);

impl Drop for WalLock {
    fn drop(&mut self) {
        WAL_LOCKS.with(|l| l.borrow_mut().remove(&self.0));
    }
}

/// Take board `topic`'s `.wal` lock, waiting while another task holds it.
pub(crate) async fn wal_lock(topic: [u8; 32]) -> WalLock {
    loop {
        if WAL_LOCKS.with(|l| l.borrow_mut().insert(topic)) {
            return WalLock(topic);
        }
        gloo_timers::future::TimeoutFuture::new(5).await;
    }
}

/// Board `topic`'s `.wal` files as `(path, text)`.
pub(crate) async fn wal_files(topic: [u8; 32]) -> Vec<(String, String)> {
    let Ok(root) = board_root(&topic).await else { return Vec::new() };
    tree_files(root)
        .await
        .into_iter()
        .filter(|(p, _)| is_wal_path(p))
        .map(|(p, bytes)| (p, String::from_utf8_lossy(&bytes).into_owned()))
        .collect()
}

/// `path`'s text on board `topic`'s tree (`None` if absent).
pub(crate) async fn read_path_in(topic: &[u8; 32], path: &str) -> Option<String> {
    read_path_under(&board_root(topic).await.ok()?, path).await
}

/// Wait for every queued write to land — tests only (production code never waits
/// on the write queue except [`restore_syncer`]'s per-board settle).
#[cfg(test)]
pub(crate) async fn flush_records() {
    for _ in 0..500 {
        let idle = WRITES.with(|q| {
            let q = q.borrow();
            !q.draining && q.pending.is_empty()
        });
        if idle {
            return;
        }
        gloo_timers::future::TimeoutFuture::new(10).await;
    }
}

/// Rebuild board `topic`'s Syncer from its durable records + OPFS files, BEFORE the
/// mesh starts: unchanged files resume their exact history (same CRDT origin, same LWW
/// version); files changed while closed become local edits on top; files without a
/// usable record are primed as new (ordinary initial priming); files deleted
/// while closed become tombstones (the NeighborUp catch-up ships their `Delete`);
/// tombstone records stay deleted, and one whose file is back is a re-creation;
/// unusable records are dropped. `.wal` files carry their own state (no record): their
/// frames are re-read and raw lines are framed (the file rewritten when that changes it).
/// Nothing is broadcast — the NeighborUp catch-up ships the whole state.
pub async fn restore_syncer(topic: [u8; 32], agent: String) -> Syncer {
    restore_syncer_with_rebirths(topic, agent, &SessionRebirths::default()).await
}

pub(crate) async fn restore_syncer_with_rebirths(
    topic: [u8; 32], agent: String, rebirths: &SessionRebirths,
) -> Syncer {
    let mut syncer = Syncer::new(agent);
    // Held until the `.wal` rewrites below have landed: an offline append racing them would
    // otherwise be erased (or framed twice).
    let _wal = wal_lock(topic).await;
    writes_settled(topic, None).await;
    let Ok(root) = board_root(&topic).await else { return syncer };
    let mut recs: std::collections::HashMap<String, DurablePath> = std::collections::HashMap::new();
    let records = subdir(&root, SYNC_DIR, false).await.ok();
    if let Some(dir) = &records {
        for name in list(dir).await {
            if !name.ends_with(".rec") {
                continue;
            }
            let Some(bytes) = read_bytes(dir, &name).await else { continue };
            if let Ok(rec) = postcard::from_bytes::<DurablePath>(&bytes) {
                recs.insert(rec.path.clone(), rec);
            }
        }
    }
    let now = js_sys::Date::now() as u64;
    let mut text_paths = BTreeSet::new();
    for (path, bytes) in tree_files(root.clone()).await {
        if is_text_path(&path) {
            text_paths.insert(path);
            continue;
        }
        if is_wal_path(&path) {
            if recs.remove(&path).is_some() {
                queue_record_removal(topic, path.clone());
            }
            let obs = syncer.wal_observe(&path, &String::from_utf8_lossy(&bytes));
            if obs.rewrite {
                queue_merged_file(topic, path, obs.text.into_bytes(), || {});
            }
            continue;
        }
        match recs.remove(&path).map(|rec| syncer.restore(rec, Some(&bytes), now)) {
            Some(Restored::Clean) => {}
            Some(Restored::Changed(_)) | Some(Restored::Deleted(_)) => {
                if let Some(r) = syncer.durable(&path) {
                    queue_record(topic, &r);
                }
            }
            Some(Restored::Unusable) | None => {
                if riftpipe_core::sync::is_image_path(&path) {
                    let _ = syncer.local_image(&path, &bytes);
                } else {
                    let _ = syncer.local_lww(&path, bytes, now);
                }
                if let Some(r) = syncer.durable(&path) {
                    queue_record(topic, &r);
                }
            }
        }
    }
    // Records whose file is gone: deleted while closed (now a tombstone, re-saved), or
    // already a tombstone (stays deleted, as the native `TreePeer::seed` does).
    let mut rest: Vec<(String, DurablePath)> = recs.into_iter().collect();
    rest.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, rec) in rest {
        if is_text_path(&path) {
            text_paths.insert(path);
            continue;
        }
        if is_wal_path(&path) {
            queue_record_removal(topic, path);
            continue;
        }
        if file_exists_in(&root, &path).await {
            continue; // on disk but unreadable: not a delete — keep the record
        }
        match syncer.restore(rec, None, now) {
            Restored::Deleted(_) | Restored::Changed(_) => {
                if let Some(r) = syncer.durable(&path) {
                    queue_record(topic, &r);
                }
            }
            Restored::Clean => {} // a tombstone record: stays deleted
            Restored::Unusable => queue_record_removal(topic, path),
        }
    }
    writes_settled(topic, None).await;
    let device = crate::sync::tree_sync::load_or_create_device().id();
    let pending = with_recovery_lock(topic, move |lock| async move {
        let state = lock.load_or_new(device).await?;
        clear_recovery_record_temps(&topic).await?;
        Ok(state.text_intents().keys().cloned().collect::<BTreeSet<_>>())
    }).await;
    match pending {
        Ok(paths) => {
            text_paths.retain(|path| !paths.contains(path));
            for path in paths.into_iter().chain(text_paths) {
                restore_text_path(topic, &mut syncer, path, rebirths).await;
            }
        }
        Err(e) => web_sys::console::warn_1(&e),
    }
    syncer
}

pub(crate) async fn restore_text_path(
    topic: [u8; 32], syncer: &mut Syncer, path: String, rebirths: &SessionRebirths,
) {
    let device = crate::sync::tree_sync::load_or_create_device().id();
    let writer = syncer.agent().to_owned();
    let rebirths = rebirths.clone();
    let outcome = with_recovery_lock(topic, move |lock| async move {
        Ok(lock.resume_text_locked(device, &writer, &path, TextInput::Scan, false, &rebirths).await)
    }).await;
    match outcome {
        Ok(TextOutcome::Committed { record, .. } | TextOutcome::NoChange { record: Some(record), .. }) => {
            if let Err(e) = syncer.import_committed_text(&record) {
                web_sys::console::warn_1(&JsValue::from_str(e));
            }
        }
        Ok(TextOutcome::AwaitingCompensator) => crate::sync::recovery::wake_siblings(topic),
        Ok(TextOutcome::Blocked(e)) => web_sys::console::warn_1(&e.into()),
        Ok(TextOutcome::NoChange { record: None, .. }) => {}
        Err(e) => web_sys::console::warn_1(&e),
    }
}

/// Find live text paths without opening (or importing) their bytes. Known
/// tombstones and journal paths come from the caller's cache and ledger.
pub(crate) async fn recovery_text_paths(topic: [u8; 32]) -> Result<BTreeSet<String>, JsValue> {
    let t = crate::perf::start();
    let paths = recovery_text_paths_unmeasured(topic).await;
    crate::perf::measure("opfs:recovery-text-paths", t);
    paths
}

async fn recovery_text_paths_unmeasured(topic: [u8; 32]) -> Result<BTreeSet<String>, JsValue> {
    let mut paths = BTreeSet::new();
    let mut stack = vec![(board_root(&topic).await?, String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for name in list(&dir).await {
            if name.starts_with('.') { continue; }
            let path = format!("{prefix}{name}");
            if let Ok(sub) = subdir(&dir, &name, false).await {
                stack.push((sub, format!("{path}/")));
            } else if valid_text_path(&path) {
                paths.insert(path);
            }
        }
    }
    Ok(paths)
}

/// Every syncable file under `root` as `(path, bytes)`. Iterative DFS (a name is
/// a file if it reads as one, else a subdirectory to descend into).
/// Dot-prefixed entries are machine-local (`.site`, editor droppings) and must
/// never cross the wire — the native tree driver's `hidden()` rule. An in-flight write's
/// browser swap file is skipped by [`list`] already.
pub async fn tree_files(root: FileSystemDirectoryHandle) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![(root, String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for name in list(&dir).await {
            if name.starts_with('.') {
                continue;
            }
            let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            if let Some(bytes) = read_bytes(&dir, &name).await {
                out.push((path, bytes));
            } else if let Ok(sub) = subdir(&dir, &name, false).await {
                stack.push((sub, path));
            }
        }
    }
    out
}

/// Root-level file extensions that belong to a pre-scoping synced tree. Other
/// root files — e.g. `RiftDoc::persist(name)` documents, which live at the OPFS
/// root by design — are never part of a board and stay where they are.
const LEGACY_ROOT_FILE_EXTS: &[&str] = &["md", "markdown", "txt", "toml", "json", "jsonl", "yaml", "yml", "csv"];

/// The OPFS root's entries that made up the pre-scoping synced tree: its
/// (non-dot) directories, and root files with a known tree extension.
async fn legacy_root_entries(root: &FileSystemDirectoryHandle) -> Vec<String> {
    let mut names = Vec::new();
    for name in list(root).await {
        if name.starts_with('.') {
            continue;
        }
        let tree_file = name.rsplit_once('.').is_some_and(|(_, ext)| LEGACY_ROOT_FILE_EXTS.contains(&ext));
        if tree_file || subdir(root, &name, false).await.is_ok() {
            names.push(name);
        }
    }
    names
}

/// One-time upgrade from the pre-scoping layout, where the synced tree sat at
/// the OPFS root: move it ([`legacy_root_entries`]) into board `into`'s tree,
/// overwriting (the root copy is the real data; a seed may have been written
/// before this ran). Returns whether anything moved.
pub async fn adopt_legacy_root(into: &[u8; 32]) -> bool {
    let (Ok(root), Ok(dest)) = (opfs_root().await, board_root(into).await) else { return false };
    let names = legacy_root_entries(&root).await;
    move_entries(&root, names, &dest, Some(*into)).await
}

/// Where a pre-scoping root tree goes when it can't safely be adopted by a
/// board: dot-prefixed, so it is never synced, primed, adopted or wiped.
pub const LEGACY_QUARANTINE_DIR: &str = ".legacy-root";

/// Does the OPFS root still hold a pre-scoping synced tree?
pub async fn has_legacy_root() -> bool {
    match opfs_root().await {
        Ok(root) => !legacy_root_entries(&root).await.is_empty(),
        Err(_) => false,
    }
}

/// Move the pre-scoping root tree into [`LEGACY_QUARANTINE_DIR`], kept as is
/// (same paths) and out of every board. Returns whether anything moved.
pub async fn quarantine_legacy_root() -> bool {
    let Ok(root) = opfs_root().await else { return false };
    let Ok(dest) = subdir(&root, LEGACY_QUARANTINE_DIR, true).await else { return false };
    let names = legacy_root_entries(&root).await;
    move_entries(&root, names, &dest, None).await
}

/// Every file kept in [`LEGACY_QUARANTINE_DIR`], as sorted `/`-separated paths
/// (text files — the only kind a quarantine move carries). Empty if none.
pub async fn quarantine_files() -> Vec<String> {
    let Ok(root) = opfs_root().await else { return Vec::new() };
    let Ok(q) = subdir(&root, LEGACY_QUARANTINE_DIR, false).await else { return Vec::new() };
    let mut paths: Vec<String> = tree_files(q).await.into_iter().map(|(p, _)| p).collect();
    paths.sort();
    paths
}

/// Move quarantined `path` into board `topic`'s tree (same path) and return
/// its text — or `None`, moving nothing, if `path` has a dot-prefixed part, is
/// not a quarantined text file, the board already has a file there (board
/// content is never overwritten), or the page no longer addresses `topic` (it
/// switched boards since the caller captured it). Dirs the move empties inside
/// the quarantine are pruned; the quarantine dir itself stays. Storage only:
/// the caller ([`crate::storage::file::restore_quarantine`]) pushes the file to peers.
pub async fn restore_quarantined(topic: &[u8; 32], path: &str) -> Result<Option<String>, JsValue> {
    if path.split('/').any(|p| p.starts_with('.')) {
        return Ok(None);
    }
    let Ok(q) = subdir(&opfs_root().await?, LEGACY_QUARANTINE_DIR, false).await else { return Ok(None) };
    let Some(text) = read_path_under(&q, path).await else { return Ok(None) };
    writes_settled(*topic, Some(path)).await;
    if addresses_text(path) {
        let (topic, path) = (*topic, path.to_owned());
        let device = crate::sync::tree_sync::load_or_create_device().id();
        return with_recovery_lock(topic, move |lock| async move {
            if active_board() != topic { return Ok(None); }
            lock.require_unreserved_text(device, &path).await?;
            match read_text_path_checked(&topic, &path).await {
                Lookup::Missing => {}
                Lookup::Found(_) => return Ok(None),
                Lookup::Unreadable(e) => return Err(e.into()),
            }
            if active_board() != topic { return Ok(None); }
            lock.with_direct_text_write(&path, async {
                write_text_path_checked(&topic, &path, &text).await?;
                remove_path_under(&q, &path).await?;
                Ok::<_, JsValue>(())
            })
            .await?;
            Ok(Some(text))
        }).await;
    }
    if active_board() != *topic || file_still_there(topic, path).await {
        return Ok(None);
    }
    write_path_in(topic, path, text.as_bytes()).await?;
    remove_path_under(&q, path).await?;
    Ok(Some(text))
}

/// Move the entries `names` of `src` (files and whole directories) to the same
/// paths under `dest`, never losing data: each text file is removed only after
/// its copy was written; dot-prefixed and non-UTF-8 files are left where they
/// are; a directory is then removed only if it ended up empty (non-recursive —
/// a failure just leaves it). Returns whether any file moved.
async fn move_entries(src: &FileSystemDirectoryHandle, names: Vec<String>, dest: &FileSystemDirectoryHandle, board: Option<[u8; 32]>) -> bool {
    let mut moved = false;
    // (parent, name) of every directory visited, parents before children.
    let mut dirs: Vec<(FileSystemDirectoryHandle, String)> = Vec::new();
    let mut stack: Vec<(FileSystemDirectoryHandle, String, Vec<String>)> = vec![(src.clone(), String::new(), names)];
    while let Some((dir, prefix, entries)) = stack.pop() {
        for name in entries {
            if name.starts_with('.') {
                continue;
            }
            let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
            if let Some(text) = read_text(&dir, &name).await {
                let result = if let (Some(topic), true) = (board, addresses_text(&path)) {
                    let device = crate::sync::tree_sync::load_or_create_device().id();
                    with_recovery_lock(topic, move |lock| async move {
                        lock.require_unreserved_text(device, &path).await?;
                        lock.with_direct_text_write(&path, write_text_path_checked(&topic, &path, &text))
                            .await
                    }).await
                } else {
                    write_path_under(dest, &path, text.as_bytes()).await
                };
                if result.is_ok() && JsFuture::from(dir.remove_entry(&name)).await.is_ok()
                {
                    moved = true;
                }
            } else if let Ok(sub) = subdir(&dir, &name, false).await {
                let children = list(&sub).await;
                dirs.push((dir.clone(), name));
                stack.push((sub, path, children));
            }
        }
    }
    // Deepest first; a non-empty directory (kept files) fails to remove: fine.
    for (parent, name) in dirs.into_iter().rev() {
        let _ = JsFuture::from(parent.remove_entry(&name)).await;
    }
    moved
}

/// Write `bytes` to OPFS file `name` at the root (created if absent).
pub async fn opfs_write(name: &str, bytes: &[u8]) -> Result<(), JsValue> {
    write_bytes(&opfs_root().await?, name, bytes).await
}

/// Read OPFS file `name` at the root, or `None` if it doesn't exist.
pub async fn opfs_read(name: &str) -> Result<Option<Vec<u8>>, JsValue> {
    let dir = opfs_root().await?;
    let handle = match JsFuture::from(dir.get_file_handle(name)).await {
        Ok(h) => h.unchecked_into::<FileSystemFileHandle>(),
        Err(_) => return Ok(None), // not found
    };
    let file = JsFuture::from(handle.get_file())
        .await?
        .unchecked_into::<File>();
    let buf = JsFuture::from(file.array_buffer()).await?;
    Ok(Some(js_sys::Uint8Array::new(&buf).to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::*;

    /// Each board's tree is its own: files written on (claimed) board A are not
    /// readable, listable, or primed on board B — and a merge that lands for A
    /// while B is active still goes to A.
    #[wasm_bindgen_test]
    async fn board_trees_are_isolated() {
        let (a, b) = (riftpipe_core::security::crypto::generate_secret(), riftpipe_core::security::crypto::generate_secret());
        set_active_board(a);
        write_path("tickets/x/card.md", b"board A only").await.unwrap();
        assert_eq!(read_path("tickets/x/card.md").await.as_deref(), Some("board A only"));

        set_active_board(b);
        assert!(read_path("tickets/x/card.md").await.is_none(), "B can't read A's file");
        assert!(list_path("").await.is_empty(), "B's tree starts empty");
        write_path_in(&a, "late.md", b"merged for A").await.unwrap();
        assert!(tree_files(board_root(&b).await.unwrap()).await.is_empty(), "priming B pushes none of A's files");

        let mut on_a: Vec<String> = tree_files(board_root(&a).await.unwrap()).await.into_iter().map(|(p, _)| p).collect();
        on_a.sort();
        assert_eq!(on_a, vec!["late.md".to_string(), "tickets/x/card.md".to_string()]);
    }

    /// A `.png` the app wrote as undecodable bytes is never overwritten by a merged image; a
    /// decodable write re-arms merges.
    #[wasm_bindgen_test]
    async fn merges_never_overwrite_an_undecodable_image_write() {
        let board = riftpipe_core::security::crypto::generate_secret();
        set_active_board(board);
        write_path_in(&board, "att/pic.png", b"GIF89a").await.unwrap();
        note_image_decodable(board, "att/pic.png", false);
        queue_merged_file(board, "att/pic.png".into(), b"merged".to_vec(), || {});
        writes_settled(board, Some("att/pic.png")).await;
        assert_eq!(read_path_bytes("att/pic.png").await.as_deref(), Some(&b"GIF89a"[..]), "kept");
        note_image_decodable(board, "att/pic.png", true);
        queue_merged_file(board, "att/pic.png".into(), b"merged".to_vec(), || {});
        writes_settled(board, Some("att/pic.png")).await;
        assert_eq!(read_path_bytes("att/pic.png").await.as_deref(), Some(&b"merged"[..]));
        assert!(path_is_file("att/pic.png").await && !path_is_file("att").await);
    }

    /// A stale-but-decodable re-save right after an undecodable write still gets its merged
    /// bytes written back (decodability is noted first).
    #[wasm_bindgen_test]
    async fn write_back_after_an_undecodable_write_lands() {
        let board = riftpipe_core::security::crypto::generate_secret();
        set_active_board(board);
        write_path_in(&board, "att/pic.png", b"GIF89a").await.unwrap();
        note_image_decodable(board, "att/pic.png", false);
        land_local_image(board, "att/pic.png", true, Some(b"merged".to_vec()));
        writes_settled(board, Some("att/pic.png")).await;
        assert_eq!(read_path_bytes("att/pic.png").await.as_deref(), Some(&b"merged"[..]));
    }

    /// A checked read is `Ok(None)` only where there is no file: an absent name, a directory, a
    /// path through a file, an absent board.
    #[wasm_bindgen_test]
    async fn checked_reads_tell_absent_from_a_file() {
        let board = riftpipe_core::security::crypto::generate_secret();
        write_path_in(&board, "t/x/row.toml", b"a = 1\n").await.unwrap();
        assert_eq!(read_path_bytes_in_checked(&board, "t/x/row.toml").await.unwrap().as_deref(), Some(&b"a = 1\n"[..]));
        for absent in ["t/x/nope.toml", "t/x", "t/x/row.toml/deeper", "nope/row.toml"] {
            assert_eq!(read_path_bytes_in_checked(&board, absent).await.unwrap(), None, "{absent}");
        }
        let other = riftpipe_core::security::crypto::generate_secret();
        assert_eq!(read_path_bytes_in_checked(&other, "t/x/row.toml").await.unwrap(), None, "no such board");
    }

    /// A file being rewritten is never read as absent (tk_f18c1d98): a read while a write of it
    /// is in flight gets the old or the new bytes, even when the write closes mid-read and so
    /// makes the read's `File` snapshot unreadable.
    #[wasm_bindgen_test]
    async fn reads_while_a_write_is_in_flight_never_take_the_file_for_absent() {
        let board = riftpipe_core::security::crypto::generate_secret();
        let row = |i: u32| format!("assignee = \"n{i}\"\ncolumn = \"Todo\"\n").into_bytes();
        write_path_in(&board, "t/x/row.toml", &row(0)).await.unwrap();
        let dir = subdir(&subdir(&board_root(&board).await.unwrap(), "t", false).await.unwrap(), "x", false).await.unwrap();

        let handle: FileSystemFileHandle = JsFuture::from(dir.get_file_handle("row.toml")).await.unwrap().unchecked_into();
        let stale: File = JsFuture::from(handle.get_file()).await.unwrap().unchecked_into();
        write_bytes(&dir, "row.toml", &row(1)).await.unwrap();
        // Chrome: NotReadableError, or NotFoundError while the write's swap file is moved into place.
        let error = JsFuture::from(stale.array_buffer()).await.expect_err("precondition: a write's close makes an older File snapshot unreadable");
        let name = error.dyn_ref::<web_sys::DomException>().map(|e| e.name());
        assert!(matches!(name.as_deref(), Some("NotReadableError" | "NotFoundError")), "{name:?}");

        let mut reads = 0;
        for i in 2..=40 {
            let landed = std::rc::Rc::new(Cell::new(false));
            wasm_bindgen_futures::spawn_local({
                let (landed, dir, bytes) = (landed.clone(), dir.clone(), row(i));
                async move {
                    write_bytes(&dir, "row.toml", &bytes).await.unwrap();
                    landed.set(true);
                }
            });
            while !landed.get() {
                let got = read_bytes_checked(&dir, "row.toml").await.expect("a file being written is readable");
                assert!(got == Some(row(i - 1)) || got == Some(row(i)), "write {i}: got {:?}", got.map(String::from_utf8));
                reads += 1;
            }
        }
        assert!(reads >= 39);
    }

    /// Binary content round-trips byte-exactly through OPFS writes, path reads and the
    /// syncable-tree walk (no lossy UTF-8 conversion anywhere).
    #[wasm_bindgen_test]
    async fn binary_file_round_trips_through_opfs() {
        let board = riftpipe_core::security::crypto::generate_secret();
        set_active_board(board);
        let bytes = vec![0x89, b'P', 0xff, 0x00, 0xfe];
        write_path_in(&board, "att/blob.png", &bytes).await.unwrap();
        assert_eq!(read_path_bytes("att/blob.png").await, Some(bytes.clone()));
        assert!(read_path("att/blob.png").await.is_none(), "not UTF-8: the text read yields nothing");
        let files = tree_files(board_root(&board).await.unwrap()).await;
        assert_eq!(files, vec![("att/blob.png".to_string(), bytes)]);
    }

    /// Chrome writes a `createWritable()` stream into `<name>.crswap` until it closes: neither
    /// that in-flight swap file nor a stray `*.crswap` is ever listed or walked for sync, and
    /// aborting the stream removes its swap file.
    #[wasm_bindgen_test]
    async fn browser_swap_files_are_never_listed_or_synced() {
        let board = riftpipe_core::security::crypto::generate_secret();
        set_active_board(board);
        write_path("att/pic.png", b"png").await.unwrap();
        let att = subdir(&board_root(&board).await.unwrap(), "att", false).await.unwrap();
        assert_eq!(entry_names(&att).await, vec!["pic.png".to_string()], "a finished write leaves no swap file");
        write_bytes(&att, "old.png.crswap", b"stray").await.unwrap();

        let handle: FileSystemFileHandle = JsFuture::from(att.get_file_handle("pic.png")).await.unwrap().unchecked_into();
        let w: FileSystemWritableFileStream = JsFuture::from(handle.create_writable()).await.unwrap().unchecked_into();
        JsFuture::from(w.write_with_u8_array(b"newer").unwrap()).await.unwrap();
        assert!(
            entry_names(&att).await.contains(&"pic.png.crswap".to_string()),
            "precondition: Chrome holds the in-flight write in pic.png.crswap"
        );
        assert_eq!(list_path("att").await, vec!["pic.png".to_string()]);
        assert_eq!(list_path_in(&board, "att").await, vec!["pic.png".to_string()]);
        let walked: Vec<String> = tree_files(board_root(&board).await.unwrap()).await.into_iter().map(|(p, _)| p).collect();
        assert_eq!(walked, vec!["att/pic.png".to_string()], "no swap file is synced");

        JsFuture::from(w.abort()).await.unwrap();
        assert!(!entry_names(&att).await.contains(&"pic.png.crswap".to_string()), "an aborted write leaves no swap file");
        assert_eq!(read_path_bytes("att/pic.png").await.as_deref(), Some(&b"png"[..]), "and keeps the file as it was");
    }

    /// The claimed marker is per board and never part of the synced tree.
    #[wasm_bindgen_test]
    async fn claimed_marker_is_per_board_and_unsynced() {
        let (a, b) = (riftpipe_core::security::crypto::generate_secret(), riftpipe_core::security::crypto::generate_secret());
        assert!(!board_claimed(&a).await);
        mark_board_claimed(&a).await;
        assert!(board_claimed(&a).await && !board_claimed(&b).await);
        assert!(tree_files(board_root(&a).await.unwrap()).await.is_empty(), "the marker is never primed");
    }

    /// Moving the legacy root never loses data: a file is removed only after its
    /// copy is written, and files the move can't carry (dot-prefixed, non-UTF-8)
    /// stay put along with their directory.
    #[wasm_bindgen_test]
    async fn legacy_move_keeps_what_it_cannot_carry() {
        let c = riftpipe_core::security::crypto::generate_secret();
        let root = opfs_root().await.unwrap();
        let dir = subdir(&root, "legacykeep", true).await.unwrap();
        write_text(&dir, "card.md", "text card").await.unwrap();
        write_text(&dir, ".local", "machine-local").await.unwrap();
        write_bytes(&dir, "blob.bin", &[0xff, 0xfe, 0x00, 0x80]).await.unwrap();
        assert!(adopt_legacy_root(&c).await);

        set_active_board(c);
        assert_eq!(read_path("legacykeep/card.md").await.as_deref(), Some("text card"));
        let kept = subdir(&root, "legacykeep", false).await.expect("the directory stays: it isn't empty");
        let mut left = list(&kept).await;
        left.sort();
        assert_eq!(left, vec![".local".to_string(), "blob.bin".to_string()], "only the moved file left");
        let opts = web_sys::FileSystemRemoveOptions::new();
        opts.set_recursive(true);
        let _ = JsFuture::from(root.remove_entry_with_options("legacykeep", &opts)).await;
    }

    /// `RiftDoc::persist` documents live at the OPFS root by design: never
    /// adopted into a board, even when their bytes happen to be valid UTF-8.
    #[wasm_bindgen_test]
    async fn legacy_adoption_skips_riftdoc_root_files() {
        let c = riftpipe_core::security::crypto::generate_secret();
        opfs_write("riftdoc-notes", b"utf8 crdt bytes").await.unwrap();
        opfs_write("legacy-board.md", b"# board").await.unwrap();
        adopt_legacy_root(&c).await;
        assert_eq!(opfs_read("riftdoc-notes").await.unwrap().as_deref(), Some(&b"utf8 crdt bytes"[..]), "RiftDoc file stays");
        set_active_board(c);
        assert!(read_path("riftdoc-notes").await.is_none(), "not adopted");
        assert_eq!(read_path("legacy-board.md").await.as_deref(), Some("# board"), "a tree file is adopted");
    }

    /// A quarantined legacy root keeps its files, out of every board: never in a
    /// board tree, and never adopted afterwards.
    #[wasm_bindgen_test]
    async fn quarantined_legacy_root_stays_out_of_boards() {
        let c = riftpipe_core::security::crypto::generate_secret();
        let root = opfs_root().await.unwrap();
        write_text(&subdir(&root, "claimedtickets", true).await.unwrap(), "card.md", "secret card").await.unwrap();
        assert!(has_legacy_root().await);
        assert!(quarantine_legacy_root().await);
        assert!(!has_legacy_root().await, "nothing left to adopt");
        let q = subdir(&subdir(&root, LEGACY_QUARANTINE_DIR, false).await.unwrap(), "claimedtickets", false).await.unwrap();
        assert_eq!(read_text(&q, "card.md").await.as_deref(), Some("secret card"), "kept, same path");
        assert!(!adopt_legacy_root(&c).await, "a later adoption finds nothing");
        assert!(tree_files(board_root(&c).await.unwrap()).await.is_empty());
    }

    /// `quarantine_files` lists every quarantined path; `restore_quarantined` moves one
    /// into the active board (never overwriting), refuses dot-paths/escapes/absent paths,
    /// and prunes directories the move empties inside the quarantine.
    #[wasm_bindgen_test]
    async fn quarantined_files_list_and_restore() {
        let c = riftpipe_core::security::crypto::generate_secret();
        set_active_board(c);
        let q = subdir(&opfs_root().await.unwrap(), LEGACY_QUARANTINE_DIR, true).await.unwrap();
        write_path_under(&q, "qtickets/tk_r/card.md", b"# Restored").await.unwrap();
        write_path_under(&q, "qtickets/tk_r/meta.toml", b"column = \"Todo\"\n").await.unwrap();
        write_path_under(&q, "qboard.md", b"# old board").await.unwrap();
        write_path_in(&c, "qboard.md", b"# current board").await.unwrap();

        let listed = quarantine_files().await;
        assert!(listed.contains(&"qtickets/tk_r/card.md".to_string()));
        assert!(listed.contains(&"qtickets/tk_r/meta.toml".to_string()));
        assert!(listed.contains(&"qboard.md".to_string()));

        assert_eq!(restore_quarantined(&c, "qtickets/tk_r/card.md").await.unwrap(), Some("# Restored".to_string()));
        assert_eq!(read_path("qtickets/tk_r/card.md").await.as_deref(), Some("# Restored"));
        assert!(!quarantine_files().await.contains(&"qtickets/tk_r/card.md".to_string()));

        assert_eq!(restore_quarantined(&c, "qboard.md").await.unwrap(), None, "the board already has a file there");
        assert_eq!(read_path("qboard.md").await.as_deref(), Some("# current board"), "never overwritten");
        assert!(quarantine_files().await.contains(&"qboard.md".to_string()), "still quarantined");

        assert_eq!(restore_quarantined(&c, ".riftpipe-sync/x.rec").await.unwrap(), None, "dot-path");
        assert_eq!(restore_quarantined(&c, "../x").await.unwrap(), None, "escaping path");
        assert_eq!(restore_quarantined(&c, "missing.md").await.unwrap(), None, "not quarantined");

        assert_eq!(restore_quarantined(&c, "qtickets/tk_r/meta.toml").await.unwrap(), Some("column = \"Todo\"\n".to_string()));
        assert!(subdir(&q, "qtickets", false).await.is_err(), "emptied dir pruned");
        assert!(subdir(&opfs_root().await.unwrap(), LEGACY_QUARANTINE_DIR, false).await.is_ok(), "quarantine dir stays");

        let _ = JsFuture::from(q.remove_entry("qboard.md")).await;
    }

    /// A restore captured for one board moves nothing once the page addresses
    /// another (a board switch mid "Restore all"): the file stays quarantined
    /// and neither board gets it.
    #[wasm_bindgen_test]
    async fn quarantine_restore_stops_when_the_board_switched() {
        let (c, d) = (riftpipe_core::security::crypto::generate_secret(), riftpipe_core::security::crypto::generate_secret());
        let q = subdir(&opfs_root().await.unwrap(), LEGACY_QUARANTINE_DIR, true).await.unwrap();
        write_path_under(&q, "qswitch/card.md", b"# Mine").await.unwrap();
        set_active_board(d);
        assert_eq!(restore_quarantined(&c, "qswitch/card.md").await.unwrap(), None, "page is on another board");
        assert!(quarantine_files().await.contains(&"qswitch/card.md".to_string()), "still quarantined");
        assert!(read_path("qswitch/card.md").await.is_none(), "not in the board the page switched to");
        set_active_board(c);
        assert!(read_path("qswitch/card.md").await.is_none(), "not in the captured board either");
        assert_eq!(restore_quarantined(&c, "qswitch/card.md").await.unwrap(), Some("# Mine".to_string()));
    }

    /// "Restore all" while the page switches boards mid-run (a `hashchange` →
    /// connect between the loop's awaits): it stops, so none of the files land
    /// in the board switched to — they stay quarantined.
    #[wasm_bindgen_test]
    async fn restore_all_never_writes_into_a_board_switched_to_mid_run() {
        let (c, d) = (riftpipe_core::security::crypto::generate_secret(), riftpipe_core::security::crypto::generate_secret());
        let q = subdir(&opfs_root().await.unwrap(), LEGACY_QUARANTINE_DIR, true).await.unwrap();
        write_path_under(&q, "qmid/a.md", b"# A").await.unwrap();
        write_path_under(&q, "qmid/b.md", b"# B").await.unwrap();
        set_active_board(c);
        wasm_bindgen_futures::spawn_local(async move { set_active_board(d) }); // runs at the first await
        let restored = crate::storage::file::restore_quarantine(vec!["qmid/a.md".to_string(), "qmid/b.md".to_string()]).await.unwrap();
        assert!(restored.is_empty(), "stopped at the switch, got {restored:?}");
        assert!(tree_files(board_root(&d).await.unwrap()).await.is_empty(), "nothing landed in the new board");
        let left = quarantine_files().await;
        assert!(left.contains(&"qmid/a.md".to_string()) && left.contains(&"qmid/b.md".to_string()), "both still quarantined");
        set_active_board(c);
        let restored = crate::storage::file::restore_quarantine(vec!["qmid/a.md".to_string(), "qmid/b.md".to_string()]).await.unwrap();
        assert_eq!(restored.len(), 2, "back on the captured board, both restore");
    }

    /// A pre-scoping tree at the OPFS root moves into the board it's adopted by.
    #[wasm_bindgen_test]
    async fn legacy_root_tree_is_adopted_once() {
        let c = riftpipe_core::security::crypto::generate_secret();
        let root = opfs_root().await.unwrap();
        write_text(&subdir(&root, "legacytickets", true).await.unwrap(), "card.md", "old card").await.unwrap();
        assert!(adopt_legacy_root(&c).await, "the root tree moved");
        assert!(subdir(&root, "legacytickets", false).await.is_err(), "gone from the root");
        set_active_board(c);
        assert_eq!(read_path("legacytickets/card.md").await.as_deref(), Some("old card"));
    }

    /// The `TextDelta` origin carried for `path` in `msgs`.
    fn text_origin(msgs: &[riftpipe_core::sync::SyncMsg], path: &str) -> Option<(String, usize)> {
        msgs.iter()
            .find_map(|m| match m {
                riftpipe_core::sync::SyncMsg::TextDelta { path: p, origin, .. } if p == path => {
                    Some(origin.clone())
                }
                _ => None,
            })
            .expect("a TextDelta for the path")
    }

    /// The `Lww` version carried for `path` in `msgs`.
    fn lww_version(msgs: &[riftpipe_core::sync::SyncMsg], path: &str) -> u64 {
        msgs.iter()
            .find_map(|m| match m {
                riftpipe_core::sync::SyncMsg::Lww { path: p, version, .. } if p == path => {
                    Some(*version)
                }
                _ => None,
            })
            .expect("an Lww for the path")
    }

    /// A restart resumes the SAME CRDT history (not a fresh re-prime): the text
    /// origin and LWW version survive, and a file changed while closed becomes a
    /// local edit that still merges cleanly with the pre-restart history.
    #[wasm_bindgen_test]
    async fn restore_syncer_resumes_history_and_lww_versions() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        write_path_in(&topic, "a.md", b"# one\n").await.unwrap();
        write_path_in(&topic, "m.toml", b"x = 1\n").await.unwrap();

        let mut s1 = Syncer::new("t1");
        s1.local_text("a.md", "# one\n");
        s1.local_lww("m.toml", b"x = 1\n".to_vec(), 100);
        queue_record(topic, &s1.durable("a.md").unwrap());
        queue_record(topic, &s1.durable("m.toml").unwrap());
        flush_records().await;

        let s2 = restore_syncer(topic, "t2".into()).await;
        let s1_full = s1.full_state();
        assert_eq!(text_origin(&s2.full_state(), "a.md"), text_origin(&s1_full, "a.md"));
        assert_eq!(lww_version(&s2.full_state(), "m.toml"), 100);

        write_path_in(&topic, "a.md", b"# two\n").await.unwrap();
        let s3 = restore_syncer(topic, "t3".into()).await;

        let mut c = Syncer::new("c");
        let mut persisted = None;
        for m in s1.full_state().into_iter().chain(s3.full_state()) {
            if let (Some((p, bytes)), _) = c.apply(m) {
                if p == "a.md" {
                    persisted = Some(bytes);
                }
            }
        }
        assert_eq!(persisted.as_deref(), Some(&b"# two\n"[..]));
        assert_eq!(text_origin(&c.full_state(), "a.md"), text_origin(&s1_full, "a.md"));
    }

    /// Two records queued for the same path before either write lands: only the
    /// latest survives on disk.
    #[wasm_bindgen_test]
    async fn record_queue_keeps_the_latest_per_path() {
        use riftpipe_core::sync::DurableKind;
        let topic = riftpipe_core::security::crypto::generate_secret();
        let rec_v1 = DurablePath { path: "p.md".into(), kind: DurableKind::Lww { version: 1 }, disk: [0; 32] };
        let rec_v2 = DurablePath { path: "p.md".into(), kind: DurableKind::Lww { version: 2 }, disk: [1; 32] };
        queue_record(topic, &rec_v1);
        queue_record(topic, &rec_v2);
        flush_records().await;

        let dir = subdir(&board_root(&topic).await.unwrap(), SYNC_DIR, false).await.unwrap();
        let name = format!("{}.rec", riftpipe_core::sync::record_name("p.md"));
        let bytes = read_bytes(&dir, &name).await.expect("record written");
        let decoded: DurablePath = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, rec_v2);
    }

    /// The board's record token as a recovery-lock hold reads it.
    async fn record_token(topic: [u8; 32]) -> Option<String> {
        crate::sync::recovery::with_recovery_lock(topic, move |lock| async move { lock.record_token().await })
            .await
            .unwrap()
    }

    /// A known record answers only while the record token is unchanged: every record write by this
    /// build sets a new one; an older build's write is caught only once the records are forgotten.
    #[wasm_bindgen_test]
    async fn known_record_is_reread_after_another_tab_writes() {
        use riftpipe_core::sync::DurableKind;
        let topic = riftpipe_core::security::crypto::generate_secret();
        let rec_v1 = DurablePath { path: "k.md".into(), kind: DurableKind::Lww { version: 1 }, disk: [0; 32] };
        let rec_v2 = DurablePath { path: "k.md".into(), kind: DurableKind::Lww { version: 2 }, disk: [1; 32] };
        assert_eq!(record_token(topic).await, None);
        write_record_checked(&topic, &rec_v1).await.unwrap();
        let first = record_token(topic).await;
        assert!(first.is_some(), "a record write sets the token");
        // An older build's write: the record on disk, no token.
        write_record_as_older_build(&topic, &rec_v2).await.unwrap();
        assert!(matches!(read_record_known(&topic, "k.md", first.as_deref()).await, Lookup::Found(r) if r == rec_v1), "no new token yet");
        assert!(matches!(read_record_known(&topic, "k.md", None).await, Lookup::Found(r) if r == rec_v2), "no token reads OPFS");
        // A sibling of this build bumps the token around its write.
        crate::sync::recovery::bump_record_token(&topic).await.unwrap();
        let second = record_token(topic).await;
        assert_ne!(first, second);
        assert!(matches!(read_record_known(&topic, "k.md", second.as_deref()).await, Lookup::Found(r) if r == rec_v2));
        // This tab's own write replaces its known record under the token it set last.
        write_record_checked(&topic, &rec_v1).await.unwrap();
        let third = record_token(topic).await;
        write_record_as_older_build(&topic, &rec_v2).await.unwrap();
        assert!(matches!(read_record_known(&topic, "k.md", third.as_deref()).await, Lookup::Found(r) if r == rec_v1));
        // Forgotten: the next read goes to OPFS.
        forget_known_records(&topic);
        assert!(matches!(read_record_known(&topic, "k.md", third.as_deref()).await, Lookup::Found(r) if r == rec_v2));
    }

    /// A record write by this tab keeps its other known records under the new token (tk_1325ef64),
    /// a failed one too, less its own path's; unless another tab wrote a record since they were read:
    /// then none carry over.
    #[wasm_bindgen_test]
    async fn known_records_survive_a_write_to_another_path() {
        use riftpipe_core::sync::DurableKind;
        let topic = riftpipe_core::security::crypto::generate_secret();
        let rec = |path: &str, version| DurablePath { path: path.into(), kind: DurableKind::Lww { version }, disk: [version as u8; 32] };
        let known = |path: &'static str, token: Option<String>| async move {
            match read_record_known(&topic, path, token.as_deref()).await {
                Lookup::Found(r) => r,
                other => panic!("{path}: {other:?}"),
            }
        };
        write_record_checked(&topic, &rec("a.md", 1)).await.unwrap();
        write_record_checked(&topic, &rec("b.md", 1)).await.unwrap();
        // Changed on disk behind this tab's back: what this tab still answers shows what it kept.
        write_record_as_older_build(&topic, &rec("a.md", 2)).await.unwrap();
        write_record_as_older_build(&topic, &rec("b.md", 2)).await.unwrap();
        write_record_checked(&topic, &rec("c.md", 1)).await.unwrap();
        let token = record_token(topic).await;
        assert_eq!(known("a.md", token.clone()).await, rec("a.md", 1), "kept across two later writes");
        assert_eq!(known("b.md", token.clone()).await, rec("b.md", 1), "kept across a later write");
        assert_eq!(known("c.md", token).await, rec("c.md", 1), "the written record");

        // A failed write forgets only its own path's record.
        write_record_as_older_build(&topic, &rec("c.md", 3)).await.unwrap();
        inject_recovery_io(topic, "c.md", RecoveryIo::WriteRecord);
        assert!(write_record_checked(&topic, &rec("c.md", 4)).await.is_err());
        let token = record_token(topic).await;
        assert_eq!(known("a.md", token.clone()).await, rec("a.md", 1), "kept across a failed write");
        assert_eq!(known("c.md", token).await, rec("c.md", 3), "the failed path is reread from OPFS");

        // Another tab's write (its token bumps) and then this tab's: nothing carries over.
        crate::sync::recovery::bump_record_token(&topic).await.unwrap();
        write_record_checked(&topic, &rec("c.md", 2)).await.unwrap();
        let token = record_token(topic).await;
        assert_eq!(known("a.md", token.clone()).await, rec("a.md", 2), "reread from OPFS");
        assert_eq!(known("c.md", token).await, rec("c.md", 2));
    }

    /// `path`'s text on board `topic`'s tree (`None` if absent).
    async fn read_in(topic: &[u8; 32], path: &str) -> Option<String> {
        let parts: Vec<&str> = path.split('/').collect();
        let (file, dirs) = parts.split_last()?;
        let mut dir = board_root(topic).await.ok()?;
        for d in dirs {
            dir = subdir(&dir, d, false).await.ok()?;
        }
        read_text(&dir, file).await
    }

    /// `path`'s durable record on board `topic`, if written.
    async fn record_in(topic: &[u8; 32], path: &str) -> Option<DurablePath> {
        let dir = subdir(&board_root(topic).await.ok()?, SYNC_DIR, false).await.ok()?;
        let bytes = read_bytes(&dir, &format!("{}.rec", riftpipe_core::sync::record_name(path))).await?;
        postcard::from_bytes(&bytes).ok()
    }

    /// A `.wal` file's raw lines are framed at restore (and the file rewritten); a later
    /// restore re-reads that frame instead of framing it again.
    #[wasm_bindgen_test]
    async fn restore_syncer_frames_raw_wal_lines() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        write_path_in(&topic, "v.wal", b"x\n").await.unwrap();
        let s = restore_syncer(topic, "w1".into()).await;
        assert_eq!(s.wal_entries("v.wal").len(), 1);
        flush_records().await;
        let text = read_in(&topic, "v.wal").await.unwrap_or_default();
        assert!(text.starts_with("@w1 0 - x"), "the raw line was framed: {text:?}");
        let s2 = restore_syncer(topic, "w2".into()).await;
        assert_eq!(s2.wal_entries("v.wal").len(), 1, "the frame is re-read, not re-framed");
        assert_eq!(s2.wal_entries("v.wal")[0].writer, "w1");
    }

    /// A merged file and its record: whenever the record is on disk, the file it
    /// describes already is too (a reload in between would otherwise restore the
    /// OLD file against the NEW record and author a revert of the merge).
    #[wasm_bindgen_test]
    async fn record_never_lands_before_its_merged_file() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        let path = "tickets/deep/nested/card.md";
        write_path_in(&topic, path, b"# old\n").await.unwrap();
        let mut s = Syncer::new("m1");
        s.local_text(path, "# old\n# merged\n");
        let rec = s.durable(path).unwrap();
        queue_merged_file(topic, path.into(), b"# old\n# merged\n".to_vec(), || {});
        queue_record(topic, &rec);
        for _ in 0..500 {
            if record_in(&topic, path).await.is_some() {
                assert_eq!(read_in(&topic, path).await.as_deref(), Some("# old\n# merged\n"), "record landed before its file");
                break;
            }
            gloo_timers::future::TimeoutFuture::new(1).await;
        }
        flush_records().await;
        assert_eq!(record_in(&topic, path).await, Some(rec));
    }

    /// A restore that starts while the board's merged file + record are still being
    /// written (a fast in-tab switch back) waits for them: it resumes the merged
    /// history cleanly instead of reading a half-written pair.
    #[wasm_bindgen_test]
    async fn restore_waits_for_in_flight_writes() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        let mut s1 = Syncer::new("w1");
        s1.local_text("a.md", "# merged\n");
        queue_merged_file(topic, "a.md".into(), b"# merged\n".to_vec(), || {});
        queue_record(topic, &s1.durable("a.md").unwrap());
        let s2 = restore_syncer(topic, "w2".into()).await;
        assert_eq!(text_origin(&s2.full_state(), "a.md"), text_origin(&s1.full_state(), "a.md"));
        assert_eq!(s2.durable("a.md"), s1.durable("a.md"), "restored Clean: same history, no new local edit");
    }

    /// A local write made while an older merged file for the same path is queued
    /// or mid-write wins on disk — the file ends as what its record says.
    #[wasm_bindgen_test]
    async fn local_write_wins_over_a_pending_merged_file() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        set_active_board(topic);
        queue_merged_file(topic, "x.toml".into(), b"merged".to_vec(), || {});
        write_path("x.toml", b"local").await.unwrap();
        let mut s = Syncer::new("l1");
        s.local_lww("x.toml", b"local".to_vec(), 5);
        let rec = s.durable("x.toml").unwrap();
        queue_local_record(topic, &rec, b"local");
        flush_records().await;
        assert_eq!(read_in(&topic, "x.toml").await.as_deref(), Some("local"));
        assert_eq!(record_in(&topic, "x.toml").await, Some(rec));
    }

    /// `remove_path` deletes just the file, prunes the directories it leaves empty,
    /// and refuses absent files, directories, dot-paths and escaping paths.
    #[wasm_bindgen_test]
    async fn remove_path_prunes_empty_dirs_and_refuses_dot_paths() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        set_active_board(topic);
        write_path("tickets/t1/card.md", b"# t1\n").await.unwrap();
        write_path("tickets/t1/comments/c.md", b"hi\n").await.unwrap();
        write_path("tickets/t2/card.md", b"# t2\n").await.unwrap();

        assert!(remove_path("tickets/t1/comments/c.md").await.unwrap());
        assert_eq!(list_path("tickets/t1").await, vec!["card.md".to_string()], "the emptied comments/ is pruned");
        assert!(remove_path("tickets/t1/card.md").await.unwrap());
        let mut tickets = list_path("tickets").await;
        tickets.sort();
        assert_eq!(tickets, vec!["t2".to_string()], "the emptied t1/ is pruned, t2/ stays");

        assert!(!remove_path("tickets/t1/card.md").await.unwrap(), "an absent file");
        assert!(!remove_path("tickets").await.unwrap(), "a directory is not a file");
        let root = board_root(&topic).await.unwrap();
        write_text(&root, ".claimed", "claimed\n").await.unwrap();
        assert!(!remove_path(".claimed").await.unwrap(), "dot-paths are refused");
        assert!(read_text(&root, ".claimed").await.is_some(), "and kept");
        assert!(!remove_path("../x").await.unwrap(), "escaping paths are refused");
    }

    /// A text file deleted on a Syncer: its tombstone record (`DurableKind::Deleted`).
    fn deleted_record(path: &str) -> DurablePath {
        let mut s = Syncer::new("d1");
        s.local_text(path, "# doomed\n");
        s.local_delete(path).expect("a delete");
        let rec = s.durable(path).expect("a tombstone record");
        assert!(matches!(rec.kind, riftpipe_core::sync::DurableKind::Deleted { .. }));
        rec
    }

    #[wasm_bindgen_test]
    async fn recovery_web_stale_pair_projection_preserves_new_checkout() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        let path = "card.md";
        with_recovery_lock(topic, move |lock| async move {
            write_text_path_checked(&topic, path, "old").await?;
            let old = read_text_path_checked(&topic, path).await;
            write_text_path_checked(&topic, path, "mesh edit").await?;
            let stale = riftpipe_core::sync::Change::Write { path: path.into(), bytes: b"pair edit".to_vec() };
            assert!(install_pair_text(&lock, topic, &stale, &old).await.is_err());
            Ok(())
        }).await.unwrap();
        assert_eq!(read_text_path_checked(&topic, path).await, Lookup::Found("mesh edit".into()),
            "pair write must not overwrite a new mesh checkout");
    }

    /// A queued removal and its tombstone record land in order: file gone, then record.
    #[wasm_bindgen_test]
    async fn queued_remove_lands_before_its_record() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        write_path_in(&topic, "a.md", b"# doomed\n").await.unwrap();
        let rec = deleted_record("a.md");
        queue_removed_file(topic, "a.md".into(), || {});
        queue_record(topic, &rec);
        flush_records().await;
        assert!(read_in(&topic, "a.md").await.is_none(), "the file is removed");
        assert_eq!(record_in(&topic, "a.md").await, Some(rec));
    }

    /// A queued removal that fails (the file is locked by an open writable) keeps the file's
    /// live record: a `Deleted` record next to a present file would restore as a re-creation.
    #[wasm_bindgen_test]
    async fn failed_remove_keeps_the_live_record() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        write_path_in(&topic, "a.md", b"# doomed\n").await.unwrap();
        let mut s = Syncer::new("k1");
        s.local_text("a.md", "# doomed\n");
        let live = s.durable("a.md").unwrap();
        queue_record(topic, &live);
        flush_records().await;

        let root = board_root(&topic).await.unwrap();
        let handle: FileSystemFileHandle = JsFuture::from(root.get_file_handle("a.md")).await.unwrap().unchecked_into();
        let lock: FileSystemWritableFileStream = JsFuture::from(handle.create_writable()).await.unwrap().unchecked_into();
        assert!(
            JsFuture::from(root.remove_entry("a.md")).await.is_err(),
            "precondition: an open writable blocks removal"
        );
        queue_removed_file(topic, "a.md".into(), || {});
        queue_record(topic, &deleted_record("a.md"));
        flush_records().await;
        assert_eq!(read_in(&topic, "a.md").await.as_deref(), Some("# doomed\n"), "the file is still there");
        assert_eq!(record_in(&topic, "a.md").await, Some(live), "so its live record stays");
        let _ = JsFuture::from(lock.abort()).await;
    }

    /// `record_is_deleted` (and so `isDeleted` with no live session) is true only for a tombstone
    /// record: an absent path or a live record is not deleted.
    #[wasm_bindgen_test]
    async fn is_deleted_only_for_a_tombstone() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        set_active_board(topic);
        assert!(!record_is_deleted("a.md").await, "absent (still arriving, or never existed)");
        let mut s = Syncer::new("t1");
        s.local_text("a.md", "# a\n");
        queue_record(topic, &s.durable("a.md").unwrap());
        flush_records().await;
        assert!(!record_is_deleted("a.md").await, "live");
        queue_record(topic, &deleted_record("a.md"));
        flush_records().await;
        assert!(record_is_deleted("a.md").await, "tombstoned");
        assert!(crate::storage::file::is_deleted("a.md".into()).await, "no live session: the record decides");
    }

    /// `queue_record_removal` deletes a path's record.
    #[wasm_bindgen_test]
    async fn record_removal_deletes_the_record() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        let mut s = Syncer::new("r1");
        s.local_text("a.md", "# a\n");
        queue_record(topic, &s.durable("a.md").unwrap());
        flush_records().await;
        assert!(record_in(&topic, "a.md").await.is_some());
        queue_record_removal(topic, "a.md".into());
        flush_records().await;
        assert!(record_in(&topic, "a.md").await.is_none());
    }

    /// A file deleted while the tab was closed becomes a tombstone on restore (its
    /// record re-saved as `Deleted`); a later restore keeps it deleted and still
    /// ships its `Delete` — the record never brings the file back.
    #[wasm_bindgen_test]
    async fn restore_tombstones_files_deleted_while_closed() {
        use riftpipe_core::sync::{DurableKind, SyncMsg};
        let topic = riftpipe_core::security::crypto::generate_secret();
        let mut s1 = Syncer::new("o1");
        s1.local_text("gone.md", "# gone\n");
        s1.local_text("kept.md", "# kept\n");
        write_path_in(&topic, "kept.md", b"# kept\n").await.unwrap();
        queue_record(topic, &s1.durable("gone.md").unwrap());
        queue_record(topic, &s1.durable("kept.md").unwrap());
        flush_records().await;

        let s2 = restore_syncer(topic, "o2".into()).await;
        assert!(s2.is_tombstoned("gone.md"));
        assert!(!s2.is_tombstoned("kept.md"));
        flush_records().await;
        assert!(matches!(record_in(&topic, "gone.md").await.map(|r| r.kind), Some(DurableKind::Deleted { .. })));
        assert!(matches!(record_in(&topic, "kept.md").await.map(|r| r.kind), Some(DurableKind::Text { .. })));

        let s3 = restore_syncer(topic, "o3".into()).await;
        assert!(s3.is_tombstoned("gone.md"));
        assert!(read_in(&topic, "gone.md").await.is_none(), "never brought back");
        assert!(s3.full_state().iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "gone.md")));
    }

    /// A tombstone record whose file is back on disk (re-created while closed)
    /// restores as a re-creation: live again, its record `TextReborn`.
    #[wasm_bindgen_test]
    async fn restore_recreates_a_path_whose_file_is_back() {
        use riftpipe_core::sync::DurableKind;
        let topic = riftpipe_core::security::crypto::generate_secret();
        queue_record(topic, &deleted_record("gone.md"));
        flush_records().await;
        assert!(restore_syncer(topic, "b1".into()).await.is_tombstoned("gone.md"));

        write_path_in(&topic, "gone.md", b"# back\n").await.unwrap();
        let s = restore_syncer(topic, "b2".into()).await;
        assert!(!s.is_tombstoned("gone.md"));
        flush_records().await;
        assert!(matches!(record_in(&topic, "gone.md").await.map(|r| r.kind), Some(DurableKind::TextReborn { .. })));
    }
}
