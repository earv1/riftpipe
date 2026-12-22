//! Signed per-board telemetry manifest (`riftpipe-telemetry.json`) and pure
//! telemetry emission sampler (`docs/telemetry.md` §2.2, §3.1, §3.3).
//!
//! Pure Rust, sans-I/O, wasm-safe, explicit `now_ms`.

use std::fmt;

use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};

use crate::file_types::wal::{parse_wal_segment, valid_writer, ParsedWalSegment};
use crate::security::identity::{verify as verify_ed25519, DeviceId, DeviceKey, Role, TrustLog};
use crate::security::invite::InviteLink;
use crate::security::ticket::{self, TicketV2, TICKET_V2_PREFIX};
use crate::sync::telemetry::{SyncTelemetrySnapshot, TelemetryKind};

/// Synced board-tree filename carrying the Board Admin's signed telemetry opt-in manifest.
pub const TELEMETRY_MANIFEST_FILENAME: &str = "riftpipe-telemetry.json";

/// Current manifest schema version.
pub const TELEMETRY_MANIFEST_VERSION: u32 = 1;

/// Domain separation tag for Ed25519 signing of [`TelemetryManifest`].
pub const TELEMETRY_MANIFEST_DOMAIN_TAG: &[u8] = b"riftpipe-telemetry-manifest-v1";

/// Default periodic sampling interval (15 seconds).
pub const TELEMETRY_DEFAULT_INTERVAL_MS: u64 = 15_000;

/// Minimum allowed periodic sampling interval after peer clamping (10 seconds).
pub const TELEMETRY_MIN_INTERVAL_MS: u64 = 10_000;

/// Maximum allowed periodic sampling interval after peer clamping (300 seconds / 5 minutes).
pub const TELEMETRY_MAX_INTERVAL_MS: u64 = 300_000;

/// Heartbeat interval emitted even when a board is completely idle (60 seconds).
pub const TELEMETRY_HEARTBEAT_MS: u64 = 60_000;

/// Minimum spacing between event-triggered anomaly snapshots (5 seconds).
pub const TELEMETRY_ANOMALY_DEBOUNCE_MS: u64 = 5_000;

fn default_interval_ms() -> u64 {
    TELEMETRY_DEFAULT_INTERVAL_MS
}

/// Clamp a requested telemetry interval into `[10_000, 300_000]` ms.
pub fn clamp_telemetry_interval_ms(interval_ms: u64) -> u64 {
    interval_ms.clamp(TELEMETRY_MIN_INTERVAL_MS, TELEMETRY_MAX_INTERVAL_MS)
}

/// Format the 16-hex lowercase short device identifier used in telemetry WAL paths and frames.
pub fn device_id_short(device_id: &DeviceId) -> String {
    HEXLOWER.encode(&device_id[..8])
}

/// Canonical relative WAL path prefix for a `(board_fp, device_id)` producer stream:
/// `"metrics/<board-fp>/<16-hex-device-id>"`.
///
/// Accepts either a 16-hex short device id or a full 64-hex device id string (truncating to 16
/// lowercase hex chars).
pub fn telemetry_wal_prefix(board_fp: &str, device_id: &str) -> String {
    let fp = board_fp.to_ascii_lowercase();
    let dev: String = device_id
        .chars()
        .take(16)
        .collect::<String>()
        .to_ascii_lowercase();
    format!("metrics/{fp}/{dev}")
}

/// True iff `s` is exactly `len` lowercase ASCII hex characters (`0-9`, `a-f`).
fn is_lowercase_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// True iff `board_fp` is a valid 8-hex lowercase board topic fingerprint.
pub fn is_valid_board_fp(board_fp: &str) -> bool {
    is_lowercase_hex(board_fp, 8)
}

/// Parsed components of a validated telemetry WAL segment path:
/// `metrics/<board-fp>/<device-id>/<YYYY-MM-DD>[.<NNNN>].wal`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelemetryWalPath<'a> {
    /// Validated 8-char lowercase hex board topic fingerprint.
    pub board_fp: &'a str,
    /// Validated non-empty sanitized device identifier (e.g. 16-hex short device id).
    pub device_id: &'a str,
    /// Segment filename (`<YYYY-MM-DD>.wal` or `<YYYY-MM-DD>.<NNNN>.wal`).
    pub filename: &'a str,
    /// Parsed UTC date and optional numeric segment index.
    pub segment: ParsedWalSegment,
}

/// Strictly parse a clean relative telemetry WAL segment path of the form
/// `metrics/<board-fp>/<device-id>/<YYYY-MM-DD>[.<NNNN>].wal`.
///
/// Rejects path traversal (`..`, `.`), leading/trailing slashes, backslashes,
/// hidden segments (leading `.`), extra nested directories, non-8-hex-lowercase
/// `board_fp`, unsafe `device_id` characters, and non-`.wal` or invalid-date filenames.
pub fn parse_telemetry_wal_path(rel_path: &str) -> Option<TelemetryWalPath<'_>> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\\')
    {
        return None;
    }
    let mut parts = rel_path.split('/');
    let prefix = parts.next()?;
    let board_fp = parts.next()?;
    let device_id = parts.next()?;
    let filename = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if prefix != "metrics" {
        return None;
    }
    if !is_valid_board_fp(board_fp) {
        return None;
    }
    if device_id.is_empty() || device_id.starts_with('.') || !valid_writer(device_id) {
        return None;
    }
    let segment = parse_wal_segment(filename)?;
    Some(TelemetryWalPath {
        board_fp,
        device_id,
        filename,
        segment,
    })
}

/// One validated telemetry snapshot record extracted from a synced `.wal` frame,
/// ready for downstream ingestion (NDJSON, TimescaleDB/Postgres, etc.).
///
/// Keyed idempotently by `(board_fp, device_id, wal_path, writer, seq)` per
/// `docs/telemetry.md` §5.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TelemetryRecord {
    /// 8-hex lowercase board topic fingerprint from the WAL path.
    pub board_fp: String,
    /// Sanitized device identifier from the WAL path.
    pub device_id: String,
    /// Clean relative WAL segment path (`metrics/<board-fp>/<device-id>/<YYYY-MM-DD>[.<NNNN>].wal`).
    pub wal_path: String,
    /// Canonical WAL frame writer identifier (`Frame::writer`).
    pub writer: String,
    /// 0-indexed frame sequence number for `writer` in `wal_path` (`Frame::seq`).
    pub seq: u64,
    /// Lowercase hex BLAKE3 hash of the committed WAL segment prefix.
    pub prefix_hash: String,
    /// Parsed and validated telemetry snapshot (`v == TELEMETRY_SCHEMA_VERSION`).
    pub snapshot: SyncTelemetrySnapshot,
}


fn decode_hex_exact<const N: usize>(s: &str) -> Option<[u8; N]> {
    if !is_lowercase_hex(s, N * 2) {
        return None;
    }
    let bytes = HEXLOWER.decode(s.as_bytes()).ok()?;
    bytes.try_into().ok()
}

/// Parsed collector onboarding credential carried by [`TelemetryManifest::collector_invite`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CollectorInvite {
    /// Expiring `inv1.` invite link (paired with `InviteJoinMachine` / `InviteHostMachine`).
    Invite(InviteLink),
    /// Long-lived `t2.` board ticket (paired with `JoinRequest` on the `Restricted` topic).
    Ticket(TicketV2),
}

/// Parse a `collector_invite` string strictly as either an `inv1.` [`InviteLink`] or a `t2.`
/// [`TicketV2`]. Rejects legacy bare-hex tickets and malformed links.
pub fn parse_collector_invite(raw: &str) -> Result<CollectorInvite, TelemetryManifestError> {
    let trimmed = raw.trim();
    if let Some(link) = InviteLink::parse(trimmed) {
        return Ok(CollectorInvite::Invite(link));
    }
    let frag = trimmed.rsplit_once('#').map_or(trimmed, |(_, f)| f).trim();
    if frag.starts_with(TICKET_V2_PREFIX) {
        if let Ok(t2) = ticket::decode(frag) {
            return Ok(CollectorInvite::Ticket(t2));
        }
    }
    Err(TelemetryManifestError::InvalidCollectorInvite)
}

/// Errors produced when signing or verifying a [`TelemetryManifest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TelemetryManifestError {
    UnsupportedVersion(u32),
    InvalidBoardFp(String),
    BoardFpMismatch { expected: String, actual: String },
    InvalidSignerId,
    SignerNotAdmin,
    InvalidSignatureHex,
    BadSignature,
    InvalidCollectorInvite,
}

impl fmt::Display for TelemetryManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported telemetry manifest version {v} (expected {TELEMETRY_MANIFEST_VERSION})")
            }
            Self::InvalidBoardFp(fp) => {
                write!(f, "invalid board_fp {fp:?}: expected 8 lowercase hex chars")
            }
            Self::BoardFpMismatch { expected, actual } => {
                write!(f, "manifest board_fp {actual:?} does not match board {expected:?}")
            }
            Self::InvalidSignerId => {
                write!(f, "invalid signed_by: expected 64 lowercase hex chars")
            }
            Self::SignerNotAdmin => {
                write!(f, "manifest signer is not an active Admin in the board TrustLog")
            }
            Self::InvalidSignatureHex => {
                write!(f, "invalid sig: expected 128 lowercase hex chars")
            }
            Self::BadSignature => write!(f, "telemetry manifest Ed25519 signature verification failed"),
            Self::InvalidCollectorInvite => {
                write!(f, "invalid collector_invite: expected an inv1. InviteLink or t2. TicketV2")
            }
        }
    }
}

impl std::error::Error for TelemetryManifestError {}

/// Board Admin's signed telemetry opt-in manifest (`riftpipe-telemetry.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetryManifest {
    pub v: u32,
    pub board_fp: String,
    #[serde(default)]
    pub collector_invite: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collector_label: Option<String>,
    #[serde(default = "default_interval_ms")]
    pub interval_ms: u64,
    pub signed_by: String,
    pub updated_at_ms: u64,
    pub sig: String,
}

/// Canonical signing payload encoded with `postcard` and domain-separated by
/// [`TELEMETRY_MANIFEST_DOMAIN_TAG`].
#[derive(Serialize)]
struct ManifestSignPayload<'a> {
    tag: &'a [u8],
    v: u32,
    board_fp: &'a str,
    collector_invite: Option<&'a str>,
    collector_label: Option<&'a str>,
    interval_ms: u64,
    signed_by: &'a DeviceId,
    updated_at_ms: u64,
}

fn canonical_sign_bytes(
    v: u32,
    board_fp: &str,
    collector_invite: Option<&str>,
    collector_label: Option<&str>,
    interval_ms: u64,
    signed_by: &DeviceId,
    updated_at_ms: u64,
) -> Vec<u8> {
    let payload = ManifestSignPayload {
        tag: TELEMETRY_MANIFEST_DOMAIN_TAG,
        v,
        board_fp,
        collector_invite,
        collector_label,
        interval_ms,
        signed_by,
        updated_at_ms,
    };
    postcard::to_allocvec(&payload).expect("canonical telemetry manifest postcard encode")
}

impl TelemetryManifest {
    /// Sign a new `TelemetryManifest` with an Admin's [`DeviceKey`].
    ///
    /// Validates `board_fp` (8 lowercase hex chars) and `collector_invite` (if `Some`, must parse
    /// as an `inv1.` [`InviteLink`] or `t2.` [`TicketV2`]). Passing `collector_invite: None`
    /// creates a valid signed revocation/unconfigure manifest.
    pub fn sign(
        key: &DeviceKey,
        board_fp: impl Into<String>,
        collector_invite: Option<String>,
        collector_label: Option<String>,
        interval_ms: u64,
        updated_at_ms: u64,
    ) -> Result<Self, TelemetryManifestError> {
        let board_fp = board_fp.into();
        if !is_valid_board_fp(&board_fp) {
            return Err(TelemetryManifestError::InvalidBoardFp(board_fp));
        }
        if let Some(ref inv) = collector_invite {
            parse_collector_invite(inv)?;
        }
        let signer = key.id();
        let bytes = canonical_sign_bytes(
            TELEMETRY_MANIFEST_VERSION,
            &board_fp,
            collector_invite.as_deref(),
            collector_label.as_deref(),
            interval_ms,
            &signer,
            updated_at_ms,
        );
        let sig = key.sign(&bytes);
        Ok(Self {
            v: TELEMETRY_MANIFEST_VERSION,
            board_fp,
            collector_invite,
            collector_label,
            interval_ms,
            signed_by: HEXLOWER.encode(&signer),
            updated_at_ms,
            sig: HEXLOWER.encode(&sig),
        })
    }

    /// Verify schema version, `board_fp`, active `Role::Admin` membership in `trust`, Ed25519
    /// signature, and `collector_invite` syntax (when `Some`).
    pub fn verify(
        &self,
        expected_board_fp: &str,
        trust: &TrustLog,
    ) -> Result<(), TelemetryManifestError> {
        if self.v != TELEMETRY_MANIFEST_VERSION {
            return Err(TelemetryManifestError::UnsupportedVersion(self.v));
        }
        if !is_valid_board_fp(&self.board_fp) {
            return Err(TelemetryManifestError::InvalidBoardFp(self.board_fp.clone()));
        }
        if !is_valid_board_fp(expected_board_fp) || self.board_fp != expected_board_fp {
            return Err(TelemetryManifestError::BoardFpMismatch {
                expected: expected_board_fp.to_string(),
                actual: self.board_fp.clone(),
            });
        }
        let signer: DeviceId = decode_hex_exact(&self.signed_by)
            .ok_or(TelemetryManifestError::InvalidSignerId)?;
        if trust.role(&signer) != Some(Role::Admin) {
            return Err(TelemetryManifestError::SignerNotAdmin);
        }
        let sig: [u8; 64] = decode_hex_exact(&self.sig)
            .ok_or(TelemetryManifestError::InvalidSignatureHex)?;
        let bytes = canonical_sign_bytes(
            self.v,
            &self.board_fp,
            self.collector_invite.as_deref(),
            self.collector_label.as_deref(),
            self.interval_ms,
            &signer,
            self.updated_at_ms,
        );
        if !verify_ed25519(&signer, &bytes, &sig) {
            return Err(TelemetryManifestError::BadSignature);
        }
        if let Some(ref inv) = self.collector_invite {
            parse_collector_invite(inv)?;
        }
        Ok(())
    }

    /// Parse `collector_invite` when present.
    pub fn parsed_invite(&self) -> Result<Option<CollectorInvite>, TelemetryManifestError> {
        match self.collector_invite.as_deref() {
            Some(raw) => parse_collector_invite(raw).map(Some),
            None => Ok(None),
        }
    }

    /// The peer-clamped periodic sampling interval in milliseconds (`[10_000, 300_000]`).
    pub fn clamped_interval_ms(&self) -> u64 {
        clamp_telemetry_interval_ms(self.interval_ms)
    }
}

/// Pure, sans-I/O telemetry emission cadence controller (`docs/telemetry.md` §3.3).
///
/// - Clamps periodic interval to `[10_000, 300_000]` ms (default `15_000` ms).
/// - Skips completely idle periodic snapshots except for a `60_000` ms heartbeat.
/// - Emits immediate [`TelemetryKind::Anomaly`] snapshots (debounced to at most 1 per `5_000` ms)
///   on increments of `lagged_total`, `shed_total`, `assembler_evicted_total`,
///   `mismatch_resends_total`, `resync_req_sent_total`, or transitions of `sync.health` /
///   `sync.link_state`.
#[derive(Clone, Debug)]
pub struct TelemetrySampler {
    interval_ms: u64,
    heartbeat_ms: u64,
    anomaly_debounce_ms: u64,
    last_emitted: Option<SyncTelemetrySnapshot>,
    last_emit_ms: Option<u64>,
    last_anomaly_ms: Option<u64>,
}

impl Default for TelemetrySampler {
    fn default() -> Self {
        Self::new(TELEMETRY_DEFAULT_INTERVAL_MS)
    }
}

impl TelemetrySampler {
    /// Construct a sampler with `interval_ms` clamped to `[10_000, 300_000]`.
    pub fn new(interval_ms: u64) -> Self {
        Self {
            interval_ms: clamp_telemetry_interval_ms(interval_ms),
            heartbeat_ms: TELEMETRY_HEARTBEAT_MS,
            anomaly_debounce_ms: TELEMETRY_ANOMALY_DEBOUNCE_MS,
            last_emitted: None,
            last_emit_ms: None,
            last_anomaly_ms: None,
        }
    }

    /// Currently active clamped periodic interval in milliseconds.
    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    /// Update the periodic interval (clamped to `[10_000, 300_000]` ms).
    pub fn set_interval_ms(&mut self, interval_ms: u64) {
        self.interval_ms = clamp_telemetry_interval_ms(interval_ms);
    }

    /// Decide whether `snapshot` should be emitted at `now_ms`, returning the [`TelemetryKind`]
    /// to stamp on the emitted frame (`Some(Periodic)` or `Some(Anomaly)`), or `None` to skip.
    pub fn should_emit(
        &mut self,
        snapshot: &SyncTelemetrySnapshot,
        now_ms: u64,
    ) -> Option<TelemetryKind> {
        let Some(prev) = self.last_emitted.as_ref() else {
            self.last_emitted = Some(snapshot.clone());
            self.last_emit_ms = Some(now_ms);
            return Some(TelemetryKind::Periodic);
        };

        if is_anomaly_delta(prev, snapshot) {
            let debounced = self
                .last_anomaly_ms
                .is_some_and(|last| now_ms.saturating_sub(last) < self.anomaly_debounce_ms);
            if !debounced {
                self.last_emitted = Some(snapshot.clone());
                self.last_emit_ms = Some(now_ms);
                self.last_anomaly_ms = Some(now_ms);
                return Some(TelemetryKind::Anomaly);
            }
        }

        let elapsed = now_ms.saturating_sub(self.last_emit_ms.unwrap_or(0));
        if elapsed < self.interval_ms {
            return None;
        }

        let idle = is_idle_delta(prev, snapshot);
        if idle && elapsed < self.heartbeat_ms {
            return None;
        }

        self.last_emitted = Some(snapshot.clone());
        self.last_emit_ms = Some(now_ms);
        Some(TelemetryKind::Periodic)
    }

    /// Convenience wrapper over [`Self::should_emit`] that stamps `kind` and `ts_ms` on the
    /// snapshot when emitting.
    pub fn sample(
        &mut self,
        mut snapshot: SyncTelemetrySnapshot,
        now_ms: u64,
    ) -> Option<SyncTelemetrySnapshot> {
        let kind = self.should_emit(&snapshot, now_ms)?;
        snapshot.kind = kind;
        snapshot.ts_ms = now_ms;
        Some(snapshot)
    }
}

fn is_anomaly_delta(prev: &SyncTelemetrySnapshot, cur: &SyncTelemetrySnapshot) -> bool {
    cur.mesh.lagged_total > prev.mesh.lagged_total
        || cur.out_queue.shed_total > prev.out_queue.shed_total
        || cur.mesh.assembler_evicted_total > prev.mesh.assembler_evicted_total
        || cur.mesh.mismatch_resends_total > prev.mesh.mismatch_resends_total
        || cur.mesh.resync_req_sent_total > prev.mesh.resync_req_sent_total
        || cur.sync.health != prev.sync.health
        || cur.sync.link_state != prev.sync.link_state
}

fn is_idle_delta(prev: &SyncTelemetrySnapshot, cur: &SyncTelemetrySnapshot) -> bool {
    cur.sync == prev.sync
        && cur.mesh == prev.mesh
        && cur.net == prev.net
        && cur.out_queue.len == prev.out_queue.len
        && cur.out_queue.bytes == prev.out_queue.bytes
        && cur.out_queue.bulk_bytes == prev.out_queue.bulk_bytes
        && cur.out_queue.shed_total == prev.out_queue.shed_total
        && cur.out_queue.coalesced_total == prev.out_queue.coalesced_total
        && cur.confirm == prev.confirm
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::crypto::BoardSecret;
    use crate::security::invite::{board_id_of, INVITE_TTL_MS};
    use crate::security::ticket::encode_v2;
    use crate::sync::status::SyncHealthState;

    fn make_trust_with_admin() -> (DeviceKey, TrustLog) {
        let admin = DeviceKey::generate();
        let board = BoardSecret::generate_bound(admin.id());
        let mut trust = TrustLog::new();
        trust.set_board(crate::security::identity::BoardBinding::from_secret(&board));
        assert!(trust.apply(admin.bound_genesis(&board.topic(), None)));
        (admin, trust)
    }

    fn sample_inv1() -> String {
        let board = BoardSecret::generate_bound([1u8; 32]);
        let link = InviteLink::generate(board_id_of(&board.topic()), 1_766_000_000_000, INVITE_TTL_MS);
        link.encode()
    }

    fn sample_t2() -> String {
        let board = BoardSecret::generate_bound([2u8; 32]);
        encode_v2(&TicketV2 {
            board,
            host: vec![1, 2, 3, 4],
            exts: Vec::new(),
        })
        .expect("encode t2")
    }

    #[test]
    fn manifest_sign_and_verify_inv1_and_t2_and_none() {
        let (admin, trust) = make_trust_with_admin();
        let fp = "a1b2c3d4";

        let m_inv = TelemetryManifest::sign(
            &admin,
            fp,
            Some(sample_inv1()),
            Some("earv1-homeserver".into()),
            15_000,
            1_766_000_000_000,
        )
        .expect("sign inv1");
        assert_eq!(m_inv.verify(fp, &trust), Ok(()));
        assert!(matches!(m_inv.parsed_invite(), Ok(Some(CollectorInvite::Invite(_)))));

        // Postcard round-trip preserves exact signature verification.
        let bytes = postcard::to_allocvec(&m_inv).unwrap();
        let parsed: TelemetryManifest = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(parsed.verify(fp, &trust), Ok(()));

        let m_t2 = TelemetryManifest::sign(
            &admin,
            fp,
            Some(sample_t2()),
            None,
            30_000,
            1_766_000_001_000,
        )
        .expect("sign t2");
        assert_eq!(m_t2.verify(fp, &trust), Ok(()));
        assert!(matches!(m_t2.parsed_invite(), Ok(Some(CollectorInvite::Ticket(_)))));

        // Revocation / unconfigure manifest with collector_invite: None.
        let m_none = TelemetryManifest::sign(
            &admin,
            fp,
            None,
            None,
            15_000,
            1_766_000_002_000,
        )
        .expect("sign none");
        assert_eq!(m_none.verify(fp, &trust), Ok(()));
        assert_eq!(m_none.parsed_invite(), Ok(None));
    }

    #[test]
    fn manifest_rejects_bad_version_fp_signer_sig_revoked_and_invite() {
        let (admin, mut trust) = make_trust_with_admin();
        let member = DeviceKey::generate();
        assert!(trust.apply(admin.grant(member.id(), Role::Member, [1u8; 16])));
        let fp = "a1b2c3d4";

        // Member (non-Admin) cannot verify.
        let m_member = TelemetryManifest::sign(
            &member,
            fp,
            Some(sample_inv1()),
            None,
            15_000,
            1_766_000_000_000,
        )
        .unwrap();
        assert_eq!(m_member.verify(fp, &trust), Err(TelemetryManifestError::SignerNotAdmin));

        let valid = TelemetryManifest::sign(
            &admin,
            fp,
            Some(sample_inv1()),
            Some("lbl".into()),
            15_000,
            1_766_000_000_000,
        )
        .unwrap();

        // Wrong version.
        let mut bad_v = valid.clone();
        bad_v.v = 2;
        assert_eq!(bad_v.verify(fp, &trust), Err(TelemetryManifestError::UnsupportedVersion(2)));

        // Wrong board_fp.
        assert_eq!(
            valid.verify("deadbeef", &trust),
            Err(TelemetryManifestError::BoardFpMismatch {
                expected: "deadbeef".into(),
                actual: fp.into(),
            })
        );

        // Invalid board_fp syntax (uppercase / wrong length).
        assert!(matches!(
            TelemetryManifest::sign(&admin, "A1B2C3D4", None, None, 15_000, 1),
            Err(TelemetryManifestError::InvalidBoardFp(_))
        ));
        assert!(matches!(
            TelemetryManifest::sign(&admin, "a1b2", None, None, 15_000, 1),
            Err(TelemetryManifestError::InvalidBoardFp(_))
        ));

        // Tampered field invalidates signature.
        let mut tampered = valid.clone();
        tampered.interval_ms = 20_000;
        assert_eq!(tampered.verify(fp, &trust), Err(TelemetryManifestError::BadSignature));

        // Invalid collector_invite rejected at sign time.
        assert_eq!(
            TelemetryManifest::sign(&admin, fp, Some("not-an-invite".into()), None, 15_000, 1),
            Err(TelemetryManifestError::InvalidCollectorInvite)
        );
        // Legacy bare-hex ticket rejected.
        let legacy_hex = "aa".repeat(40);
        assert_eq!(
            TelemetryManifest::sign(&admin, fp, Some(legacy_hex), None, 15_000, 1),
            Err(TelemetryManifestError::InvalidCollectorInvite)
        );

        // Revoking a second Admin invalidates their previously valid manifest.
        let admin2 = DeviceKey::generate();
        assert!(trust.apply(admin.grant(admin2.id(), Role::Admin, [2u8; 16])));
        let m_admin2 = TelemetryManifest::sign(
            &admin2,
            fp,
            Some(sample_inv1()),
            None,
            15_000,
            1_766_000_000_000,
        )
        .unwrap();
        assert_eq!(m_admin2.verify(fp, &trust), Ok(()));
        assert!(trust.apply(admin.revoke(admin2.id(), [3u8; 16])));
        assert_eq!(m_admin2.verify(fp, &trust), Err(TelemetryManifestError::SignerNotAdmin));
    }

    #[test]
    fn wal_prefix_formats_lowercase_16_hex_device_id() {
        assert_eq!(
            telemetry_wal_prefix("A1B2C3D4", "9F8E7D6C5B4A3210abcdef1234567890"),
            "metrics/a1b2c3d4/9f8e7d6c5b4a3210"
        );
        assert_eq!(
            telemetry_wal_prefix("a1b2c3d4", "9f8e7d6c5b4a3210"),
            "metrics/a1b2c3d4/9f8e7d6c5b4a3210"
        );
    }

    #[test]
    fn sampler_clamps_interval_skips_idle_and_emits_heartbeat() {
        let mut low = TelemetrySampler::new(1_000);
        assert_eq!(low.interval_ms(), TELEMETRY_MIN_INTERVAL_MS);
        low.set_interval_ms(999_999);
        assert_eq!(low.interval_ms(), TELEMETRY_MAX_INTERVAL_MS);

        let mut sampler = TelemetrySampler::default();
        assert_eq!(sampler.interval_ms(), 15_000);

        let mut snap = SyncTelemetrySnapshot::default();
        snap.sync.health = SyncHealthState::Synced;
        snap.sync.link_state = "connected".into();

        // First snapshot emits immediately as Periodic.
        assert_eq!(sampler.should_emit(&snap, 1_000), Some(TelemetryKind::Periodic));

        // Before 15s: skipped.
        assert_eq!(sampler.should_emit(&snap, 10_000), None);
        // At 15s, 30s, 45s with no changes (idle): skipped.
        assert_eq!(sampler.should_emit(&snap, 16_000), None);
        assert_eq!(sampler.should_emit(&snap, 31_000), None);
        assert_eq!(sampler.should_emit(&snap, 46_000), None);
        // At 60s heartbeat: emits Periodic even while idle.
        assert_eq!(sampler.should_emit(&snap, 61_000), Some(TelemetryKind::Periodic));

        // Non-anomaly counter delta (bytes sent) emits at next 15s periodic tick.
        snap.net.bytes_sent_total = 1024;
        assert_eq!(sampler.should_emit(&snap, 70_000), None);
        assert_eq!(sampler.should_emit(&snap, 76_000), Some(TelemetryKind::Periodic));
    }

    #[test]
    fn sampler_emits_and_debounces_anomalies() {
        let mut sampler = TelemetrySampler::default();
        let mut snap = SyncTelemetrySnapshot::default();
        snap.sync.health = SyncHealthState::Synced;
        snap.sync.link_state = "connected".into();

        assert_eq!(sampler.should_emit(&snap, 10_000), Some(TelemetryKind::Periodic));

        // Counter increment triggers immediate Anomaly.
        snap.mesh.lagged_total = 1;
        assert_eq!(sampler.should_emit(&snap, 11_000), Some(TelemetryKind::Anomaly));

        // Second anomaly within 5_000 ms debounce window is suppressed.
        snap.out_queue.shed_total = 1;
        assert_eq!(sampler.should_emit(&snap, 14_000), None);

        // Once 5_000 ms have elapsed since last anomaly, next anomaly emits.
        assert_eq!(sampler.should_emit(&snap, 16_000), Some(TelemetryKind::Anomaly));

        // Health transition triggers Anomaly after debounce.
        snap.sync.health = SyncHealthState::Offline;
        assert_eq!(sampler.should_emit(&snap, 21_000), Some(TelemetryKind::Anomaly));

        // Link state transition triggers Anomaly after debounce.
        snap.sync.link_state = "reconnecting".into();
        assert_eq!(sampler.should_emit(&snap, 26_000), Some(TelemetryKind::Anomaly));

        // Remaining anomaly counters (assembler_evicted, mismatch_resends, resync_req_sent).
        snap.mesh.assembler_evicted_total = 1;
        assert_eq!(sampler.should_emit(&snap, 31_000), Some(TelemetryKind::Anomaly));
        snap.mesh.mismatch_resends_total = 1;
        assert_eq!(sampler.should_emit(&snap, 36_000), Some(TelemetryKind::Anomaly));
        snap.mesh.resync_req_sent_total = 1;
        assert_eq!(sampler.should_emit(&snap, 41_000), Some(TelemetryKind::Anomaly));
    }

    #[test]
    fn parse_telemetry_wal_path_accepts_valid_and_rejects_traversal_and_malformed() {
        let p = parse_telemetry_wal_path("metrics/a1b2c3d4/9f8e7d6c5b4a3210/2026-12-20.0000.wal")
            .expect("valid segmented path");
        assert_eq!(p.board_fp, "a1b2c3d4");
        assert_eq!(p.device_id, "9f8e7d6c5b4a3210");
        assert_eq!(p.filename, "2026-12-20.0000.wal");
        assert_eq!(p.segment.date_utc, "2026-12-20");
        assert_eq!(p.segment.segment_index, Some(0));

        let legacy = parse_telemetry_wal_path("metrics/00ff11ee/laptop-a_1/2026-12-19.wal")
            .expect("valid legacy daily path");
        assert_eq!(legacy.board_fp, "00ff11ee");
        assert_eq!(legacy.device_id, "laptop-a_1");
        assert_eq!(legacy.segment.segment_index, None);

        // Reject invalid prefixes, board_fp, device_id, traversal, hidden files, bad dates.
        for bad in [
            "",
            "/metrics/a1b2c3d4/dev1/2026-12-20.0000.wal",
            "metrics/a1b2c3d4/dev1/2026-12-20.0000.wal/",
            "logs/a1b2c3d4/dev1/2026-12-20.0000.wal",
            "metrics/A1B2C3D4/dev1/2026-12-20.0000.wal",
            "metrics/a1b2c3d/dev1/2026-12-20.0000.wal",
            "metrics/a1b2c3d45/dev1/2026-12-20.0000.wal",
            "metrics/zzzzzzzz/dev1/2026-12-20.0000.wal",
            "metrics/a1b2c3d4//2026-12-20.0000.wal",
            "metrics/a1b2c3d4/../2026-12-20.0000.wal",
            "metrics/a1b2c3d4/./2026-12-20.0000.wal",
            "metrics/a1b2c3d4/.hidden/2026-12-20.0000.wal",
            "metrics/a1b2c3d4/dev 1/2026-12-20.0000.wal",
            "metrics/a1b2c3d4/dev1/sub/2026-12-20.0000.wal",
            "metrics/a1b2c3d4/dev1/../2026-12-20.0000.wal",
            "metrics\\a1b2c3d4\\dev1\\2026-12-20.0000.wal",
            "metrics/a1b2c3d4/dev1/.2026-12-20.0000.wal",
            "metrics/a1b2c3d4/dev1/2026-12-20.json",
            "metrics/a1b2c3d4/dev1/2026-02-30.0000.wal",
        ] {
            assert_eq!(parse_telemetry_wal_path(bad), None, "expected None for {bad:?}");
        }
    }

    #[test]
    fn telemetry_record_serde_roundtrip() {
        let snap = SyncTelemetrySnapshot {
            board_fp: "a1b2c3d4".into(),
            device_id: "9f8e7d6c5b4a3210".into(),
            ts_ms: 1_766_000_015_000,
            wal: Some(crate::sync::telemetry::WalTelemetryStats::default()),
            ..Default::default()
        };
        let rec = TelemetryRecord {
            board_fp: "a1b2c3d4".into(),
            device_id: "9f8e7d6c5b4a3210".into(),
            wal_path: "metrics/a1b2c3d4/9f8e7d6c5b4a3210/2026-12-20.0000.wal".into(),
            writer: "9f8e7d6c5b4a3210".into(),
            seq: 42,
            prefix_hash: "ab".repeat(32),
            snapshot: snap,
        };
        let bytes = postcard::to_allocvec(&rec).expect("encode");
        let decoded: TelemetryRecord = postcard::from_bytes(&bytes).expect("decode");
        assert_eq!(decoded, rec);
    }
}
