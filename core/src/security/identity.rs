//! Device identity + the signed trust log — the foundation of **device-linking
//! auth** (`docs/planned/auth.md`). No identity provider, no capability-token
//! library: an identity is a self-generated Ed25519 keypair, and a board's
//! authorized set is an append-only log of **signed** entries rooted at a
//! self-signed **genesis** (the founder's first device).
//!
//! An identity is a *set* of device keys. A new device is added by an existing
//! **Admin** signing a [`TrustEntry::Grant`]; each device holds its own private
//! key (never copied between devices), so a lost device is revoked on its own
//! (`Revoke`) without touching the others. Two roles: **Admin** (may grant and
//! revoke) and **Member** (may read/write but not manage membership) — so
//! adding another *person* as a Member can't let them lock everyone out. A
//! recovery key is just an Admin device you registered offline.
//!
//! Pure-Rust, no I/O, no clock — callers persist the keypair seed and replicate
//! the log. Entries arrive over the mesh in any order, so [`TrustLog::apply`]
//! buffers ones it can't yet validate (a grant whose granter isn't known yet)
//! and re-drains to a fixpoint as their prerequisites land.
//!
//! *Not resolved in v1 (documented in the roadmap):* concurrent admin conflicts
//! (A revokes B while B revokes A) merge by set-union, not a canonical order —
//! deterministic conflict resolution is a follow-on.
//!
//! A registered passkey can vouch for further devices (`Passkey` + `PasskeyLink`, `core::passkey`).

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::security::epoch::AccessMode;
use crate::security::passkey::{PasskeyAssertion, PasskeyCredential};

/// A device's public key — its stable identity on a board.
pub type DeviceId = [u8; 32];
/// An Ed25519 signature (64 bytes). On the wire in [`TrustEntry`] it's a
/// length-checked `Vec<u8>` (serde doesn't derive for `[u8; 64]`).
type Sig = [u8; 64];

/// A device's signing identity. Persist [`seed`](Self::seed) (32 secret bytes)
/// locally; it never leaves the device.
pub struct DeviceKey {
    signing: SigningKey,
}

impl DeviceKey {
    /// Generate a fresh device identity.
    pub fn generate() -> Self {
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).expect("OS RNG unavailable");
        Self { signing: SigningKey::from_bytes(&seed) }
    }

    /// Reconstruct from a persisted 32-byte seed.
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self { signing: SigningKey::from_bytes(seed) }
    }

    /// The secret seed to persist. Guard it like a password.
    pub fn seed(&self) -> [u8; 32] {
        self.signing.to_bytes()
    }

    /// This device's public id.
    pub fn id(&self) -> DeviceId {
        self.signing.verifying_key().to_bytes()
    }

    /// Sign an arbitrary payload (e.g. a mesh write) with this device's key.
    pub fn sign(&self, msg: &[u8]) -> Sig {
        self.signing.sign(msg).to_bytes()
    }

    /// Self-sign the board **genesis** — declares this device the founding Admin
    /// and the root of trust. Exactly one genesis per board.
    pub fn genesis(&self) -> TrustEntry {
        let founder = self.id();
        let sig = self.sign(&genesis_msg(&founder)).to_vec();
        TrustEntry::Genesis { founder, sig }
    }

    /// Creator signs a targeted delegation allowing `delegate` to sign `BoundGenesis`
    /// on `board` (gossip topic).
    pub fn delegate_claim(&self, board: &[u8; 32], delegate: DeviceId, nonce: [u8; 16]) -> ClaimDelegation {
        let sig = self.sign(&claim_delegate_msg(board, &delegate, &nonce)).to_vec();
        ClaimDelegation { delegate, nonce, sig }
    }

    /// Sign a creator-bound board root (`BoundGenesis`) scoped to `board`.
    pub fn bound_genesis(&self, board: &[u8; 32], delegation: Option<ClaimDelegation>) -> TrustEntry {
        let founder = self.id();
        let sig = self.sign(&bound_genesis_msg(board, &founder, &delegation)).to_vec();
        TrustEntry::BoundGenesis { founder, delegation, sig }
    }

    /// Grant `device` a role (an Admin action — validated on apply). `nonce`
    /// makes re-grants distinct; callers pass a fresh random one.
    pub fn grant(&self, device: DeviceId, role: Role, nonce: [u8; 16]) -> TrustEntry {
        let by = self.id();
        let sig = self.sign(&grant_msg(&device, role, &by, &nonce)).to_vec();
        TrustEntry::Grant { device, role, by, nonce, sig }
    }

    /// Grant `device` `Role::Drop` scoped to `prefix` (an Admin action — validated on apply).
    /// `prefix` must satisfy [`is_valid_drop_prefix`]; `nonce` makes re-grants distinct.
    pub fn grant_drop(&self, device: DeviceId, prefix: String, nonce: [u8; 16]) -> TrustEntry {
        let by = self.id();
        let sig = self.sign(&grant_drop_msg(&device, &prefix, &by, &nonce)).to_vec();
        TrustEntry::GrantDrop { device, prefix, by, nonce, sig }
    }

    /// Revoke `device` (an Admin action, or a device removing itself).
    pub fn revoke(&self, device: DeviceId, nonce: [u8; 16]) -> TrustEntry {
        let by = self.id();
        let sig = self.sign(&revoke_msg(&device, &by, &nonce)).to_vec();
        TrustEntry::Revoke { device, by, nonce, sig }
    }

    /// Register `cred` as a board passkey conferring `role` (an Admin action —
    /// validated on apply): a device later presenting a fresh assertion from it
    /// joins with no approve click.
    pub fn register_passkey(&self, cred: PasskeyCredential, role: Role, nonce: [u8; 16]) -> TrustEntry {
        let by = self.id();
        let sig = self.sign(&passkey_msg(&cred, role, &by, &nonce)).to_vec();
        TrustEntry::Passkey { cred, role, by, nonce, sig }
    }

    /// Move the board's general-access dial to `mode` (an Admin action — validated on apply).
    /// `clock`: [`TrustLog::next_access_clock`]; `nonce`: fresh random.
    pub fn set_access(&self, mode: AccessMode, clock: u64, nonce: [u8; 16]) -> TrustEntry {
        let by = self.id();
        let sig = self.sign(&access_msg(mode, clock, &by, &nonce)).to_vec();
        TrustEntry::Access { mode, clock, by, nonce, sig }
    }

    /// Set or clear the board's on-demand server (an Admin action — validated on apply).
    /// `board`: gossip topic (`BoardSecret::topic()`); `clock`: [`TrustLog::next_server_clock`]; `nonce`: fresh random.
    pub fn set_server(&self, board: &[u8; 32], server: Option<ServerSpec>, clock: u64, nonce: [u8; 16]) -> TrustEntry {
        let by = self.id();
        let sig = self.sign(&server_msg(board, &server, clock, &by, &nonce)).to_vec();
        TrustEntry::Server { server, clock, by, nonce, sig }
    }
}

/// Verify `sig` by `id` over `msg`. `false` on a bad key, wrong-length, or bad
/// signature. Accepts `&[u8; 64]` (coerces) or a wire `Vec<u8>` slice.
pub fn verify(id: &DeviceId, msg: &[u8], sig: &[u8]) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(id) else { return false };
    let Ok(sig): Result<[u8; 64], _> = sig.try_into() else { return false };
    vk.verify_strict(msg, &Signature::from_bytes(&sig)).is_ok()
}

/// A write authenticated by its author — the wire wrapper that turns the trust
/// log's authority into enforcement. The `payload` is opaque (e.g. a postcard
/// `MeshMsg::Sync`); `author` + `sig` let a receiver prove who wrote it and drop
/// writes from keys the board hasn't authorized. Authorship is unforgeable:
/// claiming someone else's `author` fails [`verify`] (the sig won't match their
/// key), and claiming your own fails the trust-log check.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SignedWrite {
    pub author: DeviceId,
    pub sig: Vec<u8>,
    pub payload: Vec<u8>,
}

impl DeviceKey {
    /// Sign `payload` for authenticated broadcast.
    pub fn sign_write(&self, payload: Vec<u8>) -> SignedWrite {
        let sig = self.sign(&payload).to_vec();
        SignedWrite { author: self.id(), sig, payload }
    }
}

impl SignedWrite {
    /// The payload iff the signature is valid AND `log` authorizes the author —
    /// the check for **member mode** (writes require a trust-log signature).
    /// `None` (dropped) otherwise.
    pub fn verified<'a>(&'a self, log: &TrustLog) -> Option<&'a [u8]> {
        (log.is_authorized(&self.author) && verify(&self.author, &self.payload, &self.sig))
            .then_some(self.payload.as_slice())
    }

    /// Just check authorship (valid signature), ignoring authorization — for
    /// **Anyone-with-link Editor** mode, where writes are gated by epoch-key
    /// possession (sealing) rather than membership. Returns the proven author.
    pub fn author_verified(&self) -> Option<DeviceId> {
        verify(&self.author, &self.payload, &self.sig).then_some(self.author)
    }
}

/// A device's authority on a board.
/// WIRE: carried in TrustEntry::{Grant, Passkey} — variant order is pinned
/// (Admin=0, Member=1, Viewer=2, Drop=3); never reorder.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    /// May grant and revoke devices (and read/write).
    Admin,
    /// May read/write, but not manage membership.
    Member,
    /// May read (receives epoch keys on Restricted boards), but all writes are rejected.
    Viewer,
    /// Create/append-only writer scoped to an assigned prefix (granted only via `TrustEntry::GrantDrop`).
    Drop,
}

impl Role {
    pub const fn can_manage(self) -> bool {
        matches!(self, Role::Admin)
    }

    pub const fn can_edit(self) -> bool {
        matches!(self, Role::Admin | Role::Member)
    }

    pub const fn can_read(self) -> bool {
        matches!(self, Role::Admin | Role::Member | Role::Viewer)
    }

    pub const fn is_viewer(self) -> bool {
        matches!(self, Role::Viewer)
    }

    pub const fn is_drop(self) -> bool {
        matches!(self, Role::Drop)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Member => "member",
            Role::Viewer => "viewer",
            Role::Drop => "drop",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "admin" => Some(Role::Admin),
            "member" => Some(Role::Member),
            "viewer" => Some(Role::Viewer),
            "drop" => Some(Role::Drop),
            _ => None,
        }
    }
}

/// Maximum UTF-8 byte length for a `Role::Drop` prefix.
pub const MAX_DROP_PREFIX_BYTES: usize = 128;

/// Default per-device drop prefix (`"drop-<8-hex>/"`).
pub fn default_drop_prefix(device: &DeviceId) -> String {
    format!("drop-{:02x}{:02x}{:02x}{:02x}/", device[0], device[1], device[2], device[3])
}

/// Whether `prefix` is a valid canonical drop-box directory prefix.
pub fn is_valid_drop_prefix(prefix: &str) -> bool {
    if prefix.is_empty()
        || prefix.len() > MAX_DROP_PREFIX_BYTES
        || !prefix.ends_with('/')
        || prefix.starts_with('/')
        || prefix.contains('\0')
        || prefix.contains('\\')
        || prefix.contains("//")
    {
        return false;
    }
    let body = prefix.trim_end_matches('/');
    if body.is_empty() {
        return false;
    }
    body.split('/').all(|seg| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && seg != ".riftpipe"
            && seg != ".git"
            && !seg.bytes().any(|b| b < 0x20 || b == 0x7f)
    })
}

/// Whether `path` is a valid relative file path strictly inside `prefix`.
pub fn path_matches_drop_prefix(path: &str, prefix: &str) -> bool {
    if !is_valid_drop_prefix(prefix)
        || !path.starts_with(prefix)
        || path.len() <= prefix.len()
        || path.ends_with('/')
        || path.contains('\0')
        || path.contains('\\')
        || path.contains("//")
    {
        return false;
    }
    path[prefix.len()..].split('/').all(|seg| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && !seg.bytes().any(|b| b < 0x20 || b == 0x7f)
    })
}

/// One signed record in the append-only trust log. Serialized (postcard) and
/// replicated like any file; every peer verifies signatures on apply.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum TrustEntry {
    /// The board root: the founding device, self-signed, permanently Admin.
    Genesis { founder: DeviceId, sig: Vec<u8> },
    /// `by` (must be a current Admin) grants `device` the given role.
    Grant { device: DeviceId, role: Role, by: DeviceId, nonce: [u8; 16], sig: Vec<u8> },
    /// `by` (a current Admin, or `device` itself) removes `device`.
    Revoke { device: DeviceId, by: DeviceId, nonce: [u8; 16], sig: Vec<u8> },
    /// `by` (a current Admin) registers a passkey: any device that later presents a
    /// fresh assertion from it, bound to its own id ([`TrustEntry::PasskeyLink`]),
    /// joins as `role` — linking your own devices with no approve click.
    /// APPENDED (protocol v5).
    Passkey { cred: PasskeyCredential, role: Role, by: DeviceId, nonce: [u8; 16], sig: Vec<u8> },
    /// `device` joins vouched for by the registered passkey `cred_id`: `assertion`'s
    /// challenge is [`passkey_link_challenge`]`(board, founder, device, nonce)`. Verified
    /// offline against the registered public key; the passkey is the authority (no
    /// device signature). APPENDED (protocol v5).
    PasskeyLink { device: DeviceId, cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
    /// `by` (must be an Admin) moves the board's general-access dial to `mode`. Among applied
    /// entries whose signer is an Admin *right now*, the one with the largest
    /// `(clock, by, nonce)` wins, so two Admins changing it at the same moment converge on the
    /// same setting everywhere, and revoking a signer drops its settings whatever the arrival
    /// order; `clock` is the winner's + 1 ([`TrustLog::next_access_clock`]; `u64::MAX` is
    /// rejected). A board with a founder but no winning `Access` entry is Restricted (today's
    /// claimed-board behaviour, unchanged). APPENDED (protocol v7).
    Access { mode: AccessMode, clock: u64, by: DeviceId, nonce: [u8; 16], sig: Vec<u8> },
    /// Creator-bound board root (protocol v8, APPENDED at index 6).
    BoundGenesis { founder: DeviceId, delegation: Option<ClaimDelegation>, sig: Vec<u8> },
    /// `by` (must be a current Admin) sets or clears the board's on-demand server. Among applied
    /// entries whose signer is an Admin *right now*, the one with the largest `(clock, by, nonce)`
    /// wins; `clock` is [`TrustLog::next_server_clock`] (`u64::MAX` is rejected). APPENDED (protocol v9, index 7).
    Server { server: Option<ServerSpec>, clock: u64, by: DeviceId, nonce: [u8; 16], sig: Vec<u8> },
    /// `by` (must be a current Admin) grants `device` `Role::Drop` scoped to `prefix`
    /// (validated via [`is_valid_drop_prefix`]). APPENDED (index 8).
    GrantDrop { device: DeviceId, prefix: String, by: DeviceId, nonce: [u8; 16], sig: Vec<u8> },
}

pub const MAX_SERVER_URL_LEN: usize = 256;
pub const MAX_PENDING_SERVER: usize = 64;
pub const MAX_PENDING_SERVER_PER_SIGNER: usize = 4;

fn is_denied_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.octets()[0] == 0
        || ip.octets()[0] >= 240
}

fn is_denied_ipv6(ip: Ipv6Addr) -> bool {
    let seg = ip.segments();
    if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
        return true;
    }
    // ULA (fc00::/7), link-local (fe80::/10), deprecated site-local (fec0::/10).
    if (seg[0] & 0xfe00) == 0xfc00 || (seg[0] & 0xffc0) == 0xfe80 || (seg[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // NAT64 well-known (64:ff9b::/96) and local-use (64:ff9b:1::/48) prefixes.
    if seg[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] || seg[..3] == [0x0064, 0xff9b, 0x0001] {
        return true;
    }
    // IPv4-translated (::ffff:0:0:0/96).
    if seg[..6] == [0, 0, 0, 0, 0xffff, 0] {
        return true;
    }
    // IPv4-mapped IPv6 (::ffff:0:0/96) and IPv4-compatible (::/96).
    if seg[..6] == [0, 0, 0, 0, 0, 0xffff] || seg[..6] == [0, 0, 0, 0, 0, 0] {
        let v4 = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        );
        return is_denied_ipv4(v4);
    }
    false
}
/// Whether an IP address falls in the SSRF deny-list (loopback, private, link-local,
/// unspecified, multicast, broadcast, ULA, NAT64, or IPv4-mapped/translated private).
pub fn is_denied_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_denied_ipv4(v4),
        std::net::IpAddr::V6(v6) => is_denied_ipv6(v6),
    }
}

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn looks_numeric_or_hex_label(label: &str) -> bool {
    label.bytes().all(|b| b.is_ascii_digit())
        || label
            .strip_prefix("0x")
            .or_else(|| label.strip_prefix("0X"))
            .is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Validate a server wake or head base URL with strict SSRF defenses.
pub fn validate_server_url(raw: &str, allow_dev: bool) -> bool {
    if raw.is_empty() || raw.len() > MAX_SERVER_URL_LEN || !raw.is_ascii() {
        return false;
    }
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }
    if raw.contains(['@', '?', '#', '\\']) {
        return false;
    }
    let (is_http, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (false, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (true, r)
    } else {
        return false;
    };
    if is_http && !allow_dev {
        return false;
    }
    let (authority, _path) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() || authority.contains('%') {
        return false;
    }
    if authority.starts_with('[') {
        let Some(end) = authority.find(']') else { return false };
        let inner = &authority[1..end];
        let port_part = &authority[end + 1..];
        if !port_part.is_empty() {
            let Some(p) = port_part.strip_prefix(':') else { return false };
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || !matches!(p.parse::<u16>(), Ok(n) if n > 0) {
                return false;
            }
        }
        let Ok(v6) = inner.parse::<Ipv6Addr>() else { return false };
        if is_http {
            return v6 == Ipv6Addr::LOCALHOST;
        }
        return allow_dev || !is_denied_ipv6(v6);
    }
    if authority.contains(['[', ']']) {
        return false;
    }
    let host = match authority.split_once(':') {
        Some((h, p)) => {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || !matches!(p.parse::<u16>(), Ok(n) if n > 0) {
                return false;
            }
            h
        }
        None => authority,
    };
    if host.is_empty() {
        return false;
    }
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        if is_http {
            return v4 == Ipv4Addr::LOCALHOST;
        }
        return allow_dev || !is_denied_ipv4(v4);
    }
    if host.ends_with("..") {
        return false;
    }
    let trimmed = host.strip_suffix('.').unwrap_or(host);
    if trimmed.is_empty() {
        return false;
    }
    let labels: Vec<&str> = trimmed.split('.').collect();
    if !labels.iter().all(|l| is_valid_dns_label(l)) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if is_http {
        return lower == "localhost";
    }
    if !allow_dev {
        if labels.len() < 2 {
            return false;
        }
        if lower == "localhost"
            || lower.ends_with(".localhost")
            || lower.ends_with(".local")
            || lower.ends_with(".internal")
        {
            return false;
        }
        if let Some(last) = labels.last() {
            if looks_numeric_or_hex_label(last) {
                return false;
            }
        }
    }
    true
}

/// On-demand board server specification published by an Admin in [`TrustEntry::Server`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ServerSpec {
    pub wake_url: String,
    pub head_base_url: Option<String>,
    pub endpoint_id: [u8; 32],
    pub device_id: DeviceId,
}

impl ServerSpec {
    pub fn validate_urls(&self, allow_dev: bool) -> bool {
        validate_server_url(&self.wake_url, allow_dev)
            && self.head_base_url.as_deref().is_none_or(|u| validate_server_url(u, allow_dev))
    }
}
/// A board's trust-root binding: its gossip topic and, for v2 boards, the creating device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardBinding {
    pub topic: [u8; 32],
    pub creator: Option<DeviceId>,
}

impl BoardBinding {
    pub fn legacy(topic: [u8; 32]) -> Self {
        Self { topic, creator: None }
    }
    pub fn creator_bound(topic: [u8; 32], creator: DeviceId) -> Self {
        Self { topic, creator: Some(creator) }
    }
    pub fn from_secret(secret: &crate::security::crypto::BoardSecret) -> Self {
        Self { topic: secret.topic(), creator: secret.creator() }
    }
}

const CLAIM_DELEGATE_TOKEN_PREFIX: &str = "d1.";
const MAX_CLAIM_DELEGATE_TOKEN_LEN: usize = 1024;

/// Creator-signed delegation allowing one target device to sign `BoundGenesis`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ClaimDelegation {
    pub delegate: DeviceId,
    pub nonce: [u8; 16],
    pub sig: Vec<u8>,
}

impl ClaimDelegation {
    /// Verify that `creator` signed this delegation for `board` and `self.delegate`.
    pub fn verify(&self, board: &[u8; 32], creator: &DeviceId) -> bool {
        verify(creator, &claim_delegate_msg(board, &self.delegate, &self.nonce), &self.sig)
    }

    /// Offline pasteable token (`d1.<base64url>`).
    pub fn encode_token(&self) -> String {
        let bytes = postcard::to_allocvec(self).expect("encode");
        format!("{CLAIM_DELEGATE_TOKEN_PREFIX}{}", data_encoding::BASE64URL_NOPAD.encode(&bytes))
    }

    /// Decode an offline `d1.` delegation token, rejecting oversize or trailing-byte inputs.
    pub fn decode_token(s: &str) -> Option<Self> {
        if s.len() > MAX_CLAIM_DELEGATE_TOKEN_LEN {
            return None;
        }
        let body = s.strip_prefix(CLAIM_DELEGATE_TOKEN_PREFIX)?;
        let bytes = data_encoding::BASE64URL_NOPAD.decode(body.as_bytes()).ok()?;
        let (d, rem): (Self, &[u8]) = postcard::take_from_bytes(&bytes).ok()?;
        rem.is_empty().then_some(d)
    }
}

// Domain-separated to-be-signed payloads (postcard, so field order is fixed).
fn genesis_msg(founder: &DeviceId) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-genesis-v1", founder)).expect("encode")
}
fn claim_delegate_msg(board: &[u8; 32], delegate: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-claim-delegate-v1", board, delegate, nonce)).expect("encode")
}
fn bound_genesis_msg(board: &[u8; 32], founder: &DeviceId, delegation: &Option<ClaimDelegation>) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-bound-genesis-v1", board, founder, delegation)).expect("encode")
}
fn grant_msg(device: &DeviceId, role: Role, by: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-grant-v1", device, role, by, nonce)).expect("encode")
}
fn grant_drop_msg(device: &DeviceId, prefix: &str, by: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-grant-drop-v1", device, prefix, by, nonce)).expect("encode")
}
fn revoke_msg(device: &DeviceId, by: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-revoke-v1", device, by, nonce)).expect("encode")
}
fn passkey_msg(cred: &PasskeyCredential, role: Role, by: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-passkey-v1", cred, role, by, nonce)).expect("encode")
}
fn access_msg(mode: AccessMode, clock: u64, by: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-access-v1", mode, clock, by, nonce)).expect("encode")
}
fn server_msg(board: &[u8; 32], server: &Option<ServerSpec>, clock: u64, by: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-server-v1", board, server, clock, by, nonce)).expect("encode")
}
/// The WebAuthn challenge a passkey signs to link `device` into `board` (its gossip
/// topic, see [`TrustLog::set_board`]) founded by `founder`. The board scopes it to
/// one board — even across boards with the same founder and passkey; `nonce` makes
/// each link distinct.
pub fn passkey_link_challenge(board: &[u8; 32], founder: &DeviceId, device: &DeviceId, nonce: &[u8; 16]) -> [u8; 32] {
    let msg = postcard::to_allocvec(&("riftpipe-passkey-link-v1", board, founder, device, nonce)).expect("encode");
    *blake3::hash(&msg).as_bytes()
}

/// Verify a signed revoke's shape and signer, independently of current board roles.
pub(crate) fn valid_signed_revoke(entry: &TrustEntry, signer: &DeviceId, target: &DeviceId) -> bool {
    matches!(entry, TrustEntry::Revoke { device, by, nonce, sig }
        if device == target && by == signer && verify(by, &revoke_msg(device, by, nonce), sig))
}

/// A dedup id for an entry. Device-signed entries: the hash of their Ed25519
/// signature (unique, and not malleable under `verify_strict`). A `PasskeyLink`:
/// what it says — `(device, cred_id, nonce)` — never its signature bytes: an ES256
/// signature is malleable (`(r, s)` and `(r, n−s)` both verify), so a
/// signature-keyed id would let a removed device re-apply its own old link as a
/// "new" entry.
pub(crate) fn entry_id(e: &TrustEntry) -> [u8; 32] {
    match e {
        TrustEntry::Genesis { sig, .. }
        | TrustEntry::BoundGenesis { sig, .. }
        | TrustEntry::Grant { sig, .. }
        | TrustEntry::Revoke { sig, .. }
        | TrustEntry::Passkey { sig, .. }
        | TrustEntry::Access { sig, .. }
        | TrustEntry::Server { sig, .. }
        | TrustEntry::GrantDrop { sig, .. } => *blake3::hash(sig).as_bytes(),
        TrustEntry::PasskeyLink { device, cred_id, nonce, .. } => {
            let msg = postcard::to_allocvec(&("riftpipe-passkey-link-id", device, cred_id, nonce)).expect("encode");
            *blake3::hash(&msg).as_bytes()
        }
    }
}

enum Outcome {
    /// Valid and applied to the authorized set.
    Applied,
    /// Signature is valid but a prerequisite is missing (e.g. the granter isn't
    /// known yet) — buffer and retry when more entries arrive.
    Deferred,
    /// Invalid (bad signature, unauthorized granter, protected target) — drop.
    Rejected,
}


/// A passkey registered by an Admin — kept out of the public API; exposed via
/// [`TrustLog::passkeys`].
#[derive(Clone, Debug)]
struct RegisteredPasskey {
    cred: PasskeyCredential,
    role: Role,
    by: DeviceId,
}
/// How many not-yet-applicable `PasskeyLink`s a [`TrustLog`] buffers. They're free to
/// forge (one naming an unknown credential defers unchecked), so the buffer is
/// capped; a genuine link dropped here comes back in a neighbor's catch-up.
const MAX_PENDING_PASSKEY_LINKS: usize = 64;
/// How many not-yet-applicable `Access` entries a [`TrustLog`] buffers: any identity
/// (a link-holder's too) can sign them, and one whose signer isn't an Admin defers.
const MAX_PENDING_ACCESS: usize = 64;
/// How many not-yet-applicable `Genesis` / `BoundGenesis` entries a [`TrustLog`] buffers before [`TrustLog::set_board`].
const MAX_PENDING_GENESIS: usize = 8;

/// One applied `TrustEntry::Access`: it counts toward [`TrustLog::access`] only while
/// its signer is an Admin.
#[derive(Clone, Debug)]
struct AccessSetting {
    clock: u64,
    by: DeviceId,
    nonce: [u8; 16],
    mode: AccessMode,
    entry: TrustEntry,
}

#[derive(Clone, Debug)]
struct ServerSetting {
    clock: u64,
    by: DeviceId,
    nonce: [u8; 16],
    server: Option<ServerSpec>,
}

/// The authorized device set for one board, built from [`TrustEntry`]s.
#[derive(Default)]
pub struct TrustLog {
    /// The board binding (gossip topic and optional creator) — what `BoundGenesis` and
    /// `PasskeyLink` are scoped to. `None` until [`TrustLog::set_board`].
    board: Option<BoardBinding>,
    founder: Option<DeviceId>,
    roles: HashMap<DeviceId, Role>,
    /// Assigned drop prefix for each `Role::Drop` device.
    drop_prefixes: HashMap<DeviceId, String>,
    /// Entries whose signature checked out but that couldn't apply yet.
    pending: Vec<TrustEntry>,
    /// Deferred `TrustEntry::Server` entries awaiting `board` or Admin signer grant.
    pending_server: Vec<TrustEntry>,
    /// Entries out of `pending` that applied since the last [`TrustLog::take_newly_applied`].
    drained: Vec<TrustEntry>,
    /// Dedup — entry ids already applied (idempotent replay).
    applied: HashSet<[u8; 32]>,
    /// Devices removed by an applied Revoke (cleared by a later re-grant).
    revoked: HashSet<DeviceId>,
    /// Passkeys registered on this board, keyed by credential id.
    passkeys: HashMap<Vec<u8>, RegisteredPasskey>,
    /// Every applied `Access` entry; the winner is recomputed against the current roles
    /// ([`TrustLog::access`]), so revoking a signer drops its settings in any arrival order.
    access: Vec<AccessSetting>,
    /// Every applied `Server` entry; the winner is recomputed against current Admin roles.
    server_entries: Vec<ServerSetting>,
    /// Allow loopback/dev URLs (`http://localhost`, private IPs) in tests and local dev.
    allow_dev_urls: bool,
}

impl TrustLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind this log to its board: the gossip topic `H(secret)`, which every peer of
    /// the board derives identically. A passkey link's challenge includes it, so a
    /// link made for one board never applies on another — even one with the same
    /// founder and passkey. `PasskeyLink`s wait (deferred) until this is set.
    pub fn set_board(&mut self, board: BoardBinding) {
        self.board = Some(board);
        self.drain_pending();
    }

    /// This log's board binding, if set via [`TrustLog::set_board`].
    pub fn binding(&self) -> Option<BoardBinding> {
        self.board
    }

    /// Is `id` currently authorized (any role)?
    pub fn is_authorized(&self, id: &DeviceId) -> bool {
        self.roles.contains_key(id)
    }

    /// `id`'s current role, if authorized.
    pub fn role(&self, id: &DeviceId) -> Option<Role> {
        self.roles.get(id).copied()
    }

    /// `id`'s assigned drop prefix, if `id` currently holds `Role::Drop`.
    pub fn drop_prefix(&self, id: &DeviceId) -> Option<&str> {
        (self.role(id) == Some(Role::Drop))
            .then(|| self.drop_prefixes.get(id).map(String::as_str))
            .flatten()
    }

    /// Whether `id` may perform full edits (`Admin` or `Member`).
    pub fn can_edit(&self, id: &DeviceId) -> bool {
        self.role(id).is_some_and(Role::can_edit)
    }

    /// Whether `id` may read board content (`Admin`, `Member`, or `Viewer`).
    pub fn can_read(&self, id: &DeviceId) -> bool {
        self.role(id).is_some_and(Role::can_read)
    }

    /// The founding device, once a genesis has been applied.
    pub fn founder(&self) -> Option<DeviceId> {
        self.founder
    }

    /// All authorized devices with their roles, sorted by id for stable output.
    pub fn devices(&self) -> Vec<(DeviceId, Role)> {
        let mut v: Vec<_> = self.roles.iter().map(|(id, r)| (*id, *r)).collect();
        v.sort_by_key(|(id, _)| *id);
        v
    }

    /// Was `id` removed by an applied Revoke (and not re-granted since)? Distinct from
    /// "not authorized": a device whose grant simply hasn't arrived yet is NOT revoked.
    pub fn is_revoked(&self, id: &DeviceId) -> bool {
        self.revoked.contains(id)
    }

    /// The winning `Access` entry: the largest `(clock, by, nonce)` among applied ones
    /// whose signer is an Admin right now.
    fn access_winner(&self) -> Option<&AccessSetting> {
        self.access
            .iter()
            .filter(|a| self.role(&a.by) == Some(Role::Admin))
            .max_by_key(|a| (a.clock, a.by, a.nonce))
    }

    /// The board's current general-access setting: the winning `Access` entry signed by
    /// a current Admin, if any.
    pub fn access(&self) -> Option<AccessMode> {
        self.access_winner().map(|a| a.mode)
    }

    /// The winning `Access` entry itself (what a peer re-sends to repair one that missed it).
    pub fn winning_access(&self) -> Option<&TrustEntry> {
        self.access_winner().map(|a| &a.entry)
    }

    /// The clock for a new `Access` entry: one past the winning one (1 if none). `None`
    /// once the winner's clock is exhausted (`u64::MAX - 1`): only revoking the Admin
    /// that signed it frees the dial.
    pub fn next_access_clock(&self) -> Option<u64> {
        match self.access_winner() {
            None => Some(1),
            Some(a) => Some(a.clock.saturating_add(1)).filter(|c| *c < u64::MAX),
        }
    }
    /// Allow loopback/dev server URLs (`http://localhost`, private IPs) during tests and local dev.
    pub fn set_allow_dev_urls(&mut self, allow: bool) {
        self.allow_dev_urls = allow;
    }

    /// Whether loopback/dev server URLs are currently permitted.
    pub fn allow_dev_urls(&self) -> bool {
        self.allow_dev_urls
    }

    fn server_winner(&self) -> Option<&ServerSetting> {
        self.server_entries
            .iter()
            .filter(|s| self.role(&s.by) == Some(Role::Admin))
            .max_by_key(|s| (s.clock, s.by, s.nonce))
    }

    /// The board's active on-demand server: the highest `(clock, by, nonce)` among applied
    /// `TrustEntry::Server` entries whose signer is currently an Admin, provided the winning
    /// server's `device_id` is still authorized.
    pub fn server(&self) -> Option<&ServerSpec> {
        let spec = self.server_winner()?.server.as_ref()?;
        self.is_authorized(&spec.device_id).then_some(spec)
    }

    /// Next clock for a new `TrustEntry::Server` (one past the winning clock, saturated below `u64::MAX`).
    pub fn next_server_clock(&self) -> u64 {
        match self.server_winner() {
            None => 1,
            Some(s) => s.clock.saturating_add(1).min(u64::MAX - 1),
        }
    }

    /// Sorted `entry_id`s of all applied entries (excluding pending buffers), for `core::head`.
    pub fn applied_entry_ids(&self) -> Vec<[u8; 32]> {
        let mut ids: Vec<[u8; 32]> = self.applied.iter().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Entries that applied out of the buffer (their signer became known) since the
    /// last call — callers that store and re-send only applied entries add these.
    pub fn take_newly_applied(&mut self) -> Vec<TrustEntry> {
        std::mem::take(&mut self.drained)
    }

    /// Passkeys registered on this board with the role each confers, sorted by credential id.
    pub fn passkeys(&self) -> Vec<(PasskeyCredential, Role)> {
        let mut v: Vec<_> = self.passkeys.values().map(|r| (r.cred.clone(), r.role)).collect();
        v.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        v
    }

    /// Has `entry` — or an equivalent re-encoding of it (a passkey link carrying
    /// the other valid ECDSA signature) — already been applied? Callers that
    /// store and re-send entries skip these.
    pub fn holds(&self, entry: &TrustEntry) -> bool {
        self.applied.contains(&entry_id(entry))
    }

    /// Registered passkeys that can link a device right now — their registrant is
    /// still an Admin — sorted by credential id.
    pub fn linking_passkeys(&self) -> Vec<PasskeyCredential> {
        let mut v: Vec<_> = self
            .passkeys
            .values()
            .filter(|r| self.role(&r.by) == Some(Role::Admin))
            .map(|r| r.cred.clone())
            .collect();
        v.sort_by(|a, b| a.id.cmp(&b.id));
        v
    }

    /// Ingest one entry. Returns `true` if it is (now) applied. Invalid entries
    /// return `false`; validly-signed-but-not-yet-applicable ones are buffered
    /// and may apply later (also `false` for now). Idempotent on replays.
    pub fn apply(&mut self, entry: TrustEntry) -> bool {
        let id = entry_id(&entry);
        if self.applied.contains(&id) {
            return true;
        }
        match self.try_apply(&entry) {
            Outcome::Applied => {
                self.applied.insert(id);
                self.drain_pending();
                true
            }
            Outcome::Deferred => {
                if let TrustEntry::Server { by, .. } = &entry {
                    if self.pending_server.len() >= MAX_PENDING_SERVER
                        || self.pending_server.iter().any(|e| entry_id(e) == id)
                        || self
                            .pending_server
                            .iter()
                            .filter(|e| matches!(e, TrustEntry::Server { by: b, .. } if b == by))
                            .count()
                            >= MAX_PENDING_SERVER_PER_SIGNER
                    {
                        return false;
                    }
                    self.pending_server.push(entry);
                    return false;
                }
                let is_genesis = |e: &TrustEntry| matches!(e, TrustEntry::Genesis { .. } | TrustEntry::BoundGenesis { .. });
                if is_genesis(&entry) && self.pending.iter().filter(|e| is_genesis(e)).count() >= MAX_PENDING_GENESIS {
                    return false;
                }
                let is_link = |e: &TrustEntry| matches!(e, TrustEntry::PasskeyLink { .. });
                if is_link(&entry) && self.pending.iter().filter(|e| is_link(e)).count() >= MAX_PENDING_PASSKEY_LINKS {
                    return false;
                }
                let is_access = |e: &TrustEntry| matches!(e, TrustEntry::Access { .. });
                if is_access(&entry) && self.pending.iter().filter(|e| is_access(e)).count() >= MAX_PENDING_ACCESS {
                    return false;
                }
                self.pending.push(entry);
                false
            }
            Outcome::Rejected => false,
        }
    }

    /// Retry buffered entries until a full pass applies nothing new — so an
    /// out-of-order grant lands as soon as its granter becomes known.
    fn drain_pending(&mut self) {
        loop {
            let mut progressed = false;
            for e in std::mem::take(&mut self.pending) {
                let id = entry_id(&e);
                if self.applied.contains(&id) {
                    continue;
                }
                match self.try_apply(&e) {
                    Outcome::Applied => {
                        self.applied.insert(id);
                        self.drained.push(e);
                        progressed = true;
                    }
                    Outcome::Deferred => self.pending.push(e),
                    Outcome::Rejected => {}
                }
            }
            for e in std::mem::take(&mut self.pending_server) {
                let id = entry_id(&e);
                if self.applied.contains(&id) {
                    continue;
                }
                match self.try_apply(&e) {
                    Outcome::Applied => {
                        self.applied.insert(id);
                        self.drained.push(e);
                        progressed = true;
                    }
                    Outcome::Deferred => self.pending_server.push(e),
                    Outcome::Rejected => {}
                }
            }
            if !progressed {
                break;
            }
        }
    }

    /// Validate + apply a single entry against the current set (no buffering).
    fn try_apply(&mut self, entry: &TrustEntry) -> Outcome {
        match entry {
            TrustEntry::Genesis { founder, sig } => {
                if !verify(founder, &genesis_msg(founder), sig) {
                    return Outcome::Rejected;
                }
                let Some(binding) = self.board else {
                    return Outcome::Deferred;
                };
                // Creator-bound boards reject legacy Genesis; exactly one genesis per board.
                if binding.creator.is_some() || self.founder.is_some() {
                    return Outcome::Rejected;
                }
                self.founder = Some(*founder);
                self.roles.insert(*founder, Role::Admin);
                Outcome::Applied
            }
            TrustEntry::BoundGenesis { founder, delegation, sig } => {
                let Some(binding) = self.board else {
                    return Outcome::Deferred;
                };
                let Some(creator) = binding.creator else {
                    return Outcome::Rejected;
                };
                if self.founder.is_some() {
                    return Outcome::Rejected;
                }
                if !verify(founder, &bound_genesis_msg(&binding.topic, founder, delegation), sig) {
                    return Outcome::Rejected;
                }
                let authorized = match delegation {
                    None => *founder == creator,
                    Some(d) => d.delegate == *founder && d.verify(&binding.topic, &creator),
                };
                if !authorized {
                    return Outcome::Rejected;
                }
                self.founder = Some(*founder);
                self.roles.insert(*founder, Role::Admin);
                Outcome::Applied
            }
            TrustEntry::Grant { device, role, by, nonce, sig } => {
                // `Role::Drop` can only be minted via `TrustEntry::GrantDrop` with a validated prefix.
                if *role == Role::Drop || !verify(by, &grant_msg(device, *role, by, nonce), sig) {
                    return Outcome::Rejected;
                }
                // The founder is permanently Admin — a grant targeting it is a no-op.
                if self.founder == Some(*device) {
                    return Outcome::Applied;
                }
                match self.role(by) {
                    Some(Role::Admin) => {
                        self.roles.insert(*device, *role);
                        self.drop_prefixes.remove(device);
                        self.revoked.remove(device);
                        Outcome::Applied
                    }
                    // Granter not (yet) a known Admin: its own grant may still
                    // arrive — defer. (A Member granter will simply never apply.)
                    _ => Outcome::Deferred,
                }
            }
            TrustEntry::Revoke { device, by, nonce, sig } => {
                if !verify(by, &revoke_msg(device, by, nonce), sig) {
                    return Outcome::Rejected;
                }
                // The founder can't be revoked (prevents locking out the root).
                if self.founder == Some(*device) {
                    return Outcome::Rejected;
                }
                let by_is_admin = self.role(by) == Some(Role::Admin);
                let self_leave = by == device;
                if by_is_admin || self_leave {
                    self.roles.remove(device);
                    self.drop_prefixes.remove(device);
                    self.revoked.insert(*device);
                    Outcome::Applied
                } else {
                    // `by` might be an admin we don't know yet, or a Member (never
                    // authorized to revoke). Defer; a Member's revoke never applies.
                    Outcome::Deferred
                }
            }
            TrustEntry::Passkey { cred, role, by, nonce, sig } => {
                if *role == Role::Drop
                    || !verify(by, &passkey_msg(cred, *role, by, nonce), sig)
                    || !cred.is_well_formed()
                {
                    return Outcome::Rejected;
                }
                match self.role(by) {
                    Some(Role::Admin) => {
                        // First registration of a credential id wins; a re-registration is a no-op.
                        self.passkeys
                            .entry(cred.id.clone())
                            .or_insert(RegisteredPasskey { cred: cred.clone(), role: *role, by: *by });
                        Outcome::Applied
                    }
                    _ => Outcome::Deferred,
                }
            }
            TrustEntry::PasskeyLink { device, cred_id, nonce, assertion } => {
                // Needs the board and genesis (binding scope) and the registration — may arrive later.
                let (Some(binding), Some(founder), Some(reg)) = (self.board, self.founder, self.passkeys.get(cred_id)) else {
                    return Outcome::Deferred;
                };
                // A passkey speaks only while its registrant is still an Admin. Checked
                // before the (costlier) P-256 verify: a deferred link is retried on
                // every drain.
                if self.role(&reg.by) != Some(Role::Admin) {
                    return Outcome::Deferred;
                }
                if !reg.cred.verify(assertion, &passkey_link_challenge(&binding.topic, &founder, device, nonce)) {
                    return Outcome::Rejected;
                }
                let role = reg.role;
                if self.founder == Some(*device) {
                    return Outcome::Applied;
                }
                self.roles.insert(*device, role);
                self.drop_prefixes.remove(device);
                self.revoked.remove(device);
                Outcome::Applied
            }
            TrustEntry::Access { mode, clock, by, nonce, sig } => {
                // `u64::MAX` leaves no clock to out-bid it with: never accepted.
                if *clock == u64::MAX || !verify(by, &access_msg(*mode, *clock, by, nonce), sig) {
                    return Outcome::Rejected;
                }
                match self.role(by) {
                    Some(Role::Admin) => {
                        self.access.push(AccessSetting {
                            clock: *clock,
                            by: *by,
                            nonce: *nonce,
                            mode: *mode,
                            entry: entry.clone(),
                        });
                        Outcome::Applied
                    }
                    _ => Outcome::Deferred,
                }
            }
            TrustEntry::Server { server, clock, by, nonce, sig } => {
                if *clock == u64::MAX {
                    return Outcome::Rejected;
                }
                if let Some(spec) = server {
                    if !spec.validate_urls(self.allow_dev_urls) {
                        return Outcome::Rejected;
                    }
                }
                let Some(binding) = self.board else {
                    return Outcome::Deferred;
                };
                if !verify(by, &server_msg(&binding.topic, server, *clock, by, nonce), sig) {
                    return Outcome::Rejected;
                }
                match self.role(by) {
                    Some(Role::Admin) => {
                        self.server_entries.push(ServerSetting {
                            clock: *clock,
                            by: *by,
                            nonce: *nonce,
                            server: server.clone(),
                        });
                        Outcome::Applied
                    }
                    _ => Outcome::Deferred,
                }
            }
            TrustEntry::GrantDrop { device, prefix, by, nonce, sig } => {
                if !is_valid_drop_prefix(prefix)
                    || self.founder == Some(*device)
                    || !verify(by, &grant_drop_msg(device, prefix, by, nonce), sig)
                {
                    return Outcome::Rejected;
                }
                match self.role(by) {
                    Some(Role::Admin) => {
                        self.roles.insert(*device, Role::Drop);
                        self.drop_prefixes.insert(*device, prefix.clone());
                        self.revoked.remove(device);
                        Outcome::Applied
                    }
                    _ => Outcome::Deferred,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nonce(n: u8) -> [u8; 16] {
        [n; 16]
    }
    fn legacy_log() -> TrustLog {
        let mut log = TrustLog::new();
        log.set_board(BoardBinding::legacy([0; 32]));
        log
    }

    #[test]
    fn genesis_authorizes_founder_as_admin() {
        let founder = DeviceKey::generate();
        let mut log = legacy_log();
        assert!(log.apply(founder.genesis()));
        assert_eq!(log.role(&founder.id()), Some(Role::Admin));
        assert_eq!(log.founder(), Some(founder.id()));
    }

    #[test]
    fn admin_grant_authorizes_new_device() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        assert!(log.apply(founder.grant(phone.id(), Role::Member, nonce(1))));
        assert_eq!(log.role(&phone.id()), Some(Role::Member));
    }

    #[test]
    fn a_member_cannot_grant_or_revoke() {
        let founder = DeviceKey::generate();
        let member = DeviceKey::generate();
        let outsider = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(member.id(), Role::Member, nonce(1)));

        // A Member granting a third device: never authorized.
        assert!(!log.apply(member.grant(outsider.id(), Role::Member, nonce(2))));
        assert!(!log.is_authorized(&outsider.id()));

        // A Member revoking another device: never applies.
        assert!(!log.apply(member.revoke(founder.id(), nonce(3))));
        assert!(log.is_authorized(&founder.id()));
    }

    #[test]
    fn admin_grant_lets_the_new_admin_link_further() {
        // Founder → laptop (Admin); laptop links phone — the transitive
        // "link my own devices" case.
        let founder = DeviceKey::generate();
        let laptop = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(laptop.id(), Role::Admin, nonce(1)));
        assert!(log.apply(laptop.grant(phone.id(), Role::Member, nonce(2))));
        assert_eq!(log.role(&phone.id()), Some(Role::Member));
    }

    #[test]
    fn unauthorized_grant_is_rejected() {
        let founder = DeviceKey::generate();
        let attacker = DeviceKey::generate();
        let victim = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        // A random key grants itself power: not applied (its grant never validates).
        assert!(!log.apply(attacker.grant(victim.id(), Role::Admin, nonce(1))));
        assert!(!log.is_authorized(&victim.id()));
    }

    #[test]
    fn out_of_order_entries_resolve_to_fixpoint() {
        // Deliver grants BEFORE the genesis + granter they depend on; the buffer
        // must re-drain and authorize everyone once prerequisites land.
        let founder = DeviceKey::generate();
        let laptop = DeviceKey::generate();
        let phone = DeviceKey::generate();

        let g_phone = laptop.grant(phone.id(), Role::Member, nonce(2)); // needs laptop
        let g_laptop = founder.grant(laptop.id(), Role::Admin, nonce(1)); // needs founder
        let genesis = founder.genesis();

        let mut log = legacy_log();
        assert!(!log.apply(g_phone)); // deferred (laptop unknown)
        assert!(!log.apply(g_laptop)); // deferred (founder unknown)
        assert!(log.apply(genesis)); // unlocks the cascade

        assert_eq!(log.role(&laptop.id()), Some(Role::Admin));
        assert_eq!(log.role(&phone.id()), Some(Role::Member), "buffered grant applied on drain");
    }

    #[test]
    fn revoke_removes_a_device_and_self_leave_works() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let tablet = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(phone.id(), Role::Member, nonce(1)));
        log.apply(founder.grant(tablet.id(), Role::Member, nonce(2)));

        // Admin revokes a lost phone.
        assert!(log.apply(founder.revoke(phone.id(), nonce(3))));
        assert!(!log.is_authorized(&phone.id()));

        // A device removes itself.
        assert!(log.apply(tablet.revoke(tablet.id(), nonce(4))));
        assert!(!log.is_authorized(&tablet.id()));
    }

    #[test]
    fn the_founder_cannot_be_revoked() {
        let founder = DeviceKey::generate();
        let admin2 = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(admin2.id(), Role::Admin, nonce(1)));
        // Even another Admin can't lock out the root.
        assert!(!log.apply(admin2.revoke(founder.id(), nonce(2))));
        assert!(log.is_authorized(&founder.id()));
    }

    #[test]
    fn tampered_entry_is_rejected() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        let mut g = founder.grant(phone.id(), Role::Member, nonce(1));
        if let TrustEntry::Grant { sig, .. } = &mut g {
            sig[0] ^= 0x01; // flip a signature bit
        }
        assert!(!log.apply(g));
        assert!(!log.is_authorized(&phone.id()));
    }

    #[test]
    fn recovery_key_is_just_an_admin_device() {
        // At setup the founder registers an offline recovery key as an Admin.
        // Later, with all normal devices lost, the recovery key links a new one.
        let founder = DeviceKey::generate();
        let recovery = DeviceKey::generate();
        let new_device = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(recovery.id(), Role::Admin, nonce(1)));

        // "lost all devices" — the recovery key re-provisions.
        assert!(log.apply(recovery.grant(new_device.id(), Role::Admin, nonce(2))));
        assert_eq!(log.role(&new_device.id()), Some(Role::Admin));
    }

    #[test]
    fn apply_is_idempotent_and_a_second_genesis_is_ignored() {
        let founder = DeviceKey::generate();
        let other = DeviceKey::generate();
        let mut log = legacy_log();
        let g = founder.genesis();
        assert!(log.apply(g.clone()));
        assert!(log.apply(g), "replaying the same entry is a no-op that still reports applied");
        // A competing genesis from a different device is ignored.
        assert!(!log.apply(other.genesis()));
        assert_eq!(log.founder(), Some(founder.id()));
        assert!(!log.is_authorized(&other.id()));
    }

    #[test]
    fn sign_and_verify_roundtrip() {
        let key = DeviceKey::generate();
        let sig = key.sign(b"a mesh write");
        assert!(verify(&key.id(), b"a mesh write", &sig));
        assert!(!verify(&key.id(), b"tampered", &sig));
        let other = DeviceKey::generate();
        assert!(!verify(&other.id(), b"a mesh write", &sig), "wrong signer rejected");
    }

    #[test]
    fn persisted_seed_reconstructs_the_same_identity() {
        let key = DeviceKey::generate();
        let restored = DeviceKey::from_seed(&key.seed());
        assert_eq!(key.id(), restored.id());
        let sig = restored.sign(b"x");
        assert!(verify(&key.id(), b"x", &sig));
    }

    #[test]
    fn signed_write_is_accepted_only_from_an_authorized_author() {
        let founder = DeviceKey::generate();
        let member = DeviceKey::generate();
        let outsider = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(member.id(), Role::Member, nonce(1)));

        // Authorized member: accepted, payload returned intact.
        let w = member.sign_write(b"move card A".to_vec());
        assert_eq!(w.verified(&log), Some(&b"move card A"[..]));

        // Unauthorized key (not in the log): rejected even though its own
        // signature is valid.
        let w = outsider.sign_write(b"sneaky write".to_vec());
        assert!(w.author_verified().is_some(), "its signature is genuine");
        assert!(w.verified(&log).is_none(), "but it isn't authorized");
    }

    #[test]
    fn tampered_or_spoofed_writes_are_rejected() {
        let founder = DeviceKey::generate();
        let attacker = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());

        // Tampered payload: signature no longer matches.
        let mut w = founder.sign_write(b"legit".to_vec());
        w.payload = b"tampered".to_vec();
        assert!(w.verified(&log).is_none());
        assert!(w.author_verified().is_none());

        // Spoofed author: the attacker signs but claims to be the founder.
        let mut w = attacker.sign_write(b"forge as founder".to_vec());
        w.author = founder.id();
        assert!(w.author_verified().is_none(), "sig doesn't match the claimed author's key");
        assert!(w.verified(&log).is_none());
    }

    #[test]
    fn is_revoked_tracks_revoke_and_regrant() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(phone.id(), Role::Member, nonce(1)));
        assert!(!log.is_revoked(&phone.id()));

        log.apply(founder.revoke(phone.id(), nonce(2)));
        assert!(log.is_revoked(&phone.id()));
        assert!(!log.is_authorized(&phone.id()));

        log.apply(founder.grant(phone.id(), Role::Member, nonce(3)));
        assert!(!log.is_revoked(&phone.id()));
        assert!(log.is_authorized(&phone.id()));
    }

    #[test]
    fn ungranted_is_not_revoked_and_member_revoke_does_not_mark() {
        let founder = DeviceKey::generate();
        let random = DeviceKey::generate();
        let member = DeviceKey::generate();
        let target = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(member.id(), Role::Member, nonce(1)));
        log.apply(founder.grant(target.id(), Role::Member, nonce(2)));

        // Never granted at all.
        assert!(!log.is_revoked(&random.id()));

        // A Member's revoke of another device is deferred and never applies.
        assert!(!log.apply(member.revoke(target.id(), nonce(3))));
        assert!(!log.is_revoked(&target.id()));
        assert!(log.is_authorized(&target.id()));
    }

    fn soft_passkey(seed: u8, rp: &str) -> (p256::ecdsa::SigningKey, PasskeyCredential) {
        let sk = p256::ecdsa::SigningKey::from_slice(&[seed; 32]).unwrap();
        let point = p256::ecdsa::VerifyingKey::from(&sk).to_sec1_point(false);
        let cred = PasskeyCredential {
            id: vec![seed; 16],
            alg: crate::security::passkey::ALG_ES256,
            public_key: point.as_bytes().to_vec(),
            rp_id: rp.into(),
        };
        (sk, cred)
    }
    fn soft_assert(sk: &p256::ecdsa::SigningKey, rp: &str, challenge: &[u8]) -> PasskeyAssertion {
        use p256::ecdsa::signature::Signer as _;
        let mut ad = crate::security::passkey::rp_id_hash(rp).to_vec();
        ad.extend_from_slice(&[0x05, 0, 0, 0, 0]);
        let cdj = format!(
            r#"{{"type":"webauthn.get","challenge":"{}","origin":"http://{rp}","crossOrigin":false}}"#,
            crate::security::passkey::b64url(challenge)
        )
        .into_bytes();
        let sig: p256::ecdsa::Signature = sk.sign(&crate::security::passkey::assertion_message(&ad, &cdj));
        PasskeyAssertion { authenticator_data: ad, client_data_json: cdj, signature: sig.to_der().as_bytes().to_vec() }
    }
    /// The board (gossip topic) the passkey tests run on.
    const BOARD: [u8; 32] = [0xb0; 32];
    fn board_log() -> TrustLog {
        let mut log = TrustLog::new();
        log.set_board(BoardBinding::legacy(BOARD));
        log
    }
    fn link(
        sk: &p256::ecdsa::SigningKey,
        cred: &PasskeyCredential,
        founder: &DeviceId,
        device: DeviceId,
        n: [u8; 16],
    ) -> TrustEntry {
        let ch = passkey_link_challenge(&BOARD, founder, &device, &n);
        TrustEntry::PasskeyLink { device, cred_id: cred.id.clone(), nonce: n, assertion: soft_assert(sk, &cred.rp_id, &ch) }
    }

    /// The same assertion with the other valid ECDSA signature, `(r, n−s)`.
    fn with_other_s(a: &PasskeyAssertion) -> PasskeyAssertion {
        let sig = p256::ecdsa::Signature::from_der(&a.signature).unwrap();
        let (r, s) = sig.split_scalars();
        let flipped = p256::ecdsa::Signature::from_scalars(r, -s).unwrap();
        PasskeyAssertion { signature: flipped.to_der().as_bytes().to_vec(), ..a.clone() }
    }

    #[test]
    fn a_revoked_passkey_linked_device_cant_replay_its_link_with_the_other_s() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");
        let mut log = board_log();
        log.apply(founder.genesis());
        log.apply(founder.register_passkey(cred.clone(), Role::Admin, nonce(1)));
        let ln = link(&sk, &cred, &founder.id(), phone.id(), nonce(2));
        assert!(log.apply(ln.clone()));
        assert!(log.apply(founder.revoke(phone.id(), nonce(3))));

        let TrustEntry::PasskeyLink { device, cred_id, nonce: n, assertion } = ln else { unreachable!() };
        let replay = TrustEntry::PasskeyLink { device, cred_id, nonce: n, assertion: with_other_s(&assertion) };
        let TrustEntry::PasskeyLink { assertion: flipped, .. } = &replay else { unreachable!() };
        assert_ne!(flipped.signature, assertion.signature);
        assert!(cred.verify(flipped, &passkey_link_challenge(&BOARD, &founder.id(), &phone.id(), &n)), "the flipped signature is valid");
        assert!(log.holds(&replay), "it is the same link as the one already applied");
        log.apply(replay);
        assert!(!log.is_authorized(&phone.id()), "a revoked device can't re-add itself");
        assert!(log.is_revoked(&phone.id()));
    }

    #[test]
    fn passkey_link_authorizes_a_device_with_the_registered_role() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let third = DeviceKey::generate();
        let mut log = board_log();
        assert!(log.apply(founder.genesis()));
        let (sk, cred) = soft_passkey(1, "localhost");
        assert!(log.apply(founder.register_passkey(cred.clone(), Role::Admin, nonce(1))));
        assert!(log.apply(link(&sk, &cred, &founder.id(), phone.id(), nonce(2))));
        assert_eq!(log.role(&phone.id()), Some(Role::Admin));
        assert_eq!(log.passkeys().len(), 1);
        // The phone can then grant a third device.
        assert!(log.apply(phone.grant(third.id(), Role::Member, nonce(3))));
        assert_eq!(log.role(&third.id()), Some(Role::Member));
    }

    #[test]
    fn passkey_link_rejects_wrong_binding_key_or_rp() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let attacker = DeviceKey::generate();
        let mut log = board_log();
        log.apply(founder.genesis());
        let (sk, cred) = soft_passkey(1, "localhost");
        log.apply(founder.register_passkey(cred.clone(), Role::Admin, nonce(1)));

        // Bound to the phone's assertion but claiming the attacker's device.
        let mut wrong_device = link(&sk, &cred, &founder.id(), phone.id(), nonce(2));
        if let TrustEntry::PasskeyLink { device, .. } = &mut wrong_device {
            *device = attacker.id();
        }
        assert!(!log.apply(wrong_device));
        assert!(!log.is_authorized(&attacker.id()));

        // Signed by a different passkey, but with the registered cred id.
        let (other_sk, _) = soft_passkey(2, "localhost");
        assert!(!log.apply(link(&other_sk, &cred, &founder.id(), phone.id(), nonce(3))));
        assert!(!log.is_authorized(&phone.id()));

        // An assertion scoped to a different rp id.
        let ch = passkey_link_challenge(&BOARD, &founder.id(), &phone.id(), &nonce(4));
        let bad_rp = TrustEntry::PasskeyLink {
            device: phone.id(),
            cred_id: cred.id.clone(),
            nonce: nonce(4),
            assertion: soft_assert(&sk, "evil.example", &ch),
        };
        assert!(!log.apply(bad_rp));
        assert!(!log.is_authorized(&phone.id()));
    }

    #[test]
    fn passkey_registration_requires_an_admin() {
        let founder = DeviceKey::generate();
        let member = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let mut log = board_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(member.id(), Role::Member, nonce(1)));

        let (sk, cred) = soft_passkey(1, "localhost");
        assert!(!log.apply(member.register_passkey(cred.clone(), Role::Admin, nonce(2))), "a Member can't register");

        assert!(!log.apply(link(&sk, &cred, &founder.id(), phone.id(), nonce(3))));
        assert!(!log.is_authorized(&phone.id()));
    }

    #[test]
    fn passkey_entries_resolve_out_of_order() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");

        let reg = founder.register_passkey(cred.clone(), Role::Admin, nonce(1));
        let ln = link(&sk, &cred, &founder.id(), phone.id(), nonce(2));
        let genesis = founder.genesis();

        let mut log = board_log();
        assert!(!log.apply(ln));
        assert!(!log.apply(reg));
        assert!(log.apply(genesis));
        assert_eq!(log.role(&phone.id()), Some(Role::Admin));
    }

    #[test]
    fn passkey_link_is_scoped_to_one_board() {
        let founder_a = DeviceKey::generate();
        let founder_b = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");

        let mut log_a = board_log();
        log_a.apply(founder_a.genesis());
        log_a.apply(founder_a.register_passkey(cred.clone(), Role::Admin, nonce(1)));

        let mut log_b = TrustLog::new();
        log_b.set_board(BoardBinding::legacy([0xb1; 32]));
        log_b.apply(founder_b.genesis());
        log_b.apply(founder_b.register_passkey(cred.clone(), Role::Admin, nonce(1)));

        let ln = link(&sk, &cred, &founder_a.id(), phone.id(), nonce(2));
        assert!(!log_b.apply(ln));
        assert!(!log_b.is_authorized(&phone.id()));
    }

    #[test]
    fn re_registering_a_credential_id_with_another_key_is_a_no_op() {
        let founder = DeviceKey::generate();
        let admin2 = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");
        let (other_sk, other) = soft_passkey(2, "localhost");
        let same_id_other_key = PasskeyCredential { id: cred.id.clone(), ..other };
        let mut log = board_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(admin2.id(), Role::Admin, nonce(1)));
        assert!(log.apply(founder.register_passkey(cred.clone(), Role::Admin, nonce(2))));
        assert!(log.apply(admin2.register_passkey(same_id_other_key, Role::Member, nonce(3))), "applies, as a no-op");
        assert_eq!(log.passkeys(), vec![(cred.clone(), Role::Admin)], "the first registration stands");

        assert!(!log.apply(link(&other_sk, &cred, &founder.id(), phone.id(), nonce(4))), "the later key can't link");
        assert!(log.apply(link(&sk, &cred, &founder.id(), phone.id(), nonce(5))));
        assert_eq!(log.role(&phone.id()), Some(Role::Admin));
    }

    #[test]
    fn a_revoked_passkey_linked_device_stays_removed_on_replay() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");
        let mut log = board_log();
        log.apply(founder.genesis());
        log.apply(founder.register_passkey(cred.clone(), Role::Admin, nonce(1)));
        let ln = link(&sk, &cred, &founder.id(), phone.id(), nonce(2));
        log.apply(ln.clone());
        log.apply(founder.revoke(phone.id(), nonce(3)));
        log.apply(ln);
        assert!(!log.is_authorized(&phone.id()) && log.is_revoked(&phone.id()));
        // A fresh assertion (a new nonce) from the passkey re-links it — by design.
        assert!(log.apply(link(&sk, &cred, &founder.id(), phone.id(), nonce(4))));
        assert_eq!(log.role(&phone.id()), Some(Role::Admin));
    }

    #[test]
    fn a_passkey_link_for_the_founder_is_a_no_op() {
        let founder = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");
        let mut log = board_log();
        log.apply(founder.genesis());
        log.apply(founder.register_passkey(cred.clone(), Role::Member, nonce(1)));
        assert!(log.apply(link(&sk, &cred, &founder.id(), founder.id(), nonce(2))));
        assert_eq!(log.role(&founder.id()), Some(Role::Admin), "the founder stays Admin");
        assert_eq!(log.devices().len(), 1);
    }

    #[test]
    fn an_eddsa_passkey_links_through_the_trust_log() {
        use ed25519_dalek::Signer as _;
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let sk = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let cred = PasskeyCredential {
            id: vec![9; 16],
            alg: crate::security::passkey::ALG_EDDSA,
            public_key: sk.verifying_key().to_bytes().to_vec(),
            rp_id: "localhost".into(),
        };
        let mut log = board_log();
        log.apply(founder.genesis());
        assert!(log.apply(founder.register_passkey(cred.clone(), Role::Admin, nonce(1))));

        let ch = passkey_link_challenge(&BOARD, &founder.id(), &phone.id(), &nonce(2));
        let mut ad = crate::security::passkey::rp_id_hash("localhost").to_vec();
        ad.extend_from_slice(&[0x05, 0, 0, 0, 0]);
        let cdj = format!(
            r#"{{"type":"webauthn.get","challenge":"{}","origin":"http://localhost","crossOrigin":false}}"#,
            crate::security::passkey::b64url(&ch)
        )
        .into_bytes();
        let signature = sk.sign(&crate::security::passkey::assertion_message(&ad, &cdj)).to_bytes().to_vec();
        let assertion = PasskeyAssertion { authenticator_data: ad, client_data_json: cdj, signature };
        let entry = TrustEntry::PasskeyLink { device: phone.id(), cred_id: cred.id.clone(), nonce: nonce(2), assertion };
        assert!(log.apply(entry));
        assert_eq!(log.role(&phone.id()), Some(Role::Admin));
    }

    #[test]
    fn buffered_passkey_links_are_capped() {
        let founder = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");
        let mut log = board_log();
        log.apply(founder.genesis());
        // Links naming a credential nobody registered (yet): deferred, unchecked.
        for i in 0..(MAX_PENDING_PASSKEY_LINKS as u32 + 10) {
            let mut device = [0u8; 32];
            device[..4].copy_from_slice(&i.to_le_bytes());
            assert!(!log.apply(link(&sk, &cred, &founder.id(), device, nonce(2))));
        }
        assert_eq!(log.pending.len(), MAX_PENDING_PASSKEY_LINKS);
        // Other deferred entries aren't crowded out.
        let admin2 = DeviceKey::generate();
        assert!(!log.apply(admin2.grant([7; 32], Role::Member, nonce(3))));
        assert_eq!(log.pending.len(), MAX_PENDING_PASSKEY_LINKS + 1);
        // The buffered links still resolve once the registration lands.
        assert!(log.apply(founder.register_passkey(cred, Role::Admin, nonce(1))));
        assert_eq!(log.devices().len(), 1 + MAX_PENDING_PASSKEY_LINKS);
    }

    #[test]
    fn passkey_link_is_scoped_to_one_board_of_the_same_founder() {
        // One browser founds two boards and registers its one passkey on both.
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");
        let mut log_a = board_log();
        let mut log_b = TrustLog::new();
        log_b.set_board(BoardBinding::legacy([0xb1; 32]));
        for log in [&mut log_a, &mut log_b] {
            log.apply(founder.genesis());
            log.apply(founder.register_passkey(cred.clone(), Role::Admin, nonce(1)));
        }

        let ln = link(&sk, &cred, &founder.id(), phone.id(), nonce(2));
        assert!(log_a.apply(ln.clone()));
        assert!(!log_b.apply(ln), "a link made for board A never applies on board B");
        assert!(!log_b.is_authorized(&phone.id()));
    }

    #[test]
    fn a_passkey_link_waits_for_the_board_binding() {
        let founder = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");
        let mut log = TrustLog::new();
        log.apply(founder.genesis());
        log.apply(founder.register_passkey(cred.clone(), Role::Admin, nonce(1)));
        assert!(!log.apply(link(&sk, &cred, &founder.id(), phone.id(), nonce(2))), "no board yet: deferred");
        log.set_board(BoardBinding::legacy(BOARD));
        assert_eq!(log.role(&phone.id()), Some(Role::Admin), "applies once the board is known");
    }

    #[test]
    fn a_revoked_registrants_passkey_stops_linking() {
        let founder = DeviceKey::generate();
        let admin2 = DeviceKey::generate();
        let phone = DeviceKey::generate();
        let (sk, cred) = soft_passkey(1, "localhost");

        let mut log = board_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(admin2.id(), Role::Admin, nonce(1)));
        log.apply(admin2.register_passkey(cred.clone(), Role::Admin, nonce(2)));
        assert_eq!(log.linking_passkeys(), vec![cred.clone()]);
        log.apply(founder.revoke(admin2.id(), nonce(3)));
        assert_eq!(log.passkeys().len(), 1, "still registered");
        assert!(log.linking_passkeys().is_empty(), "but it can't link anymore");

        assert!(!log.apply(link(&sk, &cred, &founder.id(), phone.id(), nonce(4))));
        assert!(!log.is_authorized(&phone.id()));
    }

    #[test]
    fn access_needs_an_admin_and_a_valid_signature() {
        let founder = DeviceKey::generate();
        let member = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        log.apply(founder.grant(member.id(), Role::Member, nonce(1)));

        assert!(!log.apply(member.set_access(AccessMode::LinkViewer, 1, nonce(2))), "a Member can't");
        assert_eq!(log.access(), None);

        let mut tampered = founder.set_access(AccessMode::LinkViewer, 1, nonce(3));
        if let TrustEntry::Access { sig, .. } = &mut tampered {
            sig[0] ^= 0x01;
        }
        assert!(!log.apply(tampered), "tampered signature");
        assert_eq!(log.access(), None);

        assert!(log.apply(founder.set_access(AccessMode::LinkViewer, 1, nonce(4))));
        assert_eq!(log.access(), Some(AccessMode::LinkViewer));
    }

    #[test]
    fn access_highest_clock_wins_in_any_order() {
        let a = DeviceKey::from_seed(&[1; 32]);
        let b = DeviceKey::from_seed(&[2; 32]);
        let e1 = a.set_access(AccessMode::LinkViewer, 1, nonce(2));
        let e2 = b.set_access(AccessMode::Restricted, 2, nonce(3));

        let mut forward = legacy_log();
        forward.apply(a.genesis());
        forward.apply(a.grant(b.id(), Role::Admin, nonce(1)));
        assert!(forward.apply(e1.clone()));
        assert!(forward.apply(e2.clone()));
        assert_eq!(forward.access(), Some(AccessMode::Restricted));

        let mut backward = legacy_log();
        backward.apply(a.genesis());
        backward.apply(a.grant(b.id(), Role::Admin, nonce(1)));
        assert!(backward.apply(e2));
        assert!(backward.apply(e1));
        assert_eq!(backward.access(), Some(AccessMode::Restricted));
    }

    #[test]
    fn access_clock_tie_breaks_by_signer_then_nonce() {
        let a = DeviceKey::from_seed(&[1; 32]);
        let b = DeviceKey::from_seed(&[2; 32]);
        let (lo, hi) = if a.id() < b.id() { (&a, &b) } else { (&b, &a) };

        let e_lo = lo.set_access(AccessMode::LinkViewer, 1, nonce(2));
        let e_hi = hi.set_access(AccessMode::Restricted, 1, nonce(3));

        let mut forward = legacy_log();
        forward.apply(a.genesis());
        forward.apply(a.grant(b.id(), Role::Admin, nonce(1)));
        assert!(forward.apply(e_lo.clone()));
        assert!(forward.apply(e_hi.clone()));
        assert_eq!(forward.access(), Some(AccessMode::Restricted), "greater DeviceId wins the tie");

        let mut backward = legacy_log();
        backward.apply(a.genesis());
        backward.apply(a.grant(b.id(), Role::Admin, nonce(1)));
        assert!(backward.apply(e_hi));
        assert!(backward.apply(e_lo));
        assert_eq!(backward.access(), Some(AccessMode::Restricted));
    }

    #[test]
    fn access_waits_for_its_signers_grant() {
        let founder = DeviceKey::generate();
        let admin2 = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());

        let e = admin2.set_access(AccessMode::LinkViewer, 1, nonce(1));
        assert!(!log.apply(e.clone()), "admin2 isn't known as an Admin yet");
        assert_eq!(log.access(), None);

        assert!(log.apply(founder.grant(admin2.id(), Role::Admin, nonce(2))));
        assert!(log.holds(&e), "the deferred entry applies once its signer is granted");
        assert_eq!(log.access(), Some(AccessMode::LinkViewer));
    }

    #[test]
    fn next_access_clock_moves_past_the_winner() {
        let founder = DeviceKey::generate();
        let mut log = legacy_log();
        log.apply(founder.genesis());
        assert_eq!(log.next_access_clock(), Some(1));

        log.apply(founder.set_access(AccessMode::LinkViewer, 5, nonce(1)));
        assert_eq!(log.next_access_clock(), Some(6));
    }

    /// Founder F and Admin B: B opens the board with a high clock, then B is revoked.
    fn revoked_admin_setup() -> (DeviceKey, DeviceKey, TrustEntry, TrustEntry, TrustEntry, TrustEntry) {
        let f = DeviceKey::from_seed(&[1; 32]);
        let b = DeviceKey::from_seed(&[2; 32]);
        let grant = f.grant(b.id(), Role::Admin, nonce(1));
        let f_restricted = f.set_access(AccessMode::Restricted, 1, nonce(2));
        let b_viewer = b.set_access(AccessMode::LinkViewer, 1000, nonce(3));
        let revoke = f.revoke(b.id(), nonce(4));
        (f, b, grant, f_restricted, b_viewer, revoke)
    }

    #[test]
    fn a_revoked_admins_access_stops_winning_in_either_order() {
        let (f, _b, grant, f_restricted, b_viewer, revoke) = revoked_admin_setup();
        // Access applied while B was an Admin, then the revoke.
        let mut before = legacy_log();
        before.apply(f.genesis());
        before.apply(grant.clone());
        before.apply(f_restricted.clone());
        assert!(before.apply(b_viewer.clone()));
        assert_eq!(before.access(), Some(AccessMode::LinkViewer), "B's higher clock wins while B is an Admin");
        before.apply(revoke.clone());
        assert_eq!(before.access(), Some(AccessMode::Restricted), "the revoke drops B's setting");
        assert_eq!(before.next_access_clock(), Some(2), "the next clock follows the remaining winner");

        // The revoke first, then B's Access (e.g. relayed by B to a fresh joiner).
        let mut after = legacy_log();
        after.apply(f.genesis());
        after.apply(grant);
        after.apply(f_restricted);
        after.apply(revoke);
        assert!(!after.apply(b_viewer), "a revoked signer's setting never applies");
        assert_eq!(after.access(), Some(AccessMode::Restricted));
    }

    #[test]
    fn a_max_clock_access_entry_is_rejected_and_the_dial_keeps_moving() {
        let f = DeviceKey::from_seed(&[1; 32]);
        let mut log = legacy_log();
        log.apply(f.genesis());
        assert!(!log.apply(f.set_access(AccessMode::LinkViewer, u64::MAX, nonce(1))), "u64::MAX is rejected");
        assert_eq!(log.access(), None);
        assert_eq!(log.next_access_clock(), Some(1));

        assert!(log.apply(f.set_access(AccessMode::LinkViewer, u64::MAX - 1, nonce(2))));
        assert_eq!(log.next_access_clock(), None, "no clock left past MAX - 1 (no overflow)");
        let b = DeviceKey::from_seed(&[2; 32]);
        log.apply(f.grant(b.id(), Role::Admin, nonce(3)));
        log.apply(b.set_access(AccessMode::LinkEditor, 7, nonce(4)));
        assert_eq!(log.access(), Some(AccessMode::LinkViewer), "F's entry still wins");
    }

    #[test]
    fn waiting_access_entries_are_capped() {
        let f = DeviceKey::from_seed(&[1; 32]);
        let stranger = DeviceKey::from_seed(&[9; 32]);
        let mut log = legacy_log();
        log.apply(f.genesis());
        for i in 0..(MAX_PENDING_ACCESS as u64 + 10) {
            log.apply(stranger.set_access(AccessMode::LinkEditor, i + 1, nonce(1)));
        }
        assert_eq!(log.pending.len(), MAX_PENDING_ACCESS);
        assert_eq!(log.access(), None);
    }

    #[test]
    fn take_newly_applied_returns_entries_released_from_the_buffer() {
        let f = DeviceKey::from_seed(&[1; 32]);
        let b = DeviceKey::from_seed(&[2; 32]);
        let mut log = legacy_log();
        log.apply(f.genesis());
        let e = b.set_access(AccessMode::LinkViewer, 1, nonce(1));
        assert!(!log.apply(e.clone()));
        assert!(log.take_newly_applied().is_empty());
        log.apply(f.grant(b.id(), Role::Admin, nonce(2)));
        let released = log.take_newly_applied();
        assert_eq!(released.len(), 1);
        assert_eq!(entry_id(&released[0]), entry_id(&e));
        assert!(log.take_newly_applied().is_empty());
    }

    #[test]
    fn bound_genesis_rejects_stray_non_creator_on_third_device() {
        let creator = DeviceKey::generate();
        let stray = DeviceKey::generate();
        let topic = [0x21; 32];
        let mut third = TrustLog::new();
        third.set_board(BoardBinding::creator_bound(topic, creator.id()));

        // Stray non-creator BoundGenesis (no delegation) and legacy Genesis are both rejected.
        assert!(!third.apply(stray.bound_genesis(&topic, None)));
        assert!(!third.apply(stray.genesis()));
        assert_eq!(third.founder(), None);
        assert!(!third.is_authorized(&stray.id()));

        // Creator's BoundGenesis subsequently applies.
        assert!(third.apply(creator.bound_genesis(&topic, None)));
        assert_eq!(third.founder(), Some(creator.id()));
        assert_eq!(third.role(&creator.id()), Some(Role::Admin));
    }

    #[test]
    fn bound_genesis_accepts_creator_delegated_claim_and_rejects_wrong_delegate() {
        let creator = DeviceKey::generate();
        let delegate = DeviceKey::generate();
        let impostor = DeviceKey::generate();
        let topic = [0x22; 32];
        let del = creator.delegate_claim(&topic, delegate.id(), nonce(7));

        let mut log = TrustLog::new();
        log.set_board(BoardBinding::creator_bound(topic, creator.id()));
        // Impostor trying to use delegate's delegation is rejected.
        assert!(!log.apply(impostor.bound_genesis(&topic, Some(del.clone()))));
        assert_eq!(log.founder(), None);
        // Creator-delegated device claim applies.
        assert!(log.apply(delegate.bound_genesis(&topic, Some(del))));
        assert_eq!(log.founder(), Some(delegate.id()));
        assert_eq!(log.role(&delegate.id()), Some(Role::Admin));
        assert!(!log.is_authorized(&creator.id()));
    }

    #[test]
    fn bound_genesis_rejects_cross_board_replay() {
        let creator = DeviceKey::generate();
        let delegate = DeviceKey::generate();
        let topic_a = [0x31; 32];
        let topic_b = [0x32; 32];

        let mut log_b = TrustLog::new();
        log_b.set_board(BoardBinding::creator_bound(topic_b, creator.id()));
        // Creator's BoundGenesis signed for topic A is rejected on topic B.
        assert!(!log_b.apply(creator.bound_genesis(&topic_a, None)));
        assert_eq!(log_b.founder(), None);
        // ClaimDelegation signed for topic A cannot authorize BoundGenesis on topic B.
        let del_a = creator.delegate_claim(&topic_a, delegate.id(), nonce(1));
        assert!(!log_b.apply(delegate.bound_genesis(&topic_b, Some(del_a))));
        assert_eq!(log_b.founder(), None);
    }

    #[test]
    fn legacy_board_accepts_genesis_and_rejects_bound_genesis() {
        let founder = DeviceKey::generate();
        let topic = [0x41; 32];
        let mut log = TrustLog::new();
        log.set_board(BoardBinding::legacy(topic));
        assert!(!log.apply(founder.bound_genesis(&topic, None)));
        assert_eq!(log.founder(), None);
        assert!(log.apply(founder.genesis()));
        assert_eq!(log.founder(), Some(founder.id()));
    }

    #[test]
    fn genesis_defers_until_board_bound_and_respects_pending_cap() {
        let creator = DeviceKey::generate();
        let topic = [0x51; 32];
        let mut log = TrustLog::new();
        // Buffer MAX_PENDING_GENESIS unverified entries before set_board.
        for i in 0..MAX_PENDING_GENESIS {
            let other = DeviceKey::from_seed(&[i as u8 + 10; 32]);
            assert!(!log.apply(other.bound_genesis(&topic, None)));
        }
        assert_eq!(log.pending.len(), MAX_PENDING_GENESIS);
        // One more exceeds MAX_PENDING_GENESIS and is dropped.
        let real_entry = creator.bound_genesis(&topic, None);
        assert!(!log.apply(real_entry.clone()));
        assert_eq!(log.pending.len(), MAX_PENDING_GENESIS);

        // Binding drops all stray buffered entries and allows the real entry afterward.
        log.set_board(BoardBinding::creator_bound(topic, creator.id()));
        assert_eq!(log.founder(), None);
        assert!(log.pending.is_empty());
        assert!(log.apply(real_entry));
        assert_eq!(log.founder(), Some(creator.id()));
        assert_eq!(log.binding(), Some(BoardBinding::creator_bound(topic, creator.id())));
        // Deferred genuine Genesis / BoundGenesis before cap drains cleanly when set_board arrives.
        let mut deferred_log = TrustLog::new();
        assert!(!deferred_log.apply(creator.bound_genesis(&topic, None)));
        deferred_log.set_board(BoardBinding::creator_bound(topic, creator.id()));
        assert_eq!(deferred_log.founder(), Some(creator.id()));
    }

    #[test]
    fn claim_delegation_token_roundtrip_and_rejects_trailing_bytes() {
        let creator = DeviceKey::generate();
        let delegate = DeviceKey::generate();
        let topic = [0x61; 32];
        let del = creator.delegate_claim(&topic, delegate.id(), nonce(9));
        let tok = del.encode_token();
        assert!(tok.starts_with(CLAIM_DELEGATE_TOKEN_PREFIX));
        assert_eq!(ClaimDelegation::decode_token(&tok), Some(del.clone()));
        assert!(ClaimDelegation::decode_token("bad.prefix").is_none());
        assert!(ClaimDelegation::decode_token(&format!("d1.{}", "a".repeat(MAX_CLAIM_DELEGATE_TOKEN_LEN + 10))).is_none());
        let mut bytes = postcard::to_allocvec(&del).unwrap();
        bytes.push(0x01);
        let trailing = format!("{CLAIM_DELEGATE_TOKEN_PREFIX}{}", data_encoding::BASE64URL_NOPAD.encode(&bytes));
        assert!(ClaimDelegation::decode_token(&trailing).is_none());
    }
    fn test_server_spec(dev: &DeviceKey, suffix: &str) -> ServerSpec {
        ServerSpec {
            wake_url: format!("https://wake{suffix}.example.com/wake"),
            head_base_url: Some(format!("https://head{suffix}.example.com/heads")),
            endpoint_id: [0xaa; 32],
            device_id: dev.id(),
        }
    }

    #[test]
    fn server_url_validation_rejects_ssrf_and_malformed_urls() {
        // Valid public URLs.
        assert!(validate_server_url("https://wake.example.com/wake", false));
        assert!(validate_server_url("https://wake.example.com:8443/v1/wake", false));
        assert!(validate_server_url("https://1.1.1.1/wake", false));
        assert!(validate_server_url("https://[2606:4700:4700::1111]:8443/wake", false));

        // Length, ASCII, whitespace, userinfo/query/fragment.
        assert!(!validate_server_url("", false));
        assert!(!validate_server_url(&format!("https://a.example.com/{}", "x".repeat(MAX_SERVER_URL_LEN)), false));
        assert!(!validate_server_url("https://wake.example.com/wake ", false));
        assert!(!validate_server_url("https://wake.example.com/\u{00e9}", false));
        assert!(!validate_server_url("https://user@wake.example.com/wake", false));
        assert!(!validate_server_url("https://wake.example.com/wake?x=1", false));
        assert!(!validate_server_url("https://wake.example.com/wake#frag", false));
        assert!(!validate_server_url("https://wake.example.com:0/wake", false));

        // Private, loopback, link-local, unspecified, and IPv4-mapped IPv6 under https://.
        for bad in [
            "https://localhost/wake",
            "https://sub.localhost/wake",
            "https://localhost.:8443/wake",
            "https://127.0.0.1/wake",
            "https://127.1.2.3:8443/wake",
            "https://10.0.0.1/wake",
            "https://172.16.0.1/wake",
            "https://172.31.255.254/wake",
            "https://192.168.1.1/wake",
            "https://169.254.169.254/latest/meta-data",
            "https://0.0.0.0/wake",
            "https://[::1]/wake",
            "https://[::]/wake",
            "https://[fc00::1]/wake",
            "https://[fd12:3456::1]/wake",
            "https://[fe80::1]/wake",
            "https://[::ffff:127.0.0.1]/wake",
            "https://[::ffff:10.0.0.1]/wake",
            "https://[::ffff:169.254.169.254]/wake",
            "https://[::ffff:192.168.1.1]/wake",
            "https://[::ffff:172.16.0.1]/wake",
            "https://[::ffff:0.0.0.0]/wake",
            "https://2130706433/wake",
            "https://0x7f000001/wake",
            "https://127.0.0.0x/",
            "https://127.0.0.0X/",
            "https://0x/",
            "https://minio/",
            "https://metadata/",
            "https://service.local/wake",
            "https://service.LOCAL./wake",
            "https://metadata.google.internal/computeMetadata",
            "https://[64:ff9b::127.0.0.1]/wake",
            "https://[64:ff9b::1]/wake",
            "https://[64:ff9b:1::1]/wake",
            "https://[::ffff:0:127.0.0.1]/wake",
            "https://[::ffff:0:1.1.1.1]/wake",
            "https://[ff02::1]/wake",
            "https://[fec0::1]/wake",
            "https://224.0.0.1/wake",
            "https://239.255.255.255/wake",
            "https://255.255.255.255/wake",
            "https://240.0.0.1/wake",
            "https://254.0.0.1/wake",
            "https://[::ffff:224.0.0.1]/wake",
            "https://[::ffff:240.0.0.1]/wake",
            "http://127.0.0.1:8080/wake",
            "http://localhost:8080/wake",
            "http://[::1]:8080/wake",
        ] {
            assert!(!validate_server_url(bad, false), "must reject when allow_dev=false: {bad}");
        }

        // allow_dev allows loopback http:// and dev https://, still rejects non-loopback http://.
        assert!(validate_server_url("http://127.0.0.1:8080/wake", true));
        assert!(validate_server_url("http://[::1]:8080/wake", true));
        assert!(validate_server_url("http://localhost:8080/wake", true));
        assert!(validate_server_url("https://10.0.0.1:8443/wake", true));
        assert!(validate_server_url("https://minio/", true));
        assert!(validate_server_url("https://service.local/wake", true));
        assert!(!validate_server_url("http://example.com/wake", true));
        assert!(!validate_server_url("http://10.0.0.1/wake", true));
    }

    #[test]
    fn server_lww_and_tie_break_by_signer_then_nonce() {
        let a = DeviceKey::from_seed(&[1; 32]);
        let b = DeviceKey::from_seed(&[2; 32]);
        let srv = DeviceKey::from_seed(&[3; 32]);
        let topic = [0x11; 32];
        let (lo, hi) = if a.id() < b.id() { (&a, &b) } else { (&b, &a) };

        let spec1 = test_server_spec(&srv, "1");
        let spec2 = test_server_spec(&srv, "2");
        let spec3 = test_server_spec(&srv, "3");

        let e_lo = lo.set_server(&topic, Some(spec1.clone()), 1, nonce(1));
        let e_hi = hi.set_server(&topic, Some(spec2.clone()), 1, nonce(2));
        let e_higher_clock = lo.set_server(&topic, Some(spec3.clone()), 2, nonce(1));

        let mut forward = TrustLog::new();
        forward.set_board(BoardBinding::legacy(topic));
        forward.apply(a.genesis());
        forward.apply(a.grant(b.id(), Role::Admin, nonce(10)));
        forward.apply(a.grant(srv.id(), Role::Member, nonce(11)));
        assert!(forward.apply(e_lo.clone()));
        assert_eq!(forward.server(), Some(&spec1));
        assert!(forward.apply(e_hi.clone()));
        assert_eq!(forward.server(), Some(&spec2), "greater DeviceId breaks clock tie");
        assert_eq!(forward.next_server_clock(), 2);
        assert!(forward.apply(e_higher_clock.clone()));
        assert_eq!(forward.server(), Some(&spec3));
        assert_eq!(forward.next_server_clock(), 3);

        let mut backward = TrustLog::new();
        backward.set_board(BoardBinding::legacy(topic));
        backward.apply(a.genesis());
        backward.apply(a.grant(b.id(), Role::Admin, nonce(10)));
        backward.apply(a.grant(srv.id(), Role::Member, nonce(11)));
        assert!(backward.apply(e_higher_clock));
        assert!(backward.apply(e_hi));
        assert!(backward.apply(e_lo));
        assert_eq!(backward.server(), Some(&spec3));

        // Same clock and signer: greater nonce wins.
        let n_lo = a.set_server(&topic, Some(spec1.clone()), 3, nonce(1));
        let n_hi = a.set_server(&topic, Some(spec2.clone()), 3, nonce(9));
        assert!(backward.apply(n_lo));
        assert!(backward.apply(n_hi));
        assert_eq!(backward.server(), Some(&spec2));
    }

    #[test]
    fn server_rejects_non_admin_bad_clock_and_cross_board_replay() {
        let founder = DeviceKey::generate();
        let member = DeviceKey::generate();
        let srv = DeviceKey::generate();
        let topic_a = [0x21; 32];
        let topic_b = [0x22; 32];
        let spec = test_server_spec(&srv, "");

        let mut log = TrustLog::new();
        log.set_board(BoardBinding::legacy(topic_a));
        log.apply(founder.genesis());
        log.apply(founder.grant(member.id(), Role::Member, nonce(1)));
        log.apply(founder.grant(srv.id(), Role::Member, nonce(2)));

        assert!(!log.apply(member.set_server(&topic_a, Some(spec.clone()), 1, nonce(3))), "Member cannot set server");
        assert!(!log.apply(founder.set_server(&topic_a, Some(spec.clone()), u64::MAX, nonce(4))), "u64::MAX rejected");
        assert!(!log.apply(founder.set_server(&topic_b, Some(spec.clone()), 1, nonce(5))), "cross-board replay rejected");
        assert_eq!(log.server(), None);

        // SSRF URL rejected unless allow_dev_urls is set.
        let mut dev_spec = spec.clone();
        dev_spec.wake_url = "http://127.0.0.1:8080/wake".into();
        assert!(!log.apply(founder.set_server(&topic_a, Some(dev_spec.clone()), 1, nonce(6))));
        assert_eq!(log.server(), None);

        let mut dev_log = TrustLog::new();
        dev_log.set_allow_dev_urls(true);
        dev_log.set_board(BoardBinding::legacy(topic_a));
        dev_log.apply(founder.genesis());
        dev_log.apply(founder.grant(srv.id(), Role::Member, nonce(2)));
        assert!(dev_log.apply(founder.set_server(&topic_a, Some(dev_spec.clone()), 1, nonce(7))));
        assert_eq!(dev_log.server(), Some(&dev_spec));
    }

    #[test]
    fn server_revoked_device_or_clear_yields_none() {
        let founder = DeviceKey::generate();
        let srv = DeviceKey::generate();
        let topic = [0x31; 32];
        let spec = test_server_spec(&srv, "");

        let mut log = TrustLog::new();
        log.set_board(BoardBinding::legacy(topic));
        log.apply(founder.genesis());
        log.apply(founder.grant(srv.id(), Role::Member, nonce(1)));
        assert!(log.apply(founder.set_server(&topic, Some(spec.clone()), 1, nonce(2))));
        assert_eq!(log.server(), Some(&spec));

        // Revoking the server device clears server() immediately.
        assert!(log.apply(founder.revoke(srv.id(), nonce(3))));
        assert_eq!(log.server(), None);

        // Re-granting restores it unless cleared by server: None.
        assert!(log.apply(founder.grant(srv.id(), Role::Member, nonce(4))));
        assert_eq!(log.server(), Some(&spec));
        assert!(log.apply(founder.set_server(&topic, None, log.next_server_clock(), nonce(5))));
        assert_eq!(log.server(), None);
        assert_eq!(log.next_server_clock(), 3);
    }

    #[test]
    fn server_pending_buffer_respects_cap_and_drains_and_applied_entry_ids() {
        let founder = DeviceKey::generate();
        let admin2 = DeviceKey::generate();
        let srv = DeviceKey::generate();
        let topic = [0x41; 32];
        let spec = test_server_spec(&srv, "");

        let mut capped = TrustLog::new();
        capped.set_board(BoardBinding::legacy(topic));
        capped.apply(founder.genesis());
        for i in 0..MAX_PENDING_SERVER {
            let stranger = DeviceKey::from_seed(&[i as u8 + 10; 32]);
            assert!(!capped.apply(stranger.set_server(&topic, Some(spec.clone()), 1, nonce(i as u8))));
        }
        assert_eq!(capped.pending_server.len(), MAX_PENDING_SERVER);
        // 65th deferred entry is dropped.
        assert!(!capped.apply(admin2.set_server(&topic, Some(spec.clone()), 1, nonce(99))));
        assert_eq!(capped.pending_server.len(), MAX_PENDING_SERVER);

        // Fresh log: entry deferred before set_board + admin grant drains and shows in applied_entry_ids.
        let mut log = TrustLog::new();
        let srv_entry = admin2.set_server(&topic, Some(spec.clone()), 1, nonce(1));
        assert!(!log.apply(srv_entry.clone()));
        assert!(log.applied_entry_ids().is_empty());

        log.set_board(BoardBinding::legacy(topic));
        let g = founder.genesis();
        let grant_a2 = founder.grant(admin2.id(), Role::Admin, nonce(2));
        let grant_srv = founder.grant(srv.id(), Role::Member, nonce(3));
        assert!(log.apply(g.clone()));
        assert!(log.apply(grant_srv.clone()));
        assert!(log.apply(grant_a2.clone()));
        assert_eq!(log.server(), Some(&spec));

        let mut expected = vec![entry_id(&g), entry_id(&grant_a2), entry_id(&grant_srv), entry_id(&srv_entry)];
        expected.sort_unstable();
        assert_eq!(log.applied_entry_ids(), expected);

        // Dedupe by entry_id and per-signer cap on pending_server.
        let mut per_signer = TrustLog::new();
        let spammer = DeviceKey::from_seed(&[0x71; 32]);
        let other = DeviceKey::from_seed(&[0x72; 32]);
        let dup_entry = spammer.set_server(&topic, Some(spec.clone()), 1, nonce(1));
        assert!(!per_signer.apply(dup_entry.clone()));
        assert!(!per_signer.apply(dup_entry));
        assert_eq!(per_signer.pending_server.len(), 1);
        for i in 2..=MAX_PENDING_SERVER_PER_SIGNER {
            assert!(!per_signer.apply(spammer.set_server(&topic, Some(spec.clone()), i as u64, nonce(i as u8))));
        }
        assert_eq!(per_signer.pending_server.len(), MAX_PENDING_SERVER_PER_SIGNER);
        // Next distinct entry from the same signer exceeds per-signer cap and is dropped.
        assert!(!per_signer.apply(spammer.set_server(&topic, Some(spec.clone()), 99, nonce(99))));
        assert_eq!(per_signer.pending_server.len(), MAX_PENDING_SERVER_PER_SIGNER);
        // A different signer can still buffer its entry.
        assert!(!per_signer.apply(other.set_server(&topic, Some(spec), 1, nonce(1))));
        assert_eq!(per_signer.pending_server.len(), MAX_PENDING_SERVER_PER_SIGNER + 1);
    }

    #[test]
    fn viewer_and_drop_roles_and_prefix_validation() {
        let founder = DeviceKey::generate();
        let viewer = DeviceKey::generate();
        let dropper = DeviceKey::generate();
        let member = DeviceKey::generate();
        let outsider = DeviceKey::generate();
        let mut log = legacy_log();
        assert!(log.apply(founder.genesis()));

        // Admin grants Viewer.
        assert!(log.apply(founder.grant(viewer.id(), Role::Viewer, nonce(1))));
        assert_eq!(log.role(&viewer.id()), Some(Role::Viewer));
        assert!(log.is_authorized(&viewer.id()));
        assert!(log.can_read(&viewer.id()));
        assert!(!log.can_edit(&viewer.id()));
        assert_eq!(log.drop_prefix(&viewer.id()), None);

        // Role::Drop via Grant is rejected (fail closed).
        assert!(!log.apply(founder.grant(dropper.id(), Role::Drop, nonce(2))));
        assert!(!log.is_authorized(&dropper.id()));

        // Role::Drop via Passkey is rejected (fail closed).
        let (_sk, cred) = soft_passkey(7, "example.com");
        assert!(!log.apply(founder.register_passkey(cred, Role::Drop, nonce(3))));

        // Invalid prefixes in GrantDrop are rejected.
        let too_long = format!("{}/", "a".repeat(MAX_DROP_PREFIX_BYTES));
        for bad in [
            "",
            "no-slash",
            "/abs/",
            "../escape/",
            "a/../b/",
            "a/./b/",
            "a//b/",
            "a\\b/",
            ".riftpipe/",
            ".git/",
            "a/\x01b/",
            "a/\x7fb/",
            too_long.as_str(),
        ] {
            assert!(
                !log.apply(founder.grant_drop(dropper.id(), bad.into(), nonce(4))),
                "prefix {bad:?} must be rejected"
            );
        }
        assert!(!log.is_authorized(&dropper.id()));

        // Valid GrantDrop succeeds.
        let pref = default_drop_prefix(&dropper.id());
        assert!(is_valid_drop_prefix(&pref));
        assert!(log.apply(founder.grant_drop(dropper.id(), pref.clone(), nonce(5))));
        assert_eq!(log.role(&dropper.id()), Some(Role::Drop));
        assert_eq!(log.drop_prefix(&dropper.id()), Some(pref.as_str()));
        assert!(log.is_authorized(&dropper.id()));
        assert!(!log.can_read(&dropper.id()));
        assert!(!log.can_edit(&dropper.id()));

        // GrantDrop targeting founder is rejected.
        assert!(!log.apply(founder.grant_drop(founder.id(), "drop-f/".into(), nonce(6))));
        assert_eq!(log.role(&founder.id()), Some(Role::Admin));

        // Non-admins (Member, Viewer, Drop) cannot Grant or GrantDrop.
        assert!(log.apply(founder.grant(member.id(), Role::Member, nonce(7))));
        for non_admin in [&member, &viewer, &dropper] {
            assert!(!log.apply(non_admin.grant(outsider.id(), Role::Member, nonce(8))));
            assert!(!log.apply(non_admin.grant_drop(outsider.id(), "drop-o/".into(), nonce(9))));
        }
        assert!(!log.is_authorized(&outsider.id()));

        // Revoking a Drop device clears both role and drop_prefix.
        assert!(log.apply(founder.revoke(dropper.id(), nonce(10))));
        assert_eq!(log.role(&dropper.id()), None);
        assert_eq!(log.drop_prefix(&dropper.id()), None);

        // Re-granting as Drop, then promoting to Member/Viewer clears drop_prefix.
        assert!(log.apply(founder.grant_drop(dropper.id(), pref.clone(), nonce(11))));
        assert_eq!(log.drop_prefix(&dropper.id()), Some(pref.as_str()));
        assert!(log.apply(founder.grant(dropper.id(), Role::Viewer, nonce(12))));
        assert_eq!(log.role(&dropper.id()), Some(Role::Viewer));
        assert_eq!(log.drop_prefix(&dropper.id()), None);
    }

    #[test]
    fn path_matches_drop_prefix_cases() {
        assert!(path_matches_drop_prefix("drop-aa/file.txt", "drop-aa/"));
        assert!(path_matches_drop_prefix("drop-aa/sub/file.txt", "drop-aa/"));
        assert!(!path_matches_drop_prefix("drop-aa/", "drop-aa/"));
        assert!(!path_matches_drop_prefix("drop-aa/../secret.txt", "drop-aa/"));
        assert!(!path_matches_drop_prefix("drop-aa/./file.txt", "drop-aa/"));
        assert!(!path_matches_drop_prefix("drop-aa/sub//file.txt", "drop-aa/"));
        assert!(!path_matches_drop_prefix("drop-aa/sub\\file.txt", "drop-aa/"));
        assert!(!path_matches_drop_prefix("drop-aa/sub/\0file.txt", "drop-aa/"));
        assert!(!path_matches_drop_prefix("drop-bb/file.txt", "drop-aa/"));
        assert!(!path_matches_drop_prefix("secret.txt", "drop-aa/"));
        assert!(!path_matches_drop_prefix("/drop-aa/file.txt", "drop-aa/"));
        assert!(!path_matches_drop_prefix("drop-aa/file.txt", "../bad/"));
    }

    #[test]
    fn role_helpers_and_parse() {
        assert_eq!(Role::parse("admin"), Some(Role::Admin));
        assert_eq!(Role::parse("member"), Some(Role::Member));
        assert_eq!(Role::parse("viewer"), Some(Role::Viewer));
        assert_eq!(Role::parse("drop"), Some(Role::Drop));
        assert_eq!(Role::parse("owner"), None);
        for r in [Role::Admin, Role::Member, Role::Viewer, Role::Drop] {
            assert_eq!(Role::parse(r.as_str()), Some(r));
        }
        assert!(Role::Admin.can_manage() && Role::Admin.can_edit() && Role::Admin.can_read());
        assert!(!Role::Member.can_manage() && Role::Member.can_edit() && Role::Member.can_read());
        assert!(!Role::Viewer.can_manage() && !Role::Viewer.can_edit() && Role::Viewer.can_read() && Role::Viewer.is_viewer());
        assert!(!Role::Drop.can_manage() && !Role::Drop.can_edit() && !Role::Drop.can_read() && Role::Drop.is_drop());
    }
}
