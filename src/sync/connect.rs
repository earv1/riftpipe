//! Reusable mesh/signaling connect session driver (`run_connect_accept` and `run_connect_dial`).
//!
//! Shared between the `riftpipe` CLI (`connect` / `host`) and downstream board runners
//! (`riftboard`). Owns layout resolution, path-filter construction, device-linking auth setup,
//! ticket sidecar persistence/announcement, progress reporting, `--once` convergence exit,
//! and optional WebRTC signaling fallback.

use std::path::{Path, PathBuf};
use std::time::Duration;

use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::BoardBinding;
use riftpipe_core::security::ticket::is_prefixed_link;
use riftpipe_core::sync::filter::PathFilterConfig;
use riftpipe_core::sync::progress::TransferDirection;
use riftpipe_core::sync::telemetry::{ConnKind, SyncTelemetrySnapshot};
use riftpipe_core::sync::{PathFilter, SyncProgressSnapshot};

use crate::net::rendezvous::DiscoveryConfig;
use crate::net::{anyerr, Result};
use crate::security::secrets::{is_sealed_dir, write_secret_file};
use crate::sync::layout::{ContentTarget, StateLayout};
use crate::sync::{mesh, parse_hex32, tree, wait_converged, ConvergeOpts};

/// Options for [`run_connect_accept`] and [`run_connect_dial`].
#[derive(Clone, Debug, Default)]
pub struct ConnectOptions {
    /// Optional manifest path (`--manifest <path>`).
    pub manifest: Option<PathBuf>,
    /// Optional metrics sidecar path (`--metrics <path>`).
    pub metrics: Option<PathBuf>,
    /// Optional WebRTC signaling URL (`--signal ws://…`).
    pub signal: Option<String>,
    /// Device-linking auth (mesh): sign our writes and reject unsigned/
    /// unauthorized ones. Identity persists in `<dir>/.device`.
    pub restricted: bool,
    /// Founder only: hex device ids to authorize (as Members) at startup.
    pub grant: Vec<String>,
    /// `--restricted` joiner only: display name on the broadcast join request.
    pub name: Option<String>,
    /// `connect --accept` only: forget `<dir>/.riftpipe-host` and mint a new
    /// identity + board secret (a new link), instead of resuming the old board.
    pub new_board: bool,
    /// `connect --accept` only: the general-access mode to set at startup (implies auth).
    pub access: Option<String>,
    /// Discovery configuration (`--discovery`, `--pkarr-relay`, `--direct-dht`).
    pub discovery: DiscoveryConfig,
    /// `connect --accept` only: also print the ticket to stderr. Off by default: the
    /// ticket carries the board secret, and stderr ends up in logs (`<dir>.ticket` has it).
    pub print_ticket: bool,
    /// Optional external state directory (`--state-dir <path>`), separating riftpipe's
    /// machine-local state from the synced content directory/file.
    pub state_dir: Option<PathBuf>,
    /// Explicitly treat the target path as a single file (`--file`).
    pub file: bool,
    /// Repeatable glob patterns to include even if ignored (`--include <glob>`).
    pub include: Vec<String>,
    /// Repeatable glob patterns to exclude from sync (`--exclude <glob>`).
    pub exclude: Vec<String>,
    /// Disable built-in default ignore rules (`--no-default-ignore`, alias `--include-ignored`).
    pub no_default_ignore: bool,
    /// `connect <ticket> <dir>`: sync until verified convergence, then exit 0 (`--once`).
    pub once: bool,
}

/// `riftpipe connect <target> <dir>`: tree-sync `dir` with a peer. `<target>`
/// resolves in order:
///
/// 1. a browser share **link** (anything with `#`) → the fragment after the
///    LAST `#` is the ticket, resolved by the rules below;
/// 2. a mesh ticket — hex(postcard(EndpointAddr)), what `connect --accept` prints
///    and a browser peer's share link carries → join its iroh-gossip mesh (same
///    topic + wire frames browsers and CLI hosts speak; no signaling server);
/// 3. anything else → a signaling connection-id (WebRTC via `--signal`).
pub async fn run_connect_dial(
    target: &str,
    path: &Path,
    opts: &ConnectOptions,
    stop: Option<tokio::sync::oneshot::Receiver<()>>,
    telemetry_tx: Option<tokio::sync::watch::Sender<SyncTelemetrySnapshot>>,
) -> Result<()> {
    // A share link carries the ticket in its URL fragment (after the LAST '#').
    let target = target.rsplit('#').next().unwrap_or(target);
    if let Some(decoded) = mesh::decode_ticket(target) {
        // Browser mesh path: join the board's sealed gossip swarm as a native
        // peer. The ticket's BoardSecret derives the topic + frame cipher.
        let layout = resolve_connect_layout(path, opts)?;
        let content_root = layout.content_root().to_path_buf();
        let state_dir = layout.state_dir().to_path_buf();
        let path_filter = build_path_filter(&content_root, opts);
        let (watcher, rx) = tree::watch_target_filtered(layout.target(), path_filter.clone());
        let mut peer = tree::TreePeer::new();
        peer.set_path_filter(path_filter.clone());
        if layout.is_external() || matches!(layout.target(), ContentTarget::File(_)) {
            peer.set_layout(layout.clone());
        }
        peer.lock_mesh_tree(&content_root)?;
        let binding = BoardBinding::from_secret(&decoded.board);
        apply_auth(&mut peer, &state_dir, opts, AuthRole::Joiner, binding)?;
        eprintln!(
            "[riftpipe] joining sealed board {} (host {}); syncing {}",
            mesh::board_fingerprint(&decoded.board),
            decoded.addr.id,
            content_root.display()
        );
        let (confirm_tx, mut confirm_rx) = mesh::confirm_channel();
        let (progress_tx, progress_rx) = mesh::progress_channel();
        let mut reporter_rx = progress_rx.clone();
        let reporter_task = tokio::spawn(async move {
            let mut last_line: Option<String> = None;
            loop {
                let snap = reporter_rx.borrow_and_update().clone();
                if let Some(line) = format_progress_line(&snap) {
                    if last_line.as_deref() != Some(line.as_str()) {
                        eprintln!("{line}");
                        last_line = Some(line);
                    }
                }
                if reporter_rx.changed().await.is_err() {
                    break;
                }
            }
        });
        let mut run_opts = mesh::RunOpts::new()
            .with_watch(rx)
            .with_poll(watcher.is_none())
            .with_path_filter(path_filter)
            .with_confirm(confirm_tx)
            .with_progress(progress_tx);
        if layout.is_external() {
            run_opts = run_opts.with_state_dir(state_dir);
        }
        if let Some(tx) = telemetry_tx {
            run_opts = run_opts.with_telemetry(tx);
        }
        #[cfg(feature = "server")]
        let allow_dev = crate::sync::wake_client::allow_dev_urls_from_env();
        #[cfg(not(feature = "server"))]
        let allow_dev = false;
        if let Some(hint) = decoded.server_hint(allow_dev) {
            run_opts = run_opts.with_server_hint(hint).with_fresh_invite(true);
        }
        let once_handle = if opts.once {
            let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
            let effective_shutdown = match stop {
                Some(ext_stop) => {
                    let (merged_tx, merged_rx) = tokio::sync::oneshot::channel();
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = ext_stop => {}
                            _ = stop_rx => {}
                        }
                        let _ = merged_tx.send(());
                    });
                    merged_rx
                }
                None => stop_rx,
            };
            run_opts = run_opts.with_shutdown(effective_shutdown);
            let mut once_progress_rx = progress_rx;
            Some(tokio::spawn(async move {
                let res = wait_converged(
                    &mut confirm_rx,
                    &mut once_progress_rx,
                    ConvergeOpts::default(),
                )
                .await;
                match &res {
                    Ok(final_snap) => {
                        eprintln!(
                            "[riftpipe] converged — ↑{} files ({}B) ↓{} files ({}B), exiting (--once)",
                            final_snap.files_sent,
                            final_snap.bytes_sent,
                            final_snap.files_received,
                            final_snap.bytes_received,
                        );
                    }
                    Err(e) => {
                        eprintln!("[riftpipe] --once failed: {e}");
                    }
                }
                let _ = stop_tx.send(());
                res
            }))
        } else {
            if let Some(stop) = stop {
                run_opts = run_opts.with_shutdown(stop);
            }
            None
        };
        let run_res = mesh::join_and_run_with_opts(
            decoded.board,
            decoded.addr,
            opts.discovery.clone(),
            &content_root,
            &mut peer,
            run_opts,
        )
        .await;
        reporter_task.abort();
        if let Some(handle) = once_handle {
            let once_res = handle.await;
            run_res?;
            match once_res {
                Ok(Ok(_)) => return Ok(()),
                Ok(Err(e)) => return Err(anyerr(e)),
                Err(e) => return Err(anyerr(e)),
            }
        }
        return run_res;
    }
    if is_prefixed_link(target) {
        return Err(anyerr("invalid or unsupported board ticket (t2./inv1.)"));
    }
    // Connection-id path (WebRTC via signaling). There's no iroh Endpoint here,
    // so the tmux metrics side-car (which needs one for `connection_kind`)
    // can't run — the session's byte totals are reported when it ends instead.
    #[cfg(feature = "webrtc")]
    {
        let signal = opts
            .signal
            .clone()
            .unwrap_or_else(|| "ws://127.0.0.1:9000".to_string());
        let counters = std::sync::Arc::new(crate::net::Counters::default());
        let dir = path.to_string_lossy();
        let res = match stop {
            Some(stop) => tokio::select! {
                r = tree::connect(&signal, target, &dir, counters.clone()) => r,
                _ = stop => Ok(()),
            },
            None => tree::connect(&signal, target, &dir, counters.clone()).await,
        };
        eprintln!(
            "[riftpipe] session ended — ↑{}B ↓{}B",
            counters.sent.load(std::sync::atomic::Ordering::Relaxed),
            counters.recv.load(std::sync::atomic::Ordering::Relaxed),
        );
        res
    }
    #[cfg(not(feature = "webrtc"))]
    {
        Err(anyerr(
            "WebRTC signaling connect requires the `webrtc` feature (recompile riftpipe with `--features webrtc`)",
        ))
    }
}

/// Which side configures auth: the board's host (founder) or a joiner.
#[derive(Clone, Copy)]
enum AuthRole {
    /// `connect --accept`; `resuming` = an existing `<dir>/.riftpipe-host` is resumed.
    Host { resuming: bool },
    /// `connect <ticket> <dir>`.
    Joiner,
}

/// Configure device-linking auth on a mesh `TreePeer` bound to `board` when
/// `--restricted` or `--access <mode>` is set: load/persist this device's identity, turn on signing +
/// enforcement, and restore the board's persisted trust log + epoch announces
/// (`<dir>/.riftpipe-sync/<board>/auth.state`). A host then checks it may resume
/// (`mesh::check_restricted_resume`), self-signs the genesis, and grants each
/// `--grant <hex>` device id as a Member unless the log already knows it, and moves
/// the general-access dial to `--access <mode>` if it differs. Prints
/// this device's id (share it to be granted). No-op otherwise.
fn apply_auth(
    peer: &mut tree::TreePeer,
    dir: &Path,
    opts: &ConnectOptions,
    role: AuthRole,
    binding: BoardBinding,
) -> Result<()> {
    use tree::{AuthRestore, StartupGrant};
    peer.set_board(binding);
    peer.lock_recovery_namespace(dir)?;
    let access = match opts.access.as_deref() {
        None => None,
        Some(s) => Some(
            AccessMode::parse(s)
                .ok_or_else(|| anyerr(format!("--access must be restricted, viewer or editor (got {s:?})")))?,
        ),
    };
    if !opts.restricted && access.is_none() {
        if opts.name.is_some() {
            eprintln!("[auth] --name only applies with --restricted (ignored)");
        }
        if matches!(role, AuthRole::Host { .. }) && binding.creator.is_some() {
            let key = mesh::load_or_create_device(dir)
                .map_err(|e| anyerr(format!("{}/.device: {e}", dir.display())))?;
            peer.set_identity(key, false);
            let _ = peer.restore_auth(dir);
        }
        return Ok(());
    }
    let key = mesh::load_or_create_device(dir)
        .map_err(|e| anyerr(format!("{}/.device: {e}", dir.display())))?;
    let id_hex: String = key.id().iter().map(|b| format!("{b:02x}")).collect();
    peer.set_identity(key, true);
    let genesis = peer
        .make_genesis(None)
        .ok_or_else(|| anyerr("missing identity or board binding"))?;
    let restore = peer.restore_auth(dir);
    if access.is_some() && matches!(role, AuthRole::Joiner) {
        eprintln!("[auth] --access only applies to the host (connect --accept); a joiner follows the board's setting — an Admin changes it with `riftpipe access <dir> <mode>`");
    }
    match (&restore, role) {
        (AuthRestore::Restored { trust, epochs }, _) => {
            eprintln!("[auth] restored {trust} trust entries and {epochs} epoch announces for this board")
        }
        (AuthRestore::Rejected(why), AuthRole::Joiner) => {
            eprintln!("[auth] ignoring the persisted trust log/epochs ({why}) — relearning them from the board")
        }
        _ => {}
    }
    if let AuthRole::Host { resuming } = role {
        let mark = mesh::read_auth_mark(dir);
        mesh::check_restricted_resume(dir, resuming, &restore, peer.founder(), peer.device_id(), mark)?;
        peer.track_auth_mark();
    }
    peer.recover_auth(dir)?;
    if let AuthRole::Host { .. } = role {
        peer.add_trust(genesis);
        for g in &opts.grant {
            let Some(gid) = parse_hex32(g) else {
                eprintln!("[auth] ignoring malformed --grant {g}");
                continue;
            };
            match peer.grant_at_startup(gid) {
                StartupGrant::Granted => eprintln!("[auth] granted device {g} (Member)"),
                StartupGrant::AlreadyAuthorized => {
                    eprintln!("[auth] --grant {g} skipped: already authorized on this board")
                }
                StartupGrant::Revoked => eprintln!(
                    "[auth] --grant {g} skipped: this device was revoked on this board — re-authorize it on the running board with: riftpipe grant {} {g}",
                    dir.display()
                ),
                StartupGrant::NoIdentity => {}
            }
        }
        if let Some(mode) = access {
            if let tree::StartupAccess::Kept(stored) = peer.access_at_startup(mode, dir) {
                eprintln!(
                    "[access] --access {} ignored: this board's stored setting is {} (it was changed on the running board) — change it with: riftpipe access {} {}",
                    mode.as_str(),
                    stored.as_str(),
                    dir.display(),
                    mode.as_str()
                );
            }
        }
        // Persist the genesis + grants now, not first in the mesh loop: a first run
        // that dies while going online must still be resumable (its .riftpipe-host
        // already exists). Epoch 1 is minted and saved by the loop's startup.
        peer.save_auth(dir);
    }
    if let Some(n) = &opts.name {
        peer.set_request_name(n);
    }
    eprintln!("[auth] restricted mode — this device id: {id_hex}");
    eprintln!("[access] general access: {} ({})", peer.mode().as_str(), peer.mode().describe());
    if matches!(role, AuthRole::Joiner) {
        if let Some(req) = peer.my_request() {
            let name_json = serde_json::to_string(&req.name).unwrap_or_default();
            let safety = req.safety_code();
            let safety_nospace = safety.replace(' ', "");
            eprintln!(
                "[auth] join request name={name_json} safety={safety} — the board owner approves it with: riftpipe approve <their-dir> {safety_nospace}"
            );
        }
    }
    Ok(())
}

/// `riftpipe connect --accept <dir>`: the hosting side of tree sync — it
/// **hosts a gossip-mesh swarm** for `dir` and writes a mesh ticket to the
/// `<dir>.ticket` sidecar (printed only with `--print-ticket`: it holds the board secret). This is the exact protocol a browser host
/// speaks, so browsers and CLI peers join with the same `connect <ticket>` —
/// one mesh, no signaling, no native-only transport. Edits on any peer
/// converge. `_opts` (e.g. `--metrics`) is unused: the metrics side-car reports
/// a single link's `connection_kind`, which a swarm doesn't have. The same
/// `dir` is the same board across restarts (identity + board secret persist
/// in `<dir>/.riftpipe-host`); `--new-board` mints a new one. A `--restricted`
/// host also resumes its trust log + epochs from
/// `<dir>/.riftpipe-sync/<board>/auth.state`.
pub async fn run_connect_accept(
    path: &Path,
    opts: &ConnectOptions,
    mut stop: Option<tokio::sync::oneshot::Receiver<()>>,
    telemetry_tx: Option<tokio::sync::watch::Sender<SyncTelemetrySnapshot>>,
) -> Result<()> {
    let layout = resolve_connect_layout(path, opts)?;
    let content_root = layout.content_root().to_path_buf();
    let state_dir = layout.state_dir().to_path_buf();
    let path_filter = build_path_filter(&content_root, opts);
    let mut peer = tree::TreePeer::new();
    peer.set_path_filter(path_filter.clone());
    if layout.is_external() || matches!(layout.target(), ContentTarget::File(_)) {
        peer.set_layout(layout.clone());
    }
    peer.lock_mesh_tree(&content_root)?;
    // Host role: load (or mint) a persisted identity + board secret, so a
    // restart resumes the SAME board (same topic, same EndpointId) instead of
    // a different one.
    let resuming = mesh::host_resumes(&state_dir, opts.new_board);
    let host = mesh::load_or_create_host(&state_dir, opts.new_board)?;
    let binding = BoardBinding::from_secret(&host.board);
    apply_auth(&mut peer, &state_dir, opts, AuthRole::Host { resuming }, binding)?; // founder: genesis + any --grant ids
    let (watcher, rx) = tree::watch_target_filtered(layout.target(), path_filter.clone());

    // Go online (best-effort relay home) so the ticket dials cross-network.
    let Some(session) = (match stop.as_mut() {
        Some(stop) => tokio::select! {
            r = mesh::open_host(&state_dir, host, opts.discovery.clone(), Duration::from_secs(5)) => Some(r?),
            _ = stop => None,
        },
        None => Some(mesh::open_host(&state_dir, host, opts.discovery.clone(), Duration::from_secs(5)).await?),
    }) else {
        return Ok(());
    };
    let sidecar = write_ticket_sidecar(&state_dir, &session.ticket);
    announce_ticket(
        &session.ticket,
        &sidecar,
        opts.print_ticket,
        "share this ticket — a browser or CLI joins the same sealed board with `connect`",
    );
    let host_file_name = if session.host.version == 2 {
        mesh::HOST_FILE_V2
    } else {
        mesh::HOST_FILE
    };
    eprintln!(
        "[mesh] host id {} (board {}) — identity + board secret persist in {}/{} (restart = same board; --new-board mints a new link)",
        session.conn.endpoint().id(),
        mesh::board_fingerprint(&session.host.board),
        state_dir.display(),
        host_file_name
    );
    eprintln!("hosting {} on the gossip mesh (sealed); waiting for peers...", path.display());

    let mut run_opts = mesh::RunOpts::new()
        .with_watch(rx)
        .with_poll(watcher.is_none())
        .with_path_filter(path_filter);
    if layout.is_external() {
        run_opts = run_opts.with_state_dir(state_dir);
    }
    if let Some(stop) = stop {
        run_opts = run_opts.with_shutdown(stop);
    }
    if let Some(tx) = telemetry_tx {
        run_opts = run_opts.with_telemetry(tx);
    }
    mesh::run_with(session.conn, &content_root, &mut peer, run_opts).await
}

/// Resolve a `<file|dir>` + optional `--state-dir` / `--file` into a prepared [`StateLayout`].
fn resolve_connect_layout(path: &Path, opts: &ConnectOptions) -> Result<StateLayout> {
    let is_file = opts.file || path.is_file();
    if is_file {
        let target = ContentTarget::File(path.to_path_buf()).validate_and_prepare()?;
        let state_dir = match opts.state_dir.as_deref() {
            Some(sd) => sd.to_path_buf(),
            None => StateLayout::default_state_dir(&StateLayout::derive_share_id(&target)).map_err(anyerr)?,
        };
        let layout = StateLayout::external(target, state_dir);
        layout.ensure_state_dir().map_err(anyerr)?;
        Ok(layout)
    } else if let Some(sd) = opts.state_dir.as_deref() {
        let target = ContentTarget::Dir(path.to_path_buf()).validate_and_prepare()?;
        let layout = StateLayout::external(target, sd);
        layout.ensure_state_dir().map_err(anyerr)?;
        Ok(layout)
    } else {
        let canon = tree::prepare_dir(path)?;
        Ok(StateLayout::in_tree(canon))
    }
}

/// The `<dir>.ticket` sidecar for scripts: owner-only, sealed when `dir` holds the
/// `secrets::MARKER_FILE` (a board `riftpipe boards` manages). Best effort: the path if written.
pub fn write_ticket_sidecar(dir: &Path, ticket: &str) -> Option<PathBuf> {
    let path = PathBuf::from(format!("{}.ticket", dir.display()));
    match write_secret_file(&path, ticket.as_bytes(), is_sealed_dir(dir)) {
        Ok(()) => Some(path),
        Err(e) => {
            eprintln!("[riftpipe] couldn't write the ticket sidecar {}: {e}", path.display());
            None
        }
    }
}

/// Tell the user where the ticket is without logging it: the ticket holds the board secret,
/// and a host's stderr is a log (a pod log, a launchd/systemd journal). `--print-ticket`
/// (`print`) prints it after `headline` as before; else only where to get it.
pub fn announce_ticket(ticket: &str, sidecar: &Option<PathBuf>, print: bool, headline: &str) {
    if print {
        eprintln!("{headline}:\n\n{ticket}\n");
        return;
    }
    match sidecar {
        Some(path) => eprintln!(
            "the ticket (it holds the board secret) is in {} — or `riftpipe boards link <slug>` for a managed board; --print-ticket prints it here",
            path.display()
        ),
        None => eprintln!("the ticket (it holds the board secret) isn't printed — rerun with --print-ticket to print it here"),
    }
}

fn build_path_filter(content_root: &Path, opts: &ConnectOptions) -> PathFilter {
    let filter_cfg = PathFilterConfig {
        no_default_ignore: opts.no_default_ignore,
        ignore_file_rules: Vec::new(),
        exclude_patterns: opts.exclude.clone(),
        include_patterns: opts.include.clone(),
    };
    tree::filter::load_path_filter(content_root, &filter_cfg)
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Format a compact single-line progress summary for stderr logging.
pub fn format_progress_line(snap: &SyncProgressSnapshot) -> Option<String> {
    if snap.files_sent == 0
        && snap.files_received == 0
        && snap.bytes_sent == 0
        && snap.bytes_received == 0
        && snap.in_flight.is_empty()
    {
        return None;
    }
    let mut parts = Vec::new();
    if snap.files_received > 0 || snap.bytes_received > 0 {
        parts.push(format!(
            "↓{} files ({})",
            snap.files_received,
            format_bytes(snap.bytes_received)
        ));
    }
    if snap.files_sent > 0 || snap.bytes_sent > 0 {
        parts.push(format!(
            "↑{} files ({})",
            snap.files_sent,
            format_bytes(snap.bytes_sent)
        ));
    }
    if let Some(first) = snap.in_flight.first() {
        let pct = if first.total_bytes > 0 {
            ((first.transferred_bytes as u128 * 100) / first.total_bytes as u128).min(100)
        } else {
            100
        };
        let arrow = match first.direction {
            TransferDirection::Receiving => "↓",
            TransferDirection::Sending => "↑",
        };
        parts.push(format!(
            "{arrow}{} {pct}% ({}/{} chunks)",
            first.path, first.chunks_done, first.chunks_total
        ));
    }
    if !snap.peers.is_empty() {
        let kind_label = if snap.peers.iter().any(|p| p.conn_kind == ConnKind::Direct) {
            "direct"
        } else if snap.peers.iter().any(|p| p.conn_kind == ConnKind::Relay) {
            "relay"
        } else {
            "unknown"
        };
        let noun = if snap.peers.len() == 1 { "peer" } else { "peers" };
        parts.push(format!("{} {noun} ({kind_label})", snap.peers.len()));
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("[riftpipe] {}", parts.join(" | ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::sync::progress::{InFlightFile, PeerProgress};

    #[test]
    fn format_progress_line_renders_in_flight_and_peer_kind() {
        assert_eq!(format_progress_line(&SyncProgressSnapshot::default()), None);
        let snap = SyncProgressSnapshot {
            files_received: 2,
            bytes_received: 18 * 1024 * 1024,
            in_flight: vec![InFlightFile {
                path: "assets/model.bin".to_string(),
                direction: TransferDirection::Receiving,
                total_bytes: 52 * 1024 * 1024,
                transferred_bytes: 18 * 1024 * 1024,
                chunks_done: 37,
                chunks_total: 104,
            }],
            peers: vec![PeerProgress {
                peer_id: [1u8; 32],
                conn_kind: ConnKind::Direct,
                bytes_sent: 0,
                bytes_received: 18 * 1024 * 1024,
                in_sync: false,
            }],
            ..SyncProgressSnapshot::default()
        };
        let line = format_progress_line(&snap).expect("progress line");
        assert!(line.contains("↓2 files (18.0 MiB)"), "line was {line}");
        assert!(line.contains("assets/model.bin 34% (37/104 chunks)"), "line was {line}");
        assert!(line.contains("1 peer (direct)"), "line was {line}");
    }

    #[tokio::test]
    async fn run_connect_dial_rejects_malformed_prefixed_ticket() {
        let err = run_connect_dial(
            "https://example.test/#t2.not-valid-ticket",
            Path::new("/tmp/unused-connect-dial-test"),
            &ConnectOptions::default(),
            None,
            None,
        )
        .await
        .expect_err("malformed t2. ticket must fail");
        assert!(
            err.to_string().contains("invalid or unsupported board ticket (t2./inv1.)"),
            "unexpected error: {err}"
        );
    }

    #[cfg(not(feature = "webrtc"))]
    #[tokio::test]
    async fn run_connect_dial_without_webrtc_feature_returns_clear_error() {
        let err = run_connect_dial(
            "signaling-room-id",
            Path::new("/tmp/unused-connect-dial-webrtc-test"),
            &ConnectOptions::default(),
            None,
            None,
        )
        .await
        .expect_err("signaling connect must error when webrtc feature is disabled");
        assert!(
            err.to_string().contains("requires the `webrtc` feature"),
            "unexpected error: {err}"
        );
    }
}
