//! Native driver for expiring invite links (`riftpipe_core::security::invite`,
//! `docs/planned/invite-links.md`, `docs/telemetry.md` §2.4).
//!
//! Thin disk + iroh-gossip + rendezvous + timer shell around [`InviteHostMachine`] and
//! [`InviteJoinMachine`], mirroring `web/src/security/invite.rs`. All cadence, pruning,
//! channel-diffing, inbox, and retry/expiry policy lives in `riftpipe_core::security::invite`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, SecretKey};
use iroh_gossip::{Event, Gossip, GossipReceiver, GossipSender};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use riftpipe_core::security::auth_session::{AuthConfig, AuthSession};
use riftpipe_core::security::crypto::{BoardSecret, MeshCipher};
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{
    default_drop_prefix, is_valid_drop_prefix, BoardBinding, DeviceId, DeviceKey, Role,
};
use riftpipe_core::security::invite::{
    board_id_of, check_existing_record, decode_honored_record, is_prunable_record, is_record_filename, record_path,
    seal_board_link, ActivateCheck, ApprovalPolicy, BoardId, InviteHostEffect, InviteHostMachine, InviteId,
    InviteJoinEffect, InviteJoinMachine, InviteLink, InviteMsg, InviteOutcome, InviteRecord, InviteStatus, Pending,
    Verdict, INVITES_DIR, PRUNE_MAX, TICK_MS,
};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::MeshMsg;
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

use crate::net::mesh_address_lookup::MeshAddressLookup;
use crate::net::rendezvous::{DiscoveryConfig, Rendezvous};
use crate::net::transport::IrohNet;
use crate::security::auth_store;
use crate::sync::mesh::{decode_ticket, encode_ticket, load_or_create_device, raise_auth_mark, read_host, topic_of, GrantNotice};
use crate::sync::mesh_node::MeshNode;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s = s.trim();
    if s.len() != N * 2 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Summary of a live invite record on disk (mirrors `web/src/security/invite.rs::board_invites`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InviteSummary {
    #[serde(skip_serializing)]
    pub id_bytes: InviteId,
    pub id: String,
    #[serde(skip_serializing)]
    pub by_bytes: DeviceId,
    pub by: String,
    pub by_name: String,
    pub mine: bool,
    pub may_revoke: bool,
    pub created_ms: u64,
    pub expires_ms: u64,
    pub target: Option<String>,
    pub title: String,
    pub max_uses: Option<u32>,
    pub uses: u32,
    pub auto_approve: bool,
}

/// A pending join request received on an invite channel, ready for operator review.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingInviteRequest {
    pub invite: InviteId,
    pub device: DeviceId,
    pub device_hex: String,
    pub name: String,
    pub safety_code: String,
    pub request: JoinRequest,
}

impl PendingInviteRequest {
    fn from_pending(p: &Pending) -> Self {
        Self {
            invite: p.invite,
            device: p.req.request.device_id,
            device_hex: hex_encode(&p.req.request.device_id),
            name: p.req.request.name.clone(),
            safety_code: p.req.request.safety_code(),
            request: p.req.request.clone(),
        }
    }
}

fn clone_device_key(key: &DeviceKey) -> DeviceKey {
    DeviceKey::from_seed(&key.seed())
}

/// Load a board's [`AuthSession`] from `<dir>/.riftpipe-sync/<topic>/auth.state`.
/// Fails closed if an existing `auth.state` is corrupt or belongs to another device/board.
pub fn load_auth_session(dir: &Path, board: &BoardSecret, key: &DeviceKey) -> Result<AuthSession, String> {
    let mut auth = AuthSession::new(AuthConfig::native());
    auth.set_identity(clone_device_key(key), false, None);
    let _ = auth.set_board(BoardBinding::from_secret(board));
    let topic = board.topic();
    let path = auth_store::auth_path(dir, &topic);
    match auth_store::load(&path, &topic, key) {
        auth_store::Loaded::Absent => Ok(auth),
        auth_store::Loaded::Found(state) => {
            auth.restore_state(state);
            Ok(auth)
        }
        auth_store::Loaded::Corrupt(why) => Err(format!("existing auth.state could not be loaded: {why}")),
    }
}

/// May this device create an invite to the board? It must be able to write the board
/// (where invite records live).
pub fn may_make_invite(auth: &AuthSession) -> bool {
    auth.can_write()
}

/// May `device` (`None` = this device) answer invite requests on the board?
/// An Admin of a claimed board, or anyone on an open one.
pub fn may_answer_invite(auth: &AuthSession, device: Option<DeviceId>) -> bool {
    if !auth.locked() {
        return true;
    }
    let Some(device) = device.or_else(|| auth.device_id()) else {
        return false;
    };
    auth.trust().role(&device) == Some(Role::Admin)
}

/// Does this board honor an invite made by `maker` and optionally revoked by `revoker`?
/// Mirrors `web/src/network/gossip/session.rs::active_honors_invite`.
pub fn honors_invite(auth: &AuthSession, maker: DeviceId, revoker: Option<DeviceId>) -> bool {
    let open = !auth.locked();
    let made = open || auth.mode() == AccessMode::LinkEditor || auth.trust().is_authorized(&maker);
    let revoked_ok = revoker.is_none_or(|r| open || r == maker || auth.trust().role(&r) == Some(Role::Admin));
    made && revoked_ok
}

/// Grant `role` (and validated `drop_prefix` when `role == Role::Drop`) to `req.device_id` on a
/// claimed/restricted board, record `req` so the epoch book learns its encryption key and wraps
/// it into the current epoch, and persist `auth.state` (read-union-write) before returning
/// `Ok(Some(GrantNotice))`.
///
/// Fails closed if `role == Role::Admin`, if `drop_prefix` is supplied for a non-`Drop` role,
/// or if the computed drop prefix is invalid.
/// On an open (unclaimed) board this is a no-op returning `Ok(Some(notice))`.
/// Returns `Ok(None)` if this device is not permitted to answer/grant.
pub fn grant_device_on_disk(
    dir: &Path,
    board: &BoardSecret,
    auth: &mut AuthSession,
    req: JoinRequest,
    role: Role,
    drop_prefix: Option<&str>,
    now_ms: u64,
) -> Result<Option<GrantNotice>, String> {
    if role == Role::Admin {
        return Err("cannot grant Admin role via invite".to_string());
    }
    if role != Role::Drop && drop_prefix.is_some() {
        return Err("drop_prefix is only valid for Drop role".to_string());
    }
    let device = req.device_id;
    let computed_drop_prefix = if role == Role::Drop {
        let assigned = match drop_prefix {
            Some(root) => format!("{root}{}", default_drop_prefix(&device)),
            None => default_drop_prefix(&device),
        };
        if !is_valid_drop_prefix(&assigned) {
            return Err(format!("invalid drop prefix: {assigned:?}"));
        }
        Some(assigned)
    } else {
        None
    };

    if !auth.locked() {
        return Ok(Some(GrantNotice {
            device,
            role,
            drop_prefix: computed_drop_prefix,
        }));
    }
    if !may_answer_invite(auth, None) {
        return Ok(None);
    }
    let Some(key) = auth.identity().map(clone_device_key) else {
        return Ok(None);
    };
    let topic = board.topic();
    let path = auth_store::auth_path(dir, &topic);

    // Feed the signed JoinRequest so EpochBook learns the requester's encryption key.
    let _ = auth.accept(MeshMsg::Request(req), now_ms);

    let notice = match role {
        Role::Admin => unreachable!("rejected above"),
        Role::Drop => {
            let assigned = computed_drop_prefix.expect("Drop always has assigned prefix");
            if let Some(entry) = auth.prepare_grant_drop(device, assigned.clone(), rand::random()) {
                // Durable pre-write before mutating live trust state.
                let pre_trust: Vec<_> =
                    auth.trust_entries().iter().chain(std::iter::once(&entry)).cloned().collect();
                let pre_announces = auth.epochs().map(|b| b.announces()).unwrap_or(&[]);
                auth_store::save(&path, &topic, &key, &pre_trust, pre_announces)
                    .map_err(|e| format!("failed to persist auth.state: {e}"))?;

                let _ = auth.apply_prepared_trust(entry);
                GrantNotice::drop(device, assigned)
            } else if auth.trust().role(&device) == Some(Role::Drop) {
                let existing = auth
                    .trust()
                    .drop_prefix(&device)
                    .map(str::to_string)
                    .unwrap_or(assigned);
                GrantNotice::drop(device, existing)
            } else if !auth.trust().is_authorized(&device) {
                return Ok(None);
            } else {
                return Err(format!(
                    "device {} is already authorized with a non-Drop role",
                    hex_encode(&device)
                ));
            }
        }
        Role::Member | Role::Viewer => {
            if let Some(entry) = auth.prepare_grant(device, role, rand::random()) {
                // Durable pre-write before mutating live trust state.
                let pre_trust: Vec<_> =
                    auth.trust_entries().iter().chain(std::iter::once(&entry)).cloned().collect();
                let pre_announces = auth.epochs().map(|b| b.announces()).unwrap_or(&[]);
                auth_store::save(&path, &topic, &key, &pre_trust, pre_announces)
                    .map_err(|e| format!("failed to persist auth.state: {e}"))?;

                let _ = auth.apply_prepared_trust(entry);
            } else if !auth.trust().is_authorized(&device) {
                return Ok(None);
            }
            GrantNotice { device, role, drop_prefix: None }
        }
    };

    let announces = auth.epochs().map(|b| b.announces()).unwrap_or(&[]);
    let saved = auth_store::save(&path, &topic, &key, auth.trust_entries(), announces)
        .map_err(|e| format!("failed to persist auth.state: {e}"))?;

    // Best-effort high-water mark update when a host file exists in `dir`.
    if let Err(e) = raise_auth_mark(dir, saved) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!("[invite] updating auth.state high-water mark failed: {e}");
        }
    }

    // If a mesh peer is currently running on `dir`, notify it so it picks up the grant live.
    if role == Role::Member && crate::sync::control::peer_running(dir) {
        let _ = crate::sync::control::append(dir, "grant", &hex_encode(&device));
    }

    Ok(Some(notice))
}

/// Grant `Role::Member` to `req.device_id` on a claimed/restricted board and persist `auth.state`.
///
/// Convenience wrapper around [`grant_device_on_disk`].
pub fn grant_and_persist_member(
    dir: &Path,
    board: &BoardSecret,
    auth: &mut AuthSession,
    req: JoinRequest,
    now_ms: u64,
) -> Result<bool, String> {
    grant_device_on_disk(dir, board, auth, req, Role::Member, None, now_ms).map(|n| n.is_some())
}

const INVITE_USES_FILE: &str = "invite-uses.json";

fn invite_uses_path(state_dir: &Path, topic: &[u8; 32]) -> PathBuf {
    state_dir
        .join(crate::sync::tree::SYNC_DIR)
        .join(hex_encode(topic))
        .join(INVITE_USES_FILE)
}

fn load_invite_uses(state_dir: &Path, topic: &[u8; 32]) -> BTreeMap<InviteId, u32> {
    let path = invite_uses_path(state_dir, topic);
    let Ok(bytes) = std::fs::read(&path) else {
        return BTreeMap::new();
    };
    let Ok(raw) = serde_json::from_slice::<BTreeMap<String, u32>>(&bytes) else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (k, v) in raw {
        if let Some(id) = parse_hex::<16>(&k) {
            out.insert(id, v);
        }
    }
    out
}

fn save_invite_uses(state_dir: &Path, topic: &[u8; 32], uses: &BTreeMap<InviteId, u32>) -> Result<(), String> {
    let path = invite_uses_path(state_dir, topic);
    let raw: BTreeMap<String, u32> = uses.iter().map(|(id, &count)| (hex_encode(id), count)).collect();
    let bytes = serde_json::to_vec(&raw).map_err(|e| format!("encode invite-uses.json: {e}"))?;
    crate::sync::recovery::write_private(&path, &bytes)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

fn prune_stale_invite_uses(state_dir: &Path, topic: &[u8; 32], machine: &mut InviteHostMachine) {
    let stale: Vec<InviteId> = machine
        .uses()
        .keys()
        .copied()
        .filter(|id| !state_dir.join(record_path(id)).exists())
        .collect();
    if stale.is_empty() {
        return;
    }
    let mut updated = machine.uses().clone();
    for id in stale {
        updated.remove(&id);
    }
    if save_invite_uses(state_dir, topic, &updated).is_ok() {
        machine.load_uses(updated);
    }
}

fn write_record_atomic(dir: &Path, rec: &InviteRecord) -> Result<PathBuf, String> {
    let rel = record_path(&rec.link.id());
    let dest = dir.join(&rel);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let tmp = dest.with_extension(format!("rec.tmp.{}.{:08x}", std::process::id(), rand::random::<u32>()));
    std::fs::write(&tmp, rec.encode()).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {} -> {}: {e}", tmp.display(), dest.display())
    })?;
    Ok(dest)
}

/// Generate a fresh unrecorded invite link (`inv1.…`) for `board` valid for `ttl_ms`.
pub fn draft_invite(board: &BoardSecret, auth: &AuthSession, ttl_ms: u64, now_ms: u64) -> Result<InviteLink, String> {
    if !may_make_invite(auth) {
        return Err("this device can't invite people to the board".to_string());
    }
    let board_id = board_id_of(&board.topic());
    Ok(InviteLink::generate(board_id, now_ms, ttl_ms))
}

/// Activate `fragment` (`inv1.…` or URL ending in `#inv1.…`) on disk at `<dir>/invites/<id>.rec`.
/// If already recorded and live, returns the existing honored record without rewriting it.
#[allow(clippy::too_many_arguments)]
pub fn activate_invite_on_disk(
    dir: &Path,
    board: &BoardSecret,
    auth: &AuthSession,
    me: &DeviceKey,
    fragment: &str,
    target: Option<&str>,
    title: Option<&str>,
    by_name: Option<&str>,
    now_ms: u64,
) -> Result<InviteRecord, String> {
    if !may_make_invite(auth) {
        return Err("this device can't invite people to the board".to_string());
    }
    let link = InviteLink::parse(fragment).ok_or_else(|| "not an invite link".to_string())?;
    let board_id = board_id_of(&board.topic());
    if link.board != board_id {
        return Err("that invite is for another board".to_string());
    }
    let id = link.id();
    let path = dir.join(record_path(&id));
    if let Ok(text) = std::fs::read_to_string(&path) {
        match check_existing_record(&text, &id, &board_id, |m, r| honors_invite(auth, m, r), now_ms) {
            Ok(ActivateCheck::AlreadyLive) => {
                if let Some(rec) = InviteRecord::decode(&text) {
                    return Ok(rec);
                }
            }
            Err(e) => return Err(e.as_str().to_string()),
            Ok(ActivateCheck::NeedsWrite) => {}
        }
    }
    if link.expired(now_ms) {
        return Err("that invite has expired".to_string());
    }
    let rec = InviteRecord::create(me, link, now_ms).with_label(
        me,
        target,
        title.unwrap_or(""),
        by_name.unwrap_or(""),
    );
    write_record_atomic(dir, &rec)?;
    Ok(rec)
}

/// Create and immediately record a new invite link (`inv1.…`) in `<dir>/invites/<id>.rec`.
#[allow(clippy::too_many_arguments)]
pub fn create_invite_on_disk(
    dir: &Path,
    board: &BoardSecret,
    auth: &AuthSession,
    me: &DeviceKey,
    ttl_ms: u64,
    target: Option<&str>,
    title: Option<&str>,
    by_name: Option<&str>,
    now_ms: u64,
) -> Result<(InviteLink, InviteRecord), String> {
    let link = draft_invite(board, auth, ttl_ms, now_ms)?;
    let rec = activate_invite_on_disk(dir, board, auth, me, &link.encode(), target, title, by_name, now_ms)?;
    Ok((link, rec))
}

/// Options for [`create_invite_with_opts`].
#[derive(Clone, Debug)]
pub struct CreateInviteOpts<'a> {
    pub ttl_ms: u64,
    pub target: Option<&'a str>,
    pub title: Option<&'a str>,
    pub by_name: Option<&'a str>,
    /// Maximum number of approvals (`None` = unlimited).
    pub max_uses: Option<u32>,
    pub approval: ApprovalPolicy,
    /// Role conferred on approval (`Member`, `Viewer`, or `Drop`; defaults to `Member`).
    pub grant_role: Role,
    /// Optional drop-prefix root when `grant_role == Role::Drop`.
    pub drop_prefix: Option<String>,
}

impl<'a> CreateInviteOpts<'a> {
    /// Convenience options for a single-use invite (`max_uses = Some(1)`).
    pub fn single_use(ttl_ms: u64, approval: ApprovalPolicy) -> Self {
        Self {
            ttl_ms,
            target: None,
            title: None,
            by_name: None,
            max_uses: Some(1),
            approval,
            grant_role: Role::Member,
            drop_prefix: None,
        }
    }
}

/// Create and atomically record a new invite link (`inv1.…`) with signed [`InvitePolicy`] options
/// in `<state_dir>/invites/<id>.rec`.
pub fn create_invite_with_opts(
    state_dir: &Path,
    board: &BoardSecret,
    auth: &AuthSession,
    me: &DeviceKey,
    opts: CreateInviteOpts<'_>,
    now_ms: u64,
) -> Result<(InviteLink, InviteRecord), String> {
    if opts.grant_role == Role::Admin {
        return Err("cannot create an invite granting Admin role".to_string());
    }
    if opts.grant_role != Role::Drop && opts.drop_prefix.is_some() {
        return Err("drop_prefix is only valid for Drop role invites".to_string());
    }
    if let Some(ref prefix) = opts.drop_prefix {
        if !is_valid_drop_prefix(prefix) {
            return Err(format!("invalid drop prefix: {prefix:?}"));
        }
    }
    let link = draft_invite(board, auth, opts.ttl_ms, now_ms)?;
    let rec = if opts.grant_role == Role::Member && opts.drop_prefix.is_none() {
        let mut rec = InviteRecord::create(me, link, now_ms).with_label(
            me,
            opts.target,
            opts.title.unwrap_or(""),
            opts.by_name.unwrap_or(""),
        );
        if opts.max_uses.is_some() || opts.approval != ApprovalPolicy::Manual {
            rec = rec.with_policy(me, opts.max_uses, opts.approval);
        }
        rec
    } else {
        InviteRecord::create_with_policy_and_grant(
            me,
            link,
            now_ms,
            opts.max_uses,
            opts.approval,
            opts.grant_role,
            opts.drop_prefix,
        )
        .ok_or_else(|| "invalid invite policy or grant".to_string())?
        .with_label(
            me,
            opts.target,
            opts.title.unwrap_or(""),
            opts.by_name.unwrap_or(""),
        )
    };
    write_record_atomic(state_dir, &rec)?;
    Ok((link, rec))
}

/// Read all honored invite records under `<dir>/invites/*.rec` for `board`.
pub fn read_honored_records(dir: &Path, board: &BoardId, auth: &AuthSession) -> Vec<InviteRecord> {
    let mut out = Vec::new();
    let invites_dir = dir.join(INVITES_DIR);
    let Ok(entries) = std::fs::read_dir(&invites_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_record_filename(name) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
        if let Some(rec) = decode_honored_record(name, &text, board, |maker, revoker| {
            honors_invite(auth, maker, revoker)
        }) {
            out.push(rec);
        }
    }
    out
}

/// List live invites on disk for `board`, newest first (ties broken by invite id).
pub fn list_live_invites(
    dir: &Path,
    board: &BoardSecret,
    auth: &AuthSession,
    me: &DeviceKey,
    now_ms: u64,
) -> Vec<InviteSummary> {
    let board_id = board_id_of(&board.topic());
    let my_id = me.id();
    let uses_map = load_invite_uses(dir, &board.topic());
    let mut live: Vec<InviteRecord> = read_honored_records(dir, &board_id, auth)
        .into_iter()
        .filter(|r| r.status(now_ms) == InviteStatus::Live)
        .collect();
    live.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then_with(|| a.link.id().cmp(&b.link.id())));
    live.into_iter()
        .map(|r| {
            let label = r.valid_label().cloned();
            let id_bytes = r.link.id();
            let max_uses = r.max_uses();
            let uses = uses_map.get(&id_bytes).copied().unwrap_or(0);
            let auto_approve = r.approval_policy() == ApprovalPolicy::Auto;
            InviteSummary {
                id_bytes,
                id: hex_encode(&id_bytes),
                by_bytes: r.by,
                by: hex_encode(&r.by),
                by_name: label.as_ref().map_or_else(String::new, |l| l.by_name.clone()),
                mine: r.by == my_id,
                may_revoke: honors_invite(auth, r.by, Some(my_id)),
                created_ms: r.created_ms,
                expires_ms: r.link.expires_ms,
                target: label.as_ref().and_then(|l| l.target.clone()),
                title: label.map_or_else(String::new, |l| l.title),
                max_uses,
                uses,
                auto_approve,
            }
        })
        .collect()
}

/// Revoke a live invite record `id` on disk. Returns `Ok(true)` if revoked, `Ok(false)` if no
/// such live invite exists or `me` is not permitted to revoke it.
pub fn revoke_invite_on_disk(
    dir: &Path,
    board: &BoardSecret,
    auth: &AuthSession,
    me: &DeviceKey,
    id: &InviteId,
    now_ms: u64,
) -> Result<bool, String> {
    let board_id = board_id_of(&board.topic());
    let rel = record_path(id);
    let path = dir.join(&rel);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(false);
    };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let Some(mut rec) = decode_honored_record(name, &text, &board_id, |maker, revoker| {
        honors_invite(auth, maker, revoker)
    }) else {
        return Ok(false);
    };
    if rec.status(now_ms) != InviteStatus::Live || !honors_invite(auth, rec.by, Some(me.id())) {
        return Ok(false);
    }
    rec.revoke(me, now_ms);
    write_record_atomic(dir, &rec)?;
    Ok(true)
}

/// Delete up to [`PRUNE_MAX`] prunable invite records from `<dir>/invites/` when this device
/// may both answer and make invites. Returns how many files were deleted.
pub fn prune_prunable_records(dir: &Path, board: &BoardId, auth: &AuthSession, now_ms: u64) -> usize {
    if !may_answer_invite(auth, None) || !may_make_invite(auth) {
        return 0;
    }
    let invites_dir = dir.join(INVITES_DIR);
    let Ok(entries) = std::fs::read_dir(&invites_dir) else {
        return 0;
    };
    let mut pruned = 0;
    for entry in entries.flatten() {
        if pruned >= PRUNE_MAX {
            break;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_record_filename(name) {
            continue;
        }
        let path = entry.path();
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        if is_prunable_record(&text, board, now_ms) && std::fs::remove_file(&path).is_ok() {
            pruned += 1;
        }
    }
    pruned
}

fn topic_of_link(link: &str) -> Option<[u8; 32]> {
    let ticket = link.rsplit_once('#').map_or(link, |(_, t)| t);
    let decoded = decode_ticket(ticket)?;
    Some(decoded.board.topic())
}

fn build_endpoint(
    discovery: &DiscoveryConfig,
    iroh_net: Option<&IrohNet>,
    lookup: MeshAddressLookup,
    secret_key: Option<SecretKey>,
) -> iroh::endpoint::Builder {
    let mut b = match iroh_net {
        Some(net) => net
            .builder(discovery.mode.uses_n0())
            .portmapper_config(crate::net::transport::portmapper_config())
            .transport_config(crate::net::transport::mesh_quic_config()),
        None => crate::net::rendezvous::endpoint_builder(discovery),
    }
    .address_lookup(lookup);
    if let Some(sk) = secret_key {
        b = b.secret_key(sk);
    }
    b
}

fn broadcast_msg(sender: &GossipSender, cipher: &Arc<MeshCipher>, msg: &InviteMsg) {
    let bytes = cipher.seal(&msg.encode());
    let sender = sender.clone();
    tokio::spawn(async move {
        if let Err(e) = sender.broadcast(bytes.into()).await {
            eprintln!("[invite] send failed: {e}");
        }
    });
}

/// Configuration for [`InviteHost`].
pub struct InviteHostConfig {
    /// Board directory containing `invites/*.rec` and `.riftpipe-sync/<topic>/auth.state`.
    pub dir: PathBuf,
    /// The board secret whose invites this host serves and whose ticket it seals on approval.
    pub board: BoardSecret,
    /// Optional `TicketV2` extensions carried in the sealed board link.
    pub exts: Vec<(u8, Vec<u8>)>,
    /// Discovery configuration (pkarr relays used for invite-channel rendezvous).
    pub discovery: DiscoveryConfig,
    /// Optional explicit relay/pkarr network override (defaults to `IrohNet::from_env()`).
    pub iroh_net: Option<IrohNet>,
    /// Optional iroh endpoint secret key (defaults to `<dir>/.riftpipe-host[.v2]` if present).
    pub endpoint_key: Option<SecretKey>,
    /// Optional device signing key (defaults to `<dir>/.device`).
    pub device_key: Option<DeviceKey>,
    /// Default display name included in signed invite answers ("Approved by …").
    pub by_name: String,
    /// Optional channel notified immediately whenever an approval grants a device.
    pub grant_notify: Option<mpsc::UnboundedSender<GrantNotice>>,
}

struct HostChannel {
    sender: GossipSender,
    cipher: Arc<MeshCipher>,
    _rendezvous: Option<Rendezvous>,
    rx_task: JoinHandle<()>,
}

impl Drop for HostChannel {
    fn drop(&mut self) {
        self.rx_task.abort();
    }
}

enum HostCmd {
    Wake,
    Answer {
        device: DeviceId,
        approve: bool,
        by_name: Option<String>,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    Shutdown(oneshot::Sender<()>),
}

enum ChannelEvent {
    Msg { invite: InviteId, msg: Box<InviteMsg> },
    Closed(InviteId),
}

/// Native async host driver over `iroh` + `iroh-gossip` + [`Rendezvous`], wrapping
/// [`InviteHostMachine`].
pub struct InviteHost {
    board_id: BoardId,
    endpoint_addr: EndpointAddr,
    cmd_tx: mpsc::UnboundedSender<HostCmd>,
    pending_rx: watch::Receiver<Vec<PendingInviteRequest>>,
    task: JoinHandle<()>,
}

impl InviteHost {
    /// Bind an iroh endpoint + gossip router and start serving invites for `cfg.dir`.
    pub async fn start(cfg: InviteHostConfig) -> Result<Self, String> {
        Self::start_inner(cfg, None).await
    }

    /// Like [`Self::start`], but seal `board_ticket` (e.g. a live mesh host's `t2.` ticket)
    /// into approved invite responses instead of encoding this invite host's own endpoint.
    pub async fn start_with_ticket(
        cfg: InviteHostConfig,
        board_ticket: String,
    ) -> Result<Self, String> {
        Self::start_inner(cfg, Some(board_ticket)).await
    }

    /// Start serving invites on an existing shared [`MeshNode`] without binding a new
    /// `iroh::Endpoint` or `Router`. Shutting down this [`InviteHost`] unsubscribes its
    /// invite channels while leaving `node` running for sibling shares and invite hosts.
    pub async fn start_on_node(
        node: &MeshNode,
        cfg: InviteHostConfig,
        board_ticket: Option<String>,
    ) -> Result<Self, String> {
        let device_key = match cfg.device_key {
            Some(k) => k,
            None => load_or_create_device(&cfg.dir).map_err(|e| format!("load device key: {e}"))?,
        };
        let auth = load_auth_session(&cfg.dir, &cfg.board, &device_key)?;
        let endpoint = node.endpoint().clone();
        let gossip = node.gossip().clone();
        let lookup = node.lookup().clone();
        let endpoint_addr = node.addr().await;
        let mut discovery = cfg.discovery;
        if discovery.pkarr_relays.is_none() {
            discovery.pkarr_relays = node.discovery().pkarr_relays.clone();
        }

        let board_id = board_id_of(&cfg.board.topic());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<HostCmd>();
        let (pending_tx, pending_rx) = watch::channel::<Vec<PendingInviteRequest>>(Vec::new());

        let task = tokio::spawn(run_host_loop(
            HostLoopArgs {
                dir: cfg.dir,
                board: cfg.board,
                board_id,
                exts: cfg.exts,
                discovery,
                default_by_name: cfg.by_name,
                device_key,
                auth,
                endpoint,
                lookup,
                gossip,
                owner: InviteEndpointOwner::Shared(node.clone()),
                ticket_override: board_ticket,
                grant_notify: cfg.grant_notify,
                relay_only: node.relay_only(),
            },
            cmd_rx,
            pending_tx,
        ));

        let _ = cmd_tx.send(HostCmd::Wake);

        Ok(Self { board_id, endpoint_addr, cmd_tx, pending_rx, task })
    }

    async fn start_inner(
        cfg: InviteHostConfig,
        ticket_override: Option<String>,
    ) -> Result<Self, String> {
        let device_key = match cfg.device_key {
            Some(k) => k,
            None => load_or_create_device(&cfg.dir).map_err(|e| format!("load device key: {e}"))?,
        };
        let endpoint_key = match cfg.endpoint_key {
            Some(sk) => Some(sk),
            None => read_host(&cfg.dir)
                .map_err(|e| format!("read host file: {e}"))?
                .map(|h| h.secret_key()),
        };
        let auth = load_auth_session(&cfg.dir, &cfg.board, &device_key)?;

        let lookup = MeshAddressLookup::default();
        let endpoint = build_endpoint(&cfg.discovery, cfg.iroh_net.as_ref(), lookup.clone(), endpoint_key)
            .bind()
            .await
            .map_err(|e| format!("bind iroh endpoint: {e}"))?;
        let _ = tokio::time::timeout(Duration::from_secs(5), endpoint.online()).await;
        let endpoint_addr = endpoint.addr();

        let gossip = Gossip::builder().spawn(endpoint.clone());
        let router = Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .spawn();

        let board_id = board_id_of(&cfg.board.topic());
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<HostCmd>();
        let (pending_tx, pending_rx) = watch::channel::<Vec<PendingInviteRequest>>(Vec::new());

        let task = tokio::spawn(run_host_loop(
            HostLoopArgs {
                dir: cfg.dir,
                board: cfg.board,
                board_id,
                exts: cfg.exts,
                discovery: cfg.discovery,
                default_by_name: cfg.by_name,
                device_key,
                auth,
                endpoint,
                lookup,
                gossip,
                owner: InviteEndpointOwner::Owned(router),
                ticket_override,
                grant_notify: cfg.grant_notify,
                relay_only: false,
            },
            cmd_rx,
            pending_tx,
        ));

        // Trigger an immediate initial record read + channel join.
        let _ = cmd_tx.send(HostCmd::Wake);

        Ok(Self { board_id, endpoint_addr, cmd_tx, pending_rx, task })
    }

    pub fn board_id(&self) -> BoardId {
        self.board_id
    }

    pub fn endpoint_addr(&self) -> &EndpointAddr {
        &self.endpoint_addr
    }

    /// Ask the host loop to re-read `<dir>/invites/*.rec` immediately (e.g. after a local create or revoke).
    pub fn wake(&self) {
        let _ = self.cmd_tx.send(HostCmd::Wake);
    }

    /// Snapshot of currently pending invite requests.
    pub fn pending_requests(&self) -> Vec<PendingInviteRequest> {
        self.pending_rx.borrow().clone()
    }

    /// Watch receiver notified whenever the pending request list changes.
    pub fn subscribe_requests(&self) -> watch::Receiver<Vec<PendingInviteRequest>> {
        self.pending_rx.clone()
    }

    /// Approve `device`'s pending invite request. On a restricted/claimed board this grants
    /// `Role::Member` in `auth.state` before sealing and sending the board's `TicketV2` link.
    pub async fn approve(&self, device: DeviceId, by_name: Option<&str>) -> Result<bool, String> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(HostCmd::Answer { device, approve: true, by_name: by_name.map(str::to_string), reply })
            .map_err(|_| "invite host stopped".to_string())?;
        rx.await.map_err(|_| "invite host stopped".to_string())?
    }

    /// Deny `device`'s pending invite request.
    pub async fn deny(&self, device: DeviceId, by_name: Option<&str>) -> Result<bool, String> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(HostCmd::Answer { device, approve: false, by_name: by_name.map(str::to_string), reply })
            .map_err(|_| "invite host stopped".to_string())?;
        rx.await.map_err(|_| "invite host stopped".to_string())?
    }

    /// Stop serving invites and cleanly shut down the iroh router and endpoint.
    pub async fn shutdown(self) {
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(HostCmd::Shutdown(tx)).is_ok() {
            let _ = rx.await;
        }
        let _ = self.task.await;
    }
}

enum InviteEndpointOwner {
    Owned(Router),
    Shared(#[allow(dead_code)] MeshNode),
}

struct HostLoopArgs {
    dir: PathBuf,
    board: BoardSecret,
    board_id: BoardId,
    exts: Vec<(u8, Vec<u8>)>,
    discovery: DiscoveryConfig,
    default_by_name: String,
    device_key: DeviceKey,
    auth: AuthSession,
    endpoint: Endpoint,
    lookup: MeshAddressLookup,
    gossip: Gossip,
    owner: InviteEndpointOwner,
    ticket_override: Option<String>,
    grant_notify: Option<mpsc::UnboundedSender<GrantNotice>>,
    relay_only: bool,
}

fn spawn_invites_watcher(state_dir: &Path) -> (Option<RecommendedWatcher>, mpsc::UnboundedReceiver<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let invites_dir = state_dir.join(INVITES_DIR);
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(ev) = res else {
            let _ = tx.send(());
            return;
        };
        if ev.need_rescan() {
            let _ = tx.send(());
            return;
        }
        if !crate::sync::tree::is_change(&ev.kind) {
            return;
        }
        let relevant = ev.paths.iter().any(|p| {
            let name = p.file_name().and_then(|n| n.to_str());
            p == &invites_dir
                || name == Some(INVITES_DIR)
                || name.is_some_and(is_record_filename)
        });
        if relevant {
            let _ = tx.send(());
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[invite] watcher failed to start ({e}); falling back to periodic poll");
            return (None, rx);
        }
    };
    if let Err(e) = watcher.watch(state_dir, RecursiveMode::NonRecursive) {
        eprintln!("[invite] watcher failed on {} ({e}); falling back to periodic poll", state_dir.display());
        return (None, rx);
    }
    let invites_dir = state_dir.join(INVITES_DIR);
    if invites_dir.is_dir() {
        let _ = watcher.watch(&invites_dir, RecursiveMode::NonRecursive);
    }
    (Some(watcher), rx)
}

async fn run_host_loop(
    mut args: HostLoopArgs,
    mut cmd_rx: mpsc::UnboundedReceiver<HostCmd>,
    pending_tx: watch::Sender<Vec<PendingInviteRequest>>,
) {
    let mut machine = InviteHostMachine::new(args.board_id);
    machine.load_uses(load_invite_uses(&args.dir, &args.board.topic()));
    let mut channels: HashMap<InviteId, HostChannel> = HashMap::new();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<ChannelEvent>();
    let (mut watcher, mut watch_rx) = spawn_invites_watcher(&args.dir);
    let mut invites_dir_watched = args.dir.join(INVITES_DIR).is_dir();
    let mut watch_open = watcher.is_some();
    let mut tick = interval(Duration::from_millis(TICK_MS));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                match cmd {
                    HostCmd::Wake => {
                        let now = now_ms();
                        let fx = machine.on_wake(now);
                        apply_host_effects(&mut args, &mut machine, &mut channels, &ev_tx, &pending_tx, fx, now).await;
                    }
                    HostCmd::Answer { device, approve, by_name, reply } => {
                        let res = handle_host_answer(
                            &mut args,
                            &mut machine,
                            &channels,
                            &pending_tx,
                            device,
                            approve,
                            by_name.as_deref(),
                        );
                        let _ = reply.send(res);
                    }
                    HostCmd::Shutdown(done) => {
                        channels.clear();
                        if let InviteEndpointOwner::Owned(router) = args.owner {
                            let _ = router.shutdown().await;
                            args.endpoint.close().await;
                        }
                        let _ = done.send(());
                        return;
                    }
                }
            }
            ev = watch_rx.recv(), if watch_open => {
                if ev.is_none() {
                    watch_open = false;
                    continue;
                }
                while watch_rx.try_recv().is_ok() {}
                let invites_dir = args.dir.join(INVITES_DIR);
                if !invites_dir_watched && invites_dir.is_dir() {
                    if let Some(w) = watcher.as_mut() {
                        if w.watch(&invites_dir, RecursiveMode::NonRecursive).is_ok() {
                            invites_dir_watched = true;
                        }
                    }
                }
                let now = now_ms();
                let fx = machine.on_wake(now);
                apply_host_effects(&mut args, &mut machine, &mut channels, &ev_tx, &pending_tx, fx, now).await;
            }
            ev = ev_rx.recv() => {
                let Some(ev) = ev else { continue };
                match ev {
                    ChannelEvent::Closed(id) => {
                        channels.remove(&id);
                        machine.on_channel_closed(&id);
                    }
                    ChannelEvent::Msg { invite, msg } => {
                        let may_answer = may_answer_invite(&args.auth, None);
                        let auth_ref = &args.auth;
                        let key_ref = &args.device_key;
                        let fx = machine.on_message(
                            invite,
                            *msg,
                            may_answer,
                            |by| may_answer_invite(auth_ref, Some(by)),
                            || clone_device_key(key_ref),
                            now_ms(),
                        );
                        let auto_approves = apply_sync_host_effects(&channels, &machine, &args.auth, &pending_tx, fx);
                        for device in auto_approves {
                            if let Err(e) = handle_host_answer(
                                &mut args,
                                &mut machine,
                                &channels,
                                &pending_tx,
                                device,
                                true,
                                None,
                            ) {
                                eprintln!("[invite] auto-approve failed for {}: {e}", hex_encode(&device));
                            }
                        }
                    }
                }
            }
            _ = tick.tick() => {
                let now = now_ms();
                let fx = machine.on_tick(now);
                apply_host_effects(&mut args, &mut machine, &mut channels, &ev_tx, &pending_tx, fx, now).await;
            }
        }
    }

    channels.clear();
    if let InviteEndpointOwner::Owned(router) = args.owner {
        let _ = router.shutdown().await;
        args.endpoint.close().await;
    }
}

fn publish_pending(machine: &InviteHostMachine, auth: &AuthSession, pending_tx: &watch::Sender<Vec<PendingInviteRequest>>) {
    let items = if may_answer_invite(auth, None) {
        machine.pending_requests().map(PendingInviteRequest::from_pending).collect()
    } else {
        Vec::new()
    };
    let _ = pending_tx.send(items);
}

fn apply_sync_host_effects(
    channels: &HashMap<InviteId, HostChannel>,
    machine: &InviteHostMachine,
    auth: &AuthSession,
    pending_tx: &watch::Sender<Vec<PendingInviteRequest>>,
    effects: Vec<InviteHostEffect>,
) -> Vec<DeviceId> {
    let mut notify = false;
    let mut auto_approves = Vec::new();
    for fx in effects {
        match fx {
            InviteHostEffect::Send { invite, msg } => {
                if let Some(ch) = channels.get(&invite) {
                    broadcast_msg(&ch.sender, &ch.cipher, &msg);
                }
            }
            InviteHostEffect::NotifyUi => notify = true,
            InviteHostEffect::AutoApprove { device, .. } => auto_approves.push(device),
            InviteHostEffect::ReadRecords
            | InviteHostEffect::PruneRecords
            | InviteHostEffect::JoinChannel(_)
            | InviteHostEffect::LeaveChannel(_) => {}
        }
    }
    if notify {
        publish_pending(machine, auth, pending_tx);
    }
    auto_approves
}

async fn apply_host_effects(
    args: &mut HostLoopArgs,
    machine: &mut InviteHostMachine,
    channels: &mut HashMap<InviteId, HostChannel>,
    ev_tx: &mpsc::UnboundedSender<ChannelEvent>,
    pending_tx: &watch::Sender<Vec<PendingInviteRequest>>,
    effects: Vec<InviteHostEffect>,
    tick_now: u64,
) {
    let mut pending_effects = effects;
    loop {
        let mut to_join = Vec::new();
        let mut should_prune = false;
        let mut should_notify = false;
        let mut should_read = false;

        for fx in pending_effects {
            match fx {
                InviteHostEffect::ReadRecords => should_read = true,
                InviteHostEffect::LeaveChannel(id) => {
                    channels.remove(&id);
                }
                InviteHostEffect::JoinChannel(link) => to_join.push(link),
                InviteHostEffect::PruneRecords => should_prune = true,
                InviteHostEffect::Send { invite, msg } => {
                    if let Some(ch) = channels.get(&invite) {
                        broadcast_msg(&ch.sender, &ch.cipher, &msg);
                    }
                }
                InviteHostEffect::NotifyUi => should_notify = true,
                InviteHostEffect::AutoApprove { .. } => {}
            }
        }

        for link in to_join {
            let id = link.id();
            if channels.contains_key(&id) {
                continue;
            }
            let secret = link.channel_secret();
            let topic = match args.gossip.subscribe(topic_of(&BoardSecret::Legacy(secret)), Vec::new()).await {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("[invite] couldn't subscribe to invite channel {}: {e}", hex_encode(&id));
                    continue;
                }
            };
            let (sender, receiver) = topic.split();
            let rendezvous = if args.relay_only {
                None
            } else {
                Rendezvous::spawn_channel(
                    args.endpoint.clone(),
                    args.lookup.clone(),
                    sender.clone(),
                    secret,
                    &args.discovery,
                    true,
                )
            };
            let cipher = Arc::new(MeshCipher::from_secret(&secret));
            let rx_task = spawn_host_channel_rx(id, receiver, cipher.clone(), ev_tx.clone());
            channels.insert(id, HostChannel { sender, cipher, _rendezvous: rendezvous, rx_task });
            machine.on_channel_joined(id);
        }

        if should_prune {
            let _ = prune_prunable_records(&args.dir, &args.board_id, &args.auth, now_ms());
            prune_stale_invite_uses(&args.dir, &args.board.topic(), machine);
        }

        if should_notify {
            publish_pending(machine, &args.auth, pending_tx);
        }

        if should_read {
            if let Ok(fresh_auth) = load_auth_session(&args.dir, &args.board, &args.device_key) {
                args.auth = fresh_auth;
            }
            let fresh = read_honored_records(&args.dir, &args.board_id, &args.auth);
            pending_effects = machine.on_records_loaded(fresh, tick_now);
            continue;
        }

        break;
    }
}

fn spawn_host_channel_rx(
    id: InviteId,
    mut receiver: GossipReceiver,
    cipher: Arc<MeshCipher>,
    ev_tx: mpsc::UnboundedSender<ChannelEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(ev) = receiver.next().await {
            let Ok(Event::Received(m)) = ev else { continue };
            let Some(msg) = cipher.open(&m.content).and_then(|p| InviteMsg::decode(&p)) else { continue };
            if ev_tx.send(ChannelEvent::Msg { invite: id, msg: Box::new(msg) }).is_err() {
                return;
            }
        }
        let _ = ev_tx.send(ChannelEvent::Closed(id));
    })
}

fn handle_host_answer(
    args: &mut HostLoopArgs,
    machine: &mut InviteHostMachine,
    channels: &HashMap<InviteId, HostChannel>,
    pending_tx: &watch::Sender<Vec<PendingInviteRequest>>,
    device: DeviceId,
    approve: bool,
    by_name: Option<&str>,
) -> Result<bool, String> {
    let now = now_ms();
    let signer_name = by_name.unwrap_or(&args.default_by_name);
    if !approve {
        if machine.live_pending_for(&device, now).is_none() {
            return Ok(false);
        }
        if !may_answer_invite(&args.auth, None) {
            return Ok(false);
        }
        let Some(effects) = machine.answer_request(
            &args.device_key,
            signer_name,
            &device,
            |_| Verdict::Deny,
            now,
        ) else {
            publish_pending(machine, &args.auth, pending_tx);
            return Ok(false);
        };
        let _ = apply_sync_host_effects(channels, machine, &args.auth, pending_tx, effects);
        return Ok(true);
    }

    let Some(plan) = machine.prepare_approval(&device, now) else {
        publish_pending(machine, &args.auth, pending_tx);
        return Ok(false);
    };
    if !may_answer_invite(&args.auth, None) {
        return Ok(false);
    }

    // Read configured role & drop prefix from the invite record before any revocation.
    let (grant_role, drop_prefix) = machine
        .records()
        .get(&plan.invite)
        .and_then(|rec| rec.valid_grant())
        .map_or((Role::Member, None), |g| (g.role, g.drop_prefix.clone()));

    // 1. Persist usage increment BEFORE sealing.
    let mut next_uses = machine.uses().clone();
    next_uses.insert(plan.invite, plan.next_uses);
    save_invite_uses(&args.dir, &args.board.topic(), &next_uses)?;

    // 2. If this approval exhausts `max_uses`, persist signed revocation BEFORE sealing.
    let revoked_rec = if plan.exhausts {
        if let Some(mut rec) = machine.records().get(&plan.invite).cloned() {
            rec.revoke(&args.device_key, now);
            write_record_atomic(&args.dir, &rec)?;
            Some(rec)
        } else {
            None
        }
    } else {
        None
    };

    // 3. Grant & persist configured role BEFORE sealing.
    let Some(notice) = grant_device_on_disk(
        &args.dir,
        &args.board,
        &mut args.auth,
        plan.pending.req.request.clone(),
        grant_role,
        drop_prefix.as_deref(),
        now,
    )? else {
        return Ok(false);
    };
    if let Some(tx) = &args.grant_notify {
        let _ = tx.send(notice);
    }

    // 4. Seal board link and commit approval in the state machine.
    let link = args
        .ticket_override
        .clone()
        .unwrap_or_else(|| encode_ticket(&args.board, &args.endpoint.addr(), &args.exts));
    let sealed = seal_board_link(&link, &plan.invite, &plan.pending.req);
    let Some(effects) = machine.commit_approval(
        &args.device_key,
        signer_name,
        &device,
        &plan,
        sealed,
        revoked_rec,
        now,
    ) else {
        publish_pending(machine, &args.auth, pending_tx);
        return Ok(false);
    };
    let _ = apply_sync_host_effects(channels, machine, &args.auth, pending_tx, effects);
    Ok(true)
}

/// Configuration for [`InviteJoiner`].
pub struct InviteJoinConfig {
    /// Invite link (`inv1.…` or URL ending in `#inv1.…`).
    pub link: String,
    /// Display name sent in the signed join request.
    pub name: String,
    /// Requester's device key (used to sign the request and decrypt the sealed board link).
    pub device_key: DeviceKey,
    /// Discovery configuration (pkarr relays used for invite-channel rendezvous).
    pub discovery: DiscoveryConfig,
    /// Optional explicit relay/pkarr network override (defaults to `IrohNet::from_env()`).
    pub iroh_net: Option<IrohNet>,
}

/// Native async requester driver over `iroh` + `iroh-gossip` + [`Rendezvous`], wrapping
/// [`InviteJoinMachine`].
pub struct InviteJoiner {
    invite: InviteLink,
    safety_code: String,
    outcome_rx: oneshot::Receiver<InviteOutcome>,
    cancel_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl InviteJoiner {
    /// Parse `cfg.link`, join its invite channel, send the signed request, and expose
    /// [`Self::safety_code`] immediately.
    pub async fn start(cfg: InviteJoinConfig) -> Result<Self, String> {
        let invite = InviteLink::parse(&cfg.link).ok_or_else(|| "not an invite link".to_string())?;
        let now = now_ms();
        let (outcome_tx, outcome_rx) = oneshot::channel();
        if invite.expired(now) {
            let _ = outcome_tx.send(InviteOutcome::Expired);
            return Ok(Self {
                invite,
                safety_code: String::new(),
                outcome_rx,
                cancel_tx: None,
                task: None,
            });
        }

        let lookup = MeshAddressLookup::default();
        let endpoint = build_endpoint(&cfg.discovery, cfg.iroh_net.as_ref(), lookup.clone(), None)
            .bind()
            .await
            .map_err(|e| format!("bind iroh endpoint: {e}"))?;
        let _ = tokio::time::timeout(Duration::from_secs(5), endpoint.online()).await;

        let gossip = Gossip::builder().spawn(endpoint.clone());
        let router = Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .spawn();

        let secret = invite.channel_secret();
        let topic = gossip
            .subscribe(topic_of(&BoardSecret::Legacy(secret)), Vec::new())
            .await
            .map_err(|e| format!("subscribe invite channel: {e}"))?;
        let (sender, receiver) = topic.split();
        let rendezvous = Rendezvous::spawn_channel(
            endpoint.clone(),
            lookup,
            sender.clone(),
            secret,
            &cfg.discovery,
            false,
        );
        let cipher = Arc::new(MeshCipher::from_secret(&secret));
        let (machine, init_fx) = InviteJoinMachine::new(invite, cfg.device_key, &cfg.name, rand::random(), now);
        let safety_code = machine.safety_code();
        let (cancel_tx, cancel_rx) = oneshot::channel();

        let task = tokio::spawn(run_join_loop(
            machine,
            init_fx,
            sender,
            receiver,
            cipher,
            rendezvous,
            router,
            endpoint,
            cancel_rx,
            outcome_tx,
        ));

        Ok(Self {
            invite,
            safety_code,
            outcome_rx,
            cancel_tx: Some(cancel_tx),
            task: Some(task),
        })
    }

    pub fn invite(&self) -> InviteLink {
        self.invite
    }

    /// The safety code to compare out-of-band with the approving host (`""` if already expired).
    pub fn safety_code(&self) -> &str {
        &self.safety_code
    }

    /// Wait until the invite request settles (`Approved`, `Denied`, `Revoked`, or `Expired`).
    pub async fn wait(mut self) -> InviteOutcome {
        let outcome = self.outcome_rx.await.unwrap_or(InviteOutcome::Expired);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        outcome
    }

    /// Cancel the pending join request and shut down the invite channel.
    pub async fn cancel(mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

fn apply_join_effects(
    sender: &GossipSender,
    cipher: &Arc<MeshCipher>,
    rendezvous: &Option<Rendezvous>,
    effects: Vec<InviteJoinEffect>,
) -> bool {
    let mut stop = false;
    for fx in effects {
        match fx {
            InviteJoinEffect::Send(msg) => broadcast_msg(sender, cipher, &msg),
            InviteJoinEffect::WantPeers => {
                if let Some(r) = rendezvous {
                    r.want_peers();
                }
            }
            InviteJoinEffect::NotifyUi => {}
            InviteJoinEffect::Stop => stop = true,
        }
    }
    stop
}

#[allow(clippy::too_many_arguments)]
async fn run_join_loop(
    mut machine: InviteJoinMachine,
    init_fx: Vec<InviteJoinEffect>,
    sender: GossipSender,
    mut receiver: GossipReceiver,
    cipher: Arc<MeshCipher>,
    rendezvous: Option<Rendezvous>,
    router: Router,
    endpoint: Endpoint,
    mut cancel_rx: oneshot::Receiver<()>,
    outcome_tx: oneshot::Sender<InviteOutcome>,
) {
    let mut stopped = apply_join_effects(&sender, &cipher, &rendezvous, init_fx);
    if !stopped {
        let mut tick = interval(Duration::from_millis(TICK_MS));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = &mut cancel_rx => break,
                _ = tick.tick() => {
                    let fx = machine.on_tick(now_ms());
                    if apply_join_effects(&sender, &cipher, &rendezvous, fx) {
                        stopped = true;
                        break;
                    }
                }
                ev = receiver.next() => {
                    let ev = match ev {
                        Some(Ok(ev)) => ev,
                        Some(Err(_)) => continue,
                        None => break,
                    };
                    let fx = match ev {
                        Event::NeighborUp(_) | Event::NeighborDown(_) => {
                            let peers = receiver.neighbors().count();
                            machine.on_peers_changed(peers, now_ms())
                        }
                        Event::Received(m) => {
                            let Some(msg) = cipher.open(&m.content).and_then(|p| InviteMsg::decode(&p)) else {
                                continue;
                            };
                            machine.on_message(msg, topic_of_link)
                        }
                        _ => Vec::new(),
                    };
                    if apply_join_effects(&sender, &cipher, &rendezvous, fx) {
                        stopped = true;
                        break;
                    }
                }
            }
        }
    }
    if stopped {
        if let Some(outcome) = machine.outcome().cloned() {
            let _ = outcome_tx.send(outcome);
        }
    }
    drop(rendezvous);
    let _ = router.shutdown().await;
    endpoint.close().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::security::invite::{open_board_link, InviteRequest, INVITE_PRUNE_GRACE_MS, INVITE_TTL_MS};
    use riftpipe_core::security::keywrap::ClientEncKey;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "riftpipe-invite-{}-{tag}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn restricted_board(dir: &Path, founder: &DeviceKey) -> (BoardSecret, AuthSession) {
        let board = BoardSecret::generate_bound(founder.id());
        let mut auth = AuthSession::new(AuthConfig::native());
        auth.set_identity(clone_device_key(founder), true, None);
        let _ = auth.set_board(BoardBinding::from_secret(&board));
        let _ = auth.claim_self();
        let topic = board.topic();
        let path = auth_store::auth_path(dir, &topic);
        let announces = auth.epochs().map(|b| b.announces()).unwrap_or(&[]);
        auth_store::save(&path, &topic, founder, auth.trust_entries(), announces).unwrap();
        (board, auth)
    }

    #[test]
    fn disk_lifecycle_create_list_revoke_and_prune() {
        let dir = temp_dir("lifecycle");
        let founder = DeviceKey::from_seed(&[1; 32]);
        let outsider = DeviceKey::from_seed(&[9; 32]);
        let (board, auth) = restricted_board(&dir, &founder);
        let board_id = board_id_of(&board.topic());
        let t0 = 1_700_000_000_000u64;

        // Outsider without write access cannot create an invite.
        let mut outsider_auth = load_auth_session(&dir, &board, &founder).unwrap();
        outsider_auth.set_identity(clone_device_key(&outsider), true, None);
        assert!(create_invite_on_disk(&dir, &board, &outsider_auth, &outsider, INVITE_TTL_MS, None, None, None, t0).is_err());

        // Founder creates two invites.
        let (link1, rec1) = create_invite_on_disk(
            &dir,
            &board,
            &auth,
            &founder,
            INVITE_TTL_MS,
            Some("tk_1"),
            Some("Card One"),
            Some("Founder Mac"),
            t0,
        )
        .unwrap();
        let (link2, _rec2) = create_invite_on_disk(
            &dir,
            &board,
            &auth,
            &founder,
            60_000,
            None,
            Some("Short"),
            Some("Founder Mac"),
            t0 + 10,
        )
        .unwrap();

        let live = list_live_invites(&dir, &board, &auth, &founder, t0 + 20);
        assert_eq!(live.len(), 2);
        assert_eq!(live[0].id_bytes, link2.id(), "newest first");
        assert_eq!(live[1].id_bytes, link1.id());
        assert_eq!(live[1].target.as_deref(), Some("tk_1"));
        assert_eq!(live[1].title, "Card One");
        assert_eq!(live[1].by_name, "Founder Mac");
        assert!(live[1].mine && live[1].may_revoke);

        // Re-activating an already-live link is idempotent.
        let same = activate_invite_on_disk(&dir, &board, &auth, &founder, &link1.encode(), None, None, None, t0 + 30).unwrap();
        assert_eq!(same, rec1);

        // Outsider cannot revoke founder's invite.
        assert!(!revoke_invite_on_disk(&dir, &board, &auth, &outsider, &link1.id(), t0 + 40).unwrap());

        // Founder revokes link1.
        assert!(revoke_invite_on_disk(&dir, &board, &auth, &founder, &link1.id(), t0 + 50).unwrap());
        let live_after = list_live_invites(&dir, &board, &auth, &founder, t0 + 60);
        assert_eq!(live_after.len(), 1);
        assert_eq!(live_after[0].id_bytes, link2.id());

        // Re-activating a revoked link fails with revoked error.
        let err = activate_invite_on_disk(&dir, &board, &auth, &founder, &link1.encode(), None, None, None, t0 + 70)
            .unwrap_err();
        assert!(err.contains("revoked"), "got: {err}");

        // Before grace period, nothing is pruned.
        assert_eq!(prune_prunable_records(&dir, &board_id, &auth, t0 + 60_000), 0);

        // After link2's expiry + grace period, link2 is pruned while link1 stays until its own grace period.
        let pruned1 = prune_prunable_records(&dir, &board_id, &auth, t0 + 60_000 + INVITE_PRUNE_GRACE_MS + 100);
        assert_eq!(pruned1, 1);
        assert!(!dir.join(record_path(&link2.id())).exists());
        assert!(dir.join(record_path(&link1.id())).exists());

        // After link1's expiry + grace period, link1 is pruned too.
        let pruned2 = prune_prunable_records(&dir, &board_id, &auth, t0 + INVITE_TTL_MS + INVITE_PRUNE_GRACE_MS + 100);
        assert_eq!(pruned2, 1);
        assert!(!dir.join(record_path(&link1.id())).exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn grant_and_persist_member_updates_auth_store_and_seals_ticket() {
        let dir = temp_dir("grant-seal");
        let founder = DeviceKey::from_seed(&[2; 32]);
        let joiner = DeviceKey::from_seed(&[3; 32]);
        let (board, mut auth) = restricted_board(&dir, &founder);
        let board_id = board_id_of(&board.topic());
        let t0 = 1_700_000_000_000u64;

        let link = InviteLink::generate(board_id, t0, INVITE_TTL_MS);
        let req = InviteRequest::create(&joiner, "Joiner Laptop", &link.id(), [0x42; 16], t0);

        assert!(grant_and_persist_member(&dir, &board, &mut auth, req.request.clone(), t0).unwrap());

        // Reload AuthSession from disk and confirm joiner is persisted as Member.
        let reloaded = load_auth_session(&dir, &board, &founder).unwrap();
        assert_eq!(reloaded.trust().role(&joiner.id()), Some(Role::Member));

        // Seal a TicketV2 board link to the requester and confirm the joiner opens it to the exact board.
        let host_sk = SecretKey::from_bytes(&[7; 32]);
        let addr = EndpointAddr::new(host_sk.public());
        let ticket = encode_ticket(&board, &addr, &[]);
        let sealed = seal_board_link(&ticket, &link.id(), &req);
        let opened = open_board_link(
            &sealed,
            &ClientEncKey::from_seed(&joiner.seed()),
            &link.id(),
            &joiner.id(),
            &req.nonce,
        )
        .expect("joiner opens sealed board link");
        assert_eq!(opened, ticket);
        let decoded = decode_ticket(&opened).expect("valid TicketV2");
        assert_eq!(decoded.board, board);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(feature = "http-server")]
    async fn local_relay() -> (iroh_relay::server::Server, iroh::RelayUrl) {
        use iroh_relay::server::{RelayConfig, Server, ServerConfig};
        use std::net::Ipv4Addr;

        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = Server::spawn(config).await.expect("spawn local iroh relay");
        let url = format!("http://{}", server.http_addr().expect("http addr"))
            .parse()
            .expect("relay url");
        (server, url)
    }

    #[cfg(feature = "http-server")]
    fn hermetic_net(relay_url: &iroh::RelayUrl, pkarr_url: &str) -> (DiscoveryConfig, IrohNet) {
        let discovery = DiscoveryConfig {
            pkarr_relays: Some(vec![pkarr_url.to_string()]),
            ..Default::default()
        };
        let iroh_net = IrohNet {
            relay: Some(relay_url.clone()),
            pkarr: Some(pkarr_url.parse().expect("pkarr url")),
        };
        (discovery, iroh_net)
    }

    #[cfg(feature = "http-server")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invite_host_auto_approve_max_uses_one_concurrent_race() {
        use crate::net::pkarr_relay::LocalPkarrRelay;

        let (_relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
        let dir = temp_dir("auto-race");
        let founder = DeviceKey::generate();
        let (board, auth) = restricted_board(&dir, &founder);
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let (link, _rec) = create_invite_with_opts(
            &dir,
            &board,
            &auth,
            &founder,
            CreateInviteOpts::single_use(INVITE_TTL_MS, ApprovalPolicy::Auto),
            now_ms(),
        )
        .expect("create single-use auto invite");
        let encoded = link.encode();

        let (grant_tx, mut grant_rx) = mpsc::unbounded_channel();

        tokio::time::timeout(Duration::from_secs(30), async {
            let host = InviteHost::start(InviteHostConfig {
                dir: dir.clone(),
                board,
                exts: Vec::new(),
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
                endpoint_key: None,
                device_key: Some(clone_device_key(&founder)),
                by_name: "founder".into(),
                grant_notify: Some(grant_tx),
            })
            .await
            .expect("start InviteHost");

            let dev_a = DeviceKey::generate();
            let id_a = dev_a.id();
            let dev_b = DeviceKey::generate();
            let id_b = dev_b.id();

            let (joiner_a, joiner_b) = tokio::join!(
                InviteJoiner::start(InviteJoinConfig {
                    link: encoded.clone(),
                    name: "alice".into(),
                    device_key: dev_a,
                    discovery: discovery.clone(),
                    iroh_net: Some(iroh_net.clone()),
                }),
                InviteJoiner::start(InviteJoinConfig {
                    link: encoded.clone(),
                    name: "bob".into(),
                    device_key: dev_b,
                    discovery: discovery.clone(),
                    iroh_net: Some(iroh_net.clone()),
                }),
            );
            let joiner_a = joiner_a.expect("start joiner A");
            let joiner_b = joiner_b.expect("start joiner B");

            let (out_a, out_b) = tokio::join!(joiner_a.wait(), joiner_b.wait());
            let (winner_id, loser_id) = match (&out_a, &out_b) {
                (InviteOutcome::Approved { .. }, InviteOutcome::Revoked) => (id_a, id_b),
                (InviteOutcome::Revoked, InviteOutcome::Approved { .. }) => (id_b, id_a),
                other => panic!("expected exactly 1 Approved and 1 Revoked, got {other:?}"),
            };

            let notified = grant_rx.try_recv().expect("grant_notify fires for winner");
            assert_eq!(notified, GrantNotice::member(winner_id));
            assert!(grant_rx.try_recv().is_err(), "only one grant notification emitted");

            let reloaded = load_auth_session(&dir, &board, &founder).expect("reload auth.state");
            assert_eq!(reloaded.trust().role(&winner_id), Some(Role::Member));
            assert_eq!(reloaded.trust().role(&loser_id), None);

            let rec_text = std::fs::read_to_string(dir.join(record_path(&link.id())))
                .expect("read invite record on disk");
            let rec = InviteRecord::decode(&rec_text).expect("decode invite record");
            assert!(rec.revoked.is_some(), "single-use invite record must be revoked on disk");

            let uses = load_invite_uses(&dir, &board.topic());
            assert_eq!(uses.get(&link.id()).copied(), Some(1));

            host.shutdown().await;
        })
        .await
        .expect("race test timed out");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(feature = "http-server")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invite_host_hot_reloads_on_disk_create_and_revoke_without_wake() {
        use crate::net::pkarr_relay::LocalPkarrRelay;

        let (_relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
        let dir = temp_dir("hot-reload");
        let founder = DeviceKey::generate();
        let (board, auth) = restricted_board(&dir, &founder);
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        // Ensure `invites/` does NOT exist before `InviteHost` starts.
        assert!(!dir.join(INVITES_DIR).exists());

        let (grant_tx, mut grant_rx) = mpsc::unbounded_channel();

        let host = InviteHost::start(InviteHostConfig {
            dir: dir.clone(),
            board,
            exts: Vec::new(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
            endpoint_key: None,
            device_key: Some(clone_device_key(&founder)),
            by_name: "founder".into(),
            grant_notify: Some(grant_tx),
        })
        .await
        .expect("start InviteHost");

        // Give the host loop a brief moment to complete its initial wake before writing to disk.
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Write a new invite on disk WITHOUT calling `host.wake()`.
        let t_create = std::time::Instant::now();
        let (link, _rec) = create_invite_with_opts(
            &dir,
            &board,
            &auth,
            &founder,
            CreateInviteOpts {
                ttl_ms: INVITE_TTL_MS,
                target: None,
                title: Some("hot"),
                by_name: Some("founder"),
                max_uses: None,
                approval: ApprovalPolicy::Auto,
                grant_role: Role::Member,
                drop_prefix: None,
            },
            now_ms(),
        )
        .expect("create invite on disk");

        // Phase 1: Joiner connects and gets auto-approved in < 2s (well under 5s RECORDS_EVERY_MS).
        let alice = DeviceKey::generate();
        let alice_id = alice.id();
        let mut joiner1 = InviteJoiner::start(InviteJoinConfig {
            link: link.encode(),
            name: "alice".into(),
            device_key: alice,
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start joiner 1");

        let granted = tokio::time::timeout(Duration::from_secs(2), grant_rx.recv())
            .await
            .expect("hot-reload create should approve within 2s (no wake())")
            .expect("grant_notify channel open");
        assert_eq!(granted, GrantNotice::member(alice_id));
        let outcome1 = tokio::time::timeout(Duration::from_secs(2), &mut joiner1.outcome_rx)
            .await
            .expect("joiner1 outcome should arrive within 2s")
            .expect("outcome_rx open");
        assert!(
            matches!(outcome1, InviteOutcome::Approved { .. }),
            "expected Approved, got {outcome1:?}"
        );
        assert!(
            t_create.elapsed() < Duration::from_secs(2),
            "hot-reload create took {:?} (must be < 2s, well under 5s RECORDS_EVERY_MS)",
            t_create.elapsed()
        );
        drop(joiner1);

        // Phase 2: Revoke on disk WITHOUT calling `host.wake()`, then verify second joiner gets Revoked in < 2s.
        let t_revoke = std::time::Instant::now();
        assert!(revoke_invite_on_disk(&dir, &board, &auth, &founder, &link.id(), now_ms()).unwrap());

        let mut joiner2 = InviteJoiner::start(InviteJoinConfig {
            link: link.encode(),
            name: "bob".into(),
            device_key: DeviceKey::generate(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start joiner 2");

        let outcome2 = tokio::time::timeout(Duration::from_secs(2), &mut joiner2.outcome_rx)
            .await
            .expect("hot-reload revoke should return Revoked within 2s (no wake())")
            .expect("outcome_rx open");
        assert_eq!(outcome2, InviteOutcome::Revoked);
        assert!(
            t_revoke.elapsed() < Duration::from_secs(2),
            "hot-reload revoke took {:?} (must be < 2s, well under 5s RECORDS_EVERY_MS)",
            t_revoke.elapsed()
        );
        drop(joiner2);
        host.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn start_on_node_relay_only_skips_rendezvous_and_pkarr_discovery() {
        use std::net::Ipv4Addr;
        use iroh_relay::server::{RelayConfig, Server, ServerConfig};
        use crate::sync::mesh_node::{MeshNode, MeshNodeConfig};

        let mut rcfg = ServerConfig::default();
        rcfg.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let _relay = Server::spawn(rcfg).await.expect("spawn local iroh relay");
        let relay_url: url::Url = format!("http://{}", _relay.http_addr().expect("http addr"))
            .parse()
            .expect("relay url");

        // Bind a local TCP listener acting as a pkarr relay trap: any connection proves egress.
        let pkarr_trap = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind pkarr trap");
        let pkarr_url = format!("http://{}", pkarr_trap.local_addr().expect("trap addr"));
        let discovery = DiscoveryConfig {
            pkarr_relays: Some(vec![pkarr_url]),
            ..Default::default()
        };

        let dir = temp_dir("relay-only-invite");
        let founder = DeviceKey::generate();
        let (board, auth) = restricted_board(&dir, &founder);
        let _ = create_invite_on_disk(&dir, &board, &auth, &founder, INVITE_TTL_MS, None, None, None, now_ms())
            .expect("create invite");

        let node = MeshNode::bind(MeshNodeConfig {
            discovery: discovery.clone(),
            relay_only: true,
            allowed_relays: vec![relay_url],
            online_timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .await
        .expect("bind relay-only MeshNode");

        let host = InviteHost::start_on_node(
            &node,
            InviteHostConfig {
                dir: dir.clone(),
                board,
                exts: vec![],
                discovery,
                iroh_net: None,
                endpoint_key: None,
                device_key: Some(founder),
                by_name: "host".into(),
                grant_notify: None,
            },
            None,
        )
        .await
        .expect("start InviteHost on relay-only MeshNode");

        // Give the host loop ample time to read the invite record and join its channel.
        let got_egress = tokio::time::timeout(Duration::from_millis(400), pkarr_trap.accept()).await;
        assert!(
            got_egress.is_err(),
            "relay_only MeshNode must not spawn Rendezvous or contact pkarr relays"
        );

        host.shutdown().await;
        node.shutdown().await;
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn create_invite_with_opts_rejects_admin_and_invalid_prefix() {
        let dir = temp_dir("invalid-grant-opts");
        let founder = DeviceKey::from_seed(&[9; 32]);
        let (board, auth) = restricted_board(&dir, &founder);
        let t0 = 1_700_000_000_000u64;

        let admin_err = create_invite_with_opts(
            &dir,
            &board,
            &auth,
            &founder,
            CreateInviteOpts {
                ttl_ms: INVITE_TTL_MS,
                target: None,
                title: None,
                by_name: None,
                max_uses: Some(1),
                approval: ApprovalPolicy::Manual,
                grant_role: Role::Admin,
                drop_prefix: None,
            },
            t0,
        );
        assert!(admin_err.is_err(), "Role::Admin invites must be rejected");

        let viewer_with_prefix = create_invite_with_opts(
            &dir,
            &board,
            &auth,
            &founder,
            CreateInviteOpts {
                ttl_ms: INVITE_TTL_MS,
                target: None,
                title: None,
                by_name: None,
                max_uses: Some(1),
                approval: ApprovalPolicy::Manual,
                grant_role: Role::Viewer,
                drop_prefix: Some("inbox/".into()),
            },
            t0,
        );
        assert!(viewer_with_prefix.is_err(), "drop_prefix on Viewer must be rejected");

        let bad_prefix = create_invite_with_opts(
            &dir,
            &board,
            &auth,
            &founder,
            CreateInviteOpts {
                ttl_ms: INVITE_TTL_MS,
                target: None,
                title: None,
                by_name: None,
                max_uses: Some(1),
                approval: ApprovalPolicy::Manual,
                grant_role: Role::Drop,
                drop_prefix: Some("../escape/".into()),
            },
            t0,
        );
        assert!(bad_prefix.is_err(), "invalid drop prefix must be rejected");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn grant_device_on_disk_persists_viewer_and_drop_roles() {
        let dir = temp_dir("grant-roles");
        let founder = DeviceKey::from_seed(&[11; 32]);
        let viewer = DeviceKey::from_seed(&[12; 32]);
        let dropper = DeviceKey::from_seed(&[13; 32]);
        let (board, mut auth) = restricted_board(&dir, &founder);
        let board_id = board_id_of(&board.topic());
        let t0 = 1_700_000_000_000u64;

        let link = InviteLink::generate(board_id, t0, INVITE_TTL_MS);
        let viewer_req = InviteRequest::create(&viewer, "Viewer", &link.id(), [0x11; 16], t0);
        let dropper_req = InviteRequest::create(&dropper, "Dropper", &link.id(), [0x22; 16], t0);

        // Admin role grant is rejected fail-closed.
        assert!(grant_device_on_disk(
            &dir,
            &board,
            &mut auth,
            viewer_req.request.clone(),
            Role::Admin,
            None,
            t0,
        )
        .is_err());

        // Viewer grant persists Role::Viewer and returns GrantNotice::viewer.
        let v_notice = grant_device_on_disk(
            &dir,
            &board,
            &mut auth,
            viewer_req.request.clone(),
            Role::Viewer,
            None,
            t0,
        )
        .expect("grant viewer")
        .expect("viewer notice");
        assert_eq!(v_notice, GrantNotice::viewer(viewer.id()));

        // Drop grant with root prefix computes `<root><default_drop_prefix>` and persists Role::Drop.
        let d_notice = grant_device_on_disk(
            &dir,
            &board,
            &mut auth,
            dropper_req.request.clone(),
            Role::Drop,
            Some("inbox/"),
            t0,
        )
        .expect("grant drop")
        .expect("drop notice");
        let expected_prefix = format!("inbox/{}", default_drop_prefix(&dropper.id()));
        assert_eq!(d_notice, GrantNotice::drop(dropper.id(), expected_prefix.clone()));

        let reloaded = load_auth_session(&dir, &board, &founder).expect("reload auth.state");
        assert_eq!(reloaded.trust().role(&viewer.id()), Some(Role::Viewer));
        assert_eq!(reloaded.trust().role(&dropper.id()), Some(Role::Drop));
        assert_eq!(reloaded.trust().drop_prefix(&dropper.id()), Some(expected_prefix.as_str()));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(feature = "http-server")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invite_host_grants_viewer_and_drop_manual_and_auto() {
        use crate::net::pkarr_relay::LocalPkarrRelay;

        let (_relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
        let dir = temp_dir("role-grants-host");
        let founder = DeviceKey::generate();
        let (board, auth) = restricted_board(&dir, &founder);
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let (link_viewer_auto, _) = create_invite_with_opts(
            &dir,
            &board,
            &auth,
            &founder,
            CreateInviteOpts {
                ttl_ms: INVITE_TTL_MS,
                target: None,
                title: Some("viewer-auto"),
                by_name: Some("founder"),
                max_uses: Some(1),
                approval: ApprovalPolicy::Auto,
                grant_role: Role::Viewer,
                drop_prefix: None,
            },
            now_ms(),
        )
        .expect("viewer auto invite");

        let (link_viewer_manual, _) = create_invite_with_opts(
            &dir,
            &board,
            &auth,
            &founder,
            CreateInviteOpts {
                ttl_ms: INVITE_TTL_MS,
                target: None,
                title: Some("viewer-manual"),
                by_name: Some("founder"),
                max_uses: Some(1),
                approval: ApprovalPolicy::Manual,
                grant_role: Role::Viewer,
                drop_prefix: None,
            },
            now_ms(),
        )
        .expect("viewer manual invite");

        let (link_drop_auto, _) = create_invite_with_opts(
            &dir,
            &board,
            &auth,
            &founder,
            CreateInviteOpts {
                ttl_ms: INVITE_TTL_MS,
                target: None,
                title: Some("drop-auto"),
                by_name: Some("founder"),
                max_uses: Some(1),
                approval: ApprovalPolicy::Auto,
                grant_role: Role::Drop,
                drop_prefix: None,
            },
            now_ms(),
        )
        .expect("drop auto invite");

        let (link_drop_manual, _) = create_invite_with_opts(
            &dir,
            &board,
            &auth,
            &founder,
            CreateInviteOpts {
                ttl_ms: INVITE_TTL_MS,
                target: None,
                title: Some("drop-manual"),
                by_name: Some("founder"),
                max_uses: Some(1),
                approval: ApprovalPolicy::Manual,
                grant_role: Role::Drop,
                drop_prefix: None,
            },
            now_ms(),
        )
        .expect("drop manual invite");

        let (grant_tx, mut grant_rx) = mpsc::unbounded_channel();

        tokio::time::timeout(Duration::from_secs(30), async {
            let host = InviteHost::start(InviteHostConfig {
                dir: dir.clone(),
                board,
                exts: Vec::new(),
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
                endpoint_key: None,
                device_key: Some(clone_device_key(&founder)),
                by_name: "founder".into(),
                grant_notify: Some(grant_tx),
            })
            .await
            .expect("start InviteHost");

            let mut pending_rx = host.subscribe_requests();

            // 1. Auto-approved Viewer
            let v_auto_dev = DeviceKey::generate();
            let v_auto_id = v_auto_dev.id();
            let j1 = InviteJoiner::start(InviteJoinConfig {
                link: link_viewer_auto.encode(),
                name: "v-auto".into(),
                device_key: v_auto_dev,
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
            })
            .await
            .expect("start v_auto");
            assert!(matches!(j1.wait().await, InviteOutcome::Approved { .. }));
            assert_eq!(grant_rx.recv().await.unwrap(), GrantNotice::viewer(v_auto_id));

            // 2. Manual-approved Viewer
            let v_man_dev = DeviceKey::generate();
            let v_man_id = v_man_dev.id();
            let j2 = InviteJoiner::start(InviteJoinConfig {
                link: link_viewer_manual.encode(),
                name: "v-man".into(),
                device_key: v_man_dev,
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
            })
            .await
            .expect("start v_man");
            pending_rx
                .wait_for(|reqs| reqs.iter().any(|r| r.device == v_man_id))
                .await
                .expect("pending v_man");
            assert!(host.approve(v_man_id, Some("founder")).await.expect("approve v_man"));
            assert!(matches!(j2.wait().await, InviteOutcome::Approved { .. }));
            assert_eq!(grant_rx.recv().await.unwrap(), GrantNotice::viewer(v_man_id));

            // 3. Auto-approved Drop
            let d_auto_dev = DeviceKey::generate();
            let d_auto_id = d_auto_dev.id();
            let j3 = InviteJoiner::start(InviteJoinConfig {
                link: link_drop_auto.encode(),
                name: "d-auto".into(),
                device_key: d_auto_dev,
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
            })
            .await
            .expect("start d_auto");
            assert!(matches!(j3.wait().await, InviteOutcome::Approved { .. }));
            let expected_d_auto = default_drop_prefix(&d_auto_id);
            assert_eq!(
                grant_rx.recv().await.unwrap(),
                GrantNotice::drop(d_auto_id, expected_d_auto.clone())
            );

            // 4. Manual-approved Drop
            let d_man_dev = DeviceKey::generate();
            let d_man_id = d_man_dev.id();
            let j4 = InviteJoiner::start(InviteJoinConfig {
                link: link_drop_manual.encode(),
                name: "d-man".into(),
                device_key: d_man_dev,
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
            })
            .await
            .expect("start d_man");
            pending_rx
                .wait_for(|reqs| reqs.iter().any(|r| r.device == d_man_id))
                .await
                .expect("pending d_man");
            assert!(host.approve(d_man_id, Some("founder")).await.expect("approve d_man"));
            assert!(matches!(j4.wait().await, InviteOutcome::Approved { .. }));
            let expected_d_man = default_drop_prefix(&d_man_id);
            assert_eq!(
                grant_rx.recv().await.unwrap(),
                GrantNotice::drop(d_man_id, expected_d_man.clone())
            );

            // Verify all four roles persisted in auth.state on disk.
            let reloaded = load_auth_session(&dir, &board, &founder).expect("reload auth.state");
            assert_eq!(reloaded.trust().role(&v_auto_id), Some(Role::Viewer));
            assert_eq!(reloaded.trust().role(&v_man_id), Some(Role::Viewer));
            assert_eq!(reloaded.trust().role(&d_auto_id), Some(Role::Drop));
            assert_eq!(reloaded.trust().drop_prefix(&d_auto_id), Some(expected_d_auto.as_str()));
            assert_eq!(reloaded.trust().role(&d_man_id), Some(Role::Drop));
            assert_eq!(reloaded.trust().drop_prefix(&d_man_id), Some(expected_d_man.as_str()));

            host.shutdown().await;
        })
        .await
        .expect("role grants host test timed out");

        std::fs::remove_dir_all(&dir).ok();
    }
}
