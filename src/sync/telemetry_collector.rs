//! Reusable `Restricted` telemetry topic collector library driver
//! (`docs/telemetry.md` §2, §4, §5, §6).
//!
//! Security & durability invariants:
//! - Hosts a dedicated `Restricted` telemetry topic in
//!   `SyncMode::sink_allowing(["checkpoints/"])`: accepts `metrics/<board-fp>/<device-id>/*.wal`
//!   from approved peers and replicates only `checkpoints/aggregator.json` back to producers.
//! - Never joins a main board or handles main-board content/keys.
//! - Optionally runs [`InviteHost`] for `inv1.` expiring invite onboarding with either manual
//!   approval or explicit `allowlisted_devices` auto-approval.
//! - Atomically updates `checkpoints/aggregator.json` via [`write_checkpoint`] **only after**
//!   [`TelemetrySink::ingest`] returns `Ok(())`.
//! - Skips malformed WAL frames (invalid JSON, unsupported `v`, mismatched `board_fp`) without
//!   ever advancing past uncommitted valid frames.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use iroh::SecretKey;
use riftpipe_core::file_types::wal::segments::{combined_frame_seq, WalProgress};
use riftpipe_core::file_types::wal::{parse_lines, Frame, Replica};
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{BoardBinding, DeviceId, DeviceKey};
use riftpipe_core::security::invite::INVITE_TTL_MS;
use riftpipe_core::sync::board_meta::topic_fingerprint;
use riftpipe_core::sync::checkpoint::{CommittedOffset, ConsumerCheckpoint};
use riftpipe_core::sync::telemetry::{SyncTelemetrySnapshot, TELEMETRY_SCHEMA_VERSION};
use riftpipe_core::sync::telemetry_manifest::{parse_telemetry_wal_path, TelemetryRecord};
use riftpipe_core::sync::SyncMode;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

use crate::file_types::wal::segments::discover_wal_segments;
use crate::net::rendezvous::DiscoveryConfig;
use crate::net::transport::IrohNet;
use crate::net::{anyerr, Result as NetResult};
use crate::security::invite::{
    create_invite_on_disk, hex_encode, list_live_invites, load_auth_session, now_ms, InviteHost,
    InviteHostConfig,
};
use crate::sync::checkpoint::{read_checkpoint, write_checkpoint};
use crate::sync::control;
use crate::sync::mesh::{
    check_restricted_resume, found_restricted_host, load_or_create_device, load_or_create_host,
    open_host, read_auth_mark, read_host, run_with, RunOpts,
};
use crate::sync::tree::TreePeer;

/// Default relative checkpoint file published back to scoped telemetry producers.
pub const DEFAULT_COLLECTOR_CHECKPOINT_PATH: &str = "checkpoints/aggregator.json";

/// Default interval between periodic WAL discovery/ingestion passes.
pub const DEFAULT_COLLECTOR_POLL_INTERVAL: Duration = Duration::from_secs(2);

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn clone_device_key(key: &DeviceKey) -> DeviceKey {
    DeviceKey::from_seed(&key.seed())
}

/// Pluggable downstream sink for validated telemetry snapshots (NDJSON, TimescaleDB/Postgres,
/// in-memory test collector, etc.).
///
/// Implementations MUST ensure durability before returning `Ok(())`: [`TelemetryIngestor`] and
/// [`TelemetryCollector`] advance `checkpoints/aggregator.json` immediately after `Ok(())`.
/// Returning `Err(...)` leaves both in-memory progress and on-disk checkpoints unchanged so the
/// batch will be retried on the next pass.
pub trait TelemetrySink: Send {
    fn ingest(&mut self, batch: &[TelemetryRecord]) -> Result<(), String>;
}

/// Built-in sink that appends each [`TelemetryRecord`] as one NDJSON line to a file and calls
/// `flush()` + `sync_data()` before returning `Ok(())`.
pub struct NdjsonFileSink {
    path: PathBuf,
}

impl NdjsonFileSink {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl TelemetrySink for NdjsonFileSink {
    fn ingest(&mut self, batch: &[TelemetryRecord]) -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("open {}: {e}", self.path.display()))?;
        for rec in batch {
            let line = serde_json::to_string(rec)
                .map_err(|e| format!("serialize TelemetryRecord: {e}"))?;
            writeln!(file, "{line}")
                .map_err(|e| format!("write {}: {e}", self.path.display()))?;
        }
        file.flush()
            .map_err(|e| format!("flush {}: {e}", self.path.display()))?;
        file.sync_data()
            .map_err(|e| format!("sync {}: {e}", self.path.display()))?;
        Ok(())
    }
}

/// Built-in sink that writes each [`TelemetryRecord`] as one NDJSON line to stdout.
#[derive(Default)]
pub struct StdoutTelemetrySink;

impl TelemetrySink for StdoutTelemetrySink {
    fn ingest(&mut self, batch: &[TelemetryRecord]) -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        let stdout = io::stdout();
        let mut lock = stdout.lock();
        for rec in batch {
            let line = serde_json::to_string(rec)
                .map_err(|e| format!("serialize TelemetryRecord: {e}"))?;
            writeln!(lock, "{line}").map_err(|e| format!("write stdout: {e}"))?;
        }
        lock.flush().map_err(|e| format!("flush stdout: {e}"))?;
        Ok(())
    }
}

/// Built-in no-op sink that accepts every batch (useful for checkpointing-only deployments).
#[derive(Default)]
pub struct NoopTelemetrySink;

impl TelemetrySink for NoopTelemetrySink {
    fn ingest(&mut self, _batch: &[TelemetryRecord]) -> Result<(), String> {
        Ok(())
    }
}

/// Compute rolling lowercase hex BLAKE3 prefix hashes for every frame in `linearized`.
fn rolling_prefix_hashes(linearized: &[&Frame]) -> Vec<String> {
    let mut hasher = blake3::Hasher::new();
    let mut out = Vec::with_capacity(linearized.len());
    for frame in linearized {
        hasher.update(frame.writer.as_bytes());
        hasher.update(b"\0");
        hasher.update(&frame.seq.to_le_bytes());
        hasher.update(&(frame.payload.len() as u64).to_le_bytes());
        hasher.update(&frame.payload);
        out.push(hasher.finalize().to_hex().to_string());
    }
    out
}

/// Incrementally read a single `.wal` segment into `replicas[rel_path]` and return all
/// linearized frames not yet consumed by `progress`, paired with their rolling BLAKE3
/// `prefix_hash`es. Does **not** mutate `progress` (callers advance `progress` only after
/// downstream commit succeeds).
pub fn tail_wal_segment(
    rel_path: &str,
    abs_path: &Path,
    replicas: &mut BTreeMap<String, Replica>,
    progress: &WalProgress,
) -> io::Result<Vec<(Frame, String)>> {
    let bytes = match std::fs::read(abs_path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let text = String::from_utf8_lossy(&bytes);
    let parsed = parse_lines(&text);
    let replica = replicas.entry(rel_path.to_string()).or_default();
    for frame in parsed.frames {
        replica.add(frame);
    }
    let linearized = replica.linearize();
    let hashes = rolling_prefix_hashes(&linearized);
    let consumed = progress.watermarks(rel_path);
    let mut out = Vec::new();
    for (frame, prefix_hash) in linearized.into_iter().zip(hashes) {
        let already_consumed = consumed
            .and_then(|m| m.get(&frame.writer))
            .is_some_and(|&last| frame.seq <= last);
        if !already_consumed {
            out.push((frame.clone(), prefix_hash));
        }
    }
    Ok(out)
}

/// Summary of one [`TelemetryIngestor::poll_once`] pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IngestPassStats {
    pub segments_scanned: usize,
    pub records_ingested: usize,
    pub malformed_skipped: usize,
    pub checkpoint_updated: bool,
}

struct PendingSegmentAdvance {
    rel_path: String,
    frames: Vec<(String, u64)>,
    final_prefix_hash: String,
}

/// Stateful incremental WAL tailer + validator + atomic checkpoint committer.
///
/// Hydrates its [`WalProgress`] cursor from `checkpoints/aggregator.json` on startup so
/// collector restarts never re-ingest already-committed frames.
pub struct TelemetryIngestor {
    dir: PathBuf,
    checkpoint_rel_path: String,
    progress: WalProgress,
    replicas: BTreeMap<String, Replica>,
    checkpoint: ConsumerCheckpoint,
    hydrated_paths: HashSet<String>,
}

impl TelemetryIngestor {
    /// Open an ingestor rooted at `dir`, loading any existing [`ConsumerCheckpoint`] from
    /// `dir.join(checkpoint_rel_path)`.
    pub fn open(
        dir: PathBuf,
        checkpoint_rel_path: impl Into<String>,
        consumer_id: impl Into<String>,
    ) -> io::Result<Self> {
        let checkpoint_rel_path = checkpoint_rel_path.into();
        let checkpoint = match read_checkpoint(&dir, &checkpoint_rel_path)? {
            Some(ckpt) => ckpt,
            None => ConsumerCheckpoint::new(consumer_id, unix_now_ms()),
        };
        Ok(Self {
            dir,
            checkpoint_rel_path,
            progress: WalProgress::new(),
            replicas: BTreeMap::new(),
            checkpoint,
            hydrated_paths: HashSet::new(),
        })
    }

    /// Current in-memory [`ConsumerCheckpoint`].
    pub fn checkpoint(&self) -> &ConsumerCheckpoint {
        &self.checkpoint
    }

    /// Current in-memory [`WalProgress`].
    pub fn progress(&self) -> &WalProgress {
        &self.progress
    }

    fn hydrate_path_if_needed(&mut self, rel_path: &str, abs_path: &Path) -> io::Result<()> {
        if self.hydrated_paths.contains(rel_path) {
            return Ok(());
        }
        if let Some(committed_seq) = self.checkpoint.get(rel_path).and_then(|o| o.frame_seq) {
            let bytes = match std::fs::read(abs_path) {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    self.hydrated_paths.insert(rel_path.to_string());
                    return Ok(());
                }
                Err(e) => return Err(e),
            };
            let text = String::from_utf8_lossy(&bytes);
            let parsed = parse_lines(&text);
            let replica = self.replicas.entry(rel_path.to_string()).or_default();
            for frame in parsed.frames {
                replica.add(frame);
            }
            let count = (committed_seq as usize).saturating_add(1);
            for frame in replica.linearize().into_iter().take(count) {
                self.progress.advance_frame(rel_path, &frame.writer, frame.seq);
            }
        }
        self.hydrated_paths.insert(rel_path.to_string());
        Ok(())
    }

    /// Discover all `metrics/<board-fp>/<device-id>/*.wal` segments, tail unconsumed frames,
    /// validate `v == TELEMETRY_SCHEMA_VERSION` and `board_fp`, pass valid records to `sink`,
    /// and atomically update `checkpoints/aggregator.json` **only after** `sink.ingest` succeeds.
    ///
    /// Returns `(stats, Some(checkpoint_abs_path))` when the checkpoint file was updated on disk.
    pub fn poll_once(
        &mut self,
        sink: &mut dyn TelemetrySink,
        now_ms: u64,
    ) -> Result<(IngestPassStats, Option<PathBuf>), String> {
        let segments = discover_wal_segments(&self.dir, "metrics")
            .map_err(|e| format!("discover telemetry WAL segments: {e}"))?;

        let mut stats = IngestPassStats::default();
        let mut batch: Vec<TelemetryRecord> = Vec::new();
        let mut pending: Vec<PendingSegmentAdvance> = Vec::new();

        for seg in segments {
            let Some(parsed_path) = parse_telemetry_wal_path(&seg.rel_path) else {
                continue;
            };
            stats.segments_scanned += 1;

            self.hydrate_path_if_needed(&seg.rel_path, &seg.abs_path)
                .map_err(|e| format!("hydrate {}: {e}", seg.rel_path))?;

            let unconsumed = tail_wal_segment(
                &seg.rel_path,
                &seg.abs_path,
                &mut self.replicas,
                &self.progress,
            )
            .map_err(|e| format!("tail {}: {e}", seg.rel_path))?;

            if unconsumed.is_empty() {
                continue;
            }

            let mut seg_frames = Vec::with_capacity(unconsumed.len());
            let mut final_prefix_hash = String::new();

            for (frame, prefix_hash) in unconsumed {
                seg_frames.push((frame.writer.clone(), frame.seq));
                final_prefix_hash = prefix_hash.clone();

                match serde_json::from_slice::<SyncTelemetrySnapshot>(&frame.payload) {
                    Ok(snapshot)
                        if snapshot.v == TELEMETRY_SCHEMA_VERSION
                            && snapshot.board_fp == parsed_path.board_fp =>
                    {
                        batch.push(TelemetryRecord {
                            board_fp: parsed_path.board_fp.to_string(),
                            device_id: parsed_path.device_id.to_string(),
                            wal_path: seg.rel_path.clone(),
                            writer: frame.writer,
                            seq: frame.seq,
                            prefix_hash,
                            snapshot,
                        });
                    }
                    _ => {
                        stats.malformed_skipped += 1;
                    }
                }
            }

            pending.push(PendingSegmentAdvance {
                rel_path: seg.rel_path,
                frames: seg_frames,
                final_prefix_hash,
            });
        }

        // Durability invariant: call downstream sink BEFORE advancing progress or checkpoint.
        if !batch.is_empty() {
            sink.ingest(&batch)?;
            stats.records_ingested = batch.len();
        }

        let mut checkpoint_changed = false;
        for adv in pending {
            for (writer, seq) in adv.frames {
                self.progress.advance_frame(&adv.rel_path, &writer, seq);
            }
            if let Some(frame_seq) = self.progress.watermarks(&adv.rel_path).and_then(combined_frame_seq) {
                let offset = CommittedOffset::wal_seq(frame_seq, now_ms)
                    .with_prefix_hash(adv.final_prefix_hash);
                if self.checkpoint.advance(&adv.rel_path, offset, now_ms) {
                    checkpoint_changed = true;
                }
            }
        }

        let written_path = if checkpoint_changed {
            let p = write_checkpoint(&self.dir, &self.checkpoint_rel_path, &self.checkpoint)
                .map_err(|e| format!("write checkpoint {}: {e}", self.checkpoint_rel_path))?;
            stats.checkpoint_updated = true;
            Some(p)
        } else {
            None
        };

        Ok((stats, written_path))
    }
}

/// Result of [`init_collector_dir`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectorInitSummary {
    pub dir: PathBuf,
    pub board_fp: String,
    pub device_id: String,
    pub invite_link: Option<String>,
    pub invite_id: Option<String>,
}

/// Initialize (or idempotently verify) a `Restricted` telemetry collector directory.
///
/// Creates `.device`, `.riftpipe-host.v2`, and the founding `Restricted` `TrustLog` + epoch 1.
/// When `create_invite` is true, also mints and records an `inv1.` [`InviteLink`] on disk.
pub fn init_collector_dir(
    dir: &Path,
    create_invite: bool,
    ttl_ms: Option<u64>,
    by: Option<&str>,
) -> Result<CollectorInitSummary, String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("create collector dir {}: {e}", dir.display()))?;
    let host = load_or_create_host(dir, false)
        .map_err(|e| format!("init collector host in {}: {e}", dir.display()))?;
    found_restricted_host(dir, AccessMode::Restricted)
        .map_err(|e| format!("found restricted telemetry topic in {}: {e}", dir.display()))?;
    let device = load_or_create_device(dir)
        .map_err(|e| format!("load collector device key in {}: {e}", dir.display()))?;

    let mut invite_link = None;
    let mut invite_id = None;
    if create_invite {
        let auth = load_auth_session(dir, &host.board, &device)?;
        let (link, _rec) = create_invite_on_disk(
            dir,
            &host.board,
            &auth,
            &device,
            ttl_ms.unwrap_or(INVITE_TTL_MS),
            None,
            Some("telemetry collector"),
            by.or(Some("collector")),
            now_ms(),
        )?;
        invite_id = Some(hex_encode(&link.id()));
        invite_link = Some(link.encode());
    }

    Ok(CollectorInitSummary {
        dir: dir.to_path_buf(),
        board_fp: topic_fingerprint(&host.board.topic()),
        device_id: hex_encode(&device.id()),
        invite_link,
        invite_id,
    })
}

/// Result of [`init_collector_dir_if_needed`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectorInitOutcome {
    pub dir: PathBuf,
    pub board_fp: String,
    pub device_id: String,
    pub invite_link: Option<String>,
    pub invite_id: Option<String>,
    pub initialized_new: bool,
}

/// Initialize a collector directory only if it does not already contain a host file
/// (`.riftpipe-host.v2` or legacy `.riftpipe-host`).
///
/// When already initialized, returns the existing `board_fp` and `device_id` with
/// `initialized_new = false` without mutating keys, TrustLog, or invites.
pub fn init_collector_dir_if_needed(
    dir: &Path,
    create_invite: bool,
    invite_ttl_ms: Option<u64>,
    by: Option<&str>,
) -> NetResult<CollectorInitOutcome> {
    if let Some(host) = read_host(dir).map_err(anyerr)? {
        if !dir.join(".device").exists() {
            return Err(anyerr(format!(
                "collector directory {} has a host file but is missing .device",
                dir.display()
            )));
        }
        let device = load_or_create_device(dir).map_err(anyerr)?;
        return Ok(CollectorInitOutcome {
            dir: dir.to_path_buf(),
            board_fp: topic_fingerprint(&host.board.topic()),
            device_id: hex_encode(&device.id()),
            invite_link: None,
            invite_id: None,
            initialized_new: false,
        });
    }

    let summary = init_collector_dir(dir, create_invite, invite_ttl_ms, by).map_err(anyerr)?;
    Ok(CollectorInitOutcome {
        dir: summary.dir,
        board_fp: summary.board_fp,
        device_id: summary.device_id,
        invite_link: summary.invite_link,
        invite_id: summary.invite_id,
        initialized_new: true,
    })
}

/// Handle to a running HTTP/1.1 collector health probe server spawned by
/// [`spawn_collector_health_server`].
pub struct CollectorHealthHandle {
    stop_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl CollectorHealthHandle {
    /// Gracefully stop the health probe server and wait for its accept task to exit.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

/// Spawn a minimal zero-extra-dependency HTTP/1.1 health probe server on `bind`.
///
/// Endpoints:
/// - `GET /livez` -> `200 OK` `{"status":"ok"}`
/// - `GET /readyz` -> `200 OK` when `ready` is true and `stats.last_error.is_none()`, else `503`
/// - `GET /healthz` -> `200 OK` / `503` with `{ready, records_ingested, malformed_skipped, checkpoint_writes, ingest_errors, last_error}`
/// - Any other path -> `404 Not Found`
pub async fn spawn_collector_health_server(
    bind: SocketAddr,
    stats_rx: watch::Receiver<CollectorRuntimeStats>,
    ready: Arc<AtomicBool>,
) -> io::Result<(SocketAddr, CollectorHealthHandle)> {
    let listener = TcpListener::bind(bind).await?;
    let local_addr = listener.local_addr()?;
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else {
                        continue;
                    };
                    let stats = stats_rx.borrow().clone();
                    let ready_flag = ready.load(Ordering::Acquire);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = match tokio::time::timeout(
                            Duration::from_secs(5),
                            stream.read(&mut buf),
                        ).await {
                            Ok(Ok(n)) if n > 0 => n,
                            _ => return,
                        };
                        let req_line = std::str::from_utf8(&buf[..n])
                            .unwrap_or("")
                            .lines()
                            .next()
                            .unwrap_or("");
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let raw_path = parts.next().unwrap_or("");
                        let path = raw_path.split('?').next().unwrap_or(raw_path);

                        let is_ready = ready_flag && stats.last_error.is_none();
                        let (status, body) = if method != "GET" && method != "HEAD" {
                            (
                                "405 Method Not Allowed",
                                serde_json::json!({"error": "method not allowed"}).to_string(),
                            )
                        } else {
                            match path {
                                "/livez" => (
                                    "200 OK",
                                    serde_json::json!({"status": "ok"}).to_string(),
                                ),
                                "/readyz" => {
                                    let code = if is_ready {
                                        "200 OK"
                                    } else {
                                        "503 Service Unavailable"
                                    };
                                    (
                                        code,
                                        serde_json::json!({
                                            "ready": is_ready,
                                            "last_error": stats.last_error,
                                        })
                                        .to_string(),
                                    )
                                }
                                "/healthz" => {
                                    let code = if is_ready {
                                        "200 OK"
                                    } else {
                                        "503 Service Unavailable"
                                    };
                                    (
                                        code,
                                        serde_json::json!({
                                            "ready": is_ready,
                                            "records_ingested": stats.records_ingested,
                                            "malformed_skipped": stats.malformed_skipped,
                                            "checkpoint_writes": stats.checkpoint_writes,
                                            "ingest_errors": stats.ingest_errors,
                                            "last_error": stats.last_error,
                                        })
                                        .to_string(),
                                    )
                                }
                                _ => (
                                    "404 Not Found",
                                    serde_json::json!({"error": "not found"}).to_string(),
                                ),
                            }
                        };

                        let resp_body = if method == "HEAD" { "" } else { body.as_str() };
                        let header = format!(
                            "HTTP/1.1 {status}\r\n\
                             Content-Type: application/json\r\n\
                             Content-Length: {}\r\n\
                             Connection: close\r\n\
                             \r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        if !resp_body.is_empty() {
                            let _ = stream.write_all(resp_body.as_bytes()).await;
                        }
                        let _ = stream.shutdown().await;
                    });
                }
            }
        }
    });

    Ok((
        local_addr,
        CollectorHealthHandle {
            stop_tx: Some(stop_tx),
            task,
        },
    ))
}
/// Read-only status summary returned by [`collector_status`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectorStatus {
    pub dir: PathBuf,
    pub board_fp: String,
    pub device_id: String,
    pub running: bool,
    pub segments: usize,
    pub wal_bytes: u64,
    pub boards: usize,
    pub devices: usize,
    pub checkpoint_present: bool,
    pub checkpoint_paths: usize,
    pub checkpoint_updated_at_ms: Option<u64>,
    pub live_invites: usize,
    pub authorized_members: usize,
}

/// Inspect a telemetry collector directory without mutating disk state.
pub fn collector_status(
    dir: &Path,
    checkpoint_rel_path: &str,
) -> Result<CollectorStatus, String> {
    let host = match read_host(dir) {
        Ok(Some(h)) => h,
        Ok(None) => {
            return Err(format!(
                "collector directory {} is not initialized (.riftpipe-host[.v2] missing; run `riftpipe telemetry collector init {}` first)",
                dir.display(),
                dir.display()
            ));
        }
        Err(e) => return Err(format!("read host in {}: {e}", dir.display())),
    };
    let device_path = dir.join(".device");
    if !device_path.exists() {
        return Err(format!(
            "collector directory {} is missing .device (run `riftpipe telemetry collector init {}` first)",
            dir.display(),
            dir.display()
        ));
    }
    let device = load_or_create_device(dir)
        .map_err(|e| format!("load device key in {}: {e}", dir.display()))?;
    let auth = load_auth_session(dir, &host.board, &device)?;
    let live_invites = list_live_invites(dir, &host.board, &auth, &device, now_ms()).len();
    let authorized_members = auth.trust().devices().len();

    let discovered = discover_wal_segments(dir, "metrics")
        .map_err(|e| format!("discover WAL segments in {}: {e}", dir.display()))?;
    let mut boards: BTreeSet<String> = BTreeSet::new();
    let mut devices: BTreeSet<(String, String)> = BTreeSet::new();
    let mut segments = 0usize;
    let mut wal_bytes = 0u64;
    for seg in &discovered {
        if let Some(p) = parse_telemetry_wal_path(&seg.rel_path) {
            segments += 1;
            wal_bytes = wal_bytes.saturating_add(seg.size_bytes);
            boards.insert(p.board_fp.to_string());
            devices.insert((p.board_fp.to_string(), p.device_id.to_string()));
        }
    }

    let ckpt = read_checkpoint(dir, checkpoint_rel_path)
        .map_err(|e| format!("read checkpoint {checkpoint_rel_path}: {e}"))?;

    Ok(CollectorStatus {
        dir: dir.to_path_buf(),
        board_fp: topic_fingerprint(&host.board.topic()),
        device_id: hex_encode(&device.id()),
        running: control::peer_running(dir),
        segments,
        wal_bytes,
        boards: boards.len(),
        devices: devices.len(),
        checkpoint_present: ckpt.is_some(),
        checkpoint_paths: ckpt.as_ref().map_or(0, |c| c.paths.len()),
        checkpoint_updated_at_ms: ckpt.as_ref().map(|c| c.updated_at_ms),
        live_invites,
        authorized_members,
    })
}

/// Configuration for [`TelemetryCollector`].
pub struct TelemetryCollectorConfig {
    /// Collector directory initialized via [`init_collector_dir`].
    pub dir: PathBuf,
    /// Discovery configuration for the telemetry topic and optional invite host.
    pub discovery: DiscoveryConfig,
    /// Optional explicit relay/pkarr network override for [`InviteHost`].
    pub iroh_net: Option<IrohNet>,
    /// Relative checkpoint path inside `dir` (default: `checkpoints/aggregator.json`).
    pub checkpoint_rel_path: String,
    /// How often to scan `metrics/` for newly synced WAL frames (default: 2s).
    pub poll_interval: Duration,
    /// Whether to also run [`InviteHost`] on this collector directory (default: true).
    pub enable_invite_host: bool,
    /// Default display name signed into invite approvals (default: `"collector"`).
    pub invite_by_name: String,
    /// Optional device allowlist: pending invite requests from these `DeviceId`s are
    /// automatically approved. Empty means manual approval only.
    pub allowlisted_devices: Vec<DeviceId>,
    /// Maximum wait for the iroh endpoint to come online on startup (default: 5s).
    pub online_timeout: Duration,
}

impl TelemetryCollectorConfig {
    pub fn new(dir: PathBuf, discovery: DiscoveryConfig) -> Self {
        Self {
            dir,
            discovery,
            iroh_net: None,
            checkpoint_rel_path: DEFAULT_COLLECTOR_CHECKPOINT_PATH.to_string(),
            poll_interval: DEFAULT_COLLECTOR_POLL_INTERVAL,
            enable_invite_host: true,
            invite_by_name: "collector".to_string(),
            allowlisted_devices: Vec::new(),
            online_timeout: Duration::from_secs(5),
        }
    }
}

/// Live runtime statistics emitted by a running [`TelemetryCollector`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CollectorRuntimeStats {
    pub records_ingested: u64,
    pub malformed_skipped: u64,
    pub ingest_errors: u64,
    pub checkpoint_writes: u64,
    pub last_error: Option<String>,
}

/// Handle to a running [`TelemetryCollector`] instance.
pub struct TelemetryCollectorHandle {
    board_fp: String,
    ticket: String,
    invite_host: Option<Arc<InviteHost>>,
    stats_rx: watch::Receiver<CollectorRuntimeStats>,
    wake_tx: mpsc::UnboundedSender<()>,
    stop_tx: Option<oneshot::Sender<()>>,
    auto_approve_task: Option<JoinHandle<()>>,
    ingest_task: JoinHandle<()>,
    mesh_task: JoinHandle<NetResult<()>>,
}

impl TelemetryCollectorHandle {
    /// 8-hex lowercase fingerprint of the hosted telemetry topic.
    pub fn board_fp(&self) -> &str {
        &self.board_fp
    }

    /// Encoded `t2.` board ticket for the hosted telemetry topic.
    pub fn ticket(&self) -> &str {
        &self.ticket
    }

    /// Access the embedded [`InviteHost`], if `enable_invite_host` was true.
    pub fn invite_host(&self) -> Option<&InviteHost> {
        self.invite_host.as_deref()
    }

    /// Subscribe to live collector ingestion statistics.
    pub fn stats(&self) -> watch::Receiver<CollectorRuntimeStats> {
        self.stats_rx.clone()
    }

    /// Trigger an immediate WAL discovery/ingestion pass without waiting for `poll_interval`.
    pub fn wake_ingest(&self) {
        let _ = self.wake_tx.send(());
    }

    /// Gracefully shut down the collector (invite host, ingestor loop, and mesh host).
    pub async fn shutdown(mut self) -> NetResult<()> {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.auto_approve_task.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(host) = self.invite_host.take() {
            if let Ok(inner) = Arc::try_unwrap(host) {
                inner.shutdown().await;
            }
        }
        let _ = self.ingest_task.await;
        match self.mesh_task.await {
            Ok(res) => res,
            Err(e) => Err(anyerr(format!("telemetry collector mesh task panicked: {e}"))),
        }
    }
}

/// Reusable `Restricted` telemetry topic collector driver (`docs/telemetry.md` §2, §5).
pub struct TelemetryCollector;

impl TelemetryCollector {
    /// Start the telemetry collector in the background and return a [`TelemetryCollectorHandle`].
    pub async fn start(
        config: TelemetryCollectorConfig,
        sink: Box<dyn TelemetrySink>,
    ) -> NetResult<TelemetryCollectorHandle> {
        let host = read_host(&config.dir)
            .map_err(anyerr)?
            .ok_or_else(|| {
                anyerr(format!(
                    "collector directory {} is not initialized; run init_collector_dir first",
                    config.dir.display()
                ))
            })?;
        let device_key = load_or_create_device(&config.dir).map_err(anyerr)?;
        let board = host.board;
        let board_fp = topic_fingerprint(&board.topic());
        let consumer_id = format!("collector-{}", &hex_encode(&device_key.id())[..16]);

        let mut peer = TreePeer::new();
        peer.lock_mesh_tree(&config.dir)?;
        peer.set_board(BoardBinding::from_secret(&board));
        peer.lock_recovery_namespace(&config.dir)?;
        peer.set_identity(clone_device_key(&device_key), true);
        let restore = peer.restore_auth(&config.dir);
        check_restricted_resume(
            &config.dir,
            true,
            &restore,
            peer.founder(),
            peer.device_id(),
            read_auth_mark(&config.dir),
        )?;
        peer.track_auth_mark();
        peer.recover_auth(&config.dir)?;


        let host_session = open_host(
            &config.dir,
            host,
            config.discovery.clone(),
            config.online_timeout,
        )
        .await?;
        let ticket = host_session.ticket.clone();

        let invite_host = if config.enable_invite_host {
            // Use a distinct ephemeral endpoint key for the invite-channel endpoint so it never
            // collides with the mesh host's EndpointId on the iroh relay.
            let ih = InviteHost::start_with_ticket(
                InviteHostConfig {
                    dir: config.dir.clone(),
                    board,
                    exts: Vec::new(),
                    discovery: config.discovery.clone(),
                    iroh_net: config.iroh_net.clone(),
                    endpoint_key: Some(SecretKey::generate()),
                    device_key: Some(clone_device_key(&device_key)),
                    by_name: config.invite_by_name.clone(),
                    grant_notify: None,
                },
                ticket.clone(),
            )
            .await
            .map_err(anyerr)?;
            Some(Arc::new(ih))
        } else {
            None
        };

        let auto_approve_task = if let Some(ref ih) = invite_host {
            if !config.allowlisted_devices.is_empty() {
                let allowlist: HashSet<DeviceId> =
                    config.allowlisted_devices.iter().copied().collect();
                let mut req_rx = ih.subscribe_requests();
                let ih_clone = Arc::clone(ih);
                let by_name = config.invite_by_name.clone();
                Some(tokio::spawn(async move {
                    loop {
                        let pending = req_rx.borrow_and_update().clone();
                        for req in pending {
                            if allowlist.contains(&req.device) {
                                let _ = ih_clone.approve(req.device, Some(&by_name)).await;
                            }
                        }
                        if req_rx.changed().await.is_err() {
                            break;
                        }
                    }
                }))
            } else {
                None
            }
        } else {
            None
        };

        let ingestor = TelemetryIngestor::open(
            config.dir.clone(),
            config.checkpoint_rel_path.clone(),
            consumer_id,
        )
        .map_err(anyerr)?;

        let (watch_tx, watch_rx) = mpsc::unbounded_channel();
        let (mesh_stop_tx, mesh_stop_rx) = oneshot::channel();
        let (ingest_stop_tx, mut ingest_stop_rx) = oneshot::channel();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (wake_tx, mut wake_rx) = mpsc::unbounded_channel::<()>();
        let (stats_tx, stats_rx) = watch::channel(CollectorRuntimeStats::default());

        let mesh_dir = config.dir.clone();
        let mesh_task = tokio::spawn(async move {
            let opts = RunOpts::new()
                .with_mode(SyncMode::sink_allowing(["checkpoints/"]))
                .with_watch(watch_rx)
                .with_poll(false)
                .with_shutdown(mesh_stop_rx);
            run_with(host_session.conn, &mesh_dir, &mut peer, opts).await
        });

        // Bridge outer `stop_rx` to both `ingest_stop_tx` and `mesh_stop_tx`.
        tokio::spawn(async move {
            let _ = stop_rx.await;
            let _ = ingest_stop_tx.send(());
            let _ = mesh_stop_tx.send(());
        });

        let poll_interval = config.poll_interval.max(Duration::from_millis(50));
        let ingest_task = tokio::spawn(async move {
            let mut tick = interval(poll_interval);
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut runtime = CollectorRuntimeStats::default();
            let mut worker_state = Some((ingestor, sink));

            loop {
                let should_poll = tokio::select! {
                    _ = &mut ingest_stop_rx => false,
                    _ = tick.tick() => true,
                    msg = wake_rx.recv() => msg.is_some(),
                };
                if !should_poll {
                    break;
                }

                let Some((mut ing, mut sk)) = worker_state.take() else {
                    break;
                };
                let now = unix_now_ms();
                let join_res = tokio::task::spawn_blocking(move || {
                    let res = ing.poll_once(sk.as_mut(), now);
                    (ing, sk, res)
                })
                .await;

                match join_res {
                    Ok((ing, sk, Ok((pass, written_ckpt)))) => {
                        worker_state = Some((ing, sk));
                        runtime.records_ingested = runtime
                            .records_ingested
                            .saturating_add(pass.records_ingested as u64);
                        runtime.malformed_skipped = runtime
                            .malformed_skipped
                            .saturating_add(pass.malformed_skipped as u64);
                        if pass.checkpoint_updated {
                            runtime.checkpoint_writes = runtime.checkpoint_writes.saturating_add(1);
                        }
                        runtime.last_error = None;
                        if let Some(ckpt_path) = written_ckpt {
                            let _ = watch_tx.send(ckpt_path);
                        }
                        let _ = stats_tx.send(runtime.clone());
                    }
                    Ok((ing, sk, Err(e))) => {
                        worker_state = Some((ing, sk));
                        runtime.ingest_errors = runtime.ingest_errors.saturating_add(1);
                        runtime.last_error = Some(e);
                        let _ = stats_tx.send(runtime.clone());
                    }
                    Err(join_err) => {
                        runtime.ingest_errors = runtime.ingest_errors.saturating_add(1);
                        runtime.last_error = Some(format!("ingest blocking task failed: {join_err}"));
                        let _ = stats_tx.send(runtime.clone());
                        break;
                    }
                }
            }
        });
        Ok(TelemetryCollectorHandle {
            board_fp,
            ticket,
            invite_host,
            stats_rx,
            wake_tx,
            stop_tx: Some(stop_tx),
            auto_approve_task,
            ingest_task,
            mesh_task,
        })
    }

    /// Run the telemetry collector until `shutdown` fires.
    pub async fn run(
        config: TelemetryCollectorConfig,
        sink: Box<dyn TelemetrySink>,
        shutdown: oneshot::Receiver<()>,
    ) -> NetResult<()> {
        let handle = Self::start(config, sink).await?;
        let _ = shutdown.await;
        handle.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_types::wal::segments::append_wal_line;
    use riftpipe_core::file_types::wal::encode_line;
    use std::sync::{Arc, Mutex};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "riftpipe-collector-unit-{tag}-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        fail_next: Arc<Mutex<bool>>,
        records: Arc<Mutex<Vec<TelemetryRecord>>>,
    }

    impl TelemetrySink for RecordingSink {
        fn ingest(&mut self, batch: &[TelemetryRecord]) -> Result<(), String> {
            let mut fail = self.fail_next.lock().unwrap();
            if *fail {
                *fail = false;
                return Err("simulated downstream db failure".into());
            }
            self.records.lock().unwrap().extend_from_slice(batch);
            Ok(())
        }
    }

    fn make_snap(board_fp: &str, device_id: &str, ts_ms: u64) -> Vec<u8> {
        let s = SyncTelemetrySnapshot {
            board_fp: board_fp.into(),
            device_id: device_id.into(),
            ts_ms,
            ..Default::default()
        };
        serde_json::to_vec(&s).unwrap()
    }

    fn write_wal_frames(
        dir: &Path,
        rel_path: &str,
        writer: &str,
        payloads: &[Vec<u8>],
        replica: &mut Replica,
    ) {
        let abs = dir.join(rel_path);
        for payload in payloads {
            let frame = replica.append(writer, payload.clone());
            append_wal_line(&abs, &encode_line(&frame)).unwrap();
        }
    }

    #[test]
    fn ingestor_durability_malformed_skip_and_restart_idempotency() {
        let tmp = TempDir::new("ingestor");
        let root = tmp.path();
        let rel = "metrics/a1b2c3d4/9f8e7d6c5b4a3210/2026-12-20.0000.wal";
        let mut rep = Replica::new();

        let bad_version = {
            let s = SyncTelemetrySnapshot {
                v: 99,
                board_fp: "a1b2c3d4".into(),
                ..Default::default()
            };
            serde_json::to_vec(&s).unwrap()
        };
        let wrong_board = make_snap("deadbeef", "9f8e7d6c5b4a3210", 2_000);

        // Frame 0: valid, Frame 1: invalid JSON, Frame 2: wrong version, Frame 3: wrong board_fp, Frame 4: valid.
        write_wal_frames(
            root,
            rel,
            "9f8e7d6c5b4a3210",
            &[
                make_snap("a1b2c3d4", "9f8e7d6c5b4a3210", 1_000),
                b"not-json{".to_vec(),
                bad_version,
                wrong_board,
                make_snap("a1b2c3d4", "9f8e7d6c5b4a3210", 5_000),
            ],
            &mut rep,
        );

        let fail_flag = Arc::new(Mutex::new(true));
        let received = Arc::new(Mutex::new(Vec::new()));
        let mut sink = RecordingSink {
            fail_next: fail_flag.clone(),
            records: received.clone(),
        };

        let mut ingestor =
            TelemetryIngestor::open(root.to_path_buf(), DEFAULT_COLLECTOR_CHECKPOINT_PATH, "c1")
                .unwrap();

        // 1. First pass fails downstream: MUST NOT write checkpoint or advance progress.
        let err = ingestor.poll_once(&mut sink, 10_000).unwrap_err();
        assert!(err.contains("simulated downstream db failure"));
        assert!(received.lock().unwrap().is_empty());
        assert_eq!(
            read_checkpoint(root, DEFAULT_COLLECTOR_CHECKPOINT_PATH).unwrap(),
            None,
            "checkpoint must not be written when sink.ingest fails"
        );
        assert_eq!(ingestor.progress().frame_seq(rel), None);

        // 2. Retry succeeds: receives both valid frames, skips 3 malformed, writes checkpoint at seq 4.
        let (stats, ckpt_path) = ingestor.poll_once(&mut sink, 11_000).unwrap();
        assert_eq!(stats.segments_scanned, 1);
        assert_eq!(stats.records_ingested, 2);
        assert_eq!(stats.malformed_skipped, 3);
        assert!(stats.checkpoint_updated);
        assert!(ckpt_path.is_some());

        {
            let recs = received.lock().unwrap();
            assert_eq!(recs.len(), 2);
            assert_eq!(recs[0].seq, 0);
            assert_eq!(recs[0].snapshot.ts_ms, 1_000);
            assert_eq!(recs[1].seq, 4);
            assert_eq!(recs[1].snapshot.ts_ms, 5_000);
            assert_eq!(recs[0].board_fp, "a1b2c3d4");
            assert_eq!(recs[0].device_id, "9f8e7d6c5b4a3210");
            assert_eq!(recs[0].prefix_hash.len(), 64);
        }

        let ckpt = read_checkpoint(root, DEFAULT_COLLECTOR_CHECKPOINT_PATH)
            .unwrap()
            .expect("checkpoint written");
        let off = ckpt.get(rel).expect("segment offset committed");
        assert_eq!(off.frame_seq, Some(4));
        assert_eq!(off.prefix_hash.as_deref().map(str::len), Some(64));

        // 3. Restart idempotency: new TelemetryIngestor hydrated from checkpoints/aggregator.json
        //    re-ingests ZERO duplicates.
        let mut restarted =
            TelemetryIngestor::open(root.to_path_buf(), DEFAULT_COLLECTOR_CHECKPOINT_PATH, "c1")
                .unwrap();
        let (stats2, ckpt_path2) = restarted.poll_once(&mut sink, 12_000).unwrap();
        assert_eq!(stats2.records_ingested, 0);
        assert_eq!(stats2.malformed_skipped, 0);
        assert!(!stats2.checkpoint_updated);
        assert!(ckpt_path2.is_none());
        assert_eq!(received.lock().unwrap().len(), 2);

        // 4. Appending a new frame (seq 5) after restart ingests ONLY seq 5 and advances checkpoint.
        write_wal_frames(
            root,
            rel,
            "9f8e7d6c5b4a3210",
            &[make_snap("a1b2c3d4", "9f8e7d6c5b4a3210", 6_000)],
            &mut rep,
        );
        let (stats3, ckpt_path3) = restarted.poll_once(&mut sink, 13_000).unwrap();
        assert_eq!(stats3.records_ingested, 1);
        assert!(stats3.checkpoint_updated);
        assert!(ckpt_path3.is_some());
        assert_eq!(received.lock().unwrap().len(), 3);
        assert_eq!(received.lock().unwrap()[2].seq, 5);

        let ckpt2 = read_checkpoint(root, DEFAULT_COLLECTOR_CHECKPOINT_PATH)
            .unwrap()
            .unwrap();
        assert_eq!(ckpt2.get(rel).unwrap().frame_seq, Some(5));
    }

    #[test]
    fn init_collector_dir_and_status_roundtrip() {
        let tmp = TempDir::new("init-status");
        let root = tmp.path();

        // Status before init returns a helpful error.
        assert!(collector_status(root, DEFAULT_COLLECTOR_CHECKPOINT_PATH).is_err());

        // Init with initial invite.
        let init = init_collector_dir(root, true, Some(60_000), Some("ops")).unwrap();
        assert_eq!(init.board_fp.len(), 8);
        assert_eq!(init.device_id.len(), 64);
        assert!(init.invite_link.as_deref().unwrap().starts_with("inv1."));
        assert!(init.invite_id.is_some());

        // Idempotent re-init preserves the same board_fp and device_id.
        let init2 = init_collector_dir(root, false, None, None).unwrap();
        assert_eq!(init2.board_fp, init.board_fp);
        assert_eq!(init2.device_id, init.device_id);
        assert!(init2.invite_link.is_none());

        let status = collector_status(root, DEFAULT_COLLECTOR_CHECKPOINT_PATH).unwrap();
        assert_eq!(status.board_fp, init.board_fp);
        assert_eq!(status.device_id, init.device_id);
        assert!(!status.running);
        assert_eq!(status.segments, 0);
        assert_eq!(status.live_invites, 1);
        assert_eq!(status.authorized_members, 1);
        assert!(!status.checkpoint_present);
    }

    #[test]
    fn init_collector_dir_if_needed_is_idempotent() {
        let tmp = TempDir::new("auto-init");
        let root = tmp.path();

        let first = init_collector_dir_if_needed(root, false, None, Some("ops")).unwrap();
        assert!(first.initialized_new);
        assert_eq!(first.board_fp.len(), 8);
        assert_eq!(first.device_id.len(), 64);
        assert!(first.invite_link.is_none());

        // Capture host + device bytes to verify second call does not mutate them.
        let host_path = root.join(".riftpipe-host.v2");
        let device_path = root.join(".device");
        let host_bytes = std::fs::read(&host_path).unwrap();
        let device_bytes = std::fs::read(&device_path).unwrap();

        // Even if create_invite=true is passed on an existing dir, it must not mutate state.
        let second = init_collector_dir_if_needed(root, true, Some(60_000), Some("ops")).unwrap();
        assert!(!second.initialized_new);
        assert_eq!(second.board_fp, first.board_fp);
        assert_eq!(second.device_id, first.device_id);
        assert!(second.invite_link.is_none());
        assert_eq!(std::fs::read(&host_path).unwrap(), host_bytes);
        assert_eq!(std::fs::read(&device_path).unwrap(), device_bytes);
    }

    async fn http_get(addr: SocketAddr, path: &str) -> (u16, String) {
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").expect("http separator");
        let status_line = head.lines().next().expect("status line");
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .expect("status code")
            .parse()
            .unwrap();
        (code, body.to_string())
    }

    #[tokio::test]
    async fn health_server_livez_readyz_healthz_and_404() {
        let (stats_tx, stats_rx) = watch::channel(CollectorRuntimeStats::default());
        let ready = Arc::new(AtomicBool::new(false));

        let (addr, handle) = spawn_collector_health_server(
            "127.0.0.1:0".parse().unwrap(),
            stats_rx,
            Arc::clone(&ready),
        )
        .await
        .unwrap();

        // /livez is always 200 OK.
        let (code, body) = http_get(addr, "/livez").await;
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["status"], "ok");

        // /readyz is 503 before ready=true.
        let (code, body) = http_get(addr, "/readyz").await;
        assert_eq!(code, 503);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ready"], false);

        // /readyz transitions to 200 once ready=true and no last_error.
        ready.store(true, Ordering::Release);
        let (code, body) = http_get(addr, "/readyz").await;
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ready"], true);

        // /healthz returns 200 with runtime counters.
        let _ = stats_tx.send(CollectorRuntimeStats {
            records_ingested: 12,
            malformed_skipped: 1,
            ingest_errors: 0,
            checkpoint_writes: 3,
            last_error: None,
        });
        let (code, body) = http_get(addr, "/healthz").await;
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ready"], true);
        assert_eq!(v["records_ingested"], 12);
        assert_eq!(v["malformed_skipped"], 1);
        assert_eq!(v["checkpoint_writes"], 3);
        assert_eq!(v["ingest_errors"], 0);
        assert!(v["last_error"].is_null());

        // /readyz and /healthz return 503 when last_error is present.
        let _ = stats_tx.send(CollectorRuntimeStats {
            records_ingested: 12,
            malformed_skipped: 1,
            ingest_errors: 1,
            checkpoint_writes: 3,
            last_error: Some("db timeout".into()),
        });
        let (code, _) = http_get(addr, "/readyz").await;
        assert_eq!(code, 503);
        let (code, body) = http_get(addr, "/healthz").await;
        assert_eq!(code, 503);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["ready"], false);
        assert_eq!(v["last_error"], "db timeout");

        // Unknown path -> 404.
        let (code, _) = http_get(addr, "/nope").await;
        assert_eq!(code, 404);

        handle.shutdown().await;
    }
}
