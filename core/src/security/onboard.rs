//! Onboarding — the lib backend for adding a person or a device to a board
//! (`docs/security/user-flows.md`). Both the **request-to-join** flow
//! (Google-Docs "request access", asynchronous) and **device-linking** (your own
//! device, co-present) reduce to the same two data items:
//!
//!   * a signed [`JoinRequest`] — the newcomer proving it holds its keys and
//!     publishing what an admin needs: its signing id (write authority), its
//!     encryption pubkey (a wrap target for read), and a self-asserted name;
//!   * an [`approve`] result — a signed **grant** (trust-log entry) plus a
//!     **wrapped epoch key**, so the newcomer becomes both an authorized writer
//!     and a reader in one admin action.
//!
//! The two flows differ only in *assurance*, which is UX, not data: device
//! linking confirms the request out-of-band (a QR / [`safety_code`]) because the
//! devices are co-present; request-to-join approves a recognized name. A UI
//! calls these functions for all the crypto; it only renders and confirms.

use crate::security::identity::{verify, DeviceId, DeviceKey, Role, TrustEntry};
use crate::security::keywrap::{wrap_epoch, ClientEncKey, EncPublic, EpochKey, WrappedEpoch};
use serde::{Deserialize, Serialize};

/// Display names are self-asserted and shown to an Admin before approving, so
/// cap how much garbage one device can push.
pub const NAME_MAX_CHARS: usize = 64;

/// Longest join-request name (in bytes) a peer even looks at: a canonical name
/// is at most [`NAME_MAX_CHARS`] chars of at most 4 UTF-8 bytes each. Checked
/// before any per-char work, so a huge name costs nothing to reject.
pub const NAME_MAX_BYTES: usize = NAME_MAX_CHARS * 4;

/// Invisible characters that change how the text around them renders: Unicode
/// format characters (category Cf — bidi overrides/isolates, zero-width
/// joiners/spaces, the BOM, soft hyphen, tag characters, …) plus the line and
/// paragraph separators. `char::is_control` covers only Cc.
fn is_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// Trim, replace control and format characters (see [`is_format_char`]) with
/// `?`, and cap to [`NAME_MAX_CHARS`] chars. Idempotent: a cleaned name cleans
/// to itself, which is what [`is_canonical_name`] relies on.
pub fn clean_name(s: &str) -> String {
    let capped: String = s
        .trim()
        .chars()
        .map(|c| if c.is_control() || is_format_char(c) { '?' } else { c })
        .take(NAME_MAX_CHARS)
        .collect();
    capped.trim_end().to_string()
}

/// Is `name` exactly what [`clean_name`] would produce? A peer only accepts a
/// join request whose signed name is canonical: the safety code hashes the raw
/// name while Admins are shown the cleaned one, so a non-canonical name would let
/// a requester grind invisible variations of one displayed name for a chosen
/// safety code. Every requester cleans its name before signing (the CLI's
/// `--name`, the browser lib's `requestAccess(name)`), so honest requests always pass.
pub fn is_canonical_name(name: &str) -> bool {
    name.len() <= NAME_MAX_BYTES && clean_name(name) == name
}

/// A signed request to be added to a board — used for both request-to-join and
/// device-linking. Encodes to a compact string ([`encode`](Self::encode)) for a
/// QR code or a share channel.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct JoinRequest {
    /// Ed25519 signing pubkey — the requester's write identity.
    pub device_id: DeviceId,
    /// X25519 encryption pubkey — where an admin wraps the epoch key (read).
    pub enc_pub: EncPublic,
    /// Self-asserted display name / note, so an admin knows who's asking.
    pub name: String,
    /// Signature by `device_id` over `(device_id, enc_pub, name)`.
    pub sig: Vec<u8>,
}

/// The bytes a [`JoinRequest`] signs (everything but the signature).
fn request_msg(device_id: &DeviceId, enc_pub: &EncPublic, name: &str) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-join-v1", device_id, enc_pub, name)).expect("encode")
}

impl JoinRequest {
    /// Build a signed request from a device's `key` and a display `name`. The
    /// encryption pubkey is derived from the same seed as the signing key.
    pub fn create(key: &DeviceKey, name: impl Into<String>) -> Self {
        let name = name.into();
        let device_id = key.id();
        let enc_pub = ClientEncKey::from_seed(&key.seed()).public();
        let sig = key.sign(&request_msg(&device_id, &enc_pub, &name)).to_vec();
        JoinRequest { device_id, enc_pub, name, sig }
    }

    /// Whether the request is authentically signed by `device_id`.
    pub fn verify(&self) -> bool {
        verify(&self.device_id, &request_msg(&self.device_id, &self.enc_pub, &self.name), &self.sig)
    }

    /// A short human-comparable **safety code** (like Matrix SAS) — read it aloud
    /// or scan it to confirm, out-of-band, that this request is really the device
    /// in front of you before approving.
    pub fn safety_code(&self) -> String {
        let h = blake3::hash(&request_msg(&self.device_id, &self.enc_pub, &self.name));
        // 8 hex chars grouped for readability, e.g. "a1b2 c3d4".
        let hex: String = h.as_bytes()[..4].iter().map(|b| format!("{b:02x}")).collect();
        format!("{} {}", &hex[..4], &hex[4..])
    }

    /// Encode to a compact hex string for a QR code or a share channel.
    pub fn encode(&self) -> String {
        postcard::to_allocvec(self).map(|b| b.iter().map(|x| format!("{x:02x}")).collect()).unwrap_or_default()
    }

    /// Decode a request produced by [`encode`](Self::encode). `None` on garbage.
    pub fn decode(s: &str) -> Option<Self> {
        if !s.len().is_multiple_of(2) {
            return None;
        }
        let bytes: Vec<u8> =
            (0..s.len() / 2).map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect::<Option<_>>()?;
        postcard::from_bytes(&bytes).ok()
    }
}

/// Approve a verified [`JoinRequest`] as `admin`: produce a signed **grant**
/// (authorizes the requester as `role` — apply it to the trust log) and a
/// **wrapped epoch key** for the requester (so it can read). `None` if the
/// request isn't authentically signed. The caller must itself be an Admin for
/// the grant to take effect — that's enforced when peers apply it.
pub fn approve(
    admin: &DeviceKey,
    req: &JoinRequest,
    role: Role,
    epoch: &EpochKey,
    nonce: [u8; 16],
) -> Option<(TrustEntry, WrappedEpoch)> {
    if !req.verify() {
        return None;
    }
    let grant = admin.grant(req.device_id, role, nonce);
    let wrapped = wrap_epoch(epoch, &[req.enc_pub]).into_iter().next()?;
    Some((grant, wrapped))
}

/// Gaps between re-announces of a pending ask after it was last sent: 5 s, 15 s,
/// then every 60 s until it's granted or withdrawn.
pub const ASK_REANNOUNCE_MS: [u64; 3] = [5_000, 15_000, 60_000];
/// A nudge (an admin's trust / epoch state just arrived) re-sends at once, but
/// not within this long of the last send: a catch-up is many messages, one ask covers it.
pub const ASK_NUDGE_MIN_MS: u64 = 2_000;

/// When a requester re-sends its pending [`JoinRequest`]. Gossip is ephemeral:
/// an ask sent while no Admin is online (or reachable) is gone, and the requester
/// can't see who heard it, so it keeps asking on a backed-off clock
/// ([`ASK_REANNOUNCE_MS`]) and at once when an Admin shows up. The Admin side is
/// idempotent: one inbox entry per device, and the same signed name gives the
/// same safety code.
#[derive(Debug, Clone, Default)]
pub struct AskReannounce {
    /// When the ask last went out; `None` while there's no pending ask.
    last_sent: Option<u64>,
    /// Index into [`ASK_REANNOUNCE_MS`] for the next gap (saturating).
    step: usize,
}

impl AskReannounce {
    /// The ask was just sent (asked, re-asked with a new name, or restored after a
    /// reload): restart the backoff.
    pub fn on_sent(&mut self, now: u64) {
        self.last_sent = Some(now);
        self.step = 0;
    }

    /// No pending ask any more (granted or withdrawn).
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// `true` if the backed-off re-announce is due now; schedules the next one.
    pub fn due(&mut self, now: u64) -> bool {
        let Some(last) = self.last_sent else { return false };
        let gap = ASK_REANNOUNCE_MS[self.step.min(ASK_REANNOUNCE_MS.len() - 1)];
        if now < last.saturating_add(gap) {
            return false;
        }
        self.last_sent = Some(now);
        self.step = (self.step + 1).min(ASK_REANNOUNCE_MS.len() - 1);
        true
    }

    /// An Admin may have just come online (its trust / epoch state arrived):
    /// `true` to re-send now, unless the ask went out within [`ASK_NUDGE_MIN_MS`].
    /// Restarts the backoff, so the newcomer gets a few quick repeats.
    pub fn nudge(&mut self, now: u64) -> bool {
        let Some(last) = self.last_sent else { return false };
        if now < last.saturating_add(ASK_NUDGE_MIN_MS) {
            return false;
        }
        self.on_sent(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::identity::TrustLog;
    use crate::security::keywrap::{generate_epoch, open_epoch};

    #[test]
    fn ask_reannounce_backs_off_to_every_minute() {
        let mut s = AskReannounce::default();
        assert!(!s.due(1_000_000) && !s.nudge(1_000_000), "nothing pending, nothing sent");
        s.on_sent(0);
        assert!(!s.due(4_999));
        assert!(s.due(5_000), "first repeat after 5 s");
        assert!(!s.due(19_999));
        assert!(s.due(20_000), "then 15 s later");
        assert!(!s.due(79_999));
        assert!(s.due(80_000), "then 60 s later");
        assert!(!s.due(139_999));
        assert!(s.due(140_000), "and every 60 s from then on");
        s.clear();
        assert!(!s.due(10_000_000), "cleared: never again");
    }

    #[test]
    fn ask_reannounce_nudge_sends_at_once_but_coalesces_a_catch_up() {
        let mut s = AskReannounce::default();
        s.on_sent(0);
        assert!(!s.nudge(ASK_NUDGE_MIN_MS - 1), "just sent: the ask is still fresh");
        assert!(s.nudge(ASK_NUDGE_MIN_MS), "an admin's state arrived: ask now");
        assert!(!s.nudge(ASK_NUDGE_MIN_MS + 10), "the rest of the same catch-up adds nothing");
        for t in [20_000, 40_000, 100_000] {
            assert!(s.due(t));
        }
        assert!(s.nudge(103_000), "a later admin arrival");
        assert!(!s.due(103_000 + 4_999));
        assert!(s.due(103_000 + 5_000), "the nudge restarted the backoff");
    }

    #[test]
    fn the_same_ask_resigned_is_byte_identical() {
        // Re-announcing (or restoring after a reload) re-creates the request: the
        // admin must see the same safety code, not a second entry.
        let key = DeviceKey::from_seed(&[9u8; 32]);
        let (a, b) = (JoinRequest::create(&key, "Bob"), JoinRequest::create(&key, "Bob"));
        assert_eq!(a.encode(), b.encode());
        assert_eq!(a.safety_code(), b.safety_code());
    }

    #[test]
    fn clean_name_strips_controls_and_truncates() {
        assert_eq!(clean_name("  Bob\u{1b}[31m "), "Bob?[31m");
        assert_eq!(clean_name(&"x".repeat(100)).len(), 64);
        assert_eq!(clean_name(""), "");
    }

    #[test]
    fn clean_name_strips_bidi_and_zero_width() {
        assert_eq!(clean_name("Bob\u{202E}gnp.exe"), "Bob?gnp.exe");
        assert_eq!(clean_name("B\u{200B}o\u{200D}b\u{2066}x\u{2069}"), "B?o?b?x?");
        assert_eq!(clean_name("\u{FEFF}Bob\u{00AD}"), "?Bob?");
        assert_eq!(clean_name("Bob\u{2028}Eve"), "Bob?Eve");
        assert_eq!(clean_name("Zoë 🚀"), "Zoë 🚀");
    }

    #[test]
    fn clean_name_is_idempotent_even_when_truncating_at_a_space() {
        let cut_at_space = format!("{} b", "a".repeat(NAME_MAX_CHARS - 1));
        let once = clean_name(&cut_at_space);
        assert_eq!(once, "a".repeat(NAME_MAX_CHARS - 1));
        assert_eq!(clean_name(&once), once);
        for s in ["  Bob\u{1b}[31m ", "Bob\u{202E}x", &"é".repeat(100), " \u{2028} x \u{2029} "] {
            let c = clean_name(s);
            assert_eq!(clean_name(&c), c, "{s:?}");
            assert!(is_canonical_name(&c), "{s:?}");
        }
    }

    #[test]
    fn canonical_names_are_exactly_cleaned_and_bounded() {
        assert!(is_canonical_name(""));
        assert!(is_canonical_name("cli"));
        assert!(is_canonical_name("e2e joiner"));
        assert!(!is_canonical_name("Bob "), "trailing whitespace is hidden by the display");
        assert!(!is_canonical_name("Bob\u{3000}"), "so is trailing Unicode whitespace");
        assert!(!is_canonical_name("Bob\u{200B}"));
        assert!(!is_canonical_name("Bob\u{7}"));
        assert!(!is_canonical_name(&"x".repeat(NAME_MAX_CHARS + 1)));
        assert!(!is_canonical_name(&" ".repeat(10_000_000)), "byte cap rejects before cleaning");
        assert!(is_canonical_name(&"🚀".repeat(NAME_MAX_CHARS)), "64 four-byte chars fit the byte cap");
    }

    #[test]
    fn a_request_verifies_and_tampering_is_caught() {
        let key = DeviceKey::from_seed(&[1u8; 32]);
        let req = JoinRequest::create(&key, "Alice");
        assert!(req.verify());

        // Tamper with the name → signature no longer matches.
        let mut bad = req.clone();
        bad.name = "Mallory".into();
        assert!(!bad.verify());

        // Tamper with the enc pubkey (would redirect the read wrap) → caught.
        let mut bad = req.clone();
        bad.enc_pub[0] ^= 0x01;
        assert!(!bad.verify());
    }

    #[test]
    fn approve_produces_a_working_grant_and_read_wrap() {
        // End-to-end: founder approves a newcomer's request → the newcomer
        // becomes an authorized writer (grant) AND can read (unwraps the epoch).
        let founder = DeviceKey::from_seed(&[1u8; 32]);
        let newcomer = DeviceKey::from_seed(&[2u8; 32]);
        let epoch = generate_epoch();

        let req = JoinRequest::create(&newcomer, "Alice");
        let (grant, wrap) = approve(&founder, &req, Role::Member, &epoch, [5u8; 16]).expect("approved");

        // Write authority: applying the grant (under the founder's genesis)
        // authorizes the newcomer as a Member.
        let mut log = TrustLog::new();
        log.set_board(crate::security::identity::BoardBinding::legacy([0; 32]));
        log.apply(founder.genesis());
        assert!(log.apply(grant));
        assert_eq!(log.role(&newcomer.id()), Some(Role::Member));

        // Read access: the newcomer unwraps the epoch key with its enc key.
        let newcomer_enc = ClientEncKey::from_seed(&newcomer.seed());
        assert_eq!(open_epoch(&[wrap], &newcomer_enc), Some(epoch), "newcomer can read");
    }

    #[test]
    fn approve_rejects_an_unsigned_request() {
        let founder = DeviceKey::from_seed(&[1u8; 32]);
        let mut req = JoinRequest::create(&DeviceKey::from_seed(&[2u8; 32]), "Alice");
        req.sig[0] ^= 0x01; // break the signature
        assert!(approve(&founder, &req, Role::Member, &generate_epoch(), [0u8; 16]).is_none());
    }

    #[test]
    fn encode_decode_roundtrips_and_safety_code_is_stable() {
        let key = DeviceKey::from_seed(&[3u8; 32]);
        let req = JoinRequest::create(&key, "Bob's phone");
        let wire = req.encode();
        let back = JoinRequest::decode(&wire).expect("decodes");
        assert!(back.verify());
        assert_eq!(back.device_id, req.device_id);
        assert_eq!(req.safety_code(), back.safety_code(), "safety code is deterministic");
        assert!(JoinRequest::decode("zz").is_none(), "garbage rejected");

        // Different requests have different safety codes.
        let other = JoinRequest::create(&DeviceKey::from_seed(&[4u8; 32]), "Bob's phone");
        assert_ne!(req.safety_code(), other.safety_code());
    }
}
