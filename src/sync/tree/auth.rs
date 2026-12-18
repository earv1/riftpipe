use std::path::Path;

use riftpipe_core::security::epoch::{
    board_mode, AccessMode, EpochAnnounce, EpochBook, Ingested,
};
use riftpipe_core::security::identity::{
    BoardBinding, ClaimDelegation, DeviceKey, Role, TrustEntry, TrustLog,
};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::recovery::{RecoveryState, RevokeIntent};
use riftpipe_core::sync::{sign_inbox_overflow, MeshMsg, SyncMsg};

use crate::security::auth_store;
use crate::sync::control::{clean_name, is_canonical_name, NAME_MAX_BYTES};
use crate::sync::recovery;

use super::fs_watch::now_ms;
use super::TreePeer;

/// Most verified join requests a peer keeps waiting (one per device); later ones
/// are ignored with a one-time warning, so a link-holder can't grow it unbounded.
pub const REQUEST_INBOX_CAP: usize = 64;

/// A verified join request waiting in the list, with its safety code computed
/// once on arrival (the state snapshot is rebuilt every second).
#[derive(Clone, Debug)]
pub struct PendingRequest {
    pub request: JoinRequest,
    pub safety: String,
}

/// Outcome of [`TreePeer::restore_auth`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthRestore {
    /// Not restricted, no identity, or no board bound: nothing persists.
    Skipped,
    /// No persisted state for this board.
    Absent,
    /// Restored this many trust entries / epoch announces (as stored).
    Restored { trust: usize, epochs: usize },
    /// A file exists but was rejected whole (corrupt, edited, other board/device) — nothing applied.
    Rejected(String),
}

/// Outcome of [`TreePeer::access_at_startup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupAccess {
    /// The board had no stored setting: an `Access` entry moved the dial.
    Set,
    /// Already in that mode.
    Unchanged,
    /// The board holds a different stored setting, which stays.
    Kept(AccessMode),
}

/// Outcome of [`TreePeer::grant_at_startup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupGrant {
    Granted,
    AlreadyAuthorized,
    Revoked,
    NoIdentity,
}

pub(super) fn hex32(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(super) fn role_str(r: Role) -> &'static str {
    match r {
        Role::Admin => "admin",
        Role::Member => "member",
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RevokeStop {
    AfterIntent,
    AuthWrite,
    AfterAuth,
    AfterRefresh,
}

impl TreePeer {
    /// Enable device-linking auth: sign our writes with `key`, and — when
    /// `restricted` — gate the board: content is sealed under epoch keys only
    /// wrapped devices can open, and writes must be signed by an authorized
    /// device. Open mode (the default) leaves both off.
    pub fn set_identity(&mut self, key: DeviceKey, restricted: bool) {
        self.claimed_hint = restricted;
        self.epochs = Some(EpochBook::new(&key));
        self.my_request = Some(JoinRequest::create(&key, "cli"));
        self.syncer.set_agent(riftpipe_core::security::provenance::device_agent(&key.id(), rand::random::<u64>()));
        self.identity = Some(key);
    }

    /// How this peer gates reads/writes: the general-access dial (see
    /// `riftpipe_core::security::epoch::board_mode`).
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

    /// Server-mode pre-seed catch-up flag. While `false`, outgoing `AuthComplete` is
    /// suppressed and a claimed board will not fall back to `LinkEditor`.
    pub fn set_auth_caught_up(&mut self, caught_up: bool) {
        self.server_auth_caught_up = caught_up;
    }

    /// Whether this peer's auth state is caught up enough to emit `AuthComplete`.
    pub fn is_auth_caught_up(&self) -> bool {
        self.server_auth_caught_up
    }

    /// Hint that this board is claimed before its `TrustLog` arrives.
    pub fn set_claimed_hint(&mut self, claimed: bool) {
        self.claimed_hint = claimed;
    }

    /// Current verified `TrustLog`.
    pub fn trust_log(&self) -> &TrustLog {
        &self.trust
    }

    /// Applied `TrustEntry` list held for catch-up and bundle persistence.
    pub fn trust_entries(&self) -> &[TrustEntry] {
        &self.trust_entries
    }

    /// Accepted `EpochAnnounce` list held for catch-up and bundle persistence.
    pub fn epoch_announces(&self) -> &[EpochAnnounce] {
        self.epochs.as_ref().map_or(&[], EpochBook::announces)
    }

    /// Whether the join-request inbox has overflowed.
    pub fn inbox_overflow(&self) -> bool {
        self.inbox_overflow
    }

    /// Sign a `MeshMsg::InboxOverflow` notice for `board` when `inbox_overflow` is set
    /// and this peer holds a `DeviceKey`.
    pub fn make_inbox_overflow(&self, board: &[u8; 32]) -> Option<MeshMsg> {
        if !self.inbox_overflow || self.recovery_auth_blocked {
            return None;
        }
        let key = self.identity.as_ref()?;
        Some(sign_inbox_overflow(key, board))
    }

    /// Seq of the latest epoch this peer has seen announced (held or not).
    pub fn epoch_known(&self) -> Option<u64> {
        self.epochs.as_ref()?.latest_known_seq()
    }

    /// Seq of the latest epoch this peer holds the key for.
    pub fn epoch_held(&self) -> Option<u64> {
        self.epochs.as_ref()?.latest_held_seq()
    }

    /// Bind this tree to mesh board `binding` (topic + optional creator): the trust log, so
    /// `BoundGenesis` and passkey links made for it verify ([`TrustLog::set_board`]), and the
    /// durable records (`<dir>/.riftpipe-sync/<hex board>/`). Call before [`seed`](Self::seed).
    pub fn set_board(&mut self, binding: BoardBinding) {
        self.binding = Some(binding);
        self.trust.set_board(binding);
        for e in self.trust.take_newly_applied() {
            self.store_trust(e);
        }
        self.board = Some(binding.topic);
    }

    /// Sign the appropriate genesis entry for this peer's bound board (`BoundGenesis` when
    /// creator-bound, `Genesis` when legacy). `None` if no identity or board binding is set.
    pub fn make_genesis(&self, delegation: Option<ClaimDelegation>) -> Option<TrustEntry> {
        let key = self.identity.as_ref()?;
        let binding = self.binding?;
        if binding.creator.is_some() {
            Some(key.bound_genesis(&binding.topic, delegation))
        } else {
            Some(key.genesis())
        }
    }

    /// This device's id, if an identity is set.
    pub fn device_id(&self) -> Option<[u8; 32]> {
        self.identity.as_ref().map(|k| k.id())
    }

    /// Re-sign our join request with display name `name` (`--name`; cleaned of
    /// control characters and capped). No-op without an identity.
    pub fn set_request_name(&mut self, name: &str) {
        if let Some(key) = &self.identity {
            self.my_request = Some(JoinRequest::create(key, clean_name(name)));
        }
    }

    /// Our signed join request (`Some` iff an identity is set).
    pub fn my_request(&self) -> Option<&JoinRequest> {
        self.my_request.as_ref()
    }

    /// Verified requests waiting for approval (one per not-yet-authorized device).
    pub fn pending_requests(&self) -> &[PendingRequest] {
        &self.requests
    }

    /// The board's authorized devices and their roles, sorted by id.
    pub fn members(&self) -> Vec<([u8; 32], Role)> {
        self.trust.devices()
    }

    /// The board's founder (the genesis signer), once the trust log has a genesis.
    pub fn founder(&self) -> Option<[u8; 32]> {
        self.trust.founder()
    }

    /// Restore this board's persisted trust log + accepted epoch announces
    /// (`auth_store`): trust entries first, then announces (accepted only once
    /// their signer is a known Admin), re-opening this device's own wraps. Call
    /// after [`set_identity`](Self::set_identity) and [`set_board`](Self::set_board),
    /// before `startup`.
    pub fn restore_auth(&mut self, dir: &Path) -> AuthRestore {
        let loaded = {
            let (Some(key), Some(board)) = (self.identity.as_ref(), self.board) else {
                return AuthRestore::Skipped;
            };
            let path = auth_store::auth_path(dir, &board);
            auth_store::load(&path, &board, key)
        };
        match loaded {
            auth_store::Loaded::Absent => AuthRestore::Absent,
            auth_store::Loaded::Corrupt(why) => AuthRestore::Rejected(why),
            auth_store::Loaded::Found(s) => {
                let (trust, epochs) = (s.trust.len(), s.epochs.len());
                for entry in s.trust {
                    self.add_trust(entry);
                }
                if let Some(book) = self.epochs.as_mut() {
                    for a in s.epochs {
                        let _ = book.ingest(a, &self.trust);
                    }
                    let _ = book.retry_pending(&self.trust);
                }
                self.auth_saved = self.auth_counts();
                AuthRestore::Restored { trust, epochs }
            }
        }
    }

    /// (trust entries, accepted epoch announces) held right now.
    fn auth_counts(&self) -> (usize, usize) {
        (self.trust_entries.len(), self.epochs.as_ref().map_or(0, |b| b.announces().len()))
    }

    /// Host only: after each auth.state save, raise the high-water mark kept in
    /// `<dir>/.riftpipe-host` to the saved item count, so a resume refuses an older
    /// copy of auth.state (`mesh::check_restricted_resume`).
    pub fn track_auth_mark(&mut self) {
        self.auth_mark = true;
    }

    /// Write our trust log (plus `extra`, not applied yet) and accepted announces to
    /// auth.state (read-union-write, see `auth_store`), then raise the host's
    /// high-water mark. `None` when this peer persists nothing (not restricted, no
    /// identity, or no board bound). A failed mark raise is only reported: the
    /// state itself is on disk.
    fn write_auth(&self, dir: &Path, extra: Option<&TrustEntry>) -> Option<std::io::Result<()>> {
        let (Some(key), Some(board), Some(book)) = (self.identity.as_ref(), self.board, self.epochs.as_ref()) else {
            return None;
        };
        let path = auth_store::auth_path(dir, &board);
        let trust: Vec<TrustEntry> = self.trust_entries.iter().chain(extra).cloned().collect();
        let saved = match auth_store::save(&path, &board, key, &trust, book.announces()) {
            Ok(n) => n,
            Err(e) => return Some(Err(e)),
        };
        if self.auth_mark {
            if let Err(e) = crate::sync::mesh::raise_auth_mark(dir, saved) {
                eprintln!("[auth] recording the auth.state high-water mark in {}/.riftpipe-host failed: {e}", dir.display());
            }
        }
        Some(Ok(()))
    }

    /// Persist the trust log + accepted epoch announces (read-union-write, see
    /// `auth_store`) when they changed since the last save. Restricted peers with
    /// an identity and a bound board only. A failure is reported once and retried
    /// on the next call (the mesh driver also calls this every second).
    pub fn save_auth(&mut self, dir: &Path) {
        if self.recovery_auth_blocked {
            return;
        }
        let now = self.auth_counts();
        if now == self.auth_saved {
            return;
        }
        match self.write_auth(dir, None) {
            None => {}
            Some(Ok(())) => {
                if self.late_lock.is_some() {
                    if let Err(e) = self.drop_regranted_cuts(dir) {
                        eprintln!("[provenance] recording durable re-grants under {}: {e} — retrying", dir.display());
                        return;
                    }
                }
                self.auth_saved = now;
                if std::mem::take(&mut self.auth_save_failing) {
                    eprintln!("[auth] the trust log + epochs are persisted again");
                }
            }
            Some(Err(e)) => {
                let first_failure = !self.auth_save_failing;
                self.auth_save_failing = true;
                if first_failure {
                    eprintln!(
                        "[auth] persisting the trust log + epochs under {} failed: {e} — changes since the last save \
                         would be lost on a restart; retrying",
                        dir.display()
                    );
                }
            }
        }
    }

    /// A founder's `--grant`: skipped when the log already knows the device, so a
    /// restart never re-authorizes a device revoked live (re-authorize it on the
    /// running board with `riftpipe grant`).
    pub fn grant_at_startup(&mut self, id: [u8; 32]) -> StartupGrant {
        if self.trust.is_revoked(&id) {
            return StartupGrant::Revoked;
        }
        if self.trust.is_authorized(&id) {
            return StartupGrant::AlreadyAuthorized;
        }
        let Some(key) = self.identity.as_ref() else { return StartupGrant::NoIdentity };
        let entry = key.grant(id, Role::Member, rand::random::<[u8; 16]>());
        self.add_trust(entry);
        StartupGrant::Granted
    }

    /// Is this device in the trust log?
    pub(crate) fn me_authorized(&self) -> bool {
        self.device_id().is_some_and(|id| self.trust.is_authorized(&id))
    }

    /// A link-holder on an Anyone-with-link Viewer board that isn't a member: it reads,
    /// but its writes are never sent (nobody would accept them).
    pub(super) fn view_only(&self) -> bool {
        self.mode() == AccessMode::LinkViewer && !self.me_authorized()
    }

    /// Why this peer's local edits reach nobody right now, or `None` when they go out (as soon as
    /// a neighbor is up): `"view-only"` (a link viewer, not a member: `sign_local` drops them),
    /// `"not-approved"` (a board that takes only members' writes and this device isn't one: peers
    /// drop them), `"no-key"` (a sealed board whose current epoch key this device doesn't hold:
    /// `sign_local` holds them). Written to `.riftpipe-sync.json` as `blocked`.
    pub fn write_block(&self) -> Option<&'static str> {
        if self.recovery_auth_blocked {
            return Some("recovery-storage");
        }
        if self.view_only() {
            return Some("view-only");
        }
        let mode = self.mode();
        if mode.requires_signed_writes() && !self.me_authorized() {
            return Some("not-approved");
        }
        if mode.seals_content() && !self.epochs.as_ref().is_some_and(|b| b.can_seal(&self.trust)) {
            return Some("no-key");
        }
        None
    }

    /// The dial moved since we last acted on it: log it once and return true.
    fn note_mode_change(&mut self) -> bool {
        let m = self.mode();
        if m == self.last_mode {
            return false;
        }
        self.last_mode = m;
        eprintln!("[access] board access is now {} ({})", m.as_str(), m.describe());
        true
    }

    /// Ingest a trust-log entry (idempotent) and remember it for neighbor
    /// catch-up once it applies (an entry still waiting for its signer is neither
    /// persisted nor re-sent — the log buffers it, capped, and it is stored when it
    /// applies); a now-authorized device leaves the request list. Returns whether
    /// the log now holds it.
    pub fn add_trust(&mut self, entry: TrustEntry) -> bool {
        // An equivalent of an entry already applied (a passkey link re-sent with the
        // other valid ECDSA signature) is nothing new: don't store or re-send it.
        if self.trust.holds(&entry) {
            return true;
        }
        let ok = self.trust.apply(entry.clone());
        if ok {
            self.store_trust(entry);
        }
        for e in self.trust.take_newly_applied() {
            self.store_trust(e);
        }
        let had_requests = !self.requests.is_empty();
        let trust = &self.trust;
        let received_ms = &mut self.request_received_ms;
        self.requests.retain(|r| {
            let keep = !trust.is_authorized(&r.request.device_id);
            if !keep {
                received_ms.remove(&r.request.device_id);
            }
            keep
        });
        if had_requests && self.requests.is_empty() {
            self.inbox_overflow = false;
        }
        ok
    }

    /// Remember an applied trust entry for catch-up and persistence (deduped).
    fn store_trust(&mut self, entry: TrustEntry) {
        let id = *blake3::hash(&postcard::to_allocvec(&entry).unwrap_or_default()).as_bytes();
        if self.trust_seen.insert(id) {
            self.trust_entries.push(entry);
        }
    }

    /// The access setting this board's trust log holds, if any `Access` entry won.
    pub fn access_setting(&self) -> Option<AccessMode> {
        self.trust.access()
    }

    /// `connect --accept --access <mode>`: move the dial only on a board with no stored
    /// setting — like `--restricted`, a startup flag never overrides one changed live
    /// (`riftpipe access <dir> <mode>`), so a restart can't silently reopen a board.
    pub fn access_at_startup(&mut self, mode: AccessMode, dir: &Path) -> StartupAccess {
        match self.trust.access() {
            Some(stored) if stored != mode => StartupAccess::Kept(stored),
            Some(_) => StartupAccess::Unchanged,
            None if self.mode() == mode => StartupAccess::Unchanged,
            None => {
                let _ = self.set_access(mode, dir); // goes out with the catch-up (trust log + announces)
                StartupAccess::Set
            }
        }
    }

    /// Repair for a member that missed an `Access` entry (see `AccessResend`): `signed`
    /// is content an authorized peer sent in another mode's format than ours (unsealed
    /// while we're Restricted, or sealed while we're not). Re-sends our winning entry.
    pub(super) fn access_repair(&mut self, signed: &MeshMsg) -> Vec<MeshMsg> {
        let MeshMsg::SignedSync(sw) = signed else { return Vec::new() };
        let Some(author) = sw.author_verified() else { return Vec::new() };
        let me = self.device_id();
        match self.access_resend.due(&author, me, &self.trust, now_ms()) {
            Some(entry) => {
                eprintln!(
                    "[access] {} still writes in another access mode's format — re-sending the board's access setting",
                    hex32(&author)
                );
                vec![MeshMsg::Trust(entry)]
            }
            None => Vec::new(),
        }
    }

    /// The auth state to catch a new neighbor up (gossip is ephemeral, so a late
    /// joiner must be re-sent it): every trust entry, then every accepted epoch
    /// announce — trust first, so the announces' signers are known Admins.
    pub(crate) fn auth_catchup(&self) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        let trust = self.trust_entries.iter().cloned().map(MeshMsg::Trust);
        let epochs = self.epochs.iter().flat_map(|b| b.announces().iter().cloned().map(MeshMsg::Epoch));
        trust.chain(epochs).collect()
    }

    /// Admin repair for lost auth state (see `AuthResend`): a wrapped member that
    /// still asks gets our trust log and the latest epoch's announces again.
    pub(crate) fn auth_resend(&mut self, requester: [u8; 32]) -> Vec<MeshMsg> {
        let (Some(me), Some(book)) = (self.device_id(), self.epochs.as_ref()) else { return Vec::new() };
        if !self.auth_resend.due(&requester, &me, &self.trust, book, now_ms()) {
            return Vec::new();
        }
        eprintln!("[auth] re-sending the trust log + current epoch to {} (it still asks)", hex32(&requester));
        let trust = self.trust_entries.iter().cloned().map(MeshMsg::Trust);
        trust.chain(book.latest_announces().into_iter().map(MeshMsg::Epoch)).collect()
    }

    /// Our signed join request, while we can't read or write the board (a claimed board in a
    /// gated mode, and not holding the latest epoch key) — broadcast to the whole swarm so an
    /// Admin (maybe not a direct neighbor) can wrap us in once we're granted. On a Viewer board
    /// this is how a link-holder with an identity asks to edit.
    pub(crate) fn read_request(&self) -> Option<MeshMsg> {
        if self.recovery_auth_blocked {
            return None;
        }
        if self.mode() == AccessMode::LinkEditor || self.epochs.as_ref().is_some_and(|b| b.holds_latest()) {
            return None;
        }
        self.my_request.clone().map(MeshMsg::Request)
    }

    /// Session start (after `seed`): a restricted founder mints epoch 1. The
    /// announces stay in the book and reach peers via `auth_catchup`.
    pub(crate) fn startup(&mut self) -> Vec<MeshMsg> {
        self.last_mode = self.mode();
        self.maintenance()
    }

    /// Wrap an outgoing write for the mesh: a `SignedSync` if we have an
    /// identity, else a plain `Sync` (open mode) — then, on a restricted board,
    /// sealed under the current epoch. `None` when restricted and we hold no epoch
    /// key yet (the edit stays in the syncer and goes out with our full state once
    /// we're wrapped in), and for anything but a read request while view-only.
    pub(crate) fn sign_mesh(&self, msg: SyncMsg) -> Option<MeshMsg> {
        if self.recovery_auth_blocked {
            return None;
        }
        let msg = self.publishable(msg)?;
        if self.view_only() && !msg.is_read_request() {
            return None;
        }
        let signed = match &self.identity {
            Some(key) => {
                let payload = postcard::to_allocvec(&msg).unwrap_or_default();
                MeshMsg::SignedSync(key.sign_write(payload))
            }
            None => MeshMsg::Sync(msg),
        };
        if self.mode().seals_content() {
            self.epochs.as_ref()?.seal(&signed, &self.trust)
        } else {
            Some(signed)
        }
    }

    /// [`sign_mesh`](Self::sign_mesh) for a LOCAL edit: when it can't go out (restricted,
    /// and no epoch key yet, or the epoch we hold isn't the latest one / still wraps
    /// a revoked device — see `EpochBook::can_seal`), say
    /// so once — the edit stays in the syncer and goes out with our full state when
    /// a (new) epoch key arrives.
    pub(crate) fn sign_local(&mut self, msg: SyncMsg) -> Option<MeshMsg> {
        if self.view_only() {
            if !std::mem::replace(&mut self.warned_view_only, true) {
                eprintln!("[access] this board is view-only for this device (anyone with the link can view; only members edit) — local edits stay on this machine; ask an admin to approve this device to edit");
            }
            return None;
        }
        let out = self.sign_mesh(msg);
        if out.is_some() || !self.mode().seals_content() {
            return out;
        }
        if self.epoch_held().is_none() {
            if !self.warned_keyless {
                self.warned_keyless = true;
                eprintln!(
                    "[epoch] no read key yet — local edits are held until an admin wraps this device in (is the board --restricted?)"
                );
            }
        } else if self.stale_epoch_reported.insert(self.epoch_held().unwrap_or(0)) {
            eprintln!("[epoch] local edits are held until this device holds the current epoch key (a device was removed, or our wrap for a new epoch is still coming)");
        }
        out
    }

    /// A signed join request arrived: teach the epoch book the device's wrap key
    /// (an already-granted device gets wrapped in by `maintenance`), and — if the
    /// device isn't authorized yet — keep it in the request list (one entry per
    /// device, capped at [`REQUEST_INBOX_CAP`]) and report it.
    pub(super) fn ingest_request(&mut self, req: JoinRequest, dir: &Path) {
        let Some(book) = self.epochs.as_mut() else { return };
        // Byte cap + canonical form first: an oversized name costs nothing, and
        // the displayed name is exactly the signed one (see `is_canonical_name`).
        if !is_canonical_name(&req.name) {
            if !self.warned_bad_name {
                self.warned_bad_name = true;
                eprintln!(
                    "[auth] ignoring a join request whose name isn't canonical (over {NAME_MAX_BYTES} bytes, \
                     untrimmed, or with control/format characters) — device {}",
                    hex32(&req.device_id)
                );
            }
            return;
        }
        if !book.learn_request(&req) {
            return;
        }
        if self.trust.is_authorized(&req.device_id) || Some(req.device_id) == self.device_id() {
            return;
        }
        let full = self.requests.len() >= REQUEST_INBOX_CAP;
        if let Some(i) = self.requests.iter().position(|r| r.request.device_id == req.device_id) {
            let old = &self.requests[i].request;
            // While full, an entry can't be re-signed either: that would let a
            // device already in a full list re-grind its safety code to match a
            // request that was dropped.
            if (old.name != req.name || old.enc_pub != req.enc_pub) && !full {
                let pending = PendingRequest { safety: req.safety_code(), request: req };
                self.report_request(&pending, dir);
                self.requests[i] = pending;
                self.request_received_ms.entry(self.requests[i].request.device_id).or_insert_with(now_ms);
            }
            return;
        }
        if full {
            self.inbox_overflow = true;
            if !self.warned_inbox_full {
                self.warned_inbox_full = true;
                eprintln!(
                    "[auth] request inbox full ({REQUEST_INBOX_CAP}) — ignoring new requests; \
                     approve by device id from now on (safety codes can't be trusted to pick one)"
                );
            }
            return;
        }
        let dev = req.device_id;
        let pending = PendingRequest { safety: req.safety_code(), request: req };
        self.report_request(&pending, dir);
        self.request_received_ms.insert(dev, now_ms());
        self.requests.push(pending);
    }

    /// The `access-request` breadcrumb, plus how to approve it when we're an Admin.
    fn report_request(&self, pending: &PendingRequest, dir: &Path) {
        let (req, safety) = (&pending.request, &pending.safety);
        let name = serde_json::to_string(&clean_name(&req.name)).unwrap_or_default();
        eprintln!("[auth] access-request device={} safety={safety} name={name}", hex32(&req.device_id));
        let admin = self.device_id().is_some_and(|me| self.trust.role(&me) == Some(Role::Admin));
        if admin {
            eprintln!("[auth]   approve with: riftpipe approve {} {}", dir.display(), safety.replace(' ', ""));
            if self.mode() == AccessMode::LinkViewer {
                eprintln!("[auth]   (approving publishes any edits it made while view-only)");
            }
        }
    }

    /// The trust log changed: announces deferred for an unknown signer may now
    /// apply, an Admin may need to rotate (a revoke) or wrap (a grant), and the
    /// access dial may have moved.
    /// `was_held`: writes were held ([`writes_held`](Self::writes_held)) before the change.
    pub(super) fn after_trust_change(&mut self, dir: &Path, was_held: bool) -> Vec<MeshMsg> {
        let changed = self.note_mode_change();
        let mut out = match self.epochs.as_mut() {
            Some(book) => {
                let ing = book.retry_pending(&self.trust);
                self.epoch_followups(ing, dir, was_held)
            }
            None => Vec::new(),
        };
        // The dial moved: our whole tree, wrapped for the new mode — newly admitted readers
        // catch up at once, and peers that missed the switch are repaired.
        if changed && !self.view_only() {
            out.extend(self.sealed_full_state());
        }
        out
    }

    /// Are our writes held back right now (restricted, and `EpochBook::can_seal`
    /// says no: no key, the epoch we hold isn't the latest, or it still wraps a
    /// revoked device — or view-only on a Viewer board)?
    pub(super) fn writes_held(&self) -> bool {
        (self.mode().seals_content() && !self.epochs.as_ref().is_some_and(|b| b.can_seal(&self.trust))) || self.view_only()
    }

    /// Act on what accepting announce(s) changed: report an epoch we're not wrapped
    /// into, apply content that was parked for a newly-held key, broadcast our full
    /// state on any newly-held key (it carries edits held back while keyless or
    /// while our latest epoch still wrapped a revoked device), then run Admin
    /// maintenance.
    pub(super) fn epoch_followups(&mut self, ing: Ingested, dir: &Path, was_held: bool) -> Vec<MeshMsg> {
        let mut out = Vec::new();
        if let Some(seq) = ing.unheld {
            eprintln!("[epoch] no key for epoch {seq} — this device is not wrapped in (revoked, or not yet approved)");
        }
        if let Some(seq) = ing.held {
            eprintln!("[epoch] holding epoch {seq} — new content is sealed under it");
        }
        for m in ing.released {
            out.extend(self.apply_content(m, dir).swarm);
        }
        if ing.gained_first_key {
            let n = self.epoch_held().unwrap_or(0);
            eprintln!("[epoch] read key acquired (epoch {n})");
        }
        // Writes held back go out once the hold lifts: a newly-held epoch (edits
        // made while keyless, or between a revoke and its rotation), or a trust
        // change without a new key (e.g. the revoked device was re-granted).
        if ing.held.is_some() || (was_held && !self.writes_held()) {
            out.extend(self.sealed_full_state());
        }
        out.extend(self.maintenance());
        out
    }

    /// Admin housekeeping on a claimed board, any access mode (see
    /// `EpochBook::maintain`): mint epoch 1 as founder, rotate away from a revoked
    /// device, add-wrap newly authorized devices. After an add-wrap our full state goes
    /// out (sealed on a restricted board), so the newcomer catches up.
    pub(crate) fn maintenance(&mut self) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked || self.trust.founder().is_none() {
            return Vec::new();
        }
        let (Some(key), Some(book)) = (self.identity.as_ref(), self.epochs.as_mut()) else {
            return Vec::new();
        };
        let m = book.maintain(key, &self.trust);
        if let Some((seq, n)) = m.rotated {
            eprintln!("[epoch] rotated to epoch {seq} — {n} device(s) wrapped in");
        }
        if m.added > 0 {
            eprintln!("[epoch] wrapped the current epoch to {} more device(s)", m.added);
        }
        let mut out: Vec<MeshMsg> = m.announces.into_iter().map(MeshMsg::Epoch).collect();
        if m.added > 0 {
            out.extend(self.sealed_full_state());
        }
        out
    }

    /// Our whole tree, wrapped for the wire (sealed on a restricted board; nothing while view-only).
    fn sealed_full_state(&self) -> Vec<MeshMsg> {
        self.full_state().into_iter().filter_map(|s| self.sign_mesh(s)).collect()
    }

    /// Admin action on a live board: sign a `Revoke` for `id`, apply it, and run
    /// the follow-ups (on a restricted board: rotate to a new epoch the revoked
    /// device isn't wrapped into). Returns everything to broadcast.
    pub(crate) fn revoke_device(&mut self, id: [u8; 32], dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return self.retry_revokes(dir); // do not sign a second entry after uncertain preparation
        }
        let entry = {
            let Some(key) = self.identity.as_ref() else {
                eprintln!("[auth] revoke ignored: no device identity (not --restricted)");
                return Vec::new();
            };
            if self.trust.role(&key.id()) != Some(Role::Admin) {
                eprintln!("[auth] revoke ignored: this device is not an Admin");
                return Vec::new();
            }
            if self.trust.founder() == Some(id) {
                eprintln!("[auth] revoke ignored: the founder can't be revoked");
                return Vec::new();
            }
            key.revoke(id, rand::random::<[u8; 16]>())
        };
        if let Err(e) = self.prepare_revoke(dir, RevokeIntent::new(entry, self.syncer.snapshot_revoked(id))) {
            eprintln!("[auth] revoke of {} not confirmed: {e} — nothing was sent", hex32(&id));
            return Vec::new();
        }
        #[cfg(test)]
        if self.stop_revoke_at(RevokeStop::AfterIntent) {
            return Vec::new();
        }
        self.retry_revokes(dir)
    }

    /// Claim an unclaimed board as its creator (`claim` / `claim --force`): signs
    /// `BoundGenesis { delegation: None }` (or legacy `Genesis`), enables high-water
    /// auth-mark tracking, mints epoch 1, and persists `auth.state` + `auth_mark`.
    pub fn claim_self(&mut self, dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked || self.trust.founder().is_some() {
            return Vec::new();
        }
        let Some(genesis) = self.make_genesis(None) else {
            return Vec::new();
        };
        if !self.add_trust(genesis.clone()) {
            return Vec::new();
        }
        self.track_auth_mark();
        let mut out = vec![MeshMsg::Trust(genesis)];
        out.extend(self.startup());
        self.save_auth(dir);
        out
    }

    fn prepare_revoke(&mut self, dir: &Path, intent: RevokeIntent) -> std::io::Result<()> {
        let Some(binding) = self.binding else {
            return Err(recovery::storage_error("no board bound for revoke recovery"));
        };
        let board = binding.topic;
        self.lock_mesh_tree(dir)?;
        self.lock_late(dir)?;
        self.save_auth(dir);
        if self.auth_counts() != self.auth_saved {
            return Err(recovery::storage_error("could not confirm earlier trust changes before revoke"));
        }
        let key = self.identity.as_ref().ok_or_else(|| recovery::storage_error("no identity for revoke recovery"))?;
        let auth = match auth_store::load(&auth_store::auth_path(dir, &board), &board, key) {
            auth_store::Loaded::Found(auth) => auth,
            auth_store::Loaded::Absent => return Err(recovery::storage_error("authoritative auth state is missing")),
            auth_store::Loaded::Corrupt(e) => return Err(recovery::storage_error(e)),
        };
        let mut authoritative = TrustLog::new();
        authoritative.set_board(binding);
        for entry in auth.trust {
            authoritative.apply(entry);
        }
        if authoritative.role(&key.id()) != Some(Role::Admin) {
            return Err(recovery::storage_error("authoritative trust does not confirm the Admin"));
        }
        self.recovery_auth_blocked = true;
        let mut state = self.load_recovery(dir)?;
        state.prepare_revoke(intent, &authoritative).map_err(recovery::storage_error)?;
        recovery::save(&self.records_dir(dir), &state)
    }

    fn finish_revoke(&mut self, dir: &Path, state: &mut RecoveryState) -> std::io::Result<()> {
        let Some(intent) = state.prepared_revoke().cloned() else { return Ok(()) };
        self.recovery_auth_blocked = true;
        #[cfg(test)]
        if self.stop_revoke_at(RevokeStop::AuthWrite) {
            return Err(recovery::storage_error("injected auth write failure"));
        }
        let (Some(board), Some(key)) = (self.board, self.identity.as_ref()) else {
            return Err(recovery::storage_error("auth store is not bound"));
        };
        let auth_path = auth_store::auth_path(dir, &board);
        let auth_id = auth_store::trust_id(&intent.entry);
        let stored = match auth_store::load(&auth_path, &board, key) {
            auth_store::Loaded::Found(s) => s.trust.iter().any(|e| auth_store::trust_id(e) == auth_id),
            auth_store::Loaded::Corrupt(e) => return Err(recovery::storage_error(e)),
            auth_store::Loaded::Absent => false,
        };
        if !stored && self.trust.role(&key.id()) != Some(Role::Admin) {
            return Err(recovery::storage_error("cannot confirm the prepared revoke's Admin in auth state"));
        }
        // Repeat the checked write on an ambiguous result, using the same signed entry.
        self.write_auth(dir, Some(&intent.entry))
            .ok_or_else(|| recovery::storage_error("auth store is not bound"))??;
        if !matches!(auth_store::load(&auth_path, &board, key), auth_store::Loaded::Found(s)
            if s.trust.iter().any(|e| auth_store::trust_id(e) == auth_id))
        {
            return Err(recovery::storage_error("auth store did not confirm the exact revoke"));
        }
        #[cfg(test)]
        if self.stop_revoke_at(RevokeStop::AfterAuth) {
            return Err(recovery::storage_error("stopped after auth write"));
        }
        state.finish_revoke(intent.id).map_err(recovery::storage_error)?;
        recovery::save(&self.records_dir(dir), state)
    }

    /// Startup calls this before grants, access settings, maintenance or catch-up.
    pub fn recover_auth(&mut self, dir: &Path) -> std::io::Result<()> {
        self.lock_recovery_namespace(dir)?;
        if self.identity.is_none() || self.board.is_none() {
            return Ok(());
        }
        let was_blocked = self.recovery_auth_blocked;
        self.recovery_auth_blocked = true;
        let mut state = self.load_recovery(dir)?;
        let refresh = was_blocked || state.prepared_revoke().is_some();
        self.finish_revoke(dir, &mut state)?;
        if refresh {
            // Also confirms an ambiguous final journal replacement before resuming.
            recovery::sync_dir(&self.records_dir(dir))?;
        }
        if refresh {
            if let AuthRestore::Rejected(e) = self.restore_auth(dir) {
                return Err(recovery::storage_error(e));
            }
        }
        #[cfg(test)]
        if self.stop_revoke_at(RevokeStop::AfterRefresh) {
            return Err(recovery::storage_error("injected failure after auth refresh"));
        }
        self.drop_regranted_cuts(dir)?;
        self.recovery_auth_blocked = false;
        Ok(())
    }

    pub(crate) fn auth_recovery_blocked(&self) -> bool {
        self.recovery_auth_blocked
    }

    /// Hold auth as an unfinished revoke does, without one (tests of what a blocked peer sends).
    #[cfg(test)]
    pub(crate) fn block_auth_for_test(&mut self) {
        self.recovery_auth_blocked = true;
    }

    pub(crate) fn retry_revokes(&mut self, dir: &Path) -> Vec<MeshMsg> {
        if !self.recovery_auth_blocked {
            return Vec::new();
        }
        let current = (self.trust_entries.len(), self.writes_held());
        self.revoke_publication.get_or_insert(current);
        if let Err(e) = self.recover_auth(dir) {
            eprintln!("[auth] pending revoke under {}: {e} — withholding sends and retrying", dir.display());
            return Vec::new();
        }
        let (before, was_held) = self.revoke_publication.take().expect("saved publication position");
        if self.trust_entries.len() == before {
            return Vec::new();
        }
        let mut out: Vec<_> = self.trust_entries[before..].iter().cloned().map(MeshMsg::Trust).collect();
        out.extend(self.after_trust_change(dir, was_held));
        self.save_auth(dir);
        out
    }

    #[cfg(test)]
    fn stop_revoke_at(&mut self, stop: RevokeStop) -> bool {
        if self.revoke_stop == Some(stop) {
            self.revoke_stop = None;
            true
        } else {
            false
        }
    }

    /// Admin action on a live board: grant `id` as a Member and run the follow-ups
    /// (on a restricted board: wrap it into the current epoch once its request is
    /// known). Returns everything to broadcast.
    pub(crate) fn grant_device(&mut self, id: [u8; 32], dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        let entry = {
            let Some(key) = self.identity.as_ref() else {
                eprintln!("[auth] grant ignored: no device identity (not --restricted)");
                return Vec::new();
            };
            if self.trust.role(&key.id()) != Some(Role::Admin) {
                eprintln!("[auth] grant ignored: this device is not an Admin");
                return Vec::new();
            }
            if self.trust.founder() == Some(id) {
                eprintln!("[auth] grant ignored: the founder is already the owner");
                return Vec::new();
            }
            key.grant(id, Role::Member, rand::random::<[u8; 16]>())
        };
        let was_held = self.writes_held();
        self.add_trust(entry.clone());
        eprintln!("[auth] granted device {} (Member)", hex32(&id));
        let mut out = vec![MeshMsg::Trust(entry)];
        out.extend(self.after_trust_change(dir, was_held));
        self.save_auth(dir);
        out
    }

    /// Admin action (`riftpipe access <dir> <mode>`, `connect --accept --access`): sign an
    /// `Access` entry moving the general-access dial to `mode`, persist it before applying
    /// (like a revoke), apply it and run the follow-ups (full state for the new mode). Entering
    /// `Restricted` from a link mode also rotates the epoch key. Returns what to broadcast.
    pub fn set_access(&mut self, mode: AccessMode, dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        let entry = {
            let Some(key) = self.identity.as_ref() else {
                eprintln!("[access] change ignored: no device identity (start with --restricted or --access)");
                return Vec::new();
            };
            if self.trust.role(&key.id()) != Some(Role::Admin) {
                eprintln!("[access] change ignored: this device is not an Admin");
                return Vec::new();
            }
            if self.mode() == mode {
                eprintln!("[access] already {}", mode.as_str());
                return Vec::new();
            }
            let Some(clock) = self.trust.next_access_clock() else {
                eprintln!("[access] change ignored: the winning access setting's clock is exhausted — revoke the Admin that set it");
                return Vec::new();
            };
            key.set_access(mode, clock, rand::random::<[u8; 16]>())
        };
        if let Some(Err(e)) = self.write_auth(dir, Some(&entry)) {
            eprintln!(
                "[access] change to {} aborted: persisting it under {} failed ({e}) — nothing was applied or sent",
                mode.as_str(),
                dir.display()
            );
            return Vec::new();
        }
        let (was_held, old) = (self.writes_held(), self.mode());
        self.add_trust(entry.clone());
        let mut out = vec![MeshMsg::Trust(entry)];
        if old != AccessMode::Restricted && mode == AccessMode::Restricted {
            if let (Some(key), Some(book)) = (self.identity.as_ref(), self.epochs.as_mut()) {
                if let Some(a) = book.rotate(key, &self.trust) {
                    eprintln!(
                        "[epoch] rotated to epoch {} for the switch to restricted — {} device(s) wrapped in",
                        a.seq,
                        a.wraps.len()
                    );
                    out.push(MeshMsg::Epoch(a));
                }
            }
        }
        out.extend(self.after_trust_change(dir, was_held));
        self.save_auth(dir);
        out
    }

    /// Admin action (`riftpipe approve`): grant a device that has a request waiting.
    /// Unlike [`grant_device`](Self::grant_device) it refuses an id with no pending
    /// request, so a stale or mistyped approve can't authorize an arbitrary device.
    /// The wrap follows via maintenance — the request already taught the book the
    /// device's key.
    pub fn approve_request(&mut self, id: [u8; 32], dir: &Path) -> Vec<MeshMsg> {
        if !self.device_id().is_some_and(|me| self.trust.role(&me) == Some(Role::Admin)) {
            eprintln!("[auth] approve ignored: this device is not an Admin — run `riftpipe approve` on an Admin's dir");
            return Vec::new();
        }
        let Some(req) = self.requests.iter().find(|r| r.request.device_id == id).map(|r| &r.request) else {
            eprintln!(
                "[auth] approve ignored: no pending request from {} — `riftpipe grant {} <device-id>` authorizes a device by id",
                hex32(&id),
                dir.display()
            );
            return Vec::new();
        };
        let name = serde_json::to_string(&clean_name(&req.name)).unwrap_or_default();
        eprintln!("[auth] approving request from {name} device={}", hex32(&id));
        self.grant_device(id, dir)
    }

    /// Machine-local snapshot of this peer's auth state for `.riftpipe-auth.json`
    /// (ids, names, roles, safety codes — never keys). `None` without an identity.
    pub fn auth_state_json(&self) -> Option<serde_json::Value> {
        let me = self.device_id()?;
        let book = self.epochs.as_ref()?;
        let founder = self.trust.founder();
        let members: Vec<serde_json::Value> = self
            .trust
            .devices()
            .into_iter()
            .map(|(device, role)| {
                serde_json::json!({
                    "device": hex32(&device),
                    "role": role_str(role),
                    "founder": founder == Some(device),
                    "me": device == me,
                })
            })
            .collect();
        let requests: Vec<serde_json::Value> = self
            .requests
            .iter()
            .map(|r| {
                serde_json::json!({
                    "device": hex32(&r.request.device_id),
                    "name": clean_name(&r.request.name),
                    "safety": r.safety,
                })
            })
            .collect();
        let my_request = self
            .my_request
            .as_ref()
            .filter(|_| self.mode() != AccessMode::LinkEditor && !self.me_authorized())
            .map(|r| serde_json::json!({ "name": r.name, "safety": r.safety_code() }));
        Some(serde_json::json!({
            "version": 1,
            "device": hex32(&me),
            "restricted": self.mode().seals_content(),
            "access": self.mode().as_str(),
            "canWrite": self.mode() == AccessMode::LinkEditor || self.me_authorized(),
            "role": self.trust.role(&me).map(role_str),
            "founder": founder.map(|f| hex32(&f)),
            "epoch": self.epoch_held().unwrap_or(0),
            "canRead": !self.mode().seals_content() || book.holds_latest(),
            "members": members,
            "requests": requests,
            "inboxOverflow": self.inbox_overflow,
            "myRequest": my_request,
        }))
    }
}
