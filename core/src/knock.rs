//! Knock — request access to a board from a link that holds no secret
//! (`docs/planned/knock.md`).
//!
//! A board's name-only links carry its public **knock id** ([`knock_id_of`]): 128 bits
//! derived from the gossip topic. It isn't secret and can't be turned back into the
//! topic, so it finds, joins and reads nothing. Everything here is derived from it, so the
//! **knock channel is public**: it carries requests and answers, never board content,
//! and nothing on it grants access.
//!
//!   * [`knock_secret`] stands in for a board secret: the channel's gossip topic,
//!     frame cipher and pkarr rendezvous record are derived from it with the same
//!     functions a board uses, so anyone holding the knock id finds the channel.
//!   * A requester sends a [`Knock`]: the signed [`JoinRequest`] "Ask to edit" already
//!     sends, in an envelope its device key signs over `(knock id, nonce, sent_ms)`.
//!     Both sides show the request's [`JoinRequest::safety_code`], which covers the
//!     requester's signing and encryption keys and name: a swapped request shows a
//!     different code.
//!   * An owner device that approves answers with the board's invite link
//!     [sealed](seal_invite) to the encryption key the safety code covers, bound to
//!     `(knock id, device, nonce)`. The requester ([`KnockAsk`]) opens it only for its
//!     own pending knock, and only if the link's board has the knock id it asked: a
//!     link to another board is refused. Answers are signed by the answering device and
//!     name it ("Approved by …"). Owner devices keep requests in a [`KnockInbox`], which
//!     rate-limits and expires them.

use crate::identity::{verify, DeviceId, DeviceKey};
use crate::keywrap::ClientEncKey;
use crate::onboard::{clean_name, is_canonical_name, AskReannounce, JoinRequest};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use x25519_dalek::{PublicKey, StaticSecret};

/// A board's public knock id: 128 bits derived from its gossip topic ([`knock_id_of`]).
pub type KnockId = [u8; 16];

const KNOCK_ID_CONTEXT: &str = "riftpipe knock id v1";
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

/// The public knock id of the board with gossip `topic`.
pub fn knock_id_of(topic: &[u8; 32]) -> KnockId {
    let k = blake3::derive_key(KNOCK_ID_CONTEXT, topic);
    let mut id = [0u8; 16];
    id.copy_from_slice(&k[..16]);
    id
}

/// The knock channel's stand-in board secret for knock id `id`. Public: anyone with the
/// knock id derives it.
pub fn knock_secret(id: &KnockId) -> [u8; 32] {
    blake3::derive_key(KNOCK_CONTEXT, id)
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
fn knock_msg(id: &KnockId, device: &DeviceId, nonce: &[u8; 16], sent_ms: u64) -> Vec<u8> {
    postcard::to_allocvec(&(KNOCK_SIG_TAG, id, device, nonce, sent_ms)).expect("encode")
}

impl Knock {
    /// A request for board `id` from `key`, shown to the owner as `name` (cleaned to the
    /// canonical form, as Ask to edit's is).
    pub fn create(key: &DeviceKey, name: &str, id: &KnockId, nonce: [u8; 16], sent_ms: u64) -> Self {
        let request = JoinRequest::create(key, clean_name(name));
        let sig = key.sign(&knock_msg(id, &request.device_id, &nonce, sent_ms)).to_vec();
        Knock { request, nonce, sent_ms, sig }
    }

    /// Authentic for board `id`: both signatures verify and the name is canonical.
    pub fn verify(&self, id: &KnockId) -> bool {
        self.request.verify()
            && is_canonical_name(&self.request.name)
            && verify(&self.request.device_id, &knock_msg(id, &self.request.device_id, &self.nonce, self.sent_ms), &self.sig)
    }
}

/// An owner device's answer to one [`Knock`], signed by the answering device. The
/// board's other owner devices check `by` against their trust log and clear the request
/// too. The requester doesn't hold the trust log: an invite proves itself by opening to
/// the board it asked for; a deny is taken on trust.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct KnockAnswer {
    /// The requester's device id.
    pub device: DeviceId,
    /// The answered knock's nonce.
    pub nonce: [u8; 16],
    pub verdict: Verdict,
    /// The answering device.
    pub by: DeviceId,
    /// The answering device's name, shown to the requester ("Approved by …").
    pub by_name: String,
    /// Signature by `by` over [`answer_msg`].
    pub sig: Vec<u8>,
}

/// The bytes a [`KnockAnswer`] signs.
fn answer_msg(id: &KnockId, device: &DeviceId, nonce: &[u8; 16], verdict: &Verdict, by_name: &str) -> Vec<u8> {
    postcard::to_allocvec(&(KNOCK_ANSWER_SIG_TAG, id, device, nonce, verdict, by_name)).expect("encode")
}

impl KnockAnswer {
    /// `by`'s answer `verdict` on board `id` to the knock (`device`, `nonce`), naming
    /// itself `by_name` (cleaned).
    pub fn create(by: &DeviceKey, by_name: &str, id: &KnockId, device: DeviceId, nonce: [u8; 16], verdict: Verdict) -> Self {
        let by_name = clean_name(by_name);
        let sig = by.sign(&answer_msg(id, &device, &nonce, &verdict, &by_name)).to_vec();
        KnockAnswer { device, nonce, verdict, by: by.id(), by_name, sig }
    }

    /// Signed by `by` for board `id`, with a canonical name.
    pub fn verify(&self, id: &KnockId) -> bool {
        is_canonical_name(&self.by_name)
            && verify(&self.by, &answer_msg(id, &self.device, &self.nonce, &self.verdict, &self.by_name), &self.sig)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Approved: the board's invite link, sealed to the requester.
    Invite(SealedInvite),
    /// Declined.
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
/// from the shared secret, with `(knock id, device, nonce)` as associated data.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SealedInvite {
    pub eph_pub: [u8; 32],
    pub nonce: [u8; 24],
    pub ct: Vec<u8>,
}

fn invite_cipher(shared: &[u8; 32]) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(&Key::from(blake3::derive_key(INVITE_SEAL_CONTEXT, shared)))
}

fn invite_aad(id: &KnockId, device: &DeviceId, nonce: &[u8; 16]) -> Vec<u8> {
    postcard::to_allocvec(&(INVITE_SEAL_CONTEXT, id, device, nonce)).expect("encode")
}

/// Seal invite `link` for board `id` to the requester of `knock` (to the encryption key
/// its safety code covers).
pub fn seal_invite(link: &str, id: &KnockId, knock: &Knock) -> SealedInvite {
    let mut eph = [0u8; 32];
    getrandom::getrandom(&mut eph).expect("OS RNG unavailable");
    let eph = StaticSecret::from(eph);
    let shared = eph.diffie_hellman(&PublicKey::from(knock.request.enc_pub)).to_bytes();
    let mut nonce = [0u8; 24];
    getrandom::getrandom(&mut nonce).expect("OS RNG unavailable");
    let aad = invite_aad(id, &knock.request.device_id, &knock.nonce);
    let ct = invite_cipher(&shared)
        .encrypt(&XNonce::from(nonce), Payload { msg: link.as_bytes(), aad: &aad })
        .expect("seal");
    SealedInvite { eph_pub: PublicKey::from(&eph).to_bytes(), nonce, ct }
}

/// Open an invite sealed by [`seal_invite`] for our knock (`device`, `nonce`) on board
/// `id`. `None` unless it was sealed to `me` for exactly that knock.
pub fn open_invite(sealed: &SealedInvite, me: &ClientEncKey, id: &KnockId, device: &DeviceId, nonce: &[u8; 16]) -> Option<String> {
    let shared = me.diffie_hellman(&sealed.eph_pub);
    let aad = invite_aad(id, device, nonce);
    let pt = invite_cipher(&shared).decrypt(&XNonce::from(sealed.nonce), Payload { msg: &sealed.ct, aad: &aad }).ok()?;
    String::from_utf8(pt).ok()
}

/// How a requester's knock ended.
#[derive(Debug, Clone, PartialEq)]
pub enum KnockOutcome {
    /// Approved: open the board at `link`.
    Invited { link: String, by_name: String },
    /// Declined.
    Denied { by_name: String },
}

/// A requester's pending knock: what to send, when to re-send it, and which answer to
/// accept.
pub struct KnockAsk {
    id: KnockId,
    key: DeviceKey,
    knock: Knock,
    schedule: AskReannounce,
}

impl KnockAsk {
    /// Knock on board `id` as `key`, named `name`, at `now`. Send [`Self::message`] now.
    pub fn new(key: DeviceKey, name: &str, id: KnockId, nonce: [u8; 16], now: u64) -> Self {
        let knock = Knock::create(&key, name, &id, nonce, now);
        let mut schedule = AskReannounce::default();
        schedule.on_sent(now);
        KnockAsk { id, key, knock, schedule }
    }

    /// The knock to (re-)send.
    pub fn message(&self) -> KnockMsg {
        KnockMsg::Ask(self.knock.clone())
    }

    /// The code both screens show: the request's [`JoinRequest::safety_code`].
    pub fn safety_code(&self) -> String {
        self.knock.request.safety_code()
    }

    /// The board asked for.
    pub fn knock_id(&self) -> &KnockId {
        &self.id
    }

    /// Re-send now, on the backed-off clock? A re-send is re-signed with the same
    /// nonce at `now`, so it stays inside the owners' clock-skew window however long
    /// the page waits.
    pub fn due(&mut self, now: u64) -> Option<KnockMsg> {
        self.schedule.due(now).then(|| self.resign(now))
    }

    /// A peer joined the channel (maybe an owner device that just opened the board):
    /// re-send now unless we just did.
    pub fn nudge(&mut self, now: u64) -> Option<KnockMsg> {
        self.schedule.nudge(now).then(|| self.resign(now))
    }

    fn resign(&mut self, now: u64) -> KnockMsg {
        let sig = self.key.sign(&knock_msg(&self.id, &self.knock.request.device_id, &self.knock.nonce, now)).to_vec();
        self.knock.sent_ms = now;
        self.knock.sig = sig;
        self.message()
    }

    /// An answer arrived. `Some` once it settles our knock: a deny for it, or an invite
    /// sealed to our key for it whose link's board has the knock id we asked for
    /// (`topic_of_link` reads a link's board topic). Anything else — another knock's
    /// answer, a forgery, an invite to another board — is `None`, and we keep waiting.
    pub fn receive(&self, answer: &KnockAnswer, topic_of_link: impl Fn(&str) -> Option<[u8; 32]>) -> Option<KnockOutcome> {
        if answer.device != self.knock.request.device_id || answer.nonce != self.knock.nonce || !answer.verify(&self.id) {
            return None;
        }
        match &answer.verdict {
            Verdict::Deny => Some(KnockOutcome::Denied { by_name: answer.by_name.clone() }),
            Verdict::Invite(sealed) => {
                let me = ClientEncKey::from_seed(&self.key.seed());
                let link = open_invite(sealed, &me, &self.id, &self.knock.request.device_id, &self.knock.nonce)?;
                let topic = topic_of_link(&link)?;
                (knock_id_of(&topic) == self.id).then(|| KnockOutcome::Invited { link, by_name: answer.by_name.clone() })
            }
        }
    }
}

/// What [`KnockInbox::offer`] did with a knock.
#[derive(Debug, PartialEq)]
pub enum Offered {
    /// A new request, or a pending one that changed (new name or nonce): show it.
    Shown,
    /// Already pending and unchanged (a re-send): nothing to show.
    Pending,
    /// Already answered: send this answer again (the first may have been lost).
    Answered(Box<KnockAnswer>),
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
    /// Take in `knock`, received at `now` on board `id`'s channel.
    pub fn offer(&mut self, knock: Knock, id: &KnockId, now: u64) -> Offered {
        self.prune(now);
        if now.abs_diff(knock.sent_ms) > KNOCK_MAX_SKEW_MS || !knock.verify(id) {
            return Offered::Dropped;
        }
        let device = knock.request.device_id;
        if let Some((answer, _)) = self.answered.iter().find(|(a, _)| a.device == device && a.nonce == knock.nonce) {
            return Offered::Answered(Box::new(answer.clone()));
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

    /// Answer `device`'s pending knock on board `id` with `verdict` (built from the knock,
    /// e.g. an invite sealed to it), signed by `by` as `by_name`, at `now`: the row goes,
    /// and the answer is kept to re-send. `None` if no knock from `device` is pending.
    pub fn answer(
        &mut self,
        by: &DeviceKey,
        by_name: &str,
        id: &KnockId,
        device: &DeviceId,
        verdict: impl FnOnce(&Knock) -> Verdict,
        now: u64,
    ) -> Option<KnockAnswer> {
        let at = self.rows.iter().position(|(k, _)| k.request.device_id == *device)?;
        let (knock, _) = self.rows.remove(at);
        let answer = KnockAnswer::create(by, by_name, id, *device, knock.nonce, verdict(&knock));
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

    const ID: KnockId = [7; 16];

    fn knock(seed: u8, name: &str, nonce: u8, sent_ms: u64) -> (DeviceKey, Knock) {
        let key = DeviceKey::from_seed(&[seed; 32]);
        let k = Knock::create(&key, name, &ID, [nonce; 16], sent_ms);
        (key, k)
    }

    #[test]
    fn the_knock_id_follows_the_topic_and_hides_it() {
        let topic = crate::crypto::topic_from_secret(&crate::crypto::generate_secret());
        let id = knock_id_of(&topic);
        assert_eq!(id, knock_id_of(&topic));
        assert_ne!(id[..], topic[..16], "not a prefix of the topic");
        assert_ne!(knock_secret(&id), knock_secret(&[0; 16]));
        assert_ne!(crate::crypto::topic_from_secret(&knock_secret(&id)), topic, "the knock channel isn't the board");
    }

    #[test]
    fn a_knock_verifies_only_for_its_board_and_round_trips() {
        let (_, k) = knock(1, "  Ann ", 9, 1_000);
        assert_eq!(k.request.name, "Ann", "the name is cleaned before signing");
        assert!(k.verify(&ID));
        assert!(!k.verify(&[8; 16]), "bound to the board's knock id");
        let mut forged = k.clone();
        forged.sent_ms += 1;
        assert!(!forged.verify(&ID), "the envelope covers the send time");
        let mut swapped = k.clone();
        swapped.nonce = [7; 16];
        assert!(!swapped.verify(&ID), "and the nonce");
        let msg = KnockMsg::Ask(k.clone());
        assert_eq!(KnockMsg::decode(&msg.encode()), Some(msg));
        assert_eq!(KnockMsg::decode(b"junk"), None);
    }

    #[test]
    fn the_safety_code_is_the_join_requests_and_differs_for_a_substituted_request() {
        let key = DeviceKey::from_seed(&[1; 32]);
        let ask = KnockAsk::new(DeviceKey::from_seed(&[1; 32]), "Ann", ID, [1; 16], 0);
        assert_eq!(ask.safety_code(), JoinRequest::create(&key, "Ann").safety_code(), "#62's code, unchanged");
        let KnockMsg::Ask(sent) = ask.message() else { panic!() };
        assert_eq!(sent.request.safety_code(), ask.safety_code(), "the owner shows the same code");
        let (_, impostor) = knock(2, "Ann", 1, 0);
        assert_ne!(impostor.request.safety_code(), ask.safety_code(), "another device under the same name");
        let mut swapped = sent.clone();
        swapped.request = impostor.request.clone();
        assert!(!swapped.verify(&ID), "a request swapped into another device's envelope doesn't verify");
    }

    #[test]
    fn an_invite_opens_only_for_the_knock_it_answers() {
        let (key, k) = knock(2, "Bo", 5, 0);
        let me = ClientEncKey::from_seed(&key.seed());
        let sealed = seal_invite("ticket-hex", &ID, &k);
        let device = k.request.device_id;
        assert_eq!(open_invite(&sealed, &me, &ID, &device, &k.nonce).as_deref(), Some("ticket-hex"));
        assert_eq!(open_invite(&sealed, &me, &ID, &device, &[0; 16]), None, "another knock's nonce");
        assert_eq!(open_invite(&sealed, &me, &[9; 16], &device, &k.nonce), None, "another board");
        let other = DeviceKey::from_seed(&[3; 32]);
        assert_eq!(open_invite(&sealed, &ClientEncKey::from_seed(&other.seed()), &ID, &device, &k.nonce), None, "another device");
    }

    #[test]
    fn the_requester_accepts_an_invite_only_to_the_board_it_asked_for() {
        let topic = crate::crypto::topic_from_secret(&crate::crypto::generate_secret());
        let id = knock_id_of(&topic);
        let other_topic = crate::crypto::topic_from_secret(&crate::crypto::generate_secret());
        let ask = KnockAsk::new(DeviceKey::from_seed(&[4; 32]), "Cy", id, [3; 16], 0);
        let KnockMsg::Ask(k) = ask.message() else { panic!() };
        let owner = DeviceKey::from_seed(&[60; 32]);
        let topic_of = |link: &str| match link {
            "right" => Some(topic),
            "wrong" => Some(other_topic),
            _ => None,
        };
        let invite = |link: &str| KnockAnswer::create(&owner, "Owner laptop", &id, k.request.device_id, k.nonce, Verdict::Invite(seal_invite(link, &id, &k)));
        assert_eq!(
            ask.receive(&invite("right"), topic_of),
            Some(KnockOutcome::Invited { link: "right".into(), by_name: "Owner laptop".into() })
        );
        assert_eq!(ask.receive(&invite("wrong"), topic_of), None, "a link to another board");
        assert_eq!(ask.receive(&invite("garbage"), topic_of), None, "not a link");
        let mut renamed = invite("right");
        renamed.by_name = "Someone else".into();
        assert_eq!(ask.receive(&renamed, topic_of), None, "the approver's name is signed");
        let (_, impostor) = knock(5, "Cy", 3, 0);
        let for_impostor = KnockAnswer::create(&owner, "Owner", &id, k.request.device_id, k.nonce, Verdict::Invite(seal_invite("right", &id, &impostor)));
        assert_eq!(ask.receive(&for_impostor, topic_of), None, "sealed to a substituted request's key");
        let older = KnockAnswer::create(&owner, "Owner", &id, k.request.device_id, [0; 16], Verdict::Deny);
        assert_eq!(ask.receive(&older, topic_of), None, "an answer to another knock");
        let deny = KnockAnswer::create(&owner, "Owner", &id, k.request.device_id, k.nonce, Verdict::Deny);
        assert_eq!(ask.receive(&deny, topic_of), Some(KnockOutcome::Denied { by_name: "Owner".into() }));
    }

    #[test]
    fn a_waiting_requester_re_signs_its_knock_so_owners_keep_taking_it() {
        let mut ask = KnockAsk::new(DeviceKey::from_seed(&[4; 32]), "Cy", ID, [3; 16], 0);
        assert!(ask.due(4_999).is_none());
        let later = KNOCK_MAX_SKEW_MS * 3;
        let mut last = None;
        let mut t = 5_000;
        while t <= later {
            if let Some(m) = ask.due(t) {
                last = Some((m, t));
            }
            t += 1_000;
        }
        let Some((KnockMsg::Ask(k), sent_at)) = last else { panic!("re-sent") };
        assert!(k.verify(&ID) && k.nonce == [3; 16]);
        let mut inbox = KnockInbox::default();
        assert_eq!(inbox.offer(k, &ID, later), Offered::Shown, "still inside the skew window");
        assert!(ask.nudge(sent_at + 1).is_none(), "just sent");
        assert!(ask.nudge(sent_at + 5_000).is_some(), "an owner showed up");
    }

    #[test]
    fn the_inbox_keeps_one_row_per_device_and_drops_stale_or_forged_knocks() {
        let mut inbox = KnockInbox::default();
        let now = 1_000_000;
        let (key, k) = knock(1, "Ann", 1, now);
        assert_eq!(inbox.offer(k.clone(), &ID, now), Offered::Shown);
        assert_eq!(inbox.offer(k.clone(), &ID, now + 5_000), Offered::Pending, "a re-send");
        let renamed = Knock::create(&key, "Ann B", &ID, [1; 16], now);
        assert_eq!(inbox.offer(renamed, &ID, now + 6_000), Offered::Shown, "a new name replaces the row");
        assert_eq!(inbox.pending().count(), 1);
        let (_, stale) = knock(2, "Old", 2, now - KNOCK_MAX_SKEW_MS - 1);
        assert_eq!(inbox.offer(stale, &ID, now), Offered::Dropped, "too old: a replay");
        let (_, wrong_board) = knock(3, "X", 3, now);
        assert_eq!(inbox.offer(wrong_board, &[0; 16], now), Offered::Dropped, "signed for another board");
        assert!(!inbox.prune(now + KNOCK_EXPIRE_MS - 1));
        assert!(inbox.prune(now + 6_000 + KNOCK_EXPIRE_MS), "the requester stopped re-sending");
        assert_eq!(inbox.pending().count(), 0);
    }

    #[test]
    fn the_inbox_rate_limits_and_caps_new_requests() {
        let mut inbox = KnockInbox::default();
        let now = 5_000_000;
        for i in 0..KNOCK_RATE_MAX as u8 {
            assert_eq!(inbox.offer(knock(10 + i, "n", i, now).1, &ID, now), Offered::Shown);
        }
        assert_eq!(inbox.offer(knock(99, "n", 0, now).1, &ID, now), Offered::Dropped, "over the rate");
        let later = now + KNOCK_RATE_WINDOW_MS;
        for i in 0..KNOCK_RATE_MAX as u8 {
            assert_eq!(inbox.offer(knock(40 + i, "n", i, later).1, &ID, later), Offered::Shown);
        }
        let later2 = later + KNOCK_RATE_WINDOW_MS;
        assert_eq!(inbox.pending().count(), KNOCK_INBOX_MAX);
        assert_eq!(inbox.offer(knock(98, "n", 0, later2).1, &ID, later2), Offered::Dropped, "inbox full");
        assert_eq!(inbox.offer(knock(10, "n", 0, later2).1, &ID, later2), Offered::Pending, "a pending row still refreshes");
    }

    #[test]
    fn an_answered_knock_asked_again_gets_the_same_answer() {
        let mut inbox = KnockInbox::default();
        let now = 2_000_000;
        let (key, k) = knock(1, "Ann", 1, now);
        let device = k.request.device_id;
        inbox.offer(k.clone(), &ID, now);
        let owner = DeviceKey::from_seed(&[50; 32]);
        assert_eq!(inbox.answer(&owner, "O", &ID, &[0; 32], |_| Verdict::Deny, now), None, "no such request");
        let answer = inbox.answer(&owner, "O", &ID, &device, |_| Verdict::Deny, now).expect("answered");
        assert_eq!(answer.nonce, k.nonce);
        assert!(answer.verify(&ID) && !answer.verify(&[0; 16]), "signed by the owner for this board");
        assert_eq!(inbox.pending().count(), 0);
        assert_eq!(inbox.offer(k.clone(), &ID, now + 60_000), Offered::Answered(Box::new(answer)));
        let fresh = Knock::create(&key, "Ann", &ID, [2; 16], now + 61_000);
        assert_eq!(inbox.offer(fresh, &ID, now + 61_000), Offered::Shown, "a new request (new nonce) asks again");
        inbox.prune(now + KNOCK_ANSWER_KEEP_MS + 1);
        assert_eq!(inbox.offer(k, &ID, now + KNOCK_ANSWER_KEEP_MS + 1), Offered::Dropped, "the old knock is stale by then");
    }

    #[test]
    fn another_owners_answer_settles_the_matching_request_only() {
        let mut inbox = KnockInbox::default();
        let now = 3_000_000;
        let (_, k) = knock(1, "Ann", 1, now);
        let device = k.request.device_id;
        inbox.offer(k.clone(), &ID, now);
        let other_owner = DeviceKey::from_seed(&[51; 32]);
        let stale = KnockAnswer::create(&other_owner, "P", &ID, device, [9; 16], Verdict::Deny);
        assert!(!inbox.settle(stale, now), "an answer to an older knock leaves this one");
        let answer = KnockAnswer::create(&other_owner, "P", &ID, device, k.nonce, Verdict::Deny);
        assert!(inbox.settle(answer.clone(), now));
        assert_eq!(inbox.pending().count(), 0);
        assert_eq!(inbox.offer(k, &ID, now + 1), Offered::Answered(Box::new(answer)), "and re-sends it");
    }
}
