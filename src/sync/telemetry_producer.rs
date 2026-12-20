//! Native opt-in telemetry manifest helpers, sealed ticket storage, and
//! [`TelemetryProducer`] driver (`docs/telemetry.md` §2.2, §2.3, §3).
//!
//! Security & isolation invariants:
//! - Telemetry is strictly opt-in (`BoardEntry::telemetry == false` by default).
//! - The producer verifies `<board_dir>/riftpipe-telemetry.json` against the main
//!   board's `TrustLog` (`Role::Admin` + Ed25519 signature + matching `board_fp`)
//!   before starting and periodically while running.
//! - Telemetry WAL files live in `<board_dir>/.riftpipe-telemetry/tree/` (a dot-dir
//!   ignored by the main board's `TreePeer`) and sync over the separate `Restricted`
//!   telemetry topic using `SyncMode::scoped(["checkpoints/"], ["metrics/<board-fp>/<device-id>/"])`.
//! - The obtained telemetry `TicketV2` is stored sealed at
//!   `<board_dir>/.riftpipe-telemetry/ticket` via [`crate::security::secrets`].

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use riftpipe_core::security::auth_session::{AuthConfig, AuthSession};
use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role};
use riftpipe_core::sync::board_meta::topic_fingerprint;
use riftpipe_core::sync::telemetry_manifest::{
    TelemetryManifest, TelemetryManifestError, TELEMETRY_MANIFEST_FILENAME,
};

use crate::security::auth_store;
use crate::security::secrets::{read_secret_file, write_secret_file_verified};

/// Hidden per-board directory holding isolated telemetry state (never synced by main board).
pub const TELEMETRY_DIR_NAME: &str = ".riftpipe-telemetry";

/// Sealed telemetry topic ticket file inside [`TELEMETRY_DIR_NAME`].
pub const TELEMETRY_TICKET_FILE: &str = "ticket";

/// Isolated telemetry sync working tree inside [`TELEMETRY_DIR_NAME`].
pub const TELEMETRY_TREE_DIR: &str = "tree";

/// Default relative checkpoint file synced back from the telemetry collector.
pub const DEFAULT_TELEMETRY_CHECKPOINT_PATH: &str = "checkpoints/aggregator.json";

/// `<board_dir>/.riftpipe-telemetry`.
pub fn telemetry_dir(board_dir: &Path) -> PathBuf {
    board_dir.join(TELEMETRY_DIR_NAME)
}

/// `<board_dir>/.riftpipe-telemetry/tree`.
pub fn telemetry_tree_dir(board_dir: &Path) -> PathBuf {
    telemetry_dir(board_dir).join(TELEMETRY_TREE_DIR)
}

/// `<board_dir>/.riftpipe-telemetry/ticket`.
pub fn telemetry_ticket_path(board_dir: &Path) -> PathBuf {
    telemetry_dir(board_dir).join(TELEMETRY_TICKET_FILE)
}

/// `<board_dir>/riftpipe-telemetry.json`.
pub fn manifest_path(board_dir: &Path) -> PathBuf {
    board_dir.join(TELEMETRY_MANIFEST_FILENAME)
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Persist the obtained telemetry `TicketV2` sealed under the device master key (mode 0600).
pub fn save_telemetry_ticket(board_dir: &Path, ticket: &str) -> io::Result<()> {
    let trimmed = ticket.trim();
    if trimmed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "telemetry ticket must not be empty",
        ));
    }
    let dir = telemetry_dir(board_dir);
    ensure_private_dir(&dir)?;
    write_secret_file_verified(&telemetry_ticket_path(board_dir), trimmed.as_bytes(), true)
}

/// Read and unseal the stored telemetry `TicketV2`; `Ok(None)` if not present.
pub fn load_telemetry_ticket(board_dir: &Path) -> io::Result<Option<String>> {
    let path = telemetry_ticket_path(board_dir);
    let Some(plain) = read_secret_file(&path)? else {
        return Ok(None);
    };
    let text = String::from_utf8(plain).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: telemetry ticket is not valid UTF-8", path.display()),
        )
    })?;
    Ok(Some(text.trim().to_string()))
}

/// Delete the stored sealed telemetry ticket; returns `Ok(true)` if a file was removed.
pub fn remove_telemetry_ticket(board_dir: &Path) -> io::Result<bool> {
    match std::fs::remove_file(telemetry_ticket_path(board_dir)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Read and parse `<board_dir>/riftpipe-telemetry.json`; `Ok(None)` if absent.
pub fn read_manifest(board_dir: &Path) -> io::Result<Option<TelemetryManifest>> {
    let path = manifest_path(board_dir);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let manifest: TelemetryManifest = serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: invalid telemetry manifest: {e}", path.display()),
        )
    })?;
    Ok(Some(manifest))
}

/// Atomically write `<board_dir>/riftpipe-telemetry.json` via a dot-prefixed temp file + rename.
pub fn write_manifest(board_dir: &Path, manifest: &TelemetryManifest) -> io::Result<PathBuf> {
    let path = manifest_path(board_dir);
    let mut bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');
    let tmp = board_dir.join(format!(
        ".{TELEMETRY_MANIFEST_FILENAME}.{}-{:016x}.tmp",
        std::process::id(),
        rand::random::<u64>()
    ));
    if let Err(e) = std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, &path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(path)
}

/// Remove `<board_dir>/riftpipe-telemetry.json`; returns `Ok(true)` if removed.
pub fn remove_manifest(board_dir: &Path) -> io::Result<bool> {
    match std::fs::remove_file(manifest_path(board_dir)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn clone_device_key(key: &DeviceKey) -> DeviceKey {
    DeviceKey::from_seed(&key.seed())
}

/// Load a board's persisted [`AuthSession`] (including its verified [`TrustLog`]) from
/// `<board_dir>/.riftpipe-sync/<topic>/auth.state`.
pub fn load_board_auth_session(
    board_dir: &Path,
    binding: BoardBinding,
    key: &DeviceKey,
) -> Result<AuthSession, String> {
    let mut auth = AuthSession::new(AuthConfig::native());
    auth.set_identity(clone_device_key(key), false, None);
    let _ = auth.set_board(binding);
    let path = auth_store::auth_path(board_dir, &binding.topic);
    match auth_store::load(&path, &binding.topic, key) {
        auth_store::Loaded::Absent => Ok(auth),
        auth_store::Loaded::Found(state) => {
            auth.restore_state(state);
            Ok(auth)
        }
        auth_store::Loaded::Corrupt(why) => {
            Err(format!("existing auth.state could not be loaded: {why}"))
        }
    }
}

/// Outcome of verifying `<board_dir>/riftpipe-telemetry.json` against the main board's `TrustLog`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedManifest {
    /// No `riftpipe-telemetry.json` file exists in `board_dir`.
    Absent,
    /// Manifest exists and verifies, but `collector_invite` is `None` (Admin cleared/unconfigured).
    Unconfigured(TelemetryManifest),
    /// Manifest exists, verifies against an active `Role::Admin`, and carries a valid invite.
    Active(TelemetryManifest),
}

/// Read and verify `<board_dir>/riftpipe-telemetry.json` against the main board's `TrustLog`.
pub fn verify_board_manifest(
    board_dir: &Path,
    binding: BoardBinding,
    key: &DeviceKey,
) -> Result<VerifiedManifest, String> {
    let manifest = match read_manifest(board_dir) {
        Ok(Some(m)) => m,
        Ok(None) => return Ok(VerifiedManifest::Absent),
        Err(e) => return Err(e.to_string()),
    };
    let auth = load_board_auth_session(board_dir, binding, key)?;
    let expected_fp = topic_fingerprint(&binding.topic);
    manifest
        .verify(&expected_fp, auth.trust())
        .map_err(|e: TelemetryManifestError| e.to_string())?;
    if manifest.collector_invite.is_none() {
        Ok(VerifiedManifest::Unconfigured(manifest))
    } else {
        Ok(VerifiedManifest::Active(manifest))
    }
}

/// Sign and atomically write `<board_dir>/riftpipe-telemetry.json` as a board `Admin`.
///
/// Pass `collector_invite = None` to unconfigure telemetry cleanly (`"collector_invite": null`).
pub fn configure_board_manifest(
    board_dir: &Path,
    binding: BoardBinding,
    key: &DeviceKey,
    collector_invite: Option<String>,
    collector_label: Option<String>,
    interval_ms: Option<u64>,
    now_ms: u64,
) -> Result<TelemetryManifest, String> {
    let auth = load_board_auth_session(board_dir, binding, key)?;
    if auth.trust().role(&key.id()) != Some(Role::Admin) {
        return Err(
            "this device is not an active Admin in the board's TrustLog (cannot sign riftpipe-telemetry.json)"
                .to_string(),
        );
    }
    let board_fp = topic_fingerprint(&binding.topic);
    let manifest = TelemetryManifest::sign(
        key,
        &board_fp,
        collector_invite,
        collector_label,
        interval_ms.unwrap_or(riftpipe_core::sync::telemetry_manifest::TELEMETRY_DEFAULT_INTERVAL_MS),
        now_ms,
    )
    .map_err(|e| e.to_string())?;
    manifest
        .verify(&board_fp, auth.trust())
        .map_err(|e| e.to_string())?;
    write_manifest(board_dir, &manifest).map_err(|e| e.to_string())?;
    Ok(manifest)
}

/// Format Unix epoch milliseconds as a UTC calendar date `YYYY-MM-DD`.
pub fn format_utc_date(now_ms: u64) -> String {
    let days = (now_ms / 86_400_000) as i64;
    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Local telemetry WAL summary for `riftpipe boards telemetry status`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalTelemetryWalSummary {
    pub segments: usize,
    pub bytes: u64,
    pub checkpoint_present: bool,
    pub checkpoint_committed_paths: usize,
}

/// Inspect local telemetry WAL files and collector checkpoint under `board_dir`.
pub fn inspect_local_telemetry_wal(board_dir: &Path) -> io::Result<LocalTelemetryWalSummary> {
    let tree_dir = telemetry_tree_dir(board_dir);
    let segments = crate::file_types::wal::segments::discover_wal_segments(&tree_dir, "metrics")?;
    let bytes: u64 = segments.iter().map(|s| s.size_bytes).sum();
    let ckpt = crate::sync::checkpoint::read_checkpoint(&tree_dir, DEFAULT_TELEMETRY_CHECKPOINT_PATH)
        .ok()
        .flatten();
    Ok(LocalTelemetryWalSummary {
        segments: segments.len(),
        bytes,
        checkpoint_present: ckpt.is_some(),
        checkpoint_committed_paths: ckpt.map_or(0, |c| c.paths.len()),
    })
}

/// Append one telemetry snapshot payload into the active daily `.wal` segment under
/// `tree_dir`/`wal_prefix`, maintaining causal `Replica` state per segment path.
///
/// Returns `(rel_path, abs_path)`.
pub fn append_telemetry_wal_frame(
    tree_dir: &Path,
    wal_prefix: &str,
    writer: &str,
    today_utc: &str,
    max_segment_bytes: u64,
    payload: Vec<u8>,
    replicas: &mut BTreeMap<String, riftpipe_core::file_types::wal::Replica>,
) -> io::Result<(String, PathBuf)> {
    use crate::file_types::wal::segments::{append_wal_line, select_active_wal_segment};
    use riftpipe_core::file_types::wal::{encode_line, parse_lines, Replica};

    let rel_path = select_active_wal_segment(tree_dir, wal_prefix, today_utc, max_segment_bytes)?;
    let abs_path = tree_dir.join(&rel_path);

    let replica = match replicas.entry(rel_path.clone()) {
        std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
        std::collections::btree_map::Entry::Vacant(e) => {
            let mut r = Replica::new();
            if let Ok(existing) = std::fs::read_to_string(&abs_path) {
                for frame in parse_lines(&existing).frames {
                    r.add(frame);
                }
            }
            e.insert(r)
        }
    };

    let frame = replica.append(writer, payload);
    let line = encode_line(&frame);
    append_wal_line(&abs_path, &line)?;
    Ok((rel_path, abs_path))
}

#[cfg(feature = "mesh")]
mod driver {
    use super::*;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use riftpipe_core::file_types::wal::segments::{
        plan_wal_retention, wal_telemetry_stats, DEFAULT_LOCAL_WAL_CAP_BYTES,
        DEFAULT_WAL_SEGMENT_MAX_BYTES,
    };
    use riftpipe_core::file_types::wal::Replica;
    use riftpipe_core::sync::telemetry::SyncTelemetrySnapshot;
    use riftpipe_core::sync::telemetry_manifest::{
        device_id_short, telemetry_wal_prefix, TelemetrySampler,
    };
    use tokio::sync::{mpsc, oneshot, watch};
    use tokio::time::{interval, MissedTickBehavior};

    use crate::file_types::wal::segments::discover_wal_segment_entries;
    use crate::net::rendezvous::DiscoveryConfig;
    use crate::sync::checkpoint::read_checkpoint;
    use crate::sync::mesh::{confirm_channel, decode_ticket, join_and_run_with_opts, RunOpts};
    use crate::sync::tree::TreePeer;

    /// Configuration for [`TelemetryProducer`].
    pub struct TelemetryProducerConfig {
        /// Main board directory (holds `riftpipe-telemetry.json`, `.riftpipe-sync/<topic>/auth.state`,
        /// and `.riftpipe-telemetry/`).
        pub board_dir: PathBuf,
        /// Main board binding (topic + optional v2 creator) for `TrustLog` verification and `board_fp`.
        pub board_binding: BoardBinding,
        /// Local device signing key (same key as main board `.device` and collector approval).
        pub device_key: DeviceKey,
        /// Unsealed telemetry board ticket (`t2.…` or legacy hex ticket).
        pub telemetry_ticket: String,
        /// Discovery configuration for the telemetry topic mesh session.
        pub discovery: DiscoveryConfig,
        /// Local telemetry WAL retention cap in bytes (default: `DEFAULT_LOCAL_WAL_CAP_BYTES` = 1 GiB).
        pub cap_bytes: u64,
        /// Max bytes per daily `.wal` segment before rolling over (default: 256 KiB).
        pub max_segment_bytes: u64,
        /// Checkpoint relative path inside the telemetry tree (default: `checkpoints/aggregator.json`).
        pub checkpoint_rel_path: String,
        /// How often to re-verify `riftpipe-telemetry.json` and main-board `TrustLog`.
        pub manifest_check_interval: Duration,
        /// How often to evaluate `TelemetrySampler` and retention even without new incoming snapshots.
        pub tick_interval: Duration,
    }

    impl TelemetryProducerConfig {
        pub fn new(
            board_dir: PathBuf,
            board_binding: BoardBinding,
            device_key: DeviceKey,
            telemetry_ticket: String,
            discovery: DiscoveryConfig,
        ) -> Self {
            Self {
                board_dir,
                board_binding,
                device_key,
                telemetry_ticket,
                discovery,
                cap_bytes: DEFAULT_LOCAL_WAL_CAP_BYTES,
                max_segment_bytes: DEFAULT_WAL_SEGMENT_MAX_BYTES,
                checkpoint_rel_path: DEFAULT_TELEMETRY_CHECKPOINT_PATH.to_string(),
                manifest_check_interval: Duration::from_secs(5),
                tick_interval: Duration::from_secs(1),
            }
        }
    }

    /// Why [`TelemetryProducer::run`] stopped cleanly.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum TelemetryStopReason {
        /// Shutdown signal received or upstream `snapshot_rx` closed.
        Shutdown,
        /// `<board_dir>/riftpipe-telemetry.json` was absent, cleared (`collector_invite: null`),
        /// invalid, or its signing Admin was revoked in the main board's `TrustLog`.
        ManifestInvalidated(String),
        /// Underlying telemetry mesh session exited cleanly.
        MeshEnded,
    }

    /// Opt-in per-board telemetry producer driver (`docs/telemetry.md` §3).
    pub struct TelemetryProducer;

    fn unix_now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }

    impl TelemetryProducer {
        /// Run the telemetry producer until `shutdown` fires, `snapshot_rx` closes,
        /// or `<board_dir>/riftpipe-telemetry.json` is removed/unconfigured/revoked.
        pub async fn run(
            config: TelemetryProducerConfig,
            mut snapshot_rx: watch::Receiver<SyncTelemetrySnapshot>,
            mut shutdown: oneshot::Receiver<()>,
        ) -> crate::net::Result<TelemetryStopReason> {
            let manifest = match verify_board_manifest(
                &config.board_dir,
                config.board_binding,
                &config.device_key,
            ) {
                Ok(VerifiedManifest::Active(m)) => m,
                Ok(VerifiedManifest::Absent) => {
                    return Ok(TelemetryStopReason::ManifestInvalidated(
                        "riftpipe-telemetry.json is absent".to_string(),
                    ));
                }
                Ok(VerifiedManifest::Unconfigured(_)) => {
                    return Ok(TelemetryStopReason::ManifestInvalidated(
                        "riftpipe-telemetry.json has collector_invite = null".to_string(),
                    ));
                }
                Err(why) => {
                    return Ok(TelemetryStopReason::ManifestInvalidated(why));
                }
            };

            let decoded = decode_ticket(&config.telemetry_ticket).ok_or_else(|| {
                crate::net::anyerr("invalid stored telemetry ticket (expected t2. or legacy hex)")
            })?;

            let board_fp = topic_fingerprint(&config.board_binding.topic);
            let dev_short = device_id_short(&config.device_key.id());
            let wal_prefix = telemetry_wal_prefix(&board_fp, &dev_short);
            let outbound_prefix = format!("{wal_prefix}/");

            let tel_dir = telemetry_dir(&config.board_dir);
            ensure_private_dir(&tel_dir)?;
            let tree_dir = telemetry_tree_dir(&config.board_dir);
            std::fs::create_dir_all(&tree_dir)?;

            let mut peer = TreePeer::new();
            peer.lock_mesh_tree(&tree_dir)?;
            peer.set_board(BoardBinding::from_secret(&decoded.board));
            peer.lock_recovery_namespace(&tree_dir)?;
            peer.set_identity(clone_device_key(&config.device_key), false);
            let _ = peer.restore_auth(&tree_dir);
            peer.recover_auth(&tree_dir)?;

            let (watch_tx, watch_rx) = mpsc::unbounded_channel();
            let (wal_evict_tx, wal_evict_rx) = mpsc::unbounded_channel();
            let (confirm_tx, confirm_rx) = confirm_channel();
            let (mesh_stop_tx, mesh_stop_rx) = oneshot::channel();

            let run_opts = RunOpts::scoped(["checkpoints/"], [outbound_prefix.as_str()])
                .with_watch(watch_rx)
                .with_poll(false)
                .with_confirm(confirm_tx)
                .with_wal_evict(wal_evict_rx)
                .with_shutdown(mesh_stop_rx);

            let mesh_tree_dir = tree_dir.clone();
            let mesh_discovery = config.discovery.clone();
            let mut mesh_task = tokio::spawn(async move {
                join_and_run_with_opts(
                    decoded.board,
                    decoded.addr,
                    mesh_discovery,
                    &mesh_tree_dir,
                    &mut peer,
                    run_opts,
                )
                .await
            });

            let mut sampler = TelemetrySampler::new(manifest.clamped_interval_ms());
            let mut replicas: BTreeMap<String, Replica> = BTreeMap::new();
            let mut active_rel_path: Option<String> = None;
            let mut pruned_total: u64 = 0;
            let mut pruned_unconfirmed_total: u64 = 0;
            let mut latest_snap: Option<SyncTelemetrySnapshot> = {
                let initial = snapshot_rx.borrow().clone();
                (initial.ts_ms > 0 || !initial.board_fp.is_empty()).then_some(initial)
            };

            let mut tick = interval(config.tick_interval.max(Duration::from_millis(50)));
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut manifest_tick =
                interval(config.manifest_check_interval.max(Duration::from_millis(100)));
            manifest_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

            let emit_if_due = |snap: &SyncTelemetrySnapshot,
                                   sampler: &mut TelemetrySampler,
                                   replicas: &mut BTreeMap<String, Replica>,
                                   active_rel_path: &mut Option<String>,
                                   pruned_total: &mut u64,
                                   pruned_unconfirmed_total: &mut u64| {
                let now_ms = unix_now_ms();
                let Some(kind) = sampler.should_emit(snap, now_ms) else {
                    return;
                };
                let today_utc = format_utc_date(now_ms);
                let confirm = confirm_rx.borrow().clone();
                let confirm_opt = (!confirm.peers.is_empty()).then_some(&confirm);
                let ckpt = read_checkpoint(&tree_dir, &config.checkpoint_rel_path)
                    .ok()
                    .flatten();

                // Plan and execute local-only retention before computing WAL stats.
                let mut entries =
                    discover_wal_segment_entries(&tree_dir, &wal_prefix).unwrap_or_default();
                let plan = plan_wal_retention(
                    &entries,
                    &today_utc,
                    config.cap_bytes,
                    active_rel_path.as_deref(),
                    confirm_opt,
                    ckpt.as_ref(),
                );
                if !plan.evictions.is_empty() {
                    let evicted_paths: std::collections::HashSet<&str> =
                        plan.evictions.iter().map(|e| e.path.as_str()).collect();
                    for ev in &plan.evictions {
                        let _ = wal_evict_tx.send(ev.path.clone());
                        replicas.remove(&ev.path);
                        *pruned_total += 1;
                        if ev.reason.is_unconfirmed() {
                            *pruned_unconfirmed_total += 1;
                        }
                    }
                    entries.retain(|e| !evicted_paths.contains(e.path.as_str()));
                }

                let wal_stats = wal_telemetry_stats(
                    &entries,
                    confirm_opt,
                    ckpt.as_ref(),
                    config.cap_bytes,
                    *pruned_total,
                    *pruned_unconfirmed_total,
                );

                let mut out_snap = snap.clone();
                out_snap.kind = kind;
                out_snap.ts_ms = now_ms;
                out_snap.board_fp = board_fp.clone();
                out_snap.device_id = dev_short.clone();
                out_snap.wal = Some(wal_stats);

                let Ok(payload) = serde_json::to_vec(&out_snap) else {
                    return;
                };
                match append_telemetry_wal_frame(
                    &tree_dir,
                    &wal_prefix,
                    &dev_short,
                    &today_utc,
                    config.max_segment_bytes,
                    payload,
                    replicas,
                ) {
                    Ok((rel, abs)) => {
                        *active_rel_path = Some(rel);
                        let _ = watch_tx.send(abs);
                    }
                    Err(e) => {
                        eprintln!("[telemetry] failed to append WAL frame: {e}");
                    }
                }
            };

            let stop_reason = loop {
                tokio::select! {
                    _ = &mut shutdown => {
                        break TelemetryStopReason::Shutdown;
                    }
                    res = &mut mesh_task => {
                        match res {
                            Ok(Ok(())) => return Ok(TelemetryStopReason::MeshEnded),
                            Ok(Err(e)) => return Err(e),
                            Err(e) => return Err(crate::net::anyerr(format!("telemetry mesh task panicked: {e}"))),
                        }
                    }
                    changed = snapshot_rx.changed() => {
                        if changed.is_err() {
                            break TelemetryStopReason::Shutdown;
                        }
                        let snap = snapshot_rx.borrow_and_update().clone();
                        emit_if_due(
                            &snap,
                            &mut sampler,
                            &mut replicas,
                            &mut active_rel_path,
                            &mut pruned_total,
                            &mut pruned_unconfirmed_total,
                        );
                        latest_snap = Some(snap);
                    }
                    _ = tick.tick() => {
                        if let Some(ref snap) = latest_snap {
                            emit_if_due(
                                snap,
                                &mut sampler,
                                &mut replicas,
                                &mut active_rel_path,
                                &mut pruned_total,
                                &mut pruned_unconfirmed_total,
                            );
                        }
                    }
                    _ = manifest_tick.tick() => {
                        match verify_board_manifest(&config.board_dir, config.board_binding, &config.device_key) {
                            Ok(VerifiedManifest::Active(m)) => {
                                sampler.set_interval_ms(m.clamped_interval_ms());
                            }
                            Ok(VerifiedManifest::Absent) => {
                                break TelemetryStopReason::ManifestInvalidated(
                                    "riftpipe-telemetry.json removed".to_string(),
                                );
                            }
                            Ok(VerifiedManifest::Unconfigured(_)) => {
                                break TelemetryStopReason::ManifestInvalidated(
                                    "riftpipe-telemetry.json unconfigured (collector_invite = null)".to_string(),
                                );
                            }
                            Err(why) => {
                                break TelemetryStopReason::ManifestInvalidated(why);
                            }
                        }
                    }
                }
            };

            let _ = mesh_stop_tx.send(());
            let _ = tokio::time::timeout(Duration::from_secs(5), mesh_task).await;
            Ok(stop_reason)
        }
    }
}

#[cfg(feature = "mesh")]
pub use driver::{TelemetryProducer, TelemetryProducerConfig, TelemetryStopReason};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TEST_ENV_LOCK;
    use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role};

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "riftpipe-telemetry-prod-{tag}-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn format_utc_date_known_epochs() {
        assert_eq!(format_utc_date(0), "1970-01-01");
        assert_eq!(format_utc_date(1_766_000_000_000), "2025-12-17");
        assert_eq!(format_utc_date(1_709_164_800_000), "2024-02-29");
    }

    #[test]
    fn sealed_ticket_round_trip_and_remove() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = temp_dir("ticket-cfg");
        let board = temp_dir("ticket-board");
        std::env::set_var("RIFTPIPE_CONFIG_DIR", &cfg);
        std::env::set_var("RIFTPIPE_KEYSTORE", "file");

        assert_eq!(load_telemetry_ticket(&board).unwrap(), None);
        save_telemetry_ticket(&board, "t2.example-ticket-body").unwrap();

        // Raw file on disk must be sealed (never plaintext).
        let raw = std::fs::read_to_string(telemetry_ticket_path(&board)).unwrap();
        assert!(raw.starts_with(crate::security::secrets::SEALED_PREFIX));
        assert!(!raw.contains("t2.example-ticket-body"));

        assert_eq!(
            load_telemetry_ticket(&board).unwrap().as_deref(),
            Some("t2.example-ticket-body")
        );
        assert!(remove_telemetry_ticket(&board).unwrap());
        assert!(!remove_telemetry_ticket(&board).unwrap());
        assert_eq!(load_telemetry_ticket(&board).unwrap(), None);

        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&board);
    }

    #[test]
    fn configure_verify_and_unconfigure_manifest_with_trust_log() {
        let board = temp_dir("manifest-trust");
        let topic = [0x42u8; 32];
        let binding = BoardBinding::legacy(topic);
        let admin = DeviceKey::from_seed(&[1u8; 32]);
        let member = DeviceKey::from_seed(&[2u8; 32]);

        let genesis = admin.genesis();
        let grant_member = admin.grant(member.id(), Role::Member, [1u8; 16]);
        let path = auth_store::auth_path(&board, &topic);
        auth_store::save(&path, &topic, &admin, &[genesis.clone(), grant_member.clone()], &[])
            .unwrap();
        // Also persist for member's own key check.
        let member_board = temp_dir("manifest-trust-member");
        let mpath = auth_store::auth_path(&member_board, &topic);
        auth_store::save(&mpath, &topic, &member, &[genesis, grant_member], &[]).unwrap();

        // Non-admin cannot configure.
        assert!(configure_board_manifest(
            &member_board,
            binding,
            &member,
            Some("inv1.a.b.1".to_string()),
            None,
            None,
            1_000,
        )
        .is_err());

        // Absent before configure.
        assert_eq!(
            verify_board_manifest(&board, binding, &admin).unwrap(),
            VerifiedManifest::Absent
        );

        // Admin configures with a valid InviteLink.
        let invite = riftpipe_core::security::invite::InviteLink::generate(
            [7u8; 16],
            2_000,
            60_000,
        )
        .encode();
        let m = configure_board_manifest(
            &board,
            binding,
            &admin,
            Some(invite.clone()),
            Some("homeserver".to_string()),
            Some(15_000),
            2_000,
        )
        .unwrap();
        assert_eq!(
            verify_board_manifest(&board, binding, &admin).unwrap(),
            VerifiedManifest::Active(m)
        );

        // Unconfigure writes collector_invite = null and verifies as Unconfigured.
        let cleared =
            configure_board_manifest(&board, binding, &admin, None, None, None, 3_000).unwrap();
        assert_eq!(
            verify_board_manifest(&board, binding, &admin).unwrap(),
            VerifiedManifest::Unconfigured(cleared)
        );

        let _ = std::fs::remove_dir_all(&board);
        let _ = std::fs::remove_dir_all(&member_board);
    }
}
