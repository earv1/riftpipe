//! Native driver for the browser's **gossip-mesh** dialect: a shared tree is an
//! iroh-gossip topic keyed by the *host's* EndpointId, and every peer broadcasts
//! `riftpipe_core::sync::MeshMsg`s epidemically (see `web/src/network/gossip/mod.rs`, which
//! speaks the identical wire layout). This is how `riftpipe connect` joins a
//! shared folder hosted by a browser: same topic, same postcard frames, same catch-up
//! semantics — the CLI is just another swarm member.
//!
//! Mirrors `web/src/network/gossip/mod.rs`'s `GossipTreeSync` behavior exactly:
//! - received `Sync` → merge via the shared `Syncer`, persist, broadcast replies
//!   (on a restricted board content travels as epoch-`Sealed`; see `TreePeer`)
//! - `NeighborUp` → trust log + epoch announces, a swarm-wide `Hello` (diff-first
//!   catch-up so peers only transfer what they lack), and a `Presence` — see
//!   `neighbor_up_catchup`
//! - `AuthCompleteRequest` straight from a neighbor (a waiting browser that lost
//!   messages) → a hosting session sends its auth catch-up, `AuthComplete` and a `Hello`
//!   again, at most once per neighbor per `AUTH_COMPLETE_ANSWER_MS` — see
//!   `auth_complete_answer`
//! - a `Hello`'s replies go to the whole swarm: iroh-gossip's neighbors scope
//!   misses a peer plumtree holds as lazy — see `tree::Outbound`
//! - `NeighborDown` → drop the neighbor + re-broadcast `Presence`; total neighbor
//!   loss starts a backoff `Rejoin` (re-dials the bootstrap + persisted `PeerBook`;
//!   every ≤16 s for a joiner, backing off to 5 min for a host nobody is connected to)
//! - board record (`--discovery dht|both`, `net::rendezvous`): published every
//!   ~5 min and on the first relay URL; resolved at start, on total neighbor loss, and
//!   soon after (2, 5, 10 s) while it lists no peer with a relay URL
//! - local file change → `.md` as text CRDT, else LWW with a ms timestamp
//! - local delete (missing on two 1 s checks) → `Delete` tombstone, swarm-wide like any local
//!   edit; a lost one is repaired by anti-entropy (the holder's `Hello` draws the `Delete`)
//! - every neighbor seen is noted in a per-board `PeerBook`, persisted to
//!   `<dir>/.riftpipe-peers` so a restart can re-dial them; ids unseen for
//!   `RIFTPIPE_PEER_MAX_AGE_DAYS` (default 7) are pruned. A direct neighbor's last-known
//!   address (relay + up to 3 IPs) is kept with its id and seeds the address lookup on
//!   join and on each re-dial, so a restarted host reaches its joiners without n0 DNS
//!
//! - periodic anti-entropy: a jittered, backing-off `Hello` to direct neighbors
//!   (`core::antientropy`) repairs any dropped broadcast; gossip `Lagged`, a
//!   dropped partial chunked message, or a shed queued message force a round.
//!   A round goes swarm-wide once a neighbor left `AE_ESCALATE_AFTER` rounds
//!   unanswered. Replies to a `Hello` go swarm-wide (see `SyncMsg::Hello`)
//! - one outbound queue (`core::outqueue`): whole messages in order, so a
//!   message's chunk frames go out back-to-back; a queued LWW update is replaced
//!   by a newer one for the same path
//!
//! Shape mirrors `sync/tree.rs`'s [`run`](super::tree::run): the caller owns
//! the [`TreePeer`] and the watcher channel; one `select!` loop plus one
//! outbound drain task. The push-decision and persist logic are the shared
//! `TreePeer` methods, so link-sync and mesh-sync can't drift.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey, TransportAddr};
use iroh_gossip::{Event, Gossip, GossipReceiver, GossipSender, TopicId};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{interval, MissedTickBehavior};
use url::Url;

use riftpipe_core::sync::antientropy::AE_TICK_MS;
use riftpipe_core::security::crypto::{BoardSecret, MeshCipher};
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{BoardBinding, ClaimDelegation, DeviceKey};
use riftpipe_core::sync::blob::{
    BlobHash, BlobManifest, BLOB_ALPN, LARGE_FILE_TRANSPORT_VERSION,
};
use riftpipe_core::sync::outqueue::{coalesce_key, OutQueue, Scope};
use riftpipe_core::sync::pacer::PACE_TICK_MS;
use riftpipe_core::network::reconnect::{PeerBook, REJOIN_LONELY_HOST_MAX_MS};
use riftpipe_core::sync::session::{self as core_session, MeshEffect, MeshInput, MeshSession, MeshSessionConfig};
use riftpipe_core::sync::status::{sync_health, SyncHealthInputs};
use riftpipe_core::sync::progress::SyncProgressSnapshot;
use riftpipe_core::sync::telemetry::{
    confirm_lag_stats, NetTelemetryStats, SyncStateSnapshot, SyncTelemetrySnapshot,
    TelemetryClient, TelemetryKind, TELEMETRY_SCHEMA_VERSION,
};
#[cfg(feature = "server")]
use riftpipe_core::sync::telemetry::OutQueueStats;
pub use riftpipe_core::sync::{
    CommittedOffset, ConsumerCheckpoint, OutboundAllowList, PathAllowList, PathConfirm,
    PeerSyncConfirm, SyncConfirmSnapshot, SyncConfirmTracker, SyncMode, CHECKPOINT_VERSION,
};
use crate::sync::blob_store::BlobStaging;
pub use crate::sync::blob_transport::{
    BlobFetchAuth, BlobFetchError, BlobProgressEvent, BlobRouter, BlobTransferCounters,
    BlobTransferStats, BoardAuthSnapshot, BoardBlobContext, FetchSummary,
    MAX_CONCURRENT_BLOB_FETCHES,
};
use crate::sync::progress::{snapshot_changed, ProgressTracker};
pub use crate::sync::checkpoint::{read_checkpoint, write_checkpoint};
pub use crate::sync::mesh_node::{MeshNode, MeshNodeConfig, TopicJoinOpts};
use riftpipe_core::sync::{MeshMsg, PeerVersion, PROTOCOL_VERSION};

use crate::net::mesh_address_lookup::MeshAddressLookup;
use crate::net::rendezvous::{self, DiscoveryConfig, Rendezvous};
use crate::net::{anyerr, Counters, Result};
use crate::sync::tree::{scan_files, AuthRestore, TreePeer};

/// The gossip topic for a board secret — `H(secret)`, so it's underivable
/// without the share link. Identical to `web/src/network/gossip/mod.rs::topic_of`.
pub fn topic_of(board: &BoardSecret) -> TopicId {
    TopicId::from_bytes(board.topic())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedMeshTicket {
    pub board: BoardSecret,
    pub addr: EndpointAddr,
    pub exts: Vec<(u8, Vec<u8>)>,
}

impl DecodedMeshTicket {
    /// Decode the optional [`riftpipe_core::security::ticket::ServerHint`] carried in
    /// `EXT_SERVER_HINT = 1` of a `t2.` ticket, validating URLs against `allow_dev`.
    pub fn server_hint(&self, allow_dev: bool) -> Option<riftpipe_core::security::ticket::ServerHint> {
        self.exts
            .iter()
            .find(|(tag, _)| *tag == riftpipe_core::security::ticket::EXT_SERVER_HINT)
            .and_then(|(_, bytes)| {
                riftpipe_core::security::ticket::ServerHint::decode_ext(bytes, allow_dev)
            })
    }
}

/// Encode a mesh ticket via `riftpipe_core::security::ticket`. Legacy extension-free boards stay bare hex;
/// creator-bound boards or tickets with extensions encode as `t2.<base64url>`.
pub fn encode_ticket(board: &BoardSecret, addr: &EndpointAddr, exts: &[(u8, Vec<u8>)]) -> String {
    let host = postcard::to_allocvec(addr).unwrap_or_default();
    riftpipe_core::security::ticket::encode(board, &host, exts).unwrap_or_default()
}

/// Decode a mesh ticket (`t2.` or legacy v1 hex), rejecting trailing bytes on `EndpointAddr`.
pub fn decode_ticket(s: &str) -> Option<DecodedMeshTicket> {
    let t = riftpipe_core::security::ticket::decode(s).ok()?;
    let (addr, rem): (EndpointAddr, &[u8]) = postcard::take_from_bytes(&t.host).ok()?;
    rem.is_empty().then_some(DecodedMeshTicket { board: t.board, addr, exts: t.exts })
}

/// A short, loggable name for the board: the first 4 bytes of its topic as hex.
pub fn board_fingerprint(board: &BoardSecret) -> String {
    riftpipe_core::sync::board_meta::topic_fingerprint(&board.topic())
}

/// `<dir>/.riftpipe-host`: line 1 = iroh secret key hex, line 2 = board secret hex, optional
/// line 3 = a restricted host's auth.state high-water mark (decimal item count; see
/// [`raise_auth_mark`]). Same key ⇒ same EndpointId, same secret ⇒ same topic: a restarted
/// host is the SAME board.
pub const HOST_FILE: &str = crate::security::secrets::HOST_FILE;
/// `<dir>/.riftpipe-host.v2`: postcard-encoded v2 `HostFile` (for creator-bound boards).
pub const HOST_FILE_V2: &str = crate::security::secrets::HOST_FILE_V2;
/// `<dir>/.riftpipe-peers`: postcard `PeerBook` (peers seen on this board, with their
/// last-seen times and last-known addresses). Machine-local: dot-paths never sync.
pub const PEERS_FILE: &str = ".riftpipe-peers";
/// `<dir>/.riftpipe-endpoint`: a joiner's iroh secret key (hex), so every session on this
/// dir dials out as the same EndpointId — as a browser keeps `riftpipe:iroh_sk`. Without it
/// each restart is a new id, and the host's peer book fills with dead ones.
pub const ENDPOINT_KEY_FILE: &str = crate::security::secrets::ENDPOINT_KEY_FILE;

fn hex32(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

use super::parse_hex32;

/// Parse `<dir>/.riftpipe-host` (line 1 = iroh secret key hex, line 2 = board secret hex),
/// sealed or plaintext (`secrets::read_secret_file`). `Ok(None)` if absent or unparseable;
/// `Err` if it exists but can't be read or won't unseal — never a reason to mint over it.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct HostFile {
    pub version: u8, // 1 = legacy .riftpipe-host, 2 = .riftpipe-host.v2
    pub sk: [u8; 32],
    pub board: BoardSecret,
    pub auth_mark: u64,
    pub delegated: Option<ClaimDelegation>,
}

impl HostFile {
    pub fn secret_key(&self) -> SecretKey {
        SecretKey::from_bytes(&self.sk)
    }
}

fn invalid_data(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.into())
}

/// Read `<dir>/.riftpipe-host.v2` (preferred) or legacy `<dir>/.riftpipe-host`.
/// Fails closed (`Err(InvalidData)`) on any existing unparseable host file; returns `Ok(None)` only when absent.
pub fn read_host(dir: &Path) -> std::io::Result<Option<HostFile>> {
    let v2_path = dir.join(HOST_FILE_V2);
    if let Some(bytes) = crate::security::secrets::read_secret_file(&v2_path)? {
        let (host, rem): (HostFile, &[u8]) = postcard::take_from_bytes(&bytes)
            .map_err(|e| invalid_data(format!("{}: invalid host file ({e})", v2_path.display())))?;
        if !rem.is_empty() || host.version != 2 {
            return Err(invalid_data(format!("{}: invalid v2 host file", v2_path.display())));
        }
        return Ok(Some(host));
    }
    let v1_path = dir.join(HOST_FILE);
    let Some(bytes) = crate::security::secrets::read_secret_file(&v1_path)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| invalid_data(format!("{}: invalid utf-8 in host file", v1_path.display())))?;
    let mut lines = text.lines();
    let sk = lines.next().and_then(parse_hex32)
        .ok_or_else(|| invalid_data(format!("{}: invalid host secret key", v1_path.display())))?;
    let secret = lines.next().and_then(parse_hex32)
        .ok_or_else(|| invalid_data(format!("{}: invalid board secret", v1_path.display())))?;
    let auth_mark = match lines.next() {
        None => 0,
        Some(line) => line.trim().parse::<u64>()
            .map_err(|_| invalid_data(format!("{}: invalid auth mark", v1_path.display())))?,
    };
    if lines.next().is_some() {
        return Err(invalid_data(format!("{}: unexpected trailing lines in host file", v1_path.display())));
    }
    Ok(Some(HostFile { version: 1, sk, board: BoardSecret::Legacy(secret), auth_mark, delegated: None }))
}

/// Does starting a host on `dir` resume an existing board? `fresh` = `--new-board`.
pub fn host_resumes(dir: &Path, fresh: bool) -> bool {
    !fresh && !matches!(read_host(dir), Ok(None))
}

/// Load `<dir>/.riftpipe-host.v2` or `.riftpipe-host`, or mint a fresh v2 creator-bound host file.
pub fn load_or_create_host(dir: &Path, fresh: bool) -> Result<HostFile> {
    let existing = if fresh { None } else { read_host(dir).map_err(anyerr)? };
    if let Some(host) = existing {
        let path = dir.join(if host.version == 2 { HOST_FILE_V2 } else { HOST_FILE });
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::metadata(&path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0) {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            }
        }
        return Ok(host);
    }
    // Refuse before replacing the key needed to resume an interrupted original board.
    super::recovery::check_other_namespaces(&dir.join(super::tree::SYNC_DIR), None)?;
    if fresh {
        let _ = std::fs::remove_file(dir.join(HOST_FILE_V2));
        let _ = std::fs::remove_file(dir.join(HOST_FILE));
    }
    let device = load_or_create_device(dir).map_err(anyerr)?;
    let sk = SecretKey::generate();
    let board = BoardSecret::generate_bound(device.id());
    let host = HostFile { version: 2, sk: sk.to_bytes(), board, auth_mark: 0, delegated: None };
    write_host(dir, &host).map_err(anyerr)?;
    Ok(host)
}

fn host_payload(host: &HostFile) -> std::io::Result<(PathBuf, Vec<u8>)> {
    match host.version {
        1 => {
            let BoardSecret::Legacy(secret) = host.board else {
                return Err(invalid_data("v1 host file requires legacy board secret"));
            };
            let mark = if host.auth_mark > 0 { format!("{}\n", host.auth_mark) } else { String::new() };
            let text = format!("{}\n{}\n{mark}", hex32(&host.sk), hex32(&secret));
            Ok((PathBuf::from(HOST_FILE), text.into_bytes()))
        }
        2 => {
            let bytes = postcard::to_allocvec(host).map_err(|e| invalid_data(e.to_string()))?;
            Ok((PathBuf::from(HOST_FILE_V2), bytes))
        }
        v => Err(invalid_data(format!("unsupported host file version {v}"))),
    }
}

pub fn write_host(dir: &Path, host: &HostFile) -> std::io::Result<()> {
    let (rel, bytes) = host_payload(host)?;
    crate::security::secrets::write_secret_file(&dir.join(rel), &bytes, crate::security::secrets::is_sealed_dir(dir))
}

pub fn write_host_verified(dir: &Path, host: &HostFile) -> std::io::Result<()> {
    let (rel, bytes) = host_payload(host)?;
    let path = dir.join(rel);
    let was_sealed = std::fs::read(&path).is_ok_and(|b| b.starts_with(crate::security::secrets::SEALED_PREFIX.as_bytes()));
    let seal = was_sealed || crate::security::secrets::is_sealed_dir(dir);
    crate::security::secrets::write_secret_file_verified(&path, &bytes, seal)
}

/// The auth.state high-water mark recorded in `<dir>/.riftpipe-host[.v2]` (0 if none).
pub fn read_auth_mark(dir: &Path) -> u64 {
    read_host(dir).ok().flatten().map_or(0, |h| h.auth_mark)
}

/// Raise the auth.state high-water mark in `<dir>/.riftpipe-host[.v2]` to `count`.
pub fn raise_auth_mark(dir: &Path, count: u64) -> std::io::Result<()> {
    let mut host = read_host(dir)?
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no parseable host file"))?;
    if count <= host.auth_mark {
        return Ok(());
    }
    host.auth_mark = count;
    write_host(dir, &host)
}

/// Remove the auth.state high-water mark from `<dir>/.riftpipe-host[.v2]`, preserving identity, board, and delegated.
pub fn drop_auth_mark(dir: &Path) -> std::io::Result<u64> {
    let mut host = read_host(dir)?.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, format!("{}: no parseable host file", dir.display()))
    })?;
    let mark = host.auth_mark;
    if mark == 0 {
        return Ok(0);
    }
    host.auth_mark = 0;
    write_host_verified(dir, &host)?;
    Ok(mark)
}

/// Update (or clear) the pending `delegated` field in `<dir>/.riftpipe-host.v2`, preserving
/// signing key, board secret, and auth high-water mark.
pub fn set_delegated(
    dir: &Path,
    delegation: Option<riftpipe_core::security::identity::ClaimDelegation>,
) -> std::io::Result<()> {
    let mut host = read_host(dir)?.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{}: no parseable host file", dir.display()),
        )
    })?;
    if host.version != 2 && delegation.is_some() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "legacy v1 host does not support claim delegations",
        ));
    }
    host.delegated = delegation;
    write_host_verified(dir, &host)
}

fn read_creator_key(dir: &Path, creator: [u8; 32]) -> std::result::Result<riftpipe_core::security::identity::DeviceKey, String> {
    let bytes = crate::security::secrets::read_secret_file(&dir.join(".device"))
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{}: missing .device key", dir.display()))?;
    let seed = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|s| parse_hex32(s.trim()))
        .ok_or_else(|| format!("{}: invalid .device key", dir.display()))?;
    let key = riftpipe_core::security::identity::DeviceKey::from_seed(&seed);
    if key.id() != creator {
        return Err(format!("{}: .device key does not match board creator", dir.display()));
    }
    Ok(key)
}

/// Issue (or idempotently reuse) a claim delegation for `target` on the creator-bound host `dir`.
/// Returns the encoded `d1.` delegation token.
pub fn delegate_claim_dir(dir: &Path, target: [u8; 32], force: bool) -> std::result::Result<String, String> {
    let host = read_host(dir)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no host file in {}", dir.display()))?;
    let Some(creator) = host.board.creator() else {
        return Err("legacy v1 host does not support delegate-claim (only v2 creator-bound hosts)".to_string());
    };
    let key = read_creator_key(dir, creator)?;
    let topic = host.board.topic();
    let auth_p = crate::security::auth_store::auth_path(dir, &topic);
    if auth_p.exists() {
        match crate::security::auth_store::load(&auth_p, &topic, &key) {
            crate::security::auth_store::Loaded::Found(s) => {
                let mut log = riftpipe_core::security::identity::TrustLog::new();
                log.set_board(BoardBinding::from_secret(&host.board));
                for e in s.trust {
                    let _ = log.apply(e);
                }
                if log.founder().is_some() {
                    return Err("board is already claimed".to_string());
                }
            }
            crate::security::auth_store::Loaded::Corrupt(why) => {
                return Err(format!("existing auth.state could not be loaded: {why}"));
            }
            crate::security::auth_store::Loaded::Absent => {}
        }
    }
    let delegation = match &host.delegated {
        Some(existing) if existing.delegate == target => existing.clone(),
        Some(_) if !force => {
            return Err("another device is already delegated to claim this board (pass --force to replace)".to_string());
        }
        _ => {
            let d = key.delegate_claim(&topic, target, rand::random());
            set_delegated(dir, Some(d.clone())).map_err(|e| e.to_string())?;
            d
        }
    };
    let token = delegation.encode_token();
    if crate::sync::control::peer_running(dir) {
        crate::sync::control::append(dir, "delegate-claim", &token).map_err(|e| e.to_string())?;
    }
    Ok(token)
}

/// Claim a creator-bound board (`BoundGenesis { delegation: None }`) as its creator.
/// Returns `Ok(true)` if queued to a running peer, `Ok(false)` if claimed offline.
pub fn claim_dir(dir: &Path, force: bool) -> std::result::Result<bool, String> {
    let host = read_host(dir)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("no host file in {}", dir.display()))?;
    let Some(creator) = host.board.creator() else {
        return Err("legacy v1 host does not support claim (use --restricted/--access)".to_string());
    };
    let key = read_creator_key(dir, creator)?;
    if host.delegated.is_some() && !force {
        return Err("an active claim delegation exists (pass --force to cancel it and claim)".to_string());
    }
    if crate::sync::control::peer_running(dir) {
        let verb = if force { "claim-force" } else { "claim" };
        crate::sync::control::append(dir, verb, "").map_err(|e| e.to_string())?;
        return Ok(true);
    }
    let _lock = crate::sync::control::lock_peer(dir)
        .ok_or_else(|| format!("cannot lock {} (another peer may be starting)", dir.display()))?;
    let mut peer = TreePeer::new();
    peer.set_board(BoardBinding::from_secret(&host.board));
    peer.set_identity(key, false);
    if let AuthRestore::Rejected(why) = peer.restore_auth(dir) {
        return Err(format!("existing auth.state rejected: {why}"));
    }
    if peer.founder().is_some() {
        return Err("board is already claimed".to_string());
    }
    if peer.claim_self(dir).is_empty() {
        return Err("failed to claim board".to_string());
    }
    set_delegated(dir, None).map_err(|e| e.to_string())?;
    Ok(false)
}

/// Write `contents` to `path` so it is NEVER readable by others, not even
/// briefly: a fresh tmp file created with mode 0600 (unix), then renamed over
/// `path` (which replaces any looser-permissioned file there). The parent dir is
/// fsynced after the rename (unix), so the new file survives a power loss.
pub(crate) use crate::security::secrets::write_owner_only;

/// May a `--restricted` host start? `resuming` = `host_resumes(dir, --new-board)`. A resumed
/// restricted board needs its persisted trust log + epochs (`auth_store`), founded by this
/// `.device`: without them a restart would replay `--grant`s and re-mint epoch 1, which could
/// re-authorize a device revoked live. A rejected (corrupt/edited) file always refuses, and so
/// does one holding fewer items than `auth_mark` ([`read_auth_mark`]): an older copy.
pub fn check_restricted_resume(
    dir: &Path,
    resuming: bool,
    restore: &AuthRestore,
    founder: Option<[u8; 32]>,
    me: Option<[u8; 32]>,
    auth_mark: u64,
) -> Result<()> {
    match restore {
        AuthRestore::Rejected(why) => refuse(dir, &format!("its persisted trust log/epochs were rejected ({why})")),
        _ if !resuming => Ok(()),
        AuthRestore::Absent | AuthRestore::Skipped => {
            refuse(dir, "it has no persisted trust log/epochs for this board (hosted open, or by an older riftpipe)")
        }
        AuthRestore::Restored { .. } if founder.is_none() || founder != me => refuse(
            dir,
            &format!("its persisted trust log was founded by a device other than {}/.device", dir.display()),
        ),
        AuthRestore::Restored { trust, epochs } if ((trust + epochs) as u64) < auth_mark => refuse(
            dir,
            &format!(
                "its persisted trust log/epochs ({} items) are older than the last save recorded in {}/{HOST_FILE} \
                 ({auth_mark} items) — an older copy of auth.state was restored",
                trust + epochs,
                dir.display()
            ),
        ),
        AuthRestore::Restored { .. } => Ok(()),
    }
}

fn refuse(dir: &Path, why: &str) -> Result<()> {
    Err(anyerr(format!(
        "{} already hosts a board, but a --restricted host won't resume it: {why} — a restart without its \
         trust log could re-authorize a revoked device; rerun with --new-board to mint a new board/link",
        dir.display()
    )))
}

/// Load this device's persisted signing identity from `<dir>/.device` (a hex
/// seed, sealed when `dir` holds the `secrets::MARKER_FILE`), or mint + store one.
/// `.device` is a dot-file, so it stays machine-local and never syncs (the
/// `hidden()` rule). The seed is secret: the file is owner-only. A file that
/// exists but can't be read (a sealed one that won't open) is an error, never
/// minted over.
pub fn load_or_create_device(dir: &Path) -> std::io::Result<riftpipe_core::security::identity::DeviceKey> {
    use crate::security::secrets::{is_sealed_dir, read_secret_file, write_secret_file};
    use riftpipe_core::security::identity::DeviceKey;
    let path = dir.join(".device");
    if let Some(bytes) = read_secret_file(&path)? {
        if let Some(seed) = std::str::from_utf8(&bytes).ok().and_then(|hex| parse_hex32(hex.trim())) {
            return Ok(DeviceKey::from_seed(&seed));
        }
    }
    let key = DeviceKey::generate();
    write_secret_file(&path, hex32(&key.seed()).as_bytes(), is_sealed_dir(dir))?;
    Ok(key)
}

/// A joiner's persisted iroh identity for `dir` (`<dir>/`[`ENDPOINT_KEY_FILE`]), or a freshly
/// minted one stored there: owner-only, sealed when `dir` holds the `secrets::MARKER_FILE`
/// (like `.device`). A dot-file, so it never syncs. A file that exists but can't be read (a
/// sealed one that won't open) is an error, never minted over.
pub fn load_or_create_endpoint_key(dir: &Path) -> std::io::Result<SecretKey> {
    use crate::security::secrets::{is_sealed_dir, read_secret_file, write_secret_file};
    let path = dir.join(ENDPOINT_KEY_FILE);
    if let Some(bytes) = read_secret_file(&path)? {
        if let Some(k) = std::str::from_utf8(&bytes).ok().and_then(|hex| parse_hex32(hex.trim())) {
            return Ok(SecretKey::from_bytes(&k));
        }
    }
    let sk = SecretKey::generate();
    write_secret_file(&path, hex32(&sk.to_bytes()).as_bytes(), is_sealed_dir(dir))?;
    Ok(sk)
}

/// `boards host --access <mode>`: found the board whose `<dir>/.riftpipe-host` was just
/// minted — persist what a first `connect --accept --access <mode>` start persists: this
/// `.device` as founder (Admin), the access setting, epoch 1, and the auth mark. The first
/// `boards run` then resumes it like any restarted restricted host; a board whose trust log
/// is lost later is still refused ([`check_restricted_resume`]). Only for a freshly minted host
/// file: an existing board without a trust log must stay refused. Errs unless the result
/// passes the resume check.
pub fn found_restricted_host(dir: &Path, access: riftpipe_core::security::epoch::AccessMode) -> Result<()> {
    let host = read_host(dir)
        .map_err(anyerr)?
        .ok_or_else(|| anyerr(format!("{}/{HOST_FILE}: no host file", dir.display())))?;
    let binding = BoardBinding::from_secret(&host.board);
    let device = |dir: &Path| load_or_create_device(dir).map_err(|e| anyerr(format!("{}/.device: {e}", dir.display())));
    let key = device(dir)?;
    let genesis = if binding.creator.is_some() { key.bound_genesis(&binding.topic, None) } else { key.genesis() };
    let mut founder = TreePeer::new();
    founder.set_identity(key, true);
    founder.set_board(binding);
    match founder.restore_auth(dir) {
        AuthRestore::Absent if read_auth_mark(dir) > 0 => {
            return refuse(dir, "its persisted trust log/epochs are gone, though it saved some before");
        }
        AuthRestore::Absent => {
            founder.track_auth_mark();
            founder.add_trust(genesis);
            let _ = founder.access_at_startup(access, dir);
            let _ = founder.startup(); // mints epoch 1
            founder.save_auth(dir);
        }
        AuthRestore::Rejected(why) => return Err(anyerr(format!("{}: its trust log was rejected ({why})", dir.display()))),
        AuthRestore::Restored { .. } | AuthRestore::Skipped => {}
    }
    let mut resumed = TreePeer::new();
    resumed.set_identity(device(dir)?, true);
    resumed.set_board(binding);
    let restore = resumed.restore_auth(dir);
    check_restricted_resume(dir, true, &restore, resumed.founder(), resumed.device_id(), read_auth_mark(dir))
}

/// Default for `RIFTPIPE_PEER_MAX_AGE_DAYS`: a remembered peer not seen for this long is
/// dropped from the book (it's no longer re-dialed).
pub const PEER_MAX_AGE_DAYS: u64 = 7;

/// How long a peer may go unseen before it leaves the book: `RIFTPIPE_PEER_MAX_AGE_DAYS`
/// (default [`PEER_MAX_AGE_DAYS`]; `0` = never prune), in seconds.
pub fn peer_max_age_s() -> Option<u64> {
    parse_peer_max_age(std::env::var("RIFTPIPE_PEER_MAX_AGE_DAYS").ok().as_deref())
}

fn parse_peer_max_age(v: Option<&str>) -> Option<u64> {
    let days = v.and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(PEER_MAX_AGE_DAYS);
    (days > 0).then(|| days.saturating_mul(86_400))
}

/// This board's remembered peers (`<dir>/.riftpipe-peers`), or an empty book
/// if the file is absent, corrupt, or for a different topic. Ids not seen for
/// [`peer_max_age_s`] are pruned (and the file rewritten) before anyone dials them.
pub fn load_peer_book(dir: &Path, topic: [u8; 32]) -> PeerBook {
    let mut book = match std::fs::read(dir.join(PEERS_FILE)) {
        Ok(bytes) => PeerBook::decode(topic, &bytes),
        Err(_) => PeerBook::new(topic),
    };
    prune_peer_book(dir, &mut book, crate::sync::control::unix_now_secs(), peer_max_age_s());
    book
}

/// Prune `book` to ids seen within `max_age_s` of `now_s` (`None` = keep all) and save it
/// if that changed it. The board's founder/admins are device ids in the trust log, not
/// endpoint ids here, so nothing in the book is exempt; a pruned peer that comes back
/// dials us (or its host) itself and is noted again.
fn prune_peer_book(dir: &Path, book: &mut PeerBook, now_s: u64, max_age_s: Option<u64>) {
    if let Some(age) = max_age_s {
        if book.prune(now_s, age) {
            save_peer_book(dir, book);
        }
    }
}

/// Persist `book` owner-only ([`write_owner_only`]: it holds peers' IP addresses),
/// ignoring errors — a missed save just means fewer remembered peers to re-dial next time.
pub fn save_peer_book(dir: &Path, book: &PeerBook) {
    let _ = write_owner_only(&dir.join(PEERS_FILE), &book.encode());
}

/// Add every book peer's last-known address to `lookup`, so dialing it needs no
/// discovery service (a restarted host has no bootstrap, and a new port on the far
/// side leaves only our record of where the peer was).
/// `allowed_relays` is ignored when `!relay_only` (the normal, non-SSRF-constrained
/// case): book entries come from our own [`note_addr`] observations, not from an
/// untrusted caller, so they're trusted as-is.
fn seed_lookup(
    lookup: &MeshAddressLookup,
    book: &PeerBook,
    me: [u8; 32],
    relay_only: bool,
    allowed_relays: &[Url],
) {
    for id in book.ids().iter().filter(|id| **id != me) {
        if let Some(addr) = book.addr(*id).and_then(|a| rendezvous::decode_addrs(id, a)) {
            if relay_only {
                let clean = sanitize_peer_addr(&addr, allowed_relays);
                if !clean.addrs.is_empty() {
                    lookup.add_endpoint_addr(clean);
                }
            } else {
                lookup.add_endpoint_addr(addr);
            }
        }
    }
}

/// Strip all direct IP addresses (`TransportAddr::Ip`) and non-allowlisted relay URLs
/// from an untrusted `EndpointAddr` supplied by a wake caller.
///
/// Retains, for each `TransportAddr::Relay(url)` entry whose origin `(scheme, host,
/// port)` matches an entry in `allowed_relays`, the matching `allowed_relays` entry
/// itself — never the caller-supplied URL, which can share an origin with a
/// configured relay while differing in path/query/fragment. When no relay
/// survives filtering, falls back to `allowed_relays` so dialing still routes
/// through the server's configured relays.
pub fn sanitize_peer_addr(raw: &EndpointAddr, allowed_relays: &[Url]) -> EndpointAddr {
    let allowed: Vec<_> = allowed_relays
        .iter()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.origin().is_tuple())
        .collect();
    let mut kept: Vec<TransportAddr> = Vec::new();
    for addr in &raw.addrs {
        if let TransportAddr::Relay(relay_url) = addr {
            if let Ok(parsed) = Url::parse(relay_url.as_str()) {
                if parsed.origin().is_tuple() {
                    if let Some(canonical) = allowed.iter().find(|u| u.origin() == parsed.origin()) {
                        let ta = TransportAddr::Relay(RelayUrl::from((*canonical).clone()));
                        if !kept.iter().any(|existing| existing == &ta) {
                            kept.push(ta);
                        }
                    }
                }
            }
        }
    }
    if kept.is_empty() {
        for relay in &allowed {
            let ta = TransportAddr::Relay(RelayUrl::from((*relay).clone()));
            if !kept.iter().any(|existing| existing == &ta) {
                kept.push(ta);
            }
        }
    }
    EndpointAddr::from_parts(raw.id, kept)
}

/// Record the addresses `endpoint` knows for neighbor `id` in the book, the ones in
/// active use first (trimmed by [`rendezvous::encode_addrs`]). `true` if they changed.
pub(crate) async fn note_addr(endpoint: &Endpoint, book: &mut PeerBook, id: EndpointId) -> bool {
    let Some(info) = endpoint.remote_info(id).await else { return false };
    let mut addrs: Vec<_> = info.into_addrs().collect();
    addrs.sort_by_key(|a| !matches!(a.usage(), iroh::endpoint::TransportAddrUsage::Active));
    let addrs: Vec<iroh::TransportAddr> = addrs.into_iter().map(|a| a.into_addr()).collect();
    book.set_addr(*id.as_bytes(), rendezvous::encode_addrs(addrs.iter()))
}

enum EndpointOwner {
    Owned(Router),
    Shared(#[allow(dead_code)] MeshNode),
}

/// A joined gossip mesh for one shared tree: our endpoint (persisted or fresh identity),
/// the spawned or shared router, the split topic handles, and the frame cipher.
pub struct MeshConn {
    endpoint: Endpoint,
    owner: EndpointOwner,
    _gossip: Gossip,
    sender: GossipSender,
    receiver: GossipReceiver,
    my_id: EndpointId,
    /// The peer we bootstrapped off (`None` when we host the swarm) — kept so
    /// a TOTAL neighbor loss can re-join it: hyparview heals only from its
    /// passive view and never re-dials the original bootstrap on its own.
    bootstrap: Option<EndpointId>,
    /// Seals/opens every gossip frame with the key derived from the board
    /// secret — the relay and non-holders see only ciphertext.
    cipher: MeshCipher,
    /// Peers seen on earlier sessions of this board (host restart, or a
    /// joiner that reconnects): dialed alongside `bootstrap` at join time and
    /// on total neighbor loss.
    peers: PeerBook,
    /// The board's secret (used for head-check and `"link"` wake authentication).
    board: BoardSecret,
    /// The board's topic bytes (`H(secret)`): binds passkey links and scopes
    /// the tree's durable records.
    binding: BoardBinding,
    /// See [`MeshConn::receive_blackout`].
    blackout: Arc<std::sync::atomic::AtomicBool>,
    /// The board-record publish/resolve task (`dht`/`both` discovery only).
    rendezvous: Option<Rendezvous>,
    /// The endpoint's in-memory address lookup: the bootstrap's address, the book's
    /// last-known addresses ([`seed_lookup`]), and the board record's entries.
    lookup: MeshAddressLookup,
    /// Whether this connection strips IP transports/addresses and stays relay-only.
    relay_only: bool,
    /// The allowlisted relay origins `relay_only` is constrained to (ignored otherwise).
    allowed_relays: Vec<Url>,
    /// Shared or per-connection `BLOB_ALPN` protocol router.
    blob_router: BlobRouter,
}

/// Inputs to [`MeshConn::join_with`].
pub struct JoinOpts {
    pub board: BoardSecret,
    pub bootstrap: Option<EndpointAddr>,
    /// Persisted identity (host restart = same EndpointId); `None` = fresh key.
    pub secret_key: Option<SecretKey>,
    /// Peers seen on earlier sessions of this board: dialed now and on total loss.
    pub peers: PeerBook,
    /// How to find peers beyond the bootstrap/book: n0 DNS and/or the board record.
    pub discovery: DiscoveryConfig,
    /// Server-mode transport: disable portmapper and strip IP transports/addresses so
    /// the endpoint dials strictly over relays, never touches n0 DNS or pkarr/DHT
    /// board-record discovery, and constrains every relay URL it dials (bootstrap,
    /// peer book, rejoin) to `allowed_relays`.
    pub relay_only: bool,
    /// The allowlisted relay origins `relay_only` is constrained to (ignored
    /// when `!relay_only`).
    pub allowed_relays: Vec<Url>,
}

impl MeshConn {
    /// Bind an endpoint (fresh, or `opts.secret_key` for a persisted identity)
    /// and subscribe to the board's topic (`H(secret)`), dialing the bootstrap
    /// AND every remembered peer so a restarted host or joiner reconnects
    /// without waiting on discovery. The `secret` both names the topic and
    /// keys the frame cipher, so only link-holders find and can read the board.
    pub async fn join_with(opts: JoinOpts) -> Result<MeshConn> {
        let JoinOpts { board, bootstrap, secret_key, peers, discovery, relay_only, allowed_relays } = opts;
        // Seed the bootstrap address so we can dial it without waiting on discovery.
        let lookup = MeshAddressLookup::default();
        let mut boot = Vec::new();
        if let Some(addr) = &bootstrap {
            boot.push(addr.id);
            if relay_only {
                let clean = sanitize_peer_addr(addr, &allowed_relays);
                if !clean.addrs.is_empty() {
                    lookup.add_endpoint_addr(clean);
                }
            } else {
                lookup.add_endpoint_addr(addr.clone());
            }
        }
        let bootstrap_id = bootstrap.map(|a| a.id);
        // Security: `relay_only` must never fall back to `presets::N0` or a pkarr
        // resolver — either would let a bootstrap/book `EndpointId` resolve to an
        // attacker-controlled relay, bypassing the `allowed_relays` check below
        // (SSRF). Always bind with `presets::Minimal`, a `RelayMode::Custom` built
        // only from `allowed_relays`, and `lookup` as the sole address lookup.
        let mut b = if relay_only {
            let map: iroh::RelayMap = allowed_relays
                .iter()
                .cloned()
                .map(|u| iroh::RelayConfig::new(RelayUrl::from(u), None))
                .collect();
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .relay_mode(iroh::RelayMode::Custom(map))
                .transport_config(crate::net::transport::mesh_quic_config())
                .address_lookup(lookup.clone())
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .clear_ip_transports()
        } else {
            rendezvous::endpoint_builder(&discovery).address_lookup(lookup.clone())
        };
        if let Some(sk) = secret_key {
            b = b.secret_key(sk);
        }
        let endpoint = b.bind().await.map_err(anyerr)?;
        let my_id = endpoint.id();
        seed_lookup(&lookup, &peers, *my_id.as_bytes(), relay_only, &allowed_relays);
        // Re-dial every peer we've seen on this board before (a restarted host
        // has no bootstrap of its own; a reconnecting joiner may need more
        // than just the host).
        for id in peers.ids() {
            if let Ok(pid) = EndpointId::from_bytes(id) {
                if pid != my_id && !boot.contains(&pid) {
                    boot.push(pid);
                }
            }
        }
        // The library's 4 KiB frame limit stays at its default: big messages are
        // chunked (`core::sync::encode_mesh_frames`) so no peer — however old —
        // ever receives an over-limit frame.
        let gossip = Gossip::builder().spawn(endpoint.clone());
        let blob_router = BlobRouter::new(endpoint.id());
        let router = Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .accept(BLOB_ALPN, blob_router.clone())
            .spawn();
        let topic = gossip
            .subscribe(topic_of(&board), vec![])
            .await
            .map_err(anyerr)?;
        let (sender, receiver) = topic.split();
        // Start the address producer before any bootstrap dials can resolve IP-only addresses.
        // `relay_only` skips it entirely: the board record is published/resolved over
        // pkarr relays or the BitTorrent DHT, neither of which `allowed_relays` constrains.
        let rendezvous = if relay_only {
            None
        } else {
            Rendezvous::spawn_for(endpoint.clone(), lookup.clone(), sender.clone(), board, &discovery)
        };
        if !boot.is_empty() {
            sender.join_peers(boot).await.map_err(anyerr)?;
        }
        let cipher = board.mesh_cipher();
        Ok(MeshConn {
            endpoint,
            owner: EndpointOwner::Owned(router),
            _gossip: gossip,
            sender,
            receiver,
            my_id,
            bootstrap: bootstrap_id,
            cipher,
            peers,
            board,
            binding: BoardBinding::from_secret(&board),
            blackout: Arc::default(),
            rendezvous,
            lookup,
            relay_only,
            allowed_relays,
            blob_router,
        })
    }

    /// Attach a single board topic to an existing shared [`MeshNode`] without binding
    /// a new endpoint or router. Dropping or shutting down the resulting [`MeshConn`]
    /// unsubscribes this topic while leaving `node` running for sibling topics.
    pub(crate) async fn attach_to_node(node: MeshNode, opts: TopicJoinOpts) -> Result<MeshConn> {
        let TopicJoinOpts { board, bootstrap, peers, discovery } = opts;
        let relay_only = node.relay_only();
        let allowed_relays = node.allowed_relays().to_vec();
        let lookup = node.lookup().clone();
        let endpoint = node.endpoint().clone();
        let gossip = node.gossip().clone();
        let blob_router = node.blob_router().clone();
        let my_id = endpoint.id();

        let mut boot = Vec::new();
        if let Some(addr) = &bootstrap {
            boot.push(addr.id);
            if relay_only {
                let clean = sanitize_peer_addr(addr, &allowed_relays);
                if !clean.addrs.is_empty() {
                    lookup.add_endpoint_addr(clean);
                }
            } else {
                lookup.add_endpoint_addr(addr.clone());
            }
        }
        let bootstrap_id = bootstrap.map(|a| a.id);

        seed_lookup(&lookup, &peers, *my_id.as_bytes(), relay_only, &allowed_relays);
        for id in peers.ids() {
            if let Ok(pid) = EndpointId::from_bytes(id) {
                if pid != my_id && !boot.contains(&pid) {
                    boot.push(pid);
                }
            }
        }

        let topic = gossip
            .subscribe(topic_of(&board), vec![])
            .await
            .map_err(anyerr)?;
        let (sender, receiver) = topic.split();
        let effective_discovery = discovery.as_ref().unwrap_or(node.discovery());
        let rendezvous = if relay_only {
            None
        } else {
            Rendezvous::spawn_for(
                endpoint.clone(),
                lookup.clone(),
                sender.clone(),
                board,
                effective_discovery,
            )
        };
        if !boot.is_empty() {
            sender.join_peers(boot).await.map_err(anyerr)?;
        }
        let cipher = board.mesh_cipher();
        Ok(MeshConn {
            endpoint,
            owner: EndpointOwner::Shared(node),
            _gossip: gossip,
            sender,
            receiver,
            my_id,
            bootstrap: bootstrap_id,
            cipher,
            peers,
            board,
            binding: BoardBinding::from_secret(&board),
            blackout: Arc::default(),
            rendezvous,
            lookup,
            relay_only,
            allowed_relays,
            blob_router,
        })
    }

    /// Bind a fresh endpoint and subscribe to the board's topic.
    pub async fn join(board: BoardSecret, bootstrap: Option<EndpointAddr>) -> Result<MeshConn> {
        Self::join_with(JoinOpts {
            board,
            bootstrap,
            secret_key: None,
            peers: PeerBook::new(board.topic()),
            discovery: DiscoveryConfig::default(),
            relay_only: false,
            allowed_relays: Vec::new(),
        })
        .await
    }

    /// Sanitize an untrusted caller `EndpointAddr` (stripping all IP addresses and
    /// non-allowlisted relays), register it in our address lookup, and ask gossip to join it.
    pub async fn dial_sanitized_peer(
        &self,
        addr: &EndpointAddr,
        allowed_relays: &[Url],
    ) -> Result<EndpointAddr> {
        let clean = sanitize_peer_addr(addr, allowed_relays);
        if clean.id != self.my_id {
            self.lookup.add_endpoint_addr(clean.clone());
            self.sender.join_peers(vec![clean.id]).await.map_err(anyerr)?;
        }
        Ok(clean)
    }

    /// The underlying endpoint (for `online()` / address sharing in tests).
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The [`BlobRouter`] serving `BLOB_ALPN` streams for this connection (shared on [`MeshNode`]).
    pub fn blob_router(&self) -> &BlobRouter {
        &self.blob_router
    }

    /// Test hook (simulated loss): while the flag is set, `run` discards every
    /// received gossip message unread — so a test can prove that a repair came
    /// from anti-entropy, not from the original broadcast.
    #[doc(hidden)]
    pub fn receive_blackout(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.blackout.clone()
    }

    /// Test hook: broadcast an arbitrary `MeshMsg` (e.g. a forged claim) over the sealed swarm.
    #[doc(hidden)]
    pub async fn broadcast_for_test(&self, msg: &MeshMsg) -> Result<()> {
        let plain = postcard::to_allocvec(msg).map_err(anyerr)?;
        let sealed = self.cipher.seal(&plain);
        self.sender.broadcast(bytes::Bytes::from(sealed)).await.map_err(anyerr)
    }
}

/// Live host-side admin commands processed by the mesh loop on the active [`TreePeer`].
pub enum HostCommand {
    /// Enroll an on-demand board server into the board's `TrustLog`, wrap the current
    /// epoch key for `enc_pub`, persist `auth.state`, broadcast the resulting messages,
    /// and return the current verified `TrustEntry` list.
    AttachServer {
        spec: riftpipe_core::security::identity::ServerSpec,
        enc_pub: [u8; 32],
        reply: tokio::sync::oneshot::Sender<
            std::result::Result<Vec<riftpipe_core::security::identity::TrustEntry>, String>,
        >,
    },
    /// Remove the active board server from the board's `TrustLog` (revoking its
    /// `device_id`, appending `TrustEntry::Server { server: None }`, rotating the
    /// epoch), persist `auth.state`, and broadcast the resulting messages.
    RemoveServer {
        reply: tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
    },
}

/// Live grant notification delivered over [`RunOpts::grant_rx`] (for example from
/// [`crate::security::invite::InviteHost`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantNotice {
    pub device: riftpipe_core::security::identity::DeviceId,
    pub role: riftpipe_core::security::identity::Role,
    pub drop_prefix: Option<String>,
}

impl GrantNotice {
    pub fn member(device: riftpipe_core::security::identity::DeviceId) -> Self {
        Self {
            device,
            role: riftpipe_core::security::identity::Role::Member,
            drop_prefix: None,
        }
    }

    pub fn viewer(device: riftpipe_core::security::identity::DeviceId) -> Self {
        Self {
            device,
            role: riftpipe_core::security::identity::Role::Viewer,
            drop_prefix: None,
        }
    }

    pub fn drop(device: riftpipe_core::security::identity::DeviceId, prefix: String) -> Self {
        Self {
            device,
            role: riftpipe_core::security::identity::Role::Drop,
            drop_prefix: Some(prefix),
        }
    }
}


/// Options for driving a mesh sync session via [`run_with`] or [`join_and_run_with_opts`].
#[derive(Default)]
pub struct RunOpts {
    /// Filesystem watcher events for local edits. `None` disables watcher-driven outbound
    /// scanning (for example in strict sink mode, or when polling is used instead).
    pub watch_rx: Option<UnboundedReceiver<PathBuf>>,
    /// Fallback periodic directory rescan for local edits when no filesystem watcher is active.
    /// Ignored when `!mode.has_outbound()` (for example in strict sink mode).
    pub poll: bool,
    /// Local inbound/outbound replication policy (`ReadWrite` by default; [`SyncMode::sink`],
    /// [`SyncMode::sink_allowing`], [`SyncMode::scoped`], or [`SyncMode::upstream_only`]).
    pub mode: SyncMode,
    /// Optional programmatic shutdown trigger. When resolved (sent or sender dropped), the
    /// session persists the peer book, flushes queued outbound messages up to `SHUTDOWN_FLUSH`,
    /// and returns `Ok(())`.
    pub shutdown: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Optional cooperative shutdown watch channel. When the value becomes `true` (or the
    /// sender is dropped), the session exits cleanly just like [`Self::shutdown`].
    pub shutdown_watch: Option<tokio::sync::watch::Receiver<bool>>,
    /// Optional channel of newly approved [`GrantNotice`]s
    /// (for example from [`crate::security::invite::InviteHost`]). Grants are applied and
    /// broadcast immediately without waiting for the 1 s control-file poll tick.
    pub grant_rx: Option<UnboundedReceiver<GrantNotice>>,
    /// Optional channel of live host-side admin commands (e.g. [`HostCommand::AttachServer`]
    /// from [`crate::sync::RestrictedHost::attach_server`]).
    pub host_cmd_rx: Option<UnboundedReceiver<HostCommand>>,
    /// Optional reactive watch channel updated whenever Layer 1 sync confirmation changes
    /// (on direct `Hello` receipt from a neighbor or when local state advances).
    pub confirm_tx: Option<tokio::sync::watch::Sender<SyncConfirmSnapshot>>,
    /// Optional reactive watch channel updated with structured [`SyncTelemetrySnapshot`]s
    /// on periodic anti-entropy ticks, link transitions, and backpressure/resync anomalies.
    pub telemetry_tx: Option<tokio::sync::watch::Sender<SyncTelemetrySnapshot>>,
    /// Optional reactive watch channel updated with live [`SyncProgressSnapshot`]s
    /// (file/byte counters, in-flight `BLOB_ALPN` chunk progress, per-peer routing, and convergence).
    pub progress_tx: Option<tokio::sync::watch::Sender<SyncProgressSnapshot>>,
    /// Optional channel of relative `.wal` paths to evict locally via [`TreePeer::evict_local_wal`]
    /// without emitting network `Delete` tombstones (used by bounded telemetry WAL retention).
    pub wal_evict_rx: Option<UnboundedReceiver<String>>,
    /// Optional untrusted board-server hint decoded from a `t2.` ticket (`EXT_SERVER_HINT = 1`).
    /// Overridden by `TrustLog::server()` on claimed boards (including `None`).
    pub server_hint: Option<riftpipe_core::security::ticket::ServerHint>,
    /// True when joining from a fresh `t2.` share link carrying a `ServerHint` (triggers an
    /// immediate `0 s` head-check + `WakeReason::Invite` wake if needed).
    pub fresh_invite: bool,
    /// Override `ALLOW_DEV_URLS` / `RIFTPIPE_ALLOW_DEV_SERVER_URLS` for loopback/dev board-server
    /// wake and head checks (`None` falls back to the environment variables).
    pub allow_dev_urls: Option<bool>,
    /// Override the edit-debounce delay (seconds) before waking a board server
    /// (`None` falls back to `RIFTPIPE_WAKE_EDIT_SECS`, default `10`).
    pub wake_edit_secs: Option<u64>,
    /// Override the no-peer missing-state delay (seconds) before waking a board server
    /// (`None` falls back to `RIFTPIPE_WAKE_MISSING_SECS`, default `5`).
    pub wake_missing_secs: Option<u64>,
    /// Optional external state directory separating machine-local `.riftpipe-*` /
    /// `.riftpipe-sync/` state from `dir` (`None` uses `peer.layout()` or `dir`).
    pub state_dir: Option<PathBuf>,
    /// Optional symmetric [`riftpipe_core::sync::PathFilter`] applied to local scanning,
    /// outbound changes, and inbound messages.
    pub path_filter: Option<riftpipe_core::sync::PathFilter>,
    /// Optional override for the large-file blob threshold (bytes).
    /// `None` uses [`riftpipe_core::sync::blob::DEFAULT_LARGE_FILE_THRESHOLD`].
    pub large_file_threshold: Option<u64>,
    /// Optional pre-opened control-file tailer. Pass this when the caller
    /// acquired `.riftpipe-peer.lock` before spawning [`run_with`] so commands
    /// appended as soon as `control::peer_running` becomes true are never missed.
    pub control: Option<crate::sync::control::Control>,
    /// Skip the initial `peer.seed(dir)` scan on startup. Used by blind drop-box host channels so
    /// pre-existing files in `dir` never enter the drop channel's `Syncer` or epoch key.
    pub skip_seed: bool,
}

/// Create a reactive watch channel pair for Layer 1 [`SyncConfirmSnapshot`] updates.
/// Pass the sender to [`RunOpts::with_confirm`] and observe or `wait_for(...)` on the receiver.
pub fn confirm_channel(
) -> (
    tokio::sync::watch::Sender<SyncConfirmSnapshot>,
    tokio::sync::watch::Receiver<SyncConfirmSnapshot>,
) {
    tokio::sync::watch::channel(SyncConfirmSnapshot::default())
}

/// Create a reactive watch channel pair for structured [`SyncTelemetrySnapshot`] updates.
/// Pass the sender to [`RunOpts::with_telemetry`] to observe telemetry from a running mesh session.
pub fn telemetry_channel(
) -> (
    tokio::sync::watch::Sender<SyncTelemetrySnapshot>,
    tokio::sync::watch::Receiver<SyncTelemetrySnapshot>,
) {
    tokio::sync::watch::channel(SyncTelemetrySnapshot::default())
}

/// Create a reactive watch channel pair for live [`SyncProgressSnapshot`] updates.
/// Pass the sender to [`RunOpts::with_progress`] to observe live progress or pass the receiver
/// to [`crate::sync::wait_converged`].
pub fn progress_channel(
) -> (
    tokio::sync::watch::Sender<SyncProgressSnapshot>,
    tokio::sync::watch::Receiver<SyncProgressSnapshot>,
) {
    tokio::sync::watch::channel(SyncProgressSnapshot::default())
}

impl RunOpts {
    /// Default read-write options with no watcher, no polling, and no programmatic shutdown.
    pub fn new() -> Self {
        Self::default()
    }

    /// Strict read-only sink options (no watcher, no poll).
    pub fn sink() -> Self {
        Self { mode: SyncMode::sink(), ..Self::default() }
    }

    /// Allow-listed sink options (e.g. `["checkpoints/"]`).
    pub fn sink_allowing<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self { mode: SyncMode::sink_allowing(patterns), ..Self::default() }
    }

    /// Scoped hub-and-spoke options with explicit `inbound` and `outbound` relative path
    /// allow-lists (e.g. `inbound: ["checkpoints/node-a.json"]`, `outbound: ["metrics/node-a/"]`).
    pub fn scoped<I1, S1, I2, S2>(inbound: I1, outbound: I2) -> Self
    where
        I1: IntoIterator<Item = S1>,
        S1: AsRef<str>,
        I2: IntoIterator<Item = S2>,
        S2: AsRef<str>,
    {
        Self { mode: SyncMode::scoped(inbound, outbound), ..Self::default() }
    }

    /// Upstream-only writer options: publishes only `outbound` paths and accepts zero inbound data.
    pub fn upstream_only<I, S>(outbound: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self { mode: SyncMode::upstream_only(outbound), ..Self::default() }
    }

    /// Attach a filesystem watcher channel (`tree::watch`).
    pub fn with_watch(mut self, rx: UnboundedReceiver<PathBuf>) -> Self {
        self.watch_rx = Some(rx);
        self
    }

    /// Enable or disable periodic fallback polling.
    pub fn with_poll(mut self, poll: bool) -> Self {
        self.poll = poll;
        self
    }

    /// Set the peer's outbound [`SyncMode`].
    pub fn with_mode(mut self, mode: SyncMode) -> Self {
        self.mode = mode;
        self
    }

    /// Attach a programmatic shutdown signal.
    pub fn with_shutdown(mut self, shutdown: tokio::sync::oneshot::Receiver<()>) -> Self {
        self.shutdown = Some(shutdown);
        self
    }

    /// Attach a cooperative watch-based shutdown signal (triggers when `*rx` becomes `true`
    /// or the sender is dropped).
    pub fn with_shutdown_watch(mut self, shutdown: tokio::sync::watch::Receiver<bool>) -> Self {
        self.shutdown_watch = Some(shutdown);
        self
    }

    /// Attach a live grant notification channel (e.g. from [`crate::security::invite::InviteHost`])
    /// to apply and broadcast newly approved devices immediately.
    pub fn with_grant_rx(
        mut self,
        rx: UnboundedReceiver<GrantNotice>,
    ) -> Self {
        self.grant_rx = Some(rx);
        self
    }

    /// Attach a live host-command channel (e.g. from [`crate::sync::RestrictedHost`]).
    pub fn with_host_cmd_rx(mut self, rx: UnboundedReceiver<HostCommand>) -> Self {
        self.host_cmd_rx = Some(rx);
        self
    }

    /// Attach a pre-opened control-file tailer (e.g. opened before acquiring
    /// `.riftpipe-peer.lock` in [`crate::sync::RestrictedHost::start`]).
    pub fn with_control(mut self, control: crate::sync::control::Control) -> Self {
        self.control = Some(control);
        self
    }
    /// Skip the initial `peer.seed(dir)` scan on startup (e.g. blind drop-box host channels).
    pub fn with_skip_seed(mut self, skip_seed: bool) -> Self {
        self.skip_seed = skip_seed;
        self
    }


    /// Attach a Layer 1 sync-confirmation watch sender (see [`confirm_channel`]).
    pub fn with_confirm(mut self, tx: tokio::sync::watch::Sender<SyncConfirmSnapshot>) -> Self {
        self.confirm_tx = Some(tx);
        self
    }

    /// Attach a structured telemetry snapshot watch sender (see [`telemetry_channel`]).
    pub fn with_telemetry(mut self, tx: tokio::sync::watch::Sender<SyncTelemetrySnapshot>) -> Self {
        self.telemetry_tx = Some(tx);
        self
    }

    /// Attach a live sync progress snapshot watch sender (see [`progress_channel`]).
    pub fn with_progress(mut self, tx: tokio::sync::watch::Sender<SyncProgressSnapshot>) -> Self {
        self.progress_tx = Some(tx);
        self
    }

    /// Attach a channel of relative `.wal` paths to evict locally via [`TreePeer::evict_local_wal`].
    pub fn with_wal_evict(mut self, rx: UnboundedReceiver<String>) -> Self {
        self.wal_evict_rx = Some(rx);
        self
    }

    /// Attach an untrusted [`riftpipe_core::security::ticket::ServerHint`] from a `t2.` ticket.
    pub fn with_server_hint(mut self, hint: riftpipe_core::security::ticket::ServerHint) -> Self {
        self.server_hint = Some(hint);
        self
    }

    /// Mark this session as a fresh `t2.` invite link join (immediate `0 s` head-check / wake).
    pub fn with_fresh_invite(mut self, fresh: bool) -> Self {
        self.fresh_invite = fresh;
        self
    }

    /// Override whether loopback/dev HTTP board-server URLs are permitted for this session.
    pub fn with_allow_dev_urls(mut self, allow: bool) -> Self {
        self.allow_dev_urls = Some(allow);
        self
    }

    /// Override the board-server wake debounce timers (edit and missing-peer, in seconds).
    pub fn with_wake_delays(mut self, edit_secs: u64, missing_secs: u64) -> Self {
        self.wake_edit_secs = Some(edit_secs);
        self.wake_missing_secs = Some(missing_secs);
        self
    }

    /// Set an explicit external `state_dir` for machine-local riftpipe state files.
    pub fn with_state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.state_dir = Some(dir.into());
        self
    }
    /// Configure a symmetric [`riftpipe_core::sync::PathFilter`] applied to this session's
    /// [`TreePeer`] before initial tree seeding.
    pub fn with_path_filter(mut self, filter: riftpipe_core::sync::PathFilter) -> Self {
        self.path_filter = Some(filter);
        self
    }

    /// Override the large-file blob threshold (bytes) on this session's [`TreePeer`].
    pub fn with_large_file_threshold(mut self, bytes: u64) -> Self {
        self.large_file_threshold = Some(bytes);
        self
    }
}

/// An opened host mesh session ready to share its ticket and drive via [`run`] or [`run_with`].
pub struct HostSession {
    /// The persisted or freshly minted host record (`.riftpipe-host` / `.riftpipe-host.v2`).
    pub host: HostFile,
    /// The joined host [`MeshConn`].
    pub conn: MeshConn,
    /// This host's best-effort local/relay [`EndpointAddr`] after waiting briefly for `online()`.
    pub addr: EndpointAddr,
    /// The encoded share ticket for this board and address.
    pub ticket: String,
}

/// Join the gossip mesh as host for `host` in `dir`, wait briefly for the endpoint to come
/// online (up to `online_timeout`), compute its [`EndpointAddr`], and encode its share ticket.
pub async fn open_host(
    dir: &Path,
    host: HostFile,
    discovery: DiscoveryConfig,
    online_timeout: Duration,
) -> Result<HostSession> {
    let peers = load_peer_book(dir, host.board.topic());
    let conn = MeshConn::join_with(JoinOpts {
        board: host.board,
        bootstrap: None,
        secret_key: Some(host.secret_key()),
        peers,
        discovery,
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await?;
    let _ = tokio::time::timeout(online_timeout, conn.endpoint().online()).await;
    let addr = crate::net::transport::local_addr(conn.endpoint()).await;
    let ticket = encode_ticket(&host.board, &addr, &[]);
    Ok(HostSession { host, conn, addr, ticket })
}

async fn join_mesh_conn(
    board: BoardSecret,
    host_addr: EndpointAddr,
    discovery: DiscoveryConfig,
    dir: &Path,
) -> Result<MeshConn> {
    let host_id = host_addr.id;
    let topic = board.topic();
    // The same EndpointId every session, so the host's book keeps one live id for us.
    // Unreadable (e.g. a sealed key whose keystore is unavailable): a one-off key, file kept.
    let secret_key = match load_or_create_endpoint_key(dir) {
        Ok(sk) => sk,
        Err(e) => {
            eprintln!("[mesh] {}/{ENDPOINT_KEY_FILE}: {e} — joining with a one-off endpoint id", dir.display());
            SecretKey::generate()
        }
    };
    let conn = MeshConn::join_with(JoinOpts {
        board,
        bootstrap: Some(host_addr),
        secret_key: Some(secret_key),
        peers: load_peer_book(dir, topic),
        discovery,
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await?;
    eprintln!("[mesh] joined board {} (host {}) as {} — sealed", board_fingerprint(&board), host_id, conn.my_id);
    Ok(conn)
}

/// Join the mesh behind `host_addr` (a browser share link's decoded ticket) and
/// sync `dir` with the swarm until the gossip stream ends. Mirrors
/// [`super::tree::run`]: one `select!` loop over watcher events (`rx`), gossip
/// events, and — when `poll` is set because the watcher failed — a slow rescan.
pub async fn join_and_run(
    board: BoardSecret,
    host_addr: EndpointAddr,
    dir: &Path,
    peer: &mut TreePeer,
    rx: &mut UnboundedReceiver<PathBuf>,
    poll: bool,
) -> Result<()> {
    join_and_run_with(board, host_addr, DiscoveryConfig::default(), dir, peer, rx, poll).await
}

/// [`join_and_run`] with an explicit [`DiscoveryConfig`] (`connect --discovery`).
pub async fn join_and_run_with(
    board: BoardSecret,
    host_addr: EndpointAddr,
    discovery: DiscoveryConfig,
    dir: &Path,
    peer: &mut TreePeer,
    rx: &mut UnboundedReceiver<PathBuf>,
    poll: bool,
) -> Result<()> {
    let conn = join_mesh_conn(board, host_addr, discovery, dir).await?;
    run(conn, dir, peer, rx, poll).await
}

/// [`join_and_run_with`] configured by [`RunOpts`] (watcher, polling, [`SyncMode`], and
/// programmatic shutdown).
pub async fn join_and_run_with_opts(
    board: BoardSecret,
    host_addr: EndpointAddr,
    discovery: DiscoveryConfig,
    dir: &Path,
    peer: &mut TreePeer,
    mut opts: RunOpts,
) -> Result<()> {
    let state_dir = opts.state_dir.as_deref().unwrap_or(dir);
    let conn = match opts.shutdown.as_mut() {
        Some(stop) => tokio::select! {
            r = join_mesh_conn(board, host_addr, discovery, state_dir) => r?,
            _ = stop => return Ok(()),
        },
        None => join_mesh_conn(board, host_addr, discovery, state_dir).await?,
    };
    run_with(conn, dir, peer, opts).await
}

/// Write `.riftpipe-auth.json` (stamped with `pid` + `updatedAt`, unix seconds) when the
/// snapshot differs from `last` (the previous write's unstamped text); no-op otherwise, and for
/// a peer with no identity. Returns whether it wrote.
fn sync_state(peer: &TreePeer, dir: &Path, last: &mut String) -> bool {
    let Some(mut json) = peer.auth_state_json() else { return false };
    let text = json.to_string();
    if text == *last {
        return false;
    }
    json["pid"] = std::process::id().into();
    json["updatedAt"] = crate::sync::control::unix_now_secs().into();
    match crate::sync::control::write_state(dir, &serde_json::to_string_pretty(&json).unwrap_or_default()) {
        Ok(()) => {
            *last = text;
            true
        }
        Err(e) => {
            eprintln!("[auth] writing .riftpipe-auth.json failed: {e}");
            false
        }
    }
}

/// Removes `<dir>/.riftpipe-auth.json` when the mesh loop ends, however it ends.
struct StateFileGuard(PathBuf);

impl Drop for StateFileGuard {
    fn drop(&mut self) {
        crate::sync::control::remove_state(&self.0);
    }
}

/// Resolves on Ctrl-C, or SIGTERM on unix (what `kill` and Node's `proc.kill()` send).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// The driver's one outbound queue (see `core::outqueue`) + its wakeup.
#[derive(Clone)]
pub(crate) struct Out {
    q: Arc<std::sync::Mutex<OutQueue>>,
    wake: Arc<tokio::sync::Notify>,
    /// The drain is sending a popped message. Set while holding `q`'s lock, so
    /// "queue empty and not sending" read under that lock means all sent.
    sending: Arc<std::sync::atomic::AtomicBool>,
}

/// How long a clean shutdown waits for queued messages (e.g. a revoke or grant
/// issued in the last tick) to go out before the drain is aborted.
pub(crate) const SHUTDOWN_FLUSH: Duration = Duration::from_secs(2);

impl Out {
    pub(crate) fn new() -> Self {
        Out {
            q: Arc::new(std::sync::Mutex::new(OutQueue::new())),
            wake: Arc::new(tokio::sync::Notify::new()),
            sending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
    /// The next message to send, marking the drain busy while it sends it.
    fn take(&self) -> Option<(Scope, Vec<Vec<u8>>)> {
        let mut q = self.q.lock().unwrap();
        let next = q.pop();
        self.sending.store(next.is_some(), std::sync::atomic::Ordering::SeqCst);
        next
    }
    pub(crate) fn drained(&self) -> bool {
        let q = self.q.lock().unwrap();
        q.is_empty() && !self.sending.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// Wait (up to `limit`) until the drain has sent everything queued.
    pub(crate) async fn flush(&self, limit: Duration) -> bool {
        tokio::time::timeout(limit, async {
            while !self.drained() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .is_ok()
    }
    pub(crate) fn push(&self, scope: Scope, key: Option<String>, m: &MeshMsg) {
        self.q.lock().unwrap().push(scope, key, m);
        self.wake.notify_one();
    }
    pub(crate) fn push_bulk(&self, scope: Scope, key: Option<String>, m: &MeshMsg) {
        self.q.lock().unwrap().push_bulk(scope, key, m);
        self.wake.notify_one();
    }
    pub(crate) fn queued_bytes(&self) -> usize {
        self.q.lock().unwrap().queued_bytes()
    }
    pub(crate) fn swarm(&self, m: &MeshMsg) {
        self.push(Scope::Swarm, None, m)
    }
    #[cfg(feature = "server")]
    pub(crate) fn stats(&self) -> OutQueueStats {
        self.q.lock().unwrap().stats()
    }
    #[cfg(feature = "server")]
    pub(crate) fn shed(&self) -> u64 {
        self.q.lock().unwrap().shed()
    }
}

/// Aborts the drain task when `run` ends, however it ends.
pub(crate) struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn handle_sync_effects(
    effects: Vec<MeshEffect>,
    session: &mut MeshSession,
    peer: &TreePeer,
    out: &Out,
) {
    for eff in effects {
        match eff {
            MeshEffect::LogAssemblerEvicted { count } => {
                eprintln!("[mesh] dropped {count} partial message(s) — anti-entropy will repair");
            }
            MeshEffect::LogOutboundShed { count } => {
                eprintln!("[mesh] outbound queue over budget — shed {count} message(s); anti-entropy will repair");
            }
            MeshEffect::PublishHello { scope } => {
                if let Some(mm) = peer.sign_mesh(peer.hello()) {
                    out.push(scope, None, &mm);
                }
            }
            MeshEffect::SendStateDigest => {
                if !peer.auth_recovery_blocked() && !peer.view_only() {
                    let digest = peer.syncer().sync_digest();
                    if let Some(mm) = peer.sign_mesh(riftpipe_core::sync::SyncMsg::StateDigest { digest }) {
                        out.push(Scope::Neighbors, None, &mm);
                    }
                }
            }
            MeshEffect::SendResyncRequest => {
                if !peer.auth_recovery_blocked() {
                    let msg = if peer.view_only() {
                        peer.hello()
                    } else {
                        riftpipe_core::sync::SyncMsg::ResyncRequest
                    };
                    if let Some(mm) = peer.sign_mesh(msg) {
                        out.push(Scope::Swarm, None, &mm);
                    }
                }
            }
            MeshEffect::TriggerPacedFullResend => {
                if !peer.auth_recovery_blocked() && !peer.view_only() {
                    let msgs = peer.full_state();
                    session.enqueue_full_resend(Scope::Swarm, msgs);
                }
            }
            MeshEffect::SendBulk { items } => {
                for (scope, key, msg) in items {
                    if let Some(mm) = peer.sign_mesh(msg) {
                        out.push_bulk(scope, key, &mm);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Seal and send queued messages one at a time, frames back-to-back, off the
/// receive loop. Every frame is AEAD-sealed so only link-holders can
/// read/inject. A failed send must not kill the session (anti-entropy repairs
/// it), but it must be VISIBLE — a silently dropped broadcast reads as
/// "synced" when it isn't.
#[cfg(all(test, feature = "server"))]
pub(crate) fn spawn_drain(sender: GossipSender, cipher: Arc<MeshCipher>, out: Out) -> AbortOnDrop {
    spawn_drain_with_counters(sender, cipher, out, None)
}

pub(crate) fn spawn_drain_with_counters(
    sender: GossipSender,
    cipher: Arc<MeshCipher>,
    out: Out,
    counters: Option<Arc<Counters>>,
) -> AbortOnDrop {
    spawn_drain_with(out, move |scope, b| {
        let (sender, cipher, counters) = (sender.clone(), cipher.clone(), counters.clone());
        async move {
            let sealed = cipher.seal(&b);
            let n = sealed.len();
            let r = match scope {
                Scope::Swarm => sender.broadcast(sealed.into()).await,
                Scope::Neighbors => sender.broadcast_neighbors(sealed.into()).await,
            };
            if let Err(e) = r {
                eprintln!("[mesh] broadcast of {n} bytes failed: {e}");
            } else if let Some(c) = counters {
                c.sent.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
    })
}

/// The drain loop over any frame sender (the gossip one, or a test's).
fn spawn_drain_with<F, Fut>(out: Out, send: F) -> AbortOnDrop
where
    F: Fn(Scope, Vec<u8>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    AbortOnDrop(tokio::spawn(async move {
        loop {
            let Some((scope, frames)) = out.take() else {
                out.wake.notified().await;
                continue;
            };
            for b in frames {
                send(scope, b).await;
            }
        }
    }))
}

/// Optional reconnect backoff cap: a joiner re-dials its host (bootstrap) every
/// ≤16 s, so a host restart is healed quickly from the joiner side; a host with nobody
/// connected backs off to [`REJOIN_LONELY_HOST_MAX_MS`], since its joiners dial it.
fn rejoin_max_ms(has_bootstrap: bool) -> Option<u64> {
    (!has_bootstrap).then_some(REJOIN_LONELY_HOST_MAX_MS)
}

#[cfg(test)]
fn rejoin_policy(has_bootstrap: bool) -> riftpipe_core::network::reconnect::Rejoin {
    match rejoin_max_ms(has_bootstrap) {
        Some(max) => riftpipe_core::network::reconnect::Rejoin::with_max(max),
        None => riftpipe_core::network::reconnect::Rejoin::new(),
    }
}

async fn recv_watch(rx: &mut Option<&mut UnboundedReceiver<PathBuf>>) -> Option<PathBuf> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_wal_evict(rx: &mut Option<&mut UnboundedReceiver<String>>) -> Option<String> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_grant(
    rx: &mut Option<&mut UnboundedReceiver<GrantNotice>>,
) -> Option<GrantNotice> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_host_cmd(
    rx: &mut Option<&mut UnboundedReceiver<HostCommand>>,
) -> Option<HostCommand> {
    match rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn wait_shutdown_watch(rx: Option<tokio::sync::watch::Receiver<bool>>) {
    let Some(mut rx) = rx else {
        std::future::pending::<()>().await;
        return;
    };
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Drive an already-joined [`MeshConn`] (joiner OR host role) over `dir`.
pub async fn run(
    conn: MeshConn,
    dir: &Path,
    peer: &mut TreePeer,
    rx: &mut UnboundedReceiver<PathBuf>,
    poll: bool,
) -> Result<()> {
    run_inner(
        conn,
        dir,
        peer,
        Some(rx),
        poll,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    )
    .await
}

/// Drive an already-joined [`MeshConn`] over `dir` using [`RunOpts`] (outbound [`SyncMode`],
/// optional watcher/polling, optional Layer 1 sync-confirmation watch, optional telemetry watch,
/// and programmatic shutdown).
pub async fn run_with(
    conn: MeshConn,
    dir: &Path,
    peer: &mut TreePeer,
    mut opts: RunOpts,
) -> Result<()> {
    run_inner(
        conn,
        dir,
        peer,
        opts.watch_rx.as_mut(),
        opts.poll,
        Some(opts.mode),
        opts.shutdown,
        opts.confirm_tx,
        opts.telemetry_tx,
        opts.progress_tx,
        opts.wal_evict_rx.as_mut(),
        opts.server_hint,
        opts.fresh_invite,
        opts.allow_dev_urls,
        opts.wake_edit_secs,
        opts.wake_missing_secs,
        opts.state_dir,
        opts.shutdown_watch,
        opts.grant_rx.as_mut(),
        opts.host_cmd_rx.as_mut(),
        opts.path_filter,
        opts.large_file_threshold,
        opts.control,
        opts.skip_seed,
    )
    .await
}

fn safe_content_path(dir: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') || rel.contains('\0') {
        return None;
    }
    let mut out = dir.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(c) => out.push(c),
            _ => return None,
        }
    }
    Some(out)
}

fn build_board_auth_snapshot(
    board: BoardSecret,
    binding: BoardBinding,
    peer: &TreePeer,
    dir: &Path,
) -> BoardAuthSnapshot {
    let latest_slot = peer.epochs().and_then(|e| e.latest_known());
    let is_restricted = peer.mode() == AccessMode::Restricted || latest_slot.is_some();
    let readable_devices = peer
        .trust_log()
        .devices()
        .into_iter()
        .filter(|(_, role)| role.can_read())
        .map(|(id, _)| id)
        .collect();
    let active_epoch_gen = latest_slot.map(|(seq, _)| seq);
    let active_epoch_key = latest_slot
        .and_then(|(_, eid)| peer.epochs().and_then(|e| e.epoch_key(eid).copied()));
    let mut active_blobs = std::collections::HashMap::new();
    for (rel, (_ver, manifest)) in peer.active_blob_manifests() {
        if let Some(full) = safe_content_path(dir, rel) {
            active_blobs.insert(manifest.file_hash, (full, manifest.clone()));
        }
    }
    BoardAuthSnapshot {
        board_secret: board,
        board_binding: binding,
        cipher: board.mesh_cipher(),
        is_restricted,
        readable_devices,
        active_epoch_gen,
        active_epoch_key,
        active_blobs,
    }
}

fn build_blob_fetch_auth(
    board: BoardSecret,
    binding: BoardBinding,
    peer: &TreePeer,
) -> Option<BlobFetchAuth> {
    let latest_slot = peer.epochs().and_then(|e| e.latest_known());
    let is_restricted = peer.mode() == AccessMode::Restricted || latest_slot.is_some();
    if is_restricted {
        let device_key = peer.device_key().map(|k| DeviceKey::from_seed(&k.seed()))?;
        let (active_epoch_gen, active_epoch_id) = latest_slot?;
        let active_epoch_key = peer
            .epochs()
            .and_then(|e| e.epoch_key(active_epoch_id).copied())?;
        Some(BlobFetchAuth {
            board_secret: board,
            board_binding: binding,
            cipher: board.mesh_cipher(),
            is_restricted: true,
            device_key: Some(device_key),
            active_epoch_gen: Some(active_epoch_gen),
            active_epoch_key: Some(active_epoch_key),
        })
    } else {
        Some(BlobFetchAuth {
            board_secret: board,
            board_binding: binding,
            cipher: board.mesh_cipher(),
            is_restricted: false,
            device_key: None,
            active_epoch_gen: None,
            active_epoch_key: None,
        })
    }
}

const BLOB_RETRY_BASE_SECS: u64 = 1;
const BLOB_RETRY_MAX_SECS: u64 = 15;

/// Per-`BlobHash` exponential retry backoff (1s, 2s, 4s, 8s, capped at 15s) to prevent
/// tight-loop respawning when a blob fetch persistently fails.
#[derive(Debug, Default)]
struct BlobRetryBackoff {
    entries: HashMap<BlobHash, (u32, Instant)>,
}

impl BlobRetryBackoff {
    fn delay_for_attempt(attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(4);
        let secs = (BLOB_RETRY_BASE_SECS << shift).min(BLOB_RETRY_MAX_SECS);
        Duration::from_secs(secs)
    }

    fn record_failure(&mut self, hash: BlobHash, now: Instant) -> Duration {
        let attempts = self
            .entries
            .get(&hash)
            .map_or(1, |(prev, _)| prev.saturating_add(1));
        let delay = Self::delay_for_attempt(attempts);
        self.entries.insert(hash, (attempts, now + delay));
        delay
    }

    fn can_attempt(&self, hash: &BlobHash, now: Instant) -> bool {
        self.entries
            .get(hash)
            .is_none_or(|(_, next_retry_at)| now >= *next_retry_at)
    }

    fn clear_hash(&mut self, hash: &BlobHash) {
        self.entries.remove(hash);
    }

    fn clear_all(&mut self) {
        self.entries.clear();
    }
}

/// Commit a fully downloaded and BLAKE3-verified [`BlobStaging`] into `dir` ONLY if
/// `(rel, version, manifest.file_hash)` is still the active pending blob in `peer`.
///
/// If a newer manifest, small LWW write, or tombstone superseded the pending entry while
/// the background download was in flight, the staging files are discarded without touching
/// `dir.join(rel)`.
fn finalize_staged_blob(
    peer: &mut TreePeer,
    dir: &Path,
    rel: &str,
    version: u64,
    manifest: BlobManifest,
    staging: BlobStaging,
) -> bool {
    if !peer.is_blob_pending(rel, version, &manifest.file_hash) {
        staging.discard();
        return false;
    }
    let Some(target_path) = safe_content_path(dir, rel) else {
        staging.discard();
        return false;
    };
    if !crate::sync::tree::safe_drop_target_path(dir, rel) {
        staging.discard();
        if peer.is_drop_pending_blob(rel) {
            peer.discard_drop_pending_blob(rel);
        }
        return false;
    }
    if peer.is_drop_pending_blob(rel) && target_path.symlink_metadata().is_ok() {
        staging.discard();
        peer.discard_drop_pending_blob(rel);
        return false;
    }
    if let Err(e) = staging.commit_to(&target_path) {
        eprintln!("[mesh/blob] commit failed for {rel}: {e}");
        return false;
    }
    peer.complete_blob_materialization(dir, rel, version, manifest)
}

fn apply_blob_progress_event(
    progress: &mut ProgressTracker,
    in_flight_blobs: &HashSet<BlobHash>,
    peer: &TreePeer,
    ev: BlobProgressEvent,
) {
    // `blob_progress_rx` and `blob_done_rx` are separate channels in `tokio::select!`.
    // If `blob_done_rx` already completed/failed and removed `ev.file_hash` from
    // `in_flight_blobs`, ignore stale `Receiving` progress events so they cannot
    // re-populate `progress.in_flight` and hang `wait_converged()`.
    if ev.direction == riftpipe_core::sync::progress::TransferDirection::Receiving
        && !in_flight_blobs.contains(&ev.file_hash)
    {
        return;
    }
    let path = ev.path.unwrap_or_else(|| {
        peer.active_blob_manifests()
            .iter()
            .find(|(_, (_, m))| m.file_hash == ev.file_hash)
            .map(|(p, _)| p.clone())
            .unwrap_or_default()
    });
    progress.record_blob_progress(
        ev.peer_id,
        ev.file_hash,
        path,
        ev.direction,
        ev.total_bytes,
        ev.transferred_bytes,
        ev.chunks_done,
        ev.chunks_total,
        ev.finished,
    );
}

type BlobFetchDone = (
    String,
    u64,
    BlobManifest,
    std::result::Result<(BlobStaging, FetchSummary), BlobFetchError>,
);

#[allow(clippy::too_many_arguments)]
fn maybe_spawn_blob_fetches(
    peer: &mut TreePeer,
    endpoint: &Endpoint,
    board: BoardSecret,
    binding: BoardBinding,
    dir: &Path,
    state_dir: &Path,
    receiver: &GossipReceiver,
    blob_capable_peers: &HashSet<EndpointId>,
    in_flight_blobs: &mut HashSet<BlobHash>,
    retry_backoff: &mut BlobRetryBackoff,
    blob_done_tx: &tokio::sync::mpsc::UnboundedSender<BlobFetchDone>,
    counters: &Arc<BlobTransferCounters>,
    blob_progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<BlobProgressEvent>>,
) {
    for (_, _, manifest) in peer.drain_new_blob_requests() {
        retry_backoff.clear_hash(&manifest.file_hash);
    }
    if peer.pending_blob_count() == 0 || in_flight_blobs.len() >= MAX_CONCURRENT_BLOB_FETCHES {
        return;
    }
    let neighbors: Vec<EndpointId> = receiver.neighbors().collect();
    if neighbors.is_empty() && blob_capable_peers.is_empty() {
        return;
    }
    let mut candidates: Vec<EndpointId> = Vec::new();
    for pid in &neighbors {
        if blob_capable_peers.contains(pid) && !candidates.contains(pid) {
            candidates.push(*pid);
        }
    }
    for pid in blob_capable_peers {
        if !candidates.contains(pid) {
            candidates.push(*pid);
        }
    }
    for pid in &neighbors {
        if !candidates.contains(pid) {
            candidates.push(*pid);
        }
    }
    if candidates.is_empty() {
        return;
    }
    let Some(auth) = build_blob_fetch_auth(board, binding, peer) else {
        return;
    };
    let local_blobs: Vec<(PathBuf, BlobManifest)> = peer
        .active_blob_manifests()
        .iter()
        .filter_map(|(rel, (_ver, m))| safe_content_path(dir, rel).map(|p| (p, m.clone())))
        .collect();
    let pending: Vec<(String, u64, BlobManifest)> = peer
        .pending_blobs()
        .iter()
        .map(|(rel, (ver, m))| (rel.clone(), *ver, m.clone()))
        .collect();
    let now = Instant::now();
    for (rel, version, manifest) in pending {
        if in_flight_blobs.len() >= MAX_CONCURRENT_BLOB_FETCHES {
            break;
        }
        if in_flight_blobs.contains(&manifest.file_hash) {
            continue;
        }
        if !retry_backoff.can_attempt(&manifest.file_hash, now) {
            continue;
        }
        let Some(target_path) = safe_content_path(dir, &rel) else {
            continue;
        };
        in_flight_blobs.insert(manifest.file_hash);
        let endpoint = endpoint.clone();
        let candidates = candidates.clone();
        let auth = auth.clone_auth();
        let state_dir = state_dir.to_path_buf();
        let local_blobs = local_blobs.clone();
        let tx = blob_done_tx.clone();
        let counters = Arc::clone(counters);
        let blob_progress_tx = blob_progress_tx.cloned();
        tokio::spawn(async move {
            let res = crate::sync::blob_transport::fetch_blob_staged_with_progress(
                &endpoint,
                &candidates,
                &auth,
                &state_dir,
                Some(&target_path),
                &manifest,
                &local_blobs,
                Some(&counters),
                Some(&rel),
                blob_progress_tx.as_ref(),
            )
            .await;
            let _ = tx.send((rel, version, manifest, res));
        });
    }
}

fn publish_confirm(
    confirm_tx: &Option<tokio::sync::watch::Sender<SyncConfirmSnapshot>>,
    peer: &TreePeer,
) {
    if let Some(tx) = confirm_tx {
        let next = peer.confirm_snapshot();
        tx.send_if_modified(|cur| {
            if *cur != next {
                *cur = next;
                true
            } else {
                false
            }
        });
    }
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

async fn sample_conn_kind(
    telemetry_tx: &Option<tokio::sync::watch::Sender<SyncTelemetrySnapshot>>,
    endpoint: &Endpoint,
    neighbor_ids: &[EndpointId],
) -> riftpipe_core::sync::telemetry::ConnKind {
    if telemetry_tx.is_none() {
        return riftpipe_core::sync::telemetry::ConnKind::Unknown;
    }
    crate::monitor::metrics::mesh_connection_kind(endpoint, neighbor_ids).await
}

#[allow(clippy::too_many_arguments)]
fn publish_telemetry(
    telemetry_tx: &Option<tokio::sync::watch::Sender<SyncTelemetrySnapshot>>,
    kind: TelemetryKind,
    board_fp: &str,
    device_id: &str,
    conn_kind: riftpipe_core::sync::telemetry::ConnKind,
    session: &MeshSession,
    sync: &crate::sync::status::SyncTracker,
    peer: &TreePeer,
    out: &Out,
    net_counters: &Counters,
    clock_ms: u64,
) {
    let Some(tx) = telemetry_tx else { return };
    let status = sync.status();
    let health = sync_health(&SyncHealthInputs {
        board: board_fp,
        listed: true,
        peer_running: true,
        file: Some(status),
        run_alive: true,
        run_board: None,
        now: crate::sync::control::unix_now_secs(),
    })
    .state;
    let (out_queue, mesh) = {
        let q = out.q.lock().unwrap();
        (
            q.stats(),
            session.telemetry_counters_with(&q, Some(peer.syncer())).mesh_stats(),
        )
    };
    let snap = SyncTelemetrySnapshot {
        v: TELEMETRY_SCHEMA_VERSION,
        kind,
        ts_ms: unix_now_ms(),
        board_fp: board_fp.to_string(),
        device_id: device_id.to_string(),
        client: TelemetryClient::Native,
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        protocol_version: PROTOCOL_VERSION,
        sync: SyncStateSnapshot {
            health,
            link_state: status.state.clone(),
            write_block: status.blocked.clone(),
            peers: session.neighbors().len(),
            conn_kind,
        },
        out_queue,
        mesh,
        net: NetTelemetryStats {
            bytes_sent_total: net_counters.sent.load(std::sync::atomic::Ordering::Relaxed),
            bytes_recv_total: net_counters.recv.load(std::sync::atomic::Ordering::Relaxed),
        },
        confirm: confirm_lag_stats(&peer.confirm_snapshot(), clock_ms),
        wal: None,
    };
    let _ = tx.send(snap);
}

async fn refresh_peer_conn_kinds(
    progress_tx: &Option<tokio::sync::watch::Sender<SyncProgressSnapshot>>,
    progress: &mut ProgressTracker,
    endpoint: &Endpoint,
    neighbor_ids: &[EndpointId],
) {
    if progress_tx.is_none() {
        return;
    }
    for &eid in neighbor_ids {
        let kind = crate::monitor::metrics::connection_kind(endpoint, eid).await;
        progress.set_peer_conn_kind(*eid.as_bytes(), kind);
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_progress(
    progress_tx: &Option<tokio::sync::watch::Sender<SyncProgressSnapshot>>,
    progress: &ProgressTracker,
    peer: &TreePeer,
    out: &Out,
    net_counters: &Counters,
    blob_counters: &BlobTransferCounters,
    neighbors: &[[u8; 32]],
) {
    let Some(tx) = progress_tx else { return };
    let confirm = peer.confirm_snapshot();
    let net_sent = net_counters.sent.load(std::sync::atomic::Ordering::Relaxed);
    let net_recv = net_counters.recv.load(std::sync::atomic::Ordering::Relaxed);
    let blob_stats = blob_counters.snapshot();
    let next = progress.snapshot(
        &confirm,
        net_sent,
        net_recv,
        blob_stats.bytes_sent,
        blob_stats.bytes_recv,
        peer.pending_blob_count(),
        out.queued_bytes(),
        neighbors,
        unix_now_ms(),
    );
    tx.send_if_modified(|cur| {
        if snapshot_changed(cur, &next) {
            *cur = next;
            true
        } else {
            false
        }
    });
}

/// Enforce role-mandated [`SyncMode`] on a [`TreePeer`]:
/// - [`Role::Viewer`] -> [`SyncMode::sink`] (never publishes local mutations)
/// - [`Role::Drop`] -> [`SyncMode::source`] (publishes local drops, never applies inbound mutations)
///
/// Returns `true` if the peer's sync mode was changed.
pub(crate) fn apply_role_sync_mode(peer: &mut TreePeer) -> bool {
    match peer.my_role() {
        Some(riftpipe_core::security::identity::Role::Viewer) if !peer.sync_mode().is_sink() => {
            peer.set_sync_mode(SyncMode::sink());
            true
        }
        Some(riftpipe_core::security::identity::Role::Drop) if !peer.sync_mode().is_source() => {
            peer.set_sync_mode(SyncMode::source());
            true
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_inner(
    conn: MeshConn,
    dir: &Path,
    peer: &mut TreePeer,
    mut watch_rx: Option<&mut UnboundedReceiver<PathBuf>>,
    mut poll: bool,
    mode: Option<SyncMode>,
    shutdown_rx: Option<tokio::sync::oneshot::Receiver<()>>,
    confirm_tx: Option<tokio::sync::watch::Sender<SyncConfirmSnapshot>>,
    telemetry_tx: Option<tokio::sync::watch::Sender<SyncTelemetrySnapshot>>,
    progress_tx: Option<tokio::sync::watch::Sender<SyncProgressSnapshot>>,
    mut wal_evict_rx: Option<&mut UnboundedReceiver<String>>,
    server_hint: Option<riftpipe_core::security::ticket::ServerHint>,
    fresh_invite: bool,
    allow_dev_urls: Option<bool>,
    wake_edit_secs: Option<u64>,
    wake_missing_secs: Option<u64>,
    state_dir_opt: Option<PathBuf>,
    shutdown_watch: Option<tokio::sync::watch::Receiver<bool>>,
    mut grant_rx: Option<&mut UnboundedReceiver<GrantNotice>>,
    mut host_cmd_rx: Option<&mut UnboundedReceiver<HostCommand>>,
    path_filter: Option<riftpipe_core::sync::PathFilter>,
    large_file_threshold: Option<u64>,
    control_opt: Option<crate::sync::control::Control>,
    skip_seed: bool,
) -> Result<()> {
    // Keep the endpoint/router/gossip alive for the whole loop: a host must keep
    // its Router listening on iroh_gossip::ALPN to accept joiners (a bare `..` would
    // drop them here). Underscore-named bindings live to end of scope.
    let MeshConn {
        endpoint,
        owner,
        _gossip,
        sender,
        mut receiver,
        my_id,
        bootstrap,
        cipher,
        peers: book,
        board,
        binding,
        blackout,
        rendezvous,
        lookup,
        relay_only,
        allowed_relays,
        blob_router,
    } = conn;
    let cipher = Arc::new(cipher);
    let out = Out::new();
    let net_counters = Arc::new(Counters::default());
    let _drain = spawn_drain_with_counters(sender.clone(), cipher.clone(), out.clone(), Some(net_counters.clone()));
    if peer.layout().is_none() {
        if let Some(ref sd) = state_dir_opt {
            if sd != dir {
                peer.set_layout(crate::sync::layout::StateLayout::external(
                    crate::sync::layout::ContentTarget::Dir(dir.to_path_buf()),
                    sd.clone(),
                ));
            }
        }
    }
    let state_dir_buf = state_dir_opt
        .or_else(|| peer.layout().map(|l| l.state_dir().to_path_buf()))
        .unwrap_or_else(|| dir.to_path_buf());
    let state_dir: &Path = &state_dir_buf;
    if state_dir != dir {
        std::fs::create_dir_all(state_dir).map_err(anyerr)?;
    }
    // Open the control tailer BEFORE taking `.riftpipe-peer.lock` so any command
    // (e.g. `stop`) appended as soon as `control::peer_running(state_dir)` turns
    // true is never skipped by startup seeding.
    let mut control =
        control_opt.unwrap_or_else(|| crate::sync::control::Control::open(state_dir));
    peer.lock_mesh_tree(dir)?;
    peer.set_board(binding);
    if let Some(mode) = mode {
        peer.set_sync_mode(mode);
    }
    if let Some(filter) = path_filter {
        peer.set_path_filter(filter);
    }
    if let Some(threshold) = large_file_threshold {
        peer.set_large_file_threshold(threshold);
    }
    #[cfg(feature = "server")]
    let wake_allow_dev = allow_dev_urls
        .unwrap_or_else(crate::sync::wake_client::allow_dev_urls_from_env);
    #[cfg(feature = "server")]
    peer.set_allow_dev_urls(wake_allow_dev);
    #[cfg(not(feature = "server"))]
    let _ = (allow_dev_urls, wake_edit_secs, wake_missing_secs);
    peer.recover_auth(dir)?;
    apply_role_sync_mode(peer);
    let strict_sink = !peer.sync_mode().has_outbound();
    if strict_sink {
        // Strict sink / zero-outbound peer emits no outbound local mutations: ignore watcher
        // events, disable fallback rescan polling, and skip delete/periodic local scanning.
        watch_rx = None;
        poll = false;
    }
    let my_id_bytes = *my_id.as_bytes();
    let mut rescan = interval(Duration::from_secs(2));
    rescan.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut delete_tick = interval(crate::sync::tree::DELETE_CHECK);
    delete_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut rx_open = watch_rx.is_some();
    // Last-written `.riftpipe-auth.json` snapshot (unstamped), so we rewrite the
    // file only when it changed.
    let mut last_state = String::new();
    // `.riftpipe-sync.json`: neighbors, last peer, held edits. The tracker holds the peer lock for
    // the session and saves at once, before the slow `seed`, so a reader that sees the lock held
    // never reads the previous session's file. Rewritten only when a field changes, and once more
    // (state "stopped") when this loop ends, however it ends (Drop), before the lock goes.
    let mut sync = crate::sync::status::SyncTracker::start(
        state_dir,
        peer.mesh_status_lock()?,
        crate::sync::control::unix_now_secs(),
        book.seen().into_iter().max().unwrap_or(0),
        peer.write_block(),
    );
    sync.save();
    // The snapshot describes THIS session: remove it however the loop ends
    // (signal, gossip stream end, error), so `riftpipe requests|members|approve`
    // don't read a dead peer's state. A crash leaves it behind, but also drops the
    // peer lock, which is how the CLI tells the leftover from a live peer.
    let _state_guard = StateFileGuard(state_dir.to_path_buf()); // dropped before the tracker and its lock

    // Files that predate the session must be in the syncer BEFORE any
    // NeighborUp, or the full_state() catch-up broadcasts an empty tree
    // (the browser host primes OPFS the same way).
    if !skip_seed {
        peer.seed(dir);
    }
    publish_confirm(&confirm_tx, peer);
    // A restricted founder mints epoch 1 here. The announces stay in the book
    // and reach peers through the `NeighborUp` catch-up.
    let _ = peer.startup();
    // Persist the (restored or freshly minted) trust log + epochs before anything goes out.
    peer.save_auth(dir);
    // Prime the auth state snapshot — or, when this session has no identity
    // (not `--restricted`), clear a stale one an earlier restricted session on
    // this dir left behind (e.g. after a crash).
    if peer.auth_state_json().is_none() {
        crate::sync::control::remove_state(state_dir);
    } else {
        sync_state(peer, state_dir, &mut last_state);
    }
    // `startup` may have minted the key or restored this device's trust.
    sync.set_blocked(peer.write_block());
    sync.save();

    // Register this board's live auth + active-blob context on the `BLOB_ALPN` router.
    let board_blob_ctx = Arc::new(BoardBlobContext::new(build_board_auth_snapshot(
        board,
        binding,
        peer,
        dir,
    )));
    blob_router.register_board(binding.topic, Arc::clone(&board_blob_ctx));
    let mut progress = ProgressTracker::new();
    let (blob_progress_tx, mut blob_progress_rx) =
        tokio::sync::mpsc::unbounded_channel::<BlobProgressEvent>();
    let active_blob_progress_tx = progress_tx.as_ref().map(|_| blob_progress_tx.clone());
    board_blob_ctx.set_progress_tx(active_blob_progress_tx.clone());
    struct BlobBoardGuard {
        router: BlobRouter,
        topic: [u8; 32],
    }
    impl Drop for BlobBoardGuard {
        fn drop(&mut self) {
            self.router.unregister_board(&self.topic);
        }
    }
    let _blob_board_guard = BlobBoardGuard {
        router: blob_router.clone(),
        topic: binding.topic,
    };
    let mut blob_capable_peers: HashSet<EndpointId> = HashSet::new();
    let mut in_flight_blobs: HashSet<BlobHash> = HashSet::new();
    let mut blob_retry_backoff = BlobRetryBackoff::default();
    let (blob_done_tx, mut blob_done_rx) = tokio::sync::mpsc::unbounded_channel::<(
        String,
        u64,
        BlobManifest,
        std::result::Result<(BlobStaging, FetchSummary), BlobFetchError>,
    )>();

    // Sans-I/O gossip session state machine: owns Rejoin, PeerBook, AntiEntropy,
    // MeshAssembler, VersionMonitor, AuthCompleteAnswers, and routing/neighbor sets.
    let peer_max_age = peer_max_age_s();
    let t0 = std::time::Instant::now();
    let clock_ms = move || t0.elapsed().as_millis() as u64;
    let mut session = MeshSession::new(
        MeshSessionConfig {
            my_id: my_id_bytes,
            bootstrap: bootstrap.map(|b| *b.as_bytes()),
            seed: rand::random::<u64>(),
            now_ms: clock_ms(),
            online: true,
            rejoin_max_ms: rejoin_max_ms(bootstrap.is_some()),
        },
        book,
    );
    session.set_sync_mode(peer.sync_mode().clone());
    let (init_state, init_peers) = session.status();
    eprintln!("[mesh] status={} peers={init_peers}", init_state.as_str());
    let board_fp = data_encoding::HEXLOWER.encode(&binding.topic[..4]);
    let device_id_bytes = peer.device_id().unwrap_or(my_id_bytes);
    let device_id_hex = data_encoding::HEXLOWER.encode(&device_id_bytes[..8]);
    let init_neighbors: Vec<EndpointId> = receiver.neighbors().collect();
    let conn_kind = sample_conn_kind(&telemetry_tx, &endpoint, &init_neighbors).await;
    refresh_peer_conn_kinds(&progress_tx, &mut progress, &endpoint, &init_neighbors).await;
    let init_neighbor_bytes: Vec<[u8; 32]> = init_neighbors.iter().map(|n| *n.as_bytes()).collect();
    publish_progress(
        &progress_tx,
        &progress,
        peer,
        &out,
        &net_counters,
        blob_router.counters(),
        &init_neighbor_bytes,
    );
    publish_telemetry(
        &telemetry_tx,
        TelemetryKind::Periodic,
        &board_fp,
        &device_id_hex,
        conn_kind,
        &session,
        &sync,
        peer,
        &out,
        &net_counters,
        clock_ms(),
    );

    let mut rejoin_tick = interval(Duration::from_secs(1));
    rejoin_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ae_tick = interval(Duration::from_millis(AE_TICK_MS));
    ae_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut pace_tick = interval(Duration::from_millis(PACE_TICK_MS));
    pace_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // A quiet mesh may only ever see ONE presence from a pre-versioning peer —
    // this tick fires the grace-expiry path.
    let mut version_tick = interval(Duration::from_secs(5));
    version_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut progress_tick = interval(Duration::from_millis(250));
    progress_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    version_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);


    fn report_mismatch(p: &PeerVersion) {
        let hex: String = p.id.iter().map(|b| format!("{b:02x}")).collect();
        eprintln!(
            "[mesh] protocol-mismatch peer={hex} theirs={} ours={PROTOCOL_VERSION} — \
             sync with that peer may be incomplete",
            p.proto,
        );
    }

    // Live admin commands (`riftpipe revoke|grant|stop <dir>`), polled from the
    // control dotfile once a second (opened before taking `.riftpipe-peer.lock`).
    let mut pending_controls = VecDeque::new();
    let mut control_tick = interval(Duration::from_secs(1));
    control_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut active_delegation: Option<(riftpipe_core::security::identity::ClaimDelegation, std::time::Instant)> =
        if bootstrap.is_none() && peer.founder().is_none() {
            read_host(state_dir)
                .ok()
                .flatten()
                .and_then(|h| h.delegated)
                .map(|d| (d, std::time::Instant::now()))
        } else {
            None
        };

    // A keyless restricted peer re-announces its join request: an Admin who
    // comes online later, or who isn't a direct neighbor, still sees it.
    const REQUEST_REANNOUNCE: Duration = Duration::from_secs(15);
    let mut request_tick =
        tokio::time::interval_at(tokio::time::Instant::now() + REQUEST_REANNOUNCE, REQUEST_REANNOUNCE);
    request_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    // A clean stop on Ctrl-C / SIGTERM or programmatic shutdown, so the peer book is saved,
    // queued messages flush, and the state file guard runs.
    let shutdown = async {
        match shutdown_rx {
            Some(rx) => {
                tokio::select! {
                    _ = shutdown_signal() => {}
                    _ = rx => {}
                    _ = wait_shutdown_watch(shutdown_watch) => {}
                }
            }
            None => {
                tokio::select! {
                    _ = shutdown_signal() => {}
                    _ = wait_shutdown_watch(shutdown_watch) => {}
                }
            }
        }
    };
    tokio::pin!(shutdown);

    let mut wal_evict_open = wal_evict_rx.is_some();
    let mut grant_open = grant_rx.is_some();
    let mut host_cmd_open = host_cmd_rx.is_some();

    #[cfg(feature = "server")]
    enum WakeTaskResult {
        UpToDate { updated_ms: u64 },
        PendingNoChange,
        Woke {
            reason: riftpipe_core::network::wake::WakeReason,
            outcome: std::result::Result<
                riftpipe_core::network::wake::WakeOutcome,
                crate::sync::wake_client::WakeError,
            >,
        },
    }
    #[cfg(not(feature = "server"))]
    enum WakeTaskResult {}
    async fn recv_wake_result(
        rx: &mut Option<tokio::sync::oneshot::Receiver<WakeTaskResult>>,
    ) -> Option<WakeTaskResult> {
        match rx {
            Some(r) => match r.await {
                Ok(res) => {
                    *rx = None;
                    Some(res)
                }
                Err(_) => {
                    *rx = None;
                    None
                }
            },
            None => std::future::pending().await,
        }
    }
    #[cfg(feature = "server")]
    let (
        wake_http,
        mut wake_backoff,
        wake_edit_ms,
        wake_missing_ms,
        mut wake_invite_due,
        mut wake_edit_due_ms,
        mut wake_missing_due_ms,
        mut wake_rx,
        mut wake_tick,
    ) = {
        let edit_secs = wake_edit_secs.unwrap_or_else(|| {
            std::env::var("RIFTPIPE_WAKE_EDIT_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(10)
        });
        let missing_secs = wake_missing_secs.unwrap_or_else(|| {
            std::env::var("RIFTPIPE_WAKE_MISSING_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(5)
        });
        let edit_ms = edit_secs.saturating_mul(1_000);
        let missing_ms = missing_secs.saturating_mul(1_000);
        let invite_due = fresh_invite && server_hint.is_some();
        let initial_missing = if !invite_due && session.neighbors().is_empty() {
            Some(clock_ms().saturating_add(missing_ms))
        } else {
            None
        };
        let mut tick = interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        (
            crate::sync::wake_client::build_safe_http_client(wake_allow_dev),
            riftpipe_core::network::wake::WakeBackoff::new(),
            edit_ms,
            missing_ms,
            invite_due,
            None::<u64>,
            initial_missing,
            None::<tokio::sync::oneshot::Receiver<WakeTaskResult>>,
            tick,
        )
    };
    #[cfg(not(feature = "server"))]
    let (mut wake_rx, mut wake_tick) = {
        let _ = (&server_hint, fresh_invite, &board);
        (
            None::<tokio::sync::oneshot::Receiver<WakeTaskResult>>,
            interval(Duration::from_secs(3600)),
        )
    };
    loop {
        tokio::select! {
            _ = &mut shutdown => {
                eprintln!("[mesh] shutting down");
                let seen_now = crate::sync::control::unix_now_secs();
                let list: Vec<[u8; 32]> = receiver.neighbors().map(|n| *n.as_bytes()).collect();
                if session.touch_neighbors(&list, seen_now) {
                    save_peer_book(state_dir, session.book());
                }
                if !out.flush(SHUTDOWN_FLUSH).await {
                    eprintln!("[mesh] shutdown: queued messages not all sent within {SHUTDOWN_FLUSH:?}");
                }
                break;
            }
            // Local edits → broadcast (the watcher feeds paths into `watch_rx`).
            ev = recv_watch(&mut watch_rx), if rx_open => {
                let Some(first) = ev else {
                    // Watcher gone: fall back to the poll (except in strict sink mode).
                    rx_open = false;
                    if !strict_sink {
                        poll = true;
                    }
                    continue;
                };
                // Coalesce a burst of events into a de-duplicated batch.
                let mut batch = HashSet::new();
                batch.insert(first);
                if let Some(rx) = watch_rx.as_mut() {
                    while let Ok(p) = rx.try_recv() {
                        batch.insert(p);
                    }
                }
                let gen_before = peer.generation();
                for p in batch {
                    for msg in peer.watch_event(&p, dir) {
                        // A queued, unsent LWW update for this path is
                        // superseded by this one (`coalesce_key`).
                        let key = coalesce_key(&msg);
                        // Signed when this peer has an identity, else a plain Sync;
                        // sealed on a restricted board (`None` until we hold a key).
                        if let Some(mm) = peer.sign_local(msg) {
                            out.push(Scope::Swarm, key, &mm);
                        }
                    }
                }
                if peer.generation() != gen_before {
                    board_blob_ctx.update(build_board_auth_snapshot(board, binding, peer, dir));
                    publish_confirm(&confirm_tx, peer);
                    progress.record_file_sent();
                    let nb: Vec<[u8; 32]> = receiver.neighbors().map(|n| *n.as_bytes()).collect();
                    publish_progress(&progress_tx, &progress, peer, &out, &net_counters, blob_router.counters(), &nb);
                    #[cfg(feature = "server")]
                    {
                        wake_edit_due_ms = Some(clock_ms().saturating_add(wake_edit_ms));
                    }
                }
            }
            // Local-only `.wal` segment eviction (never emits a network Delete tombstone).
            ev = recv_wal_evict(&mut wal_evict_rx), if wal_evict_open => {
                let Some(first) = ev else {
                    wal_evict_open = false;
                    continue;
                };
                let mut batch = vec![first];
                if let Some(rx) = wal_evict_rx.as_mut() {
                    while let Ok(rel) = rx.try_recv() {
                        batch.push(rel);
                    }
                }
                let mut changed = false;
                for rel in batch {
                    match peer.evict_local_wal(dir, &rel) {
                        Ok(removed) => changed |= removed,
                        Err(e) => eprintln!("[mesh] local WAL eviction failed for {rel}: {e}"),
                    }
                }
                if changed {
                    publish_confirm(&confirm_tx, peer);
                }
            }
            // Fallback poll: rescan for files whose content drifted from `seen`.
            _ = rescan.tick(), if poll && !strict_sink => {
                let mut files = Vec::new();
                scan_files(dir, &mut files);
                let gen_before = peer.generation();
                for p in files {
                    for msg in peer.local_changes(&p, dir) {
                        let key = coalesce_key(&msg);
                        if let Some(mm) = peer.sign_local(msg) {
                            out.push(Scope::Swarm, key, &mm);
                        }
                    }
                }
                if peer.generation() != gen_before {
                    board_blob_ctx.update(build_board_auth_snapshot(board, binding, peer, dir));
                    publish_confirm(&confirm_tx, peer);
                    progress.record_file_sent();
                    let nb: Vec<[u8; 32]> = receiver.neighbors().map(|n| *n.as_bytes()).collect();
                    publish_progress(&progress_tx, &progress, peer, &out, &net_counters, blob_router.counters(), &nb);
                    #[cfg(feature = "server")]
                    {
                        wake_edit_due_ms = Some(clock_ms().saturating_add(wake_edit_ms));
                    }
                }
            }
            // Local deletes (a path missing on two consecutive checks), and with a watcher the
            // rare full rescan. Disabled in strict sink mode.
            _ = delete_tick.tick(), if !strict_sink => {
                let gen_before = peer.generation();
                let msgs = if poll { peer.detect_missing(dir) } else { peer.periodic(dir) };
                for msg in msgs {
                    let key = coalesce_key(&msg);
                    if let Some(mm) = peer.sign_local(msg) {
                        out.push(Scope::Swarm, key, &mm);
                    }
                }
                if peer.generation() != gen_before {
                    board_blob_ctx.update(build_board_auth_snapshot(board, binding, peer, dir));
                    publish_confirm(&confirm_tx, peer);
                    progress.record_file_sent();
                    let nb: Vec<[u8; 32]> = receiver.neighbors().map(|n| *n.as_bytes()).collect();
                    publish_progress(&progress_tx, &progress, peer, &out, &net_counters, blob_router.counters(), &nb);
                    #[cfg(feature = "server")]
                    {
                        wake_edit_due_ms = Some(clock_ms().saturating_add(wake_edit_ms));
                    }
                }
            }
            // Grace expiry for announcement-less (pre-versioning) peers.
            _ = version_tick.tick() => {
                for eff in session.handle(MeshInput::VersionTick { now_ms: clock_ms() }) {
                    if let MeshEffect::ProtocolMismatch(p) = eff {
                        report_mismatch(&p);
                    }
                }
            }
            // A keyless restricted peer re-announces so an Admin who comes online
            // later, or isn't a direct neighbor, still sees the request.
            _ = request_tick.tick() => {
                if let Some(r) = peer.read_request() {
                    out.swarm(&r);
                }
            }
            // Immediate live grant notification (e.g. from InviteHost approval).
            granted = recv_grant(&mut grant_rx), if grant_open => {
                let Some(first) = granted else {
                    grant_open = false;
                    continue;
                };
                if peer.auth_recovery_blocked() {
                    sync.set_blocked(peer.write_block());
                    sync.save();
                    continue;
                }
                let mut batch = vec![first];
                if let Some(rx) = grant_rx.as_mut() {
                    while let Ok(id) = rx.try_recv() {
                        batch.push(id);
                    }
                }
                for notice in batch {
                    let msgs = match (notice.role, notice.drop_prefix) {
                        (riftpipe_core::security::identity::Role::Drop, Some(prefix)) => {
                            peer.grant_drop(notice.device, prefix, dir)
                        }
                        (riftpipe_core::security::identity::Role::Drop, None) => {
                            eprintln!(
                                "[auth] grant_rx ignored Drop grant without prefix"
                            );
                            Vec::new()
                        }
                        (role, _) => peer.grant_with_role(notice.device, role, dir),
                    };
                    for m in msgs {
                        out.swarm(&m);
                    }
                }
                peer.save_auth(dir);
                board_blob_ctx.update(build_board_auth_snapshot(board, binding, peer, dir));
                sync_state(peer, state_dir, &mut last_state);
                sync.set_blocked(peer.write_block());
                sync.save();
            }
            // Live host-side admin commands (e.g. RestrictedHost::attach_server).
            cmd = recv_host_cmd(&mut host_cmd_rx), if host_cmd_open => {
                let Some(cmd) = cmd else {
                    host_cmd_open = false;
                    continue;
                };
                match cmd {
                    HostCommand::AttachServer { spec, enc_pub, reply } => {
                        if peer.auth_recovery_blocked() {
                            sync.set_blocked(peer.write_block());
                            sync.save();
                            let _ = reply.send(Err("auth recovery is blocked".to_string()));
                            continue;
                        }
                        match peer.add_server(spec, enc_pub, dir) {
                            Some(msgs) => {
                                for m in msgs {
                                    out.swarm(&m);
                                }
                                peer.save_auth(dir);
                                board_blob_ctx.update(build_board_auth_snapshot(board, binding, peer, dir));
                                sync_state(peer, state_dir, &mut last_state);
                                sync.set_blocked(peer.write_block());
                                sync.save();
                                let _ = reply.send(Ok(peer.trust_entries().to_vec()));
                            }
                            None => {
                                let _ = reply.send(Err(
                                    "failed to attach server to TrustLog (not an Admin or invalid server spec)".to_string(),
                                ));
                            }
                        }
                    }
                    HostCommand::RemoveServer { reply } => {
                        if peer.auth_recovery_blocked() {
                            sync.set_blocked(peer.write_block());
                            sync.save();
                            let _ = reply.send(Err("auth recovery is blocked".to_string()));
                            continue;
                        }
                        match peer.remove_server(dir) {
                            Some(msgs) => {
                                for m in msgs {
                                    out.swarm(&m);
                                }
                                peer.save_auth(dir);
                                board_blob_ctx.update(build_board_auth_snapshot(board, binding, peer, dir));
                                sync_state(peer, state_dir, &mut last_state);
                                sync.set_blocked(peer.write_block());
                                sync.save();
                                let _ = reply.send(Ok(()));
                            }
                            None => {
                                let _ = reply.send(Err(
                                    "failed to remove server from TrustLog (not an Admin or no server attached)".to_string(),
                                ));
                            }
                        }
                    }
                }
            }
            // Live admin commands from `riftpipe revoke|grant|approve <dir> <id>` and
            // `riftpipe access <dir> <mode>`.
            _ = control_tick.tick() => {
                for m in peer.retry_revokes(dir) {
                    out.swarm(&m);
                }
                if peer.auth_recovery_blocked() {
                    sync.set_blocked(peer.write_block());
                    sync.save();
                    continue;
                }
                pending_controls.extend(control.poll());
                let mut stop_requested = false;
                while !peer.auth_recovery_blocked() {
                    let Some(cmd) = pending_controls.pop_front() else { break };
                    let msgs = match cmd {
                        crate::sync::control::Command::Revoke(id) => peer.revoke_device(id, dir),
                        crate::sync::control::Command::Grant(id) => peer.grant_device(id, dir),
                        crate::sync::control::Command::Approve(id) => peer.approve_request(id, dir),
                        crate::sync::control::Command::Access(m) => peer.set_access(m, dir),
                        crate::sync::control::Command::DelegateClaim(d) => {
                            if bootstrap.is_none() && peer.founder().is_none() {
                                let msg = MeshMsg::ClaimDelegation(d.clone());
                                active_delegation = Some((d, std::time::Instant::now()));
                                vec![msg]
                            } else {
                                Vec::new()
                            }
                        }
                        crate::sync::control::Command::Claim { force } => {
                            if bootstrap.is_some() {
                                eprintln!("[auth] claim ignored: only the board host can claim");
                                Vec::new()
                            } else if active_delegation.is_some() && !force {
                                eprintln!("[auth] claim refused: active claim delegation exists (use --force to cancel)");
                                Vec::new()
                            } else {
                                let msgs = peer.claim_self(dir);
                                if !msgs.is_empty() {
                                    active_delegation = None;
                                    if let Err(e) = set_delegated(dir, None) {
                                        eprintln!("[auth] clearing delegation in {} failed: {e}", dir.display());
                                    }
                                }
                                msgs
                            }
                        }
                        crate::sync::control::Command::Resync => {
                            let effects = session.handle(MeshInput::ManualResync { now_ms: clock_ms() });
                            handle_sync_effects(effects, &mut session, peer, &out);
                            Vec::new()
                        }
                        crate::sync::control::Command::Stop => {
                            eprintln!("[mesh] stop requested via control file");
                            stop_requested = true;
                            Vec::new()
                        }
                    };
                    for m in &msgs {
                        out.swarm(m);
                    }
                    if stop_requested {
                        break;
                    }
                }
                // Retry a failed auth.state save (cheap no-op when nothing changed).
                peer.save_auth(dir);
                board_blob_ctx.update(build_board_auth_snapshot(board, binding, peer, dir));
                sync_state(peer, state_dir, &mut last_state);
                sync.set_blocked(peer.write_block());
                sync.save();
                if stop_requested {
                    break;
                }
            }
            // Total neighbor loss: re-dial the bootstrap + remembered peers with backoff.
            _ = rejoin_tick.tick() => {
                let now = clock_ms();
                for eff in session.handle(MeshInput::RejoinTick {
                    now_ms: now,
                    unix_now_secs: crate::sync::control::unix_now_secs(),
                    peer_max_age_secs: peer_max_age,
                }) {
                    match eff {
                        MeshEffect::PersistPeerBook => save_peer_book(state_dir, session.book()),
                        MeshEffect::Rejoin { targets, next_at_ms } => {
                            if let Some(r) = &rendezvous {
                                r.want_peers();
                            }
                            seed_lookup(&lookup, session.book(), my_id_bytes, relay_only, &allowed_relays);
                            let targets: Vec<EndpointId> = targets
                                .iter()
                                .filter_map(|b| EndpointId::from_bytes(b).ok())
                                .collect();
                            if !targets.is_empty() {
                                let next_s = next_at_ms.map_or(0, |t| t.saturating_sub(now) / 1000);
                                eprintln!("[mesh] no neighbors — re-joining {} peer(s); next try in {next_s}s", targets.len());
                                if let Err(e) = sender.join_peers(targets).await {
                                    eprintln!("[mesh] re-join failed: {e}");
                                }
                            }
                        }
                        _ => {}
                    }
                }
                maybe_spawn_blob_fetches(
                    peer,
                    &endpoint,
                    board,
                    binding,
                    dir,
                    state_dir,
                    &receiver,
                    &blob_capable_peers,
                    &mut in_flight_blobs,
                    &mut blob_retry_backoff,
                    &blob_done_tx,
                    blob_router.counters(),
                    active_blob_progress_tx.as_ref(),
                );
            }
            // Background `BLOB_ALPN` chunk progress events (serving & fetching).
            Some(first) = blob_progress_rx.recv(), if progress_tx.is_some() => {
                let mut batch = vec![first];
                while let Ok(ev) = blob_progress_rx.try_recv() {
                    batch.push(ev);
                }
                for ev in batch {
                    apply_blob_progress_event(&mut progress, &in_flight_blobs, peer, ev);
                }
                let nb: Vec<[u8; 32]> = receiver.neighbors().map(|n| *n.as_bytes()).collect();
                publish_progress(&progress_tx, &progress, peer, &out, &net_counters, blob_router.counters(), &nb);
            }
            // Periodic progress refresh (250ms while subscribed) for conn_kind + queue drain.
            _ = progress_tick.tick(), if progress_tx.is_some() => {
                let nb_ids: Vec<EndpointId> = receiver.neighbors().collect();
                refresh_peer_conn_kinds(&progress_tx, &mut progress, &endpoint, &nb_ids).await;
                let nb: Vec<[u8; 32]> = nb_ids.iter().map(|n| *n.as_bytes()).collect();
                publish_progress(&progress_tx, &progress, peer, &out, &net_counters, blob_router.counters(), &nb);
            }
            // Background `BLOB_ALPN` download completion: re-check liveness, commit, and advertise Hello.
            Some((rel, version, manifest, fetch_res)) = blob_done_rx.recv() => {
                // Drain any queued progress updates before clearing so bytes_received deltas
                // from the completed fetch are preserved without re-inserting into in_flight.
                while let Ok(ev) = blob_progress_rx.try_recv() {
                    apply_blob_progress_event(&mut progress, &in_flight_blobs, peer, ev);
                }
                in_flight_blobs.remove(&manifest.file_hash);
                progress.clear_in_flight_receive(&manifest.file_hash);
                match fetch_res {
                    Ok((staging, _summary)) => {
                        blob_retry_backoff.clear_hash(&manifest.file_hash);
                        if finalize_staged_blob(peer, dir, &rel, version, manifest, staging) {
                            board_blob_ctx.update(build_board_auth_snapshot(board, binding, peer, dir));
                            publish_confirm(&confirm_tx, peer);
                            progress.record_file_received();
                            if let Some(hello) = peer.sign_local(peer.hello()) {
                                session.record_hello_sent();
                                out.push(Scope::Swarm, None, &hello);
                            }
                        }
                    }
                    Err(e) => {
                        let delay = blob_retry_backoff
                            .record_failure(manifest.file_hash, Instant::now());
                        eprintln!(
                            "[mesh/blob] fetch failed for {rel}: {e} (retry in {}s)",
                            delay.as_secs()
                        );
                    }
                }
                let nb: Vec<[u8; 32]> = receiver.neighbors().map(|n| *n.as_bytes()).collect();
                publish_progress(&progress_tx, &progress, peer, &out, &net_counters, blob_router.counters(), &nb);
                maybe_spawn_blob_fetches(
                    peer,
                    &endpoint,
                    board,
                    binding,
                    dir,
                    state_dir,
                    &receiver,
                    &blob_capable_peers,
                    &mut in_flight_blobs,
                    &mut blob_retry_backoff,
                    &blob_done_tx,
                    blob_router.counters(),
                    active_blob_progress_tx.as_ref(),
                );
            }
            // Board-server wake completion: update backoff and persisted `last_server_sync_ms`.
            res = recv_wake_result(&mut wake_rx), if cfg!(feature = "server") && wake_rx.is_some() => {
                #[cfg(not(feature = "server"))]
                let _ = res;
                #[cfg(feature = "server")]
                if let Some(res) = res {
                    let now_ms = clock_ms();
                    let wall_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let mut rearm = |reason: riftpipe_core::network::wake::WakeReason| {
                        let mut triggers = riftpipe_core::network::wake::WakeTriggers {
                            invite_due: wake_invite_due,
                            edit_due_ms: wake_edit_due_ms,
                            missing_due_ms: wake_missing_due_ms,
                        };
                        triggers.rearm(reason, now_ms);
                        wake_invite_due = triggers.invite_due;
                        wake_edit_due_ms = triggers.edit_due_ms;
                        wake_missing_due_ms = triggers.missing_due_ms;
                    };
                    match res {
                        WakeTaskResult::UpToDate { updated_ms } => {
                            wake_backoff.record_success(now_ms);
                            sync.set_last_server_sync_ms(updated_ms);
                            sync.save();
                        }
                        WakeTaskResult::PendingNoChange => {
                            wake_backoff.record_success(now_ms);
                        }
                        WakeTaskResult::Woke { reason, outcome: Ok(outcome) } => {
                            match outcome {
                                riftpipe_core::network::wake::WakeOutcome::Settled { .. } => {
                                    wake_backoff.record_success(now_ms);
                                    sync.set_last_server_sync_ms(wall_ms);
                                    sync.save();
                                }
                                riftpipe_core::network::wake::WakeOutcome::Timeout { saved, .. } => {
                                    if saved {
                                        wake_backoff.record_success(now_ms);
                                        sync.set_last_server_sync_ms(wall_ms);
                                        sync.save();
                                    } else {
                                        wake_backoff.record_backoff(now_ms, None);
                                        rearm(reason);
                                    }
                                }
                                riftpipe_core::network::wake::WakeOutcome::NoPeer { saved } => {
                                    wake_backoff.record_success(now_ms);
                                    if saved {
                                        sync.set_last_server_sync_ms(wall_ms);
                                        sync.save();
                                    }
                                }
                            }
                        }
                        WakeTaskResult::Woke { reason, outcome: Err(err) } => {
                            let retry_after = match &err {
                                crate::sync::wake_client::WakeError::RateLimited { retry_after_secs }
                                | crate::sync::wake_client::WakeError::ServerError { retry_after_secs, .. } => {
                                    *retry_after_secs
                                }
                                _ => None,
                            };
                            wake_backoff.record_backoff(now_ms, retry_after);
                            rearm(reason);
                            eprintln!("[wake] wake failed: {err}");
                        }
                    }
                }
            }
            // Board-server wake triggers: head check first, then POST /wake if needed.
            _ = wake_tick.tick(), if cfg!(feature = "server") && wake_rx.is_none() => {
                #[cfg(feature = "server")]
                {
                    let now_ms = clock_ms();
                    let reason = if wake_invite_due {
                        Some(riftpipe_core::network::wake::WakeReason::Invite)
                    } else if wake_edit_due_ms.is_some_and(|due| now_ms >= due) {
                        Some(riftpipe_core::network::wake::WakeReason::Edit)
                    } else if wake_missing_due_ms.is_some_and(|due| now_ms >= due) && session.neighbors().is_empty() {
                        Some(riftpipe_core::network::wake::WakeReason::Catchup)
                    } else {
                        None
                    };
                    if let Some(reason) = reason {
                        let active = riftpipe_core::network::wake::resolve_active_server(
                            peer.trust_log().founder().is_some(),
                            peer.trust_log(),
                            server_hint.as_ref(),
                            wake_allow_dev,
                        );
                        if let Some(active) = active {
                            if wake_backoff.can_wake(now_ms) {
                                wake_invite_due = false;
                                wake_edit_due_ms = None;
                                wake_missing_due_ms = None;
                                let snapshot = riftpipe_core::sync::head::HeadCheckSnapshot::capture(
                                    board,
                                    peer.mode(),
                                    peer.trust_log(),
                                    peer.epochs(),
                                    &peer.syncer().head_state_input(),
                                    peer.is_pending_member(),
                                );
                                let device_key = peer
                                    .device_key()
                                    .filter(|k| {
                                        riftpipe_core::network::wake::should_use_device_wake_auth(
                                            &active,
                                            peer.trust_log(),
                                            &k.id(),
                                        )
                                    })
                                    .map(|k| riftpipe_core::security::identity::DeviceKey::from_seed(&k.seed()));
                                let client = wake_http.clone();
                                let ep = endpoint.clone();
                                let (tx, rx) = tokio::sync::oneshot::channel();
                                wake_rx = Some(rx);
                                tokio::spawn(async move {
                                    let hc = crate::sync::wake_client::check_head_snapshot(
                                        &client,
                                        &active,
                                        &snapshot,
                                        wake_allow_dev,
                                    )
                                    .await;
                                    let result = match hc {
                                        riftpipe_core::sync::head::HeadCheck::UpToDate { updated_ms } => {
                                            WakeTaskResult::UpToDate { updated_ms }
                                        }
                                        riftpipe_core::sync::head::HeadCheck::PendingNoChange => {
                                            WakeTaskResult::PendingNoChange
                                        }
                                        riftpipe_core::sync::head::HeadCheck::NeedsWake
                                        | riftpipe_core::sync::head::HeadCheck::Unavailable => {
                                            let _ = tokio::time::timeout(
                                                Duration::from_secs(2),
                                                ep.online(),
                                            )
                                            .await;
                                            let peer_addr = crate::net::transport::local_addr(&ep).await;
                                            let w = crate::sync::wake_client::send_wake(
                                                &client,
                                                &active,
                                                &board,
                                                device_key.as_ref(),
                                                &peer_addr,
                                                reason,
                                                wake_allow_dev,
                                            )
                                            .await;
                                            WakeTaskResult::Woke { reason, outcome: w }
                                        }
                                    };
                                    let _ = tx.send(result);
                                });
                            }
                        } else {
                            // No active server configured; clear due triggers.
                            wake_invite_due = false;
                            wake_edit_due_ms = None;
                            wake_missing_due_ms = None;
                        }
                    }
                }
            }
            // Paced bulk drain: emit bounded bulk chunks when the outbound queue has headroom.
            _ = pace_tick.tick(), if session.has_pending_bulk() => {
                let effects = session.handle(MeshInput::PaceTick {
                    out_queued_bytes: out.queued_bytes(),
                });
                handle_sync_effects(effects, &mut session, peer, &out);
            }
            // Anti-entropy: note losses, then maybe send our Hello digest or StateDigest.
            _ = ae_tick.tick() => {
                let shed = out.q.lock().unwrap().shed();
                let neighbors: Vec<[u8; 32]> = receiver.neighbors().map(|n| *n.as_bytes()).collect();
                let effects = session.handle(MeshInput::AeTick {
                    now_ms: clock_ms(),
                    generation: peer.generation(),
                    neighbors,
                    external_shed: Some(shed),
                });
                let anomaly = effects.iter().any(|e| {
                    matches!(
                        e,
                        MeshEffect::LogAssemblerEvicted { .. }
                            | MeshEffect::LogOutboundShed { .. }
                            | MeshEffect::SendResyncRequest
                            | MeshEffect::TriggerPacedFullResend
                    )
                });
                handle_sync_effects(effects, &mut session, peer, &out);
                let ae_neighbors: Vec<EndpointId> = receiver.neighbors().collect();
                let conn_kind = sample_conn_kind(&telemetry_tx, &endpoint, &ae_neighbors).await;
                publish_telemetry(
                    &telemetry_tx,
                    if anomaly { TelemetryKind::Anomaly } else { TelemetryKind::Periodic },
                    &board_fp,
                    &device_id_hex,
                    conn_kind,
                    &session,
                    &sync,
                    peer,
                    &out,
                    &net_counters,
                    clock_ms(),
                );
            }
            // Mesh events: remote edits → disk, membership → catch-up + presence.
            ev = receiver.next() => {
                let ev = match ev {
                    None | Some(Err(_)) => {
                        eprintln!("[mesh] gossip stream ended");
                        break;
                    }
                    Some(Ok(ev)) => ev,
                };
                match ev {
                    Event::Received(m) => {
                        if blackout.load(std::sync::atomic::Ordering::Relaxed) {
                            continue;
                        }
                        let from = *m.delivered_from.as_bytes();
                        progress.record_peer_bytes_received(from, m.content.len() as u64);
                        net_counters
                            .recv
                            .fetch_add(m.content.len() as u64, std::sync::atomic::Ordering::Relaxed);
                        let Some(plain) = cipher.open(&m.content) else { continue };
                        let can_answer = bootstrap.is_none()
                            && !peer.auth_recovery_blocked()
                            && peer.is_auth_caught_up();
                        let effects = session.handle(MeshInput::Frame {
                            from,
                            direct: m.scope.is_direct(),
                            plain,
                            now_ms: clock_ms(),
                            unix_now_secs: crate::sync::control::unix_now_secs(),
                            can_answer_auth_complete: can_answer,
                        });
                        for eff in effects {
                            match eff {
                                MeshEffect::ProtocolMismatch(p) => report_mismatch(&p),
                                MeshEffect::PersistPeerBook => save_peer_book(state_dir, session.book()),
                                MeshEffect::AnswerAuthComplete { .. } => {
                                    for (scope, key, msg) in auth_complete_answer(peer, my_id_bytes, bootstrap.is_none()) {
                                        if is_catchup_hello(&msg) {
                                            session.record_hello_sent();
                                        }
                                        out.push(scope, key, &msg);
                                    }
                                }
                                MeshEffect::DeliverMessage { from, direct, msg, .. } => {
                                    if let MeshMsg::Capabilities {
                                        id,
                                        large_file_transport,
                                        ..
                                    } = msg
                                    {
                                        if large_file_transport >= 1 {
                                            if let Ok(eid) = EndpointId::from_bytes(&id) {
                                                blob_capable_peers.insert(eid);
                                            }
                                            blob_retry_backoff.clear_all();
                                            maybe_spawn_blob_fetches(
                                                peer,
                                                &endpoint,
                                                board,
                                                binding,
                                                dir,
                                                state_dir,
                                                &receiver,
                                                &blob_capable_peers,
                                                &mut in_flight_blobs,
                                                &mut blob_retry_backoff,
                                                &blob_done_tx,
                                                blob_router.counters(),
                                                active_blob_progress_tx.as_ref(),
                                            );
                                        }
                                        continue;
                                    }
                                    let auth_msg = matches!(
                                        msg,
                                        MeshMsg::Trust(_)
                                            | MeshMsg::Request(_)
                                            | MeshMsg::Epoch(_)
                                            | MeshMsg::InboxOverflow { .. }
                                    );
                                    let gen_before = peer.generation();
                                    let mut ob = peer.authorize_and_apply_paced(msg, dir);
                                    if auth_msg {
                                        sync_state(peer, state_dir, &mut last_state);
                                        sync.set_blocked(peer.write_block());
                                        sync.save();
                                        if apply_role_sync_mode(peer) {
                                            session.set_sync_mode(peer.sync_mode().clone());
                                        }
                                    }
                                    if peer.founder().is_some() {
                                        active_delegation = None;
                                    }
                                    let mut confirm_dirty = peer.generation() != gen_before;
                                    let now = clock_ms();
                                    if let Some(hello_msg) = &ob.hello_msg {
                                        let observed = if direct {
                                            peer.observe_direct_hello(from, hello_msg, now)
                                        } else if let Some(author) = ob.author {
                                            peer.observe_direct_hello(author, hello_msg, now)
                                        } else {
                                            peer.observe_relayed_hello(hello_msg, now)
                                        };
                                        if observed {
                                            confirm_dirty = true;
                                        }
                                    }
                                    if let (Some(author), Some(scoped)) = (ob.author, ob.hello_scoped) {
                                        let _ = session.handle(MeshInput::PeerScopeObserved {
                                            peer: author,
                                            scoped,
                                            now_ms: now,
                                        });
                                    }
                                    if let Some(cmp) = ob.hello {
                                        if direct {
                                            #[cfg(feature = "server")]
                                            if !cmp.we_ahead {
                                                wake_edit_due_ms = None;
                                            }
                                            let _ = session.handle(MeshInput::HelloObserved {
                                                from,
                                                cmp,
                                                now_ms: now,
                                            });
                                        } else {
                                            let _ = session.handle(MeshInput::RelayedHelloObserved {
                                                cmp,
                                                now_ms: now,
                                            });
                                        }
                                    }
                                    if confirm_dirty {
                                        if peer.generation() != gen_before && !auth_msg {
                                            progress.record_file_received();
                                        }
                                        publish_confirm(&confirm_tx, peer);
                                        let nb: Vec<[u8; 32]> =
                                            receiver.neighbors().map(|n| *n.as_bytes()).collect();
                                        publish_progress(
                                            &progress_tx,
                                            &progress,
                                            peer,
                                            &out,
                                            &net_counters,
                                            blob_router.counters(),
                                            &nb,
                                        );
                                    }
                                    let bulk = std::mem::take(&mut ob.bulk);
                                    if !bulk.is_empty() {
                                        session.enqueue_bulk(Scope::Swarm, bulk);
                                    }
                                    if let Some(remote_digest) = ob.state_digest {
                                        let local_digest = peer.syncer().sync_digest();
                                        let digest_peer = ob.author.unwrap_or(from);
                                        let resync_effects = session.handle(MeshInput::PeerStateDigest {
                                            from: digest_peer,
                                            remote_digest,
                                            local_digest,
                                            now_ms: now,
                                        });
                                        handle_sync_effects(resync_effects, &mut session, peer, &out);
                                    }
                                    if ob.resync_request {
                                        let resync_effects = session.handle(MeshInput::PeerResyncRequest {
                                            from,
                                            now_ms: now,
                                        });
                                        handle_sync_effects(resync_effects, &mut session, peer, &out);
                                    }
                                    for (key, r) in ob.keyed_swarm() {
                                        out.push(Scope::Swarm, key, &r);
                                    }
                                    if auth_msg || peer.generation() != gen_before {
                                        board_blob_ctx.update(build_board_auth_snapshot(
                                            board, binding, peer, dir,
                                        ));
                                    }
                                    if auth_msg {
                                        blob_retry_backoff.clear_all();
                                    }
                                    if peer.pending_blob_count() > 0 {
                                        maybe_spawn_blob_fetches(
                                            peer,
                                            &endpoint,
                                            board,
                                            binding,
                                            dir,
                                            state_dir,
                                            &receiver,
                                            &blob_capable_peers,
                                            &mut in_flight_blobs,
                                            &mut blob_retry_backoff,
                                            &blob_done_tx,
                                            blob_router.counters(),
                                            active_blob_progress_tx.as_ref(),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Event::NeighborUp(id) => {
                        eprintln!("[mesh] neighbor up: {id}");
                        let list: Vec<[u8; 32]> =
                            receiver.neighbors().map(|n| *n.as_bytes()).collect();
                        let mut book_dirty = false;
                        for eff in session.handle(MeshInput::NeighborUp {
                            peer: *id.as_bytes(),
                            neighbors: list,
                            now_ms: clock_ms(),
                            unix_now_secs: crate::sync::control::unix_now_secs(),
                        }) {
                            match eff {
                                MeshEffect::PublishNeighborCatchup { .. } => {
                                    for (scope, key, m) in neighbor_up_catchup(peer, my_id_bytes, bootstrap.is_none()) {
                                        if is_catchup_hello(&m) {
                                            session.record_hello_sent();
                                        }
                                        out.push(scope, key, &m);
                                    }
                                    out.push(
                                        Scope::Neighbors,
                                        None,
                                        &MeshMsg::Capabilities {
                                            id: my_id_bytes,
                                            large_file_transport: LARGE_FILE_TRANSPORT_VERSION,
                                        },
                                    );
                                    if peer.founder().is_some() {
                                        active_delegation = None;
                                    } else if bootstrap.is_none() {
                                        if let Some((d, since)) = &active_delegation {
                                            if since.elapsed() < Duration::from_secs(86_400) {
                                                out.push(Scope::Swarm, None, &MeshMsg::ClaimDelegation(d.clone()));
                                            }
                                        }
                                    }
                                }
                                MeshEffect::Send { scope, key, msg } => out.push(scope, key, &msg),
                                MeshEffect::PersistPeerBook => book_dirty = true,
                                MeshEffect::LinkStatusChanged { state, peers } => {
                                    eprintln!("[mesh] status={} peers={peers}", state.as_str());
                                }
                                _ => {}
                            }
                        }
                        if note_addr(&endpoint, session.book_mut(), id).await || book_dirty {
                            save_peer_book(state_dir, session.book());
                        }
                        sync.on_neighbors(session.neighbors().len(), crate::sync::control::unix_now_secs());
                        #[cfg(feature = "server")]
                        {
                            wake_missing_due_ms = None;
                        }
                        sync.save();
                        let up_neighbors: Vec<EndpointId> = receiver.neighbors().collect();
                        refresh_peer_conn_kinds(&progress_tx, &mut progress, &endpoint, &up_neighbors).await;
                        let up_nb: Vec<[u8; 32]> = up_neighbors.iter().map(|n| *n.as_bytes()).collect();
                        publish_progress(&progress_tx, &progress, peer, &out, &net_counters, blob_router.counters(), &up_nb);
                        let conn_kind = sample_conn_kind(&telemetry_tx, &endpoint, &up_neighbors).await;
                        publish_telemetry(
                            &telemetry_tx,
                            TelemetryKind::Anomaly,
                            &board_fp,
                            &device_id_hex,
                            conn_kind,
                            &session,
                            &sync,
                            peer,
                            &out,
                            &net_counters,
                            clock_ms(),
                        );
                    }
                    Event::NeighborDown(id) => {
                        eprintln!("[mesh] neighbor down: {id}");
                        let list: Vec<[u8; 32]> =
                            receiver.neighbors().map(|n| *n.as_bytes()).collect();
                        let mut book_dirty = false;
                        for eff in session.handle(MeshInput::NeighborDown {
                            peer: *id.as_bytes(),
                            neighbors: list,
                            now_ms: clock_ms(),
                            unix_now_secs: crate::sync::control::unix_now_secs(),
                        }) {
                            match eff {
                                MeshEffect::Send { scope, key, msg } => out.push(scope, key, &msg),
                                MeshEffect::PersistPeerBook => book_dirty = true,
                                MeshEffect::LinkStatusChanged { state, peers } => {
                                    eprintln!("[mesh] status={} peers={peers}", state.as_str());
                                }
                                _ => {}
                            }
                        }
                        if note_addr(&endpoint, session.book_mut(), id).await || book_dirty {
                            save_peer_book(state_dir, session.book());
                        }
                        sync.on_neighbors(session.neighbors().len(), crate::sync::control::unix_now_secs());
                        sync.save();
                        #[cfg(feature = "server")]
                        if session.neighbors().is_empty() && wake_missing_due_ms.is_none() {
                            wake_missing_due_ms = Some(clock_ms().saturating_add(wake_missing_ms));
                        }
                        let down_neighbors: Vec<EndpointId> = receiver.neighbors().collect();
                        refresh_peer_conn_kinds(&progress_tx, &mut progress, &endpoint, &down_neighbors).await;
                        let down_nb: Vec<[u8; 32]> = down_neighbors.iter().map(|n| *n.as_bytes()).collect();
                        publish_progress(&progress_tx, &progress, peer, &out, &net_counters, blob_router.counters(), &down_nb);
                        let conn_kind = sample_conn_kind(&telemetry_tx, &endpoint, &down_neighbors).await;
                        publish_telemetry(
                            &telemetry_tx,
                            TelemetryKind::Anomaly,
                            &board_fp,
                            &device_id_hex,
                            conn_kind,
                            &session,
                            &sync,
                            peer,
                            &out,
                            &net_counters,
                            clock_ms(),
                        );
                    }
                    Event::Lagged => {
                        for eff in session.handle(MeshInput::Lagged { now_ms: clock_ms() }) {
                            if matches!(eff, MeshEffect::LogLagged) {
                                eprintln!("[mesh] receiver lagged — gossip dropped messages; anti-entropy will repair");
                            }
                        }
                        let lag_neighbors: Vec<EndpointId> = receiver.neighbors().collect();
                        let conn_kind = sample_conn_kind(&telemetry_tx, &endpoint, &lag_neighbors).await;
                        publish_telemetry(
                            &telemetry_tx,
                            TelemetryKind::Anomaly,
                            &board_fp,
                            &device_id_hex,
                            conn_kind,
                            &session,
                            &sync,
                            peer,
                            &out,
                            &net_counters,
                            clock_ms(),
                        );
                    }
                    // `Event` is non_exhaustive; a future variant carries nothing we act on.
                    _ => {}
                }
            }
        }
    }

    // Drop topic handles first so this topic unsubscribes from Gossip cleanly.
    drop(_drain);
    drop(rendezvous);
    drop(receiver);
    drop(sender);
    drop(_gossip);
    if let EndpointOwner::Owned(router) = owner {
        let _ = router.shutdown().await;
        endpoint.close().await;
    }
    Ok(())
}

/// What we send when a neighbor comes up, in send order (delegates to
/// [`core_session::neighbor_up_catchup_in_mode`]).
pub(crate) fn neighbor_up_catchup(peer: &TreePeer, my_id: [u8; 32], hosts: bool) -> Vec<(Scope, Option<String>, MeshMsg)> {
    core_session::neighbor_up_catchup_in_mode(
        peer.auth_session(),
        peer.syncer(),
        my_id,
        false,
        hosts && peer.is_auth_caught_up(),
        peer.auth_recovery_blocked(),
        true,
        |path| peer.blocks_path(path),
        peer.sync_mode(),
    )
}

/// The trust log and epoch announces (swarm on a claimed board), then, when this session
/// `hosts` the board and its auth log went out, `AuthComplete` (swarm).
#[cfg(any(test, feature = "server"))]
pub(crate) fn auth_catchup(peer: &TreePeer, my_id: [u8; 32], hosts: bool) -> Vec<(Scope, Option<String>, MeshMsg)> {
    core_session::auth_catchup(
        peer.auth_session(),
        my_id,
        false,
        hosts && peer.is_auth_caught_up(),
        peer.auth_recovery_blocked(),
    )
}

/// Our answer to a neighbor's `MeshMsg::AuthCompleteRequest`: the auth catch-up with
/// `AuthComplete`, then a `Hello` (swarm), in `neighbor_up_catchup`'s order.
pub(crate) fn auth_complete_answer(peer: &TreePeer, my_id: [u8; 32], hosts: bool) -> Vec<(Scope, Option<String>, MeshMsg)> {
    core_session::auth_complete_answer_in_mode(
        peer.auth_session(),
        peer.syncer(),
        my_id,
        false,
        hosts && peer.is_auth_caught_up(),
        peer.auth_recovery_blocked(),
        |path| peer.blocks_path(path),
        peer.sync_mode(),
    )
}

/// Returns true if a message emitted by [`neighbor_up_catchup`] or [`auth_complete_answer`]
/// is an outbound `Hello` / `ScopedHello` (plain `Sync`, `SignedSync`, or `Sealed`).
/// Auth catch-up messages (`Version`, `Trust`, `Epoch`, `Request`, `ReadRequest`, `AuthComplete`)
/// are never wrapped in `SignedSync` or `Sealed`.
pub(crate) fn is_catchup_hello(msg: &MeshMsg) -> bool {
    matches!(
        msg,
        MeshMsg::Sync(
            riftpipe_core::sync::SyncMsg::Hello { .. }
                | riftpipe_core::sync::SyncMsg::ScopedHello { .. }
        ) | MeshMsg::SignedSync(_)
            | MeshMsg::Sealed(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::sync::SyncMsg;
    use iroh::address_lookup::AddressLookup;

    /// `.riftpipe-auth.json` is written once, then only when the snapshot changes: an idle peer
    /// (the mesh loop calls this on every tick and message) never rewrites it.
    #[test]
    fn sync_state_writes_only_on_change() {
        let d = dir("sync-state");
        let state = d.join(crate::sync::control::STATE_FILE);
        let mut last = String::new();
        assert!(!sync_state(&TreePeer::new(), &d, &mut last), "no identity: no file");
        assert!(!state.exists());

        let mut peer = TreePeer::new();
        peer.set_identity(riftpipe_core::security::identity::DeviceKey::from_seed(&[5; 32]), true);
        assert!(sync_state(&peer, &d, &mut last), "first snapshot");
        let first = std::fs::read_to_string(&state).unwrap();
        for _ in 0..100 {
            assert!(!sync_state(&peer, &d, &mut last), "unchanged: no write");
        }
        assert_eq!(std::fs::read_to_string(&state).unwrap(), first);

        peer.set_request_name("Bob");
        assert!(sync_state(&peer, &d, &mut last), "a real change writes once");
        assert!(!sync_state(&peer, &d, &mut last));
        let after: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        assert_eq!(after["myRequest"]["name"], "Bob");
        assert_eq!(after["pid"], std::process::id());
        std::fs::remove_dir_all(&d).ok();
    }

    /// The loggable board name is 8 hex chars of the topic and shares nothing with the
    /// ticket's secret hex.
    #[test]
    fn board_fingerprint_is_the_topic_prefix_not_the_secret() {
        let secret = [0xabu8; 32];
        let board = BoardSecret::Legacy(secret);
        let fp = board_fingerprint(&board);
        assert_eq!(fp.len(), 8);
        assert_eq!(fp, hex32(&board.topic())[..8]);
        assert!(!hex32(&secret).contains(&fp));
    }

    /// The NeighborUp `Hello` goes swarm-wide (a neighbors-only one is lost on an
    /// edge both ends hold lazy) and sends zero blind full-state content (Hello-first diffing).
    #[test]
    fn neighbor_up_hello_goes_swarm_wide() {
        let d = dir("neighbor-up");
        std::fs::write(d.join("a.txt"), "alpha\n").unwrap();
        let mut peer = TreePeer::new();
        peer.seed(&d);
        let batch = neighbor_up_catchup(&peer, [7; 32], false);
        let hellos: Vec<Scope> = batch
            .iter()
            .filter(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. })))
            .map(|(s, _, _)| *s)
            .collect();
        assert_eq!(hellos, vec![Scope::Swarm], "exactly one Hello, swarm-wide");
        let content: Vec<Scope> = batch
            .iter()
            .filter(|(_, _, m)| matches!(m, MeshMsg::Sync(s) if !matches!(s, SyncMsg::Hello { .. })))
            .map(|(s, _, _)| *s)
            .collect();
        assert!(content.is_empty(), "Hello-first NeighborUp sends no blind full_state content");
        assert!(matches!(batch[0], (Scope::Swarm, None, MeshMsg::Version { .. })), "Version first");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Reconnecting two already-synced peers exchanges Hello on NeighborUp and
    /// produces zero bulk data messages.
    #[test]
    fn synced_peers_neighbor_up_sends_zero_bulk() {
        let da = dir("synced-a");
        let db = dir("synced-b");
        std::fs::write(da.join("doc.md"), "# Hello\nworld\n").unwrap();
        std::fs::write(da.join("blob.bin"), vec![0x42u8; 4096]).unwrap();
        let mut a = TreePeer::new();
        let mut b = TreePeer::new();
        a.seed(&da);
        b.seed(&db);

        // Initial catch-up via Hello diffing.
        let b_hello = b.sign_mesh(b.hello()).unwrap();
        let ob = a.authorize_and_apply_paced(b_hello, &da);
        assert!(!ob.bulk.is_empty(), "initial empty peer gets diff replies in bulk");
        for msg in ob.bulk {
            let mm = a.sign_mesh(msg).unwrap();
            let _ = b.authorize_and_apply_paced(mm, &db);
        }
        assert_eq!(a.syncer().sync_digest(), b.syncer().sync_digest(), "peers converged");

        // Reconnect: NeighborUp sends Version + Hello only, and answering each other's
        // Hello yields zero bulk data messages.
        let batch_a = neighbor_up_catchup(&a, [1; 32], false);
        let batch_b = neighbor_up_catchup(&b, [2; 32], false);
        for (_, _, m) in batch_a {
            if matches!(m, MeshMsg::Sync(_)) {
                let ob = b.authorize_and_apply_paced(m, &db);
                assert!(ob.bulk.is_empty(), "already-synced B sends zero bulk replies");
                assert!(ob.swarm.is_empty(), "already-synced B sends zero swarm replies");
            }
        }
        for (_, _, m) in batch_b {
            if matches!(m, MeshMsg::Sync(_)) {
                let ob = a.authorize_and_apply_paced(m, &da);
                assert!(ob.bulk.is_empty(), "already-synced A sends zero bulk replies");
                assert!(ob.swarm.is_empty(), "already-synced A sends zero swarm replies");
            }
        }
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// An empty peer joining a peer holding >5 MiB of files converges via paced
    /// Hello diff while live edits dequeue ahead of bulk traffic with zero shedding.
    #[test]
    fn large_board_paced_diff_preserves_live_edit_priority() {
        let da = dir("large-a");
        let db = dir("large-b");
        for i in 0..24 {
            std::fs::write(da.join(format!("blob-{i:02}.bin")), vec![i as u8; 256 * 1024]).unwrap();
        }
        let mut a = TreePeer::new();
        let mut b = TreePeer::new();
        a.seed(&da);
        b.seed(&db);

        let mut session = MeshSession::new(
            MeshSessionConfig {
                my_id: [1; 32],
                bootstrap: None,
                seed: 7,
                now_ms: 0,
                online: true,
                rejoin_max_ms: None,
            },
            PeerBook::new([0; 32]),
        );
        let b_hello = b.sign_mesh(b.hello()).unwrap();
        let ob = a.authorize_and_apply_paced(b_hello, &da);
        assert_eq!(ob.bulk.len(), 24);
        session.enqueue_bulk(Scope::Swarm, ob.bulk);
        assert!(session.has_pending_bulk());

        let out = Out::new();
        let mut live_sent = false;
        let mut live_popped_before_bulk = false;
        let mut ticks = 0u32;
        while session.has_pending_bulk() || !out.drained() {
            ticks += 1;
            assert!(ticks < 500, "pacer should finish draining");
            for eff in session.handle(MeshInput::PaceTick { out_queued_bytes: out.queued_bytes() }) {
                if let MeshEffect::SendBulk { items } = eff {
                    for (scope, key, msg) in items {
                        if let Some(mm) = a.sign_mesh(msg) {
                            out.push_bulk(scope, key, &mm);
                        }
                    }
                }
            }
            if !live_sent && out.queued_bytes() > 0 {
                live_sent = true;
                let live_msg = a.sign_mesh(SyncMsg::Lww {
                    path: "live.txt".into(),
                    bytes: b"urgent".to_vec(),
                    version: 999_999,
                }).unwrap();
                out.push(Scope::Swarm, Some("live.txt".into()), &live_msg);
                // The very next pop must be the Live edit, ahead of queued Bulk frames.
                let (_, frames) = out.take().expect("live message pops first");
                assert_eq!(frames.len(), 1);
                let decoded: MeshMsg = postcard::from_bytes(&frames[0]).unwrap();
                if let MeshMsg::Sync(SyncMsg::Lww { ref path, .. }) = decoded {
                    assert_eq!(path, "live.txt");
                    live_popped_before_bulk = true;
                }
                b.authorize_and_apply_paced(decoded, &db);
            }
            // Drain queued messages to B.
            while let Some((_, frames)) = out.take() {
                let mut asm = riftpipe_core::sync::MeshAssembler::new();
                for f in frames {
                    if let Some(mm) = asm.feed(&f) {
                        b.authorize_and_apply_paced(mm, &db);
                    }
                }
            }
        }
        assert!(live_popped_before_bulk, "live edit dequeued ahead of bulk traffic");
        assert_eq!(out.q.lock().unwrap().shed(), 0, "zero queue shedding during paced >5 MiB transfer");
        for i in 0..24 {
            assert_eq!(
                std::fs::read(db.join(format!("blob-{i:02}.bin"))).unwrap().len(),
                256 * 1024
            );
        }
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// Simulated packet loss causing divergence is detected by StateDigest and
    /// repaired via TriggerPacedFullResend; ManualResync also triggers immediate resend.
    #[test]
    fn state_digest_divergence_and_manual_resync_trigger_paced_resend() {
        let da = dir("div-a");
        let db = dir("div-b");
        std::fs::write(da.join("missing.txt"), "important\n").unwrap();
        let mut a = TreePeer::new();
        let mut b = TreePeer::new();
        a.seed(&da);
        b.seed(&db);
        assert_ne!(a.syncer().sync_digest(), b.syncer().sync_digest());

        let mut session_a = MeshSession::new(
            MeshSessionConfig {
                my_id: [1; 32],
                bootstrap: None,
                seed: 1,
                now_ms: 0,
                online: true,
                rejoin_max_ms: None,
            },
            PeerBook::new([0; 32]),
        );
        let peer_b = [2; 32];
        let _ = session_a.handle(MeshInput::NeighborUp {
            peer: peer_b,
            neighbors: vec![peer_b],
            now_ms: 1_000,
            unix_now_secs: 1,
        });

        // Receive B's StateDigest on A via authorize_and_apply_paced.
        let b_digest_msg = b.sign_mesh(SyncMsg::StateDigest { digest: b.syncer().sync_digest() }).unwrap();
        let ob1 = a.authorize_and_apply_paced(b_digest_msg, &da);
        assert_eq!(ob1.state_digest, Some(b.syncer().sync_digest()));

        // First mismatch -> PublishHello.
        let eff1 = session_a.handle(MeshInput::PeerStateDigest {
            from: peer_b,
            remote_digest: ob1.state_digest.unwrap(),
            local_digest: a.syncer().sync_digest(),
            now_ms: 31_000,
        });
        assert!(eff1.iter().any(|e| matches!(e, MeshEffect::PublishHello { .. })));

        // Confirmed mismatch after OUT_OF_SYNC_CONFIRM_MS -> TriggerPacedFullResend.
        let eff2 = session_a.handle(MeshInput::PeerStateDigest {
            from: peer_b,
            remote_digest: ob1.state_digest.unwrap(),
            local_digest: a.syncer().sync_digest(),
            now_ms: 42_000,
        });
        assert!(eff2.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));

        // Enqueue full resend and drain to B -> digests converge.
        session_a.enqueue_full_resend(Scope::Swarm, a.full_state());
        for eff in session_a.handle(MeshInput::PaceTick { out_queued_bytes: 0 }) {
            if let MeshEffect::SendBulk { items } = eff {
                for (_, _, msg) in items {
                    let mm = a.sign_mesh(msg).unwrap();
                    b.authorize_and_apply_paced(mm, &db);
                }
            }
        }
        assert_eq!(a.syncer().sync_digest(), b.syncer().sync_digest());

        // control::request_resync writes a valid Command::Resync line.
        crate::sync::control::request_resync(&da).unwrap();
        let raw = std::fs::read_to_string(da.join(crate::sync::control::CONTROL_FILE)).unwrap();
        assert_eq!(
            crate::sync::control::parse_line(raw.lines().last().unwrap()),
            Some(crate::sync::control::Command::Resync)
        );
        let eff_manual = session_a.handle(MeshInput::ManualResync { now_ms: 43_000 });
        assert!(eff_manual.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));
        assert!(eff_manual.iter().any(|e| matches!(e, MeshEffect::PublishHello { scope: Scope::Swarm })));
        assert!(eff_manual.iter().any(|e| matches!(e, MeshEffect::SendResyncRequest)));

        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// On a claimed Anyone-with-link Viewer board, an unauthorized `view_only` peer
    /// (even with local uncommitted edits) cannot sign or emit `StateDigest` /
    /// `ResyncRequest` / `TriggerPacedFullResend`, and forged `StateDigest` /
    /// `ResyncRequest` messages from it are ignored by authorized members.
    #[test]
    fn view_only_peer_cannot_emit_or_trigger_state_digest_or_resync_request() {
        use riftpipe_core::security::epoch::AccessMode;
        use riftpipe_core::security::identity::DeviceKey;

        let df = dir("viewer-founder");
        let dv = dir("viewer-ro");
        std::fs::write(df.join("board.txt"), "owner content\n").unwrap();
        std::fs::write(dv.join("local-only.txt"), "uncommitted viewer edit\n").unwrap();

        let founder_key = || DeviceKey::from_seed(&[11; 32]);
        let viewer_key = || DeviceKey::from_seed(&[22; 32]);
        let binding = BoardBinding::legacy([1; 32]);

        let mut founder = TreePeer::new();
        founder.set_identity(founder_key(), true);
        founder.set_board(binding);
        let genesis = founder_key().genesis();
        let access = founder_key().set_access(AccessMode::LinkViewer, 1, [9; 16]);
        founder.add_trust(genesis.clone());
        founder.add_trust(access.clone());
        founder.startup();
        founder.seed(&df);

        let mut viewer = TreePeer::new();
        viewer.set_identity(viewer_key(), false);
        viewer.set_board(binding);
        viewer.authorize_and_apply_paced(MeshMsg::Trust(genesis), &dv);
        viewer.authorize_and_apply_paced(MeshMsg::Trust(access), &dv);
        viewer.startup();
        viewer.seed(&dv);

        assert!(!founder.view_only());
        assert!(viewer.view_only());
        assert_ne!(founder.syncer().sync_digest(), viewer.syncer().sync_digest());

        // 1. view_only peer cannot sign StateDigest or ResyncRequest, only Hello.
        assert!(viewer.sign_mesh(SyncMsg::StateDigest { digest: viewer.syncer().sync_digest() }).is_none());
        assert!(viewer.sign_mesh(SyncMsg::ResyncRequest).is_none());
        assert!(viewer.sign_mesh(viewer.hello()).is_some());

        // 2. handle_sync_effects on a view_only peer suppresses StateDigest &
        //    TriggerPacedFullResend, and turns SendResyncRequest into a Hello.
        let mut viewer_session = MeshSession::new(
            MeshSessionConfig {
                my_id: [22; 32],
                bootstrap: None,
                seed: 2,
                now_ms: 0,
                online: true,
                rejoin_max_ms: None,
            },
            PeerBook::new([1; 32]),
        );
        let out = Out::new();
        handle_sync_effects(
            vec![MeshEffect::SendStateDigest, MeshEffect::TriggerPacedFullResend],
            &mut viewer_session,
            &viewer,
            &out,
        );
        assert_eq!(out.queued_bytes(), 0, "view_only peer must not emit StateDigest or full resend");
        assert!(!viewer_session.has_pending_bulk(), "view_only peer must not enqueue full resend");

        handle_sync_effects(
            vec![MeshEffect::SendResyncRequest],
            &mut viewer_session,
            &viewer,
            &out,
        );
        let (scope, frames) = out.take().expect("view_only SendResyncRequest falls back to Hello");
        assert_eq!(scope, Scope::Swarm);
        assert_eq!(frames.len(), 1);
        let decoded: MeshMsg = postcard::from_bytes(&frames[0]).unwrap();
        let inner = match decoded {
            MeshMsg::SignedSync(sw) => postcard::from_bytes::<SyncMsg>(&sw.payload).unwrap(),
            _ => panic!("expected SignedSync(Hello)"),
        };
        assert!(matches!(inner, SyncMsg::Hello { .. }), "expected Hello fallback");
        assert_eq!(out.queued_bytes(), 0);

        // 3. Authorized member ignores forged signed and unsigned StateDigest / ResyncRequest
        //    from the unauthorized LinkViewer peer.
        let viewer_digest = SyncMsg::StateDigest { digest: viewer.syncer().sync_digest() };
        let forged_digest = MeshMsg::SignedSync(viewer_key().sign_write(postcard::to_allocvec(&viewer_digest).unwrap()));
        let forged_resync = MeshMsg::SignedSync(viewer_key().sign_write(postcard::to_allocvec(&SyncMsg::ResyncRequest).unwrap()));
        for msg in [
            forged_digest,
            forged_resync,
            MeshMsg::Sync(viewer_digest),
            MeshMsg::Sync(SyncMsg::ResyncRequest),
        ] {
            let ob = founder.authorize_and_apply_paced(msg, &df);
            assert!(ob.state_digest.is_none(), "member must ignore unauthorized StateDigest");
            assert!(!ob.resync_request, "member must ignore unauthorized ResyncRequest");
            assert!(ob.swarm.is_empty() && ob.bulk.is_empty());
        }

        std::fs::remove_dir_all(&df).ok();
        std::fs::remove_dir_all(&dv).ok();
    }

    /// The NeighborUp auth catch-up (trust log + epoch announces) goes swarm-wide on
    /// a claimed board in any access mode (nothing else repairs it — a Viewer
    /// link-holder that missed it would never learn the board is view-only); an open
    /// board has no trust entries to send.
    #[test]
    fn neighbor_up_auth_catchup_scope_follows_the_board() {
        use riftpipe_core::security::epoch::AccessMode;
        use riftpipe_core::security::identity::DeviceKey;
        let key = || DeviceKey::from_seed(&[3; 32]);
        let auth_scopes = |genesis: bool, viewer: bool| {
            let mut peer = TreePeer::new();
            peer.set_identity(key(), genesis);
            peer.set_board(BoardBinding::legacy([0; 32]));
            if genesis {
                peer.add_trust(key().genesis());
            }
            if viewer {
                peer.add_trust(key().set_access(AccessMode::LinkViewer, 1, [9; 16]));
            }
            peer.startup();
            let batch = neighbor_up_catchup(&peer, [7; 32], false);
            batch
                .iter()
                .filter(|(_, _, m)| matches!(m, MeshMsg::Trust(_) | MeshMsg::Epoch(_)))
                .map(|(s, _, _)| *s)
                .collect::<Vec<Scope>>()
        };
        let restricted = auth_scopes(true, false);
        assert!(restricted.iter().all(|s| *s == Scope::Swarm), "restricted: {restricted:?}");
        assert!(restricted.len() >= 2, "trust log + epoch 1 announce: {restricted:?}");
        let viewer = auth_scopes(true, true);
        assert!(viewer.iter().all(|s| *s == Scope::Swarm), "viewer: {viewer:?}");
        assert!(viewer.len() >= 3, "genesis + access + epoch 1 announce: {viewer:?}");
        let open = auth_scopes(false, false);
        assert!(open.is_empty(), "an open board sends no auth state: {open:?}");
    }

    /// A hosting session (`share`) says it holds the board's full auth log, with its
    /// founder, after its trust log and ahead of its Hello; a joined one (`join`) never
    /// does, so a browser can't count it before it claims (tk_6c0785de). Nor does a host
    /// whose auth log an unfinished revoke holds back.
    #[test]
    fn neighbor_up_auth_complete_only_from_a_host() {
        use riftpipe_core::security::identity::DeviceKey;
        let key = DeviceKey::from_seed(&[4; 32]);
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[4; 32]), true);
        peer.set_board(BoardBinding::legacy([0; 32]));
        peer.add_trust(key.genesis());
        peer.startup();
        let position = |batch: &[(Scope, Option<String>, MeshMsg)], want: fn(&MeshMsg) -> bool| {
            batch.iter().position(|(_, _, m)| want(m))
        };
        let hosted = neighbor_up_catchup(&peer, [7; 32], true);
        let complete = position(&hosted, |m| matches!(m, MeshMsg::AuthComplete { .. })).expect("a host sends it");
        assert!(matches!(
            &hosted[complete],
            (Scope::Swarm, None, MeshMsg::AuthComplete { id, founder }) if *id == [7; 32] && *founder == Some(key.id())
        ));
        let trust = position(&hosted, |m| matches!(m, MeshMsg::Trust(_))).expect("the trust log goes out");
        let hello = position(&hosted, |m| matches!(m, MeshMsg::SignedSync(_) | MeshMsg::Sealed(_) | MeshMsg::Sync(SyncMsg::Hello { .. })))
            .expect("the Hello goes out");
        assert!(trust < complete && complete < hello, "after the trust log, ahead of the Hello");
        let joined = neighbor_up_catchup(&peer, [7; 32], false);
        assert!(position(&joined, |m| matches!(m, MeshMsg::AuthComplete { .. })).is_none(), "a joiner never sends it");
        peer.block_auth_for_test();
        let blocked = neighbor_up_catchup(&peer, [7; 32], true);
        assert!(position(&blocked, |m| matches!(m, MeshMsg::Trust(_))).is_none(), "an unfinished revoke holds the auth log");
        assert!(position(&blocked, |m| matches!(m, MeshMsg::AuthComplete { .. })).is_none(), "so the host doesn't say it went out");
    }

    /// A host answers a waiting browser's `AuthCompleteRequest` with its trust log,
    /// `AuthComplete`, then its Hello, as for a new neighbor; a `join` session and a host
    /// whose auth log an unfinished revoke holds back answer nothing (tk_3956b458).
    #[test]
    fn auth_complete_request_answered_only_by_a_host() {
        use riftpipe_core::security::identity::DeviceKey;
        let key = DeviceKey::from_seed(&[4; 32]);
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[4; 32]), true);
        peer.set_board(BoardBinding::legacy([0; 32]));
        peer.add_trust(key.genesis());
        peer.startup();
        let answer = auth_complete_answer(&peer, [7; 32], true);
        let kinds: Vec<&str> = answer
            .iter()
            .map(|(_, _, m)| match m {
                MeshMsg::Trust(_) | MeshMsg::Epoch(_) => "auth",
                MeshMsg::AuthComplete { id, founder } if *id == [7; 32] && *founder == Some(key.id()) => "complete",
                MeshMsg::SignedSync(_) | MeshMsg::Sealed(_) | MeshMsg::Sync(SyncMsg::Hello { .. }) => "hello",
                _ => "other",
            })
            .collect();
        let (complete, hello) = (kinds.iter().position(|k| *k == "complete"), kinds.iter().position(|k| *k == "hello"));
        assert!(kinds.first() == Some(&"auth") && complete.is_some() && complete < hello, "{kinds:?}");
        assert!(!kinds.contains(&"other"), "{kinds:?}");
        assert!(auth_complete_answer(&peer, [7; 32], false).is_empty(), "a joiner never answers");
        peer.block_auth_for_test();
        assert!(auth_complete_answer(&peer, [7; 32], true).is_empty(), "nor a host whose auth log is held back");
    }

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("riftpipe-mesh-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Same dir ⇒ same persisted identity across "restarts"; `fresh` (`--new-board`)
    /// mints a different key and secret; the file is owner-only on unix.
    #[test]
    fn host_identity_persists_and_new_board_mints_fresh() {
        let d = dir("host-identity");
        let h1 = load_or_create_host(&d, false).unwrap();
        let h2 = load_or_create_host(&d, false).unwrap();
        assert_eq!(h1.sk, h2.sk, "same dir, same restart identity");
        assert_eq!(h1.board, h2.board, "same dir, same board secret");
        assert_eq!(h1.version, 2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(d.join(HOST_FILE_V2)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "host identity file is owner-only");
        }

        let h3 = load_or_create_host(&d, true).unwrap();
        assert_ne!(h3.sk, h1.sk, "--new-board mints a fresh key");
        assert_ne!(h3.board, h1.board, "--new-board mints a fresh board secret");
        assert_ne!(h3.board.topic(), h1.board.topic());

        std::fs::remove_dir_all(&d).ok();
    }

    /// The host file is owner-only whichever way it comes to be: minted over a
    /// corrupt world-readable file (replaced, never chmod-ed after the fact),
    /// or resumed after being loosened. No tmp file is left behind.
    #[cfg(unix)]
    #[test]
    fn host_file_is_owner_only_when_minted_or_resumed() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let d = dir("host-perms");
        let host = d.join(HOST_FILE_V2);
        let h = load_or_create_host(&d, false).unwrap();
        assert_eq!(mode(&host), 0o600, "minted owner-only");
        assert!(!d.join(format!("{HOST_FILE_V2}.tmp")).exists(), "no tmp left behind");

        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o644)).unwrap();
        let h2 = load_or_create_host(&d, false).unwrap();
        assert_eq!(h2.sk, h.sk, "resumed, not re-minted");
        assert_eq!(mode(&host), 0o600, "a loosened file is tightened on resume");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A `--restricted` host resumes only with a valid persisted trust log founded by
    /// this `.device`; a rejected file refuses even on a first run.
    #[test]
    fn restricted_resume_rule() {
        let d = dir("restricted-resume");
        let me = Some([1u8; 32]);
        let restored = AuthRestore::Restored { trust: 1, epochs: 1 };
        let rejected = AuthRestore::Rejected("x".into());
        assert!(check_restricted_resume(&d, false, &AuthRestore::Absent, None, me, 0).is_ok(), "first run");
        assert!(check_restricted_resume(&d, false, &AuthRestore::Skipped, None, me, 0).is_ok());
        let err = check_restricted_resume(&d, true, &AuthRestore::Absent, None, me, 0).expect_err("nothing persisted");
        assert!(err.to_string().contains("rerun with --new-board"), "the error says how to proceed: {err}");
        assert!(check_restricted_resume(&d, true, &rejected, None, me, 0).is_err());
        assert!(check_restricted_resume(&d, false, &rejected, None, me, 0).is_err(), "a rejected file always refuses");
        assert!(check_restricted_resume(&d, true, &restored, Some([1u8; 32]), me, 0).is_ok(), "our own board resumes");
        assert!(check_restricted_resume(&d, true, &restored, Some([2u8; 32]), me, 0).is_err(), "another founder");
        assert!(check_restricted_resume(&d, true, &restored, None, me, 0).is_err(), "no genesis");
        assert!(check_restricted_resume(&d, true, &restored, Some([1u8; 32]), me, 2).is_ok(), "at the mark");
        assert!(check_restricted_resume(&d, true, &restored, Some([1u8; 32]), me, 3).is_err(), "below the mark");
        std::fs::remove_dir_all(&d).ok();
    }

    /// The auth.state high-water mark lives on line 3 of the host file: it only
    /// rises, and writing it keeps the host identity intact.
    #[test]
    fn auth_mark_only_rises_and_keeps_the_host_identity() {
        let d = dir("auth-mark");
        assert_eq!(read_auth_mark(&d), 0, "no host file");
        assert!(raise_auth_mark(&d, 3).is_err(), "no host file to record it in");
        let h1 = load_or_create_host(&d, false).unwrap();
        assert_eq!(read_auth_mark(&d), 0);
        raise_auth_mark(&d, 5).unwrap();
        raise_auth_mark(&d, 2).unwrap();
        assert_eq!(read_auth_mark(&d), 5, "never lowered");
        assert!(host_resumes(&d, false));
        let h2 = load_or_create_host(&d, false).unwrap();
        assert_eq!((h2.sk, h2.board), (h1.sk, h1.board), "same board");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(d.join(HOST_FILE_V2)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        load_or_create_host(&d, true).unwrap();
        assert_eq!(read_auth_mark(&d), 0, "--new-board starts a new mark");
        std::fs::remove_dir_all(&d).ok();
    }

    /// `found_restricted_host` (`boards host --access <mode>`) persists what a first host start
    /// does, so a resume passes `check_restricted_resume`; with the trust log deleted afterwards
    /// the resume is refused and founding again is refused too (the auth mark remembers it).
    #[test]
    fn a_founded_host_resumes_and_a_lost_trust_log_stays_refused() {
        use riftpipe_core::security::epoch::AccessMode;
        for mode in [AccessMode::Restricted, AccessMode::LinkViewer, AccessMode::LinkEditor] {
            let d = dir(&format!("found-{}", mode.as_str()));
            let host = load_or_create_host(&d, false).unwrap();
            let binding = BoardBinding::from_secret(&host.board);
            let board = binding.topic;
            found_restricted_host(&d, mode).unwrap();
            assert!(read_auth_mark(&d) >= 2, "genesis + epoch 1 recorded");

            let resume = |d: &Path| {
                let mut p = TreePeer::new();
                p.set_identity(load_or_create_device(d).unwrap(), true);
                p.set_board(binding);
                let restore = p.restore_auth(d);
                let ok = check_restricted_resume(d, true, &restore, p.founder(), p.device_id(), read_auth_mark(d));
                (p, ok)
            };
            let (p, ok) = resume(&d);
            ok.unwrap();
            assert_eq!(p.mode(), mode, "the access setting is founded");
            assert_eq!(p.epoch_held(), Some(1), "epoch 1 is minted and held");
            assert_eq!(p.founder(), p.device_id());
            found_restricted_host(&d, mode).unwrap(); // a founded board is left as is

            std::fs::remove_file(crate::security::auth_store::auth_path(&d, &board)).unwrap();
            let err = resume(&d).1.expect_err("a lost trust log is refused");
            assert!(err.to_string().contains("no persisted trust log"), "{err}");
            assert!(found_restricted_host(&d, mode).is_err(), "never re-founded");
            assert!(!crate::security::auth_store::auth_path(&d, &board).exists());
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// Restoring an older copy of auth.state (from before a live revoke) is refused
    /// on resume: it holds fewer items than the mark the host recorded.
    #[test]
    fn an_older_auth_state_copy_is_refused_on_resume() {
        use riftpipe_core::security::identity::{DeviceKey, Role};
        let d = dir("auth-rollback");
        let host_file = load_or_create_host(&d, false).unwrap();
        let binding = BoardBinding::from_secret(&host_file.board);
        let board = binding.topic;
        let f_key = load_or_create_device(&d).unwrap();
        let x = DeviceKey::from_seed(&[6u8; 32]).id();
        let mut host = TreePeer::new();
        host.set_identity(DeviceKey::from_seed(&f_key.seed()), true);
        host.set_board(binding);
        host.track_auth_mark();
        host.add_trust(f_key.bound_genesis(&board, None));
        host.add_trust(f_key.grant(x, Role::Member, [1u8; 16]));
        let _ = host.startup();
        host.save_auth(&d);
        let path = crate::security::auth_store::auth_path(&d, &board);
        let old = std::fs::read(&path).unwrap();
        assert_eq!(read_auth_mark(&d), 3, "genesis + grant + epoch 1");
        assert!(!host.revoke_device(x, &d).is_empty());
        assert!(read_auth_mark(&d) > 3);

        let resume = |d: &Path| {
            let mut p = TreePeer::new();
            p.set_identity(DeviceKey::from_seed(&f_key.seed()), true);
            p.set_board(binding);
            let r = p.restore_auth(d);
            check_restricted_resume(d, true, &r, p.founder(), p.device_id(), read_auth_mark(d))
        };
        assert!(resume(&d).is_ok(), "the current file resumes");
        std::fs::write(&path, &old).unwrap();
        let err = resume(&d).expect_err("an older copy is refused");
        assert!(err.to_string().contains("older copy of auth.state"), "{err}");
        assert!(err.to_string().contains("rerun with --new-board"), "{err}");
        // `boards reset-auth-mark`: dropping the mark accepts the restored copy.
        assert!(drop_auth_mark(&d).unwrap() > 3);
        assert!(resume(&d).is_ok(), "the restored copy resumes once the mark is gone");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Only a parseable host file, without `--new-board`, is a resume.
    #[test]
    fn host_resumes_only_a_parseable_host_file() {
        let d = dir("host-resumes");
        assert!(!host_resumes(&d, false), "empty dir");
        load_or_create_host(&d, false).unwrap();
        assert!(host_resumes(&d, false));
        assert!(!host_resumes(&d, true), "--new-board");
        std::fs::write(d.join(HOST_FILE_V2), b"corrupt").unwrap();
        assert!(read_host(&d).is_err(), "corrupt v2 host file fails closed");
        assert!(host_resumes(&d, false), "corrupt host file is not absent/fresh");
        std::fs::remove_dir_all(&d).ok();
    }

    /// `drop_auth_mark` clears the mark on the host file and reports it; with no mark it
    /// leaves the file byte-for-byte; the identity and board secret are kept either way.
    #[test]
    fn drop_auth_mark_removes_only_the_mark() {
        let d = dir("drop-mark");
        assert!(drop_auth_mark(&d).is_err(), "no host file");
        let h1 = load_or_create_host(&d, false).unwrap();
        let host = d.join(HOST_FILE_V2);
        let unmarked = std::fs::read(&host).unwrap();
        assert_eq!(drop_auth_mark(&d).unwrap(), 0, "nothing to remove");
        assert_eq!(std::fs::read(&host).unwrap(), unmarked, "left untouched");
        raise_auth_mark(&d, 6).unwrap();
        assert_eq!(drop_auth_mark(&d).unwrap(), 6);
        assert_eq!(read_auth_mark(&d), 0);
        assert_eq!(std::fs::read(&host).unwrap(), unmarked, "identity and board kept");
        let h2 = load_or_create_host(&d, false).unwrap();
        assert_eq!((h2.sk, h2.board), (h1.sk, h1.board), "same board");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&host).unwrap().permissions().mode() & 0o777, 0o600);
        }
        raise_auth_mark(&d, 2).unwrap();
        assert!(raise_auth_mark(&d, 9).is_ok() && read_auth_mark(&d) == 9, "the mark rises again after a drop");
        std::fs::write(&host, "corrupt\n").unwrap();
        assert!(drop_auth_mark(&d).is_err(), "an unparseable host file is an error");
        std::fs::remove_dir_all(&d).ok();
    }

    /// In a dir holding `secrets::MARKER_FILE` the host file is written sealed (minted, on an
    /// auth-mark raise and on `drop_auth_mark`) and reads back as the same board. A sealed host file that
    /// won't open (another device master key) is an error, never minted over.
    #[test]
    fn a_sealed_dir_keeps_its_host_file_sealed_and_never_mints_over_it() {
        use crate::security::secrets::{is_sealed_dir, reset_cache, seal_dir, SEALED_PREFIX};
        let _guard = crate::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev: Vec<_> = ["RIFTPIPE_KEYSTORE", "RIFTPIPE_CONFIG_DIR"]
            .into_iter()
            .map(|k| (k, std::env::var_os(k)))
            .collect();
        let d = dir("sealed-host");
        let board = d.join("board");
        std::fs::create_dir_all(&board).unwrap();
        std::env::set_var("RIFTPIPE_KEYSTORE", "file");
        std::env::set_var("RIFTPIPE_CONFIG_DIR", d.join("cfg"));
        reset_cache();

        seal_dir(&board).unwrap();
        assert!(is_sealed_dir(&board));
        let h1 = load_or_create_host(&board, false).unwrap();
        let host = board.join(HOST_FILE_V2);
        assert!(std::fs::read_to_string(&host).unwrap().starts_with(SEALED_PREFIX), "minted sealed");
        raise_auth_mark(&board, 4).unwrap();
        assert!(std::fs::read_to_string(&host).unwrap().starts_with(SEALED_PREFIX), "re-written sealed");
        assert_eq!(read_auth_mark(&board), 4);
        assert!(host_resumes(&board, false));
        let h2 = load_or_create_host(&board, false).unwrap();
        assert_eq!((h2.sk, h2.board), (h1.sk, h1.board), "same board");
        assert_eq!(drop_auth_mark(&board).unwrap(), 4, "reports the mark it removed");
        assert!(std::fs::read_to_string(&host).unwrap().starts_with(SEALED_PREFIX), "re-sealed after the drop");
        assert_eq!(read_auth_mark(&board), 0);
        let h3 = load_or_create_host(&board, false).unwrap();
        assert_eq!((h3.sk, h3.board), (h1.sk, h1.board), "same board after the drop");
        raise_auth_mark(&board, 5).unwrap();

        let before = std::fs::read(&host).unwrap();
        std::env::set_var("RIFTPIPE_CONFIG_DIR", d.join("other-cfg"));
        reset_cache();
        let err = load_or_create_host(&board, false).expect_err("won't open under another master key");
        assert!(err.to_string().contains("won't open"), "{err}");
        assert!(raise_auth_mark(&board, 9).is_err());
        assert!(drop_auth_mark(&board).is_err(), "a host file that won't open is an error");
        assert_eq!(std::fs::read(&host).unwrap(), before, "never minted over");

        for (k, v) in prev {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        reset_cache();
        std::fs::remove_dir_all(&d).ok();
    }

    /// A joiner's endpoint key persists per dir: the same id every session, owner-only, sealed
    /// in a sealed dir (like `.device`), and a sealed key that won't open is an error, never
    /// minted over.
    #[test]
    fn a_joiners_endpoint_key_persists_per_dir_with_the_secrets_rules() {
        use crate::security::secrets::{reset_cache, seal_dir, SEALED_PREFIX};
        let _guard = crate::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev: Vec<_> = ["RIFTPIPE_KEYSTORE", "RIFTPIPE_CONFIG_DIR"]
            .into_iter()
            .map(|k| (k, std::env::var_os(k)))
            .collect();
        let d = dir("endpoint-key");
        std::env::set_var("RIFTPIPE_KEYSTORE", "file");
        std::env::set_var("RIFTPIPE_CONFIG_DIR", d.join("cfg"));
        reset_cache();

        // Plain dir: hex, 0600, stable.
        let plain = d.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let k1 = load_or_create_endpoint_key(&plain).unwrap();
        let k2 = load_or_create_endpoint_key(&plain).unwrap();
        assert_eq!(k1.public(), k2.public(), "a rejoin reuses the endpoint id");
        let path = plain.join(ENDPOINT_KEY_FILE);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), hex32(&k1.to_bytes()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let other = d.join("other");
        std::fs::create_dir_all(&other).unwrap();
        assert_ne!(load_or_create_endpoint_key(&other).unwrap().public(), k1.public(), "one key per board dir");

        // Sealing an existing dir seals the key in place; it still opens to the same id.
        seal_dir(&plain).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().starts_with(SEALED_PREFIX));
        assert_eq!(load_or_create_endpoint_key(&plain).unwrap().public(), k1.public());
        // A sealed dir mints it sealed.
        let sealed = d.join("sealed");
        std::fs::create_dir_all(&sealed).unwrap();
        seal_dir(&sealed).unwrap();
        let ks = load_or_create_endpoint_key(&sealed).unwrap();
        let sealed_path = sealed.join(ENDPOINT_KEY_FILE);
        assert!(std::fs::read_to_string(&sealed_path).unwrap().starts_with(SEALED_PREFIX), "minted sealed");
        assert_eq!(load_or_create_endpoint_key(&sealed).unwrap().public(), ks.public());
        // Another master key: an error, and the file is left as it was.
        let before = std::fs::read(&sealed_path).unwrap();
        std::env::set_var("RIFTPIPE_CONFIG_DIR", d.join("other-cfg"));
        reset_cache();
        assert!(load_or_create_endpoint_key(&sealed).is_err());
        assert_eq!(std::fs::read(&sealed_path).unwrap(), before, "never minted over");

        for (k, v) in prev {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        reset_cache();
        std::fs::remove_dir_all(&d).ok();
    }

    /// A joiner keeps re-dialing its host every ≤16 s (fast heal after a host restart); a
    /// host with nobody connected backs off to 5 min.
    #[test]
    fn rejoin_policy_backs_off_only_a_lonely_host() {
        let gaps = |mut r: riftpipe_core::network::reconnect::Rejoin| {
            r.on_neighbors(0, 0);
            let mut last = 0;
            let mut max_gap = 0;
            for now in (0..=3_600_000u64).step_by(500) {
                if r.due(now) {
                    max_gap = max_gap.max(now - last);
                    last = now;
                }
            }
            max_gap
        };
        assert_eq!(gaps(rejoin_policy(true)), 16_000);
        assert_eq!(gaps(rejoin_policy(false)), REJOIN_LONELY_HOST_MAX_MS);
    }

    #[test]
    fn peer_max_age_defaults_to_seven_days_and_zero_disables() {
        assert_eq!(parse_peer_max_age(None), Some(7 * 86_400));
        assert_eq!(parse_peer_max_age(Some("30")), Some(30 * 86_400));
        assert_eq!(parse_peer_max_age(Some(" 1 ")), Some(86_400));
        assert_eq!(parse_peer_max_age(Some("0")), None, "0 = never prune");
        assert_eq!(parse_peer_max_age(Some("soon")), Some(7 * 86_400), "unparseable = default");
    }

    /// A host's book full of ids that stopped connecting (fresh-key joiner sessions) loses the
    /// ones unseen for over 7 days on load, before anything dials them; the file is rewritten.
    #[test]
    fn load_peer_book_prunes_ids_unseen_for_seven_days() {
        let d = dir("peer-book-prune");
        let topic = [1u8; 32];
        let now = crate::sync::control::unix_now_secs();
        let mut book = PeerBook::new(topic);
        for i in 0..10u8 {
            book.note_at([10 + i; 32], [0u8; 32], now - 8 * 86_400);
        }
        book.note_at([2u8; 32], [0u8; 32], now - 6 * 86_400);
        save_peer_book(&d, &book);
        let loaded = load_peer_book(&d, topic);
        assert_eq!(loaded.ids(), &[[2u8; 32]], "only the id seen within 7 days is kept");
        let on_disk = PeerBook::decode(topic, &std::fs::read(d.join(PEERS_FILE)).unwrap());
        assert_eq!(on_disk, loaded, "the pruned book was saved");

        // Nothing to prune: the file isn't rewritten.
        let before = std::fs::metadata(d.join(PEERS_FILE)).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let mut again = load_peer_book(&d, topic);
        assert_eq!(std::fs::metadata(d.join(PEERS_FILE)).unwrap().modified().unwrap(), before);
        // `None` (RIFTPIPE_PEER_MAX_AGE_DAYS=0) keeps everything.
        prune_peer_book(&d, &mut again, now + 365 * 86_400, None);
        assert_eq!(again.ids().len(), 1);
        std::fs::remove_dir_all(&d).ok();
    }

    /// `save_peer_book`/`load_peer_book` roundtrip, and a book saved for one
    /// topic is invisible to a different one (treated as absent).
    #[test]
    fn peer_book_file_roundtrips_and_ignores_other_topics() {
        let d = dir("peer-book");
        let topic_a = [1u8; 32];
        let topic_b = [2u8; 32];
        let empty = load_peer_book(&d, topic_a);
        assert!(empty.ids().is_empty(), "no file yet");

        let mut book = PeerBook::new(topic_a);
        book.note([9u8; 32], [0u8; 32]);
        book.set_addr([9u8; 32], vec![1, 2, 3]);
        save_peer_book(&d, &book);

        let loaded = load_peer_book(&d, topic_a);
        assert_eq!(loaded.ids(), book.ids());
        assert_eq!(loaded.addr([9u8; 32]), Some(&[1u8, 2, 3][..]), "the address is kept");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(d.join(PEERS_FILE)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "the book (peer IPs) is owner-only");
        }

        let other = load_peer_book(&d, topic_b);
        assert!(other.ids().is_empty(), "a different topic's book is empty");

        std::fs::remove_dir_all(&d).ok();
    }

    /// A clean shutdown's flush waits for everything queued — including a
    /// message pushed in the last tick — and gives up after its limit when the
    /// sender stalls.
    #[tokio::test]
    async fn shutdown_flush_sends_everything_queued() {
        let out = Out::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        let _drain = spawn_drain_with(out.clone(), move |_, b| {
            let tx = tx.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                let _ = tx.send(b);
            }
        });
        for i in 0..5u8 {
            out.swarm(&MeshMsg::Version { id: [i; 32], proto: PROTOCOL_VERSION });
        }
        assert!(out.flush(Duration::from_secs(5)).await, "flushed within the limit");
        let mut got = 0;
        while rx.try_recv().is_ok() {
            got += 1;
        }
        assert_eq!(got, 5, "every queued message went out before flush returned");

        let stalled = Out::new();
        let _stuck = spawn_drain_with(stalled.clone(), |_, _| std::future::pending::<()>());
        stalled.swarm(&MeshMsg::Version { id: [9; 32], proto: PROTOCOL_VERSION });
        assert!(!stalled.flush(Duration::from_millis(100)).await, "a stalled sender can't hold shutdown");
    }

    #[test]
    fn read_host_and_load_or_create_fail_closed_on_corrupt_host_files() {
        let d_v2 = dir("corrupt-host-v2");
        let v2_path = d_v2.join(HOST_FILE_V2);
        let corrupt_v2 = b"not-a-postcard-host-file".to_vec();
        std::fs::write(&v2_path, &corrupt_v2).unwrap();
        assert_eq!(read_host(&d_v2).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert!(load_or_create_host(&d_v2, false).is_err());
        assert_eq!(std::fs::read(&v2_path).unwrap(), corrupt_v2, "corrupt v2 host file left untouched");
        std::fs::remove_dir_all(&d_v2).ok();

        let d_v1 = dir("corrupt-host-v1");
        let v1_path = d_v1.join(HOST_FILE);
        let corrupt_v1 = b"not-hex\n".to_vec();
        std::fs::write(&v1_path, &corrupt_v1).unwrap();
        assert_eq!(read_host(&d_v1).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
        assert!(load_or_create_host(&d_v1, false).is_err());
        assert_eq!(std::fs::read(&v1_path).unwrap(), corrupt_v1, "corrupt v1 host file left untouched");
        std::fs::remove_dir_all(&d_v1).ok();
    }

    #[test]
    fn decode_ticket_rejects_trailing_bytes_in_endpoint_addr() {
        let addr = EndpointAddr::new(SecretKey::generate().public());
        let mut host = postcard::to_allocvec(&addr).unwrap();
        host.push(0x01);
        let bound = BoardSecret::CreatorBound { nonce: [0x11; 32], creator: [0x22; 32] };
        let bad = riftpipe_core::security::ticket::encode(&bound, &host, &[]).unwrap();
        assert!(decode_ticket(&bad).is_none());
    }

    #[test]
    fn sanitize_peer_addr_strips_ips_and_disallowed_relays() {
        let id = SecretKey::generate().public();
        let allowed_a = Url::parse("https://relay-a.example:443/").unwrap();
        let allowed_b = Url::parse("http://127.0.0.1:9443").unwrap();
        let disallowed: RelayUrl = "https://evil.internal:8443/".parse().unwrap();
        let matching: RelayUrl = "http://127.0.0.1:9443/".parse().unwrap();

        let raw = EndpointAddr::from_parts(
            id,
            [
                TransportAddr::Ip("127.0.0.1:1234".parse().unwrap()),
                TransportAddr::Ip("10.0.0.5:443".parse().unwrap()),
                TransportAddr::Ip("[::1]:5678".parse().unwrap()),
                TransportAddr::Relay(disallowed.clone()),
                TransportAddr::Relay(matching.clone()),
            ],
        );
        let cleaned = sanitize_peer_addr(&raw, &[allowed_a.clone(), allowed_b.clone()]);
        assert_eq!(cleaned.id, id);
        assert!(cleaned.addrs.iter().all(TransportAddr::is_relay), "no IP transports remain");
        assert_eq!(cleaned.addrs.len(), 1);
        assert!(cleaned.addrs.contains(&TransportAddr::Relay(matching)));

        // When no relay matches the allowlist, fall back to configured relays.
        let ip_and_evil = EndpointAddr::from_parts(
            id,
            [
                TransportAddr::Ip("169.254.169.254:80".parse().unwrap()),
                TransportAddr::Relay(disallowed),
            ],
        );
        let fallback = sanitize_peer_addr(&ip_and_evil, &[allowed_a.clone(), allowed_b.clone()]);
        assert_eq!(fallback.id, id);
        assert!(fallback.addrs.iter().all(TransportAddr::is_relay));
        assert_eq!(fallback.addrs.len(), 2);
        assert!(fallback.addrs.contains(&TransportAddr::Relay(RelayUrl::from(allowed_a))));
        assert!(fallback.addrs.contains(&TransportAddr::Relay(RelayUrl::from(allowed_b))));
    }

    /// Card-4 finding 5 (P1): when a caller-supplied relay URL shares an origin with
    /// an allowlisted relay but differs in path/query/fragment, `sanitize_peer_addr`
    /// must keep the allowlist's own canonical `Url`, never the caller-supplied one —
    /// otherwise a caller could smuggle a path/query that an allowlisted relay host
    /// treats differently (request smuggling / cache confusion) while still passing
    /// the origin check.
    #[test]
    fn sanitize_peer_addr_keeps_canonical_allowed_url_not_caller_supplied_path() {
        let id = SecretKey::generate().public();
        let allowed = Url::parse("https://relay-a.example:443/").unwrap();
        let caller_supplied: RelayUrl =
            "https://relay-a.example:443/evil-path?x=1#frag".parse().unwrap();

        let raw = EndpointAddr::from_parts(id, [TransportAddr::Relay(caller_supplied)]);
        let cleaned = sanitize_peer_addr(&raw, std::slice::from_ref(&allowed));
        assert_eq!(cleaned.addrs.len(), 1);
        assert!(
            cleaned.addrs.contains(&TransportAddr::Relay(RelayUrl::from(allowed))),
            "must substitute the allowlist's own canonical URL, not the caller's path/query/fragment"
        );
    }

    /// Card-4 finding 5 (P1): `seed_lookup` in `relay_only` mode must filter every
    /// book-recorded peer address through `sanitize_peer_addr`'s `allowed_relays`
    /// check, the same as a live wake caller's address — a restarted host's own
    /// persisted peer book is no safer a vector for SSRF than a caller's JSON body.
    #[tokio::test]
    async fn seed_lookup_relay_only_filters_book_addrs_against_allowed_relays() {
        let me = [0u8; 32];
        let peer_id = SecretKey::generate().public();
        let peer_id_bytes = *peer_id.as_bytes();
        let allowed = Url::parse("https://relay-a.example:443/").unwrap();
        let disallowed: RelayUrl = "https://evil.internal:8443/".parse().unwrap();

        let mut book = PeerBook::default();
        book.note_at(peer_id_bytes, me, 0);
        let addrs = [
            TransportAddr::Ip("10.0.0.5:443".parse().unwrap()),
            TransportAddr::Relay(disallowed),
        ];
        book.set_addr(peer_id_bytes, rendezvous::encode_addrs(addrs.iter()));

        let lookup = MeshAddressLookup::default();
        seed_lookup(&lookup, &book, me, true, std::slice::from_ref(&allowed));
        // No relay in the book survives filtering, so `sanitize_peer_addr` falls back
        // to the allowlist itself: the lookup must resolve the peer to exactly the
        // configured relay, never the IP or the disallowed relay.
        let mut resolved = lookup.resolve(peer_id).expect("seeded");
        let item = resolved.next().await.expect("one item").expect("ok");
        let addr = item.into_endpoint_addr();
        assert!(addr.addrs.iter().all(TransportAddr::is_relay));
        assert!(addr.addrs.contains(&TransportAddr::Relay(RelayUrl::from(allowed))));
    }

    #[test]
    fn auth_catchup_suppresses_auth_complete_until_caught_up() {
        let mut peer = TreePeer::new();
        peer.set_auth_caught_up(false);
        assert!(
            !auth_catchup(&peer, [7; 32], true)
                .iter()
                .any(|(_, _, m)| matches!(m, MeshMsg::AuthComplete { .. })),
            "pre-seed server must suppress outgoing AuthComplete"
        );
        assert!(
            auth_complete_answer(&peer, [7; 32], true).is_empty(),
            "pre-seed server must not answer AuthCompleteRequest"
        );

        peer.set_auth_caught_up(true);
        assert!(
            auth_catchup(&peer, [7; 32], true)
                .iter()
                .any(|(_, _, m)| matches!(m, MeshMsg::AuthComplete { .. })),
            "caught-up server emits AuthComplete"
        );
        assert!(
            auth_complete_answer(&peer, [7; 32], true)
                .iter()
                .any(|(_, _, m)| matches!(m, MeshMsg::AuthComplete { .. })),
            "caught-up server answers AuthCompleteRequest"
        );
    }

    #[test]
    fn scoped_peer_hello_does_not_trigger_wal_swarm_storm_claimed_board() {
        use riftpipe_core::security::epoch::AccessMode;
        use riftpipe_core::security::identity::DeviceKey;
        use riftpipe_core::sync::SyncMode;

        let df = dir("scoped-claimed-full");
        let ds = dir("scoped-claimed-worker");

        // Full peer holds a large (~512 KiB) out-of-scope WAL and a small in-scope WAL.
        let big_line = "x".repeat(512);
        let other_wal: String = (0..1024).map(|i| format!("{i}:{big_line}\n")).collect();
        std::fs::write(df.join("other.wal"), &other_wal).unwrap();
        std::fs::write(df.join("mine.wal"), "entry-1\nentry-2\n").unwrap();

        let founder_key = || DeviceKey::from_seed(&[31; 32]);
        let worker_key = || DeviceKey::from_seed(&[32; 32]);
        let binding = BoardBinding::legacy([7; 32]);

        let mut founder = TreePeer::new();
        founder.set_identity(founder_key(), true);
        founder.set_board(binding);
        let genesis = founder_key().genesis();
        let access = founder_key().set_access(AccessMode::LinkEditor, 1, [3; 16]);
        founder.add_trust(genesis.clone());
        founder.add_trust(access.clone());
        founder.startup();
        founder.seed(&df);

        let mut worker = TreePeer::new();
        worker.set_identity(worker_key(), false);
        worker.set_board(binding);
        worker.set_sync_mode(SyncMode::scoped(["mine.wal"], ["mine.wal"]));
        worker.authorize_and_apply_paced(MeshMsg::Trust(genesis), &ds);
        worker.authorize_and_apply_paced(MeshMsg::Trust(access), &ds);
        worker.startup();
        worker.seed(&ds);

        // Exchange epoch wrap if needed: worker sends ScopedHello.
        let hello = worker.hello();
        assert!(matches!(hello, SyncMsg::ScopedHello { .. }));
        let signed = worker.sign_mesh(hello).expect("worker signs ScopedHello");

        let ob = founder.authorize_and_apply_paced(signed, &df);
        assert_eq!(ob.hello_scoped, Some(true));
        assert_eq!(ob.author, Some(worker_key().id()));
        assert!(
            ob.bulk.iter().any(|m| matches!(m, SyncMsg::WalFrames { path, .. } if path == "mine.wal")),
            "founder must reply with in-scope mine.wal"
        );
        assert!(
            !ob.bulk.iter().any(|m| matches!(m, SyncMsg::WalFrames { path, .. } if path == "other.wal")),
            "founder must not send out-of-scope other.wal"
        );

        // Deliver the replies to worker so it catches up on mine.wal.
        for reply in ob.bulk {
            if let Some(mm) = founder.sign_mesh(reply) {
                worker.authorize_and_apply_paced(mm, &ds);
            }
        }
        let synced_wal = std::fs::read_to_string(ds.join("mine.wal")).unwrap();
        assert_eq!(synced_wal, std::fs::read_to_string(df.join("mine.wal")).unwrap());
        assert!(synced_wal.contains("entry-1") && synced_wal.contains("entry-2"));
        assert!(!ds.join("other.wal").exists());

        // Second anti-entropy ScopedHello must be consistent and emit zero replies.
        let hello2 = worker.sign_mesh(worker.hello()).unwrap();
        let ob2 = founder.authorize_and_apply_paced(hello2, &df);
        assert!(ob2.bulk.is_empty(), "caught-up scoped peer must receive 0 bulk replies");
        assert!(ob2.swarm.is_empty(), "caught-up scoped peer must receive 0 swarm replies");
        assert!(
            ob2.hello.as_ref().is_some_and(|c| c.consistent()),
            "founder compare_hello must see caught-up scoped peer as consistent"
        );

        std::fs::remove_dir_all(&df).ok();
        std::fs::remove_dir_all(&ds).ok();
    }

    #[test]
    fn scoped_peer_relayed_hello_open_board_filters_without_poisoning_relay() {
        use riftpipe_core::sync::SyncMode;

        let df = dir("scoped-open-full");
        let ds = dir("scoped-open-worker");
        let dr = dir("scoped-open-relay");

        std::fs::write(df.join("other.wal"), "big-1\nbig-2\n").unwrap();
        std::fs::write(df.join("mine.wal"), "small-1\n").unwrap();

        let mut full = TreePeer::new();
        full.seed(&df);

        let mut scoped = TreePeer::new();
        scoped.set_sync_mode(SyncMode::scoped(["mine.wal"], ["mine.wal"]));
        scoped.seed(&ds);

        let mut relay = TreePeer::new();
        relay.seed(&dr);

        let mut session = MeshSession::new(
            MeshSessionConfig {
                my_id: [1; 32],
                bootstrap: None,
                seed: 1,
                now_ms: 0,
                online: true,
                rejoin_max_ms: None,
            },
            PeerBook::new([0; 32]),
        );
        let relay_id = [9; 32];
        let _ = session.handle(MeshInput::NeighborUp {
            peer: relay_id,
            neighbors: vec![relay_id],
            now_ms: 1_000,
            unix_now_secs: 1,
        });

        // Relayed ScopedHello arrives on open board (author is None).
        let ob_scoped = full.authorize_and_apply_paced(MeshMsg::Sync(scoped.hello()), &df);
        assert_eq!(ob_scoped.author, None);
        assert_eq!(ob_scoped.hello_scoped, Some(true));
        // Because ob_scoped.author is None, driver does NOT record PeerScopeObserved for relay_id.
        assert!(
            ob_scoped.bulk.iter().any(|m| matches!(m, SyncMsg::WalFrames { path, .. } if path == "mine.wal"))
        );
        assert!(
            !ob_scoped.bulk.iter().any(|m| matches!(m, SyncMsg::WalFrames { path, .. } if path == "other.wal"))
        );

        // Relay's own unscoped Hello still receives BOTH files.
        let ob_relay = full.authorize_and_apply_paced(MeshMsg::Sync(relay.hello()), &df);
        assert_eq!(ob_relay.hello_scoped, Some(false));
        assert!(
            ob_relay.bulk.iter().any(|m| matches!(m, SyncMsg::WalFrames { path, .. } if path == "mine.wal"))
        );
        assert!(
            ob_relay.bulk.iter().any(|m| matches!(m, SyncMsg::WalFrames { path, .. } if path == "other.wal"))
        );

        // Relay's StateDigest is NOT suppressed (relay was never poisoned in PeerScopeTable).
        let eff = session.handle(MeshInput::PeerStateDigest {
            from: relay_id,
            remote_digest: [0xAA; 32],
            local_digest: full.syncer().sync_digest(),
            now_ms: 2_000,
        });
        assert!(eff.iter().any(|e| matches!(e, MeshEffect::PublishHello { .. })));

        std::fs::remove_dir_all(&df).ok();
        std::fs::remove_dir_all(&ds).ok();
        std::fs::remove_dir_all(&dr).ok();
    }

    #[test]
    fn scoped_and_full_peers_never_false_trigger_out_of_sync() {
        use riftpipe_core::sync::SyncMode;

        let df = dir("scoped-oos-full");
        let ds = dir("scoped-oos-worker");
        std::fs::write(df.join("other.wal"), "a\nb\n").unwrap();
        std::fs::write(df.join("mine.wal"), "c\n").unwrap();

        let mut full = TreePeer::new();
        full.seed(&df);

        let mut scoped = TreePeer::new();
        scoped.set_sync_mode(SyncMode::scoped(["mine.wal"], ["mine.wal"]));
        scoped.seed(&ds);

        let mut full_session = MeshSession::new(
            MeshSessionConfig {
                my_id: [1; 32],
                bootstrap: None,
                seed: 1,
                now_ms: 0,
                online: true,
                rejoin_max_ms: None,
            },
            PeerBook::new([0; 32]),
        );
        full_session.set_sync_mode(full.sync_mode().clone());

        let mut scoped_session = MeshSession::new(
            MeshSessionConfig {
                my_id: [2; 32],
                bootstrap: None,
                seed: 2,
                now_ms: 0,
                online: true,
                rejoin_max_ms: None,
            },
            PeerBook::new([0; 32]),
        );
        scoped_session.set_sync_mode(scoped.sync_mode().clone());

        let _ = full_session.handle(MeshInput::NeighborUp {
            peer: [2; 32],
            neighbors: vec![[2; 32]],
            now_ms: 1_000,
            unix_now_secs: 1,
        });
        let _ = scoped_session.handle(MeshInput::NeighborUp {
            peer: [1; 32],
            neighbors: vec![[1; 32]],
            now_ms: 1_000,
            unix_now_secs: 1,
        });

        // Full peer observes that peer [2; 32] is scoped (e.g. from signed ScopedHello).
        let _ = full_session.handle(MeshInput::PeerScopeObserved {
            peer: [2; 32],
            scoped: true,
            now_ms: 1_100,
        });

        // Run repeated digest ticks and cross-deliveries: neither side triggers resync/full-resend.
        for step in 1..=6u64 {
            let now = step * 35_000;
            let s_tick = scoped_session.handle(MeshInput::AeTick {
                now_ms: now,
                generation: 0,
                neighbors: vec![[1; 32]],
                external_shed: Some(0),
            });
            assert!(
                !s_tick.iter().any(|e| matches!(e, MeshEffect::SendStateDigest)),
                "scoped peer must never emit StateDigest"
            );

            // Even if full peer emits StateDigest to scoped peer, scoped peer ignores it.
            let s_rx = scoped_session.handle(MeshInput::PeerStateDigest {
                from: [1; 32],
                remote_digest: full.syncer().sync_digest(),
                local_digest: scoped.syncer().sync_digest(),
                now_ms: now + 100,
            });
            assert!(s_rx.is_empty(), "scoped peer must ignore full peer's StateDigest");

            // Even if a stale digest arrived from the known scoped peer, full peer ignores it.
            let f_rx = full_session.handle(MeshInput::PeerStateDigest {
                from: [2; 32],
                remote_digest: scoped.syncer().sync_digest(),
                local_digest: full.syncer().sync_digest(),
                now_ms: now + 200,
            });
            assert!(f_rx.is_empty(), "full peer must ignore known scoped peer's StateDigest");
        }

        std::fs::remove_dir_all(&df).ok();
        std::fs::remove_dir_all(&ds).ok();
    }

    #[test]
    fn telemetry_snapshot_json_round_trip_matches_schema() {
        use riftpipe_core::sync::status::SyncHealthState;
        use riftpipe_core::sync::telemetry::{
            ConfirmLagStats, ConnKind, MeshTelemetryStats, NetTelemetryStats, OutQueueStats,
            SyncStateSnapshot, SyncTelemetrySnapshot, TelemetryClient, TelemetryKind,
            TELEMETRY_SCHEMA_VERSION,
        };

        let (tx, rx) = telemetry_channel();
        let _opts = RunOpts::default().with_telemetry(tx.clone());
        let snap = SyncTelemetrySnapshot {
            v: TELEMETRY_SCHEMA_VERSION,
            kind: TelemetryKind::Periodic,
            ts_ms: 1_760_000_000_000,
            board_fp: "9a3f21bc".to_string(),
            device_id: "0123456789abcdef".to_string(),
            client: TelemetryClient::Native,
            client_version: "0.1.21".to_string(),
            protocol_version: PROTOCOL_VERSION,
            sync: SyncStateSnapshot {
                health: SyncHealthState::Synced,
                link_state: "connected".to_string(),
                write_block: None,
                peers: 2,
                conn_kind: ConnKind::Direct,
            },
            out_queue: OutQueueStats {
                len: 3,
                bytes: 4_096,
                bulk_bytes: 1_024,
                max_bytes: 4 * 1024 * 1024,
                buildup_pct: (4_096.0 / (4.0 * 1024.0 * 1024.0)) * 100.0,
                shed_total: 1,
                coalesced_total: 7,
            },
            mesh: MeshTelemetryStats {
                lagged_total: 2,
                assembler_evicted_total: 1,
                hello_sent_total: 5,
                hello_diff_files_total: 4,
                hello_diff_bytes_total: 8_192,
                state_digest_sent_total: 3,
                resync_req_sent_total: 1,
                mismatch_resends_total: 1,
            },
            net: NetTelemetryStats {
                bytes_sent_total: 12_345,
                bytes_recv_total: 67_890,
            },
            confirm: ConfirmLagStats {
                lag_ms: Some(420),
                unconfirmed_paths: 0,
            },
            wal: None,
        };
        let _ = tx.send(snap.clone());
        assert_eq!(*rx.borrow(), snap);

        let val = serde_json::to_value(&snap).expect("serialize telemetry snapshot");
        assert_eq!(val["v"], 1);
        assert_eq!(val["kind"], "periodic");
        assert_eq!(val["client"], "native");
        assert_eq!(val["protocol_version"], 10);
        assert_eq!(val["sync"]["health"], "synced");
        assert_eq!(val["sync"]["conn_kind"], "direct");
        assert_eq!(val["out_queue"]["shed_total"], 1);
        assert_eq!(val["mesh"]["mismatch_resends_total"], 1);
        assert_eq!(val["net"]["bytes_sent_total"], 12_345);
        assert_eq!(val["confirm"]["lag_ms"], 420);

        let back: SyncTelemetrySnapshot =
            serde_json::from_value(val).expect("deserialize telemetry snapshot");
        assert_eq!(back, snap);
    }

    #[test]
    fn telemetry_snapshot_legacy_v1_json_deserializes_with_defaults() {
        use riftpipe_core::sync::telemetry::{
            SyncTelemetrySnapshot, WalTelemetryStats, TELEMETRY_SCHEMA_VERSION,
        };

        let legacy_json = r#"{
            "v": 1,
            "kind": "periodic",
            "ts_ms": 1766000015000,
            "board_fp": "a1b2c3d4",
            "device_id": "9f8e7d6c5b4a3210",
            "client": "native",
            "client_version": "0.1.21",
            "protocol_version": 10,
            "sync": {
                "health": "synced",
                "link_state": "connected",
                "write_block": null,
                "peers": 2,
                "conn_kind": "direct"
            },
            "out_queue": {
                "len": 1,
                "bytes": 512,
                "bulk_bytes": 256,
                "shed_total": 3,
                "coalesced_total": 14
            },
            "mesh": {
                "lagged_total": 0,
                "assembler_evicted_total": 0,
                "hello_sent_total": 4,
                "hello_diff_files_total": 2,
                "hello_diff_bytes_total": 18432,
                "state_digest_sent_total": 12,
                "resync_req_sent_total": 0,
                "mismatch_resends_total": 0
            },
            "net": {
                "bytes_sent_total": 94208,
                "bytes_recv_total": 61440
            },
            "confirm": {
                "lag_ms": 420,
                "unconfirmed_paths": 0
            }
        }"#;
        let mut snap: SyncTelemetrySnapshot =
            serde_json::from_str(legacy_json).expect("legacy v1 telemetry JSON");
        assert_eq!(snap.v, TELEMETRY_SCHEMA_VERSION);
        assert_eq!(snap.out_queue.bytes, 512);
        assert_eq!(snap.out_queue.max_bytes, 0);
        assert_eq!(snap.out_queue.buildup_pct, 0.0);
        assert_eq!(snap.wal, None);

        // `wal: None` is omitted when serializing.
        let val = serde_json::to_value(&snap).unwrap();
        assert!(val.get("wal").is_none());

        // `wal: Some(...)` round-trips cleanly.
        snap.wal = Some(WalTelemetryStats::new(
            256 * 1024,
            64 * 1024,
            1024 * 1024,
            2,
            1,
            0,
        ));
        let val_with_wal = serde_json::to_value(&snap).unwrap();
        assert_eq!(val_with_wal["wal"]["bytes"], 256 * 1024);
        assert_eq!(val_with_wal["wal"]["segments"], 2);
        let decoded: SyncTelemetrySnapshot = serde_json::from_value(val_with_wal).unwrap();
        assert_eq!(decoded, snap);
    }

    #[test]
    fn telemetry_hello_sent_counts_signed_and_sealed_catchup_and_auth_complete() {
        use riftpipe_core::security::epoch::AccessMode;
        use riftpipe_core::sync::session::{MeshSession, MeshSessionConfig};

        let make_session = || {
            MeshSession::new(
                MeshSessionConfig {
                    my_id: [7; 32],
                    bootstrap: None,
                    online: true,
                    rejoin_max_ms: None,
                    now_ms: 0,
                    seed: 1,
                },
                PeerBook::new([7; 32]),
            )
        };

        // 1. Unsigned (LinkEditor) board: plain MeshMsg::Sync(SyncMsg::Hello).
        let mut open = TreePeer::new();
        open.startup();
        let mut open_session = make_session();
        let open_catchup = neighbor_up_catchup(&open, [7; 32], true);
        assert!(open_catchup.iter().any(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }))));
        for (_, _, m) in &open_catchup {
            if is_catchup_hello(m) {
                open_session.record_hello_sent();
            }
        }
        let open_answer = auth_complete_answer(&open, [7; 32], true);
        assert!(open_answer.iter().any(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }))));
        for (_, _, m) in &open_answer {
            if is_catchup_hello(m) {
                open_session.record_hello_sent();
            }
        }
        assert_eq!(open_session.telemetry_counters().hello_sent_total, 2);

        // 2. Claimed (LinkViewer) board: Hello is wrapped in MeshMsg::SignedSync(_).
        let d_signed = dir("telemetry-hello-signed");
        let host_signed = load_or_create_host(&d_signed, false).unwrap();
        let binding_signed = BoardBinding::from_secret(&host_signed.board);
        found_restricted_host(&d_signed, AccessMode::LinkViewer).unwrap();
        let mut claimed = TreePeer::new();
        claimed.set_identity(load_or_create_device(&d_signed).unwrap(), true);
        claimed.set_board(binding_signed);
        let _ = claimed.restore_auth(&d_signed);
        claimed.startup();
        let mut claimed_session = make_session();
        let claimed_catchup = neighbor_up_catchup(&claimed, [7; 32], true);
        assert!(claimed_catchup.iter().any(|(_, _, m)| matches!(m, MeshMsg::SignedSync(_))));
        for (_, _, m) in &claimed_catchup {
            if is_catchup_hello(m) {
                claimed_session.record_hello_sent();
            }
        }
        let claimed_answer = auth_complete_answer(&claimed, [7; 32], true);
        assert!(claimed_answer.iter().any(|(_, _, m)| matches!(m, MeshMsg::SignedSync(_))));
        for (_, _, m) in &claimed_answer {
            if is_catchup_hello(m) {
                claimed_session.record_hello_sent();
            }
        }
        assert_eq!(claimed_session.telemetry_counters().hello_sent_total, 2);
        std::fs::remove_dir_all(&d_signed).ok();

        // 3. Restricted board: Hello is wrapped in MeshMsg::Sealed(_).
        let d = dir("telemetry-hello-sealed");
        let host = load_or_create_host(&d, false).unwrap();
        let binding = BoardBinding::from_secret(&host.board);
        found_restricted_host(&d, AccessMode::Restricted).unwrap();
        let mut restricted = TreePeer::new();
        restricted.set_identity(load_or_create_device(&d).unwrap(), true);
        restricted.set_board(binding);
        let _ = restricted.restore_auth(&d);
        restricted.startup();
        let mut restricted_session = make_session();
        let restricted_catchup = neighbor_up_catchup(&restricted, [7; 32], true);
        assert!(restricted_catchup.iter().any(|(_, _, m)| matches!(m, MeshMsg::Sealed(_))));
        for (_, _, m) in &restricted_catchup {
            if is_catchup_hello(m) {
                restricted_session.record_hello_sent();
            }
        }
        let restricted_answer = auth_complete_answer(&restricted, [7; 32], true);
        assert!(restricted_answer.iter().any(|(_, _, m)| matches!(m, MeshMsg::Sealed(_))));
        for (_, _, m) in &restricted_answer {
            if is_catchup_hello(m) {
                restricted_session.record_hello_sent();
            }
        }
        assert_eq!(restricted_session.telemetry_counters().hello_sent_total, 2);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn stale_staged_blob_does_not_overwrite_newer_file_or_resurrect_delete() {
        use riftpipe_core::sync::blob::DEFAULT_CHUNK_SIZE;
        use riftpipe_core::sync::SyncMsg;

        let root = dir("stale-blob-finalize");
        let content_dir = root.join("content");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&content_dir).unwrap();
        std::fs::create_dir_all(&state_dir).unwrap();

        let make_staged = |bytes: &[u8]| -> (BlobManifest, BlobStaging) {
            let chunk_hash = *blake3::hash(bytes).as_bytes();
            let manifest = BlobManifest {
                file_hash: chunk_hash,
                total_len: bytes.len() as u64,
                chunk_size: DEFAULT_CHUNK_SIZE,
                chunk_hashes: vec![chunk_hash],
            };
            let mut staging = BlobStaging::open(&state_dir, &manifest).unwrap();
            staging.write_verified_chunk(0, bytes).unwrap();
            staging.verify_full_hash().unwrap();
            (manifest, staging)
        };

        // Case 1: Newer small LWW write supersedes an in-flight BlobManifest download.
        let mut peer = TreePeer::new();
        let stale_bytes = b"stale-large-blob-v10".to_vec();
        let (stale_manifest, stale_staging) = make_staged(&stale_bytes);
        let _ = peer.authorize_and_apply_paced(
            MeshMsg::Sync(SyncMsg::BlobManifest {
                path: "asset.bin".into(),
                version: 10,
                manifest: stale_manifest.clone(),
            }),
            &content_dir,
        );
        assert!(peer.is_blob_pending("asset.bin", 10, &stale_manifest.file_hash));

        // While the background download is in flight, a newer small LWW write (v11) arrives.
        let newer_bytes = b"fresh-v11-content".to_vec();
        let _ = peer.authorize_and_apply_paced(
            MeshMsg::Sync(SyncMsg::Lww {
                path: "asset.bin".into(),
                version: 11,
                bytes: newer_bytes.clone(),
            }),
            &content_dir,
        );
        assert_eq!(std::fs::read(content_dir.join("asset.bin")).unwrap(), newer_bytes);
        assert!(!peer.is_blob_pending("asset.bin", 10, &stale_manifest.file_hash));

        // Stale staging completes: finalize_staged_blob must NOT overwrite disk and must discard staging.
        assert!(!finalize_staged_blob(
            &mut peer,
            &content_dir,
            "asset.bin",
            10,
            stale_manifest.clone(),
            stale_staging,
        ));
        assert_eq!(
            std::fs::read(content_dir.join("asset.bin")).unwrap(),
            newer_bytes,
            "stale blob commit must not overwrite newer on-disk LWW file"
        );
        let stale_hex = data_encoding::HEXLOWER.encode(&stale_manifest.file_hash);
        assert!(!state_dir.join("blob-staging").join(format!("{stale_hex}.part")).exists());
        assert!(!state_dir.join("blob-staging").join(format!("{stale_hex}.meta")).exists());

        // Case 2: Delete supersedes an in-flight BlobManifest download (must not resurrect deleted file).
        let del_bytes = b"stale-blob-before-delete-v20".to_vec();
        let (del_manifest, del_staging) = make_staged(&del_bytes);
        let _ = peer.authorize_and_apply_paced(
            MeshMsg::Sync(SyncMsg::BlobManifest {
                path: "removed.bin".into(),
                version: 20,
                manifest: del_manifest.clone(),
            }),
            &content_dir,
        );
        assert!(peer.is_blob_pending("removed.bin", 20, &del_manifest.file_hash));

        let _ = peer.authorize_and_apply_paced(
            MeshMsg::Sync(SyncMsg::Delete {
                path: "removed.bin".into(),
                ids: vec![42],
                seen: vec![del_manifest.file_hash],
                origin: Default::default(),
                vv: Default::default(),
                version: 21,
            }),
            &content_dir,
        );
        assert!(!peer.is_blob_pending("removed.bin", 20, &del_manifest.file_hash));

        assert!(!finalize_staged_blob(
            &mut peer,
            &content_dir,
            "removed.bin",
            20,
            del_manifest.clone(),
            del_staging,
        ));
        assert!(
            !content_dir.join("removed.bin").exists(),
            "stale blob commit must not resurrect a deleted file"
        );

        // Case 3: Matching pending blob commits cleanly and updates TreePeer.
        let live_bytes = b"live-blob-v30".to_vec();
        let (live_manifest, live_staging) = make_staged(&live_bytes);
        let _ = peer.authorize_and_apply_paced(
            MeshMsg::Sync(SyncMsg::BlobManifest {
                path: "live.bin".into(),
                version: 30,
                manifest: live_manifest.clone(),
            }),
            &content_dir,
        );
        assert!(finalize_staged_blob(
            &mut peer,
            &content_dir,
            "live.bin",
            30,
            live_manifest,
            live_staging,
        ));
        assert_eq!(std::fs::read(content_dir.join("live.bin")).unwrap(), live_bytes);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn blob_retry_backoff_exponential_schedule_and_resets() {
        let mut backoff = BlobRetryBackoff::default();
        let h1 = [1u8; 32];
        let h2 = [2u8; 32];
        let t0 = Instant::now();

        assert!(backoff.can_attempt(&h1, t0));

        // Exponential backoff: 1s, 2s, 4s, 8s, capped at 15s.
        assert_eq!(backoff.record_failure(h1, t0), Duration::from_secs(1));
        assert!(!backoff.can_attempt(&h1, t0 + Duration::from_millis(999)));
        assert!(backoff.can_attempt(&h1, t0 + Duration::from_secs(1)));

        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(backoff.record_failure(h1, t1), Duration::from_secs(2));
        assert!(!backoff.can_attempt(&h1, t1 + Duration::from_secs(1)));
        assert!(backoff.can_attempt(&h1, t1 + Duration::from_secs(2)));

        let t2 = t1 + Duration::from_secs(2);
        assert_eq!(backoff.record_failure(h1, t2), Duration::from_secs(4));
        let t3 = t2 + Duration::from_secs(4);
        assert_eq!(backoff.record_failure(h1, t3), Duration::from_secs(8));
        let t4 = t3 + Duration::from_secs(8);
        assert_eq!(backoff.record_failure(h1, t4), Duration::from_secs(15));
        let t5 = t4 + Duration::from_secs(15);
        assert_eq!(backoff.record_failure(h1, t5), Duration::from_secs(15));

        // Independent hash is unaffected by h1's backoff.
        assert!(backoff.can_attempt(&h2, t5));

        // Reset single hash (on success or new BlobManifest).
        backoff.clear_hash(&h1);
        assert!(backoff.can_attempt(&h1, t5));
        assert_eq!(backoff.record_failure(h1, t5), Duration::from_secs(1));

        // Reset all (on new Capabilities peer or auth/epoch update).
        backoff.record_failure(h2, t5);
        assert!(!backoff.can_attempt(&h1, t5));
        assert!(!backoff.can_attempt(&h2, t5));
        backoff.clear_all();
        assert!(backoff.can_attempt(&h1, t5));
        assert!(backoff.can_attempt(&h2, t5));
    }

    #[test]
    fn stale_receiving_blob_progress_after_completion_does_not_hang_convergence() {
        use riftpipe_core::sync::confirm::{PeerSyncConfirm, SyncConfirmSnapshot};
        use riftpipe_core::sync::progress::TransferDirection;
        use std::collections::BTreeMap;

        let peer_id = [9u8; 32];
        let file_hash = [42u8; 32];
        let peer = TreePeer::new();
        let mut progress = ProgressTracker::new();
        let mut in_flight_blobs = HashSet::new();
        in_flight_blobs.insert(file_hash);

        let mut confirm_peers = BTreeMap::new();
        confirm_peers.insert(
            peer_id,
            PeerSyncConfirm {
                peer: peer_id,
                observed_at_ms: 100,
                paths: BTreeMap::new(),
                all_local_synced: true,
                peer_ahead: false,
            },
        );
        let confirm = SyncConfirmSnapshot {
            local_wal_writer: "local".to_string(),
            local_generation: 1,
            peers: confirm_peers,
            relayed: None,
        };

        // While in_flight_blobs tracks the fetch, progress populates in_flight and blocks convergence.
        apply_blob_progress_event(
            &mut progress,
            &in_flight_blobs,
            &peer,
            BlobProgressEvent {
                peer_id,
                file_hash,
                path: Some("bin/archive.bin".to_string()),
                direction: TransferDirection::Receiving,
                total_bytes: 1024,
                transferred_bytes: 512,
                chunks_done: 1,
                chunks_total: 2,
                finished: false,
            },
        );
        let snap = progress.snapshot(&confirm, 0, 0, 0, 512, 0, 0, &[peer_id], 101);
        assert_eq!(snap.in_flight.len(), 1);
        assert!(!crate::sync::progress::is_converged(&confirm, &snap, 1));

        // Simulate blob_done_rx winning the select! race (completion or failure).
        in_flight_blobs.remove(&file_hash);
        progress.clear_in_flight_receive(&file_hash);

        // A stale queued Receiving event with finished: false arrives afterward and MUST be ignored.
        apply_blob_progress_event(
            &mut progress,
            &in_flight_blobs,
            &peer,
            BlobProgressEvent {
                peer_id,
                file_hash,
                path: Some("bin/archive.bin".to_string()),
                direction: TransferDirection::Receiving,
                total_bytes: 1024,
                transferred_bytes: 768,
                chunks_done: 1,
                chunks_total: 2,
                finished: false,
            },
        );
        let snap_after = progress.snapshot(&confirm, 0, 0, 0, 1024, 0, 0, &[peer_id], 102);
        assert!(
            snap_after.in_flight.is_empty(),
            "stale Receiving event must not re-populate in_flight"
        );
        assert!(crate::sync::progress::is_converged(&confirm, &snap_after, 1));

        // Sending events are not gated by in_flight_blobs and clear cleanly when finished: true arrives.
        apply_blob_progress_event(
            &mut progress,
            &in_flight_blobs,
            &peer,
            BlobProgressEvent {
                peer_id,
                file_hash,
                path: Some("bin/archive.bin".to_string()),
                direction: TransferDirection::Sending,
                total_bytes: 1024,
                transferred_bytes: 512,
                chunks_done: 1,
                chunks_total: 2,
                finished: false,
            },
        );
        let snap_sending = progress.snapshot(&confirm, 0, 0, 512, 1024, 0, 0, &[peer_id], 103);
        assert_eq!(snap_sending.in_flight.len(), 1);
        apply_blob_progress_event(
            &mut progress,
            &in_flight_blobs,
            &peer,
            BlobProgressEvent {
                peer_id,
                file_hash,
                path: Some("bin/archive.bin".to_string()),
                direction: TransferDirection::Sending,
                total_bytes: 1024,
                transferred_bytes: 512,
                chunks_done: 1,
                chunks_total: 2,
                finished: true,
            },
        );
        let snap_sent = progress.snapshot(&confirm, 0, 0, 512, 1024, 0, 0, &[peer_id], 104);
        assert!(snap_sent.in_flight.is_empty());
        assert!(crate::sync::progress::is_converged(&confirm, &snap_sent, 1));
    }
}
