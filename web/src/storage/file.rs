//! The generic, app-agnostic **file API** riftpipe exposes to JS: read, write (text, or raw
//! bytes via `readFileBytes`/`writeFileBytes` for binaries like images), delete (`deleteFile`),
//! list, and quarantine (`listQuarantine`/`restoreQuarantine`) files on the synced OPFS tree. This is the library's honest surface
//! — a shared file tree that syncs — the same shape the native CLI presents as
//! real files. An app builds its domain model (a board, a wiki, …) on top in
//! plain JS; the library never knows the layout.
//!
//! A `writeFile` both persists to OPFS *and* pushes the change to peers (the
//! text-vs-LWW channel is the library's single classification rule, so a browser
//! write and a CLI edit of the same path are carried identically). A remote
//! merge lands in OPFS and fires a `riftpipe:file-changed` CustomEvent on
//! `window` (detail: the path), so JS can `watch` the tree per path.
//!
//! A `*.wal` path is an append-only log (`docs/planned/wal-db.md`): its STATE is the
//! frames, synced and kept in the file in one agreed order (`walAppend` adds one,
//! `walEntries` lists them; a `writeFile` is observed as a snapshot — raw lines are
//! framed, the log only grows; `deleteFile` refuses). The app's VIEW (what it folds the
//! entries into) is derived locally and never synced.

use crate::storage::opfs::addresses_text;
use crate::{
    storage::opfs,
    sync::recovery::{self, with_recovery_lock, SessionRebirths, TextInput, TextOutcome},
};
use wasm_bindgen::prelude::*;

/// `path`'s bytes on board `topic`: `Ok(None)` only when there is no file there, `Err` when there
/// is one that can't be read (`opfs::read_bytes_checked`), so a caller never takes an existing file
/// for an absent one (and, say, writes a row rebuilt from no fields over it).
async fn read_bytes_in(topic: [u8; 32], path: String) -> Result<Option<Vec<u8>>, JsValue> {
    if addresses_text(&path) {
        Ok(recovery::read_fenced_text(topic, path)
            .await
            .map(String::into_bytes))
    } else {
        opfs::read_path_bytes_in_checked(&topic, &path).await
    }
}

async fn produce_text(
    topic: [u8; 32],
    path: String,
    snapshot: Option<String>,
) -> Result<bool, JsValue> {
    produce_text_for_mode(topic, path, snapshot, crate::sync::tree_sync::link_sync_up()).await
}

async fn produce_text_for_mode(
    topic: [u8; 32],
    path: String,
    snapshot: Option<String>,
    link: bool,
) -> Result<bool, JsValue> {
    let input = || snapshot.clone().map_or(TextInput::Remove, TextInput::Save);
    if let Some(result) = crate::network::gossip::try_produce_text(topic, path.clone(), input()).await {
        return result;
    }
    let identity = crate::sync::tree_sync::load_or_create_device();
    let device = identity.id();
    // A disconnected write has a fresh writer identity, independent of any mesh session.
    let writer = crate::network::gossip::device_gossip_agent(&identity);
    let rebirths = SessionRebirths::default();
    let removing = snapshot.is_none();
    let Some(saved) = with_recovery_lock(topic, {
        let (path, input) = (path.clone(), input());
        move |lock| async move {
            if link {
                lock.require_unreserved_text(device, &path).await?;
                return lock
                    .with_direct_text_write(&path, async {
                        match input {
                            TextInput::Save(text) => opfs::write_text_path_checked(&topic, &path, &text)
                                .await
                                .map(|()| Some(true)),
                            TextInput::Remove => opfs::remove_text_path_checked(&topic, &path)
                                .await
                                .map(Some),
                            _ => unreachable!("file API text producer"),
                        }
                    })
                    .await;
            }
            let removed = if removing {
                lock.read_visible_text(device, &path).await?.is_some()
            } else {
                false
            };
            match lock
                .resume_text_locked(device, &writer, &path, input, false, &rebirths)
                .await
            {
                TextOutcome::Committed { .. } => Ok(Some(!removing || removed)),
                TextOutcome::NoChange { saved, .. } => Ok(Some(saved)),
                TextOutcome::AwaitingCompensator => Ok(None),
                TextOutcome::Blocked(e) => Err(e.into()),
            }
        }
    })
    .await
    .map_err(|e| {
        web_sys::console::warn_1(&e);
        JsValue::from_str("Unable to save text safely. Check browser storage and retry.")
    })? else {
        crate::sync::recovery::wake_siblings(topic);
        return Err(crate::sync::recovery::AWAITING_COMPENSATOR.into());
    };
    if opfs::active_board() == topic {
        if link && crate::sync::tree_sync::link_sync_up() {
            match snapshot {
                Some(text) => crate::sync::tree_sync::push_text(&path, &text),
                None => crate::sync::tree_sync::delete(&path),
            }
        } else if let Some(result) = crate::sync::tree_sync::try_observe_pair_save(topic, path.clone()).await {
            // The pair went live while this saved through the offline lane.
            if let Err(e) = result { web_sys::console::warn_1(&e); }
        } else {
            // A connecting mesh may have read the tree before this save. If it
            // just went live, scan the saved checkout; never replay our bytes.
            crate::sync::tree_sync::note_unsent(&path);
            if let Some(Err(e)) =
                crate::network::gossip::try_produce_text(topic, path, TextInput::Scan).await
            {
                web_sys::console::warn_1(&e);
            }
        }
    }
    recovery::wake_siblings(topic);
    Ok(saved)
}

/// Read a file at `path` (e.g. `tickets/abc/card.md`) as text — `null`/undefined
/// if it doesn't exist (or isn't UTF-8). Rejects when the file is there but can't be read, even
/// after retries (a write to it in flight is waited out), never resolving `null` for it.
#[wasm_bindgen(js_name = readFile)]
pub async fn read_file(path: String) -> Result<Option<String>, JsValue> {
    Ok(read_bytes_in(opfs::active_board(), path).await?.and_then(|b| String::from_utf8(b).ok()))
}

/// Snapshot `path`'s pre-mutation bytes for auto-capture when `path` matches a
/// capture rule. Returns `Some(before)` when capture should proceed (`before` is
/// `None` if the file did not exist), or `None` when capture is disabled/unmatched
/// or the snapshot read failed (logged and skipped so we never fabricate `None`).
async fn snapshot_for_capture(topic: [u8; 32], path: &str) -> Option<Option<Vec<u8>>> {
    if !crate::storage::capture::should_capture(path) {
        return None;
    }
    match read_bytes_in(topic, path.to_string()).await {
        Ok(bytes) => Some(bytes),
        Err(e) => {
            web_sys::console::warn_1(&e);
            None
        }
    }
}

/// Write `content` to `path` on the synced tree: persist to OPFS **and** push the
/// change to peers. Creates parent directories as needed.
#[wasm_bindgen(js_name = writeFile)]
pub async fn write_file(path: String, content: String) -> Result<(), JsValue> {
    let topic = opfs::active_board();
    let capture_before = snapshot_for_capture(topic, &path).await;
    if addresses_text(&path) {
        produce_text(topic, path.clone(), Some(content.clone())).await?;
        if let Some(before) = capture_before {
            crate::storage::capture::after_write(topic, &path, before.as_deref(), content.as_bytes()).await;
        }
        return Ok(());
    }
    if riftpipe_core::sync::is_wal_path(&path) {
        // Under the board's `.wal` lock until the framed rewrite lands, so a merge landing
        // meanwhile can't read the raw lines and frame them a second time.
        let _wal = opfs::wal_lock(topic).await;
        opfs::writes_settled(topic, Some(&path)).await;
        opfs::write_path_in(&topic, &path, content.as_bytes()).await?;
        if opfs::active_board() == topic {
            crate::sync::tree_sync::push(&path, content.as_bytes());
        }
        opfs::writes_settled(topic, Some(&path)).await;
        return Ok(());
    }
    opfs::writes_settled(topic, Some(&path)).await;
    opfs::write_path_in(&topic, &path, content.as_bytes()).await?;
    if opfs::active_board() == topic {
        crate::sync::tree_sync::push(&path, content.as_bytes());
    }
    if let Some(before) = capture_before {
        crate::storage::capture::after_write(topic, &path, before.as_deref(), content.as_bytes()).await;
    }
    Ok(())
}

/// Read a file at `path` as raw bytes (a `Uint8Array`) — `null`/undefined if it doesn't exist;
/// rejects when it is there but can't be read, like `readFile`.
/// Binary-safe, unlike `readFile` (which yields nothing for non-UTF-8 content).
#[wasm_bindgen(js_name = readFileBytes)]
pub async fn read_file_bytes(path: String) -> Result<Option<Vec<u8>>, JsValue> {
    read_bytes_in(opfs::active_board(), path).await
}

/// Write raw `bytes` to `path` on the synced tree: persist to OPFS **and** push the change to
/// peers (`.png` as a tile image, other binaries as LWW — the same classification rule as
/// `writeFile`). Creates parent directories as needed. Resolves to `false` when the content is
/// kept here but won't sync: a `.png` that isn't a decodable PNG within the image caps.
#[wasm_bindgen(js_name = writeFileBytes)]
pub async fn write_file_bytes(path: String, bytes: Vec<u8>) -> Result<bool, JsValue> {
    let topic = opfs::active_board();
    let capture_before = snapshot_for_capture(topic, &path).await;
    if addresses_text(&path) {
        let text =
            String::from_utf8(bytes).map_err(|_| JsValue::from_str("text files require UTF-8"))?;
        let text_bytes = text.as_bytes().to_vec();
        produce_text(topic, path.clone(), Some(text)).await?;
        if let Some(before) = capture_before {
            crate::storage::capture::after_write(topic, &path, before.as_deref(), &text_bytes).await;
        }
        return Ok(true);
    }
    opfs::writes_settled(topic, Some(&path)).await;
    opfs::write_path_in(&topic, &path, &bytes).await?;
    let synced = if opfs::active_board() == topic {
        crate::sync::tree_sync::push(&path, &bytes)
    } else {
        false
    };
    if let Some(before) = capture_before {
        crate::storage::capture::after_write(topic, &path, before.as_deref(), &bytes).await;
    }
    Ok(synced)
}

/// Delete the file at `path` from the synced tree: remove it from OPFS (pruning directories left
/// empty) and sync the delete to peers. Resolves to whether a file was removed here. Dot-paths
/// are refused. Offline (no session), the delete syncs on the next connect (restore sees it).
#[wasm_bindgen(js_name = deleteFile)]
pub async fn delete_file(path: String) -> Result<bool, JsValue> {
    if riftpipe_core::sync::is_wal_path(&path) {
        return Err(JsValue::from_str(
            "a .wal log is append-only and can't be deleted",
        ));
    }
    let topic = opfs::active_board();
    let capture_before = snapshot_for_capture(topic, &path).await;
    if addresses_text(&path) {
        let removed = produce_text(topic, path.clone(), None).await?;
        if removed {
            if let Some(before) = capture_before {
                crate::storage::capture::after_delete(topic, &path, before.as_deref()).await;
            }
        }
        return Ok(removed);
    }
    opfs::writes_settled(topic, Some(&path)).await;
    let removed = opfs::remove_path_in(&topic, &path).await?;
    if opfs::active_board() == topic {
        crate::sync::tree_sync::delete(&path);
    }
    if removed {
        if let Some(before) = capture_before {
            crate::storage::capture::after_delete(topic, &path, before.as_deref()).await;
        }
    }
    Ok(removed)
}

/// Append `payload` (one line of UTF-8, at most 16 KiB) to the `.wal` log `path` as one
/// frame. Resolves `true` when framed and sent live, `false` when not sent live: offline
/// (written as a raw line, framed on the next connect) or not yet authorized to write on a
/// claimed board (framed and kept; it goes out with a later catch-up). Rejects a non-`.wal`
/// or dot path, or an invalid payload.
#[wasm_bindgen(js_name = walAppend)]
pub async fn wal_append(path: String, payload: String) -> Result<bool, JsValue> {
    crate::sync::tree_sync::wal_append(path, payload).await
}

/// The `.wal` log `path`'s entries in agreed order, as a JSON array of
/// `{writer, seq, payload}` — offline raw lines (not framed yet) last, as `writer: ""`,
/// `seq: -1`. `"[]"` if the log doesn't exist.
#[wasm_bindgen(js_name = walEntries)]
pub async fn wal_entries(path: String) -> String {
    crate::sync::tree_sync::wal_entries_json(path).await
}

/// Whether `path` is known DELETED on the synced tree (a tombstone — this peer or a peer deleted
/// it), as opposed to merely absent (never existed, or not synced here yet). Asks the live sync
/// when one is up for the active board, else the path's durable record.
#[wasm_bindgen(js_name = isDeleted)]
pub async fn is_deleted(path: String) -> bool {
    match crate::sync::tree_sync::is_tombstoned(&path) {
        Some(t) => t,
        None => crate::storage::opfs::record_is_deleted(&path).await,
    }
}

/// Whether a FILE (not a directory) exists at `path` on the synced tree — without reading it.
#[wasm_bindgen(js_name = isFile)]
pub async fn is_file(path: String) -> bool {
    crate::storage::opfs::path_is_file(&path).await
}

/// Entry names directly under directory `path` (`""` = the tree root), as a JS
/// array of strings. Empty if the directory doesn't exist.
#[wasm_bindgen(js_name = listDir)]
pub async fn list_dir(path: String) -> Vec<String> {
    crate::storage::opfs::list_path(&path).await
}

/// Files kept aside in the never-synced quarantine (`.legacy-root/`: a pre-board-scoping
/// tree this browser could not safely give to any board), as `/`-separated paths.
#[wasm_bindgen(js_name = listQuarantine)]
pub async fn list_quarantine() -> Vec<String> {
    crate::storage::opfs::quarantine_files().await
}

/// Move quarantined `paths` into the current board: persist each **and** push it to
/// peers, like `writeFile`. Resolves to the paths moved; a path the board already has
/// (never overwritten), a dot-path, or one no longer quarantined is skipped. The board
/// is the one current when the call starts: if the page switches boards meanwhile, it
/// stops there (resolving to the paths moved so far), so nothing lands in — or is
/// pushed to — a board the user didn't pick.
#[wasm_bindgen(js_name = restoreQuarantine)]
pub async fn restore_quarantine(paths: Vec<String>) -> Result<Vec<String>, JsValue> {
    let topic = crate::storage::opfs::active_board();
    let mut restored = Vec::new();
    for path in paths {
        let moved = crate::storage::opfs::restore_quarantined(&topic, &path).await?;
        if crate::storage::opfs::active_board() != topic {
            // Switched mid-move: a file just moved is in `topic`'s storage, and
            // syncs to its peers when the page next connects to it — never push
            // it into the board now live.
            restored.extend(moved.map(|_| path));
            break;
        }
        if let Some(text) = moved {
            if addresses_text(&path) && !crate::sync::tree_sync::link_sync_up() {
                crate::sync::tree_sync::note_unsent(&path);
                if let Some(Err(e)) =
                    crate::network::gossip::try_produce_text(topic, path.clone(), TextInput::Scan).await
                {
                    web_sys::console::warn_1(&e);
                }
                recovery::wake_siblings(topic);
            } else {
                crate::sync::tree_sync::push(&path, text.as_bytes());
            }
            restored.push(path);
        }
    }
    Ok(restored)
}

/// An opaque id (hex) of the board the file API currently addresses. It changes
/// when the page switches boards, so a deferred write (e.g. a debounced history
/// event) can tell it would now land on a different board.
#[wasm_bindgen(js_name = activeBoard)]
pub fn active_board() -> String {
    crate::storage::opfs::active_board()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn topic_from_hex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Read a file at `path` on board `board` (64 hex chars) as text — `null`/undefined if absent
/// or `board` is invalid; rejects when the file is there but can't be read, like `readFile`.
/// Read-only; never creates the board's directory.
#[wasm_bindgen(js_name = readFileIn)]
pub async fn read_file_in(board: String, path: String) -> Result<Option<String>, JsValue> {
    let Some(topic) = topic_from_hex(&board) else { return Ok(None) };
    Ok(read_bytes_in(topic, path).await?.and_then(|b| String::from_utf8(b).ok()))
}

/// Read a file at `path` on board `board` (64 hex chars) as raw bytes — `null`/undefined if
/// absent or `board` is invalid; rejects when the file is there but can't be read, like `readFile`.
/// Read-only; never creates the board's directory.
#[wasm_bindgen(js_name = readFileBytesIn)]
pub async fn read_file_bytes_in(board: String, path: String) -> Result<Option<Vec<u8>>, JsValue> {
    let Some(topic) = topic_from_hex(&board) else { return Ok(None) };
    read_bytes_in(topic, path).await
}

/// Entry names directly under directory `path` (`""` = the tree root) on board `board` (64 hex
/// chars); empty if absent or `board` is invalid. Read-only; never creates the board's directory.
#[wasm_bindgen(js_name = listDirIn)]
pub async fn list_dir_in(board: String, path: String) -> Vec<String> {
    let Some(topic) = topic_from_hex(&board) else {
        return Vec::new();
    };
    crate::storage::opfs::list_path_in(&topic, &path).await
}

/// Whether a FILE (not a directory) exists at `path` on board `board` (64 hex chars); `false` if
/// absent or `board` is invalid. Read-only; never creates the board's directory.
#[wasm_bindgen(js_name = isFileIn)]
pub async fn is_file_in(board: String, path: String) -> bool {
    let Some(topic) = topic_from_hex(&board) else {
        return false;
    };
    crate::storage::opfs::path_is_file_in(&topic, &path).await
}

/// The `.wal` log `path`'s entries on board `board` (64 hex chars) as JSON; `"[]"` if absent or
/// `board` is invalid. Read-only; never creates the board's directory.
#[wasm_bindgen(js_name = walEntriesIn)]
pub async fn wal_entries_in(board: String, path: String) -> String {
    let Some(topic) = topic_from_hex(&board) else {
        return "[]".into();
    };
    if topic == crate::storage::opfs::active_board() {
        crate::sync::tree_sync::wal_entries_json(path).await
    } else {
        crate::sync::tree_sync::wal_entries_json_in(topic, path).await
    }
}

/// Topic hex of a share ticket (or full URL ending in `#<ticket>`); `null`/undefined if it
/// doesn't parse. Read-only; never creates the board's directory.
#[wasm_bindgen(js_name = linkTopic)]
pub fn link_topic(link: String) -> Option<String> {
    let ticket = link.rsplit_once('#').map_or(link.as_str(), |(_, t)| t);
    let decoded = crate::network::iroh_link::parse_ticket(ticket).ok()?;
    let topic = decoded.board.topic();
    Some(topic.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::*;

    fn hex32(bytes: &[u8; 32]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[wasm_bindgen_test]
    async fn read_another_board_and_link_topic() {
        let a = riftpipe_core::security::crypto::generate_secret();
        let b = riftpipe_core::security::crypto::generate_secret();
        let hex_a = hex32(&a);
        let hex_b = hex32(&b);

        crate::storage::opfs::write_path_in(&a, "a/b.md", b"x")
            .await
            .unwrap();

        assert_eq!(
            read_file_in(hex_a.clone(), "a/b.md".into())
                .await
                .unwrap()
                .as_deref(),
            Some("x")
        );
        assert_eq!(
            list_dir_in(hex_a.clone(), "a".into()).await,
            vec!["b.md".to_string()]
        );
        assert!(is_file_in(hex_a, "a/b.md".into()).await);
        assert_eq!(read_file_in(hex_b, "a/b.md".into()).await.unwrap(), None);
        assert!(list_dir_in("zz".into(), "".into()).await.is_empty());

        let secret = riftpipe_core::security::crypto::generate_secret();
        let board = riftpipe_core::security::crypto::BoardSecret::Legacy(secret);
        let addr = iroh::EndpointAddr::from_parts(iroh::SecretKey::generate().public(), []);
        let ticket = crate::network::iroh_link::ticket_of(&board, &addr, &[]);
        let expected = hex32(&board.topic());
        assert_eq!(
            link_topic(ticket.clone()).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(
            link_topic(format!("https://example.test/#{}", ticket)).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(link_topic("not-a-ticket".into()), None);

        let creator = [0x42; 32];
        let bound = riftpipe_core::security::crypto::BoardSecret::CreatorBound { nonce: secret, creator };
        let bound_ticket = crate::network::iroh_link::ticket_of(&bound, &addr, &[]);
        assert!(bound_ticket.starts_with("t2."));
        let bound_expected = hex32(&bound.topic());
        assert_eq!(
            link_topic(bound_ticket.clone()).as_deref(),
            Some(bound_expected.as_str())
        );
        assert_eq!(
            link_topic(format!("https://example.test/#{bound_ticket}")).as_deref(),
            Some(bound_expected.as_str())
        );
        assert_ne!(bound.topic(), board.topic());
        let trailing_ticket = riftpipe_core::security::ticket::encode_v2(&riftpipe_core::security::ticket::TicketV2 {
            board: bound,
            host: [postcard::to_allocvec(&addr).unwrap(), vec![0x01]].concat(),
            exts: vec![],
        })
        .unwrap();
        assert!(crate::network::iroh_link::parse_ticket(&trailing_ticket).is_err());
    }

    #[wasm_bindgen_test]
    async fn writer_pair_link_save_and_remove_forces_lock_fallback() {
        let topic = riftpipe_core::security::crypto::generate_secret();
        let device = crate::sync::tree_sync::load_or_create_device().id();
        let path = "card.md";
        recovery::with_recovery_lock(topic, move |lock| async move {
            lock.update(device, |_| Ok(())).await
        })
        .await
        .unwrap();
        let locks = web_sys::window()
            .and_then(|w| js_sys::Reflect::get(&w.navigator(), &"locks".into()).ok());

        for (next, expected) in [
            (Some("pair-saved\n".to_string()), Some("pair-saved\n".to_string())),
            (None, None),
        ] {
            let r1_ran = std::rc::Rc::new(std::cell::RefCell::new(false));
            let opfs_ran = std::rc::Rc::new(std::cell::RefCell::new(false));
            let before_fallbacks = recovery::unlocked_read_fallbacks(&topic);
            let before_hits = recovery::unlocked_read_hits(&topic);
            let got = recovery::read_fenced_text_with_hooks(
                locks.clone().ok_or_else(|| JsValue::from_str("no locks")),
                topic,
                path.into(),
                {
                    let r1_ran = r1_ran.clone();
                    async move {
                        *r1_ran.borrow_mut() = true;
                        assert!(produce_text_for_mode(topic, path.into(), next, true).await.unwrap());
                    }
                },
                {
                    let opfs_ran = opfs_ran.clone();
                    async move {
                        *opfs_ran.borrow_mut() = true;
                    }
                },
            )
            .await;
            assert!(*r1_ran.borrow(), "after_r1 hook must fire");
            assert!(*opfs_ran.borrow(), "after_opfs hook must fire");
            assert_eq!(got, expected);
            assert_eq!(recovery::unlocked_read_fallbacks(&topic), before_fallbacks + 1);
            assert_eq!(recovery::unlocked_read_hits(&topic), before_hits);
            assert!(recovery::in_flight_empty(topic).await);
        }
    }
}
