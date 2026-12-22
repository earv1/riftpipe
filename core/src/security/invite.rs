//! Expiring invite links (`docs/planned/invite-links.md`).
//!
//! An invite link carries an [`InviteLink`] in its `#…` fragment: a random **invite
//! key**, the board's one-way [`BoardId`], and the expiry. Never the board secret.
//!
//!   * The board records each invite as a signed [`InviteRecord`] in its tree
//!     (`invites/<id>.rec`, [`record_path`]), so every owner device knows it. A record may carry a signed
//!     [`InviteLabel`]: what it opens and who made it, for the owners' list only. While the
//!     board is open, owner devices listen on each recorded invite's **channel**: a
//!     gossip topic, frame cipher and pkarr record derived from [`InviteLink::channel_secret`]
//!     exactly as a board's come from its secret. Only holders of the link find it.
//!   * The requester sends an [`InviteRequest`]: the signed [`JoinRequest`] "Ask to edit"
//!     already sends, in an envelope its device key signs over `(invite id, nonce,
//!     sent_ms)`. Both screens show [`JoinRequest::safety_code`], which covers the
//!     requester's signing and encryption keys and name: a swapped request shows a
//!     different code.
//!   * An owner device that approves answers with the board's link
//!     [sealed](seal_board_link) to the encryption key the safety code covers, bound to
//!     `(invite id, device, nonce)`. The requester ([`InviteAsk`]) opens it only for its
//!     own pending request, and only if the sealed link's board has the link's
//!     [`BoardId`]: an impostor holding the link can't make it open another board.
//!     Answers are signed by the answering device and name it ("Approved by …").
//!   * After [`InviteRecord::expires_ms`], or once revoked, owner devices answer requests
//!     with [`Verdict::Expired`] / [`Verdict::Revoked`] instead of showing them. The
//!     requester also reads the expiry from its link and doesn't ask after it.
//!   * Owner devices keep requests in an [`InviteInbox`], which rate-limits and expires them.

use std::collections::{BTreeMap, BTreeSet};

use crate::security::identity::{is_valid_drop_prefix, verify, DeviceId, DeviceKey, Role};
use crate::security::keywrap::ClientEncKey;
use crate::security::onboard::{clean_name, is_canonical_name, AskReannounce, JoinRequest};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use x25519_dalek::{PublicKey, StaticSecret};

/// A board's public id: 128 bits derived one-way from its gossip topic ([`board_id_of`]).
/// It finds, joins and reads nothing; an invite link carries it so a device can tell the
/// board apart from the ones it has, and check the board an approval sends.
pub type BoardId = [u8; 16];
/// An invite's random key: whoever holds it can find the invite's channel and ask.
pub type InviteKey = [u8; 16];
/// An invite's id, derived from its key ([`InviteLink::id`]): names its record and binds
/// its requests and answers.
pub type InviteId = [u8; 16];

const BOARD_ID_CONTEXT: &str = "riftpipe board id v1";
const INVITE_ID_CONTEXT: &str = "riftpipe invite id v1";
const INVITE_CHANNEL_CONTEXT: &str = "riftpipe invite channel v1";
const INVITE_SEAL_CONTEXT: &str = "riftpipe invite seal v1";
const RECORD_SIG_TAG: &str = "riftpipe-invite-record-v1";
const RECORD_POLICY_SIG_TAG: &str = "riftpipe-invite-record-policy-v1";
const REVOKE_SIG_TAG: &str = "riftpipe-invite-revoke-v1";
const REQUEST_SIG_TAG: &str = "riftpipe-invite-request-v1";
const ANSWER_SIG_TAG: &str = "riftpipe-invite-answer-v1";
const LABEL_SIG_TAG: &str = "riftpipe-invite-label-v1";
const POLICY_SIG_TAG: &str = "riftpipe-invite-policy-v1";
const GRANT_SIG_TAG: &str = "riftpipe-invite-grant-v1";
const RECORD_GRANT_SIG_TAG: &str = "riftpipe-invite-record-grant-v1";
/// Longest [`InviteLabel::target`], in bytes.
pub const TARGET_MAX_BYTES: usize = 64;
/// The fragment prefix of an invite link (`#inv1.<key>.<board>.<expires_ms>`).
const LINK_PREFIX: &str = "inv1.";
/// The tree directory that holds the board's invite records.
pub const INVITES_DIR: &str = "invites";
/// The first line of an invite record file.
const RECORD_HEADER: &str = "riftpipe invite v1";

/// How long a new invite works.
pub const INVITE_TTL_MS: u64 = 24 * 60 * 60 * 1000;
/// How long after its expiry an invite record stays on the board before an owner device deletes it: covers
/// devices whose clocks lag, which still listen on it until their clock says it expired.
pub const INVITE_PRUNE_GRACE_MS: u64 = 24 * 60 * 60 * 1000;
/// A request whose `sent_ms` is further than this from the receiver's clock is ignored
/// (a replay, or a badly skewed clock).
pub const REQUEST_MAX_SKEW_MS: u64 = 600_000;
/// A pending request the requester stopped re-sending for this long is dropped: the page
/// that asked was closed.
pub const REQUEST_EXPIRE_MS: u64 = 600_000;
/// Most requests an owner device holds at once.
pub const INBOX_MAX: usize = 20;
/// Most new requests an owner device takes in [`RATE_WINDOW_MS`].
pub const RATE_MAX: usize = 10;
/// The rate limit's window.
pub const RATE_WINDOW_MS: u64 = 60_000;
/// How long an owner device re-sends its answer to a request that is asked again (the
/// first answer may have been lost: gossip is ephemeral).
pub const ANSWER_KEEP_MS: u64 = 600_000;
/// How often the requester side checks whether a re-send is due, and the owner side
/// drops expired requests.
pub const TICK_MS: u64 = 1_000;
/// How often the owner side re-reads the board's invite records (a peer may have made or
/// revoked one).
pub const RECORDS_EVERY_MS: u64 = 5_000;
/// How often an owner device deletes the board's long-expired invite records ([`InviteRecord::prunable`]).
pub const PRUNE_EVERY_MS: u64 = 60 * 60 * 1000;
/// Most records one prune pass deletes.
pub const PRUNE_MAX: usize = 100;

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn parse_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn parse_hex_vec(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect()
}

/// The public id of the board with gossip `topic`.
pub fn board_id_of(topic: &[u8; 32]) -> BoardId {
    let k = blake3::derive_key(BOARD_ID_CONTEXT, topic);
    let mut id = [0u8; 16];
    id.copy_from_slice(&k[..16]);
    id
}

/// What an invite link's fragment carries.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct InviteLink {
    pub key: InviteKey,
    pub board: BoardId,
    /// When the invite stops working (ms since the epoch).
    pub expires_ms: u64,
}

impl InviteLink {
    /// A fresh invite to `board`, working until `now + ttl_ms`.
    pub fn generate(board: BoardId, now: u64, ttl_ms: u64) -> Self {
        let mut key = [0u8; 16];
        getrandom::getrandom(&mut key).expect("OS RNG unavailable");
        InviteLink { key, board, expires_ms: now.saturating_add(ttl_ms) }
    }

    /// The invite's id: names its record, binds its requests and answers.
    pub fn id(&self) -> InviteId {
        let k = blake3::derive_key(INVITE_ID_CONTEXT, &self.key);
        let mut id = [0u8; 16];
        id.copy_from_slice(&k[..16]);
        id
    }

    /// The invite channel's stand-in board secret: its gossip topic, frame key and pkarr
    /// record derive from it as a board's do from the board secret.
    pub fn channel_secret(&self) -> [u8; 32] {
        blake3::derive_key(INVITE_CHANNEL_CONTEXT, &self.key)
    }

    /// The fragment form, `inv1.<key hex>.<board hex>.<expires_ms>`.
    pub fn encode(&self) -> String {
        format!("{LINK_PREFIX}{}.{}.{}", hex(&self.key), hex(&self.board), self.expires_ms)
    }

    /// Parse [`encode`](Self::encode)'s form, alone or as the `#…` of a URL. `None` for
    /// anything else (an old link's ticket, say).
    pub fn parse(link: &str) -> Option<Self> {
        let frag = link.rsplit_once('#').map_or(link, |(_, f)| f).trim();
        let mut parts = frag.strip_prefix(LINK_PREFIX)?.split('.');
        let key = parse_hex(parts.next()?)?;
        let board = parse_hex(parts.next()?)?;
        let expires = parts.next()?;
        if parts.next().is_some() || expires.is_empty() || !expires.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(InviteLink { key, board, expires_ms: expires.parse().ok()? })
    }

    /// Past its expiry at `now`?
    pub fn expired(&self, now: u64) -> bool {
        now >= self.expires_ms
    }
}

/// The tree path of invite `id`'s record.
pub fn record_path(id: &InviteId) -> String {
    format!("{INVITES_DIR}/{}.rec", hex(id))
}

/// A revocation of an invite, signed by the revoking device.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Revocation {
    pub by: DeviceId,
    pub at_ms: u64,
    pub sig: Vec<u8>,
}

/// What an invite opens and who made it, for the owners' list, signed by the record's maker. APPENDED to
/// [`InviteRecord`] in 0.1.12: older devices skip it (and drop it if they rewrite the record).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct InviteLabel {
    /// What the link opens, app-defined (riftboard: a card id); `None` = the board.
    pub target: Option<String>,
    /// A title for it (riftboard: the card's title), canonical as names are.
    pub title: String,
    /// The maker's device name, canonical.
    pub by_name: String,
    /// Signature by the record's maker over [`label_msg`].
    pub sig: Vec<u8>,
}

fn label_msg(id: &InviteId, by: &DeviceId, target: &Option<String>, title: &str, by_name: &str) -> Vec<u8> {
    postcard::to_allocvec(&(LABEL_SIG_TAG, id, by, target, title, by_name)).expect("encode")
}

/// A usable [`InviteLabel::target`]: 1–[`TARGET_MAX_BYTES`] bytes of `[A-Za-z0-9_.:-]`.
pub fn is_target(s: &str) -> bool {
    !s.is_empty() && s.len() <= TARGET_MAX_BYTES && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

/// Approval mode for an invite link.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ApprovalPolicy {
    #[default]
    Manual,
    Auto,
}

/// Usage and approval policy for an invite, signed by its maker.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InvitePolicy {
    /// `Some(n)` (`n >= 1`) caps total approvals; `None` means unlimited.
    pub max_uses: Option<u32>,
    pub approval: ApprovalPolicy,
    /// Ed25519 signature by [`InviteRecord::by`] over [`policy_msg`].
    pub sig: Vec<u8>,
}

fn policy_msg(id: &InviteId, by: &DeviceId, max_uses: Option<u32>, approval: ApprovalPolicy) -> Vec<u8> {
    postcard::to_allocvec(&(POLICY_SIG_TAG, id, by, max_uses, approval)).expect("encode")
}

/// Role (and optional drop-prefix override) conferred when an invite is approved,
/// signed by the record's maker. APPENDED to [`InviteRecord`] (V4): `None` on legacy
/// V1/V2/V3 records (which default to [`Role::Member`]). Covered fail-closed by [`InviteRecord::verify`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InviteGrant {
    /// Granted role (`Member`, `Viewer`, or `Drop`; `Admin` is rejected).
    pub role: Role,
    /// Optional static prefix root (e.g. `"inbox/"`); when `None` for `Role::Drop`,
    /// the host derives `default_drop_prefix(&device)` on approval.
    pub drop_prefix: Option<String>,
    /// Ed25519 signature by [`InviteRecord::by`] over [`grant_msg`].
    pub sig: Vec<u8>,
}

fn grant_msg(id: &InviteId, by: &DeviceId, role: Role, drop_prefix: &Option<String>) -> Vec<u8> {
    postcard::to_allocvec(&(GRANT_SIG_TAG, id, by, role, drop_prefix)).expect("encode")
}

/// An invite as the board records it, signed by the device that made it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct InviteRecord {
    pub link: InviteLink,
    pub by: DeviceId,
    pub created_ms: u64,
    pub sig: Vec<u8>,
    pub revoked: Option<Revocation>,
    /// APPENDED (0.1.12): what the invite opens and who made it. `None` on a record an older device made or
    /// rewrote. Not covered by [`Self::verify`]: read it through [`Self::valid_label`].
    pub label: Option<InviteLabel>,
    /// APPENDED (0.1.25): signed usage limit and approval policy. `None` on legacy V1/V2 records.
    /// Covered fail-closed by [`Self::verify`].
    pub policy: Option<InvitePolicy>,
    /// APPENDED (V4): signed directional role grant (`Member`, `Viewer`, or `Drop`).
    /// `None` on legacy V1/V2/V3 records (which default to [`Role::Member`]).
    /// Covered fail-closed by [`Self::verify`].
    pub grant: Option<InviteGrant>,
}

/// An invite record as riftpipe ≤ 0.1.11 writes it (no label, no policy, no grant).
#[derive(Serialize, Deserialize)]
struct InviteRecordV1 {
    link: InviteLink,
    by: DeviceId,
    created_ms: u64,
    sig: Vec<u8>,
    revoked: Option<Revocation>,
}

impl From<InviteRecordV1> for InviteRecord {
    fn from(r: InviteRecordV1) -> Self {
        InviteRecord {
            link: r.link,
            by: r.by,
            created_ms: r.created_ms,
            sig: r.sig,
            revoked: r.revoked,
            label: None,
            policy: None,
            grant: None,
        }
    }
}

/// An invite record as riftpipe 0.1.12–0.1.24 writes it (has label, no policy, no grant).
#[derive(Serialize, Deserialize)]
struct InviteRecordV2 {
    link: InviteLink,
    by: DeviceId,
    created_ms: u64,
    sig: Vec<u8>,
    revoked: Option<Revocation>,
    label: Option<InviteLabel>,
}

impl From<InviteRecordV2> for InviteRecord {
    fn from(r: InviteRecordV2) -> Self {
        InviteRecord {
            link: r.link,
            by: r.by,
            created_ms: r.created_ms,
            sig: r.sig,
            revoked: r.revoked,
            label: r.label,
            policy: None,
            grant: None,
        }
    }
}

/// An invite record as V3 writes it (has label and policy, no grant).
#[derive(Serialize, Deserialize)]
struct InviteRecordV3 {
    link: InviteLink,
    by: DeviceId,
    created_ms: u64,
    sig: Vec<u8>,
    revoked: Option<Revocation>,
    label: Option<InviteLabel>,
    policy: Option<InvitePolicy>,
}

impl From<InviteRecordV3> for InviteRecord {
    fn from(r: InviteRecordV3) -> Self {
        InviteRecord {
            link: r.link,
            by: r.by,
            created_ms: r.created_ms,
            sig: r.sig,
            revoked: r.revoked,
            label: r.label,
            policy: r.policy,
            grant: None,
        }
    }
}

fn record_msg(link: &InviteLink, by: &DeviceId, created_ms: u64) -> Vec<u8> {
    postcard::to_allocvec(&(RECORD_SIG_TAG, link, by, created_ms)).expect("encode")
}

fn record_msg_with_policy(
    link: &InviteLink,
    by: &DeviceId,
    created_ms: u64,
    max_uses: Option<u32>,
    approval: ApprovalPolicy,
) -> Vec<u8> {
    postcard::to_allocvec(&(RECORD_POLICY_SIG_TAG, link, by, created_ms, max_uses, approval)).expect("encode")
}

fn record_msg_with_policy_and_grant(
    link: &InviteLink,
    by: &DeviceId,
    created_ms: u64,
    policy: Option<(Option<u32>, ApprovalPolicy)>,
    role: Role,
    drop_prefix: &Option<String>,
) -> Vec<u8> {
    postcard::to_allocvec(&(
        RECORD_GRANT_SIG_TAG,
        link,
        by,
        created_ms,
        policy,
        role,
        drop_prefix,
    ))
    .expect("encode")
}

fn revoke_msg(id: &InviteId, by: &DeviceId, at_ms: u64) -> Vec<u8> {
    postcard::to_allocvec(&(REVOKE_SIG_TAG, id, by, at_ms)).expect("encode")
}

/// Where an invite stands at some moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteStatus {
    Live,
    Revoked,
    Expired,
}

impl InviteRecord {
    /// `by`'s record of `link`, made at `created_ms`.
    pub fn create(by: &DeviceKey, link: InviteLink, created_ms: u64) -> Self {
        let sig = by.sign(&record_msg(&link, &by.id(), created_ms)).to_vec();
        InviteRecord { link, by: by.id(), created_ms, sig, revoked: None, label: None, policy: None, grant: None }
    }

    /// Create an invite record with an explicit usage/approval policy and directional role grant.
    ///
    /// Returns `None` if `role == Role::Admin`, `max_uses == Some(0)`, or `drop_prefix` is
    /// invalid or supplied for a non-`Drop` role.
    /// When `role == Role::Member && drop_prefix.is_none()`, leaves `grant: None` so existing
    /// read-write invites remain maximally wire-compatible with V3 records.
    pub fn create_with_policy_and_grant(
        by: &DeviceKey,
        link: InviteLink,
        created_ms: u64,
        max_uses: Option<u32>,
        approval: ApprovalPolicy,
        role: Role,
        drop_prefix: Option<String>,
    ) -> Option<Self> {
        if role == Role::Admin || max_uses == Some(0) {
            return None;
        }
        if let Some(ref p) = drop_prefix {
            if role != Role::Drop || !is_valid_drop_prefix(p) {
                return None;
            }
        }
        if role == Role::Member && drop_prefix.is_none() {
            return Some(Self::create(by, link, created_ms).with_policy(by, max_uses, approval));
        }
        let by_id = by.id();
        let policy_sig = by.sign(&policy_msg(&link.id(), &by_id, max_uses, approval)).to_vec();
        let policy = InvitePolicy { max_uses, approval, sig: policy_sig };
        let grant_sig = by.sign(&grant_msg(&link.id(), &by_id, role, &drop_prefix)).to_vec();
        let grant = InviteGrant { role, drop_prefix, sig: grant_sig };
        let sig = by
            .sign(&record_msg_with_policy_and_grant(
                &link,
                &by_id,
                created_ms,
                Some((max_uses, approval)),
                grant.role,
                &grant.drop_prefix,
            ))
            .to_vec();
        Some(InviteRecord {
            link,
            by: by_id,
            created_ms,
            sig,
            revoked: None,
            label: None,
            policy: Some(policy),
            grant: Some(grant),
        })
    }

    /// Signed by its maker (and its revocation by the revoker), for board `board`.
    pub fn verify(&self, board: &BoardId) -> bool {
        let sig_ok = match (&self.policy, &self.grant) {
            (policy, Some(g)) => {
                let policy_ok = policy.is_none() || self.valid_policy().is_some();
                let policy_tuple = policy.as_ref().map(|p| (p.max_uses, p.approval));
                self.valid_grant().is_some()
                    && policy_ok
                    && verify(
                        &self.by,
                        &record_msg_with_policy_and_grant(
                            &self.link,
                            &self.by,
                            self.created_ms,
                            policy_tuple,
                            g.role,
                            &g.drop_prefix,
                        ),
                        &self.sig,
                    )
            }
            (Some(p), None) => {
                self.valid_policy().is_some()
                    && verify(
                        &self.by,
                        &record_msg_with_policy(&self.link, &self.by, self.created_ms, p.max_uses, p.approval),
                        &self.sig,
                    )
            }
            (None, None) => verify(&self.by, &record_msg(&self.link, &self.by, self.created_ms), &self.sig),
        };
        self.link.board == *board
            && sig_ok
            && self.revoked.as_ref().is_none_or(|r| verify(&r.by, &revoke_msg(&self.link.id(), &r.by, r.at_ms), &r.sig))
    }

    /// Revoke it as `by` at `at_ms` (a revoked invite stays revoked).
    pub fn revoke(&mut self, by: &DeviceKey, at_ms: u64) {
        if self.revoked.is_none() {
            let sig = by.sign(&revoke_msg(&self.link.id(), &by.id(), at_ms)).to_vec();
            self.revoked = Some(Revocation { by: by.id(), at_ms, sig });
        }
    }

    pub fn status(&self, now: u64) -> InviteStatus {
        if self.revoked.is_some() {
            InviteStatus::Revoked
        } else if self.link.expired(now) {
            InviteStatus::Expired
        } else {
            InviteStatus::Live
        }
    }

    /// The record file's text: a header line, then the hex of the encoded record.
    pub fn encode(&self) -> String {
        format!("{RECORD_HEADER}\n{}\n", hex(&postcard::to_allocvec(self).expect("encode")))
    }

    pub fn decode(text: &str) -> Option<Self> {
        let mut lines = text.lines();
        if lines.next()? != RECORD_HEADER {
            return None;
        }
        let bytes = parse_hex_vec(lines.next()?.trim())?;
        postcard::from_bytes::<InviteRecord>(&bytes)
            .ok()
            .or_else(|| postcard::from_bytes::<InviteRecordV3>(&bytes).ok().map(Into::into))
            .or_else(|| postcard::from_bytes::<InviteRecordV2>(&bytes).ok().map(Into::into))
            .or_else(|| postcard::from_bytes::<InviteRecordV1>(&bytes).ok().map(Into::into))
    }

    /// Label it, signed by its maker `by` (who must be [`Self::by`]): `target` is dropped unless [`is_target`],
    /// `title` and `by_name` are cleaned as names are.
    pub fn with_label(mut self, by: &DeviceKey, target: Option<&str>, title: &str, by_name: &str) -> Self {
        let target = target.filter(|t| is_target(t)).map(str::to_string);
        let (title, by_name) = (clean_name(title), clean_name(by_name));
        let sig = by.sign(&label_msg(&self.link.id(), &self.by, &target, &title, &by_name)).to_vec();
        self.label = Some(InviteLabel { target, title, by_name, sig });
        self
    }

    /// The label, if its maker signed it and it is canonical; `None` otherwise (an invalid label is ignored).
    pub fn valid_label(&self) -> Option<&InviteLabel> {
        self.label.as_ref().filter(|l| {
            l.target.as_deref().is_none_or(is_target)
                && is_canonical_name(&l.title)
                && is_canonical_name(&l.by_name)
                && verify(&self.by, &label_msg(&self.link.id(), &self.by, &l.target, &l.title, &l.by_name), &l.sig)
        })
    }
    /// Attach a signed usage/approval policy (maker `by` must be [`Self::by`]).
    /// `max_uses: Some(0)` is clamped to `Some(1)`.
    pub fn with_policy(mut self, by: &DeviceKey, max_uses: Option<u32>, approval: ApprovalPolicy) -> Self {
        let max_uses = max_uses.map(|n| n.max(1));
        self.sig = match &self.grant {
            Some(g) => by
                .sign(&record_msg_with_policy_and_grant(
                    &self.link,
                    &self.by,
                    self.created_ms,
                    Some((max_uses, approval)),
                    g.role,
                    &g.drop_prefix,
                ))
                .to_vec(),
            None => by
                .sign(&record_msg_with_policy(&self.link, &self.by, self.created_ms, max_uses, approval))
                .to_vec(),
        };
        let sig = by.sign(&policy_msg(&self.link.id(), &self.by, max_uses, approval)).to_vec();
        self.policy = Some(InvitePolicy { max_uses, approval, sig });
        self
    }

    /// The policy, if present, well-formed (`max_uses != Some(0)`), and validly signed by [`Self::by`].
    pub fn valid_policy(&self) -> Option<&InvitePolicy> {
        self.policy.as_ref().filter(|p| {
            p.max_uses != Some(0) && verify(&self.by, &policy_msg(&self.link.id(), &self.by, p.max_uses, p.approval), &p.sig)
        })
    }

    /// The role grant, if present, well-formed (never `Admin`; valid drop prefix only on `Drop`),
    /// and validly signed by [`Self::by`].
    pub fn valid_grant(&self) -> Option<&InviteGrant> {
        self.grant.as_ref().filter(|g| {
            if g.role == Role::Admin {
                return false;
            }
            if let Some(ref p) = g.drop_prefix {
                if g.role != Role::Drop || !is_valid_drop_prefix(p) {
                    return false;
                }
            }
            verify(&self.by, &grant_msg(&self.link.id(), &self.by, g.role, &g.drop_prefix), &g.sig)
        })
    }

    /// Effective role granted by this invite (defaults to [`Role::Member`] on legacy V1/V2/V3 records).
    pub fn effective_role(&self) -> Role {
        self.valid_grant().map_or(Role::Member, |g| g.role)
    }

    /// Maximum number of approvals permitted by this invite, or `None` if unlimited.
    pub fn max_uses(&self) -> Option<u32> {
        self.valid_policy().and_then(|p| p.max_uses)
    }

    /// Approval policy for this invite (defaults to [`ApprovalPolicy::Manual`]).
    pub fn approval_policy(&self) -> ApprovalPolicy {
        self.valid_policy().map_or(ApprovalPolicy::Manual, |p| p.approval)
    }

    /// Old enough to delete at `now`: [`INVITE_PRUNE_GRACE_MS`] past its expiry, whether it expired or was revoked
    /// (a revoked invite stays until it expires, to answer "revoked").
    pub fn prunable(&self, now: u64) -> bool {
        now >= self.link.expires_ms.saturating_add(INVITE_PRUNE_GRACE_MS)
    }
}

/// A request to join, sent on an invite's channel.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct InviteRequest {
    /// The requester's signed join request (device id, encryption key, name).
    pub request: JoinRequest,
    /// Fresh per request; the answer is bound to it.
    pub nonce: [u8; 16],
    /// When the requester sent it (its clock, ms since the epoch).
    pub sent_ms: u64,
    /// Signature by `request.device_id` over [`request_msg`].
    pub sig: Vec<u8>,
}

fn request_msg(invite: &InviteId, device: &DeviceId, nonce: &[u8; 16], sent_ms: u64) -> Vec<u8> {
    postcard::to_allocvec(&(REQUEST_SIG_TAG, invite, device, nonce, sent_ms)).expect("encode")
}

impl InviteRequest {
    /// A request on invite `invite` from `key`, shown to the owner as `name` (cleaned to
    /// the canonical form, as Ask to edit's is).
    pub fn create(key: &DeviceKey, name: &str, invite: &InviteId, nonce: [u8; 16], sent_ms: u64) -> Self {
        let request = JoinRequest::create(key, clean_name(name));
        let sig = key.sign(&request_msg(invite, &request.device_id, &nonce, sent_ms)).to_vec();
        InviteRequest { request, nonce, sent_ms, sig }
    }

    /// Authentic for invite `invite`: both signatures verify and the name is canonical.
    pub fn verify(&self, invite: &InviteId) -> bool {
        self.request.verify()
            && is_canonical_name(&self.request.name)
            && verify(&self.request.device_id, &request_msg(invite, &self.request.device_id, &self.nonce, self.sent_ms), &self.sig)
    }
}

/// An owner device's answer to one [`InviteRequest`], signed by the answering device. The
/// board's other owner devices check `by` against their trust log and clear the request
/// too. The requester doesn't hold the trust log: an approval proves itself by opening to
/// the board the link names; a deny, revoked or expired answer is taken on trust.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct InviteAnswer {
    /// The requester's device id.
    pub device: DeviceId,
    /// The answered request's nonce.
    pub nonce: [u8; 16],
    pub verdict: Verdict,
    /// The answering device.
    pub by: DeviceId,
    /// The answering device's name, shown to the requester ("Approved by …").
    pub by_name: String,
    /// Signature by `by` over [`answer_msg`].
    pub sig: Vec<u8>,
}

fn answer_msg(invite: &InviteId, device: &DeviceId, nonce: &[u8; 16], verdict: &Verdict, by_name: &str) -> Vec<u8> {
    postcard::to_allocvec(&(ANSWER_SIG_TAG, invite, device, nonce, verdict, by_name)).expect("encode")
}

impl InviteAnswer {
    /// `by`'s answer `verdict` on invite `invite` to the request (`device`, `nonce`),
    /// naming itself `by_name` (cleaned).
    pub fn create(by: &DeviceKey, by_name: &str, invite: &InviteId, device: DeviceId, nonce: [u8; 16], verdict: Verdict) -> Self {
        let by_name = clean_name(by_name);
        let sig = by.sign(&answer_msg(invite, &device, &nonce, &verdict, &by_name)).to_vec();
        InviteAnswer { device, nonce, verdict, by: by.id(), by_name, sig }
    }

    /// Signed by `by` for invite `invite`, with a canonical name.
    pub fn verify(&self, invite: &InviteId) -> bool {
        is_canonical_name(&self.by_name) && verify(&self.by, &answer_msg(invite, &self.device, &self.nonce, &self.verdict, &self.by_name), &self.sig)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Approved: the board's link, sealed to the requester.
    Approve(SealedLink),
    /// Declined.
    Deny,
    /// The invite was revoked.
    Revoked,
    /// The invite has expired.
    Expired,
}

/// What travels on an invite's channel.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum InviteMsg {
    Ask(InviteRequest),
    Answer(InviteAnswer),
}

impl InviteMsg {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(self).expect("encode")
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        postcard::from_bytes(bytes).ok()
    }
}

/// A board link sealed to one requester's X25519 key: an ephemeral X25519 key does ECDH
/// with it, and the link is sealed with XChaCha20-Poly1305 under a key derived from the
/// shared secret, with `(invite id, device, nonce)` as associated data.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SealedLink {
    pub eph_pub: [u8; 32],
    pub nonce: [u8; 24],
    pub ct: Vec<u8>,
}

fn seal_cipher(shared: &[u8; 32]) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(&Key::from(blake3::derive_key(INVITE_SEAL_CONTEXT, shared)))
}

fn seal_aad(invite: &InviteId, device: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&(INVITE_SEAL_CONTEXT, invite, device, nonce)).expect("encode")
}

/// Seal board link `link` on invite `invite` to the requester of `req` (to the encryption
/// key its safety code covers).
pub fn seal_board_link(link: &str, invite: &InviteId, req: &InviteRequest) -> SealedLink {
    let mut eph = [0u8; 32];
    getrandom::getrandom(&mut eph).expect("OS RNG unavailable");
    let eph = StaticSecret::from(eph);
    let shared = eph.diffie_hellman(&PublicKey::from(req.request.enc_pub)).to_bytes();
    let mut nonce = [0u8; 24];
    getrandom::getrandom(&mut nonce).expect("OS RNG unavailable");
    let aad = seal_aad(invite, &req.request.device_id, &req.nonce);
    let ct = seal_cipher(&shared)
        .encrypt(&XNonce::from(nonce), Payload { msg: link.as_bytes(), aad: &aad })
        .expect("seal");
    SealedLink { eph_pub: PublicKey::from(&eph).to_bytes(), nonce, ct }
}

/// Open a link sealed by [`seal_board_link`] for our request (`device`, `nonce`) on invite
/// `invite`. `None` unless it was sealed to `me` for exactly that request.
pub fn open_board_link(sealed: &SealedLink, me: &ClientEncKey, invite: &InviteId, device: &DeviceId, nonce: &[u8; 16]) -> Option<String> {
    let shared = me.diffie_hellman(&sealed.eph_pub);
    let aad = seal_aad(invite, device, nonce);
    let pt = seal_cipher(&shared).decrypt(&XNonce::from(sealed.nonce), Payload { msg: &sealed.ct, aad: &aad }).ok()?;
    String::from_utf8(pt).ok()
}

/// How a requester's request ended.
#[derive(Debug, Clone, PartialEq)]
pub enum InviteOutcome {
    /// Approved: open the board at `link`.
    Approved { link: String, by_name: String },
    Denied { by_name: String },
    Revoked,
    Expired,
}

/// A requester's pending request: what to send, when to re-send it, and which answer to
/// accept.
pub struct InviteAsk {
    invite: InviteLink,
    id: InviteId,
    key: DeviceKey,
    req: InviteRequest,
    schedule: AskReannounce,
}

impl InviteAsk {
    /// Ask on `invite` as `key`, named `name`, at `now`. Send [`Self::message`] now.
    pub fn new(key: DeviceKey, name: &str, invite: InviteLink, nonce: [u8; 16], now: u64) -> Self {
        let id = invite.id();
        let req = InviteRequest::create(&key, name, &id, nonce, now);
        let mut schedule = AskReannounce::default();
        schedule.on_sent(now);
        InviteAsk { invite, id, key, req, schedule }
    }

    /// The request to (re-)send.
    pub fn message(&self) -> InviteMsg {
        InviteMsg::Ask(self.req.clone())
    }

    /// The code both screens show: the request's [`JoinRequest::safety_code`].
    pub fn safety_code(&self) -> String {
        self.req.request.safety_code()
    }

    pub fn invite(&self) -> &InviteLink {
        &self.invite
    }

    /// Re-send now, on the backed-off clock? A re-send is re-signed with the same nonce at
    /// `now`, so it stays inside the owners' clock-skew window however long the page waits.
    pub fn due(&mut self, now: u64) -> Option<InviteMsg> {
        self.schedule.due(now).then(|| self.resign(now))
    }

    /// A peer joined the channel (maybe an owner device that just opened the board):
    /// re-send now unless we just did.
    pub fn nudge(&mut self, now: u64) -> Option<InviteMsg> {
        self.schedule.nudge(now).then(|| self.resign(now))
    }
    /// Re-send immediately regardless of the nudge cooldown (used when the first gossip
    /// neighbor connects after the initial `peers == 0` send went out into an empty topic).
    pub(crate) fn send_now(&mut self, now: u64) -> InviteMsg {
        self.schedule.on_sent(now);
        self.resign(now)
    }


    fn resign(&mut self, now: u64) -> InviteMsg {
        let sig = self.key.sign(&request_msg(&self.id, &self.req.request.device_id, &self.req.nonce, now)).to_vec();
        self.req.sent_ms = now;
        self.req.sig = sig;
        self.message()
    }

    /// An answer arrived. `Some` once it settles our request: a deny, revoked or expired
    /// answer to it, or an approval sealed to our key for it whose link's board has the
    /// invite's board id (`topic_of_link` reads a link's board topic). Anything else —
    /// another request's answer, a forgery, a link to another board — is `None`, and we
    /// keep waiting.
    pub fn receive(&self, answer: &InviteAnswer, topic_of_link: impl Fn(&str) -> Option<[u8; 32]>) -> Option<InviteOutcome> {
        if answer.device != self.req.request.device_id || answer.nonce != self.req.nonce || !answer.verify(&self.id) {
            return None;
        }
        match &answer.verdict {
            Verdict::Deny => Some(InviteOutcome::Denied { by_name: answer.by_name.clone() }),
            Verdict::Revoked => Some(InviteOutcome::Revoked),
            Verdict::Expired => Some(InviteOutcome::Expired),
            Verdict::Approve(sealed) => {
                let me = ClientEncKey::from_seed(&self.key.seed());
                let link = open_board_link(sealed, &me, &self.id, &self.req.request.device_id, &self.req.nonce)?;
                let topic = topic_of_link(&link)?;
                (board_id_of(&topic) == self.invite.board).then(|| InviteOutcome::Approved { link, by_name: answer.by_name.clone() })
            }
        }
    }
}

/// What [`InviteInbox::offer`] did with a request.
#[derive(Debug, PartialEq)]
pub enum Offered {
    /// A new request, or a pending one that changed (new name or nonce): show it.
    Shown,
    /// Already pending and unchanged (a re-send): nothing to show.
    Pending,
    /// Already answered: send this answer again (the first may have been lost).
    Answered(Box<InviteAnswer>),
    /// Dropped: inauthentic, stale, over the rate limit, or the inbox is full.
    Dropped,
}

/// A pending request with the invite it came in on.
#[derive(Debug, Clone, PartialEq)]
pub struct Pending {
    pub invite: InviteId,
    pub req: InviteRequest,
}

/// An owner device's pending requests on one board, across its invites: one row per
/// device, rate-limited, expired once the requester stops re-sending.
#[derive(Debug, Default)]
pub struct InviteInbox {
    /// Pending requests with when each was last heard.
    rows: Vec<(Pending, u64)>,
    /// When each recently accepted new row arrived (the rate limit).
    recent: Vec<u64>,
    /// Answers given, with when, re-sent to a re-asked request for [`ANSWER_KEEP_MS`].
    answered: Vec<(InviteAnswer, u64)>,
}

impl InviteInbox {
    /// Take in `req`, received at `now` on invite `invite`'s channel (a live invite: the
    /// caller answers requests on a revoked or expired one itself).
    pub fn offer(&mut self, req: InviteRequest, invite: &InviteId, now: u64) -> Offered {
        self.prune(now);
        if now.abs_diff(req.sent_ms) > REQUEST_MAX_SKEW_MS || !req.verify(invite) {
            return Offered::Dropped;
        }
        let device = req.request.device_id;
        if let Some((answer, _)) = self.answered.iter().find(|(a, _)| a.device == device && a.nonce == req.nonce) {
            return Offered::Answered(Box::new(answer.clone()));
        }
        if let Some((row, seen)) = self.rows.iter_mut().find(|(p, _)| p.req.request.device_id == device) {
            let changed = row.req.nonce != req.nonce || row.req.request.name != req.request.name || row.invite != *invite;
            *row = Pending { invite: *invite, req };
            *seen = now;
            return if changed { Offered::Shown } else { Offered::Pending };
        }
        if self.rows.len() >= INBOX_MAX || self.recent.len() >= RATE_MAX {
            return Offered::Dropped;
        }
        self.recent.push(now);
        self.rows.push((Pending { invite: *invite, req }, now));
        Offered::Shown
    }

    /// Drop expired rows, rate-limit stamps and kept answers. `true` if a row went.
    pub fn prune(&mut self, now: u64) -> bool {
        let before = self.rows.len();
        self.rows.retain(|(_, seen)| now.saturating_sub(*seen) < REQUEST_EXPIRE_MS);
        self.recent.retain(|t| now.saturating_sub(*t) < RATE_WINDOW_MS);
        self.answered.retain(|(_, t)| now.saturating_sub(*t) < ANSWER_KEEP_MS);
        self.rows.len() != before
    }

    /// Drop the rows that came in on invites `gone` (revoked or expired). `true` if a row went.
    pub fn drop_invites(&mut self, gone: impl Fn(&InviteId) -> bool) -> bool {
        let before = self.rows.len();
        self.rows.retain(|(p, _)| !gone(&p.invite));
        self.rows.len() != before
    }

    /// The pending requests, oldest first.
    pub fn pending(&self) -> impl Iterator<Item = &Pending> {
        self.rows.iter().map(|(p, _)| p)
    }

    /// The pending request from `device`, if any.
    pub fn get(&self, device: &DeviceId) -> Option<&Pending> {
        self.rows.iter().find(|(p, _)| p.req.request.device_id == *device).map(|(p, _)| p)
    }
    /// Cached answer for an exact `(invite, device, nonce)` within [`ANSWER_KEEP_MS`].
    pub fn answered_for(&self, invite: &InviteId, device: &DeviceId, nonce: &[u8; 16], now_ms: u64) -> Option<&InviteAnswer> {
        self.answered
            .iter()
            .find(|(a, t)| {
                now_ms.saturating_sub(*t) < ANSWER_KEEP_MS
                    && a.device == *device
                    && a.nonce == *nonce
                    && a.verify(invite)
            })
            .map(|(a, _)| a)
    }

    /// Answer `device`'s pending request with `verdict` (built from the request, e.g. a
    /// link sealed to it), signed by `by` as `by_name`, at `now`: the row goes, and the
    /// answer is kept to re-send. `None` if no request from `device` is pending.
    pub fn answer(
        &mut self,
        by: &DeviceKey,
        by_name: &str,
        device: &DeviceId,
        verdict: impl FnOnce(&Pending) -> Verdict,
        now: u64,
    ) -> Option<(InviteId, InviteAnswer)> {
        let at = self.rows.iter().position(|(p, _)| p.req.request.device_id == *device)?;
        let (pending, _) = self.rows.remove(at);
        let answer = InviteAnswer::create(by, by_name, &pending.invite, *device, pending.req.nonce, verdict(&pending));
        self.answered.push((answer.clone(), now));
        Some((pending.invite, answer))
    }

    /// Another owner device answered (the caller checked `answer` is signed by one that
    /// may answer): clear the matching pending row and keep the answer to re-send.
    /// `true` if a row went.
    pub fn settle(&mut self, answer: InviteAnswer, now: u64) -> bool {
        let before = self.rows.len();
        self.rows.retain(|(p, _)| !(p.req.request.device_id == answer.device && p.req.nonce == answer.nonce));
        let settled = self.rows.len() != before;
        if settled {
            self.answered.push((answer, now));
        }
        settled
    }
}

/// Whether a filename inside [`INVITES_DIR`] is an invite record file.
pub fn is_record_filename(name: &str) -> bool {
    name.ends_with(".rec")
}

/// Decode and verify an invite record loaded from `INVITES_DIR/{name}` for `board`,
/// checking `honors(maker, revoker)` against the board's trust state.
pub fn decode_honored_record(
    name: &str,
    text: &str,
    board: &BoardId,
    honors: impl FnOnce(DeviceId, Option<DeviceId>) -> bool,
) -> Option<InviteRecord> {
    if !is_record_filename(name) {
        return None;
    }
    let rec = InviteRecord::decode(text)?;
    let revoker = rec.revoked.as_ref().map(|r| r.by);
    let expected = format!("{INVITES_DIR}/{name}");
    if rec.verify(board) && honors(rec.by, revoker) && record_path(&rec.link.id()) == expected {
        Some(rec)
    } else {
        None
    }
}

/// Whether `text` is a decodable invite record for `board` that is [`prunable`](InviteRecord::prunable) at `now_ms`.
pub fn is_prunable_record(text: &str, board: &BoardId, now_ms: u64) -> bool {
    InviteRecord::decode(text).is_some_and(|rec| rec.link.board == *board && rec.prunable(now_ms))
}

/// Select up to [`PRUNE_MAX`] record paths from `(name_or_path, text)` entries that belong to
/// `board` and are [`prunable`](InviteRecord::prunable) at `now_ms`.
pub fn prune_records<'a, I>(files: I, board: &BoardId, now_ms: u64) -> Vec<String>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut out = Vec::new();
    for (path, text) in files {
        if out.len() >= PRUNE_MAX {
            break;
        }
        if !is_record_filename(path) {
            continue;
        }
        if is_prunable_record(text, board, now_ms) {
            out.push(path.to_string());
        }
    }
    out
}

/// Channels to join and leave so the host sits on every non-expired invite record
/// (including revoked ones, so requests on them are answered [`Verdict::Revoked`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelDiff {
    pub join: Vec<InviteLink>,
    pub leave: Vec<InviteId>,
}

/// Compute which invite channels to join and leave given `records` and currently `active` channels at `now_ms`.
pub fn diff_channels(
    records: &BTreeMap<InviteId, InviteRecord>,
    active: &BTreeSet<InviteId>,
    now_ms: u64,
) -> ChannelDiff {
    let mut wanted: BTreeMap<InviteId, InviteLink> = BTreeMap::new();
    for (id, rec) in records {
        if !rec.link.expired(now_ms) {
            wanted.insert(*id, rec.link);
        }
    }
    let leave: Vec<InviteId> = active.iter().filter(|id| !wanted.contains_key(*id)).copied().collect();
    let join: Vec<InviteLink> = wanted
        .into_iter()
        .filter(|(id, _)| !active.contains(id))
        .map(|(_, link)| link)
        .collect();
    ChannelDiff { join, leave }
}

/// Why an invite link cannot be activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivateError {
    WrongBoard,
    Revoked,
    Expired,
}

impl ActivateError {
    pub fn as_str(self) -> &'static str {
        match self {
            ActivateError::WrongBoard => "that invite is for another board",
            ActivateError::Revoked => "that invite was revoked",
            ActivateError::Expired => "that invite has expired",
        }
    }
}

/// Outcome of pre-checking whether an invite link needs to be written to storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivateCheck {
    /// Already recorded and live: resolve at once without rewriting.
    AlreadyLive,
    /// Not known live yet: check storage / write a fresh record.
    NeedsWrite,
}

/// Validate an existing on-disk invite record read during activation (e.g. written by another tab).
/// Returns `Ok(ActivateCheck::AlreadyLive)` if it is already honored and live, `Err(...)` if it is
/// honored and revoked/expired, or `Ok(ActivateCheck::NeedsWrite)` if undecodable or unhonored.
pub fn check_existing_record(
    text: &str,
    id: &InviteId,
    board: &BoardId,
    honors: impl FnOnce(DeviceId, Option<DeviceId>) -> bool,
    now_ms: u64,
) -> Result<ActivateCheck, ActivateError> {
    let Some(rec) = InviteRecord::decode(text) else {
        return Ok(ActivateCheck::NeedsWrite);
    };
    let revoker = rec.revoked.as_ref().map(|r| r.by);
    if rec.link.id() == *id && rec.verify(board) && honors(rec.by, revoker) {
        match rec.status(now_ms) {
            InviteStatus::Live => Ok(ActivateCheck::AlreadyLive),
            InviteStatus::Revoked => Err(ActivateError::Revoked),
            InviteStatus::Expired => Err(ActivateError::Expired),
        }
    } else {
        Ok(ActivateCheck::NeedsWrite)
    }
}

/// Side effects emitted by [`InviteHostMachine`] for a platform shell to execute.
#[derive(Debug, Clone, PartialEq)]
pub enum InviteHostEffect {
    /// Re-read the board's invite records (`invites/*.rec`) and pass them to
    /// [`InviteHostMachine::on_records_loaded`].
    ReadRecords,
    /// Delete up to [`PRUNE_MAX`] prunable invite records from storage.
    PruneRecords,
    /// Subscribe to gossip + rendezvous for this invite's channel (`link.channel_secret()`), then
    /// call [`InviteHostMachine::on_channel_joined`].
    JoinChannel(InviteLink),
    /// Unsubscribe from this invite's channel.
    LeaveChannel(InviteId),
    /// Seal and broadcast `msg` on `invite`'s channel.
    Send { invite: InviteId, msg: InviteMsg },
    /// Notify the UI (`riftpipe:invite`) that invites or pending requests changed.
    NotifyUi,
    /// A verified Ask arrived on a live [`ApprovalPolicy::Auto`] invite with remaining uses;
    /// the host shell should execute its atomic approval sequence immediately.
    AutoApprove { invite: InviteId, device: DeviceId },
}

/// Prepared atomic approval plan returned by [`InviteHostMachine::prepare_approval`].
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalPlan {
    pub invite: InviteId,
    pub pending: Pending,
    pub next_uses: u32,
    /// True if this approval reaches `max_uses` and the invite must be revoked.
    pub exhausts: bool,
}

/// Sans-I/O host-side invite lifecycle policy: record refresh & prune cadence, active channel
/// reconciliation, inbox maintenance, and request/answer handling.
#[derive(Debug)]
pub struct InviteHostMachine {
    board: BoardId,
    records: BTreeMap<InviteId, InviteRecord>,
    channels: BTreeSet<InviteId>,
    inbox: InviteInbox,
    uses: BTreeMap<InviteId, u32>,
    last_read_ms: Option<u64>,
    last_prune_ms: Option<u64>,
}

impl InviteHostMachine {
    pub fn new(board: BoardId) -> Self {
        Self {
            board,
            records: BTreeMap::new(),
            channels: BTreeSet::new(),
            inbox: InviteInbox::default(),
            uses: BTreeMap::new(),
            last_read_ms: None,
            last_prune_ms: None,
        }
    }

    pub fn board(&self) -> BoardId {
        self.board
    }

    pub fn records(&self) -> &BTreeMap<InviteId, InviteRecord> {
        &self.records
    }

    pub fn record_for_invite(&self, id: &InviteId) -> Option<&InviteRecord> {
        self.records.get(id)
    }

    pub fn channels(&self) -> &BTreeSet<InviteId> {
        &self.channels
    }

    pub fn inbox(&self) -> &InviteInbox {
        &self.inbox
    }
    /// Merge persisted per-invite usage counts (taking the max so counts never move backward).
    pub fn load_uses(&mut self, uses: BTreeMap<InviteId, u32>) {
        for (id, count) in uses {
            let entry = self.uses.entry(id).or_insert(0);
            *entry = (*entry).max(count);
        }
    }

    /// Recorded approval count for `id`.
    pub fn uses_of(&self, id: &InviteId) -> u32 {
        self.uses.get(id).copied().unwrap_or(0)
    }

    /// All recorded approval counts.
    pub fn uses(&self) -> &BTreeMap<InviteId, u32> {
        &self.uses
    }

    /// Whether `id` has a `max_uses` cap that has been reached or exceeded.
    pub fn is_exhausted(&self, id: &InviteId) -> bool {
        self.records.get(id).and_then(|r| r.max_uses()).is_some_and(|max| self.uses_of(id) >= max)
    }

    /// Prepare an atomic approval plan for `device`'s live pending request.
    pub fn prepare_approval(&self, device: &DeviceId, now_ms: u64) -> Option<ApprovalPlan> {
        let pending = self.live_pending_for(device, now_ms)?.clone();
        if !self.channels.contains(&pending.invite) || self.is_exhausted(&pending.invite) {
            return None;
        }
        let rec = self.records.get(&pending.invite)?;
        let next_uses = self.uses_of(&pending.invite).saturating_add(1);
        let exhausts = rec.max_uses().is_some_and(|max| next_uses >= max);
        Some(ApprovalPlan { invite: pending.invite, pending, next_uses, exhausts })
    }

    /// Commit a prepared approval after durable side effects (usage persist, revocation persist,
    /// member grant) succeed. If `plan.exhausts`, any other queued pending requesters on the same
    /// invite are answered with [`Verdict::Revoked`].
    #[allow(clippy::too_many_arguments)]
    pub fn commit_approval(
        &mut self,
        by: &DeviceKey,
        by_name: &str,
        device: &DeviceId,
        plan: &ApprovalPlan,
        sealed: SealedLink,
        revoked_record: Option<InviteRecord>,
        now_ms: u64,
    ) -> Option<Vec<InviteHostEffect>> {
        if !self.channels.contains(&plan.invite) {
            return None;
        }
        let (invite, answer) = self.inbox.answer(by, by_name, device, |_| Verdict::Approve(sealed), now_ms)?;
        self.uses.insert(plan.invite, plan.next_uses);
        if let Some(revoked) = revoked_record {
            self.records.insert(plan.invite, revoked);
        }
        let mut effects = vec![InviteHostEffect::Send { invite, msg: InviteMsg::Answer(answer) }];
        if plan.exhausts {
            let losers: Vec<DeviceId> = self
                .inbox
                .pending()
                .filter(|p| p.invite == plan.invite)
                .map(|p| p.req.request.device_id)
                .collect();
            for loser in losers {
                if let Some((inv, ans)) = self.inbox.answer(by, by_name, &loser, |_| Verdict::Revoked, now_ms) {
                    effects.push(InviteHostEffect::Send { invite: inv, msg: InviteMsg::Answer(ans) });
                }
            }
        }
        effects.push(InviteHostEffect::NotifyUi);
        Some(effects)
    }

    /// Live invites at `now_ms`, newest first (ties broken by invite id).
    pub fn live_invites(&self, now_ms: u64) -> Vec<&InviteRecord> {
        let mut live: Vec<&InviteRecord> = self
            .records
            .values()
            .filter(|r| r.status(now_ms) == InviteStatus::Live && !self.is_exhausted(&r.link.id()))
            .collect();
        live.sort_by(|a, b| b.created_ms.cmp(&a.created_ms).then_with(|| a.link.id().cmp(&b.link.id())));
        live
    }

    /// Pending requests, oldest first.
    pub fn pending_requests(&self) -> impl Iterator<Item = &Pending> {
        self.inbox.pending()
    }

    /// The pending request from `device` whose invite is still [`InviteStatus::Live`] at `now_ms`.
    pub fn live_pending_for(&self, device: &DeviceId, now_ms: u64) -> Option<&Pending> {
        let pending = self.inbox.get(device)?;
        let live = self.records.get(&pending.invite).is_some_and(|r| r.status(now_ms) == InviteStatus::Live);
        live.then_some(pending)
    }

    /// Whether re-reading invite records is due at `now_ms` ([`RECORDS_EVERY_MS`]).
    pub fn read_due(&self, now_ms: u64) -> bool {
        self.last_read_ms.is_none_or(|t| now_ms.saturating_sub(t) >= RECORDS_EVERY_MS)
    }

    /// Whether pruning long-expired invite records is due at `now_ms` ([`PRUNE_EVERY_MS`]).
    pub fn prune_due(&self, now_ms: u64) -> bool {
        self.last_prune_ms.is_none_or(|t| now_ms.saturating_sub(t) >= PRUNE_EVERY_MS)
    }

    /// Periodic tick (`TICK_MS`): requests a record reread every [`RECORDS_EVERY_MS`], otherwise
    /// prunes expired/ended pending requests and notifies the UI if any dropped.
    pub fn on_tick(&mut self, now_ms: u64) -> Vec<InviteHostEffect> {
        if self.read_due(now_ms) {
            self.last_read_ms = Some(now_ms);
            return vec![InviteHostEffect::ReadRecords];
        }
        if self.prune_inbox(now_ms) {
            vec![InviteHostEffect::NotifyUi]
        } else {
            Vec::new()
        }
    }

    /// Explicit wake (e.g. an invite was just created or revoked locally): reread records at once.
    pub fn on_wake(&mut self, now_ms: u64) -> Vec<InviteHostEffect> {
        self.last_read_ms = Some(now_ms);
        vec![InviteHostEffect::ReadRecords]
    }

    /// Apply a freshly loaded set of honored invite records at `now_ms`: diffs active channels,
    /// triggers record pruning if [`PRUNE_EVERY_MS`] has elapsed, prunes ended inbox rows, and
    /// notifies the UI.
    pub fn on_records_loaded(
        &mut self,
        fresh: impl IntoIterator<Item = InviteRecord>,
        now_ms: u64,
    ) -> Vec<InviteHostEffect> {
        self.last_read_ms = Some(now_ms);
        self.records = fresh.into_iter().map(|r| (r.link.id(), r)).collect();
        let diff = diff_channels(&self.records, &self.channels, now_ms);
        let mut effects = Vec::new();
        for id in diff.leave {
            self.channels.remove(&id);
            effects.push(InviteHostEffect::LeaveChannel(id));
        }
        for link in diff.join {
            effects.push(InviteHostEffect::JoinChannel(link));
        }
        if self.prune_due(now_ms) {
            self.last_prune_ms = Some(now_ms);
            effects.push(InviteHostEffect::PruneRecords);
        }
        self.prune_inbox(now_ms);
        effects.push(InviteHostEffect::NotifyUi);
        effects
    }

    /// Mark an invite channel as joined after the shell completes [`InviteHostEffect::JoinChannel`].
    pub fn on_channel_joined(&mut self, id: InviteId) {
        self.channels.insert(id);
    }

    /// Mark an invite channel as closed (e.g. receiver stream ended).
    pub fn on_channel_closed(&mut self, id: &InviteId) {
        self.channels.remove(id);
    }

    /// Record a locally saved invite record immediately (before the wake reread completes).
    pub fn insert_record(&mut self, rec: InviteRecord) {
        self.records.insert(rec.link.id(), rec);
    }

    /// Check whether `link` can be activated against this host's known records at `now_ms`.
    pub fn check_activate(&self, link: &InviteLink, now_ms: u64) -> Result<ActivateCheck, ActivateError> {
        if link.board != self.board {
            return Err(ActivateError::WrongBoard);
        }
        match self.records.get(&link.id()).map(|r| r.status(now_ms)) {
            Some(InviteStatus::Live) => Ok(ActivateCheck::AlreadyLive),
            Some(InviteStatus::Revoked) => Err(ActivateError::Revoked),
            Some(InviteStatus::Expired) => Err(ActivateError::Expired),
            None if link.expired(now_ms) => Err(ActivateError::Expired),
            None => Ok(ActivateCheck::NeedsWrite),
        }
    }

    /// Produce a signed revoked copy of live invite `id` if `may_revoke` permits it.
    pub fn prepare_revoke(
        &self,
        me: &DeviceKey,
        id: &InviteId,
        may_revoke: bool,
        now_ms: u64,
    ) -> Option<InviteRecord> {
        let mut rec = self.records.get(id)?.clone();
        if rec.status(now_ms) != InviteStatus::Live || !may_revoke {
            return None;
        }
        rec.revoke(me, now_ms);
        Some(rec)
    }

    /// Handle a decoded message received on `invite`'s channel at `now_ms`.
    pub fn on_message(
        &mut self,
        invite: InviteId,
        msg: InviteMsg,
        may_answer: bool,
        answerer_may_answer: impl FnOnce(DeviceId) -> bool,
        signer: impl FnOnce() -> DeviceKey,
        now_ms: u64,
    ) -> Vec<InviteHostEffect> {
        match msg {
            InviteMsg::Ask(req) => {
                if !may_answer {
                    return Vec::new();
                }
                if req.verify(&invite) {
                    if let Some(cached) = self.inbox.answered_for(&invite, &req.request.device_id, &req.nonce, now_ms) {
                        return vec![InviteHostEffect::Send { invite, msg: InviteMsg::Answer(cached.clone()) }];
                    }
                }
                let (ended, approval_policy) = match self.records.get(&invite) {
                    None => return Vec::new(),
                    Some(rec) => {
                        let status = match rec.status(now_ms) {
                            InviteStatus::Live if self.is_exhausted(&invite) => Some(Verdict::Revoked),
                            InviteStatus::Live => None,
                            InviteStatus::Revoked => Some(Verdict::Revoked),
                            InviteStatus::Expired => Some(Verdict::Expired),
                        };
                        (status, rec.approval_policy())
                    }
                };
                if let Some(verdict) = ended {
                    if req.verify(&invite) {
                        let me = signer();
                        let answer = InviteAnswer::create(&me, "", &invite, req.request.device_id, req.nonce, verdict);
                        return vec![InviteHostEffect::Send { invite, msg: InviteMsg::Answer(answer) }];
                    }
                    return Vec::new();
                }
                let device = req.request.device_id;
                match self.inbox.offer(req, &invite, now_ms) {
                    Offered::Shown => {
                        if approval_policy == ApprovalPolicy::Auto {
                            vec![InviteHostEffect::NotifyUi, InviteHostEffect::AutoApprove { invite, device }]
                        } else {
                            vec![InviteHostEffect::NotifyUi]
                        }
                    }
                    Offered::Answered(a) => vec![InviteHostEffect::Send { invite, msg: InviteMsg::Answer(*a) }],
                    Offered::Pending | Offered::Dropped => Vec::new(),
                }
            }
            InviteMsg::Answer(a) => {
                if a.verify(&invite) && answerer_may_answer(a.by) && self.inbox.settle(a, now_ms) {
                    vec![InviteHostEffect::NotifyUi]
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// Answer `device`'s pending request, emitting [`InviteHostEffect::Send`] (when its channel is
    /// open) and [`InviteHostEffect::NotifyUi`]. Returns `None` if no pending request exists or the
    /// channel is not currently open.
    pub fn answer_request(
        &mut self,
        by: &DeviceKey,
        by_name: &str,
        device: &DeviceId,
        verdict: impl FnOnce(&Pending) -> Verdict,
        now_ms: u64,
    ) -> Option<Vec<InviteHostEffect>> {
        let invite = self.inbox.get(device)?.invite;
        if !self.channels.contains(&invite) {
            return None;
        }
        let (invite, answer) = self.inbox.answer(by, by_name, device, verdict, now_ms)?;
        Some(vec![
            InviteHostEffect::Send { invite, msg: InviteMsg::Answer(answer) },
            InviteHostEffect::NotifyUi,
        ])
    }

    fn prune_inbox(&mut self, now_ms: u64) -> bool {
        let records = &self.records;
        let uses = &self.uses;
        let dropped = self.inbox.drop_invites(|id| {
            !records.get(id).is_some_and(|r| {
                r.status(now_ms) == InviteStatus::Live
                    && !r.max_uses().is_some_and(|max| uses.get(id).copied().unwrap_or(0) >= max)
            })
        });
        dropped | self.inbox.prune(now_ms)
    }
}

/// Side effects emitted by [`InviteJoinMachine`] for a platform shell to execute.
#[derive(Debug, Clone, PartialEq)]
pub enum InviteJoinEffect {
    /// Seal and broadcast `msg` on the invite's channel.
    Send(Box<InviteMsg>),
    /// Ask rendezvous to resolve the invite channel record (no peers reached yet).
    WantPeers,
    /// Notify the UI (`riftpipe:invite`) that requester state changed.
    NotifyUi,
    /// Stop listening on the invite channel (invite expired or request settled).
    Stop,
}

/// Sans-I/O requester-side invite lifecycle policy: initial ask / expired check, retry cadence,
/// peer-arrival nudges, expiry detection, and answer settlement.
pub struct InviteJoinMachine {
    invite: InviteLink,
    ask: Option<InviteAsk>,
    outcome: Option<InviteOutcome>,
    peers: usize,
    sent_with_peer: bool,
}

impl InviteJoinMachine {
    /// Start a join request for `invite` at `now_ms`. If `invite` is already expired, sets
    /// [`InviteOutcome::Expired`] immediately and emits `[NotifyUi, Stop]` without sending.
    pub fn new(
        invite: InviteLink,
        key: DeviceKey,
        name: &str,
        nonce: [u8; 16],
        now_ms: u64,
    ) -> (Self, Vec<InviteJoinEffect>) {
        if invite.expired(now_ms) {
            return (Self::expired(invite), vec![InviteJoinEffect::NotifyUi, InviteJoinEffect::Stop]);
        }
        let ask = InviteAsk::new(key, name, invite, nonce, now_ms);
        let msg = ask.message();
        let machine = Self { invite, ask: Some(ask), outcome: None, peers: 0, sent_with_peer: false };
        (machine, vec![InviteJoinEffect::Send(Box::new(msg)), InviteJoinEffect::NotifyUi])
    }

    /// Construct a settled expired join state without generating a device key or opening a channel.
    pub fn expired(invite: InviteLink) -> Self {
        Self { invite, ask: None, outcome: Some(InviteOutcome::Expired), peers: 0, sent_with_peer: false }
    }

    pub fn invite(&self) -> InviteLink {
        self.invite
    }

    pub fn outcome(&self) -> Option<&InviteOutcome> {
        self.outcome.as_ref()
    }

    pub fn is_finished(&self) -> bool {
        self.outcome.is_some()
    }

    pub fn safety_code(&self) -> String {
        self.ask.as_ref().map(|k| k.safety_code()).unwrap_or_default()
    }

    pub fn peers(&self) -> usize {
        self.peers
    }

    /// Periodic tick (`TICK_MS`): checks invite expiry, re-sends when due, and asks rendezvous for
    /// peers while `peers == 0`.
    pub fn on_tick(&mut self, now_ms: u64) -> Vec<InviteJoinEffect> {
        if self.outcome.is_some() {
            return Vec::new();
        }
        if self.invite.expired(now_ms) {
            self.outcome = Some(InviteOutcome::Expired);
            return vec![InviteJoinEffect::NotifyUi, InviteJoinEffect::Stop];
        }
        let mut effects = Vec::new();
        if let Some(msg) = self.ask.as_mut().and_then(|a| a.due(now_ms)) {
            effects.push(InviteJoinEffect::Send(Box::new(msg)));
        }
        if self.peers == 0 {
            effects.push(InviteJoinEffect::WantPeers);
        }
        effects
    }

    /// Gossip neighbor count changed: nudges a re-send when a new peer arrived and notifies UI.
    pub fn on_peers_changed(&mut self, peers: usize, now_ms: u64) -> Vec<InviteJoinEffect> {
        let up = peers > self.peers;
        let first_peer = !self.sent_with_peer && peers > 0;
        self.peers = peers;
        let mut effects = Vec::new();
        if (up || first_peer) && self.outcome.is_none() {
            let msg = if first_peer {
                self.sent_with_peer = true;
                self.ask.as_mut().map(|a| a.send_now(now_ms))
            } else {
                self.ask.as_mut().and_then(|a| a.nudge(now_ms))
            };
            if let Some(msg) = msg {
                effects.push(InviteJoinEffect::Send(Box::new(msg)));
            }
        }
        effects.push(InviteJoinEffect::NotifyUi);
        effects
    }

    /// Handle a decoded message received on the invite's channel.
    pub fn on_message(
        &mut self,
        msg: InviteMsg,
        topic_of_link: impl Fn(&str) -> Option<[u8; 32]>,
    ) -> Vec<InviteJoinEffect> {
        if self.outcome.is_some() {
            return Vec::new();
        }
        let InviteMsg::Answer(answer) = msg else {
            return Vec::new();
        };
        let Some(outcome) = self.ask.as_ref().and_then(|a| a.receive(&answer, topic_of_link)) else {
            return Vec::new();
        };
        self.outcome = Some(outcome);
        vec![InviteJoinEffect::NotifyUi, InviteJoinEffect::Stop]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: InviteId = [7; 16];

    fn request(seed: u8, name: &str, nonce: u8, sent_ms: u64) -> (DeviceKey, InviteRequest) {
        let key = DeviceKey::from_seed(&[seed; 32]);
        let r = InviteRequest::create(&key, name, &ID, [nonce; 16], sent_ms);
        (key, r)
    }

    fn topic() -> [u8; 32] {
        crate::security::crypto::topic_from_secret(&crate::security::crypto::generate_secret())
    }

    #[test]
    fn an_invite_link_round_trips_and_hides_the_board() {
        let t = topic();
        let board = board_id_of(&t);
        assert_ne!(board[..], t[..16], "not a prefix of the topic");
        let link = InviteLink::generate(board, 1_000, INVITE_TTL_MS);
        assert_eq!(link.expires_ms, 1_000 + INVITE_TTL_MS);
        let text = link.encode();
        assert!(text.starts_with("inv1."));
        assert_eq!(InviteLink::parse(&text), Some(link));
        assert_eq!(InviteLink::parse(&format!("https://x.example/app/?b=alpha&card=tk_1#{text}")), Some(link), "the fragment of a URL");
        assert_eq!(InviteLink::parse("https://x.example/?b=alpha#0a0b0c"), None, "an old link's ticket");
        assert_eq!(InviteLink::parse(&format!("{text}.9")), None);
        assert_eq!(InviteLink::parse(&text.replace(".", ". ")), None);
        let other = InviteLink::generate(board, 1_000, INVITE_TTL_MS);
        assert_ne!(other.key, link.key, "random per invite");
        assert_ne!(other.id(), link.id());
        assert_ne!(link.channel_secret(), other.channel_secret());
        assert_ne!(crate::security::crypto::topic_from_secret(&link.channel_secret()), t, "the channel isn't the board");
        assert!(!link.expired(link.expires_ms - 1) && link.expired(link.expires_ms));
    }

    #[test]
    fn a_record_verifies_for_its_board_and_revocation_is_signed() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[1; 32]);
        let link = InviteLink::generate(board, 0, INVITE_TTL_MS);
        let mut rec = InviteRecord::create(&owner, link, 0);
        assert!(rec.verify(&board));
        assert!(!rec.verify(&[0; 16]), "another board");
        assert_eq!(InviteRecord::decode(&rec.encode()), Some(rec.clone()));
        assert_eq!(InviteRecord::decode("junk\n00\n"), None);
        assert_eq!(rec.status(1), InviteStatus::Live);
        assert_eq!(rec.status(INVITE_TTL_MS), InviteStatus::Expired);
        let mut stretched = rec.clone();
        stretched.link.expires_ms += 1;
        assert!(!stretched.verify(&board), "the expiry is signed");
        let admin = DeviceKey::from_seed(&[2; 32]);
        rec.revoke(&admin, 5);
        assert!(rec.verify(&board));
        assert_eq!(rec.status(6), InviteStatus::Revoked);
        rec.revoke(&owner, 9);
        assert_eq!(rec.revoked.as_ref().map(|r| r.by), Some(admin.id()), "the first revocation stays");
        let mut forged = rec.clone();
        forged.revoked.as_mut().unwrap().at_ms = 6;
        assert!(!forged.verify(&board), "a tampered revocation");
        assert!(record_path(&link.id()).starts_with("invites/") && record_path(&link.id()).ends_with(".rec"));
    }

    #[test]
    fn a_labelled_record_round_trips_and_its_label_is_signed_by_the_maker() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[1; 32]);
        let other = DeviceKey::from_seed(&[2; 32]);
        let link = InviteLink::generate(board, 0, INVITE_TTL_MS);
        let rec = InviteRecord::create(&owner, link, 0).with_label(&owner, Some("tk_1"), " Fix  it ", "Ann's laptop");
        let label = rec.valid_label().expect("valid label");
        assert_eq!(label.target.as_deref(), Some("tk_1"));
        assert_eq!(label.title, "Fix  it", "trimmed");
        assert_eq!(InviteRecord::decode(&rec.encode()), Some(rec.clone()));
        assert!(rec.verify(&board));

        let mut retitled = rec.clone();
        retitled.label.as_mut().unwrap().title = "Other".into();
        assert_eq!(retitled.valid_label(), None, "title doesn't match what was signed");
        assert!(retitled.verify(&board), "verify doesn't look at the label");

        let forged = InviteRecord::create(&owner, link, 0).with_label(&other, Some("tk_1"), "x", "y");
        assert_eq!(forged.valid_label(), None, "a label signed by another key");

        let bad_target = InviteRecord::create(&owner, link, 0).with_label(&owner, Some("bad target!"), "x", "y");
        assert_eq!(bad_target.valid_label().expect("still valid").target, None);

        let mut revoked = rec.clone();
        revoked.revoke(&owner, 5);
        assert!(revoked.valid_label().is_some(), "revoke leaves the label intact");
    }

    #[test]
    fn an_old_record_decodes_and_an_old_device_reads_a_new_one() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[1; 32]);
        let link = InviteLink::generate(board, 0, INVITE_TTL_MS);
        let rec = InviteRecord::create(&owner, link, 0);
        let old = InviteRecordV1 { link: rec.link, by: rec.by, created_ms: rec.created_ms, sig: rec.sig.clone(), revoked: rec.revoked.clone() };
        let text = format!("{RECORD_HEADER}\n{}\n", hex(&postcard::to_allocvec(&old).expect("encode")));
        let decoded = InviteRecord::decode(&text).expect("an old record decodes");
        assert_eq!(decoded, rec);
        assert!(decoded.verify(&board));

        let admin = DeviceKey::from_seed(&[2; 32]);
        let mut labelled = InviteRecord::create(&owner, link, 0).with_label(&owner, Some("tk_1"), "Title", "Dev");
        labelled.revoke(&admin, 5);
        let bytes = postcard::to_allocvec(&labelled).expect("encode");
        let as_old: InviteRecordV1 = postcard::from_bytes(&bytes).expect("postcard ignores the trailing label bytes");
        assert_eq!((as_old.link, as_old.by, as_old.created_ms), (labelled.link, labelled.by, labelled.created_ms));
        assert!(verify(&as_old.by, &record_msg(&as_old.link, &as_old.by, as_old.created_ms), &as_old.sig), "the v1 signature still verifies");
        let revocation = as_old.revoked.expect("still revoked");
        assert!(verify(&revocation.by, &revoke_msg(&as_old.link.id(), &revocation.by, revocation.at_ms), &revocation.sig), "and the revocation");
    }

    #[test]
    fn a_record_is_prunable_a_day_after_it_expires_revoked_or_not() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[1; 32]);
        let link = InviteLink::generate(board, 0, INVITE_TTL_MS);
        let rec = InviteRecord::create(&owner, link, 0);
        let expires = INVITE_TTL_MS;
        assert!(!rec.prunable(expires + INVITE_PRUNE_GRACE_MS - 1));
        assert!(rec.prunable(expires + INVITE_PRUNE_GRACE_MS));
        let mut revoked = rec.clone();
        revoked.revoke(&owner, expires - 1);
        assert!(!revoked.prunable(expires - 1), "revoked, but not yet past its expiry");
    }

    #[test]
    fn a_request_verifies_only_for_its_invite_and_round_trips() {
        let (_, r) = request(1, "  Ann ", 9, 1_000);
        assert_eq!(r.request.name, "Ann", "the name is cleaned before signing");
        assert!(r.verify(&ID));
        assert!(!r.verify(&[8; 16]), "bound to the invite");
        let mut forged = r.clone();
        forged.sent_ms += 1;
        assert!(!forged.verify(&ID), "the envelope covers the send time");
        let mut swapped = r.clone();
        swapped.nonce = [7; 16];
        assert!(!swapped.verify(&ID), "and the nonce");
        let msg = InviteMsg::Ask(r.clone());
        assert_eq!(InviteMsg::decode(&msg.encode()), Some(msg));
        assert_eq!(InviteMsg::decode(b"junk"), None);
    }

    #[test]
    fn the_safety_code_is_the_join_requests_and_differs_for_a_substituted_request() {
        let key = DeviceKey::from_seed(&[1; 32]);
        let link = InviteLink { key: [3; 16], board: [4; 16], expires_ms: u64::MAX };
        let ask = InviteAsk::new(DeviceKey::from_seed(&[1; 32]), "Ann", link, [1; 16], 0);
        assert_eq!(ask.safety_code(), JoinRequest::create(&key, "Ann").safety_code(), "#62's code, unchanged");
        let InviteMsg::Ask(sent) = ask.message() else { panic!() };
        assert_eq!(sent.request.safety_code(), ask.safety_code(), "the owner shows the same code");
        let impostor = InviteRequest::create(&DeviceKey::from_seed(&[2; 32]), "Ann", &link.id(), [1; 16], 0);
        assert_ne!(impostor.request.safety_code(), ask.safety_code(), "another device under the same name");
        let mut swapped = sent.clone();
        swapped.request = impostor.request.clone();
        assert!(!swapped.verify(&link.id()), "a request swapped into another device's envelope doesn't verify");
    }

    #[test]
    fn a_sealed_link_opens_only_for_the_request_it_answers() {
        let (key, r) = request(2, "Bo", 5, 0);
        let me = ClientEncKey::from_seed(&key.seed());
        let sealed = seal_board_link("ticket-hex", &ID, &r);
        let device = r.request.device_id;
        assert_eq!(open_board_link(&sealed, &me, &ID, &device, &r.nonce).as_deref(), Some("ticket-hex"));
        assert_eq!(open_board_link(&sealed, &me, &ID, &device, &[0; 16]), None, "another request's nonce");
        assert_eq!(open_board_link(&sealed, &me, &[9; 16], &device, &r.nonce), None, "another invite");
        let other = DeviceKey::from_seed(&[3; 32]);
        assert_eq!(open_board_link(&sealed, &ClientEncKey::from_seed(&other.seed()), &ID, &device, &r.nonce), None, "another device");
    }

    #[test]
    fn the_requester_accepts_only_the_board_its_link_names() {
        let t = topic();
        let other_topic = topic();
        let link = InviteLink::generate(board_id_of(&t), 0, INVITE_TTL_MS);
        let id = link.id();
        let ask = InviteAsk::new(DeviceKey::from_seed(&[4; 32]), "Cy", link, [3; 16], 0);
        let InviteMsg::Ask(r) = ask.message() else { panic!() };
        let owner = DeviceKey::from_seed(&[60; 32]);
        let topic_of = |l: &str| match l {
            "right" => Some(t),
            "wrong" => Some(other_topic),
            _ => None,
        };
        let approve = |l: &str| InviteAnswer::create(&owner, "Owner laptop", &id, r.request.device_id, r.nonce, Verdict::Approve(seal_board_link(l, &id, &r)));
        assert_eq!(ask.receive(&approve("right"), topic_of), Some(InviteOutcome::Approved { link: "right".into(), by_name: "Owner laptop".into() }));
        assert_eq!(ask.receive(&approve("wrong"), topic_of), None, "a link to another board");
        assert_eq!(ask.receive(&approve("garbage"), topic_of), None, "not a link");
        let mut renamed = approve("right");
        renamed.by_name = "Someone else".into();
        assert_eq!(ask.receive(&renamed, topic_of), None, "the approver's name is signed");
        let impostor = InviteRequest::create(&DeviceKey::from_seed(&[5; 32]), "Cy", &id, [3; 16], 0);
        let for_impostor = InviteAnswer::create(&owner, "Owner", &id, r.request.device_id, r.nonce, Verdict::Approve(seal_board_link("right", &id, &impostor)));
        assert_eq!(ask.receive(&for_impostor, topic_of), None, "sealed to a substituted request's key");
        let other_invite = InviteAnswer::create(&owner, "Owner", &[1; 16], r.request.device_id, r.nonce, Verdict::Deny);
        assert_eq!(ask.receive(&other_invite, topic_of), None, "signed for another invite");
        let older = InviteAnswer::create(&owner, "Owner", &id, r.request.device_id, [0; 16], Verdict::Deny);
        assert_eq!(ask.receive(&older, topic_of), None, "an answer to another request");
        let answer = |v| InviteAnswer::create(&owner, "Owner", &id, r.request.device_id, r.nonce, v);
        assert_eq!(ask.receive(&answer(Verdict::Deny), topic_of), Some(InviteOutcome::Denied { by_name: "Owner".into() }));
        assert_eq!(ask.receive(&answer(Verdict::Revoked), topic_of), Some(InviteOutcome::Revoked));
        assert_eq!(ask.receive(&answer(Verdict::Expired), topic_of), Some(InviteOutcome::Expired));
    }

    #[test]
    fn a_waiting_requester_re_signs_its_request_so_owners_keep_taking_it() {
        let link = InviteLink { key: [3; 16], board: [4; 16], expires_ms: u64::MAX };
        let mut ask = InviteAsk::new(DeviceKey::from_seed(&[4; 32]), "Cy", link, [3; 16], 0);
        assert!(ask.due(4_999).is_none());
        let later = REQUEST_MAX_SKEW_MS * 3;
        let mut last = None;
        let mut t = 5_000;
        while t <= later {
            if let Some(m) = ask.due(t) {
                last = Some((m, t));
            }
            t += 1_000;
        }
        let Some((InviteMsg::Ask(r), sent_at)) = last else { panic!("re-sent") };
        assert!(r.verify(&link.id()) && r.nonce == [3; 16]);
        let mut inbox = InviteInbox::default();
        assert_eq!(inbox.offer(r, &link.id(), later), Offered::Shown, "still inside the skew window");
        assert!(ask.nudge(sent_at + 1).is_none(), "just sent");
        assert!(ask.nudge(sent_at + 5_000).is_some(), "an owner showed up");
    }

    #[test]
    fn the_inbox_keeps_one_row_per_device_and_drops_stale_or_forged_requests() {
        let mut inbox = InviteInbox::default();
        let now = 1_000_000;
        let (key, r) = request(1, "Ann", 1, now);
        assert_eq!(inbox.offer(r.clone(), &ID, now), Offered::Shown);
        assert_eq!(inbox.offer(r.clone(), &ID, now + 5_000), Offered::Pending, "a re-send");
        let renamed = InviteRequest::create(&key, "Ann B", &ID, [1; 16], now);
        assert_eq!(inbox.offer(renamed, &ID, now + 6_000), Offered::Shown, "a new name replaces the row");
        assert_eq!(inbox.pending().count(), 1);
        let (_, stale) = request(2, "Old", 2, now - REQUEST_MAX_SKEW_MS - 1);
        assert_eq!(inbox.offer(stale, &ID, now), Offered::Dropped, "too old: a replay");
        let (_, r3) = request(3, "X", 3, now);
        assert_eq!(inbox.offer(r3, &[0; 16], now), Offered::Dropped, "signed for another invite");
        assert!(!inbox.prune(now + REQUEST_EXPIRE_MS - 1));
        assert!(inbox.prune(now + 6_000 + REQUEST_EXPIRE_MS), "the requester stopped re-sending");
        assert_eq!(inbox.pending().count(), 0);
    }

    #[test]
    fn the_inbox_drops_requests_on_an_invite_that_ended() {
        let mut inbox = InviteInbox::default();
        let other: InviteId = [8; 16];
        inbox.offer(request(1, "Ann", 1, 0).1, &ID, 0);
        inbox.offer(InviteRequest::create(&DeviceKey::from_seed(&[2; 32]), "Bo", &other, [2; 16], 0), &other, 0);
        assert!(inbox.drop_invites(|i| *i == ID));
        assert_eq!(inbox.pending().map(|p| p.invite).collect::<Vec<_>>(), vec![other]);
        assert!(!inbox.drop_invites(|i| *i == ID));
    }

    #[test]
    fn the_inbox_rate_limits_and_caps_new_requests() {
        let mut inbox = InviteInbox::default();
        let now = 5_000_000;
        for i in 0..RATE_MAX as u8 {
            assert_eq!(inbox.offer(request(10 + i, "n", i, now).1, &ID, now), Offered::Shown);
        }
        assert_eq!(inbox.offer(request(99, "n", 0, now).1, &ID, now), Offered::Dropped, "over the rate");
        let later = now + RATE_WINDOW_MS;
        for i in 0..RATE_MAX as u8 {
            assert_eq!(inbox.offer(request(40 + i, "n", i, later).1, &ID, later), Offered::Shown);
        }
        let later2 = later + RATE_WINDOW_MS;
        assert_eq!(inbox.pending().count(), INBOX_MAX);
        assert_eq!(inbox.offer(request(98, "n", 0, later2).1, &ID, later2), Offered::Dropped, "inbox full");
        assert_eq!(inbox.offer(request(10, "n", 0, later2).1, &ID, later2), Offered::Pending, "a pending row still refreshes");
    }

    #[test]
    fn an_answered_request_asked_again_gets_the_same_answer() {
        let mut inbox = InviteInbox::default();
        let now = 2_000_000;
        let (key, r) = request(1, "Ann", 1, now);
        let device = r.request.device_id;
        inbox.offer(r.clone(), &ID, now);
        let owner = DeviceKey::from_seed(&[50; 32]);
        assert_eq!(inbox.answer(&owner, "O", &[0; 32], |_| Verdict::Deny, now), None, "no such request");
        let (invite, answer) = inbox.answer(&owner, "O", &device, |_| Verdict::Deny, now).expect("answered");
        assert_eq!((invite, answer.nonce), (ID, r.nonce));
        assert!(answer.verify(&ID) && !answer.verify(&[0; 16]), "signed by the owner for this invite");
        assert_eq!(inbox.pending().count(), 0);
        assert_eq!(inbox.offer(r.clone(), &ID, now + 60_000), Offered::Answered(Box::new(answer)));
        let fresh = InviteRequest::create(&key, "Ann", &ID, [2; 16], now + 61_000);
        assert_eq!(inbox.offer(fresh, &ID, now + 61_000), Offered::Shown, "a new request (new nonce) asks again");
        inbox.prune(now + ANSWER_KEEP_MS + 1);
        assert_eq!(inbox.offer(r, &ID, now + ANSWER_KEEP_MS + 1), Offered::Dropped, "the old request is stale by then");
    }

    #[test]
    fn another_owners_answer_settles_the_matching_request_only() {
        let mut inbox = InviteInbox::default();
        let now = 3_000_000;
        let (_, r) = request(1, "Ann", 1, now);
        let device = r.request.device_id;
        inbox.offer(r.clone(), &ID, now);
        let other_owner = DeviceKey::from_seed(&[51; 32]);
        let stale = InviteAnswer::create(&other_owner, "P", &ID, device, [9; 16], Verdict::Deny);
        assert!(!inbox.settle(stale, now), "an answer to an older request leaves this one");
        let answer = InviteAnswer::create(&other_owner, "P", &ID, device, r.nonce, Verdict::Deny);
        assert!(inbox.settle(answer.clone(), now));
        assert_eq!(inbox.pending().count(), 0);
        assert_eq!(inbox.offer(r, &ID, now + 1), Offered::Answered(Box::new(answer)), "and re-sends it");
    }

    #[test]
    fn prune_records_respects_grace_board_and_max_cap() {
        let board_a = board_id_of(&topic());
        let board_b = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[60; 32]);
        let now = INVITE_PRUNE_GRACE_MS * 10;

        let make = |board: BoardId, expires_ms: u64, seed: u8| {
            let link = InviteLink { key: [seed; 16], board, expires_ms };
            let rec = InviteRecord::create(&owner, link, 1_000);
            (record_path(&link.id()), rec.encode())
        };

        let (p_live, t_live) = make(board_a, now + 60_000, 1);
        let (p_recent_exp, t_recent_exp) = make(board_a, now - 1_000, 2);
        let (p_prunable, t_prunable) = make(board_a, now - INVITE_PRUNE_GRACE_MS, 3);
        let (p_other_board, t_other_board) = make(board_b, now - INVITE_PRUNE_GRACE_MS - 1, 4);

        let files = vec![
            (p_live.as_str(), t_live.as_str()),
            (p_recent_exp.as_str(), t_recent_exp.as_str()),
            (p_prunable.as_str(), t_prunable.as_str()),
            (p_other_board.as_str(), t_other_board.as_str()),
            ("invites/not-a-rec.txt", t_prunable.as_str()),
            ("invites/corrupt.rec", "not a record"),
        ];
        assert_eq!(prune_records(files, &board_a, now), vec![p_prunable]);

        // Cap at PRUNE_MAX.
        let many: Vec<(String, String)> = (0..PRUNE_MAX + 15)
            .map(|i| {
                let mut key = [0u8; 16];
                key[..4].copy_from_slice(&(i as u32).to_le_bytes());
                let link = InviteLink { key, board: board_a, expires_ms: 1 };
                (record_path(&link.id()), InviteRecord::create(&owner, link, 0).encode())
            })
            .collect();
        let refs: Vec<(&str, &str)> = many.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        assert_eq!(prune_records(refs, &board_a, now).len(), PRUNE_MAX);
    }

    #[test]
    fn decode_honored_record_checks_filename_board_and_trust() {
        let board_a = board_id_of(&topic());
        let board_b = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[61; 32]);
        let link = InviteLink::generate(board_a, 1_000, INVITE_TTL_MS);
        let rec = InviteRecord::create(&owner, link, 1_000);
        let text = rec.encode();
        let file = record_path(&link.id()).strip_prefix(&format!("{INVITES_DIR}/")).unwrap().to_string();

        assert!(decode_honored_record(&file, &text, &board_a, |_, _| true).is_some());
        assert!(decode_honored_record("wrong.rec", &text, &board_a, |_, _| true).is_none());
        assert!(decode_honored_record("wrong.txt", &text, &board_a, |_, _| true).is_none());
        assert!(decode_honored_record(&file, &text, &board_b, |_, _| true).is_none());
        assert!(decode_honored_record(&file, &text, &board_a, |_, _| false).is_none());
    }

    #[test]
    fn host_machine_paces_record_reads_prunes_and_reconciles_channels() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[62; 32]);
        let mut host = InviteHostMachine::new(board);

        // First tick immediately requests a record reread.
        assert_eq!(host.on_tick(1_000), vec![InviteHostEffect::ReadRecords]);
        // Before RECORDS_EVERY_MS, ticks do not reread.
        assert_eq!(host.on_tick(1_000 + RECORDS_EVERY_MS - 1), Vec::new());

        let live_link = InviteLink { key: [1; 16], board, expires_ms: 100_000 };
        let revoked_link = InviteLink { key: [2; 16], board, expires_ms: 100_000 };
        let expired_link = InviteLink { key: [3; 16], board, expires_ms: 500 };
        let live_rec = InviteRecord::create(&owner, live_link, 100);
        let mut revoked_rec = InviteRecord::create(&owner, revoked_link, 200);
        revoked_rec.revoke(&owner, 300);
        let expired_rec = InviteRecord::create(&owner, expired_link, 50);

        // Loading records joins both live and non-expired revoked channels, skips expired,
        // triggers initial prune, and notifies UI.
        let fx = host.on_records_loaded([live_rec.clone(), revoked_rec.clone(), expired_rec], 1_000);
        assert!(fx.contains(&InviteHostEffect::JoinChannel(live_link)));
        assert!(fx.contains(&InviteHostEffect::JoinChannel(revoked_link)));
        assert!(!fx.contains(&InviteHostEffect::JoinChannel(expired_link)));
        assert!(fx.contains(&InviteHostEffect::PruneRecords));
        assert!(fx.contains(&InviteHostEffect::NotifyUi));

        // Simulate only live_link succeeding to join; revoked_link failed and should be retried.
        host.on_channel_joined(live_link.id());
        let fx2 = host.on_records_loaded([live_rec.clone(), revoked_rec.clone()], 2_000);
        assert!(!fx2.contains(&InviteHostEffect::JoinChannel(live_link)));
        assert!(fx2.contains(&InviteHostEffect::JoinChannel(revoked_link)));
        assert!(!fx2.contains(&InviteHostEffect::PruneRecords), "prune respects PRUNE_EVERY_MS");

        host.on_channel_joined(revoked_link.id());
        // Wake forces a reread even before RECORDS_EVERY_MS.
        assert_eq!(host.on_wake(2_500), vec![InviteHostEffect::ReadRecords]);
        // Next reread after PRUNE_EVERY_MS triggers pruning again; after expiry both channels leave.
        let later = 1_000 + PRUNE_EVERY_MS;
        assert_eq!(host.on_tick(later), vec![InviteHostEffect::ReadRecords]);
        let fx3 = host.on_records_loaded([live_rec, revoked_rec], later);
        assert!(fx3.contains(&InviteHostEffect::LeaveChannel(live_link.id())));
        assert!(fx3.contains(&InviteHostEffect::LeaveChannel(revoked_link.id())));
        assert!(fx3.contains(&InviteHostEffect::PruneRecords));
        assert!(host.channels().is_empty());
    }

    #[test]
    fn host_machine_handles_requests_ended_invites_and_answers() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[63; 32]);
        let other_owner = DeviceKey::from_seed(&[64; 32]);
        let joiner = DeviceKey::from_seed(&[65; 32]);
        let mut host = InviteHostMachine::new(board);

        let live_link = InviteLink { key: [11; 16], board, expires_ms: 500_000 };
        let revoked_link = InviteLink { key: [12; 16], board, expires_ms: 500_000 };
        let live_rec = InviteRecord::create(&owner, live_link, 1_000);
        let mut revoked_rec = InviteRecord::create(&owner, revoked_link, 1_000);
        revoked_rec.revoke(&owner, 1_500);

        host.on_records_loaded([live_rec.clone(), revoked_rec], 2_000);
        host.on_channel_joined(live_link.id());
        host.on_channel_joined(revoked_link.id());

        // Ask on revoked invite is answered Verdict::Revoked immediately.
        let req_rev = InviteRequest::create(&joiner, "Bob", &revoked_link.id(), [1; 16], 2_000);
        let fx = host.on_message(
            revoked_link.id(),
            InviteMsg::Ask(req_rev),
            true,
            |_| true,
            || DeviceKey::from_seed(&[60; 32]),
            2_000,
        );
        assert_eq!(fx.len(), 1);
        match &fx[0] {
            InviteHostEffect::Send { invite, msg: InviteMsg::Answer(ans) } => {
                assert_eq!(*invite, revoked_link.id());
                assert_eq!(ans.verdict, Verdict::Revoked);
            }
            other => panic!("expected revoked answer, got {other:?}"),
        }

        // Ask on live invite when !may_answer is ignored.
        let req_live = InviteRequest::create(&joiner, "Bob", &live_link.id(), [2; 16], 2_000);
        assert!(host
            .on_message(
                live_link.id(),
                InviteMsg::Ask(req_live.clone()),
                false,
                |_| true,
                || DeviceKey::from_seed(&[60; 32]),
                2_000,
            )
            .is_empty());

        // Ask on live invite when may_answer shows up in inbox and notifies UI.
        assert_eq!(
            host.on_message(
                live_link.id(),
                InviteMsg::Ask(req_live.clone()),
                true,
                |_| true,
                || DeviceKey::from_seed(&[60; 32]),
                2_000,
            ),
            vec![InviteHostEffect::NotifyUi]
        );
        assert!(host.live_pending_for(&joiner.id(), 2_000).is_some());

        // Unauthorized answer does not settle the pending request.
        let fake_ans = InviteAnswer::create(&other_owner, "X", &live_link.id(), joiner.id(), [2; 16], Verdict::Deny);
        assert!(host
            .on_message(
                live_link.id(),
                InviteMsg::Answer(fake_ans.clone()),
                true,
                |_| false,
                || DeviceKey::from_seed(&[60; 32]),
                2_100,
            )
            .is_empty());
        assert!(host.live_pending_for(&joiner.id(), 2_100).is_some());

        // Answering locally emits Send + NotifyUi, and a repeat ask gets the cached answer.
        let ans_fx = host
            .answer_request(&owner, "Alice", &joiner.id(), |_| Verdict::Deny, 2_200)
            .expect("answered");
        assert_eq!(ans_fx.len(), 2);
        assert!(matches!(ans_fx[0], InviteHostEffect::Send { invite, msg: InviteMsg::Answer(_) } if invite == live_link.id()));
        assert_eq!(ans_fx[1], InviteHostEffect::NotifyUi);

        let resend = host.on_message(
            live_link.id(),
            InviteMsg::Ask(req_live),
            true,
            |_| true,
            || DeviceKey::from_seed(&[60; 32]),
            2_500,
        );
        assert!(matches!(resend.as_slice(), [InviteHostEffect::Send { msg: InviteMsg::Answer(_), .. }]));

        // Revoking a live invite removes its pending requests on the next tick.
        let joiner2 = DeviceKey::from_seed(&[66; 32]);
        let req2 = InviteRequest::create(&joiner2, "Cara", &live_link.id(), [3; 16], 3_000);
        host.on_message(live_link.id(), InviteMsg::Ask(req2), true, |_| true, || DeviceKey::from_seed(&[60; 32]), 3_000);
        assert_eq!(host.pending_requests().count(), 1);
        let revoked = host.prepare_revoke(&owner, &live_link.id(), true, 3_500).expect("revoked");
        host.insert_record(revoked);
        assert_eq!(host.on_tick(3_600), vec![InviteHostEffect::NotifyUi]);
        assert_eq!(host.pending_requests().count(), 0);
    }

    #[test]
    fn join_machine_paces_resends_wants_peers_nudges_and_settles() {
        let t = topic();
        let board = board_id_of(&t);
        let owner = DeviceKey::from_seed(&[70; 32]);
        let joiner = DeviceKey::from_seed(&[71; 32]);

        // Already-expired invite settles immediately without sending.
        let expired_link = InviteLink { key: [9; 16], board, expires_ms: 500 };
        let (exp_m, exp_fx) = InviteJoinMachine::new(expired_link, DeviceKey::from_seed(&[71; 32]), "Ann", [1; 16], 500);
        assert_eq!(exp_m.outcome(), Some(&InviteOutcome::Expired));
        assert_eq!(exp_fx, vec![InviteJoinEffect::NotifyUi, InviteJoinEffect::Stop]);

        // Live invite emits initial Send + NotifyUi.
        let link = InviteLink { key: [10; 16], board, expires_ms: 120_000 };
        let (mut m, fx) = InviteJoinMachine::new(link, DeviceKey::from_seed(&[71; 32]), "Ann", [2; 16], 1_000);
        assert!(!m.is_finished());
        assert_eq!(fx.len(), 2);
        assert!(matches!(&fx[0], InviteJoinEffect::Send(msg) if matches!(msg.as_ref(), InviteMsg::Ask(_))));
        assert_eq!(fx[1], InviteJoinEffect::NotifyUi);

        // Tick at +1s with 0 peers asks for peers (no resend yet).
        assert_eq!(m.on_tick(2_000), vec![InviteJoinEffect::WantPeers]);

        // Peer arrives: nudges a resend (past cooldown) and stops asking for peers on ticks.
        let peer_fx = m.on_peers_changed(1, 5_000);
        assert!(matches!(peer_fx.as_slice(), [InviteJoinEffect::Send(msg), InviteJoinEffect::NotifyUi] if matches!(msg.as_ref(), InviteMsg::Ask(_))));
        assert_eq!(m.on_tick(6_000), Vec::new(), "no WantPeers while connected to a peer");

        // Peer leaves: WantPeers resumes on tick.
        assert_eq!(m.on_peers_changed(0, 6_500), vec![InviteJoinEffect::NotifyUi]);
        assert_eq!(m.on_tick(7_000), vec![InviteJoinEffect::WantPeers]);

        // Wrong-board approval is ignored; matching approval settles and emits Stop.
        let req = match &fx[0] {
            InviteJoinEffect::Send(msg) => match msg.as_ref() {
                InviteMsg::Ask(r) => r.clone(),
                _ => unreachable!(),
            },
            _ => unreachable!(),
        };
        let other_topic = topic();
        let bad_sealed = seal_board_link("https://x/#wrong", &link.id(), &req);
        let bad_ans = InviteAnswer::create(&owner, "O", &link.id(), joiner.id(), [2; 16], Verdict::Approve(bad_sealed));
        assert!(m.on_message(InviteMsg::Answer(bad_ans), |_| Some(other_topic)).is_empty());
        assert!(!m.is_finished());

        let good_sealed = seal_board_link("https://x/#good", &link.id(), &req);
        let good_ans = InviteAnswer::create(&owner, "O", &link.id(), joiner.id(), [2; 16], Verdict::Approve(good_sealed));
        assert_eq!(
            m.on_message(InviteMsg::Answer(good_ans), |_| Some(t)),
            vec![InviteJoinEffect::NotifyUi, InviteJoinEffect::Stop]
        );
        assert_eq!(
            m.outcome(),
            Some(&InviteOutcome::Approved { link: "https://x/#good".into(), by_name: "O".into() })
        );
        // Further ticks after settlement are no-ops.
        assert!(m.on_tick(200_000).is_empty());

        // Expiry on tick settles and stops.
        let (mut m2, _) = InviteJoinMachine::new(link, joiner, "Ann", [3; 16], 1_000);
        assert_eq!(m2.on_tick(120_000), vec![InviteJoinEffect::NotifyUi, InviteJoinEffect::Stop]);
        assert_eq!(m2.outcome(), Some(&InviteOutcome::Expired));
    }

    #[test]
    fn invite_record_v1_v2_v3_roundtrip_and_fallback() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[80; 32]);
        let link = InviteLink { key: [81; 16], board, expires_ms: 90_000 };

        // V3 with label + policy round-trips cleanly.
        let v3 = InviteRecord::create(&owner, link, 1_000)
            .with_label(&owner, Some("card-1"), "My Card", "Alice")
            .with_policy(&owner, Some(2), ApprovalPolicy::Auto);
        assert!(v3.verify(&board));
        assert_eq!(v3.max_uses(), Some(2));
        assert_eq!(v3.approval_policy(), ApprovalPolicy::Auto);
        let decoded_v3 = InviteRecord::decode(&v3.encode()).expect("decode v3");
        assert_eq!(decoded_v3, v3);
        assert!(decoded_v3.verify(&board));

        // Legacy V2 (has label, no policy) decodes via fallback with policy: None.
        let legacy = InviteRecord::create(&owner, link, 1_000)
            .with_label(&owner, Some("card-1"), "My Card", "Alice");
        let v2 = InviteRecordV2 {
            link: legacy.link,
            by: legacy.by,
            created_ms: legacy.created_ms,
            sig: legacy.sig.clone(),
            revoked: None,
            label: legacy.label.clone(),
        };
        let v2_text = format!("{RECORD_HEADER}\n{}\n", hex(&postcard::to_allocvec(&v2).expect("v2")));
        let decoded_v2 = InviteRecord::decode(&v2_text).expect("decode v2");
        assert!(decoded_v2.verify(&board));
        assert!(decoded_v2.valid_label().is_some());
        assert_eq!(decoded_v2.policy, None);
        assert_eq!(decoded_v2.max_uses(), None);
        assert_eq!(decoded_v2.approval_policy(), ApprovalPolicy::Manual);

        // Legacy V1 (no label, no policy) decodes via fallback with label: None, policy: None.
        let v1 = InviteRecordV1 {
            link: legacy.link,
            by: legacy.by,
            created_ms: legacy.created_ms,
            sig: legacy.sig.clone(),
            revoked: None,
        };
        let v1_text = format!("{RECORD_HEADER}\n{}\n", hex(&postcard::to_allocvec(&v1).expect("v1")));
        let decoded_v1 = InviteRecord::decode(&v1_text).expect("decode v1");
        assert!(decoded_v1.verify(&board));
        assert_eq!(decoded_v1.label, None);
        assert_eq!(decoded_v1.policy, None);
        assert_eq!(decoded_v1.max_uses(), None);
        assert_eq!(decoded_v1.approval_policy(), ApprovalPolicy::Manual);
    }

    #[test]
    fn invite_policy_tamper_fails_verify() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[82; 32]);
        let other = DeviceKey::from_seed(&[83; 32]);
        let link = InviteLink { key: [84; 16], board, expires_ms: 90_000 };

        let rec = InviteRecord::create(&owner, link, 1_000).with_policy(&owner, Some(1), ApprovalPolicy::Manual);
        assert!(rec.verify(&board));

        // Flipping approval Manual -> Auto invalidates verify().
        let mut flipped_approval = rec.clone();
        flipped_approval.policy.as_mut().unwrap().approval = ApprovalPolicy::Auto;
        assert!(!flipped_approval.verify(&board));
        assert!(flipped_approval.valid_policy().is_none());

        // Flipping max_uses Some(1) -> None invalidates verify().
        let mut flipped_uses = rec.clone();
        flipped_uses.policy.as_mut().unwrap().max_uses = None;
        assert!(!flipped_uses.verify(&board));

        // Policy signed by wrong key fails verify().
        let wrong_signer = InviteRecord::create(&owner, link, 1_000).with_policy(&other, Some(1), ApprovalPolicy::Auto);
        assert!(!wrong_signer.verify(&board));

        // Direct max_uses: Some(0) even if signed fails valid_policy() and verify().
        let mut zero_uses = rec.clone();
        let zero_sig = owner.sign(&policy_msg(&link.id(), &owner.id(), Some(0), ApprovalPolicy::Auto)).to_vec();
        zero_uses.policy = Some(InvitePolicy { max_uses: Some(0), approval: ApprovalPolicy::Auto, sig: zero_sig });
        assert!(zero_uses.valid_policy().is_none());
        assert!(!zero_uses.verify(&board));

        // Builder clamps Some(0) to Some(1).
        let clamped = InviteRecord::create(&owner, link, 1_000).with_policy(&owner, Some(0), ApprovalPolicy::Manual);
        assert!(clamped.verify(&board));
        assert_eq!(clamped.max_uses(), Some(1));
        // Stripping policy = None on a policy-bearing record fails verify().
        let mut stripped = rec.clone();
        stripped.policy = None;
        assert!(!stripped.verify(&board));

        // Re-encoding a policy-bearing record's first 6 fields as InviteRecordV2 (downgrade) fails verify().
        let downgraded = InviteRecordV2 {
            link: rec.link,
            by: rec.by,
            created_ms: rec.created_ms,
            sig: rec.sig.clone(),
            revoked: rec.revoked.clone(),
            label: rec.label.clone(),
        };
        let downgraded_text = format!("{RECORD_HEADER}\n{}\n", hex(&postcard::to_allocvec(&downgraded).expect("v2")));
        let decoded_downgraded = InviteRecord::decode(&downgraded_text).expect("decode downgraded v2");
        assert_eq!(decoded_downgraded.policy, None);
        assert!(!decoded_downgraded.verify(&board));
    }

    #[test]
    fn host_machine_max_uses_one_exhausts_and_retries_winner_only() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[85; 32]);
        let winner = DeviceKey::from_seed(&[86; 32]);
        let loser = DeviceKey::from_seed(&[87; 32]);
        let link = InviteLink { key: [88; 16], board, expires_ms: 120_000 };
        let rec = InviteRecord::create(&owner, link, 1_000).with_policy(&owner, Some(1), ApprovalPolicy::Manual);

        let mut host = InviteHostMachine::new(board);
        host.on_records_loaded(vec![rec], 1_500);
        host.on_channel_joined(link.id());

        let req_winner = InviteRequest::create(&winner, "Win", &link.id(), [10; 16], 2_000);
        let req_loser = InviteRequest::create(&loser, "Lose", &link.id(), [11; 16], 2_050);

        assert_eq!(
            host.on_message(link.id(), InviteMsg::Ask(req_winner.clone()), true, |_| true, || DeviceKey::from_seed(&[85; 32]), 2_000),
            vec![InviteHostEffect::NotifyUi]
        );
        assert_eq!(
            host.on_message(link.id(), InviteMsg::Ask(req_loser.clone()), true, |_| true, || DeviceKey::from_seed(&[85; 32]), 2_050),
            vec![InviteHostEffect::NotifyUi]
        );

        let plan = host.prepare_approval(&winner.id(), 2_100).expect("plan");
        assert_eq!(plan.next_uses, 1);
        assert!(plan.exhausts);

        let mut revoked_rec = host.records().get(&link.id()).unwrap().clone();
        revoked_rec.revoke(&owner, 2_100);
        let sealed = seal_board_link("https://x/#board", &link.id(), &req_winner);
        let fx = host
            .commit_approval(&owner, "Owner", &winner.id(), &plan, sealed, Some(revoked_rec), 2_100)
            .expect("commit");
        // Winner gets Approve, queued loser gets Revoked, plus NotifyUi.
        assert!(fx.iter().any(|e| matches!(
            e,
            InviteHostEffect::Send { msg: InviteMsg::Answer(a), .. }
                if a.device == winner.id() && matches!(a.verdict, Verdict::Approve(_))
        )));
        assert!(fx.iter().any(|e| matches!(
            e,
            InviteHostEffect::Send { msg: InviteMsg::Answer(a), .. }
                if a.device == loser.id() && matches!(a.verdict, Verdict::Revoked)
        )));
        assert!(host.is_exhausted(&link.id()));
        assert_eq!(host.uses_of(&link.id()), 1);

        // Winner retrying identical (device, nonce) after auto-revocation still receives cached Approve.
        let retry_winner = host.on_message(
            link.id(),
            InviteMsg::Ask(req_winner),
            true,
            |_| true,
            || DeviceKey::from_seed(&[85; 32]),
            2_500,
        );
        assert!(matches!(
            retry_winner.as_slice(),
            [InviteHostEffect::Send { msg: InviteMsg::Answer(a), .. }]
                if a.device == winner.id() && matches!(a.verdict, Verdict::Approve(_))
        ));

        // Winner with a brand-new nonce gets Revoked.
        let new_nonce_req = InviteRequest::create(&winner, "Win", &link.id(), [99; 16], 2_600);
        let retry_new_nonce = host.on_message(
            link.id(),
            InviteMsg::Ask(new_nonce_req),
            true,
            |_| true,
            || DeviceKey::from_seed(&[85; 32]),
            2_600,
        );
        assert!(matches!(
            retry_new_nonce.as_slice(),
            [InviteHostEffect::Send { msg: InviteMsg::Answer(a), .. }]
                if a.device == winner.id() && matches!(a.verdict, Verdict::Revoked)
        ));

        // A third device gets Revoked.
        let third = DeviceKey::from_seed(&[89; 32]);
        let req_third = InviteRequest::create(&third, "Third", &link.id(), [12; 16], 2_700);
        let third_fx = host.on_message(
            link.id(),
            InviteMsg::Ask(req_third),
            true,
            |_| true,
            || DeviceKey::from_seed(&[85; 32]),
            2_700,
        );
        assert!(matches!(
            third_fx.as_slice(),
            [InviteHostEffect::Send { msg: InviteMsg::Answer(a), .. }]
                if a.device == third.id() && matches!(a.verdict, Verdict::Revoked)
        ));
    }

    #[test]
    fn host_machine_auto_approve_emits_effect_and_rejects_second_device() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[90; 32]);
        let d1 = DeviceKey::from_seed(&[91; 32]);
        let d2 = DeviceKey::from_seed(&[92; 32]);
        let link = InviteLink { key: [93; 16], board, expires_ms: 120_000 };
        let rec = InviteRecord::create(&owner, link, 1_000).with_policy(&owner, Some(1), ApprovalPolicy::Auto);

        let mut host = InviteHostMachine::new(board);
        host.on_records_loaded(vec![rec], 1_500);
        host.on_channel_joined(link.id());

        let req1 = InviteRequest::create(&d1, "First", &link.id(), [21; 16], 2_000);
        let fx1 = host.on_message(
            link.id(),
            InviteMsg::Ask(req1.clone()),
            true,
            |_| true,
            || DeviceKey::from_seed(&[90; 32]),
            2_000,
        );
        assert_eq!(fx1, vec![InviteHostEffect::NotifyUi, InviteHostEffect::AutoApprove { invite: link.id(), device: d1.id() }]);

        // Shell commits approval for d1.
        let plan = host.prepare_approval(&d1.id(), 2_010).expect("plan");
        assert!(plan.exhausts);
        let mut revoked = host.records().get(&link.id()).unwrap().clone();
        revoked.revoke(&owner, 2_010);
        let sealed = seal_board_link("https://x/#board", &link.id(), &req1);
        host.commit_approval(&owner, "Owner", &d1.id(), &plan, sealed, Some(revoked), 2_010).expect("commit");

        // Second device arriving next gets Revoked and NO AutoApprove.
        let req2 = InviteRequest::create(&d2, "Second", &link.id(), [22; 16], 2_020);
        let fx2 = host.on_message(
            link.id(),
            InviteMsg::Ask(req2),
            true,
            |_| true,
            || DeviceKey::from_seed(&[90; 32]),
            2_020,
        );
        assert!(matches!(
            fx2.as_slice(),
            [InviteHostEffect::Send { msg: InviteMsg::Answer(a), .. }]
                if a.device == d2.id() && matches!(a.verdict, Verdict::Revoked)
        ));
    }

    #[test]
    fn invite_record_v1_v2_v3_v4_roundtrip_and_compat() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[101; 32]);
        let link = InviteLink { key: [102; 16], board, expires_ms: 999_000 };

        // Legacy V1 decode -> grant: None, effective_role: Member.
        let base = InviteRecord::create(&owner, link, 1_000);
        let v1 = InviteRecordV1 {
            link: base.link,
            by: base.by,
            created_ms: base.created_ms,
            sig: base.sig.clone(),
            revoked: None,
        };
        let v1_text = format!("{RECORD_HEADER}\n{}\n", hex(&postcard::to_allocvec(&v1).unwrap()));
        let dec_v1 = InviteRecord::decode(&v1_text).expect("decode v1");
        assert!(dec_v1.verify(&board));
        assert!(dec_v1.grant.is_none());
        assert_eq!(dec_v1.effective_role(), Role::Member);

        // Legacy V2 decode -> grant: None, effective_role: Member.
        let labeled = base.clone().with_label(&owner, Some("doc"), "Doc", "Owner");
        let v2 = InviteRecordV2 {
            link: labeled.link,
            by: labeled.by,
            created_ms: labeled.created_ms,
            sig: labeled.sig.clone(),
            revoked: None,
            label: labeled.label.clone(),
        };
        let v2_text = format!("{RECORD_HEADER}\n{}\n", hex(&postcard::to_allocvec(&v2).unwrap()));
        let dec_v2 = InviteRecord::decode(&v2_text).expect("decode v2");
        assert!(dec_v2.verify(&board));
        assert!(dec_v2.grant.is_none());
        assert_eq!(dec_v2.effective_role(), Role::Member);

        // Legacy V3 decode -> grant: None, effective_role: Member.
        let pol = labeled.with_policy(&owner, Some(2), ApprovalPolicy::Auto);
        let v3 = InviteRecordV3 {
            link: pol.link,
            by: pol.by,
            created_ms: pol.created_ms,
            sig: pol.sig.clone(),
            revoked: None,
            label: pol.label.clone(),
            policy: pol.policy.clone(),
        };
        let v3_text = format!("{RECORD_HEADER}\n{}\n", hex(&postcard::to_allocvec(&v3).unwrap()));
        let dec_v3 = InviteRecord::decode(&v3_text).expect("decode v3");
        assert!(dec_v3.verify(&board));
        assert!(dec_v3.grant.is_none());
        assert_eq!(dec_v3.effective_role(), Role::Member);

        // V4 Viewer round-trip.
        let viewer = InviteRecord::create_with_policy_and_grant(
            &owner,
            link,
            2_000,
            Some(5),
            ApprovalPolicy::Auto,
            Role::Viewer,
            None,
        )
        .expect("viewer invite");
        let dec_viewer = InviteRecord::decode(&viewer.encode()).expect("decode viewer");
        assert!(dec_viewer.verify(&board));
        assert_eq!(dec_viewer.effective_role(), Role::Viewer);
        assert_eq!(dec_viewer.valid_grant().and_then(|g| g.drop_prefix.as_deref()), None);

        // V4 Drop round-trip with prefix root.
        let drop_rec = InviteRecord::create_with_policy_and_grant(
            &owner,
            link,
            3_000,
            None,
            ApprovalPolicy::Manual,
            Role::Drop,
            Some("inbox/".into()),
        )
        .expect("drop invite");
        let dec_drop = InviteRecord::decode(&drop_rec.encode()).expect("decode drop");
        assert!(dec_drop.verify(&board));
        assert_eq!(dec_drop.effective_role(), Role::Drop);
        assert_eq!(dec_drop.valid_grant().and_then(|g| g.drop_prefix.as_deref()), Some("inbox/"));

        // InviteHostMachine::record_for_invite exposes the V4 record.
        let mut host = InviteHostMachine::new(board);
        host.on_records_loaded(vec![dec_drop], 3_100);
        let loaded = host.record_for_invite(&link.id()).expect("record_for_invite");
        assert_eq!(loaded.effective_role(), Role::Drop);
    }

    #[test]
    fn invite_grant_tampering_and_invalid_creation_fail_closed() {
        let board = board_id_of(&topic());
        let owner = DeviceKey::from_seed(&[103; 32]);
        let link = InviteLink { key: [104; 16], board, expires_ms: 999_000 };

        // Admin grant is rejected.
        assert!(InviteRecord::create_with_policy_and_grant(
            &owner,
            link,
            1_000,
            None,
            ApprovalPolicy::Manual,
            Role::Admin,
            None,
        )
        .is_none());

        // Invalid drop prefix or prefix on non-Drop role is rejected.
        assert!(InviteRecord::create_with_policy_and_grant(
            &owner,
            link,
            1_000,
            None,
            ApprovalPolicy::Manual,
            Role::Drop,
            Some("../escape/".into()),
        )
        .is_none());
        assert!(InviteRecord::create_with_policy_and_grant(
            &owner,
            link,
            1_000,
            None,
            ApprovalPolicy::Manual,
            Role::Viewer,
            Some("inbox/".into()),
        )
        .is_none());
        assert!(InviteRecord::create_with_policy_and_grant(
            &owner,
            link,
            1_000,
            Some(0),
            ApprovalPolicy::Manual,
            Role::Viewer,
            None,
        )
        .is_none());

        // Tampering with grant.role (Viewer -> Member) fails verify.
        let viewer = InviteRecord::create_with_policy_and_grant(
            &owner,
            link,
            1_000,
            Some(1),
            ApprovalPolicy::Manual,
            Role::Viewer,
            None,
        )
        .expect("viewer");
        let mut escalated = viewer.clone();
        escalated.grant.as_mut().unwrap().role = Role::Member;
        assert!(!escalated.verify(&board));

        // Stripping grant to None fails verify (record sig used RECORD_GRANT_SIG_TAG).
        let mut stripped = viewer.clone();
        stripped.grant = None;
        assert!(!stripped.verify(&board));

        // Tampering with drop_prefix fails verify.
        let drop_rec = InviteRecord::create_with_policy_and_grant(
            &owner,
            link,
            1_000,
            None,
            ApprovalPolicy::Manual,
            Role::Drop,
            Some("inbox/".into()),
        )
        .expect("drop");
        let mut changed_prefix = drop_rec.clone();
        changed_prefix.grant.as_mut().unwrap().drop_prefix = Some("other/".into());
        assert!(!changed_prefix.verify(&board));
    }
}
