//! Board trust/epoch/access/passkey authorization state machine (`Auth`) for browser mesh sessions.
//!
//! Wraps [`riftpipe_core::security::auth_session::AuthSession`] with browser persistence
//! (`localStorage` + `RecoveryLock`) and console diagnostics.

use super::store::{
    clear_delegation, forget_ask, load_ask, load_delegation, load_epochs, load_trust_locked,
    ordered_auth, persist_ask, persist_delegation, persist_epochs, InstalledTrust,
};
#[cfg(test)]
use super::store::{
    decode_hex_postcard, epoch_store_key, load_trust_entries, persist_trust_entries,
    trust_store_key,
};
use crate::sync::recovery::with_recovery_lock;
use riftpipe_core::security::auth_session::{AuthConfig, AuthEffects, AuthNotice, AuthSession};
#[cfg(test)]
use riftpipe_core::security::auth_store::AuthState;
use riftpipe_core::security::epoch::{AccessMode, EpochBook};
#[cfg(test)]
use riftpipe_core::security::epoch::EpochAnnounce;
use riftpipe_core::security::identity::{
    BoardBinding, ClaimDelegation, DeviceKey, Role, TrustEntry, TrustLog,
};
use riftpipe_core::security::onboard::JoinRequest;
#[cfg(test)]
use riftpipe_core::security::passkey::PasskeyAssertion;
use riftpipe_core::security::passkey::PasskeyCredential;
use riftpipe_core::sync::recovery::RecoveryState;
use riftpipe_core::sync::{MeshMsg, SyncMsg};
use wasm_bindgen::JsValue;

/// What handling a message (or an auth action) produced, for the driver to act
/// on: content to apply to the syncer, read requests to answer without trusting
/// them, messages to broadcast to the swarm, and whether to broadcast our full
/// state too (we just gained a read key, an admin just wrapped a newcomer in, or
/// the access dial moved).
#[derive(Default)]
pub(super) struct Accepted {
    pub(super) apply: Vec<SyncMsg>,
    /// Read requests from a reader that may not write: answered via Syncer::receive_untrusted_read, never applied.
    pub(super) read_only: Vec<SyncMsg>,
    /// Create/append-only writes from a `Role::Drop` peer: applied via `Syncer::receive_drop`, never deleting or replying.
    pub(super) drop_sync: Vec<SyncMsg>,
    pub(super) send: Vec<MeshMsg>,
    pub(super) send_full_state: bool,
    pub(super) auth_changed: bool,
}

impl Accepted {
    pub(super) fn merge(&mut self, o: Accepted) {
        self.apply.extend(o.apply);
        self.read_only.extend(o.read_only);
        self.drop_sync.extend(o.drop_sync);
        self.send.extend(o.send);
        self.send_full_state |= o.send_full_state;
        self.auth_changed |= o.auth_changed;
    }
}

/// Device-linking auth for a browser mesh session. The model is **lock =
/// authorship**: a board is *locked* (claimed) exactly when it has an author (a
/// genesis in the trust log). The first opener locks it by adding their genesis,
/// which broadcasts live. Before that (no author) the board is open — plain
/// unsigned writes, anyone with the link reads and edits. A claimed board is
/// **Restricted**: every peer signs its writes and rejects unsigned or
/// unauthorized ones, and content is sealed under the current epoch key, wrapped
/// only to approved devices — so an un-approved device can't read, and a removed
/// device is rotated out of new content. The device identity is always present
/// (persisted); the trust log and the epoch announces persist too, scoped to the
/// board, so a claimed board stays claimed (and readable) across reloads. See
/// `docs/security/`.
pub struct Auth {
    session: AuthSession,
    pub(super) deferred_trust: Vec<TrustEntry>,
    /// What this Auth's trust was last installed from (`install_trust`): a trust refresh that
    /// finds the same in the ledger and localStorage has nothing to install.
    pub(super) installed: Option<InstalledTrust>,
    #[cfg(test)]
    pub(super) legacy_test_storage: bool,
    /// How many times `install_trust` ran on this Auth.
    #[cfg(test)]
    pub(super) installs: usize,
}

impl Auth {
    pub(super) fn new(identity: DeviceKey, binding: BoardBinding) -> Self {
        let mut session = AuthSession::with_identity(identity, binding, AuthConfig::browser());
        session.set_allow_dev_urls(crate::wake::allow_dev_urls());
        Self::from_session(session)
    }

    pub(super) fn from_session(session: AuthSession) -> Self {
        Auth {
            session,
            deferred_trust: Vec::new(),
            installed: None,
            #[cfg(test)]
            legacy_test_storage: false,
            #[cfg(test)]
            installs: 0,
        }
    }

    fn now_ms() -> u64 {
        js_sys::Date::now() as u64
    }

    pub(super) fn identity(&self) -> &DeviceKey {
        self.session.identity().expect("browser Auth always has an identity")
    }

    pub(super) fn binding(&self) -> BoardBinding {
        self.session.binding().expect("browser Auth always has a board binding")
    }

    /// This board's gossip topic (`binding.topic`).
    pub(super) fn topic(&self) -> [u8; 32] {
        self.binding().topic
    }

    pub(crate) fn trust(&self) -> &TrustLog {
        self.session.trust()
    }

    pub(super) fn session(&self) -> &AuthSession {
        &self.session
    }
    pub(super) fn trust_entries(&self) -> &[TrustEntry] {
        self.session.trust_entries()
    }

    pub(super) fn inbox_overflow(&self) -> bool {
        self.session.inbox_overflow()
    }

    pub(super) fn is_pending_member(&self) -> bool {
        self.locked() && !self.authorized()
    }

    pub(super) fn learn_enc_pub(
        &mut self,
        device: [u8; 32],
        pubkey: riftpipe_core::security::keywrap::EncPublic,
    ) {
        self.session.learn_enc_pub(device, pubkey);
    }

    #[cfg(test)]
    pub(super) fn entries(&self) -> &[TrustEntry] {
        self.session.trust_entries()
    }

    pub(super) fn epochs(&self) -> &EpochBook {
        self.session.epochs().expect("browser Auth always has an EpochBook")
    }

    pub(super) fn delegation(&self) -> Option<&ClaimDelegation> {
        self.session.delegation()
    }

    pub(super) fn set_delegation(&mut self, delegation: Option<ClaimDelegation>) {
        self.session.set_delegation(delegation);
    }

    pub(super) fn my_request(&self) -> Option<&JoinRequest> {
        self.session.my_request()
    }

    pub(super) fn claimed_hint(&self) -> bool {
        self.session.claimed_hint()
    }

    #[cfg(test)]
    pub(super) fn writes_held(&self) -> bool {
        self.session.writes_held()
    }

    #[cfg(test)]
    pub(super) fn ask_schedule_mut(&mut self) -> &mut riftpipe_core::security::onboard::AskReannounce {
        self.session.ask_schedule_mut()
    }

    fn apply_effects(&mut self, effects: AuthEffects) -> Accepted {
        #[cfg(test)]
        if self.legacy_test_storage && effects.persist_auth {
            persist_trust_entries(&self.topic(), self.session.trust_entries());
        }
        if effects.persist_epochs {
            persist_epochs(&self.topic(), self.session.epoch_announces());
        }
        if effects.cleared_ask {
            forget_ask(&self.topic());
        }
        if effects.cleared_delegation {
            clear_delegation(&self.topic());
        }
        for notice in effects.notices {
            match notice {
                AuthNotice::ModeChanged(m) => {
                    web_sys::console::info_1(
                        &format!("[access] board access is now {} ({})", m.as_str(), m.describe()).into(),
                    );
                }
                AuthNotice::EpochRotated { seq, wraps, for_restricted } => {
                    if for_restricted {
                        web_sys::console::info_1(
                            &format!("[epoch] rotated to epoch {seq} for the switch to restricted").into(),
                        );
                    } else {
                        web_sys::console::info_1(
                            &format!("[epoch] rotated to epoch {seq} — {wraps} device(s) wrapped in").into(),
                        );
                    }
                }
                AuthNotice::EpochUnheld { seq } => {
                    web_sys::console::info_1(
                        &format!(
                            "[epoch] no key for epoch {seq} — this device is not wrapped in (revoked, or not yet approved)"
                        )
                        .into(),
                    );
                }
                _ => {}
            }
        }
        Accepted {
            apply: effects.admitted_sync.into_iter().map(|(m, _)| m).collect(),
            read_only: effects.read_only_sync.into_iter().map(|(m, _)| m).collect(),
            drop_sync: effects.drop_sync.into_iter().map(|(m, _)| m).collect(),
            send: effects.send.into_iter().map(|(_, m)| m).collect(),
            send_full_state: effects.writes_unheld,
            auth_changed: effects.auth_changed,
        }
    }

    #[cfg(test)]
    pub fn load(identity: DeviceKey, binding: BoardBinding) -> Self {
        let mut a = Self::new(identity, binding);
        a.legacy_test_storage = true;
        for e in load_trust_entries(&binding, &a.my_id(), true) {
            a.add_trust(e);
        }
        a.session.restore_state(AuthState {
            trust: Vec::new(),
            epochs: load_epochs(&binding.topic),
        });
        // Anything this produces is in the book and goes out with the catch-up.
        let fx = a.session.startup();
        let _ = a.apply_effects(fx);
        a.restore_ask();
        a
    }

    /// Ingest a trust entry (idempotent), remember it for neighbor catch-up, and
    /// persist. The wire/load is the source; we persist our own converged view.
    pub fn add_trust(&mut self, e: TrustEntry) {
        let (_, effects) = self.session.add_trust_with_effects(e);
        if self.session.founder().is_some() {
            clear_delegation(&self.topic());
        }
        let _ = self.apply_effects(effects);
    }

    pub(super) fn ingest_gossip_delegation(&mut self, d: ClaimDelegation) -> bool {
        let effects = self.session.ingest_gossip_delegation(d);
        if effects.auth_changed {
            if let Some(stored) = self.session.delegation() {
                persist_delegation(&self.topic(), stored);
            }
            true
        } else {
            false
        }
    }

    /// A board is locked once it has an author (genesis) — or once we know it
    /// was claimed even before its trust log arrives ([`Self::set_claimed_hint`]).
    pub(super) fn locked(&self) -> bool {
        self.session.locked()
    }

    /// The board's OPFS marker says it is claimed: treat it as claimed until the
    /// trust log arrives (restricted, holding no key: nothing goes out unsealed).
    pub fn set_claimed_hint(&mut self) {
        let _ = self.session.mark_claimed_hint();
    }

    /// `true` once, when the board first has a founder and the OPFS claimed
    /// marker hasn't been written yet — the driver writes it.
    pub(super) fn take_claim_to_mark(&mut self) -> bool {
        self.session.take_claim_to_mark()
    }

    /// How this board gates reads and writes — the **only** place the browser
    /// decides: open until claimed (or known claimed via the OPFS hint), then the
    /// Admin-signed general-access setting, defaulting to `Restricted` (see
    /// `core::epoch::board_mode`).
    pub(super) fn mode(&self) -> AccessMode {
        self.session.mode()
    }

    /// Can we read new content? Always on an open or Viewer board; on a restricted
    /// one only while we hold the latest epoch key.
    pub(super) fn can_read(&self) -> bool {
        self.session.can_read()
    }

    /// May this device's edits go out (UI: `canWrite`)?
    pub(super) fn can_write(&self) -> bool {
        self.session.can_write()
    }

    /// View-only (Anyone with link: Viewer, and not an authorized member):
    /// reads stay live, local edits are never sent.
    pub(super) fn view_only(&self) -> bool {
        self.session.view_only()
    }

    pub(super) fn my_id(&self) -> [u8; 32] {
        self.identity().id()
    }

    pub(super) fn authorized(&self) -> bool {
        self.session.me_authorized()
    }

    pub(super) fn is_author(&self) -> bool {
        self.session.is_author()
    }

    pub(super) fn is_admin(&self) -> bool {
        self.session.is_admin()
    }

    pub(crate) fn can_claim(&self) -> bool {
        self.session.can_claim()
    }

    pub(super) fn fresh_nonce() -> [u8; 16] {
        let mut nonce = [0u8; 16];
        nonce.copy_from_slice(&riftpipe_core::security::crypto::generate_secret()[..16]);
        nonce
    }

    /// Become the board's author (lock it) if it has none yet, minting epoch 1.
    /// Returns the genesis + epoch announce to broadcast.
    #[cfg(test)]
    pub(super) fn lock_as_author(&mut self) -> Option<Accepted> {
        let effects = self.session.claim(None)?;
        Some(self.apply_effects(effects))
    }

    /// Grant `device` Member access (we must be an Admin) and wrap it into the
    /// current epoch if we know its encryption key. Returns what to broadcast.
    #[cfg(test)]
    pub(super) fn make_grant(&mut self, device: [u8; 32]) -> Option<Accepted> {
        self.grant_role(device, Role::Member)
    }

    /// Grant `device` a specific `role` (`Admin`, `Member`, or `Viewer`) and wrap it
    /// into the current epoch if we know its encryption key.
    #[cfg(test)]
    pub(super) fn grant_role(&mut self, device: [u8; 32], role: Role) -> Option<Accepted> {
        let effects = self.session.grant(device, role, Self::fresh_nonce())?;
        Some(self.apply_effects(effects))
    }

    /// Grant `device` `Role::Drop` restricted to canonical directory `prefix` and wrap
    /// it into the current epoch if we know its encryption key.
    #[cfg(test)]
    pub(super) fn grant_drop(&mut self, device: [u8; 32], prefix: String) -> Option<Accepted> {
        let effects = self.session.grant_drop(device, prefix, Self::fresh_nonce())?;
        Some(self.apply_effects(effects))
    }

    /// Remove `device` (we must be an Admin; never the founder, never ourselves):
    /// a signed revoke, then a rotation to a new epoch it isn't wrapped into, so it
    /// can't read anything new. Returns what to broadcast.
    pub(super) fn prepare_revoke(&self, device: [u8; 32]) -> Option<TrustEntry> {
        self.session.prepare_revoke(device, Self::fresh_nonce())
    }

    #[cfg(test)]
    pub(super) fn make_revoke(&mut self, device: [u8; 32]) -> Option<Accepted> {
        let effects = self.session.revoke(device, Self::fresh_nonce())?;
        Some(self.apply_effects(effects))
    }

    /// Move the general-access dial to `mode` (we must be an Admin of a claimed board): a
    /// signed `Access` entry; entering Restricted from a link mode also rotates the epoch.
    /// `None` if we can't, or it's already `mode`.
    #[cfg(test)]
    pub(super) fn set_access(&mut self, mode: AccessMode) -> Option<Accepted> {
        let effects = self.session.set_access(mode, Self::fresh_nonce())?;
        Some(self.apply_effects(effects))
    }

    /// "Claim with passkey": claim the board if unclaimed, then register `cred`.
    /// `(registered, what to broadcast)` — broadcast even when registration fails
    /// (the claim itself must still go out).
    #[cfg(test)]
    pub(super) fn claim_with_passkey(&mut self, cred: PasskeyCredential) -> (bool, Accepted) {
        let (ok, effects) = self.session.claim_with_passkey(cred, Self::fresh_nonce());
        (ok, self.apply_effects(effects))
    }

    /// Registered passkeys that can link a device from relying party `rp_id`: their
    /// registrant is still an Admin, and a credential asserts only on its own RP id.
    pub(super) fn passkeys_for(&self, rp_id: &str) -> Vec<PasskeyCredential> {
        self.session.passkeys_for(rp_id)
    }

    /// What a passkey-link ceremony needs: `(challenge, nonce, credentials to allow)`.
    /// `None` if there's nothing to link: no genesis yet, already authorized, or no
    /// passkey registered for `rp_id`.
    pub(super) fn passkey_link_ask(&self, rp_id: &str) -> Option<([u8; 32], [u8; 16], Vec<PasskeyCredential>)> {
        self.session.passkey_link_ask(rp_id, Self::fresh_nonce())
    }

    /// Join with a passkey assertion (from the ceremony `passkey_link_ask` set up).
    #[cfg(test)]
    pub(super) fn link_by_passkey(&mut self, cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion) -> Option<Accepted> {
        let effects = self.session.link_by_passkey(cred_id, nonce, assertion)?;
        Some(self.apply_effects(effects))
    }

    /// Wrap an outgoing write: a `SignedSync` when the mode requires signed writes,
    /// else a plain `Sync` — then, on a restricted board, sealed under the latest
    /// epoch we hold. `None` when restricted and we hold no epoch key (the edit
    /// stays in the syncer and goes out with our full state once we're wrapped in),
    /// and for anything but a read request while view-only.
    pub(super) fn sign(&self, msg: SyncMsg) -> Option<MeshMsg> {
        self.session.sign_mesh(msg)
    }

    /// Ask to become a writer on a locked board: build a join request signed with
    /// display name `name`, remember it for re-announce, and return it to broadcast.
    /// `None` when there's nothing to ask (open board, or we're already authorized).
    pub(super) fn request_access(&mut self, name: &str) -> Option<MeshMsg> {
        let effects = self.session.request_access(name, Self::now_ms())?;
        if let Some(req) = self.session.my_request() {
            persist_ask(&self.topic(), req);
        }
        let acc = self.apply_effects(effects);
        acc.send.into_iter().next()
    }

    /// Our ask while it still stands: on a claimed board we're not authorized on.
    #[cfg(test)]
    pub(super) fn pending_ask(&self) -> Option<MeshMsg> {
        self.session.pending_ask()
    }

    /// The backed-off re-announce of our pending ask, if it's due at `now` (the driver's tick):
    /// gossip is ephemeral, so an ask made while no Admin was listening is otherwise lost.
    pub(super) fn ask_due(&mut self, now: u64) -> Option<MeshMsg> {
        self.session.ask_due(now)
    }

    /// An Admin's trust / epoch state just reached us: re-send our pending ask now.
    pub(super) fn ask_nudge(&mut self) -> Option<MeshMsg> {
        self.session.ask_nudge(Self::now_ms())
    }

    /// Reload: pick our persisted ask on this board back up — still waiting, same safety
    /// code — unless we've been granted since (then it's dropped).
    pub(super) fn restore_ask(&mut self) {
        let Some(req) = load_ask(&self.topic()) else { return };
        if !self.session.restore_ask(req, Self::now_ms()) {
            forget_ask(&self.topic());
        }
    }

    /// Pending asks awaiting our approval (only meaningful when we can grant).
    pub(super) fn pending(&self) -> Vec<&JoinRequest> {
        self.session.pending_requests().iter().map(|p| &p.request).collect()
    }

    /// Authorized devices with their roles, sorted by id.
    pub(super) fn members(&self) -> Vec<([u8; 32], Role)> {
        self.session.members()
    }

    /// The messages to catch a neighbor up (gossip is ephemeral): every trust
    /// entry, then every accepted epoch announce (trust first, so their signers
    /// are known Admins), plus our own outstanding ask so a late-arriving owner
    /// sees it.
    #[cfg(test)]
    pub(super) fn catchup(&self) -> Vec<MeshMsg> {
        self.session.auth_catchup(true)
    }

    /// Auth-aware receive for every data message (`Trust` / `Request` / `Epoch` /
    /// `Sealed` / `Sync` / `SignedSync`): ingest auth state, or gate content and
    /// return it to apply. On a restricted board reads are epoch-gated: only
    /// `Sealed` content is accepted, and only if we hold its epoch key.
    pub(super) fn accept(&mut self, gm: MeshMsg) -> Accepted {
        // Production trust mutations must flow through `RecoveryLock` (`update_trust_locked`),
        // never mutating `Auth` directly from `accept()`.
        #[cfg(not(test))]
        if matches!(gm, MeshMsg::Trust(_)) {
            return Accepted::default();
        }
        let effects = self.session.accept(gm, Self::now_ms());
        if self.session.founder().is_some() {
            clear_delegation(&self.topic());
        }
        self.apply_effects(effects)
    }
}

impl Auth {
    /// Another tab of this browser persisted board state (a `storage` event for
    /// `key` = `value`): feed it in as if it arrived over gossip, so a tab opened
    /// before a claim / grant / revoke / rotation in a sibling tab picks it up
    /// (and stops writing plaintext) without waiting for the swarm.
    #[cfg(test)]
    pub(super) fn sync_from_storage(&mut self, key: &str, value: &str) -> Accepted {
        let mut acc = Accepted::default();
        if key == trust_store_key(&self.topic()) {
            let entries = decode_hex_postcard::<Vec<TrustEntry>>(value).unwrap_or_default();
            // The sibling stored its epochs right after its trust change: take
            // them before maintenance, or this tab (same device — so also the
            // founder) would mint a duplicate epoch of its own.
            let stored_epochs = load_epochs(&self.topic());
            let effects = self.session.install_authoritative_trust(&entries, stored_epochs, false);
            if self.session.founder().is_some() {
                clear_delegation(&self.topic());
            }
            acc = self.apply_effects(effects);
        } else if key == epoch_store_key(&self.topic()) {
            for a in decode_hex_postcard::<Vec<EpochAnnounce>>(value).unwrap_or_default() {
                acc.merge(self.accept(MeshMsg::Epoch(a)));
            }
        }
        acc
    }
}

pub(super) const SAVE_AUTH_ERROR: &str = "Unable to save board access. Check browser storage and retry.";
pub(super) const SAVE_REVOKE_ERROR: &str = "Unable to save removal. Check browser storage and retry.";
/// `lockBoard()` (and a passkey claim) on a board this session joined by a link, before it
/// has caught up with the link's host or another peer holding the board's full auth log (see
/// `MeshText::claim_waits_for_catch_up`).
pub(super) const CLAIM_SYNCING_ERROR: &str =
    "Board still syncing: a device that joined by a link can claim the board once it has caught up with the link's host or another member that has the board's full auth log.";
pub(super) const CLAIM_CREATOR_ONLY_ERROR: &str =
    "Only the board's creator (or a delegated device) can claim this board.";

pub(super) fn storage_error(message: &str) -> JsValue { JsValue::from_str(message) }

impl Auth {
    pub(crate) async fn load_authoritative(identity: DeviceKey, binding: BoardBinding, claimed: bool) -> Result<Self, JsValue> {
        with_recovery_lock(binding.topic, move |lock| async move {
            let mut a = Self::new(identity, binding);
            if claimed { a.set_claimed_hint(); }
            let state = load_trust_locked(&lock, binding, a.my_id()).await?;
            ordered_auth(binding, a.identity().seed(), state.accepted_trust().expect("initialized trust"))?;
            a.install_trust(&state, Vec::new(), false);
            if !a.locked() {
                a.set_delegation(load_delegation(&binding, &a.my_id()));
            }
            a.restore_ask();
            Ok(a)
        }).await.map_err(|e| {
            web_sys::console::warn_1(&e);
            storage_error(SAVE_AUTH_ERROR)
        })
    }

    pub(super) fn install_trust(&mut self, state: &RecoveryState, deferred: Vec<TrustEntry>, rotate: bool) -> Accepted {
        #[cfg(test)]
        {
            self.installs += 1;
        }
        let entries = state.accepted_trust().expect("initialized trust");
        self.deferred_trust = deferred;
        let stored_epochs = load_epochs(&self.topic());
        let effects = self.session.install_authoritative_trust(entries, stored_epochs, rotate);
        if self.session.founder().is_some() {
            clear_delegation(&self.topic());
        }
        let acc = self.apply_effects(effects);
        // Read last: epochs this install stored itself are already in this Auth's book.
        self.installed = Some(InstalledTrust::read(&self.topic(), state));
        acc
    }
}
