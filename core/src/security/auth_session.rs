//! Unified sans-I/O board authorization session (`AuthSession`).
//!
//! Owns the per-board security state machine shared by the native runtime (`src/sync/tree/`)
//! and the browser runtime (`web/src/network/gossip/`): `TrustLog`, deduped applied
//! `TrustEntry` list, `EpochBook`, `DeviceKey`, `BoardBinding`, `ClaimDelegation`,
//! join-request inbox (with `REQUEST_INBOX_CAP` anti-grinding cap + `InboxOverflow`),
//! `AskReannounce`, `AuthResend`, `AccessResend`, write/content gating, and authoritative
//! trust-ledger draft evaluation (`ordered_auth` / `evaluate_trust_action`).
//!
//! Pure, deterministic, and wasm-safe: callers pass explicit `now_ms: u64` and nonces, and
//! execute the returned [`AuthEffects`] (network sends, `Syncer` apply/read-only, durable
//! persistence, UI/event notifications, and full-state release).

use std::collections::HashSet;

use crate::security::auth_store::{trust_id, AuthState};
use crate::security::epoch::{
    board_mode, AccessMode, AccessResend, Admit, AuthResend, EpochAnnounce, EpochBook, Ingested,
    OpenError, Writer,
};
use crate::security::identity::{
    is_valid_drop_prefix, passkey_link_challenge, path_matches_drop_prefix, BoardBinding,
    ClaimDelegation, DeviceId, DeviceKey, Role, ServerSpec, TrustEntry, TrustLog,
};
use crate::security::keywrap::EncPublic;
use crate::security::onboard::{clean_name, is_canonical_name, AskReannounce, JoinRequest};
use crate::security::passkey::{PasskeyAssertion, PasskeyCredential};
use crate::sync::outqueue::Scope;
use crate::sync::{sign_inbox_overflow, verify_inbox_overflow, MeshMsg, SyncMsg};

/// Most verified join requests a peer keeps waiting (one per device); later ones
/// are ignored and trigger `inbox_overflow`, so a link-holder can't grow the inbox
/// unbounded or re-grind safety codes to match dropped requests.
pub const REQUEST_INBOX_CAP: usize = 64;

/// Maximum unapplied trust entries retained in a peer's deferred buffer awaiting
/// their signer or genesis (FIFO eviction when exceeded).
pub const DEFERRED_TRUST_CAP: usize = 256;

/// A verified join request waiting in the inbox, with its safety code computed once
/// on arrival and the timestamp (`now_ms`) when it was first received.
#[derive(Clone, Debug)]
pub struct PendingRequest {
    pub request: JoinRequest,
    pub safety: String,
    pub received_ms: u64,
}

/// When an identified peer wraps outgoing `SyncMsg` in `MeshMsg::SignedSync`
/// rather than plain `MeshMsg::Sync`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignPolicy {
    /// Sign every outgoing write whenever a `DeviceKey` is present (native CLI/server).
    AlwaysWhenIdentified,
    /// Sign only when the current `AccessMode` requires signed writes (browser).
    WhenModeRequires,
}

/// Explicit runtime policy knobs capturing the intentional differences between the
/// native CLI/server runtime and the browser gossip runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuthConfig {
    /// When to wrap outgoing `SyncMsg` in `MeshMsg::SignedSync`.
    pub sign_policy: SignPolicy,
    /// Clear `my_request` once this device becomes authorized and nudge pending
    /// asks when trust/epoch traffic arrives (browser onboarding ask lifecycle).
    pub manage_ask_lifecycle: bool,
    /// Require this device to already be authorized before emitting `read_request()`
    /// (browser separates unauthorized `pending_ask()` from authorized `read_request()`;
    /// native uses `my_request` for both).
    pub read_request_requires_auth: bool,
    /// Ignore `MeshMsg::Sealed` unless `locked()` is true (browser keeps an `EpochBook`
    /// even on unlocked boards and avoids parking sealed traffic before claim).
    pub sealed_requires_locked: bool,
    /// Refuse revoking this peer's own device id (browser UI guard; native allows an
    /// Admin to revoke any non-founder device).
    pub refuse_self_revoke: bool,
}

impl AuthConfig {
    pub const fn native() -> Self {
        Self {
            sign_policy: SignPolicy::AlwaysWhenIdentified,
            manage_ask_lifecycle: false,
            read_request_requires_auth: false,
            sealed_requires_locked: false,
            refuse_self_revoke: false,
        }
    }

    pub const fn browser() -> Self {
        Self {
            sign_policy: SignPolicy::WhenModeRequires,
            manage_ask_lifecycle: true,
            read_request_requires_auth: true,
            sealed_requires_locked: true,
            refuse_self_revoke: true,
        }
    }
}

/// Local or remote trust-log action evaluated against an authoritative trust ledger.
#[derive(Clone, Debug)]
pub enum TrustAction {
    Refresh,
    Receive(TrustEntry),
    Claim {
        delegation: Option<ClaimDelegation>,
    },
    Grant(DeviceId),
    GrantDrop { device: DeviceId, prefix: String },
    Revoke(DeviceId),
    SetAccess(AccessMode),
    ClaimWithPasskey(PasskeyCredential),
    LinkByPasskey {
        cred_id: Vec<u8>,
        nonce: [u8; 16],
        assertion: PasskeyAssertion,
    },
    AddServer(ServerSpec),
    ClearServer,
}

/// Informational/diagnostic events emitted by `AuthSession` for platform shells to log
/// (CLI stderr breadcrumbs, browser console logs) without performing I/O in `core/`.
#[derive(Clone, Debug)]
pub enum AuthNotice {
    ModeChanged(AccessMode),
    SelfAuthorized(Role),
    AccessRepairSent { author: DeviceId },
    AuthResendSent { requester: DeviceId },
    EpochUnheld { seq: u64 },
    EpochHeld { seq: u64 },
    GainedFirstKey { seq: u64 },
    EpochRotated { seq: u64, wraps: usize, for_restricted: bool },
    EpochWrapped { added: usize },
    RequestReceived(PendingRequest),
    RequestBadName { device: DeviceId },
    RequestInboxFull,
    SealedWithoutIdentity,
    SealedNoKey { seq: u64 },
}

/// Outcome of [`AuthSession::sign_local`]: either a wire-ready message or the exact
/// reason the local edit is being held/dropped (so CLI shells can emit one-time warnings).
pub enum SignLocalOutcome {
    Send(MeshMsg),
    ViewOnly,
    NoKey,
    StaleEpoch(u64),
    Unavailable,
}

/// Side effects produced by a pure [`AuthSession`] state transition.
#[derive(Default)]
pub struct AuthEffects {
    /// Outbound mesh messages to broadcast with their gossip scope.
    pub send: Vec<(Scope, MeshMsg)>,
    /// Content messages admitted for `Syncer` apply + persist, with verified author if signed.
    pub admitted_sync: Vec<(SyncMsg, Option<DeviceId>)>,
    /// Prefix-scoped create/append-only messages from a `Role::Drop` peer (`Syncer::receive_drop`).
    pub drop_sync: Vec<(SyncMsg, DeviceId)>,
    /// Read-only messages from an unauthorized link viewer or `Role::Viewer` (answer via `receive_untrusted_read`,
    /// never apply), with verified author if signed.
    pub read_only_sync: Vec<(SyncMsg, Option<DeviceId>)>,
    /// Durable auth state (`trust_entries` or `epoch_announces`) changed and should be saved.
    pub persist_auth: bool,
    /// Accepted epoch announces changed and should be persisted (used by platforms like the
    /// browser that persist epochs separately from the authoritative trust ledger).
    pub persist_epochs: bool,
    /// User-visible auth state changed (membership, access mode, epoch readability, pending
    /// requests, inbox overflow, delegation, or own request). Drives `riftpipe:auth` events.
    pub auth_changed: bool,
    /// A write hold lifted, a new epoch key was acquired, the access dial moved while writable,
    /// or an Admin wrapped a newcomer in — caller should broadcast its full state.
    pub writes_unheld: bool,
    /// `true` when the board has a founder and the platform's durable claimed-board marker
    /// has not been consumed yet via [`AuthSession::take_claim_to_mark`].
    pub claimed_marked: bool,
    /// `my_request` was cleared (this device became authorized) — forget persisted ask.
    pub cleared_ask: bool,
    /// `delegation` was cleared (board now has a founder) — forget persisted delegation.
    pub cleared_delegation: bool,
    /// Platform logging breadcrumbs.
    pub notices: Vec<AuthNotice>,
}

impl AuthEffects {
    pub fn merge(&mut self, other: AuthEffects) {
        self.send.extend(other.send);
        self.admitted_sync.extend(other.admitted_sync);
        self.drop_sync.extend(other.drop_sync);
        self.read_only_sync.extend(other.read_only_sync);
        self.persist_auth |= other.persist_auth;
        self.persist_epochs |= other.persist_epochs;
        self.auth_changed |= other.auth_changed;
        self.writes_unheld |= other.writes_unheld;
        self.claimed_marked |= other.claimed_marked;
        self.cleared_ask |= other.cleared_ask;
        self.cleared_delegation |= other.cleared_delegation;
        self.notices.extend(other.notices);
    }

    pub fn push_swarm(&mut self, msg: MeshMsg) {
        self.send.push((Scope::Swarm, msg));
    }
}

/// Snapshot of user-visible auth state used to compute [`AuthEffects::auth_changed`]
/// deterministically across any state transition.
#[derive(Clone, PartialEq, Eq)]
struct AuthViewKey {
    trust_entries_len: usize,
    mode: AccessMode,
    locked: bool,
    claimed_hint: bool,
    held_epoch: Option<u64>,
    holds_latest: bool,
    can_seal: bool,
    requests_hash: [u8; 32],
    inbox_overflow: bool,
    has_delegation: bool,
    my_request: Option<(String, String)>,
}

/// Unified sans-I/O board authorization session.
pub struct AuthSession {
    config: AuthConfig,
    identity: Option<DeviceKey>,
    binding: Option<BoardBinding>,
    delegation: Option<ClaimDelegation>,
    trust: TrustLog,
    trust_entries: Vec<TrustEntry>,
    trust_seen: HashSet<[u8; 32]>,
    epochs: Option<EpochBook>,
    requests: Vec<PendingRequest>,
    my_request: Option<JoinRequest>,
    ask_schedule: AskReannounce,
    claimed_hint: bool,
    claim_marked: bool,
    server_auth_caught_up: bool,
    inbox_overflow: bool,
    last_mode: AccessMode,
    auth_resend: AuthResend,
    access_resend: AccessResend,
}

impl AuthSession {
    /// Start an open session with no device identity or board binding yet (native default).
    pub fn new(config: AuthConfig) -> Self {
        Self {
            config,
            identity: None,
            binding: None,
            delegation: None,
            trust: TrustLog::new(),
            trust_entries: Vec::new(),
            trust_seen: HashSet::new(),
            epochs: None,
            requests: Vec::new(),
            my_request: None,
            ask_schedule: AskReannounce::default(),
            claimed_hint: false,
            claim_marked: false,
            server_auth_caught_up: true,
            inbox_overflow: false,
            last_mode: AccessMode::LinkEditor,
            auth_resend: AuthResend::new(),
            access_resend: AccessResend::new(),
        }
    }

    /// Start an identified, board-bound session (browser default).
    pub fn with_identity(identity: DeviceKey, binding: BoardBinding, config: AuthConfig) -> Self {
        let mut trust = TrustLog::new();
        trust.set_board(binding);
        let epochs = EpochBook::new(&identity);
        Self {
            config,
            identity: Some(identity),
            binding: Some(binding),
            delegation: None,
            trust,
            trust_entries: Vec::new(),
            trust_seen: HashSet::new(),
            epochs: Some(epochs),
            requests: Vec::new(),
            my_request: None,
            ask_schedule: AskReannounce::default(),
            claimed_hint: false,
            claim_marked: false,
            server_auth_caught_up: true,
            inbox_overflow: false,
            last_mode: AccessMode::LinkEditor,
            auth_resend: AuthResend::new(),
            access_resend: AccessResend::new(),
        }
    }

    fn view_key(&self) -> AuthViewKey {
        let mut req_hasher = blake3::Hasher::new();
        for r in &self.requests {
            req_hasher.update(&r.request.device_id);
            req_hasher.update(&(r.request.name.len() as u32).to_le_bytes());
            req_hasher.update(r.request.name.as_bytes());
            req_hasher.update(r.safety.as_bytes());
        }
        AuthViewKey {
            trust_entries_len: self.trust_entries.len(),
            mode: self.mode(),
            locked: self.locked(),
            claimed_hint: self.claimed_hint,
            held_epoch: self.epoch_held(),
            holds_latest: self.holds_latest_epoch(),
            can_seal: self.epochs.as_ref().is_some_and(|b| b.can_seal(&self.trust)),
            requests_hash: *req_hasher.finalize().as_bytes(),
            inbox_overflow: self.inbox_overflow,
            has_delegation: self.delegation.is_some(),
            my_request: self.my_request.as_ref().map(|r| (r.name.clone(), r.safety_code())),
        }
    }

    fn finish_effects(&self, before: &AuthViewKey, mut effects: AuthEffects) -> AuthEffects {
        if self.view_key() != *before {
            effects.auth_changed = true;
        }
        if self.needs_claim_mark() {
            effects.claimed_marked = true;
        }
        effects
    }

    // --- configuration & setup ---

    /// Configure this peer's signing identity and optional default join-request name.
    pub fn set_identity(
        &mut self,
        key: DeviceKey,
        restricted: bool,
        default_request_name: Option<&str>,
    ) {
        self.claimed_hint = restricted;
        self.epochs = Some(EpochBook::new(&key));
        self.my_request =
            default_request_name.map(|name| JoinRequest::create(&key, clean_name(name)));
        self.identity = Some(key);
    }

    /// Bind this session to `binding` (topic + optional creator) so `BoundGenesis`
    /// and passkey links verify against it. Drains any newly applied buffered entries.
    pub fn set_board(&mut self, binding: BoardBinding) -> AuthEffects {
        let before = self.view_key();
        let before_entries = self.trust_entries.len();
        self.binding = Some(binding);
        self.trust.set_board(binding);
        for e in self.trust.take_newly_applied() {
            self.store_trust(e);
        }
        let mut effects = AuthEffects::default();
        if self.trust_entries.len() > before_entries {
            effects.persist_auth = true;
        }
        self.finish_effects(&before, effects)
    }

    /// Allow `localhost` / dev relying-party URLs in passkey verification (tests/dev).
    pub fn set_allow_dev_urls(&mut self, allow: bool) {
        self.trust.set_allow_dev_urls(allow);
    }

    /// Hint whether this board is claimed before its `TrustLog` arrives.
    pub fn set_claimed_hint(&mut self, claimed: bool) -> AuthEffects {
        let before = self.view_key();
        self.claimed_hint = claimed;
        self.finish_effects(&before, AuthEffects::default())
    }

    /// Mark that durable storage already holds the claimed-board marker for this board
    /// (sets `claimed_hint = true` and `claim_marked = true`).
    pub fn mark_claimed_hint(&mut self) -> AuthEffects {
        let before = self.view_key();
        self.claimed_hint = true;
        self.claim_marked = true;
        self.finish_effects(&before, AuthEffects::default())
    }

    /// Whether the board now has a founder and the claimed marker hasn't been consumed yet.
    pub fn needs_claim_mark(&self) -> bool {
        self.trust.founder().is_some() && !self.claim_marked
    }

    /// Returns `true` once, when the board first has a founder and the claimed marker
    /// has not been written yet.
    pub fn take_claim_to_mark(&mut self) -> bool {
        let due = self.needs_claim_mark();
        self.claim_marked |= due;
        due
    }

    /// Server-mode pre-seed catch-up flag. While `false`, a claimed board refuses fallback
    /// to `LinkEditor` (clamps to `Restricted`) and callers suppress outgoing `AuthComplete`.
    pub fn set_auth_caught_up(&mut self, caught_up: bool) -> AuthEffects {
        let before = self.view_key();
        self.server_auth_caught_up = caught_up;
        self.finish_effects(&before, AuthEffects::default())
    }

    pub fn is_auth_caught_up(&self) -> bool {
        self.server_auth_caught_up
    }

    pub fn set_delegation(&mut self, delegation: Option<ClaimDelegation>) {
        self.delegation = delegation;
    }

    /// Accept a gossiped `ClaimDelegation` targeting this device on an unclaimed v2 board.
    pub fn ingest_gossip_delegation(&mut self, d: ClaimDelegation) -> AuthEffects {
        let before = self.view_key();
        let accepted = (|| {
            let binding = self.binding?;
            let creator = binding.creator?;
            let me = self.device_id()?;
            if !self.locked()
                && d.delegate == me
                && self.delegation.is_none()
                && d.verify(&binding.topic, &creator)
            {
                self.delegation = Some(d);
                Some(())
            } else {
                None
            }
        })()
        .is_some();
        let mut effects = AuthEffects::default();
        if accepted {
            effects.auth_changed = true;
        }
        self.finish_effects(&before, effects)
    }

    pub fn set_inbox_overflow(&mut self, overflow: bool) {
        self.inbox_overflow = overflow;
    }

    pub fn set_last_mode(&mut self, mode: AccessMode) {
        self.last_mode = mode;
    }

    /// Re-sign our join request with display name `name` (cleaned to canonical form).
    pub fn set_request_name(&mut self, name: &str) {
        if let Some(key) = &self.identity {
            self.my_request = Some(JoinRequest::create(key, clean_name(name)));
        }
    }

    // --- read-only accessors ---

    pub fn config(&self) -> AuthConfig {
        self.config
    }

    pub fn identity(&self) -> Option<&DeviceKey> {
        self.identity.as_ref()
    }

    pub fn device_id(&self) -> Option<DeviceId> {
        self.identity.as_ref().map(DeviceKey::id)
    }

    pub fn binding(&self) -> Option<BoardBinding> {
        self.binding
    }

    pub fn topic(&self) -> Option<[u8; 32]> {
        self.binding.map(|b| b.topic)
    }

    pub fn delegation(&self) -> Option<&ClaimDelegation> {
        self.delegation.as_ref()
    }

    pub fn trust(&self) -> &TrustLog {
        &self.trust
    }
    pub fn allow_dev_urls(&self) -> bool {
        self.trust.allow_dev_urls()
    }
    pub fn learn_enc_pub(&mut self, device: DeviceId, pubkey: EncPublic) {
        if let Some(ep) = &mut self.epochs {
            ep.learn_enc_pub(device, pubkey);
        }
    }

    pub fn trust_entries(&self) -> &[TrustEntry] {
        &self.trust_entries
    }

    pub fn has_trust_entry(&self, entry: &TrustEntry) -> bool {
        self.trust_seen.contains(&trust_id(entry))
    }

    pub fn epochs(&self) -> Option<&EpochBook> {
        self.epochs.as_ref()
    }

    pub fn epochs_mut(&mut self) -> Option<&mut EpochBook> {
        self.epochs.as_mut()
    }

    pub fn epoch_announces(&self) -> &[EpochAnnounce] {
        self.epochs.as_ref().map_or(&[], EpochBook::announces)
    }

    pub fn epoch_known(&self) -> Option<u64> {
        self.epochs.as_ref()?.latest_known_seq()
    }

    pub fn epoch_held(&self) -> Option<u64> {
        self.epochs.as_ref()?.latest_held_seq()
    }

    pub fn holds_latest_epoch(&self) -> bool {
        self.epochs.as_ref().is_some_and(EpochBook::holds_latest)
    }

    pub fn pending_requests(&self) -> &[PendingRequest] {
        &self.requests
    }

    pub fn my_request(&self) -> Option<&JoinRequest> {
        self.my_request.as_ref()
    }

    pub fn ask_schedule(&self) -> &AskReannounce {
        &self.ask_schedule
    }

    pub fn ask_schedule_mut(&mut self) -> &mut AskReannounce {
        &mut self.ask_schedule
    }

    pub fn claimed_hint(&self) -> bool {
        self.claimed_hint
    }

    pub fn inbox_overflow(&self) -> bool {
        self.inbox_overflow
    }

    pub fn locked(&self) -> bool {
        self.trust.founder().is_some() || self.claimed_hint
    }

    pub fn founder(&self) -> Option<DeviceId> {
        self.trust.founder()
    }

    pub fn access_setting(&self) -> Option<AccessMode> {
        self.trust.access()
    }

    /// How this peer gates reads and writes: the board's access mode, clamped to
    /// `Restricted` while a server pod has not yet caught up on a claimed board.
    pub fn mode(&self) -> AccessMode {
        let mode = board_mode(&self.trust, self.claimed_hint);
        if !self.server_auth_caught_up
            && (self.claimed_hint || self.trust.founder().is_some())
            && mode == AccessMode::LinkEditor
        {
            return AccessMode::Restricted;
        }
        mode
    }

    pub fn me_authorized(&self) -> bool {
        self.device_id().is_some_and(|id| self.trust.is_authorized(&id))
    }

    pub fn is_author(&self) -> bool {
        let Some(me) = self.device_id() else { return false };
        self.trust.founder() == Some(me)
    }

    pub fn is_admin(&self) -> bool {
        let Some(me) = self.device_id() else { return false };
        self.trust.role(&me) == Some(Role::Admin)
    }

    pub fn my_role(&self) -> Option<Role> {
        self.device_id().and_then(|id| self.trust.role(&id))
    }

    pub fn my_drop_prefix(&self) -> Option<&str> {
        self.device_id().and_then(|id| self.trust.drop_prefix(&id))
    }

    pub fn is_viewer(&self) -> bool {
        self.my_role() == Some(Role::Viewer)
    }

    pub fn is_drop(&self) -> bool {
        self.my_role() == Some(Role::Drop)
    }

    /// Whether this device may claim an unclaimed board (v2 boards require the
    /// creator or a verified `ClaimDelegation`).
    pub fn can_claim(&self) -> bool {
        if self.locked() {
            return false;
        }
        let Some(me) = self.device_id() else { return false };
        match self.binding.and_then(|b| b.creator) {
            None => true,
            Some(c) => me == c || self.delegation.is_some(),
        }
    }

    pub fn can_read(&self) -> bool {
        if self.is_drop() {
            return false;
        }
        !self.mode().seals_content() || self.holds_latest_epoch()
    }

    pub fn view_only(&self) -> bool {
        let mode = self.mode();
        if mode == AccessMode::LinkEditor {
            return false;
        }
        self.is_viewer() || (mode == AccessMode::LinkViewer && !self.me_authorized())
    }

    pub fn can_write(&self) -> bool {
        let mode = self.mode();
        mode == AccessMode::LinkEditor
            || matches!(self.my_role(), Some(Role::Admin | Role::Member | Role::Drop))
    }

    pub fn can_full_write(&self) -> bool {
        self.mode() == AccessMode::LinkEditor
            || matches!(self.my_role(), Some(Role::Admin | Role::Member))
    }

    /// Are our writes held back right now (restricted without a sealable epoch key,
    /// or view-only on a LinkViewer board or as a Viewer)?
    pub fn writes_held(&self) -> bool {
        (self.mode().seals_content()
            && !self.epochs.as_ref().is_some_and(|b| b.can_seal(&self.trust)))
            || self.view_only()
    }

    /// Why this peer's local edits reach nobody right now, or `None` when publishable.
    pub fn write_block(&self) -> Option<&'static str> {
        if self.view_only() {
            return Some("view-only");
        }
        let mode = self.mode();
        if mode.requires_signed_writes() && !self.can_write() {
            return Some("not-approved");
        }
        if mode.seals_content() && !self.epochs.as_ref().is_some_and(|b| b.can_seal(&self.trust)) {
            return Some("no-key");
        }
        None
    }

    pub fn members(&self) -> Vec<(DeviceId, Role)> {
        self.trust.devices()
    }

    pub fn auth_counts(&self) -> (usize, usize) {
        (self.trust_entries.len(), self.epoch_announces().len())
    }

    pub fn auth_state(&self) -> AuthState {
        AuthState {
            trust: self.trust_entries.clone(),
            epochs: self.epoch_announces().to_vec(),
        }
    }

    // --- trust log & persistence helpers ---

    fn store_trust(&mut self, entry: TrustEntry) -> bool {
        let fresh = self.trust_seen.insert(trust_id(&entry));
        if fresh {
            self.trust_entries.push(entry);
        }
        fresh
    }

    /// Ingest a trust-log entry (idempotent) and remember it for catch-up/persistence
    /// once it applies. An entry still waiting for its signer is neither stored nor
    /// re-sent until it applies. Authorized devices leave the request inbox.
    pub fn add_trust(&mut self, entry: TrustEntry) -> bool {
        let mut effects = AuthEffects::default();
        self.add_trust_inner(entry, &mut effects)
    }

    /// Like [`add_trust`](Self::add_trust), also returning [`AuthEffects`] describing
    /// whether durable state or user-visible auth state changed.
    pub fn add_trust_with_effects(&mut self, entry: TrustEntry) -> (bool, AuthEffects) {
        let before = self.view_key();
        let mut effects = AuthEffects::default();
        let ok = self.add_trust_inner(entry, &mut effects);
        (ok, self.finish_effects(&before, effects))
    }

    fn add_trust_inner(&mut self, entry: TrustEntry, effects: &mut AuthEffects) -> bool {
        // An equivalent of an entry already applied (e.g. passkey link re-sent with
        // the other valid ECDSA signature) is nothing new: don't store or re-send it.
        if self.trust.holds(&entry) {
            return true;
        }
        let before_entries = self.trust_entries.len();
        let ok = self.trust.apply(entry.clone());
        if ok {
            self.store_trust(entry);
        }
        for e in self.trust.take_newly_applied() {
            self.store_trust(e);
        }
        if self.trust_entries.len() > before_entries {
            effects.persist_auth = true;
        }
        let had_requests = !self.requests.is_empty();
        let trust = &self.trust;
        self.requests.retain(|r| !trust.is_authorized(&r.request.device_id));
        if had_requests && self.requests.is_empty() {
            self.inbox_overflow = false;
        }
        if self.config.manage_ask_lifecycle && self.my_request.is_some() && self.me_authorized() {
            self.my_request = None;
            self.ask_schedule.clear();
            effects.cleared_ask = true;
        }
        if self.trust.founder().is_some() && self.delegation.is_some() {
            self.delegation = None;
            effects.cleared_delegation = true;
        }
        ok
    }

    /// Restore persisted trust entries and accepted epoch announces (e.g. from `auth.state`
    /// or a server bundle), trust first so announce signers are known Admins.
    pub fn restore_state(&mut self, state: AuthState) {
        for entry in state.trust {
            self.add_trust(entry);
        }
        if let Some(book) = self.epochs.as_mut() {
            for announce in state.epochs {
                let _ = book.ingest(announce, &self.trust);
            }
            let _ = book.retry_pending(&self.trust);
        }
    }

    /// Restore pending join requests + overflow state (used by server bundle restore).
    pub fn restore_pending_requests(
        &mut self,
        pending: &[(JoinRequest, u64)],
        bundle_inbox_overflow: bool,
    ) {
        self.requests.clear();
        self.inbox_overflow = false;
        let me = self.device_id();
        for (req, ts) in pending {
            if !is_canonical_name(&req.name) || !req.verify() {
                continue;
            }
            if self.trust.is_authorized(&req.device_id) || Some(req.device_id) == me {
                continue;
            }
            if let Some(book) = self.epochs.as_mut() {
                let _ = book.learn_request(req);
            }
            if self.requests.iter().any(|r| r.request.device_id == req.device_id) {
                continue;
            }
            if self.requests.len() >= REQUEST_INBOX_CAP {
                self.inbox_overflow = true;
                break;
            }
            self.requests.push(PendingRequest {
                safety: req.safety_code(),
                request: req.clone(),
                received_ms: *ts,
            });
        }
        self.inbox_overflow = if self.requests.is_empty() {
            false
        } else {
            self.inbox_overflow || bundle_inbox_overflow
        };
    }

    /// Install an ordered list of authoritative trust entries plus stored epochs (used by
    /// browser `install_trust` and sibling-tab storage sync), optionally rotating if the
    /// triggering action switched into `Restricted`.
    pub fn install_authoritative_trust(
        &mut self,
        entries: &[TrustEntry],
        stored_epochs: Vec<EpochAnnounce>,
        rotate: bool,
    ) -> AuthEffects {
        let before = self.view_key();
        let (was_authorized, was_held) = (self.me_authorized(), self.writes_held());
        let mut effects = AuthEffects::default();
        for e in entries {
            if !self.trust.holds(e) {
                self.add_trust_inner(e.clone(), &mut effects);
            }
        }
        if self.trust.founder().is_some() && self.delegation.is_some() {
            self.delegation = None;
            effects.cleared_delegation = true;
        }
        let ing = if let Some(book) = self.epochs.as_mut() {
            let mut ing = book.retry_pending(&self.trust);
            for an in stored_epochs {
                ing.absorb(book.ingest(an, &self.trust));
            }
            Some(ing)
        } else {
            None
        };
        if rotate && self.mode() == AccessMode::Restricted {
            if let (Some(key), Some(book)) = (self.identity.as_ref(), self.epochs.as_mut()) {
                if let Some(a) = book.rotate(key, &self.trust) {
                    effects.notices.push(AuthNotice::EpochRotated {
                        seq: a.seq,
                        wraps: a.wraps.len(),
                        for_restricted: true,
                    });
                    effects.persist_auth = true;
                    effects.persist_epochs = true;
                    effects.push_swarm(MeshMsg::Epoch(a));
                }
            }
        }
        if let Some(ing) = ing {
            effects.merge(self.followups_inner(ing, was_held));
        } else if was_held && !self.writes_held() {
            effects.writes_unheld = true;
        }
        if !was_authorized && self.me_authorized() {
            if let Some(req) = self.read_request() {
                effects.push_swarm(req);
            }
        }
        self.note_mode_change_into(&mut effects);
        self.finish_effects(&before, effects)
    }

    // --- mode changes, followups, maintenance ---

    /// Record whether `self.mode()` changed since `last_mode`; returns `Some(new_mode)` if so.
    pub fn note_mode_change(&mut self) -> Option<AccessMode> {
        let m = self.mode();
        if m == self.last_mode {
            return None;
        }
        self.last_mode = m;
        Some(m)
    }

    fn note_mode_change_into(&mut self, effects: &mut AuthEffects) -> bool {
        if let Some(m) = self.note_mode_change() {
            effects.notices.push(AuthNotice::ModeChanged(m));
            if !self.view_only() {
                effects.writes_unheld = true;
            }
            true
        } else {
            false
        }
    }

    /// Session start (after restore/seed): snapshot `last_mode` and run Admin maintenance
    /// (a restricted founder mints epoch 1).
    pub fn startup(&mut self) -> AuthEffects {
        self.last_mode = self.mode();
        self.maintain()
    }

    /// Admin housekeeping on a claimed board, any access mode (`EpochBook::maintain`):
    /// mint epoch 1 as founder, rotate away from a revoked device, add-wrap newly
    /// authorized devices (signaling `writes_unheld` so our full state catches them up).
    pub fn maintain(&mut self) -> AuthEffects {
        let before = self.view_key();
        let effects = self.maintain_inner();
        self.finish_effects(&before, effects)
    }

    fn maintain_inner(&mut self) -> AuthEffects {
        let mut effects = AuthEffects::default();
        if self.trust.founder().is_none() {
            return effects;
        }
        let (Some(key), Some(book)) = (self.identity.as_ref(), self.epochs.as_mut()) else {
            return effects;
        };
        let m = book.maintain(key, &self.trust);
        if let Some((seq, wraps)) = m.rotated {
            effects.notices.push(AuthNotice::EpochRotated {
                seq,
                wraps,
                for_restricted: false,
            });
        }
        if m.added > 0 {
            effects.notices.push(AuthNotice::EpochWrapped { added: m.added });
        }
        if !m.announces.is_empty() {
            effects.persist_auth = true;
            effects.persist_epochs = true;
        }
        for a in m.announces {
            effects.push_swarm(MeshMsg::Epoch(a));
        }
        if m.added > 0 {
            effects.writes_unheld = true;
        }
        effects
    }

    /// Act on what accepting epoch announce(s) changed: emit notices, admit parked content
    /// for a newly-held key, release held writes if the hold lifted, and run maintenance.
    pub fn followups(&mut self, ing: Ingested, was_held: bool) -> AuthEffects {
        let before = self.view_key();
        let effects = self.followups_inner(ing, was_held);
        self.finish_effects(&before, effects)
    }

    fn followups_inner(&mut self, ing: Ingested, was_held: bool) -> AuthEffects {
        let mut effects = AuthEffects {
            persist_auth: ing.changed,
            persist_epochs: ing.changed,
            ..Default::default()
        };
        if let Some(seq) = ing.unheld {
            effects.notices.push(AuthNotice::EpochUnheld { seq });
        }
        if let Some(seq) = ing.held {
            effects.notices.push(AuthNotice::EpochHeld { seq });
        }
        for m in ing.released {
            self.admit_content(m, &mut effects);
        }
        if ing.gained_first_key {
            effects.notices.push(AuthNotice::GainedFirstKey {
                seq: self.epoch_held().unwrap_or(0),
            });
        }
        effects.merge(self.maintain_inner());
        if ing.held.is_some() || (was_held && !self.writes_held()) {
            effects.writes_unheld = true;
        }
        effects
    }

    /// Run follow-ups after the trust log changed: retry deferred announces, release
    /// held writes, run Admin maintenance, and note any access-mode transition.
    pub fn after_trust_change(&mut self, was_held: bool) -> AuthEffects {
        let before = self.view_key();
        let effects = self.after_trust_change_inner(was_held);
        self.finish_effects(&before, effects)
    }

    fn after_trust_change_inner(&mut self, was_held: bool) -> AuthEffects {
        let mut effects = AuthEffects::default();
        self.note_mode_change_into(&mut effects);
        if let Some(ing) = self.epochs.as_mut().map(|b| b.retry_pending(&self.trust)) {
            effects.merge(self.followups_inner(ing, was_held));
        } else if was_held && !self.writes_held() {
            effects.writes_unheld = true;
        }
        effects
    }

    // --- content admission, signing, catch-up, repairs ---

    /// Classify content (`Sync` / `SignedSync`, already opened if it arrived sealed)
    /// through `AccessMode::admit` into `effects.admitted_sync` or `effects.read_only_sync`.
    pub fn admit_content(&self, gm: MeshMsg, effects: &mut AuthEffects) {
        let (msg, writer, author) = match gm {
            MeshMsg::Sync(s) => (s, Writer::Unsigned, None),
            MeshMsg::SignedSync(sw) => {
                let Some(author) = sw.author_verified() else { return };
                let Ok(m) = postcard::from_bytes::<SyncMsg>(&sw.payload) else { return };
                let writer = Writer::Signed {
                    role: self.trust.role(&author),
                    drop_prefix: self.trust.drop_prefix(&author),
                };
                (m, writer, Some(author))
            }
            _ => return,
        };
        match self.mode().admit(&msg, writer) {
            Admit::Apply => effects.admitted_sync.push((msg, author)),
            Admit::ApplyDrop => {
                if let Some(author) = author {
                    effects.drop_sync.push((msg, author));
                }
            }
            Admit::ReadOnly => effects.read_only_sync.push((msg, author)),
            Admit::Drop => {}
        }
    }

    /// Repair for a member that missed an `Access` entry: `signed` is content an
    /// authorized peer sent in another mode's format than ours.
    pub fn access_repair(&mut self, signed: &MeshMsg, now_ms: u64) -> Option<(DeviceId, MeshMsg)> {
        let MeshMsg::SignedSync(sw) = signed else { return None };
        let author = sw.author_verified()?;
        let me = self.device_id();
        self.access_resend
            .due(&author, me, &self.trust, now_ms)
            .map(|entry| (author, MeshMsg::Trust(entry)))
    }

    /// Admin repair for lost auth state: a wrapped member that still asks gets our trust
    /// log and the latest epoch's announces again.
    pub fn auth_resend(&mut self, requester: DeviceId, now_ms: u64) -> Vec<MeshMsg> {
        let (Some(me), Some(book)) = (self.device_id(), self.epochs.as_ref()) else {
            return Vec::new();
        };
        if !self.auth_resend.due(&requester, &me, &self.trust, book, now_ms) {
            return Vec::new();
        }
        let trust = self.trust_entries.iter().cloned().map(MeshMsg::Trust);
        trust
            .chain(book.latest_announces().into_iter().map(MeshMsg::Epoch))
            .collect()
    }

    /// Every trust entry, then every accepted epoch announce (trust first so announce
    /// signers are known Admins), optionally followed by our own outstanding ask if not
    /// yet authorized.
    pub fn auth_catchup(&self, include_own_ask: bool) -> Vec<MeshMsg> {
        let mut out: Vec<MeshMsg> = self.trust_entries.iter().cloned().map(MeshMsg::Trust).collect();
        out.extend(self.epoch_announces().iter().cloned().map(MeshMsg::Epoch));
        if include_own_ask && !self.me_authorized() {
            if let Some(req) = &self.my_request {
                out.push(MeshMsg::Request(req.clone()));
            }
        }
        out
    }

    /// Same as [`auth_catchup`](Self::auth_catchup), tagged with `Scope::Swarm` on a
    /// locked board and `Scope::Neighbors` on an unlocked board.
    pub fn auth_catchup_scoped(&self, include_own_ask: bool) -> Vec<(Scope, MeshMsg)> {
        let scope = if self.locked() { Scope::Swarm } else { Scope::Neighbors };
        self.auth_catchup(include_own_ask)
            .into_iter()
            .map(|m| (scope, m))
            .collect()
    }

    /// Wrap an outgoing `SyncMsg` according to our `SignPolicy`, view-only gating,
    /// and epoch sealing. Returns `None` when the write must be held or suppressed.
    pub fn sign_mesh(&self, msg: SyncMsg) -> Option<MeshMsg> {
        if self.view_only() && !msg.is_read_request() {
            return None;
        }
        let mode = self.mode();
        if mode != AccessMode::LinkEditor && self.is_drop() {
            let prefix = self.my_drop_prefix()?;
            if !msg.is_drop_write()
                || !msg.target_path().is_some_and(|p| path_matches_drop_prefix(p, prefix))
            {
                return None;
            }
        }
        let should_sign = match self.config.sign_policy {
            SignPolicy::AlwaysWhenIdentified => self.identity.is_some(),
            SignPolicy::WhenModeRequires => mode.requires_signed_writes(),
        };
        let signed = if should_sign {
            let key = self.identity.as_ref()?;
            let payload = postcard::to_allocvec(&msg).unwrap_or_default();
            MeshMsg::SignedSync(key.sign_write(payload))
        } else {
            MeshMsg::Sync(msg)
        };
        if mode.seals_content() {
            self.epochs.as_ref()?.seal(&signed, &self.trust)
        } else {
            Some(signed)
        }
    }

    /// [`sign_mesh`](Self::sign_mesh) for a local edit, classifying the exact reason
    /// when the write cannot go out so callers can log one-time warnings.
    pub fn sign_local(&self, msg: SyncMsg) -> SignLocalOutcome {
        if self.view_only() {
            return SignLocalOutcome::ViewOnly;
        }
        if self.mode() != AccessMode::LinkEditor && self.is_drop() {
            let allowed = self.my_drop_prefix().is_some_and(|prefix| {
                msg.is_drop_write()
                    && msg.target_path().is_some_and(|p| path_matches_drop_prefix(p, prefix))
            });
            if !allowed {
                return SignLocalOutcome::Unavailable;
            }
        }
        if let Some(out) = self.sign_mesh(msg) {
            return SignLocalOutcome::Send(out);
        }
        if !self.mode().seals_content() {
            return SignLocalOutcome::Unavailable;
        }
        match self.epoch_held() {
            None => SignLocalOutcome::NoKey,
            Some(seq) => SignLocalOutcome::StaleEpoch(seq),
        }
    }

    /// Our signed join request while in a gated mode and not holding the latest epoch key.
    pub fn read_request(&self) -> Option<MeshMsg> {
        if self.mode() == AccessMode::LinkEditor || self.holds_latest_epoch() {
            return None;
        }
        if self.config.read_request_requires_auth {
            if !self.me_authorized() {
                return None;
            }
            let key = self.identity.as_ref()?;
            Some(MeshMsg::Request(JoinRequest::create(key, String::new())))
        } else {
            self.my_request.clone().map(MeshMsg::Request)
        }
    }

    /// Sign a `MeshMsg::InboxOverflow` notice for `board` when our inbox has overflowed.
    pub fn make_inbox_overflow(&self, board: &[u8; 32]) -> Option<MeshMsg> {
        if !self.inbox_overflow {
            return None;
        }
        let key = self.identity.as_ref()?;
        Some(sign_inbox_overflow(key, board))
    }

    // --- incoming message routing ---

    /// Record an incoming join request: validates canonical name, teaches `EpochBook`
    /// the device's encryption key, and keeps unapproved requests in the bounded inbox
    /// (`REQUEST_INBOX_CAP = 64`, refusing re-signs while full to prevent safety-code grinding).
    pub fn ingest_request(&mut self, req: JoinRequest, now_ms: u64) -> AuthEffects {
        let before = self.view_key();
        let effects = self.ingest_request_inner(req, now_ms);
        self.finish_effects(&before, effects)
    }

    fn ingest_request_inner(&mut self, req: JoinRequest, now_ms: u64) -> AuthEffects {
        let mut effects = AuthEffects::default();
        let Some(book) = self.epochs.as_mut() else {
            return effects;
        };
        if !is_canonical_name(&req.name) {
            effects.notices.push(AuthNotice::RequestBadName { device: req.device_id });
            return effects;
        }
        if !book.learn_request(&req) {
            return effects;
        }
        if self.trust.is_authorized(&req.device_id) || Some(req.device_id) == self.device_id() {
            return effects;
        }
        let full = self.requests.len() >= REQUEST_INBOX_CAP;
        if let Some(i) = self.requests.iter().position(|r| r.request.device_id == req.device_id) {
            let old = &self.requests[i];
            // While full, an entry can't be re-signed either: that would let a
            // device already in a full list re-grind its safety code to match a
            // request that was dropped.
            if (old.request.name != req.name || old.request.enc_pub != req.enc_pub) && !full {
                let pending = PendingRequest {
                    safety: req.safety_code(),
                    received_ms: old.received_ms,
                    request: req,
                };
                effects.notices.push(AuthNotice::RequestReceived(pending.clone()));
                self.requests[i] = pending;
                effects.auth_changed = true;
            }
            return effects;
        }
        if full {
            self.inbox_overflow = true;
            effects.notices.push(AuthNotice::RequestInboxFull);
            return effects;
        }
        let pending = PendingRequest {
            safety: req.safety_code(),
            received_ms: now_ms,
            request: req,
        };
        effects.notices.push(AuthNotice::RequestReceived(pending.clone()));
        self.requests.push(pending);
        effects.auth_changed = true;
        effects
    }

    /// Auth-aware receive for every routed mesh message (`Trust` / `Epoch` / `Request` /
    /// `Sealed` / `Sync` / `SignedSync` / `InboxOverflow`).
    pub fn accept(&mut self, msg: MeshMsg, now_ms: u64) -> AuthEffects {
        let before = self.view_key();
        let mut effects = AuthEffects::default();
        match msg {
            MeshMsg::Trust(e) => {
                let (was_authorized, was_held) = (self.me_authorized(), self.writes_held());
                self.add_trust_inner(e, &mut effects);
                effects.merge(self.after_trust_change_inner(was_held));
                if self.config.manage_ask_lifecycle {
                    if let Some(ask) = self.ask_nudge(now_ms) {
                        effects.push_swarm(ask);
                    }
                }
                if !was_authorized && self.me_authorized() {
                    let role = self
                        .device_id()
                        .and_then(|id| self.trust.role(&id))
                        .unwrap_or(Role::Member);
                    effects.notices.push(AuthNotice::SelfAuthorized(role));
                    if let Some(req) = self.read_request() {
                        effects.push_swarm(req);
                    }
                }
            }
            MeshMsg::Epoch(a) => {
                let was_held = self.writes_held();
                if let Some(ing) = self.epochs.as_mut().map(|b| b.ingest(a, &self.trust)) {
                    effects.merge(self.followups_inner(ing, was_held));
                    if self.config.manage_ask_lifecycle {
                        if let Some(ask) = self.ask_nudge(now_ms) {
                            effects.push_swarm(ask);
                        }
                    }
                }
            }
            MeshMsg::Request(req) => {
                let requester = req.verify().then_some(req.device_id);
                effects.merge(self.ingest_request_inner(req, now_ms));
                effects.merge(self.maintain_inner());
                if let Some(requester) = requester {
                    let resend = self.auth_resend(requester, now_ms);
                    if !resend.is_empty() {
                        effects.notices.push(AuthNotice::AuthResendSent { requester });
                        for m in resend {
                            effects.push_swarm(m);
                        }
                    }
                }
            }
            MeshMsg::Sealed(s) => {
                if self.config.sealed_requires_locked && !self.locked() {
                    return self.finish_effects(&before, effects);
                }
                let Some(book) = self.epochs.as_mut() else {
                    effects.notices.push(AuthNotice::SealedWithoutIdentity);
                    return self.finish_effects(&before, effects);
                };
                match book.open(s) {
                    Ok(inner) => {
                        if !self.mode().seals_content() {
                            if let Some((author, repair)) = self.access_repair(&inner, now_ms) {
                                effects.notices.push(AuthNotice::AccessRepairSent { author });
                                effects.push_swarm(repair);
                            }
                        }
                        self.admit_content(inner, &mut effects);
                    }
                    Err(OpenError::NoKey { seq }) => {
                        effects.notices.push(AuthNotice::SealedNoKey { seq });
                    }
                    Err(OpenError::Invalid) => {}
                }
            }
            gm @ (MeshMsg::Sync(_) | MeshMsg::SignedSync(_)) => {
                if self.mode().seals_content() {
                    if let Some((author, repair)) = self.access_repair(&gm, now_ms) {
                        effects.notices.push(AuthNotice::AccessRepairSent { author });
                        effects.push_swarm(repair);
                    }
                } else {
                    self.admit_content(gm, &mut effects);
                }
            }
            MeshMsg::InboxOverflow { by, sig } => {
                if let Some(topic) = self.topic() {
                    if verify_inbox_overflow(&topic, &by, &sig, &self.trust) {
                        self.inbox_overflow = true;
                    }
                }
            }
            _ => {}
        }
        self.finish_effects(&before, effects)
    }

    // --- local auth actions (pure, caller-supplied nonces) ---

    /// Sign the appropriate genesis entry for this bound board (`BoundGenesis` when
    /// creator-bound, `Genesis` when legacy) using explicit `delegation`.
    pub fn make_genesis(&self, delegation: Option<ClaimDelegation>) -> Option<TrustEntry> {
        let key = self.identity.as_ref()?;
        let binding = self.binding?;
        if binding.creator.is_some() {
            Some(key.bound_genesis(&binding.topic, delegation))
        } else {
            Some(key.genesis())
        }
    }

    /// Sign genesis using this session's stored delegation when this device is not the creator.
    pub fn make_self_genesis(&self) -> Option<TrustEntry> {
        let key = self.identity.as_ref()?;
        let binding = self.binding?;
        let delegation = if binding.creator == Some(key.id()) {
            None
        } else {
            self.delegation.clone()
        };
        self.make_genesis(delegation)
    }

    /// Claim a board without a founder as its creator (`delegation: None`), run `startup()`,
    /// and return the trust + epoch messages to broadcast.
    pub fn claim_self(&mut self) -> Option<AuthEffects> {
        if self.trust.founder().is_some() {
            return None;
        }
        let genesis = self.make_genesis(None)?;
        let before = self.view_key();
        let mut effects = AuthEffects::default();
        if !self.add_trust_inner(genesis.clone(), &mut effects) {
            return None;
        }
        self.last_mode = self.mode();
        effects.merge(self.maintain_inner());
        effects.send.insert(0, (Scope::Swarm, MeshMsg::Trust(genesis)));
        Some(self.finish_effects(&before, effects))
    }

    /// Claim an unclaimed board as its founder, run `startup()` (mints epoch 1), and
    /// return the trust + epoch messages to broadcast.
    pub fn claim(&mut self, delegation: Option<ClaimDelegation>) -> Option<AuthEffects> {
        if self.locked() {
            return None;
        }
        let genesis = match delegation {
            Some(d) => self.make_genesis(Some(d))?,
            None => self.make_self_genesis()?,
        };
        let before = self.view_key();
        let mut effects = AuthEffects::default();
        if !self.add_trust_inner(genesis.clone(), &mut effects) {
            return None;
        }
        self.last_mode = self.mode();
        effects.merge(self.maintain_inner());
        effects.send.insert(0, (Scope::Swarm, MeshMsg::Trust(genesis)));
        Some(self.finish_effects(&before, effects))
    }

    /// Prepare a signed `Grant` entry without applying it (so callers with pre-write
    /// durability requirements can persist before mutating live state).
    pub fn prepare_grant(
        &self,
        device: DeviceId,
        role: Role,
        nonce: [u8; 16],
    ) -> Option<TrustEntry> {
        let key = self.identity.as_ref()?;
        if !self.is_admin() || role == Role::Drop || self.trust.founder() == Some(device) {
            return None;
        }
        Some(key.grant(device, role, nonce))
    }

    /// Prepare a signed `GrantDrop` entry without applying it (so callers with pre-write
    /// durability requirements can persist before mutating live state).
    pub fn prepare_grant_drop(
        &self,
        device: DeviceId,
        prefix: String,
        nonce: [u8; 16],
    ) -> Option<TrustEntry> {
        let key = self.identity.as_ref()?;
        if !self.is_admin()
            || self.trust.founder() == Some(device)
            || !is_valid_drop_prefix(&prefix)
        {
            return None;
        }
        Some(key.grant_drop(device, prefix, nonce))
    }

    /// Apply a pre-signed trust entry locally (after durable pre-write) and run follow-ups.
    pub fn apply_prepared_trust(&mut self, entry: TrustEntry) -> AuthEffects {
        let before = self.view_key();
        let was_held = self.writes_held();
        let mut effects = AuthEffects::default();
        self.add_trust_inner(entry.clone(), &mut effects);
        effects.merge(self.after_trust_change_inner(was_held));
        effects.send.insert(0, (Scope::Swarm, MeshMsg::Trust(entry)));
        self.finish_effects(&before, effects)
    }

    /// Admin action: grant `device` `role`, apply locally, and run follow-ups.
    pub fn grant(
        &mut self,
        device: DeviceId,
        role: Role,
        nonce: [u8; 16],
    ) -> Option<AuthEffects> {
        let entry = self.prepare_grant(device, role, nonce)?;
        Some(self.apply_prepared_trust(entry))
    }

    /// Admin action: grant `device` `Role::Drop` scoped to `prefix`, apply locally, and run follow-ups.
    pub fn grant_drop(
        &mut self,
        device: DeviceId,
        prefix: String,
        nonce: [u8; 16],
    ) -> Option<AuthEffects> {
        let entry = self.prepare_grant_drop(device, prefix, nonce)?;
        Some(self.apply_prepared_trust(entry))
    }

    /// Prepare a signed `Revoke` entry without applying it (revokes require durable
    /// `RevokeIntent` persistence before applying or broadcasting).
    pub fn prepare_revoke(&self, device: DeviceId, nonce: [u8; 16]) -> Option<TrustEntry> {
        let key = self.identity.as_ref()?;
        if !self.is_admin() || self.trust.founder() == Some(device) {
            return None;
        }
        if self.config.refuse_self_revoke && device == key.id() {
            return None;
        }
        Some(key.revoke(device, nonce))
    }

    /// Pure revoke transition (sign, apply, and rotate epoch via `maintain`).
    pub fn revoke(&mut self, device: DeviceId, nonce: [u8; 16]) -> Option<AuthEffects> {
        let entry = self.prepare_revoke(device, nonce)?;
        Some(self.apply_prepared_trust(entry))
    }

    /// Prepare a signed `Access` entry without applying it.
    pub fn prepare_set_access(&self, mode: AccessMode, nonce: [u8; 16]) -> Option<TrustEntry> {
        let key = self.identity.as_ref()?;
        if !self.is_admin() || self.mode() == mode {
            return None;
        }
        let clock = self.trust.next_access_clock()?;
        Some(key.set_access(mode, clock, nonce))
    }

    /// Apply a pre-signed `Access` entry (after durable pre-write), rotating the epoch
    /// when switching into `Restricted` from a non-`Restricted` mode.
    pub fn apply_prepared_access(
        &mut self,
        entry: TrustEntry,
        target_mode: AccessMode,
    ) -> AuthEffects {
        let before = self.view_key();
        let (was_held, old_mode) = (self.writes_held(), self.mode());
        let mut effects = AuthEffects::default();
        self.add_trust_inner(entry.clone(), &mut effects);
        effects.push_swarm(MeshMsg::Trust(entry));
        if old_mode != AccessMode::Restricted && target_mode == AccessMode::Restricted {
            if let (Some(key), Some(book)) = (self.identity.as_ref(), self.epochs.as_mut()) {
                if let Some(a) = book.rotate(key, &self.trust) {
                    effects.notices.push(AuthNotice::EpochRotated {
                        seq: a.seq,
                        wraps: a.wraps.len(),
                        for_restricted: true,
                    });
                    effects.persist_auth = true;
                    effects.persist_epochs = true;
                    effects.push_swarm(MeshMsg::Epoch(a));
                }
            }
        }
        effects.merge(self.after_trust_change_inner(was_held));
        self.finish_effects(&before, effects)
    }

    /// Admin action: move the access dial to `mode` (rotates epoch when entering `Restricted`).
    pub fn set_access(&mut self, mode: AccessMode, nonce: [u8; 16]) -> Option<AuthEffects> {
        let entry = self.prepare_set_access(mode, nonce)?;
        Some(self.apply_prepared_access(entry, mode))
    }

    /// Admin action: register an on-demand board server on a claimed board.
    /// Records the server's X25519 `enc_pub`, grants `spec.device_id` `Role::Member`
    /// if not already authorized, appends `TrustEntry::Server { server: Some(spec) }`,
    /// and runs `after_trust_change` (which wraps the current epoch key for the server).
    pub fn add_server(
        &mut self,
        spec: ServerSpec,
        enc_pub: EncPublic,
        nonce_grant: [u8; 16],
        nonce_server: [u8; 16],
    ) -> Option<AuthEffects> {
        if self.identity.is_none() || !self.is_admin() {
            return None;
        }
        let board = self.binding.as_ref()?.topic;
        if !spec.validate_urls(self.trust.allow_dev_urls()) {
            return None;
        }
        let before = self.view_key();
        let was_held = self.writes_held();
        let mut effects = AuthEffects::default();

        if let Some(book) = self.epochs.as_mut() {
            book.learn_enc_pub(spec.device_id, enc_pub);
        }

        if !self.trust.is_authorized(&spec.device_id) && self.trust.founder() != Some(spec.device_id) {
            let grant = self
                .identity
                .as_ref()?
                .grant(spec.device_id, Role::Member, nonce_grant);
            self.add_trust_inner(grant.clone(), &mut effects);
            effects.push_swarm(MeshMsg::Trust(grant));
        }

        let clock = self.trust.next_server_clock();
        let server_entry = self
            .identity
            .as_ref()?
            .set_server(&board, Some(spec), clock, nonce_server);
        if !self.add_trust_inner(server_entry.clone(), &mut effects) {
            return None;
        }
        effects.push_swarm(MeshMsg::Trust(server_entry));
        effects.merge(self.after_trust_change_inner(was_held));
        Some(self.finish_effects(&before, effects))
    }

    /// Admin action: remove the active on-demand board server.
    /// Appends `TrustEntry::Server { server: None }`, revokes the server's `device_id`
    /// (unless it is the founder), and runs `after_trust_change` (which rotates the epoch).
    pub fn remove_server(
        &mut self,
        nonce_revoke: [u8; 16],
        nonce_server: [u8; 16],
    ) -> Option<AuthEffects> {
        if self.identity.is_none() || !self.is_admin() {
            return None;
        }
        let board = self.binding.as_ref()?.topic;
        let server_device = self.trust.server()?.device_id;
        let before = self.view_key();
        let was_held = self.writes_held();
        let mut effects = AuthEffects::default();

        let clock = self.trust.next_server_clock();
        let clear_entry = self
            .identity
            .as_ref()?
            .set_server(&board, None, clock, nonce_server);
        if !self.add_trust_inner(clear_entry.clone(), &mut effects) {
            return None;
        }
        effects.push_swarm(MeshMsg::Trust(clear_entry));

        if self.trust.founder() != Some(server_device) && self.trust.is_authorized(&server_device) {
            let revoke = self
                .identity
                .as_ref()?
                .revoke(server_device, nonce_revoke);
            self.add_trust_inner(revoke.clone(), &mut effects);
            effects.push_swarm(MeshMsg::Trust(revoke));
        }

        effects.merge(self.after_trust_change_inner(was_held));
        Some(self.finish_effects(&before, effects))
    }

    /// Register `cred` as a board passkey conferring Admin.
    pub fn register_passkey(
        &mut self,
        cred: PasskeyCredential,
        nonce: [u8; 16],
    ) -> Option<AuthEffects> {
        let key = self.identity.as_ref()?;
        if !self.is_admin() || self.trust.passkeys().iter().any(|(c, _)| c.id == cred.id) {
            return None;
        }
        let entry = key.register_passkey(cred, Role::Admin, nonce);
        let before = self.view_key();
        let mut effects = AuthEffects::default();
        self.add_trust_inner(entry.clone(), &mut effects);
        effects.push_swarm(MeshMsg::Trust(entry));
        Some(self.finish_effects(&before, effects))
    }

    /// Claim the board if unclaimed, then register `cred`. Returns `(registered, effects)`.
    pub fn claim_with_passkey(
        &mut self,
        cred: PasskeyCredential,
        nonce: [u8; 16],
    ) -> (bool, AuthEffects) {
        let mut effects = AuthEffects::default();
        if !self.locked() {
            if let Some(claim_fx) = self.claim(None) {
                effects.merge(claim_fx);
            }
        }
        let reg = self.register_passkey(cred, nonce);
        let ok = reg.is_some();
        if let Some(reg_fx) = reg {
            effects.merge(reg_fx);
        }
        (ok, effects)
    }

    /// Registered passkeys whose registrant is still Admin and matching `rp_id`.
    pub fn passkeys_for(&self, rp_id: &str) -> Vec<PasskeyCredential> {
        self.trust
            .linking_passkeys()
            .into_iter()
            .filter(|c| c.rp_id == rp_id)
            .collect()
    }

    /// Build the `(challenge, nonce, credentials)` for a passkey-link ceremony.
    pub fn passkey_link_ask(
        &self,
        rp_id: &str,
        nonce: [u8; 16],
    ) -> Option<([u8; 32], [u8; 16], Vec<PasskeyCredential>)> {
        let topic = self.topic()?;
        let founder = self.trust.founder()?;
        let me = self.device_id()?;
        if self.me_authorized() {
            return None;
        }
        let creds = self.passkeys_for(rp_id);
        if creds.is_empty() {
            return None;
        }
        Some((passkey_link_challenge(&topic, &founder, &me, &nonce), nonce, creds))
    }

    /// Verify and apply a passkey-link assertion locally; returns `Some(effects)` iff
    /// the assertion authorized this device.
    pub fn link_by_passkey(
        &mut self,
        cred_id: Vec<u8>,
        nonce: [u8; 16],
        assertion: PasskeyAssertion,
    ) -> Option<AuthEffects> {
        let topic = self.topic()?;
        let founder = self.trust.founder()?;
        let me = self.device_id()?;
        let (cred, _) = self.trust.passkeys().into_iter().find(|(c, _)| c.id == cred_id)?;
        if !cred.verify(&assertion, &passkey_link_challenge(&topic, &founder, &me, &nonce)) {
            return None;
        }
        let before = self.view_key();
        let entry = TrustEntry::PasskeyLink { device: me, cred_id, nonce, assertion };
        let mut effects = AuthEffects::default();
        self.add_trust_inner(entry.clone(), &mut effects);
        if !self.me_authorized() {
            return None;
        }
        effects.merge(self.maintain_inner());
        effects.send.insert(0, (Scope::Swarm, MeshMsg::Trust(entry)));
        if let Some(req) = self.read_request() {
            effects.push_swarm(req);
        }
        Some(self.finish_effects(&before, effects))
    }

    // --- browser onboarding ask lifecycle ---

    /// Build and remember our own join request with display name `name`, scheduling
    /// backed-off re-announces from `now_ms`. `None` if unlocked or already authorized.
    pub fn request_access(&mut self, name: &str, now_ms: u64) -> Option<AuthEffects> {
        if !self.locked() || self.me_authorized() {
            return None;
        }
        let key = self.identity.as_ref()?;
        let before = self.view_key();
        let req = JoinRequest::create(key, clean_name(name));
        self.my_request = Some(req.clone());
        self.ask_schedule.on_sent(now_ms);
        let mut effects = AuthEffects {
            auth_changed: true,
            ..Default::default()
        };
        effects.push_swarm(MeshMsg::Request(req));
        Some(self.finish_effects(&before, effects))
    }

    /// Our ask while it still stands: on a claimed board we're not authorized on.
    pub fn pending_ask(&self) -> Option<MeshMsg> {
        if !self.locked() || self.me_authorized() {
            return None;
        }
        self.my_request.clone().map(MeshMsg::Request)
    }

    /// Backed-off re-announce of our pending ask if due at `now_ms`.
    pub fn ask_due(&mut self, now_ms: u64) -> Option<MeshMsg> {
        let ask = self.pending_ask()?;
        self.ask_schedule.due(now_ms).then_some(ask)
    }

    /// Nudge our pending ask immediately when an Admin's trust/epoch traffic arrives.
    pub fn ask_nudge(&mut self, now_ms: u64) -> Option<MeshMsg> {
        let ask = self.pending_ask()?;
        self.ask_schedule.nudge(now_ms).then_some(ask)
    }

    /// Restore a persisted ask on reload; returns `false` if invalid, wrong device, or
    /// already authorized (caller should forget persisted ask).
    pub fn restore_ask(&mut self, req: JoinRequest, now_ms: u64) -> bool {
        let Some(me) = self.device_id() else { return false };
        if req.device_id != me || !req.verify() || self.me_authorized() {
            return false;
        }
        self.my_request = Some(req);
        self.ask_schedule.on_sent(now_ms);
        true
    }
}

/// Replay persisted authoritative trust entries in strict order. Every entry must be
/// newly applied and held by the resulting `TrustLog`; any out-of-order, duplicate, or
/// unauthorized entry returns `Err`.
pub fn ordered_auth(
    binding: BoardBinding,
    identity: DeviceKey,
    entries: &[TrustEntry],
) -> Result<AuthSession, String> {
    ordered_auth_with_dev(binding, identity, entries, false)
}

/// Same as [`ordered_auth`], with explicit `allow_dev_urls` for local-development server URLs.
pub fn ordered_auth_with_dev(
    binding: BoardBinding,
    identity: DeviceKey,
    entries: &[TrustEntry],
    allow_dev_urls: bool,
) -> Result<AuthSession, String> {
    let mut session = AuthSession::with_identity(identity, binding, AuthConfig::browser());
    session.set_allow_dev_urls(allow_dev_urls);
    for e in entries {
        let n = session.trust_entries().len();
        session.add_trust(e.clone());
        if session.trust_entries().len() != n + 1 || !session.trust().holds(e) {
            return Err("invalid authoritative trust entry order".to_string());
        }
    }
    Ok(session)
}

/// Inputs to [`evaluate_trust_action`]: pure evaluation of a non-`Revoke` [`TrustAction`]
/// against the authoritative accepted trust log and deferred trust buffer.
pub struct TrustDraftInput<'a> {
    pub binding: BoardBinding,
    pub identity: DeviceKey,
    pub accepted_entries: &'a [TrustEntry],
    pub claimed_hint: bool,
    pub delegation: Option<ClaimDelegation>,
    pub deferred: Vec<TrustEntry>,
    pub action: TrustAction,
    pub nonces: [[u8; 16]; 2],
    pub allow_dev_urls: bool,
}

/// Pure result of evaluating a non-`Revoke` [`TrustAction`] over an authoritative trust log.
pub struct TrustDraftOutcome {
    /// Complete ordered list of accepted trust entries after applying deferred + proposed.
    pub entries: Vec<TrustEntry>,
    /// Remaining unapplied deferred entries (bounded by [`DEFERRED_TRUST_CAP`]).
    pub deferred: Vec<TrustEntry>,
    /// Proposed entries that applied and should be broadcast.
    pub proposed_sent: Vec<MeshMsg>,
    /// Whether the action's last proposed entry applied.
    pub ok: bool,
    /// Whether switching into `Restricted` requires epoch rotation on install.
    pub rotate: bool,
    /// Whether `entries` grew beyond `accepted_entries`.
    pub changed: bool,
    /// Target devices of newly accepted `Grant` / `PasskeyLink` entries (the only
    /// authority allowed to drop a durable revoke cut).
    pub regranted_devices: Vec<DeviceId>,
}

/// Pure draft evaluation of a non-`Revoke` [`TrustAction`] against an authoritative
/// trust ledger (used by browser `update_trust_locked` under `RecoveryLock`).
pub fn evaluate_trust_action(input: TrustDraftInput<'_>) -> Result<TrustDraftOutcome, String> {
    let device = input.identity.id();
    let mut draft = ordered_auth_with_dev(
        input.binding,
        input.identity,
        input.accepted_entries,
        input.allow_dev_urls,
    )?;
    draft.claimed_hint = input.claimed_hint;
    draft.delegation = input.delegation;

    let initial_len = input.accepted_entries.len();
    let mut deferred = input.deferred;
    let mut proposed = Vec::new();
    let mut rotate = false;

    match input.action {
        TrustAction::Claim { delegation } if !draft.locked() => {
            let genesis = match delegation {
                Some(d) => draft.make_genesis(Some(d)),
                None => draft.make_self_genesis(),
            };
            if let Some(g) = genesis {
                proposed.push(g);
            }
        }
        TrustAction::Grant(target) if draft.is_admin() => {
            if let Some(key) = draft.identity() {
                proposed.push(key.grant(target, Role::Member, input.nonces[0]));
            }
        }
        TrustAction::GrantDrop { device: target, prefix } if draft.is_admin() => {
            if is_valid_drop_prefix(&prefix) && draft.trust().founder() != Some(target) {
                if let Some(key) = draft.identity() {
                    proposed.push(key.grant_drop(target, prefix, input.nonces[0]));
                }
            }
        }
        TrustAction::SetAccess(mode) if draft.is_admin() && draft.mode() != mode => {
            if let (Some(key), Some(clock)) = (draft.identity(), draft.trust().next_access_clock())
            {
                rotate = mode == AccessMode::Restricted && draft.mode() != AccessMode::Restricted;
                proposed.push(key.set_access(mode, clock, input.nonces[0]));
            }
        }
        TrustAction::ClaimWithPasskey(cred) => {
            if !draft.locked() {
                if let Some(genesis) = draft.make_self_genesis() {
                    draft.add_trust(genesis.clone());
                    proposed.push(genesis);
                }
            }
            if draft.is_admin() && !draft.trust().passkeys().iter().any(|(c, _)| c.id == cred.id) {
                if let Some(key) = draft.identity() {
                    proposed.push(key.register_passkey(cred, Role::Admin, input.nonces[1]));
                }
            }
        }
        TrustAction::LinkByPasskey { cred_id, nonce, assertion } => {
            proposed.push(TrustEntry::PasskeyLink { device, cred_id, nonce, assertion });
        }
        TrustAction::Receive(entry) => {
            let id = trust_id(&entry);
            if !draft.trust().holds(&entry) && !deferred.iter().any(|e| trust_id(e) == id) {
                if deferred.len() >= DEFERRED_TRUST_CAP {
                    deferred.remove(0);
                }
                deferred.push(entry);
            }
        }
        TrustAction::AddServer(spec) if draft.is_admin() => {
            let board = input.binding.topic;
            if let Some(key) = draft.identity().map(|k| DeviceKey::from_seed(&k.seed())) {
                if !draft.trust().is_authorized(&spec.device_id) {
                    let grant = key.grant(spec.device_id, Role::Member, input.nonces[0]);
                    draft.add_trust(grant.clone());
                    proposed.push(grant);
                }
                let clock = draft.trust().next_server_clock();
                proposed.push(key.set_server(&board, Some(spec), clock, input.nonces[1]));
            }
        }
        TrustAction::ClearServer if draft.is_admin() && draft.trust().server().is_some() => {
            let board = input.binding.topic;
            if let Some(key) = draft.identity() {
                let clock = draft.trust().next_server_clock();
                proposed.push(key.set_server(&board, None, clock, input.nonces[0]));
            }
        }
        TrustAction::Refresh
        | TrustAction::Revoke(_)
        | TrustAction::Claim { .. }
        | TrustAction::Grant(_)
        | TrustAction::GrantDrop { .. }
        | TrustAction::SetAccess(_)
        | TrustAction::AddServer(_)
        | TrustAction::ClearServer => {}
    }

    for e in deferred.iter().chain(&proposed) {
        draft.add_trust(e.clone());
    }
    deferred.retain(|e| !draft.trust().holds(e));

    let ok = proposed.last().is_some_and(|e| draft.trust().holds(e));
    let proposed_sent = proposed
        .into_iter()
        .filter(|e| draft.trust().holds(e))
        .map(MeshMsg::Trust)
        .collect();
    let changed = draft.trust_entries().len() != initial_len;
    let regranted_devices = if changed {
        draft.trust_entries()[initial_len..]
            .iter()
            .filter_map(|entry| match entry {
                TrustEntry::Grant { device, .. }
                | TrustEntry::GrantDrop { device, .. }
                | TrustEntry::PasskeyLink { device, .. } => Some(*device),
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok(TrustDraftOutcome {
        entries: draft.trust_entries,
        deferred,
        proposed_sent,
        ok,
        rotate,
        changed,
        regranted_devices,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::SyncMsg;

    fn board() -> BoardBinding {
        BoardBinding::legacy([0x42; 32])
    }

    fn v2_board(creator: DeviceId) -> BoardBinding {
        BoardBinding::creator_bound([0x43; 32], creator)
    }

    fn key(seed: u8) -> DeviceKey {
        DeviceKey::from_seed(&[seed; 32])
    }

    fn nonce(n: u8) -> [u8; 16] {
        [n; 16]
    }

    fn sample_sync() -> SyncMsg {
        SyncMsg::Lww {
            path: "a.bin".into(),
            version: 1,
            bytes: b"hello".to_vec(),
        }
    }

    fn sample_hello() -> SyncMsg {
        SyncMsg::Hello {
            versions: Default::default(),
            lww_versions: Default::default(),
        }
    }

    #[test]
    fn ordered_auth_accepts_valid_order_and_rejects_out_of_order_or_duplicate() {
        let founder = key(1);
        let member = key(2);
        let b = board();
        let g = founder.genesis();
        let grant = founder.grant(member.id(), Role::Member, nonce(1));

        let ok = ordered_auth(b, key(1), &[g.clone(), grant.clone()])
            .expect("valid order succeeds");
        assert_eq!(ok.founder(), Some(founder.id()));
        assert!(ok.trust().is_authorized(&member.id()));

        // Out-of-order: grant before genesis must fail.
        let err = ordered_auth(b, key(1), &[grant.clone(), g.clone()]).err().unwrap();
        assert!(err.contains("order"));

        // Duplicate entry must fail.
        let dup = ordered_auth(b, key(1), &[g.clone(), g.clone()]).err().unwrap();
        assert!(dup.contains("order"));
    }

    #[test]
    fn claim_grant_epoch_wrap_writes_held_and_revoke_rotation() {
        let m_key = key(2);
        let b = board();

        let mut founder = AuthSession::with_identity(key(1), b, AuthConfig::browser());
        let mut member = AuthSession::with_identity(key(2), b, AuthConfig::browser());

        // Claim mints epoch 1, marks auth_changed + persist_auth + claimed_marked.
        let claim_fx = founder.claim(None).expect("founder claims");
        assert!(claim_fx.auth_changed);
        assert!(claim_fx.persist_auth);
        assert!(claim_fx.persist_epochs);
        assert!(claim_fx.claimed_marked);
        assert_eq!(founder.mode(), AccessMode::Restricted);
        assert_eq!(founder.epoch_held(), Some(1));
        assert!(!founder.writes_held());
        assert!(founder.take_claim_to_mark());
        assert!(!founder.take_claim_to_mark(), "claim mark consumes once");

        // Member receives claim (flips auth_changed) + unheld epoch 1 (persists, no UI change).
        assert_eq!(claim_fx.send.len(), 2);
        let mut msgs = claim_fx.send.into_iter().map(|(_, m)| m);
        let fx_genesis = member.accept(msgs.next().unwrap(), 1_000);
        assert!(fx_genesis.auth_changed);
        assert!(fx_genesis.persist_auth);
        assert!(!fx_genesis.persist_epochs);
        let fx_epoch = member.accept(msgs.next().unwrap(), 1_000);
        assert!(!fx_epoch.auth_changed);
        assert!(fx_epoch.persist_auth);
        assert!(fx_epoch.persist_epochs);
        assert!(member.locked());
        assert!(!member.me_authorized());
        assert!(!member.can_read());
        assert!(member.writes_held());
        assert!(member.sign_mesh(sample_sync()).is_none());

        // Member requests access -> founder receives request -> auth_changed = true.
        let ask_fx = member.request_access("Alice", 2_000).expect("ask created");
        assert!(ask_fx.auth_changed);
        for (_, msg) in ask_fx.send {
            let fx = founder.accept(msg, 2_100);
            assert!(fx.auth_changed);
            assert_eq!(founder.pending_requests().len(), 1);
            assert_eq!(founder.pending_requests()[0].request.name, "Alice");
        }

        // Founder grants member -> clears inbox, wraps member into epoch 1, signals writes_unheld.
        let grant_fx = founder.grant(m_key.id(), Role::Member, nonce(1)).expect("grant");
        assert!(grant_fx.auth_changed);
        assert!(grant_fx.persist_auth);
        assert!(grant_fx.writes_unheld, "wrapping newcomer triggers full-state broadcast");
        assert!(founder.pending_requests().is_empty());

        // Member accepts grant + wrap announce -> acquires epoch 1, writes_unheld lifts!
        let mut saw_unheld = false;
        let mut saw_cleared_ask = false;
        for (_, msg) in grant_fx.send {
            let fx = member.accept(msg, 3_000);
            saw_unheld |= fx.writes_unheld;
            saw_cleared_ask |= fx.cleared_ask;
        }
        assert!(member.me_authorized());
        assert!(member.can_read());
        assert!(!member.writes_held());
        assert!(saw_unheld);
        assert!(saw_cleared_ask);
        assert!(member.my_request().is_none());

        // Member can now seal content and founder opens & admits it (auth_changed = false).
        let sealed = member.sign_mesh(sample_sync()).expect("member seals");
        assert!(matches!(sealed, MeshMsg::Sealed(_)));
        let open_fx = founder.accept(sealed, 4_000);
        assert!(!open_fx.auth_changed, "content admission does not flip auth_changed");
        assert_eq!(open_fx.admitted_sync.len(), 1);
        assert_eq!(open_fx.admitted_sync[0].1, Some(m_key.id()));

        // Founder revokes member -> rotates to epoch 2 without wrapping member.
        let rev_fx = founder.revoke(m_key.id(), nonce(2)).expect("revoke");
        assert!(rev_fx.auth_changed);
        assert!(rev_fx.persist_auth);
        assert!(rev_fx.persist_epochs);
        assert_eq!(founder.epoch_held(), Some(2));
        for (_, msg) in rev_fx.send {
            let _ = member.accept(msg, 5_000);
        }
        assert!(!member.me_authorized());
        assert!(member.trust().is_revoked(&m_key.id()));
        assert!(!member.can_read());
        assert!(member.writes_held());
        assert!(member.sign_mesh(sample_sync()).is_none());
    }

    #[test]
    fn request_inbox_cap_anti_grinding_and_overflow_clear() {
        let _f_key = key(1);
        let b = board();
        let mut founder = AuthSession::with_identity(key(1), b, AuthConfig::native());
        let _ = founder.claim(None).unwrap();

        // Fill inbox to REQUEST_INBOX_CAP.
        let mut req_keys = Vec::new();
        for i in 0..REQUEST_INBOX_CAP {
            let mut seed = [0u8; 32];
            seed[0] = (i as u8).wrapping_add(10);
            seed[1] = (i >> 8) as u8;
            let k = DeviceKey::from_seed(&seed);
            let req = JoinRequest::create(&k, format!("dev-{i}"));
            let fx = founder.accept(MeshMsg::Request(req), 1_000 + i as u64);
            assert!(fx.auth_changed);
            req_keys.push(k);
        }
        assert_eq!(founder.pending_requests().len(), REQUEST_INBOX_CAP);
        assert!(!founder.inbox_overflow());

        // While full, re-signing an existing entry is refused (prevents safety-code grinding).
        let resign = JoinRequest::create(&req_keys[0], "reground");
        let fx_resign = founder.accept(MeshMsg::Request(resign), 2_000);
        assert!(!fx_resign.auth_changed);
        assert_eq!(founder.pending_requests()[0].request.name, "dev-0");

        // 65th distinct device overflows the inbox and flips auth_changed.
        let extra = DeviceKey::from_seed(&[0xfe; 32]);
        let fx_over = founder.accept(
            MeshMsg::Request(JoinRequest::create(&extra, "overflow")),
            3_000,
        );
        assert!(founder.inbox_overflow());
        assert!(fx_over.auth_changed);
        assert_eq!(founder.pending_requests().len(), REQUEST_INBOX_CAP);
        assert!(founder.make_inbox_overflow(&b.topic).is_some());

        // Sticky while requests remain; clears only once all pending requests are drained.
        let _ = founder.grant(req_keys[0].id(), Role::Member, nonce(1));
        assert!(founder.inbox_overflow(), "overflow stays sticky while inbox is non-empty");
        for (idx, k) in req_keys[1..].iter().enumerate() {
            let _ = founder.grant(k.id(), Role::Member, nonce((idx as u8).wrapping_add(2)));
        }
        assert!(founder.pending_requests().is_empty());
        assert!(!founder.inbox_overflow(), "overflow clears when inbox drains empty");
    }

    #[test]
    fn auth_changed_false_on_duplicate_trust_and_true_on_transitions() {
        let b = board();
        let mut founder = AuthSession::with_identity(key(1), b, AuthConfig::browser());
        let mut observer = AuthSession::with_identity(key(2), b, AuthConfig::browser());

        let claim_fx = founder.claim(None).unwrap();
        let MeshMsg::Trust(genesis_entry) = &claim_fx.send[0].1 else {
            panic!("expected trust genesis");
        };

        // First genesis changes auth state.
        let fx1 = observer.accept(MeshMsg::Trust(genesis_entry.clone()), 100);
        assert!(fx1.auth_changed);
        assert!(fx1.persist_auth);

        // Replay of the exact same genesis must NOT flip auth_changed or persist_auth.
        let fx2 = observer.accept(MeshMsg::Trust(genesis_entry.clone()), 200);
        assert!(!fx2.auth_changed);
        assert!(!fx2.persist_auth);

        // Switching access mode changes auth_changed and triggers writes_unheld for writable peers.
        let sw_fx = founder.set_access(AccessMode::LinkViewer, nonce(3)).unwrap();
        assert!(sw_fx.auth_changed);
        assert!(sw_fx.writes_unheld);
        assert_eq!(founder.mode(), AccessMode::LinkViewer);

        // Observer in LinkViewer is view-only: read requests admitted as read_only_sync, writes dropped.
        let MeshMsg::Trust(access_entry) = &sw_fx.send[0].1 else {
            panic!("expected trust access");
        };
        let fx_mode = observer.accept(MeshMsg::Trust(access_entry.clone()), 300);
        assert!(fx_mode.auth_changed);
        assert!(observer.view_only());
        assert!(!fx_mode.writes_unheld, "view-only peer must not release writes on mode change");
        assert!(observer.sign_mesh(sample_sync()).is_none());
        assert!(observer.sign_mesh(sample_hello()).is_some());
        let img_advert = SyncMsg::StratAdvert { path: "att/pic.png".into(), sv: vec![], reply: true };
        let text_advert = SyncMsg::StratAdvert { path: "x.md".into(), sv: vec![], reply: true };
        let img_delta = SyncMsg::StratDelta { path: "att/pic.png".into(), bytes: vec![1, 2, 3] };
        let signed_img_advert = observer
            .sign_mesh(img_advert)
            .expect("view-only peer must be allowed to sign image StratAdvert");
        assert!(observer.sign_mesh(text_advert).is_none(), "non-image StratAdvert must be dropped");
        assert!(observer.sign_mesh(img_delta).is_none(), "image StratDelta must be dropped");

        let hello_fx = founder.accept(MeshMsg::Sync(sample_hello()), 400);
        assert!(!hello_fx.auth_changed);
        assert!(hello_fx.admitted_sync.is_empty());
        assert_eq!(hello_fx.read_only_sync.len(), 1);

        let advert_fx = founder.accept(signed_img_advert, 401);
        assert!(!advert_fx.auth_changed);
        assert!(advert_fx.admitted_sync.is_empty());
        assert_eq!(advert_fx.read_only_sync.len(), 1);
    }

    #[test]
    fn server_holdback_clamps_link_editor_to_restricted_until_caught_up() {
        let _f_key = key(1);
        let b = board();
        let mut srv = AuthSession::with_identity(key(1), b, AuthConfig::native());
        let _ = srv.set_claimed_hint(true);
        let _ = srv.set_auth_caught_up(false);
        assert_eq!(srv.mode(), AccessMode::Restricted);

        // Even after receiving a genesis + LinkEditor Access entry, stay Restricted while not caught up.
        let mut admin = AuthSession::with_identity(key(2), b, AuthConfig::native());
        let c = admin.claim(None).unwrap();
        let sw = admin.set_access(AccessMode::LinkEditor, nonce(9)).unwrap();
        for (_, m) in c.send.into_iter().chain(sw.send) {
            let _ = srv.accept(m, 100);
        }
        assert_eq!(srv.mode(), AccessMode::Restricted);

        // Catching up lifts the clamp and marks auth_changed.
        let fx = srv.set_auth_caught_up(true);
        assert!(fx.auth_changed);
        assert_eq!(srv.mode(), AccessMode::LinkEditor);
    }

    #[test]
    fn evaluate_trust_action_defers_caps_and_tracks_regrants() {
        let creator = key(1);
        let member = key(2);
        let b = v2_board(creator.id());

        // Receive a Grant before genesis: deferred, not persisted yet.
        let grant = creator.grant(member.id(), Role::Member, nonce(1));
        let out1 = evaluate_trust_action(TrustDraftInput {
            binding: b,
            identity: key(2),
            accepted_entries: &[],
            claimed_hint: false,
            delegation: None,
            deferred: vec![],
            action: TrustAction::Receive(grant.clone()),
            nonces: [nonce(10), nonce(11)],
            allow_dev_urls: false,
        })
        .unwrap();
        assert!(!out1.changed);
        assert_eq!(out1.deferred.len(), 1);
        assert!(out1.regranted_devices.is_empty());

        // Receive creator's BoundGenesis: applies genesis + deferred grant together and records regrant.
        let genesis = creator.bound_genesis(&b.topic, None);
        let out2 = evaluate_trust_action(TrustDraftInput {
            binding: b,
            identity: key(2),
            accepted_entries: &out1.entries,
            claimed_hint: false,
            delegation: None,
            deferred: out1.deferred,
            action: TrustAction::Receive(genesis),
            nonces: [nonce(12), nonce(13)],
            allow_dev_urls: false,
        })
        .unwrap();
        assert!(out2.changed);
        assert!(out2.deferred.is_empty());
        assert_eq!(out2.entries.len(), 2);
        assert_eq!(out2.regranted_devices, vec![member.id()]);

        // Switching to LinkViewer then back to Restricted sets rotate = true.
        let out3 = evaluate_trust_action(TrustDraftInput {
            binding: b,
            identity: key(1),
            accepted_entries: &out2.entries,
            claimed_hint: false,
            delegation: None,
            deferred: vec![],
            action: TrustAction::SetAccess(AccessMode::LinkViewer),
            nonces: [nonce(14), nonce(15)],
            allow_dev_urls: false,
        })
        .unwrap();
        assert!(out3.ok && out3.changed && !out3.rotate);

        let out4 = evaluate_trust_action(TrustDraftInput {
            binding: b,
            identity: key(1),
            accepted_entries: &out3.entries,
            claimed_hint: false,
            delegation: None,
            deferred: vec![],
            action: TrustAction::SetAccess(AccessMode::Restricted),
            nonces: [nonce(16), nonce(17)],
            allow_dev_urls: false,
        })
        .unwrap();
        assert!(out4.ok && out4.changed && out4.rotate);
    }

    #[test]
    fn v2_claim_delegation_enables_delegate_claim_and_clears_after_founder() {
        let creator = key(1);
        let delegate = key(2);
        let b = v2_board(creator.id());

        let mut sess = AuthSession::with_identity(key(2), b, AuthConfig::browser());
        assert!(!sess.can_claim());
        assert!(sess.claim(None).is_none(), "undelegated non-creator cannot claim v2 board");

        let d = creator.delegate_claim(&b.topic, delegate.id(), nonce(77));
        let fx_del = sess.ingest_gossip_delegation(d);
        assert!(fx_del.auth_changed);
        assert!(sess.can_claim());

        let fx_claim = sess.claim(None).expect("delegated device claims v2 board");
        assert!(fx_claim.auth_changed);
        assert!(fx_claim.cleared_delegation);
        assert!(sess.delegation().is_none());
        assert_eq!(sess.founder(), Some(delegate.id()));
    }

    #[test]
    fn auth_changed_tracks_trust_epoch_requests_and_ignores_noops() {
        let b = board();
        let mut owner = AuthSession::with_identity(key(1), b, AuthConfig::browser());
        let mut peer = AuthSession::with_identity(key(2), b, AuthConfig::browser());

        // Unrelated sync on an unlocked board does not set auth_changed.
        assert!(!owner.accept(MeshMsg::Sync(sample_sync()), 100).auth_changed);

        // Claim sets auth_changed; installing the same authoritative trust is a no-op.
        let fx_claim = owner.claim(None).expect("owner claims");
        assert!(fx_claim.auth_changed);
        let entries = owner.trust_entries().to_vec();
        let epochs = owner.epoch_announces().to_vec();
        assert!(!owner.install_authoritative_trust(&entries, epochs.clone(), false).auth_changed);

        // Peer installing authoritative genesis sets auth_changed; repeating it is a no-op.
        assert!(peer.install_authoritative_trust(&entries, vec![], false).auth_changed);
        assert!(!peer.install_authoritative_trust(&entries, vec![], false).auth_changed);

        // Peer requests access (auth_changed); owner receives request (auth_changed).
        let fx_ask = peer.request_access("Bob", 200).expect("peer requests");
        assert!(fx_ask.auth_changed);
        let req1 = match fx_ask.send.into_iter().next().unwrap().1 {
            MeshMsg::Request(r) => r,
            _ => panic!("expected request"),
        };
        assert!(owner.accept(MeshMsg::Request(req1.clone()), 201).auth_changed);
        // Duplicate identical request is a no-op.
        assert!(!owner.accept(MeshMsg::Request(req1), 202).auth_changed);
        // Re-signed request with a new display name sets auth_changed.
        let fx_ask2 = peer.request_access("Bobby", 203).expect("peer re-requests");
        assert!(fx_ask2.auth_changed);
        let req2 = fx_ask2.send.into_iter().next().unwrap().1;
        assert!(owner.accept(req2, 204).auth_changed);
        // Unrelated content on a locked board is a no-op.
        assert!(!owner.accept(MeshMsg::Sync(sample_sync()), 205).auth_changed);

        // Owner grants peer -> auth_changed on both; wrapped epoch -> auth_changed on peer; duplicate epoch -> no-op.
        let fx_grant = owner.grant(key(2).id(), Role::Member, nonce(50)).expect("grant");
        assert!(fx_grant.auth_changed);
        let grant_entries = owner.trust_entries().to_vec();
        let grant_epochs = owner.epoch_announces().to_vec();
        assert!(peer.install_authoritative_trust(&grant_entries, vec![], false).auth_changed);
        assert!(!peer.can_read());
        assert!(peer.install_authoritative_trust(&grant_entries, grant_epochs.clone(), false).auth_changed);
        assert!(peer.can_read());
        assert!(!peer.install_authoritative_trust(&grant_entries, grant_epochs, false).auth_changed);

        // InboxOverflow transitions false -> true once, then no-op.
        assert!(peer.accept(sign_inbox_overflow(&key(1), &b.topic), 300).auth_changed);
        assert!(!peer.accept(sign_inbox_overflow(&key(1), &b.topic), 301).auth_changed);
    }

    #[test]
    fn viewer_reads_restricted_board_and_rogue_writes_are_dropped() {
        let b = board();
        let founder_key = key(1);
        let viewer_key = key(2);
        let mut founder = AuthSession::with_identity(key(1), b, AuthConfig::native());
        let mut viewer = AuthSession::with_identity(key(2), b, AuthConfig::native());

        let claim_fx = founder.claim(None).expect("claim");
        for (_, m) in claim_fx.send {
            viewer.accept(m, 10);
        }
        // Viewer requests access so founder learns its enc key.
        let req = MeshMsg::Request(JoinRequest::create(&viewer_key, "Alice"));
        founder.accept(req, 20);
        // Founder grants Viewer and wraps epoch key.
        let grant_fx = founder.grant(viewer_key.id(), Role::Viewer, nonce(1)).expect("grant viewer");
        for (_, m) in grant_fx.send {
            viewer.accept(m, 30);
        }

        assert_eq!(viewer.my_role(), Some(Role::Viewer));
        assert!(viewer.is_viewer());
        assert!(viewer.view_only());
        assert!(viewer.can_read());
        assert!(!viewer.can_write());
        assert!(!viewer.can_full_write());
        assert_eq!(viewer.write_block(), Some("view-only"));

        // Viewer decrypts Founder's sealed write.
        let founder_write = founder.sign_mesh(sample_sync()).expect("founder seals write");
        let v_fx = viewer.accept(founder_write, 40);
        assert_eq!(v_fx.admitted_sync.len(), 1);
        assert_eq!(v_fx.admitted_sync[0].1, Some(founder_key.id()));

        // Viewer sends sealed signed Hello; Founder admits it as read_only_sync.
        let hello = SyncMsg::Hello { versions: vec![], lww_versions: vec![] };
        let v_hello = viewer.sign_mesh(hello).expect("viewer seals read request");
        let f_fx = founder.accept(v_hello, 50);
        assert!(f_fx.admitted_sync.is_empty());
        assert!(f_fx.drop_sync.is_empty());
        assert_eq!(f_fx.read_only_sync.len(), 1);
        assert_eq!(f_fx.read_only_sync[0].1, Some(viewer_key.id()));

        // Viewer's own sign_local/sign_mesh refuse writes.
        assert!(matches!(viewer.sign_local(sample_sync()), SignLocalOutcome::ViewOnly));
        assert!(viewer.sign_mesh(sample_sync()).is_none());

        // Rogue viewer signs + seals writes directly bypassing sign_mesh -> Founder drops ALL of them.
        let rogue_writes = vec![
            SyncMsg::TextDelta { path: "a.txt".into(), ops: vec![], vv: vec![], origin: None },
            SyncMsg::Lww { path: "b.bin".into(), version: 1, bytes: vec![1, 2] },
            SyncMsg::Delete { path: "a.txt".into(), ids: vec![], seen: vec![], origin: None, vv: vec![], version: 1 },
            SyncMsg::WalFrames { path: "log.wal".into(), frames: vec![] },
            SyncMsg::Record { path: "r.json".into(), fields: vec![] },
        ];
        for msg in rogue_writes {
            let signed = MeshMsg::SignedSync(viewer_key.sign_write(postcard::to_allocvec(&msg).unwrap()));
            let sealed = viewer.epochs.as_ref().unwrap().seal(&signed, viewer.trust()).expect("seal");
            let fx = founder.accept(sealed, 60);
            assert!(fx.admitted_sync.is_empty(), "viewer write must not be admitted");
            assert!(fx.drop_sync.is_empty(), "viewer write must not land in drop_sync");
            assert!(fx.read_only_sync.is_empty(), "viewer write must not land in read_only_sync");
        }
    }

    #[test]
    fn drop_role_enforces_prefix_and_rejects_reads_and_deletes() {
        let b = board();
        let bob_key = key(3);
        let mut founder = AuthSession::with_identity(key(1), b, AuthConfig::native());
        let mut bob = AuthSession::with_identity(key(3), b, AuthConfig::native());

        let claim_fx = founder.claim(None).expect("claim");
        for (_, m) in claim_fx.send {
            bob.accept(m, 10);
        }
        let req = MeshMsg::Request(JoinRequest::create(&bob_key, "Bob"));
        founder.accept(req, 20);

        // Granting Role::Drop via plain grant() or invalid prefix fails closed.
        assert!(founder.prepare_grant(bob_key.id(), Role::Drop, nonce(1)).is_none());
        assert!(founder.prepare_grant_drop(bob_key.id(), "../escape/".into(), nonce(2)).is_none());

        let grant_fx = founder.grant_drop(bob_key.id(), "drop-bob/".into(), nonce(3)).expect("grant_drop");
        for (_, m) in grant_fx.send {
            bob.accept(m, 30);
        }

        assert_eq!(bob.my_role(), Some(Role::Drop));
        assert_eq!(bob.my_drop_prefix(), Some("drop-bob/"));
        assert!(bob.is_drop());
        assert!(!bob.can_read());
        assert!(bob.can_write());
        assert!(!bob.can_full_write());
        assert!(!bob.view_only());

        // Allowed writes under drop-bob/ sign+seal and land in Founder's drop_sync.
        let ok_text = SyncMsg::TextDelta { path: "drop-bob/a.txt".into(), ops: vec![], vv: vec![], origin: None };
        let ok_lww = SyncMsg::Lww { path: "drop-bob/b.bin".into(), version: 1, bytes: vec![7] };
        for msg in [ok_text, ok_lww] {
            let sealed = bob.sign_mesh(msg).expect("bob seals allowed drop write");
            let fx = founder.accept(sealed, 40);
            assert!(fx.admitted_sync.is_empty());
            assert!(fx.read_only_sync.is_empty());
            assert_eq!(fx.drop_sync.len(), 1);
            assert_eq!(fx.drop_sync[0].1, bob_key.id());
        }

        // Bob's own sign_mesh / sign_local refuse out-of-prefix, deletes, and read requests.
        let disallowed = vec![
            SyncMsg::Delete { path: "drop-bob/a.txt".into(), ids: vec![], seen: vec![], origin: None, vv: vec![], version: 1 },
            SyncMsg::Lww { path: "other/a.txt".into(), version: 1, bytes: vec![1] },
            SyncMsg::Lww { path: "drop-bob/../secret.txt".into(), version: 1, bytes: vec![1] },
            SyncMsg::Hello { versions: vec![], lww_versions: vec![] },
            SyncMsg::Resync { path: "drop-bob/a.txt".into() },
        ];
        for msg in disallowed {
            let raw = postcard::to_allocvec(&msg).unwrap();
            assert!(bob.sign_mesh(postcard::from_bytes(&raw).unwrap()).is_none());
            assert!(matches!(
                bob.sign_local(postcard::from_bytes(&raw).unwrap()),
                SignLocalOutcome::Unavailable
            ));
            // Even if rogue Bob bypasses sign_mesh and signs+seals directly, Founder drops it.
            let signed = MeshMsg::SignedSync(bob_key.sign_write(raw));
            let sealed = bob.epochs.as_ref().unwrap().seal(&signed, bob.trust()).expect("seal");
            let fx = founder.accept(sealed, 50);
            assert!(fx.admitted_sync.is_empty());
            assert!(fx.drop_sync.is_empty());
            assert!(fx.read_only_sync.is_empty());
        }
    }
}
