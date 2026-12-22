//! Lifecycle, invite, and peer control operations for registered shares
//! (`riftpipe shares`, `riftpipe invite`, `riftpipe peers`).

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::identity::{BoardBinding, Role};
use riftpipe_core::security::invite::ApprovalPolicy;
use riftpipe_core::sync::ShareMode;

use crate::security::invite::{
    create_invite_with_opts, list_live_invites, load_auth_session, revoke_invite_on_disk,
    CreateInviteOpts, InviteSummary,
};
use crate::sync::control;
use crate::sync::layout::{ContentTarget, StateLayout};
use crate::sync::mesh;
use crate::sync::service;
use crate::sync::share_format::{PeerInfo, PeersSnapshot, ShareStatusView};
use crate::sync::share_registry::{
    self, ShareMetadata, ShareRegistry, ShareRegistryEntry, ShareRole, ShareTargetKind,
};
use crate::sync::status;
use crate::sync::tree::TreePeer;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn parse_hex_fixed<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn role_str(r: Role) -> &'static str {
    match r {
        Role::Admin => "admin",
        Role::Member => "member",
        Role::Viewer => "viewer",
        Role::Drop => "drop",
    }
}

fn content_target_from_entry(entry: &ShareRegistryEntry) -> ContentTarget {
    match entry.target_kind {
        ShareTargetKind::Dir => ContentTarget::Dir(entry.target_path.clone()),
        ShareTargetKind::File => ContentTarget::File(entry.target_path.clone()),
    }
}

fn load_board_secret(
    entry: &ShareRegistryEntry,
    meta: Option<&ShareMetadata>,
) -> Result<BoardSecret, String> {
    match entry.role {
        ShareRole::Host => {
            let host = mesh::read_host(&entry.state_dir)
                .map_err(|e| format!("read host file in {}: {e}", entry.state_dir.display()))?
                .ok_or_else(|| {
                    format!(
                        "no host identity found in {}",
                        entry.state_dir.display()
                    )
                })?;
            Ok(host.board)
        }
        ShareRole::Joiner => {
            let loaded_meta;
            let meta_ref = match meta {
                Some(m) => m,
                None => {
                    loaded_meta = ShareMetadata::load(&entry.state_dir)
                        .map_err(|e| format!("load share metadata: {e}"))?
                        .ok_or_else(|| {
                            format!(
                                "no share.toml found in {}",
                                entry.state_dir.display()
                            )
                        })?;
                    &loaded_meta
                }
            };
            let ticket = meta_ref
                .unseal_ticket()
                .map_err(|e| format!("unseal reconnect ticket: {e}"))?
                .ok_or_else(|| {
                    format!(
                        "no sealed reconnect ticket in {}",
                        entry.state_dir.display()
                    )
                })?;
            let decoded = mesh::decode_ticket(&ticket)
                .ok_or_else(|| "saved reconnect ticket is invalid".to_string())?;
            Ok(decoded.board)
        }
    }
}

fn count_active_invites(entry: &ShareRegistryEntry) -> usize {
    if entry.role != ShareRole::Host {
        return 0;
    }
    let Ok(Some(host)) = mesh::read_host(&entry.state_dir) else {
        return 0;
    };
    let Ok(device_key) = mesh::load_or_create_device(&entry.state_dir) else {
        return 0;
    };
    let Ok(auth) = load_auth_session(&entry.state_dir, &host.board, &device_key) else {
        return 0;
    };
    list_live_invites(&entry.state_dir, &host.board, &auth, &device_key, now_ms()).len()
}

fn inspect_share_status(
    entry: &ShareRegistryEntry,
    meta: Option<&ShareMetadata>,
) -> ShareStatusView {
    let running = control::peer_running(&entry.state_dir);
    let auth_json = if running {
        control::read_state(&entry.state_dir)
    } else {
        None
    };
    let sync_status = status::read_sync_status(&entry.state_dir);

    let pid = if running {
        auth_json
            .as_ref()
            .and_then(|v| v.get("pid"))
            .and_then(|v| v.as_u64())
            .or_else(|| sync_status.as_ref().map(|s| u64::from(s.pid)))
    } else {
        None
    };

    let epoch = auth_json
        .as_ref()
        .and_then(|v| v.get("epoch"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            let board = load_board_secret(entry, meta).ok()?;
            let key = mesh::load_or_create_device(&entry.state_dir).ok()?;
            let auth = load_auth_session(&entry.state_dir, &board, &key).ok()?;
            auth.epoch_held()
        });

    let peers_connected = if running {
        sync_status.as_ref().map_or(0, |s| s.peers)
    } else {
        0
    };

    let last_sync_secs = sync_status
        .as_ref()
        .and_then(|s| s.last_peer_at.or(s.connected_since))
        .map(|ts| control::unix_now_secs().saturating_sub(ts));

    let blocked = if running {
        sync_status.as_ref().and_then(|s| s.blocked.clone())
    } else {
        None
    };

    let active_invites = count_active_invites(entry);
    let service_installed = meta.is_some_and(|m| m.service_installed);
    let service_label = meta.and_then(|m| m.service_label.clone());

    ShareStatusView {
        id: entry.id.clone(),
        name: entry.name.clone(),
        role: entry.role,
        target_path: entry.target_path.clone(),
        target_kind: entry.target_kind,
        mode: entry.mode.clone(),
        state_dir: entry.state_dir.clone(),
        board_id: entry.board_id.clone(),
        running,
        pid,
        peers_connected,
        epoch,
        active_invites,
        service_installed,
        service_label,
        last_sync_secs,
        blocked,
    }
}

/// List all registered shares on this device with live runtime status.
pub fn list_shares() -> Result<Vec<ShareStatusView>, String> {
    let reg = ShareRegistry::load(&share_registry::registry_path())
        .map_err(|e| format!("load share registry: {e}"))?;
    let mut views = Vec::with_capacity(reg.shares.len());
    for entry in &reg.shares {
        let meta = ShareMetadata::load(&entry.state_dir).ok().flatten();
        views.push(inspect_share_status(entry, meta.as_ref()));
    }
    Ok(views)
}

/// Inspect the live and persisted status of a single share.
pub fn share_status(
    id_or_name: Option<&str>,
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<ShareStatusView, String> {
    let (entry, meta) = share_registry::resolve_share(id_or_name, state_dir, cwd)
        .map_err(|e| e.to_string())?;
    Ok(inspect_share_status(&entry, meta.as_ref()))
}

/// Result of [`stop_share`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopOutcome {
    pub share_id: String,
    pub was_running: bool,
    pub service_removed: bool,
}

/// Stop a running share (and optionally uninstall its background OS service).
pub async fn stop_share(
    id_or_name: Option<&str>,
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
    timeout: Duration,
    keep_service: bool,
) -> Result<StopOutcome, String> {
    let (entry, mut meta) = share_registry::resolve_share(id_or_name, state_dir, cwd)
        .map_err(|e| e.to_string())?;

    let was_running_before = control::peer_running(&entry.state_dir);
    let mut service_removed = false;
    if !keep_service {
        if let Some(ref mut m) = meta {
            if m.service_installed {
                service_removed = service::stop_and_remove_service(&entry.id)?;
                m.service_installed = false;
                m.service_label = None;
                m.save(&entry.state_dir)
                    .map_err(|e| format!("update share.toml: {e}"))?;
            }
        }
    }

    let still_running = control::peer_running(&entry.state_dir);
    if still_running {
        control::request_stop(&entry.state_dir)
            .map_err(|e| format!("send stop command: {e}"))?;
        let deadline = Instant::now() + timeout;
        while control::peer_running(&entry.state_dir) {
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out after {}ms waiting for share '{}' to stop",
                    timeout.as_millis(),
                    entry.id
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    Ok(StopOutcome {
        share_id: entry.id,
        was_running: was_running_before || still_running,
        service_removed,
    })
}

/// Details of an invite minted via [`add_share_invite`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedShareInvite {
    pub share_id: String,
    pub invite_link: String,
    pub invite_id: String,
    pub expires_at_ms: u64,
    pub ttl_ms: u64,
    pub max_uses: Option<u32>,
    pub auto_approve: bool,
}

/// Mint a new invite link on a hosted share.
///
/// If the host is currently running, its invites directory watcher picks up the new
/// `.rec` file automatically.
pub fn add_share_invite(
    id_or_name: Option<&str>,
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
    ttl_ms: u64,
    max_uses: Option<u32>,
    auto_approve: bool,
) -> Result<CreatedShareInvite, String> {
    let (entry, meta) = share_registry::resolve_share(id_or_name, state_dir, cwd)
        .map_err(|e| e.to_string())?;
    if entry.role != ShareRole::Host {
        return Err(format!(
            "share '{}' is a joiner share; only the host can create invites",
            entry.id
        ));
    }
    let mode_str = meta
        .as_ref()
        .map(|m| m.mode.as_str())
        .ok_or_else(|| format!("share '{}' is missing share.json metadata", entry.id))?;
    let grant_role = match ShareMode::parse(mode_str) {
        Ok(ShareMode::Rw) => Role::Member,
        Ok(ShareMode::Ro) => Role::Viewer,
        Ok(ShareMode::Drop) => {
            return Err(format!(
                "share '{}' is a blind drop-box (--mode drop); drop invites require an isolated per-invite topic created on a live DropBoxHost and cannot be added via add_share_invite",
                entry.id
            ));
        }
        Err(_) => {
            return Err(format!(
                "share '{}' has unsupported mode '{}'",
                entry.id, mode_str
            ));
        }
    };
    let host = mesh::read_host(&entry.state_dir)
        .map_err(|e| format!("read host file: {e}"))?
        .ok_or_else(|| format!("no host identity in {}", entry.state_dir.display()))?;
    let device_key = mesh::load_or_create_device(&entry.state_dir)
        .map_err(|e| format!("load device key: {e}"))?;
    let auth = load_auth_session(&entry.state_dir, &host.board, &device_key)?;
    let approval = if auto_approve {
        ApprovalPolicy::Auto
    } else {
        ApprovalPolicy::Manual
    };
    let (link, _rec) = create_invite_with_opts(
        &entry.state_dir,
        &host.board,
        &auth,
        &device_key,
        CreateInviteOpts {
            ttl_ms,
            target: None,
            title: entry.name.as_deref(),
            by_name: entry.name.as_deref(),
            max_uses,
            approval,
            grant_role,
            drop_prefix: None,
        },
        now_ms(),
    )?;
    Ok(CreatedShareInvite {
        share_id: entry.id,
        invite_link: link.encode(),
        invite_id: hex_bytes(&link.id()),
        expires_at_ms: link.expires_ms,
        ttl_ms,
        max_uses,
        auto_approve,
    })
}

/// List all live invites on a hosted share.
pub fn list_share_invites(
    id_or_name: Option<&str>,
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<Vec<InviteSummary>, String> {
    let (entry, _meta) = share_registry::resolve_share(id_or_name, state_dir, cwd)
        .map_err(|e| e.to_string())?;
    if entry.role != ShareRole::Host {
        return Err(format!(
            "share '{}' is a joiner share; only the host has invites",
            entry.id
        ));
    }
    let host = mesh::read_host(&entry.state_dir)
        .map_err(|e| format!("read host file: {e}"))?
        .ok_or_else(|| format!("no host identity in {}", entry.state_dir.display()))?;
    let device_key = mesh::load_or_create_device(&entry.state_dir)
        .map_err(|e| format!("load device key: {e}"))?;
    let auth = load_auth_session(&entry.state_dir, &host.board, &device_key)?;
    Ok(list_live_invites(
        &entry.state_dir,
        &host.board,
        &auth,
        &device_key,
        now_ms(),
    ))
}

/// Revoke a live invite on a hosted share by exact 32-hex invite ID or unique hex prefix.
pub fn revoke_share_invite(
    invite_id_hex: &str,
    id_or_name: Option<&str>,
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<bool, String> {
    let query = invite_id_hex.trim().to_ascii_lowercase();
    if query.is_empty() {
        return Err("empty invite id".into());
    }
    let (entry, _meta) = share_registry::resolve_share(id_or_name, state_dir, cwd)
        .map_err(|e| e.to_string())?;
    if entry.role != ShareRole::Host {
        return Err(format!(
            "share '{}' is a joiner share; only the host can revoke invites",
            entry.id
        ));
    }
    let host = mesh::read_host(&entry.state_dir)
        .map_err(|e| format!("read host file: {e}"))?
        .ok_or_else(|| format!("no host identity in {}", entry.state_dir.display()))?;
    let device_key = mesh::load_or_create_device(&entry.state_dir)
        .map_err(|e| format!("load device key: {e}"))?;
    let auth = load_auth_session(&entry.state_dir, &host.board, &device_key)?;
    let now = now_ms();
    let live = list_live_invites(&entry.state_dir, &host.board, &auth, &device_key, now);

    let target_id = if let Some(exact) = live.iter().find(|i| i.id == query) {
        exact.id_bytes
    } else {
        let prefix: Vec<&InviteSummary> = live
            .iter()
            .filter(|i| i.id.starts_with(&query))
            .collect();
        match prefix.len() {
            1 => prefix[0].id_bytes,
            n if n > 1 => {
                let ids: Vec<&str> = prefix.iter().map(|i| i.id.as_str()).collect();
                return Err(format!(
                    "ambiguous invite id prefix '{query}'; matches: {}",
                    ids.join(", ")
                ));
            }
            _ => match parse_hex_fixed::<16>(&query) {
                Some(id) => id,
                None => return Ok(false),
            },
        }
    };

    revoke_invite_on_disk(&entry.state_dir, &host.board, &auth, &device_key, &target_id, now)
}

fn parse_live_peers_snapshot(share_id: &str, json: &serde_json::Value) -> Option<PeersSnapshot> {
    let epoch = json.get("epoch")?.as_u64()?;
    let members_arr = json.get("members")?.as_array()?;
    let mut members = Vec::with_capacity(members_arr.len());
    for item in members_arr {
        let device_id = item.get("device")?.as_str()?.to_string();
        let role = item.get("role")?.as_str()?.to_string();
        let founder = item.get("founder").and_then(|v| v.as_bool()).unwrap_or(false);
        let me = item.get("me").and_then(|v| v.as_bool()).unwrap_or(false);
        members.push(PeerInfo {
            device_id,
            role,
            founder,
            me,
        });
    }
    Some(PeersSnapshot {
        share_id: share_id.to_string(),
        epoch,
        running: true,
        members,
    })
}

/// List authorized peers for a share (live via `.riftpipe-auth.json` when running,
/// or offline from persisted `auth.state`).
pub fn list_share_peers(
    id_or_name: Option<&str>,
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<PeersSnapshot, String> {
    let (entry, meta) = share_registry::resolve_share(id_or_name, state_dir, cwd)
        .map_err(|e| e.to_string())?;

    if control::peer_running(&entry.state_dir) {
        if let Some(json) = control::read_state(&entry.state_dir) {
            if let Some(snap) = parse_live_peers_snapshot(&entry.id, &json) {
                return Ok(snap);
            }
        }
    }

    let board = load_board_secret(&entry, meta.as_ref())?;
    let device_key = mesh::load_or_create_device(&entry.state_dir)
        .map_err(|e| format!("load device key: {e}"))?;
    let auth = load_auth_session(&entry.state_dir, &board, &device_key)?;
    let founder = auth.founder();
    let me = device_key.id();
    let epoch = auth.epoch_held().unwrap_or(0);
    let members = auth
        .members()
        .into_iter()
        .map(|(dev, role)| PeerInfo {
            device_id: hex_bytes(&dev),
            role: role_str(role).to_string(),
            founder: founder == Some(dev),
            me: dev == me,
        })
        .collect();

    Ok(PeersSnapshot {
        share_id: entry.id,
        epoch,
        running: control::peer_running(&entry.state_dir),
        members,
    })
}

/// Result of [`revoke_share_peer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokePeerOutcome {
    pub share_id: String,
    pub device_id: String,
    pub live: bool,
    pub old_epoch: u64,
    pub new_epoch: u64,
}

fn resolve_member<'a>(members: &'a [PeerInfo], query: &str) -> Result<&'a PeerInfo, String> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Err("empty device id".into());
    }
    if let Some(exact) = members.iter().find(|m| m.device_id == q) {
        return Ok(exact);
    }
    let matches: Vec<&PeerInfo> = members
        .iter()
        .filter(|m| m.device_id.starts_with(&q))
        .collect();
    match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(format!("no authorized peer matching '{query}'")),
        _ => {
            let ids: Vec<&str> = matches.iter().map(|m| m.device_id.as_str()).collect();
            Err(format!(
                "ambiguous device id prefix '{query}'; matches: {}",
                ids.join(", ")
            ))
        }
    }
}

/// Revoke an authorized peer device by exact 64-hex device ID or unique hex prefix.
///
/// Works both live (via `.riftpipe-control` IPC, waiting for epoch rotation) and offline
/// (acquiring `.riftpipe-peer.lock`, signing the revoke entry, rotating to `epoch + 1`,
/// and persisting `auth.state` + `auth_mark`).
pub async fn revoke_share_peer(
    device_query: &str,
    id_or_name: Option<&str>,
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
    timeout: Duration,
) -> Result<RevokePeerOutcome, String> {
    let (entry, meta) = share_registry::resolve_share(id_or_name, state_dir, cwd)
        .map_err(|e| e.to_string())?;
    if let Some(ref m) = meta {
        if m.role != ShareRole::Host {
            return Err(format!(
                "share '{}' is a joiner; peers can only be revoked on the host",
                entry.id
            ));
        }
    } else {
        let has_host = mesh::read_host(&entry.state_dir)
            .map_err(|e| format!("read host file: {e}"))?
            .is_some();
        if !has_host {
            return Err(format!(
                "cannot revoke peers from {}: no host identity (is this a joiner share?)",
                entry.state_dir.display()
            ));
        }
    }
    let snapshot = list_share_peers(None, Some(&entry.state_dir), None)?;
    let target = resolve_member(&snapshot.members, device_query)?;
    if target.founder {
        return Err("cannot revoke the founder device".into());
    }
    let target_hex = target.device_id.clone();

    if control::peer_running(&entry.state_dir) {
        let old_epoch = snapshot.epoch;
        control::append(&entry.state_dir, "revoke", &target_hex)
            .map_err(|e| format!("send revoke command: {e}"))?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(json) = control::read_state(&entry.state_dir) {
                if let Some(updated) = parse_live_peers_snapshot(&entry.id, &json) {
                    let still_member = updated
                        .members
                        .iter()
                        .any(|m| m.device_id == target_hex);
                    if !still_member {
                        return Ok(RevokePeerOutcome {
                            share_id: entry.id,
                            device_id: target_hex,
                            live: true,
                            old_epoch,
                            new_epoch: updated.epoch,
                        });
                    }
                }
            }
            if !control::peer_running(&entry.state_dir) {
                return Err(format!(
                    "host stopped before confirming revocation of {target_hex}"
                ));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out after {}ms waiting for live revocation of {target_hex}",
                    timeout.as_millis()
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    // Offline revocation path: peer.lock_mesh_tree acquires .riftpipe-peer.lock so a running peer
    // cannot race with us (avoiding a double-lock inside recover_auth).
    let host = mesh::read_host(&entry.state_dir)
        .map_err(|e| format!("read host file: {e}"))?
        .ok_or_else(|| {
            format!(
                "cannot revoke peer offline: no host identity in {}",
                entry.state_dir.display()
            )
        })?;
    let device_key = mesh::load_or_create_device(&entry.state_dir)
        .map_err(|e| format!("load device key: {e}"))?;
    let target_id = parse_hex_fixed::<32>(&target_hex)
        .ok_or_else(|| format!("invalid target device id '{target_hex}'"))?;

    let content_target = content_target_from_entry(&entry);
    let layout = StateLayout::external(content_target, &entry.state_dir);

    let mut peer = TreePeer::new();
    peer.set_layout(layout.clone());
    peer.lock_mesh_tree(layout.content_root())
        .map_err(|_| "share started concurrently; retry".to_string())?;
    peer.set_board(BoardBinding::from_secret(&host.board));
    peer.set_identity(device_key, true);
    let restore = peer.restore_auth(layout.content_root());
    let mark = mesh::read_auth_mark(&entry.state_dir);
    mesh::check_restricted_resume(
        &entry.state_dir,
        true,
        &restore,
        peer.founder(),
        peer.device_id(),
        mark,
    )
    .map_err(|e| format!("auth resume check failed: {e}"))?;
    peer.track_auth_mark();
    peer.recover_auth(layout.content_root())
        .map_err(|e| format!("recover auth: {e}"))?;

    let old_epoch = peer.epoch_held().unwrap_or(0);
    let _msgs = peer.revoke_device(target_id, layout.content_root());
    let new_epoch = peer.epoch_held().unwrap_or(old_epoch);

    let still_member = peer
        .auth_state_json()
        .and_then(|json| parse_live_peers_snapshot(&entry.id, &json))
        .map(|snap| snap.members.iter().any(|m| m.device_id == target_hex))
        .unwrap_or(true);
    if still_member {
        return Err(format!(
            "failed to revoke peer {target_hex}: device is still listed as a member"
        ));
    }

    Ok(RevokePeerOutcome {
        share_id: entry.id,
        device_id: target_hex,
        live: false,
        old_epoch,
        new_epoch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use riftpipe_core::security::epoch::AccessMode;
    use riftpipe_core::security::identity::DeviceKey;
    use riftpipe_core::sync::share_mode::ShareMode;

    use crate::sync::share_registry::register_share_at;

    fn temp_dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "riftpipe-share-control-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn seed_offline_host_with_member(
        root: &Path,
        member_key: &DeviceKey,
    ) -> (PathBuf, PathBuf, String, String) {
        let content_dir = root.join("content");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&content_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();

        let host = mesh::load_or_create_host(&state_dir, false).unwrap();
        mesh::found_restricted_host(&state_dir, AccessMode::Restricted).unwrap();
        let founder_key = mesh::load_or_create_device(&state_dir).unwrap();
        let founder_hex = hex_bytes(&founder_key.id());
        let member_hex = hex_bytes(&member_key.id());

        // Grant member_key into the host's persisted auth.state.
        let layout = StateLayout::external(ContentTarget::Dir(content_dir.clone()), &state_dir);
        let mut peer = TreePeer::new();
        peer.set_layout(layout.clone());
        peer.set_board(BoardBinding::from_secret(&host.board));
        peer.set_identity(founder_key, true);
        peer.restore_auth(layout.content_root());
        peer.track_auth_mark();
        let join_req = riftpipe_core::security::onboard::JoinRequest::create(member_key, "member");
        let _ = peer.authorize_and_apply(
            riftpipe_core::sync::MeshMsg::Request(join_req),
            layout.content_root(),
        );
        let _ = peer.grant_device(member_key.id(), layout.content_root());

        let meta = ShareMetadata {
            version: 1,
            id: "testshare01".to_string(),
            name: Some("notes".to_string()),
            role: ShareRole::Host,
            target_path: content_dir.clone(),
            target_kind: ShareTargetKind::Dir,
            mode: ShareMode::Rw.as_str().to_string(),
            board_id: hex_bytes(&riftpipe_core::security::invite::board_id_of(
                &host.board.topic(),
            )),
            created_at_ms: now_ms(),
            sealed_ticket: None,
            service_installed: false,
            service_label: None,
            server_url: None,
            offline_pickup_id: None,
            sealed_revoke_secret: None,
        };
        let reg_path = root.join("shares.toml");
        register_share_at(&reg_path, &meta, &state_dir).unwrap();

        (content_dir, state_dir, founder_hex, member_hex)
    }

    #[tokio::test]
    async fn offline_list_and_revoke_rotates_epoch_and_removes_member() {
        let root = temp_dir("offline-revoke");
        let member = DeviceKey::generate();
        let (_content_dir, state_dir, founder_hex, member_hex) =
            seed_offline_host_with_member(&root, &member);

        let before = list_share_peers(None, Some(&state_dir), None).expect("list peers offline");
        assert!(!before.running);
        assert_eq!(before.members.len(), 2);
        assert!(before.members.iter().any(|m| m.device_id == founder_hex && m.founder));
        assert!(before.members.iter().any(|m| m.device_id == member_hex && !m.founder));
        let old_epoch = before.epoch;

        // Revoking by unique prefix works and rotates epoch + 1.
        let prefix = &member_hex[..10];
        let outcome = revoke_share_peer(prefix, None, Some(&state_dir), None, Duration::from_secs(5))
            .await
            .expect("offline revoke");
        assert!(!outcome.live);
        assert_eq!(outcome.device_id, member_hex);
        assert_eq!(outcome.old_epoch, old_epoch);
        assert_eq!(outcome.new_epoch, old_epoch + 1);

        let after = list_share_peers(None, Some(&state_dir), None).expect("list peers after revoke");
        assert_eq!(after.epoch, old_epoch + 1);
        assert_eq!(after.members.len(), 1);
        assert_eq!(after.members[0].device_id, founder_hex);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn revoke_refuses_founder_and_ambiguous_prefix() {
        let root = temp_dir("refusals");
        let member = DeviceKey::generate();
        let (_content_dir, state_dir, founder_hex, _member_hex) =
            seed_offline_host_with_member(&root, &member);

        // Refuses revoking founder.
        let err = revoke_share_peer(&founder_hex, None, Some(&state_dir), None, Duration::from_secs(5))
            .await
            .expect_err("must refuse revoking founder");
        assert!(err.contains("founder"), "{err}");

        // Pure prefix resolver refuses ambiguous prefix.
        let members = vec![
            PeerInfo {
                device_id: "aa11".repeat(16),
                role: "admin".into(),
                founder: true,
                me: true,
            },
            PeerInfo {
                device_id: "aa22".repeat(16),
                role: "member".into(),
                founder: false,
                me: false,
            },
        ];
        let ambig = resolve_member(&members, "aa").expect_err("must reject ambiguous prefix");
        assert!(ambig.contains("ambiguous"), "{ambig}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn revoke_rejects_joiner_share_immediately() {
        let root = temp_dir("reject-joiner");
        let content_dir = root.join("content");
        let joiner_state = root.join("joiner-state");
        std::fs::create_dir_all(&content_dir).unwrap();
        std::fs::create_dir_all(&joiner_state).unwrap();

        // Case 1: share.toml with role = Joiner.
        let meta = ShareMetadata {
            version: 1,
            id: "joiner01".to_string(),
            name: Some("joined-notes".to_string()),
            role: ShareRole::Joiner,
            target_path: content_dir.clone(),
            target_kind: ShareTargetKind::Dir,
            mode: ShareMode::Rw.as_str().to_string(),
            board_id: "00".repeat(32),
            created_at_ms: now_ms(),
            sealed_ticket: None,
            service_installed: false,
            service_label: None,
            server_url: None,
            offline_pickup_id: None,
            sealed_revoke_secret: None,
        };
        meta.save(&joiner_state).unwrap();
        let err = revoke_share_peer(
            "deadbeef",
            None,
            Some(&joiner_state),
            None,
            Duration::from_secs(5),
        )
        .await
        .expect_err("joiner share must be rejected immediately");
        assert!(err.contains("joiner"), "{err}");

        // Case 2: unregistered state_dir with no share.toml and no host identity.
        let unregistered_state = root.join("unregistered-joiner-state");
        std::fs::create_dir_all(&unregistered_state).unwrap();
        let err2 = revoke_share_peer(
            "deadbeef",
            None,
            Some(&unregistered_state),
            None,
            Duration::from_secs(5),
        )
        .await
        .expect_err("unregistered joiner state_dir must be rejected immediately");
        assert!(
            err2.contains("no host identity") || err2.contains("no share matching"),
            "{err2}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(feature = "http-server")]
    #[tokio::test]
    async fn stop_share_cleanly_stops_running_restricted_host() {
        use std::net::Ipv4Addr;

        use iroh::RelayUrl;
        use iroh_relay::server::{RelayConfig, Server, ServerConfig};

        use crate::net::pkarr_relay::LocalPkarrRelay;
        use crate::net::rendezvous::DiscoveryConfig;
        use crate::net::transport::IrohNet;
        use crate::sync::mesh_node::{MeshNode, MeshNodeConfig};
        use crate::sync::restricted_host::{RestrictedHost, RestrictedHostConfig};

        let root = temp_dir("stop-host");
        let content_dir = root.join("content");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&content_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();

        tokio::time::timeout(Duration::from_secs(30), async {
            let mut relay_cfg = ServerConfig::default();
            relay_cfg.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
            let relay_server = Server::spawn(relay_cfg).await.expect("spawn local relay");
            let relay_url: RelayUrl = format!(
                "http://{}",
                relay_server.http_addr().expect("relay http addr")
            )
            .parse()
            .expect("relay url");
            let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr");
            let discovery = DiscoveryConfig {
                pkarr_relays: Some(vec![pkarr.url().to_string()]),
                ..Default::default()
            };
            let iroh_net = IrohNet {
                relay: Some(relay_url),
                pkarr: Some(pkarr.url().parse().expect("pkarr url")),
            };

            let node = MeshNode::bind(MeshNodeConfig {
                secret_key: None,
                discovery,
                iroh_net: Some(iroh_net),
                relay_only: false,
                allowed_relays: Vec::new(),
                online_timeout: Duration::from_secs(5),
            })
            .await
            .expect("bind node");

            let mut host_cfg = RestrictedHostConfig::new(ContentTarget::Dir(content_dir.clone()));
            host_cfg.state_dir = Some(state_dir.clone());
            let mut host = RestrictedHost::start(node.clone(), host_cfg)
                .await
                .expect("start RestrictedHost");

            let meta = ShareMetadata {
                version: 1,
                id: "stoptest01".to_string(),
                name: Some("stop-test".to_string()),
                role: ShareRole::Host,
                target_path: content_dir.clone(),
                target_kind: ShareTargetKind::Dir,
                mode: ShareMode::Rw.as_str().to_string(),
                board_id: hex_bytes(&host.board_id()),
                created_at_ms: now_ms(),
                sealed_ticket: None,
                service_installed: false,
                service_label: None,
                server_url: None,
                offline_pickup_id: None,
                sealed_revoke_secret: None,
            };
            meta.save(&state_dir).expect("save share.toml");

            // Wait until peer_running turns true.
            let wait_start = Instant::now();
            while !control::peer_running(&state_dir) {
                assert!(
                    wait_start.elapsed() < Duration::from_secs(5),
                    "host never acquired peer lock"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            let outcome = stop_share(None, Some(&state_dir), None, Duration::from_secs(10), true)
                .await
                .expect("stop_share");
            assert!(outcome.was_running);
            assert!(!outcome.service_removed);
            assert_eq!(outcome.share_id, "stoptest01");
            assert!(!control::peer_running(&state_dir));

            host.wait_exit().await.expect("host exit clean");
            host.shutdown().await;
            node.shutdown().await;
            drop(pkarr);
            let _ = relay_server.shutdown().await;
        })
        .await
        .expect("stop_share test timed out");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn add_share_invite_grants_role_matching_share_mode_and_rejects_drop() {
        use crate::security::invite::read_honored_records;
        use riftpipe_core::security::identity::{BoardBinding, Role};

        fn setup_host_share(label: &str, mode: ShareMode) -> (PathBuf, PathBuf) {
            let root = temp_dir(label);
            let content_dir = root.join("content");
            let state_dir = root.join("state");
            std::fs::create_dir_all(&content_dir).unwrap();
            std::fs::create_dir_all(&state_dir).unwrap();

            let device_key = mesh::load_or_create_device(&state_dir).unwrap();
            let board = BoardSecret::generate_bound(device_key.id());
            let host = mesh::HostFile {
                version: 2,
                sk: [7u8; 32],
                board,
                auth_mark: 0,
                delegated: None,
            };
            mesh::write_host(&state_dir, &host).unwrap();

            let layout = StateLayout::external(ContentTarget::Dir(content_dir.clone()), &state_dir);
            let mut peer = TreePeer::new();
            peer.set_layout(layout.clone());
            peer.set_board(BoardBinding::from_secret(&board));
            peer.set_identity(device_key, true);
            peer.restore_auth(layout.content_root());
            peer.track_auth_mark();
            let _ = peer.startup();
            peer.save_auth(layout.content_root());

            let meta = ShareMetadata {
                version: 1,
                id: format!("id-{label}"),
                name: Some(label.to_string()),
                role: ShareRole::Host,
                target_path: content_dir,
                target_kind: ShareTargetKind::Dir,
                mode: mode.as_str().to_string(),
                board_id: hex_bytes(&board.topic()),
                created_at_ms: now_ms(),
                sealed_ticket: None,
                service_installed: false,
                service_label: None,
                server_url: None,
                offline_pickup_id: None,
                sealed_revoke_secret: None,
            };
            meta.save(&state_dir).unwrap();
            (root, state_dir)
        }

        // 1. ShareMode::Rw -> grants Role::Member
        let (root_rw, state_rw) = setup_host_share("add-inv-rw", ShareMode::Rw);
        let created_rw = add_share_invite(
            None,
            Some(&state_rw),
            None,
            60_000,
            Some(1),
            false,
        )
        .expect("rw add_share_invite");
        let host_rw = mesh::read_host(&state_rw).unwrap().unwrap();
        let key_rw = mesh::load_or_create_device(&state_rw).unwrap();
        let auth_rw = load_auth_session(&state_rw, &host_rw.board, &key_rw).unwrap();
        let recs_rw = read_honored_records(
            &state_rw,
            &riftpipe_core::security::invite::board_id_of(&host_rw.board.topic()),
            &auth_rw,
        );
        let rec_rw = recs_rw
            .into_iter()
            .find(|r| hex_bytes(&r.link.id()) == created_rw.invite_id)
            .expect("rw invite record");
        assert_eq!(
            rec_rw.valid_grant().map_or(Role::Member, |g| g.role),
            Role::Member
        );
        assert_eq!(
            rec_rw.valid_grant().and_then(|g| g.drop_prefix.clone()),
            None
        );
        let _ = std::fs::remove_dir_all(&root_rw);

        // 2. ShareMode::Ro -> grants Role::Viewer (never Member)
        let (root_ro, state_ro) = setup_host_share("add-inv-ro", ShareMode::Ro);
        let created_ro = add_share_invite(
            None,
            Some(&state_ro),
            None,
            60_000,
            Some(2),
            true,
        )
        .expect("ro add_share_invite");
        let host_ro = mesh::read_host(&state_ro).unwrap().unwrap();
        let key_ro = mesh::load_or_create_device(&state_ro).unwrap();
        let auth_ro = load_auth_session(&state_ro, &host_ro.board, &key_ro).unwrap();
        let recs_ro = read_honored_records(
            &state_ro,
            &riftpipe_core::security::invite::board_id_of(&host_ro.board.topic()),
            &auth_ro,
        );
        let rec_ro = recs_ro
            .into_iter()
            .find(|r| hex_bytes(&r.link.id()) == created_ro.invite_id)
            .expect("ro invite record");
        assert_eq!(rec_ro.valid_grant().unwrap().role, Role::Viewer);
        assert_eq!(rec_ro.valid_grant().unwrap().drop_prefix, None);
        let _ = std::fs::remove_dir_all(&root_ro);

        // 3. ShareMode::Drop -> fails closed and creates no invite record
        let (root_drop, state_drop) = setup_host_share("add-inv-drop", ShareMode::Drop);
        let err = add_share_invite(
            None,
            Some(&state_drop),
            None,
            60_000,
            Some(1),
            false,
        )
        .expect_err("drop add_share_invite must fail closed");
        assert!(
            err.contains("DropBoxHost") && err.contains("--mode drop"),
            "unexpected drop error: {err}"
        );
        assert!(
            !state_drop.join("invites").exists(),
            "failed drop add_share_invite must not create invites directory"
        );
        let _ = std::fs::remove_dir_all(&root_drop);
    }
}
