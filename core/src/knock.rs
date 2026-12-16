//! Knock — request access to a board from a link that only names it
//! (`docs/planned/knock.md`).
//!
//! A board link (`?b=<slug>&fp=<fp>`) carries no secret, only the board's public
//! 32-bit fingerprint: the first 4 bytes of its gossip topic. Everything here is
//! derived from that fingerprint, so the **knock channel is public**: it carries
//! requests and answers, never board content, and nothing on it grants access.
//!
//!   * [`knock_secret`] stands in for a board secret: the channel's gossip topic,
//!     frame cipher and pkarr rendezvous record are derived from it with the same
//!     functions a board uses (`crypto::topic_from_secret`, `MeshCipher::from_secret`,
//!     `rendezvous`), so anyone holding the fingerprint finds the channel.
//!   * A requester sends a [`Knock`]: the signed [`JoinRequest`] "Ask to edit" already
//!     sends, in an envelope its device key signs over `(fp, nonce, sent_ms)`.
//!   * An owner device that approves answers with the board's invite link
//!     [sealed](seal_invite) to the requester's X25519 key and bound to `(fp, device,
//!     nonce)`; a deny is an unsealed [`Verdict::Deny`]. Owner devices keep requests in
//!     a [`KnockInbox`], which rate-limits and expires them.

use crate::identity::{verify, DeviceId, DeviceKey};
use crate::keywrap::ClientEncKey;
use crate::onboard::{clean_name, is_canonical_name, JoinRequest};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use x25519_dalek::{PublicKey, StaticSecret};

/// A board's public fingerprint: the first 4 bytes of its gossip topic.
pub type Fingerprint = [u8; 4];

const KNOCK_CONTEXT: &str = "riftpipe knock v1";
const INVITE_SEAL_CONTEXT: &str = "riftpipe invite seal v1";
const KNOCK_SIG_TAG: &str = "riftpipe-knock-v1";
const KNOCK_ANSWER_SIG_TAG: &str = "riftpipe-knock-answer-v1";

/// A request whose `sent_ms` is further than this from the receiver's clock is ignored
/// (a replay, or a badly skewed clock).
pub const KNOCK_MAX_SKEW_MS: u64 = 600_000;
/// A pending request the requester stopped re-sending for this long is dropped: the page
/// that asked was closed.
pub const KNOCK_EXPIRE_MS: u64 = 600_000;
/// Most requests an owner device holds at once.
pub const KNOCK_INBOX_MAX: usize = 20;
/// Most new requests an owner device takes in [`KNOCK_RATE_WINDOW_MS`].
pub const KNOCK_RATE_MAX: usize = 10;
/// The rate limit's window.
pub const KNOCK_RATE_WINDOW_MS: u64 = 60_000;
/// How long an owner device re-sends its answer to a request that is asked again (the
/// first answer may have been lost: gossip is ephemeral).
pub const KNOCK_ANSWER_KEEP_MS: u64 = 600_000;

/// The board fingerprint of gossip `topic`.
pub fn fingerprint_of(topic: &[u8; 32]) -> Fingerprint {
    [topic[0], topic[1], topic[2], topic[3]]
}

/// The knock channel's stand-in board secret for fingerprint `fp`. Public: anyone with
/// the fingerprint derives it.
pub fn knock_secret(fp: &Fingerprint) -> [u8; 32] {
    blake3::derive_key(KNOCK_CONTEXT, fp)
}

/// A request for a board's invite, sent on the knock channel.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Knock {
    /// The requester's signed join request (device id, encryption key, name).
    pub request: JoinRequest,
    /// Fresh per request; the answer is bound to it.
    pub nonce: [u8; 16],
    /// When the requester sent it (its clock, ms since the epoch).
    pub sent_ms: u64,
    /// Signature by `request.device_id` over [`knock_msg`].
    pub sig: Vec<u8>,
}

/// The bytes a [`Knock`]'s envelope signs.
fn knock_msg(fp: &Fingerprint, device: &DeviceId, nonce: &[u8; 16], sent_ms: u64) -> Vec<u8> {
    postcard::to_allocvec(&(KNOCK_SIG_TAG, fp, device, nonce, sent_ms)).expect("encode")
}

impl Knock {
    /// A request for board `fp` from `key`, shown to the owner as `name` (cleaned to the
    /// canonical form, as Ask to edit's is).
    pub fn create(key: &DeviceKey, name: &str, fp: &Fingerprint, nonce: [u8; 16], sent_ms: u64) -> Self {
        let request = JoinRequest::create(key, clean_name(name));
        let sig = key.sign(&knock_msg(fp, &request.device_id, &nonce, sent_ms)).to_vec();
        Knock { request, nonce, sent_ms, sig }
    }

    /// Authentic for board `fp`: both signatures verify and the name is canonical.
    pub fn verify(&self, fp: &Fingerprint) -> bool {
        self.request.verify()
            && is_canonical_name(&self.request.name)
            && verify(&self.request.device_id, &knock_msg(fp, &self.request.device_id, &self.nonce, self.sent_ms), &self.sig)
    }
}

/// An owner device's answer to one [`Knock`], signed by the answering device so the
/// board's other owner devices can tell a real answer (from an Admin in their trust log)
/// and clear the request too. The requester doesn't hold the trust log and can't check
/// `by`: an invite proves itself by opening; a deny is taken on trust.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct KnockAnswer {
    /// The requester's device id.
    pub device: DeviceId,
    /// The answered knock's nonce.
    pub nonce: [u8; 16],
    pub verdict: Verdict,
    /// The answering device.
    pub by: DeviceId,
    /// Signature by `by` over [`answer_msg`].
    pub sig: Vec<u8>,
}

/// The bytes a [`KnockAnswer`] signs.
fn answer_msg(fp: &Fingerprint, device: &DeviceId, nonce: &[u8; 16], verdict: &Verdict) -> Vec<u8> {
    postcard::to_allocvec(&(KNOCK_ANSWER_SIG_TAG, fp, device, nonce, verdict)).expect("encode")
}

impl KnockAnswer {
    /// `by`'s answer `verdict` on board `fp` to the knock (`device`, `nonce`).
    pub fn create(by: &DeviceKey, fp: &Fingerprint, device: DeviceId, nonce: [u8; 16], verdict: Verdict) -> Self {
        let sig = by.sign(&answer_msg(fp, &device, &nonce, &verdict)).to_vec();
        KnockAnswer { device, nonce, verdict, by: by.id(), sig }
    }

    /// Signed by `by` for board `fp`.
    pub fn verify(&self, fp: &Fingerprint) -> bool {
        verify(&self.by, &answer_msg(fp, &self.device, &self.nonce, &self.verdict), &self.sig)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Approved: the board's invite link, sealed to the requester.
    Invite(SealedInvite),
    /// Declined. Not authenticated: a forged deny only makes the requester ask again.
    Deny,
}

/// What travels on the knock channel.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum KnockMsg {
    Ask(Knock),
    Answer(KnockAnswer),
}

impl KnockMsg {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(self).expect("encode")
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        postcard::from_bytes(bytes).ok()
    }
}

/// An invite link sealed to one requester's X25519 key: an ephemeral X25519 key does
/// ECDH with it, and the link is sealed with XChaCha20-Poly1305 under a key derived
/// from the shared secret, with `(fp, device, nonce)` as associated data.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SealedInvite {
    pub eph_pub: [u8; 32],
    pub nonce: [u8; 24],
    pub ct: Vec<u8>,
}

fn invite_cipher(shared: &[u8; 32]) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(&Key::from(blake3::derive_key(INVITE_SEAL_CONTEXT, shared)))
}

fn invite_aad(fp: &Fingerprint, device: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&(INVITE_SEAL_CONTEXT, fp, device, nonce)).expect("encode")
}

/// Seal invite `link` for board `fp` to the requester of `knock`.
pub fn seal_invite(link: &str, fp: &Fingerprint, knock: &Knock) -> SealedInvite {
    let mut eph = [0u8; 32];
    getrandom::getrandom(&mut eph).expect("OS RNG unavailable");
    let eph = StaticSecret::from(eph);
    let shared = eph.diffie_hellman(&PublicKey::from(knock.request.enc_pub)).to_bytes();
    let mut nonce = [0u8; 24];
    getrandom::getrandom(&mut nonce).expect("OS RNG unavailable");
    let aad = invite_aad(fp, &knock.request.device_id, &knock.nonce);
    let ct = invite_cipher(&shared)
        .encrypt(&XNonce::from(nonce), Payload { msg: link.as_bytes(), aad: &aad })
        .expect("seal");
    SealedInvite { eph_pub: PublicKey::from(&eph).to_bytes(), nonce, ct }
}

/// Open an invite sealed by [`seal_invite`] for our knock (`device`, `nonce`) on board
/// `fp`. `None` unless it was sealed to `me` for exactly that knock.
pub fn open_invite(sealed: &SealedInvite, me: &ClientEncKey, fp: &Fingerprint, device: &DeviceId, nonce: &[u8; 16]) -> Option<String> {
    let shared = me.diffie_hellman(&sealed.eph_pub);
    let aad = invite_aad(fp, device, nonce);
    let pt = invite_cipher(&shared).decrypt(&XNonce::from(sealed.nonce), Payload { msg: &sealed.ct, aad: &aad }).ok()?;
    String::from_utf8(pt).ok()
}

/// What [`KnockInbox::offer`] did with a knock.
#[derive(Debug, PartialEq)]
pub enum Offered {
    /// A new request, or a pending one that changed (new name or nonce): show it.
    Shown,
    /// Already pending and unchanged (a re-send): nothing to show.
    Pending,
    /// Already answered: send this answer again (the first may have been lost).
    Answered(KnockAnswer),
    /// Dropped: inauthentic, stale, over the rate limit, or the inbox is full.
    Dropped,
}

/// An owner device's pending requests on one board's knock channel: one row per
/// device, rate-limited, expired once the requester stops re-sending.
#[derive(Debug, Default)]
pub struct KnockInbox {
    /// Pending knocks with when each was last heard.
    rows: Vec<(Knock, u64)>,
    /// When each recently accepted new row arrived (the rate limit).
    recent: Vec<u64>,
    /// Answers given, with when, re-sent to a re-asked knock for [`KNOCK_ANSWER_KEEP_MS`].
    answered: Vec<(KnockAnswer, u64)>,
}

impl KnockInbox {
    /// Take in `knock`, received at `now` on board `fp`'s channel.
    pub fn offer(&mut self, knock: Knock, fp: &Fingerprint, now: u64) -> Offered {
        self.prune(now);
        if now.abs_diff(knock.sent_ms) > KNOCK_MAX_SKEW_MS || !knock.verify(fp) {
            return Offered::Dropped;
        }
        let device = knock.request.device_id;
        if let Some((answer, _)) = self.answered.iter().find(|(a, _)| a.device == device && a.nonce == knock.nonce) {
            return Offered::Answered(answer.clone());
        }
        if let Some(row) = self.rows.iter_mut().find(|(k, _)| k.request.device_id == device) {
            let changed = row.0.nonce != knock.nonce || row.0.request.name != knock.request.name;
            *row = (knock, now);
            return if changed { Offered::Shown } else { Offered::Pending };
        }
        if self.rows.len() >= KNOCK_INBOX_MAX || self.recent.len() >= KNOCK_RATE_MAX {
            return Offered::Dropped;
        }
        self.recent.push(now);
        self.rows.push((knock, now));
        Offered::Shown
    }

    /// Drop expired rows, rate-limit stamps and kept answers. `true` if a row went.
    pub fn prune(&mut self, now: u64) -> bool {
        let before = self.rows.len();
        self.rows.retain(|(_, seen)| now.saturating_sub(*seen) < KNOCK_EXPIRE_MS);
        self.recent.retain(|t| now.saturating_sub(*t) < KNOCK_RATE_WINDOW_MS);
        self.answered.retain(|(_, t)| now.saturating_sub(*t) < KNOCK_ANSWER_KEEP_MS);
        self.rows.len() != before
    }

    /// The pending knocks, oldest first.
    pub fn pending(&self) -> impl Iterator<Item = &Knock> {
        self.rows.iter().map(|(k, _)| k)
    }

    /// The pending knock from `device`, if any.
    pub fn get(&self, device: &DeviceId) -> Option<&Knock> {
        self.rows.iter().find(|(k, _)| k.request.device_id == *device).map(|(k, _)| k)
    }

    /// Answer `device`'s pending knock on board `fp` with `verdict`, signed by `by`, at
    /// `now`: the row goes, and the answer is kept to re-send. `None` if no knock from
    /// `device` is pending.
    pub fn answer(&mut self, by: &DeviceKey, fp: &Fingerprint, device: &DeviceId, verdict: Verdict, now: u64) -> Option<KnockAnswer> {
        let at = self.rows.iter().position(|(k, _)| k.request.device_id == *device)?;
        let (knock, _) = self.rows.remove(at);
        let answer = KnockAnswer::create(by, fp, *device, knock.nonce, verdict);
        self.answered.push((answer.clone(), now));
        Some(answer)
    }

    /// Another owner device answered (the caller checked `answer` is signed by one that
    /// may answer): clear the matching pending row and keep the answer to re-send.
    /// `true` if a row went.
    pub fn settle(&mut self, answer: KnockAnswer, now: u64) -> bool {
        let before = self.rows.len();
        self.rows.retain(|(k, _)| !(k.request.device_id == answer.device && k.nonce == answer.nonce));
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

    const FP: Fingerprint = [1, 2, 3, 4];

    fn knock(seed: u8, name: &str, nonce: u8, sent_ms: u64) -> (DeviceKey, Knock) {
        let key = DeviceKey::from_seed(&[seed; 32]);
        let k = Knock::create(&key, name, &FP, [nonce; 16], sent_ms);
        (key, k)
    }

    #[test]
    fn fingerprint_and_knock_secret_follow_the_topic() {
        let secret = crate::crypto::generate_secret();
        let topic = crate::crypto::topic_from_secret(&secret);
        let fp = fingerprint_of(&topic);
        assert_eq!(fp, topic[..4]);
        assert_eq!(knock_secret(&fp), knock_secret(&fingerprint_of(&topic)));
        assert_ne!(knock_secret(&fp), knock_secret(&[0; 4]));
        assert_ne!(crate::crypto::topic_from_secret(&knock_secret(&fp)), topic, "the knock channel isn't the board");
    }

    #[test]
    fn a_knock_verifies_only_for_its_board_and_round_trips() {
        let (_, k) = knock(1, "  Ann ", 9, 1_000);
        assert_eq!(k.request.name, "Ann", "the name is cleaned before signing");
        assert!(k.verify(&FP));
        assert!(!k.verify(&[4, 3, 2, 1]), "bound to the board's fingerprint");
        let mut forged = k.clone();
        forged.sent_ms += 1;
        assert!(!forged.verify(&FP), "the envelope covers the send time");
        let mut swapped = k.clone();
        swapped.nonce = [7; 16];
        assert!(!swapped.verify(&FP), "and the nonce");
        let msg = KnockMsg::Ask(k.clone());
        assert_eq!(KnockMsg::decode(&msg.encode()), Some(msg));
        assert_eq!(KnockMsg::decode(b"junk"), None);
    }

    #[test]
    fn an_invite_opens_only_for_the_knock_it_answers() {
        let (key, k) = knock(2, "Bo", 5, 0);
        let me = ClientEncKey::from_seed(&key.seed());
        let sealed = seal_invite("ticket-hex", &FP, &k);
        let device = k.request.device_id;
        assert_eq!(open_invite(&sealed, &me, &FP, &device, &k.nonce).as_deref(), Some("ticket-hex"));
        assert_eq!(open_invite(&sealed, &me, &FP, &device, &[0; 16]), None, "another knock's nonce");
        assert_eq!(open_invite(&sealed, &me, &[9; 4], &device, &k.nonce), None, "another board");
        let other = DeviceKey::from_seed(&[3; 32]);
        assert_eq!(open_invite(&sealed, &ClientEncKey::from_seed(&other.seed()), &FP, &device, &k.nonce), None, "another device");
    }

    #[test]
    fn the_inbox_keeps_one_row_per_device_and_drops_stale_or_forged_knocks() {
        let mut inbox = KnockInbox::default();
        let now = 1_000_000;
        let (key, k) = knock(1, "Ann", 1, now);
        assert_eq!(inbox.offer(k.clone(), &FP, now), Offered::Shown);
        assert_eq!(inbox.offer(k.clone(), &FP, now + 5_000), Offered::Pending, "a re-send");
        let renamed = Knock::create(&key, "Ann B", &FP, [1; 16], now);
        assert_eq!(inbox.offer(renamed, &FP, now + 6_000), Offered::Shown, "a new name replaces the row");
        assert_eq!(inbox.pending().count(), 1);
        let (_, stale) = knock(2, "Old", 2, now - KNOCK_MAX_SKEW_MS - 1);
        assert_eq!(inbox.offer(stale, &FP, now), Offered::Dropped, "too old: a replay");
        let (_, wrong_board) = knock(3, "X", 3, now);
        assert_eq!(inbox.offer(wrong_board, &[0; 4], now), Offered::Dropped, "signed for another board");
        assert!(!inbox.prune(now + KNOCK_EXPIRE_MS - 1));
        assert!(inbox.prune(now + 6_000 + KNOCK_EXPIRE_MS), "the requester stopped re-sending");
        assert_eq!(inbox.pending().count(), 0);
    }

    #[test]
    fn the_inbox_rate_limits_and_caps_new_requests() {
        let mut inbox = KnockInbox::default();
        let now = 5_000_000;
        for i in 0..KNOCK_RATE_MAX as u8 {
            assert_eq!(inbox.offer(knock(10 + i, "n", i, now).1, &FP, now), Offered::Shown);
        }
        assert_eq!(inbox.offer(knock(99, "n", 0, now).1, &FP, now), Offered::Dropped, "over the rate");
        let later = now + KNOCK_RATE_WINDOW_MS;
        for i in 0..KNOCK_RATE_MAX as u8 {
            assert_eq!(inbox.offer(knock(40 + i, "n", i, later).1, &FP, later), Offered::Shown);
        }
        let later2 = later + KNOCK_RATE_WINDOW_MS;
        assert_eq!(inbox.pending().count(), KNOCK_INBOX_MAX);
        assert_eq!(inbox.offer(knock(98, "n", 0, later2).1, &FP, later2), Offered::Dropped, "inbox full");
        assert_eq!(inbox.offer(knock(10, "n", 0, later2).1, &FP, later2), Offered::Pending, "a pending row still refreshes");
    }

    #[test]
    fn an_answered_knock_asked_again_gets_the_same_answer() {
        let mut inbox = KnockInbox::default();
        let now = 2_000_000;
        let (_, k) = knock(1, "Ann", 1, now);
        let device = k.request.device_id;
        inbox.offer(k.clone(), &FP, now);
        let owner = DeviceKey::from_seed(&[50; 32]);
        assert_eq!(inbox.answer(&owner, &FP, &[0; 32], Verdict::Deny, now), None, "no such request");
        let answer = inbox.answer(&owner, &FP, &device, Verdict::Deny, now).expect("answered");
        assert_eq!(answer.nonce, k.nonce);
        assert!(answer.verify(&FP) && !answer.verify(&[0; 4]), "signed by the owner for this board");
        assert_eq!(inbox.pending().count(), 0);
        assert_eq!(inbox.offer(k.clone(), &FP, now + 60_000), Offered::Answered(answer));
        let (key, _) = knock(1, "Ann", 1, now);
        let fresh = Knock::create(&key, "Ann", &FP, [2; 16], now + 61_000);
        assert_eq!(inbox.offer(fresh, &FP, now + 61_000), Offered::Shown, "a new request (new nonce) asks again");
        inbox.prune(now + KNOCK_ANSWER_KEEP_MS + 1);
        assert_eq!(inbox.offer(k, &FP, now + KNOCK_ANSWER_KEEP_MS + 1), Offered::Dropped, "the old knock is stale by then");
    }

    #[test]
    fn another_owners_answer_settles_the_matching_request_only() {
        let mut inbox = KnockInbox::default();
        let now = 3_000_000;
        let (_, k) = knock(1, "Ann", 1, now);
        let device = k.request.device_id;
        inbox.offer(k.clone(), &FP, now);
        let other_owner = DeviceKey::from_seed(&[51; 32]);
        let stale = KnockAnswer::create(&other_owner, &FP, device, [9; 16], Verdict::Deny);
        assert!(!inbox.settle(stale, now), "an answer to an older knock leaves this one");
        let answer = KnockAnswer::create(&other_owner, &FP, device, k.nonce, Verdict::Deny);
        assert!(inbox.settle(answer.clone(), now));
        assert_eq!(inbox.pending().count(), 0);
        assert_eq!(inbox.offer(k, &FP, now + 1), Offered::Answered(answer), "and re-sends it");
    }
}
