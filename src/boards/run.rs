//! Local `boards run` state (`boards-run.json`, `boards-run.lock`) and per-board status reports.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::boards::list::{BoardEntry, Role};
use crate::boards::meta::read_name;
use crate::sync::status::{read_sync_status, SyncStatus};
use riftpipe_core::sync::board_meta::{records_topic, topic_fingerprint, topic_hex};
use riftpipe_core::sync::status::{sync_health, RunBoard, SyncHealth, SyncHealthInputs};

pub const RUN_STATUS_FILE: &str = "boards-run.json";
/// Locked by `boards run` for its whole life (`control::hold_lock`), next to [`RUN_STATUS_FILE`]:
/// the single-instance guard, and how `boards status` tells a live run from a leftover file.
pub const RUN_LOCK_FILE: &str = "boards-run.lock";

#[derive(Serialize, Deserialize, Clone)]
pub struct BoardRunState {
    pub state: String, // "running" | "retrying"
    pub since: u64,
    pub error: Option<String>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct RunStatus {
    pub pid: u32,
    /// When the status last changed (unix seconds).
    pub ts: u64,
    pub boards: BTreeMap<String, BoardRunState>,
}

/// Write `status` to `path` (`.tmp` + rename), stamped with `pid` and `ts = now_secs`, but only
/// when it differs from `last_written` (the previous write's unstamped bytes): an idle
/// `boards run` writes nothing. Returns whether it wrote.
pub fn write_run_status(
    path: &Path,
    status: &mut RunStatus,
    last_written: &mut Vec<u8>,
    now_secs: u64,
) -> std::io::Result<bool> {
    status.pid = std::process::id();
    status.ts = 0;
    let unstamped = serde_json::to_vec(&*status).map_err(std::io::Error::other)?;
    if unstamped == *last_written {
        return Ok(false);
    }
    status.ts = now_secs;
    let bytes = serde_json::to_vec_pretty(&*status).map_err(std::io::Error::other)?;
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = PathBuf::from(tmp_os);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    *last_written = unstamped;
    Ok(true)
}

/// Read [`RUN_STATUS_FILE`] at `path`.
pub fn read_run_status(path: &Path) -> std::io::Result<RunStatus> {
    let text = std::fs::read_to_string(path)?;
    serde_json::from_str(&text)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// `boards status --json`'s answer: `boards run`'s liveness and every listed board's report.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusReport {
    /// This report's format; 1.
    pub version: u32,
    /// Unix seconds when it was made.
    pub now: u64,
    pub run: RunReport,
    pub boards: Vec<BoardStatusReport>,
}

/// `boards run` as `boards status --json` sees it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunReport {
    /// A process holds [`RUN_LOCK_FILE`].
    pub alive: bool,
    /// From [`RUN_STATUS_FILE`]; `None` without one (a stale file keeps its dead pid).
    pub pid: Option<u32>,
    /// When [`RUN_STATUS_FILE`] last changed (unix seconds).
    pub ts: Option<u64>,
}

/// One listed board in `boards status --json`. Reads files and locks only: no network, no secret.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardStatusReport {
    pub slug: String,
    /// Its synced `riftpipe-board.toml` name, else the list's cached one.
    pub name: Option<String>,
    pub dir: PathBuf,
    pub role: Role,
    /// 64 lowercase hex, from the dir's records (`board_meta::records_topic`); `None` before its
    /// first sync here.
    pub topic: Option<String>,
    /// The topic's first 8 hex chars (`board_meta::topic_fingerprint`).
    pub fingerprint: Option<String>,
    /// A process holds the dir's peer lock.
    pub peer_running: bool,
    pub health: SyncHealth,
    /// The dir's `.riftpipe-sync.json`, as written.
    pub sync: Option<SyncStatus>,
    /// Its entry in [`RUN_STATUS_FILE`].
    pub run: Option<BoardRunState>,
}

/// The topic of the board synced at `dir`, from its records dir's entry names.
pub fn dir_topic(dir: &Path) -> Option<[u8; 32]> {
    let names: Vec<String> = std::fs::read_dir(dir.join(crate::sync::tree::SYNC_DIR))
        .ok()?
        .filter_map(|e| {
            let e = e.ok()?;
            e.file_type().ok()?.is_dir().then(|| e.file_name().into_string().ok())?
        })
        .collect();
    records_topic(names.iter().map(String::as_str))
}

/// Build one listed board's [`BoardStatusReport`] from its on-disk files and locks.
pub fn board_status_report(
    entry: &BoardEntry,
    run_alive: bool,
    run: Option<&RunStatus>,
    now: u64,
) -> BoardStatusReport {
    let dir = &entry.dir;
    let sync = read_sync_status(dir);
    let peer_running = crate::sync::control::peer_running(dir);
    let run_board = run.and_then(|r| r.boards.get(&entry.slug)).cloned();
    let health = sync_health(&SyncHealthInputs {
        board: &entry.slug,
        listed: true,
        peer_running,
        file: sync.as_ref(),
        run_alive,
        run_board: run_board.as_ref().map(|b| RunBoard { state: &b.state, error: b.error.as_deref() }),
        now,
    });
    let topic = dir_topic(dir);
    BoardStatusReport {
        slug: entry.slug.clone(),
        name: read_name(dir).or_else(|| entry.name.clone()),
        dir: dir.clone(),
        role: entry.role,
        topic: topic.as_ref().map(topic_hex),
        fingerprint: topic.as_ref().map(topic_fingerprint),
        peer_running,
        health,
        sync,
        run: run_board,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `boards-run.json` is rewritten only when a board's state changes, not on every tick.
    #[test]
    fn write_run_status_writes_only_on_change() {
        let dir = std::env::temp_dir().join(format!("riftpipe-run-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(RUN_STATUS_FILE);
        let mut status = RunStatus::default();
        let mut last = Vec::new();
        assert!(write_run_status(&path, &mut status, &mut last, 100).unwrap(), "first write");
        assert!(!write_run_status(&path, &mut status, &mut last, 105).unwrap(), "same state, later tick");
        let read = |p: &Path| serde_json::from_str::<RunStatus>(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(read(&path).ts, 100);

        let running = BoardRunState { state: "running".into(), since: 103, error: None };
        status.boards.insert("a".into(), running);
        assert!(write_run_status(&path, &mut status, &mut last, 110).unwrap(), "a board started");
        assert!(!write_run_status(&path, &mut status, &mut last, 115).unwrap());
        let on_disk = read(&path);
        assert_eq!((on_disk.ts, on_disk.pid, on_disk.boards["a"].since), (110, std::process::id(), 103));
        assert!(!dir.join(format!("{RUN_STATUS_FILE}.tmp")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
