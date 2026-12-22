use std::path::Path;

use riftpipe_core::security::auth_session::{AuthEffects, AuthNotice, SignLocalOutcome};
use riftpipe_core::security::epoch::{AccessMode, EpochAnnounce, EpochBook};
use riftpipe_core::security::identity::{
    BoardBinding, ClaimDelegation, DeviceKey, Role, ServerSpec, TrustEntry, TrustLog,
};
use riftpipe_core::security::keywrap::EncPublic;
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::recovery::{RecoveryState, RevokeIntent};
use riftpipe_core::sync::{MeshMsg, SyncMsg};

use crate::security::auth_store;
use crate::sync::control::{clean_name, NAME_MAX_BYTES};
use crate::sync::recovery;

#[cfg(feature = "server")]
use super::fs_watch::now_ms;
use super::TreePeer;

pub use riftpipe_core::security::auth_session::{PendingRequest, REQUEST_INBOX_CAP};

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
        Role::Viewer => "viewer",
        Role::Drop => "drop",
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

#[cfg_attr(not(feature = "mesh"), allow(dead_code))]
impl TreePeer {
    /// Enable device-linking auth: sign our writes with `key`, and — when
    /// `restricted` — gate the board: content is sealed under epoch keys only
    /// wrapped devices can open, and writes must be signed by an authorized
    /// device. Open mode (the default) leaves both off.
    pub fn set_identity(&mut self, key: DeviceKey, restricted: bool) {
        self.syncer.set_agent(riftpipe_core::security::provenance::device_agent(
            &key.id(),
            rand::random::<u64>(),
        ));
        self.auth.set_identity(key, restricted, Some("cli"));
    }

    /// How this peer gates reads/writes: the general-access dial (see
    /// `riftpipe_core::security::epoch::board_mode`).
    pub fn mode(&self) -> AccessMode {
        self.auth.mode()
    }

    /// Server-mode pre-seed catch-up flag. While `false`, outgoing `AuthComplete` is
    /// suppressed and a claimed board will not fall back to `LinkEditor`.
    pub fn set_auth_caught_up(&mut self, caught_up: bool) {
        let _ = self.auth.set_auth_caught_up(caught_up);
    }

    /// Whether this peer's auth state is caught up enough to emit `AuthComplete`.
    pub fn is_auth_caught_up(&self) -> bool {
        self.auth.is_auth_caught_up()
    }

    /// Hint that this board is claimed before its `TrustLog` arrives.
    pub fn set_claimed_hint(&mut self, claimed: bool) {
        let _ = self.auth.set_claimed_hint(claimed);
    }

    /// Current verified `TrustLog`.
    pub fn trust_log(&self) -> &TrustLog {
        self.auth.trust()
    }

    /// Current device signing key, if an identity is configured.
    pub fn device_key(&self) -> Option<&DeviceKey> {
        self.auth.identity()
    }

    /// Current epoch book, if an identity is configured.
    pub fn epochs(&self) -> Option<&EpochBook> {
        self.auth.epochs()
    }

    /// Whether this peer is pending admission on a restricted board (cannot open state boxes yet).
    pub fn is_pending_member(&self) -> bool {
        self.mode() == AccessMode::Restricted && !self.auth.can_read()
    }

    /// Applied `TrustEntry` list held for catch-up and bundle persistence.
    pub fn trust_entries(&self) -> &[TrustEntry] {
        self.auth.trust_entries()
    }

    /// Accepted `EpochAnnounce` list held for catch-up and bundle persistence.
    pub fn epoch_announces(&self) -> &[EpochAnnounce] {
        self.auth.epoch_announces()
    }

    /// Whether the join-request inbox has overflowed.
    pub fn inbox_overflow(&self) -> bool {
        self.auth.inbox_overflow()
    }

    /// Sign a `MeshMsg::InboxOverflow` notice for `board` when `inbox_overflow` is set
    /// and this peer holds a `DeviceKey`.
    pub fn make_inbox_overflow(&self, board: &[u8; 32]) -> Option<MeshMsg> {
        if self.recovery_auth_blocked {
            return None;
        }
        self.auth.make_inbox_overflow(board)
    }

    /// Seq of the latest epoch this peer has seen announced (held or not).
    pub fn epoch_known(&self) -> Option<u64> {
        self.auth.epoch_known()
    }

    /// Seq of the latest epoch this peer holds the key for.
    pub fn epoch_held(&self) -> Option<u64> {
        self.auth.epoch_held()
    }

    /// Bind this tree to mesh board `binding` (topic + optional creator): the trust log, so
    /// `BoundGenesis` and passkey links made for it verify ([`TrustLog::set_board`]), and the
    /// durable records (`<dir>/.riftpipe-sync/<hex board>/`). Call before [`seed`](Self::seed).
    pub fn set_board(&mut self, binding: BoardBinding) {
        let _ = self.auth.set_board(binding);
    }

    /// Sign the appropriate genesis entry for this peer's bound board (`BoundGenesis` when
    /// creator-bound, `Genesis` when legacy). `None` if no identity or board binding is set.
    pub fn make_genesis(&self, delegation: Option<ClaimDelegation>) -> Option<TrustEntry> {
        self.auth.make_genesis(delegation)
    }

    /// This device's id, if an identity is set.
    pub fn device_id(&self) -> Option<[u8; 32]> {
        self.auth.device_id()
    }

    /// This device's role in the trust log, if an identity is set and authorized.
    pub fn my_role(&self) -> Option<Role> {
        self.auth.my_role()
    }

    /// This device's assigned drop prefix, if it holds `Role::Drop`.
    pub fn my_drop_prefix(&self) -> Option<&str> {
        self.auth.my_drop_prefix()
    }

    /// Whether this device holds `Role::Drop` on this board.
    pub fn is_drop(&self) -> bool {
        self.auth.is_drop()
    }

    /// Whether this device holds `Role::Viewer` on this board.
    pub fn is_viewer(&self) -> bool {
        self.auth.is_viewer()
    }

    /// Whether this device may write to the board (full write or drop).
    pub fn can_write(&self) -> bool {
        self.auth.can_write()
    }

    /// Whether this device may read board content.
    pub fn can_read(&self) -> bool {
        self.auth.can_read()
    }
    /// Re-sign our join request with display name `name` (`--name`; cleaned of
    /// control characters and capped). No-op without an identity.
    pub fn set_request_name(&mut self, name: &str) {
        self.auth.set_request_name(name);
    }

    /// Our signed join request (`Some` iff an identity is set).
    pub fn my_request(&self) -> Option<&JoinRequest> {
        self.auth.my_request()
    }

    /// Verified requests waiting for approval (one per not-yet-authorized device).
    pub fn pending_requests(&self) -> &[PendingRequest] {
        self.auth.pending_requests()
    }

    /// The board's authorized devices and their roles, sorted by id.
    pub fn members(&self) -> Vec<([u8; 32], Role)> {
        self.auth.members()
    }

    /// The board's founder (the genesis signer), once the trust log has a genesis.
    pub fn founder(&self) -> Option<[u8; 32]> {
        self.auth.founder()
    }

    /// Restore this board's persisted trust log + accepted epoch announces
    /// (`auth_store`): trust entries first, then announces (accepted only once
    /// their signer is a known Admin), re-opening this device's own wraps. Call
    /// after [`set_identity`](Self::set_identity) and [`set_board`](Self::set_board),
    /// before `startup`.
    pub fn restore_auth(&mut self, dir: &Path) -> AuthRestore {
        let loaded = {
            let (Some(key), Some(board)) = (self.auth.identity(), self.auth.topic()) else {
                return AuthRestore::Skipped;
            };
            let path = auth_store::auth_path(self.state_dir(dir), &board);
            auth_store::load(&path, &board, key)
        };
        match loaded {
            auth_store::Loaded::Absent => AuthRestore::Absent,
            auth_store::Loaded::Corrupt(why) => AuthRestore::Rejected(why),
            auth_store::Loaded::Found(s) => {
                let (trust, epochs) = (s.trust.len(), s.epochs.len());
                self.auth.restore_state(s);
                self.auth_saved = self.auth.auth_counts();
                AuthRestore::Restored { trust, epochs }
            }
        }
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
        let (Some(key), Some(board), Some(book)) =
            (self.auth.identity(), self.auth.topic(), self.auth.epochs())
        else {
            return None;
        };
        let state = self.state_dir(dir);
        let path = auth_store::auth_path(state, &board);
        let trust: Vec<TrustEntry> = self.auth.trust_entries().iter().chain(extra).cloned().collect();
        let saved = match auth_store::save(&path, &board, key, &trust, book.announces()) {
            Ok(n) => n,
            Err(e) => return Some(Err(e)),
        };
        #[cfg(feature = "mesh")]
        if self.auth_mark {
            if let Err(e) = crate::sync::mesh::raise_auth_mark(state, saved) {
                eprintln!(
                    "[auth] recording the auth.state high-water mark in {}/.riftpipe-host failed: {e}",
                    state.display()
                );
            }
        }
        #[cfg(not(feature = "mesh"))]
        let _ = saved;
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
        let now = self.auth.auth_counts();
        if now == self.auth_saved {
            return;
        }
        match self.write_auth(dir, None) {
            None => {}
            Some(Ok(())) => {
                if self.late_lock.is_some() {
                    if let Err(e) = self.drop_regranted_cuts(dir) {
                        eprintln!(
                            "[provenance] recording durable re-grants under {}: {e} — retrying",
                            dir.display()
                        );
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
        if self.auth.trust().is_revoked(&id) {
            return StartupGrant::Revoked;
        }
        if self.auth.trust().is_authorized(&id) {
            return StartupGrant::AlreadyAuthorized;
        }
        let Some(key) = self.auth.identity() else { return StartupGrant::NoIdentity };
        let entry = key.grant(id, Role::Member, rand::random::<[u8; 16]>());
        self.auth.add_trust(entry);
        StartupGrant::Granted
    }

    /// Is this device in the trust log?
    pub(crate) fn me_authorized(&self) -> bool {
        self.auth.me_authorized()
    }

    /// A link-holder on an Anyone-with-link Viewer board that isn't a member: it reads,
    /// but its writes are never sent (nobody would accept them).
    pub(crate) fn view_only(&self) -> bool {
        self.auth.view_only()
    }

    /// Why this peer's local edits reach nobody right now, or `None` when they go out (as soon as
    /// a neighbor is up): `"view-only"`, `"not-approved"`, `"no-key"`, or `"recovery-storage"`.
    /// Written to `.riftpipe-sync.json` as `blocked`.
    pub fn write_block(&self) -> Option<&'static str> {
        if self.recovery_auth_blocked {
            return Some("recovery-storage");
        }
        self.auth.write_block()
    }

    /// Ingest a trust-log entry (idempotent) and remember it for neighbor
    /// catch-up once it applies; a now-authorized device leaves the request list.
    /// Returns whether the log now holds it.
    pub fn add_trust(&mut self, entry: TrustEntry) -> bool {
        self.auth.add_trust(entry)
    }

    /// The access setting this board's trust log holds, if any `Access` entry won.
    pub fn access_setting(&self) -> Option<AccessMode> {
        self.auth.access_setting()
    }

    /// `connect --accept --access <mode>`: move the dial only on a board with no stored
    /// setting — like `--restricted`, a startup flag never overrides one changed live
    /// (`riftpipe access <dir> <mode>`), so a restart can't silently reopen a board.
    pub fn access_at_startup(&mut self, mode: AccessMode, dir: &Path) -> StartupAccess {
        match self.auth.access_setting() {
            Some(stored) if stored != mode => StartupAccess::Kept(stored),
            Some(_) => StartupAccess::Unchanged,
            None if self.mode() == mode => StartupAccess::Unchanged,
            None => {
                let _ = self.set_access(mode, dir); // goes out with the catch-up (trust log + announces)
                StartupAccess::Set
            }
        }
    }

    /// The auth state to catch a new neighbor up (gossip is ephemeral, so a late
    /// joiner must be re-sent it): every trust entry, then every accepted epoch
    /// announce — trust first, so the announces' signers are known Admins.
    #[cfg(test)]
    pub(crate) fn auth_catchup(&self) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        self.auth.auth_catchup(false)
    }

    /// Admin repair for lost auth state (see `AuthResend`): a wrapped member that
    /// still asks gets our trust log and the latest epoch's announces again.
    #[cfg(feature = "server")]
    pub(crate) fn auth_resend(&mut self, requester: [u8; 32]) -> Vec<MeshMsg> {
        let out = self.auth.auth_resend(requester, now_ms());
        if !out.is_empty() {
            eprintln!(
                "[auth] re-sending the trust log + current epoch to {} (it still asks)",
                hex32(&requester)
            );
        }
        out
    }

    /// Our signed join request, while we can't read or write the board (a claimed board in a
    /// gated mode, and not holding the latest epoch key) — broadcast to the whole swarm so an
    /// Admin (maybe not a direct neighbor) can wrap us in once we're granted. On a Viewer board
    /// this is how a link-holder with an identity asks to edit.
    pub(crate) fn read_request(&self) -> Option<MeshMsg> {
        if self.recovery_auth_blocked {
            return None;
        }
        self.auth.read_request()
    }

    /// Session start (after `seed`): a restricted founder mints epoch 1. The
    /// announces stay in the book and reach peers via `auth_catchup`.
    pub(crate) fn startup(&mut self) -> Vec<MeshMsg> {
        self.auth.set_last_mode(self.mode());
        self.maintenance()
    }

    /// Wrap an outgoing write for the mesh: a `SignedSync` if we have an
    /// identity, else a plain `Sync` (open mode) — then, on a restricted board,
    /// sealed under the current epoch. `None` when restricted and we hold no epoch
    /// key yet (the edit stays in the syncer and goes out with our full state once
    /// we're wrapped in), and for anything but a read request while view-only.
    /// Rewrite outbound drop-allowed sync messages to sit under this peer's assigned
    /// `Role::Drop` prefix (if not already prefixed), so droppers can drop files directly
    /// from their local directory without manually creating a `drop-<hex8>/` subfolder.
    fn rewrite_drop_outbound(&self, mut msg: SyncMsg) -> SyncMsg {
        let Some(prefix) = self
            .drop_outbound_prefix
            .as_deref()
            .or_else(|| self.auth.my_drop_prefix())
        else {
            return msg;
        };
        if !msg.is_drop_write() {
            return msg;
        }
        let prepend = |p: &mut String| {
            if !p.starts_with(prefix) {
                *p = format!("{prefix}{p}");
            }
        };
        match &mut msg {
            SyncMsg::TextDelta { path, .. }
            | SyncMsg::Lww { path, .. }
            | SyncMsg::WalFrames { path, .. }
            | SyncMsg::Record { path, .. }
            | SyncMsg::StratDelta { path, .. }
            | SyncMsg::StratAdvert { path, .. }
            | SyncMsg::BlobManifest { path, .. } => prepend(path),
            _ => {}
        }
        msg
    }

    pub(crate) fn sign_mesh(&self, msg: SyncMsg) -> Option<MeshMsg> {
        if self.recovery_auth_blocked {
            return None;
        }
        let msg = self.publishable_outbound(msg)?;
        let msg = self.rewrite_drop_outbound(msg);
        self.auth.sign_mesh(msg)
    }

    /// [`sign_mesh`](Self::sign_mesh) for a LOCAL edit: when it can't go out (restricted,
    /// and no epoch key yet, or the epoch we hold isn't the latest one / still wraps
    /// a revoked device — see `EpochBook::can_seal`), say
    /// so once — the edit stays in the syncer and goes out with our full state when
    /// a (new) epoch key arrives.
    pub(crate) fn sign_local(&mut self, msg: SyncMsg) -> Option<MeshMsg> {
        if self.recovery_auth_blocked {
            return None;
        }
        let msg = self.publishable_outbound(msg)?;
        if self.view_only() {
            if !std::mem::replace(&mut self.warned_view_only, true) {
                eprintln!("[access] this board is view-only for this device (anyone with the link can view; only members edit) — local edits stay on this machine; ask an admin to approve this device to edit");
            }
            return None;
        }
        let msg = self.rewrite_drop_outbound(msg);
        match self.auth.sign_local(msg) {
            SignLocalOutcome::Send(out) => Some(out),
            SignLocalOutcome::ViewOnly | SignLocalOutcome::Unavailable => None,
            SignLocalOutcome::NoKey => {
                if !self.warned_keyless {
                    self.warned_keyless = true;
                    eprintln!(
                        "[epoch] no read key yet — local edits are held until an admin wraps this device in (is the board --restricted?)"
                    );
                }
                None
            }
            SignLocalOutcome::StaleEpoch(seq) => {
                if self.stale_epoch_reported.insert(seq) {
                    eprintln!("[epoch] local edits are held until this device holds the current epoch key (a device was removed, or our wrap for a new epoch is still coming)");
                }
                None
            }
        }
    }

    /// A signed join request arrived: teach the epoch book the device's wrap key
    /// and keep unapproved requests in the bounded inbox, reporting breadcrumbs.
    #[cfg(feature = "server")]
    pub(super) fn ingest_request(&mut self, req: JoinRequest, dir: &Path) {
        let effects = self.auth.ingest_request(req, now_ms());
        self.report_notices(&effects.notices, Some(dir));
    }

    /// Emit stderr breadcrumbs for notices returned by [`AuthSession`].
    pub(super) fn report_notices(&mut self, notices: &[AuthNotice], dir: Option<&Path>) {
        for notice in notices {
            match notice {
                AuthNotice::ModeChanged(m) => {
                    eprintln!("[access] board access is now {} ({})", m.as_str(), m.describe());
                }
                AuthNotice::SelfAuthorized(role) => {
                    eprintln!("[auth] this device is authorized ({})", role_str(*role));
                }
                AuthNotice::AccessRepairSent { author } => {
                    eprintln!(
                        "[access] {} still writes in another access mode's format — re-sending the board's access setting",
                        hex32(author)
                    );
                }
                AuthNotice::AuthResendSent { requester } => {
                    eprintln!(
                        "[auth] re-sending the trust log + current epoch to {} (it still asks)",
                        hex32(requester)
                    );
                }
                AuthNotice::EpochUnheld { seq } => {
                    eprintln!(
                        "[epoch] no key for epoch {seq} — this device is not wrapped in (revoked, or not yet approved)"
                    );
                }
                AuthNotice::EpochHeld { seq } => {
                    eprintln!("[epoch] holding epoch {seq} — new content is sealed under it");
                }
                AuthNotice::GainedFirstKey { seq } => {
                    eprintln!("[epoch] read key acquired (epoch {seq})");
                }
                AuthNotice::EpochRotated { seq, wraps, for_restricted: false } => {
                    eprintln!("[epoch] rotated to epoch {seq} — {wraps} device(s) wrapped in");
                }
                AuthNotice::EpochRotated { seq, wraps, for_restricted: true } => {
                    eprintln!(
                        "[epoch] rotated to epoch {seq} for the switch to restricted — {wraps} device(s) wrapped in"
                    );
                }
                AuthNotice::EpochWrapped { added } => {
                    eprintln!("[epoch] wrapped the current epoch to {added} more device(s)");
                }
                AuthNotice::RequestReceived(pending) => {
                    if let Some(dir) = dir {
                        self.report_request(pending, dir);
                    }
                }
                AuthNotice::RequestBadName { device } => {
                    if !self.warned_bad_name {
                        self.warned_bad_name = true;
                        eprintln!(
                            "[auth] ignoring a join request whose name isn't canonical (over {NAME_MAX_BYTES} bytes, \
                             untrimmed, or with control/format characters) — device {}",
                            hex32(device)
                        );
                    }
                }
                AuthNotice::RequestInboxFull => {
                    if !self.warned_inbox_full {
                        self.warned_inbox_full = true;
                        eprintln!(
                            "[auth] request inbox full ({REQUEST_INBOX_CAP}) — ignoring new requests; \
                             approve by device id from now on (safety codes can't be trusted to pick one)"
                        );
                    }
                }
                AuthNotice::SealedWithoutIdentity => {
                    if !self.warned_restricted {
                        self.warned_restricted = true;
                        eprintln!(
                            "[epoch] this board is restricted — rejoin with --restricted to request access"
                        );
                    }
                }
                AuthNotice::SealedNoKey { seq } => {
                    if self.no_key_reported.insert(*seq) {
                        eprintln!("[epoch] dropped content sealed under epoch {seq} (no key)");
                    }
                }
            }
        }
    }

    /// The `access-request` breadcrumb, plus how to approve it when we're an Admin.
    fn report_request(&self, pending: &PendingRequest, dir: &Path) {
        let (req, safety) = (&pending.request, &pending.safety);
        let name = serde_json::to_string(&clean_name(&req.name)).unwrap_or_default();
        eprintln!("[auth] access-request device={} safety={safety} name={name}", hex32(&req.device_id));
        if self.auth.is_admin() {
            eprintln!("[auth]   approve with: riftpipe approve {} {}", dir.display(), safety.replace(' ', ""));
            if self.mode() == AccessMode::LinkViewer {
                eprintln!("[auth]   (approving publishes any edits it made while view-only)");
            }
        }
    }

    /// Apply pure `AuthEffects` for transitions that never produce content replies (`maintenance`).
    fn apply_auth_effects_no_dir(&mut self, effects: AuthEffects) -> Vec<MeshMsg> {
        self.report_notices(&effects.notices, None);
        let mut out: Vec<MeshMsg> = effects.send.into_iter().map(|(_, m)| m).collect();
        if effects.writes_unheld {
            out.extend(self.sealed_full_state());
        }
        out
    }

    /// Admin housekeeping on a claimed board, any access mode (see
    /// `EpochBook::maintain`): mint epoch 1 as founder, rotate away from a revoked
    /// device, add-wrap newly authorized devices. After an add-wrap our full state goes
    /// out (sealed on a restricted board), so the newcomer catches up.
    pub(crate) fn maintenance(&mut self) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        let effects = self.auth.maintain();
        self.apply_auth_effects_no_dir(effects)
    }

    /// Our whole tree, wrapped for the wire (sealed on a restricted board; nothing while view-only).
    pub(super) fn sealed_full_state(&self) -> Vec<MeshMsg> {
        self.full_state().into_iter().filter_map(|s| self.sign_mesh(s)).collect()
    }

    /// Admin action on a live board: sign a `Revoke` for `id`, apply it, and run
    /// the follow-ups (on a restricted board: rotate to a new epoch the revoked
    /// device isn't wrapped into). Returns everything to broadcast.
    pub(crate) fn revoke_device(&mut self, id: [u8; 32], dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return self.retry_revokes(dir); // do not sign a second entry after uncertain preparation
        }
        if self.auth.identity().is_none() {
            eprintln!("[auth] revoke ignored: no device identity (not --restricted)");
            return Vec::new();
        }
        if !self.auth.is_admin() {
            eprintln!("[auth] revoke ignored: this device is not an Admin");
            return Vec::new();
        }
        if self.auth.founder() == Some(id) {
            eprintln!("[auth] revoke ignored: the founder can't be revoked");
            return Vec::new();
        }
        let Some(entry) = self.auth.prepare_revoke(id, rand::random::<[u8; 16]>()) else {
            return Vec::new();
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
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        let Some(effects) = self.auth.claim_self() else {
            return Vec::new();
        };
        self.track_auth_mark();
        let out = self.apply_auth_effects(effects, dir, false).swarm;
        self.save_auth(dir);
        out
    }

    fn prepare_revoke(&mut self, dir: &Path, intent: RevokeIntent) -> std::io::Result<()> {
        let Some(binding) = self.auth.binding() else {
            return Err(recovery::storage_error("no board bound for revoke recovery"));
        };
        let board = binding.topic;
        self.lock_mesh_tree(dir)?;
        self.lock_late(dir)?;
        self.save_auth(dir);
        if self.auth.auth_counts() != self.auth_saved {
            return Err(recovery::storage_error("could not confirm earlier trust changes before revoke"));
        }
        let key = self
            .auth
            .identity()
            .ok_or_else(|| recovery::storage_error("no identity for revoke recovery"))?;
        let auth = match auth_store::load(&auth_store::auth_path(self.state_dir(dir), &board), &board, key) {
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
        let (Some(board), Some(key)) = (self.auth.topic(), self.auth.identity()) else {
            return Err(recovery::storage_error("auth store is not bound"));
        };
        let auth_path = auth_store::auth_path(self.state_dir(dir), &board);
        let auth_id = auth_store::trust_id(&intent.entry);
        let stored = match auth_store::load(&auth_path, &board, key) {
            auth_store::Loaded::Found(s) => s.trust.iter().any(|e| auth_store::trust_id(e) == auth_id),
            auth_store::Loaded::Corrupt(e) => return Err(recovery::storage_error(e)),
            auth_store::Loaded::Absent => false,
        };
        if !stored && !self.auth.is_admin() {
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
        if self.auth.identity().is_none() || self.auth.topic().is_none() {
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
        let current = (self.auth.trust_entries().len(), self.auth.writes_held());
        self.revoke_publication.get_or_insert(current);
        if let Err(e) = self.recover_auth(dir) {
            eprintln!("[auth] pending revoke under {}: {e} — withholding sends and retrying", dir.display());
            return Vec::new();
        }
        let (before, was_held) = self.revoke_publication.take().expect("saved publication position");
        if self.auth.trust_entries().len() == before {
            return Vec::new();
        }
        let mut out: Vec<_> =
            self.auth.trust_entries()[before..].iter().cloned().map(MeshMsg::Trust).collect();
        let effects = self.auth.after_trust_change(was_held);
        out.extend(self.apply_auth_effects(effects, dir, false).swarm);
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

    /// Admin action on a live board: grant `id` with `role` (`Admin`, `Member`, or `Viewer`)
    /// and run the follow-ups (on a restricted board: wrap it into the current epoch once its
    /// request is known). `Role::Drop` is rejected here — use [`grant_drop`](Self::grant_drop).
    /// Returns everything to broadcast.
    pub fn grant_with_role(&mut self, id: [u8; 32], role: Role, dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        if self.auth.identity().is_none() {
            eprintln!("[auth] grant ignored: no device identity (not --restricted)");
            return Vec::new();
        }
        if !self.auth.is_admin() {
            eprintln!("[auth] grant ignored: this device is not an Admin");
            return Vec::new();
        }
        if self.auth.founder() == Some(id) {
            eprintln!("[auth] grant ignored: the founder is already the owner");
            return Vec::new();
        }
        if role == Role::Drop {
            eprintln!("[auth] grant ignored: use grant_drop with a validated prefix for Role::Drop");
            return Vec::new();
        }
        let Some(effects) = self.auth.grant(id, role, rand::random::<[u8; 16]>()) else {
            return Vec::new();
        };
        eprintln!("[auth] granted device {} ({})", hex32(&id), role_str(role));
        let out = self.apply_auth_effects(effects, dir, false).swarm;
        self.save_auth(dir);
        out
    }

    /// Admin action on a live board: grant `id` `Role::Drop` scoped to `prefix` and run the
    /// follow-ups (wrapping into the current epoch once its request is known).
    /// Returns everything to broadcast.
    pub fn grant_drop(&mut self, id: [u8; 32], prefix: String, dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        if self.auth.identity().is_none() {
            eprintln!("[auth] grant_drop ignored: no device identity (not --restricted)");
            return Vec::new();
        }
        if !self.auth.is_admin() {
            eprintln!("[auth] grant_drop ignored: this device is not an Admin");
            return Vec::new();
        }
        if self.auth.founder() == Some(id) {
            eprintln!("[auth] grant_drop ignored: the founder is already the owner");
            return Vec::new();
        }
        let Some(effects) = self.auth.grant_drop(id, prefix.clone(), rand::random::<[u8; 16]>()) else {
            eprintln!("[auth] grant_drop ignored: invalid drop prefix for {}", hex32(&id));
            return Vec::new();
        };
        eprintln!("[auth] granted device {} (drop prefix={prefix})", hex32(&id));
        let out = self.apply_auth_effects(effects, dir, false).swarm;
        self.save_auth(dir);
        out
    }

    /// Admin action on a live board: grant `id` as a Member and run the follow-ups
    /// (on a restricted board: wrap it into the current epoch once its request is
    /// known). Returns everything to broadcast.
    pub(crate) fn grant_device(&mut self, id: [u8; 32], dir: &Path) -> Vec<MeshMsg> {
        self.grant_with_role(id, Role::Member, dir)
    }

    /// Admin action (`riftpipe access <dir> <mode>`, `connect --accept --access`): sign an
    /// `Access` entry moving the general-access dial to `mode`, persist it before applying
    /// (like a revoke), apply it and run the follow-ups (full state for the new mode). Entering
    /// `Restricted` from a link mode also rotates the epoch key. Returns what to broadcast.
    pub fn set_access(&mut self, mode: AccessMode, dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        if self.auth.identity().is_none() {
            eprintln!("[access] change ignored: no device identity (start with --restricted or --access)");
            return Vec::new();
        }
        if !self.auth.is_admin() {
            eprintln!("[access] change ignored: this device is not an Admin");
            return Vec::new();
        }
        if self.mode() == mode {
            eprintln!("[access] already {}", mode.as_str());
            return Vec::new();
        }
        if self.auth.trust().next_access_clock().is_none() {
            eprintln!("[access] change ignored: the winning access setting's clock is exhausted — revoke the Admin that set it");
            return Vec::new();
        }
        let Some(entry) = self.auth.prepare_set_access(mode, rand::random::<[u8; 16]>()) else {
            return Vec::new();
        };
        if let Some(Err(e)) = self.write_auth(dir, Some(&entry)) {
            eprintln!(
                "[access] change to {} aborted: persisting it under {} failed ({e}) — nothing was applied or sent",
                mode.as_str(),
                dir.display()
            );
            return Vec::new();
        }
        let effects = self.auth.apply_prepared_access(entry, mode);
        let out = self.apply_auth_effects(effects, dir, false).swarm;
        self.save_auth(dir);
        out
    }

    /// Admin action (`riftpipe approve`): grant a device that has a request waiting.
    /// Unlike [`grant_device`](Self::grant_device) it refuses an id with no pending
    /// request, so a stale or mistyped approve can't authorize an arbitrary device.
    /// The wrap follows via maintenance — the request already taught the book the
    /// device's key.
    pub fn approve_request(&mut self, id: [u8; 32], dir: &Path) -> Vec<MeshMsg> {
        if !self.auth.is_admin() {
            eprintln!("[auth] approve ignored: this device is not an Admin — run `riftpipe approve` on an Admin's dir");
            return Vec::new();
        }
        let Some(req) = self.auth.pending_requests().iter().find(|r| r.request.device_id == id).map(|r| &r.request) else {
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
    /// Admin action: enroll an on-demand board server into the `TrustLog`, wrap the
    /// current epoch key for its X25519 `enc_pub`, and persist auth state to `dir`.
    pub fn add_server(
        &mut self,
        spec: ServerSpec,
        enc_pub: EncPublic,
        dir: &Path,
    ) -> Option<Vec<MeshMsg>> {
        if self.recovery_auth_blocked {
            return None;
        }
        let effects = self.auth.add_server(
            spec,
            enc_pub,
            rand::random::<[u8; 16]>(),
            rand::random::<[u8; 16]>(),
        )?;
        let out = self.apply_auth_effects(effects, dir, false).swarm;
        self.save_auth(dir);
        Some(out)
    }

    /// Admin action: remove the active board server (`TrustEntry::Server { server: None }`,
    /// revoke its `device_id`, rotate the epoch) and persist auth state to `dir`.
    pub fn remove_server(&mut self, dir: &Path) -> Option<Vec<MeshMsg>> {
        if self.recovery_auth_blocked {
            return None;
        }
        let effects = self.auth.remove_server(
            rand::random::<[u8; 16]>(),
            rand::random::<[u8; 16]>(),
        )?;
        let out = self.apply_auth_effects(effects, dir, false).swarm;
        self.save_auth(dir);
        Some(out)
    }

    /// Machine-local snapshot of this peer's auth state for `.riftpipe-auth.json`
    /// (ids, names, roles, safety codes — never keys). `None` without an identity.
    pub fn auth_state_json(&self) -> Option<serde_json::Value> {
        let me = self.device_id()?;
        let _book = self.auth.epochs()?;
        let founder = self.auth.founder();
        let members: Vec<serde_json::Value> = self
            .auth
            .members()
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
            .auth
            .pending_requests()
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
            .auth
            .my_request()
            .filter(|_| self.mode() != AccessMode::LinkEditor && !self.me_authorized())
            .map(|r| serde_json::json!({ "name": r.name, "safety": r.safety_code() }));
        let server = self.auth.trust().server().map(|s| {
            serde_json::json!({
                "wakeUrl": s.wake_url,
                "headBaseUrl": s.head_base_url,
                "endpointId": hex32(&s.endpoint_id),
                "deviceId": hex32(&s.device_id),
            })
        });
        Some(serde_json::json!({
            "version": 1,
            "device": hex32(&me),
            "restricted": self.mode().seals_content(),
            "access": self.mode().as_str(),
            "canWrite": self.auth.can_write(),
            "role": self.auth.trust().role(&me).map(role_str),
            "founder": founder.map(|f| hex32(&f)),
            "epoch": self.epoch_held().unwrap_or(0),
            "canRead": self.auth.can_read(),
            "members": members,
            "requests": requests,
            "inboxOverflow": self.auth.inbox_overflow(),
            "myRequest": my_request,
            "server": server,
        }))
    }
}
