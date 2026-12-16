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

use crate::identity::{verify, DeviceId, DeviceKey};
use crate::keywrap::ClientEncKey;
use crate::onboard::{clean_name, is_canonical_name, AskReannounce, JoinRequest};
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
const REVOKE_SIG_TAG: &str = "riftpipe-invite-revoke-v1";
const REQUEST_SIG_TAG: &str = "riftpipe-invite-request-v1";
const ANSWER_SIG_TAG: &str = "riftpipe-invite-answer-v1";
const LABEL_SIG_TAG: &str = "riftpipe-invite-label-v1";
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
/// A device reuses its own live invite while it has at least this long left, so copying
/// several links shares one invite.
pub const INVITE_REUSE_MIN_LEFT_MS: u64 = 12 * 60 * 60 * 1000;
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
/// [`InviteRecord`] in 0.1.10: older devices skip it (and drop it if they rewrite the record).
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

/// An invite as the board records it, signed by the device that made it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct InviteRecord {
    pub link: InviteLink,
    pub by: DeviceId,
    pub created_ms: u64,
    pub sig: Vec<u8>,
    pub revoked: Option<Revocation>,
    /// APPENDED (0.1.10): what the invite opens and who made it. `None` on a record an older device made or
    /// rewrote. Not covered by [`Self::verify`]: read it through [`Self::valid_label`].
    pub label: Option<InviteLabel>,
}

/// An invite record as riftpipe ≤ 0.1.9 writes it (no label): decoded when the current form doesn't fit, and
/// what an older device reads out of a current record.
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
        InviteRecord { link: r.link, by: r.by, created_ms: r.created_ms, sig: r.sig, revoked: r.revoked, label: None }
    }
}

fn record_msg(link: &InviteLink, by: &DeviceId, created_ms: u64) -> Vec<u8> {
    postcard::to_allocvec(&(RECORD_SIG_TAG, link, by, created_ms)).expect("encode")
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
        InviteRecord { link, by: by.id(), created_ms, sig, revoked: None, label: None }
    }

    /// Signed by its maker (and its revocation by the revoker), for board `board`.
    pub fn verify(&self, board: &BoardId) -> bool {
        self.link.board == *board
            && verify(&self.by, &record_msg(&self.link, &self.by, self.created_ms), &self.sig)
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
        postcard::from_bytes::<InviteRecord>(&bytes).ok().or_else(|| postcard::from_bytes::<InviteRecordV1>(&bytes).ok().map(Into::into))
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
}

/// The invite `me` should hand out for board `board` at `now`: its own live invite there
/// with at least [`INVITE_REUSE_MIN_LEFT_MS`] left (the latest such), or `None` to make a
/// new one.
pub fn reusable_invite<'a>(records: impl IntoIterator<Item = &'a InviteRecord>, me: &DeviceId, board: &BoardId, now: u64) -> Option<InviteLink> {
    records
        .into_iter()
        .filter(|r| r.by == *me && r.verify(board) && r.status(now) == InviteStatus::Live)
        .filter(|r| r.link.expires_ms.saturating_sub(now) >= INVITE_REUSE_MIN_LEFT_MS)
        .max_by_key(|r| r.link.expires_ms)
        .map(|r| r.link)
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
        crate::crypto::topic_from_secret(&crate::crypto::generate_secret())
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
        assert_ne!(crate::crypto::topic_from_secret(&link.channel_secret()), t, "the channel isn't the board");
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
    fn a_device_reuses_its_own_live_invite_while_it_has_twelve_hours_left() {
        let board = board_id_of(&topic());
        let me = DeviceKey::from_seed(&[1; 32]);
        let other = DeviceKey::from_seed(&[2; 32]);
        let mine = InviteRecord::create(&me, InviteLink::generate(board, 0, INVITE_TTL_MS), 0);
        let theirs = InviteRecord::create(&other, InviteLink::generate(board, 0, INVITE_TTL_MS), 0);
        let all = [mine.clone(), theirs];
        assert_eq!(reusable_invite(&all, &me.id(), &board, 1_000), Some(mine.link));
        assert_eq!(reusable_invite(&all, &me.id(), &board, INVITE_TTL_MS - INVITE_REUSE_MIN_LEFT_MS), Some(mine.link));
        assert_eq!(reusable_invite(&all, &me.id(), &board, INVITE_TTL_MS - INVITE_REUSE_MIN_LEFT_MS + 1), None, "under 12 h left");
        assert_eq!(reusable_invite(&all, &me.id(), &[0; 16], 1_000), None, "another board");
        let mut revoked = mine.clone();
        revoked.revoke(&me, 10);
        assert_eq!(reusable_invite(&[revoked], &me.id(), &board, 1_000), None, "revoked");
        assert_eq!(reusable_invite(&all[1..], &me.id(), &board, 1_000), None, "another device's invite");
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
}
