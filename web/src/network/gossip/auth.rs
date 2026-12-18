//! Board trust/epoch/access/passkey authorization state machine (`Auth`) for browser mesh sessions.

use super::store::{
    clear_delegation, forget_ask, load_ask, load_delegation, load_epochs, load_trust_locked,
    ordered_auth, persist_ask, persist_delegation, persist_epochs, trust_entry_id, InstalledTrust,
};
#[cfg(test)]
use super::store::{
    decode_hex_postcard, epoch_store_key, load_trust_entries, persist_trust_entries,
    trust_store_key,
};
use crate::sync::recovery::with_recovery_lock;
use riftpipe_core::security::epoch::{
    board_mode, AccessMode, AccessResend, Admit, AuthResend, EpochBook, Ingested, Writer,
};
#[cfg(test)]
use riftpipe_core::security::epoch::EpochAnnounce;
use riftpipe_core::security::identity::{
    passkey_link_challenge, BoardBinding, ClaimDelegation, DeviceKey, Role, TrustEntry, TrustLog,
};
use riftpipe_core::security::onboard::{
    clean_name, is_canonical_name, AskReannounce, JoinRequest,
};
use riftpipe_core::security::passkey::PasskeyCredential;
#[cfg(test)]
use riftpipe_core::security::passkey::PasskeyAssertion;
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
    pub(super) send: Vec<MeshMsg>,
    pub(super) send_full_state: bool,
}

impl Accepted {
    pub(super) fn merge(&mut self, o: Accepted) {
        self.apply.extend(o.apply);
        self.read_only.extend(o.read_only);
        self.send.extend(o.send);
        self.send_full_state |= o.send_full_state;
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
    pub(super) identity: DeviceKey,
    /// The board's trust-root binding — gossip topic (`H(secret)`) and, for v2
    /// boards, the creating device — scopes the persisted trust log and epochs
    /// to this board and decides which genesis entry this peer may sign.
    pub(super) binding: BoardBinding,
    /// A creator-signed `ClaimDelegation` for this device, cached across reloads
    /// until this board has a founder (`install_trust`/`add_trust` clear it).
    pub(super) delegation: Option<ClaimDelegation>,
    pub(super) trust: TrustLog,
    pub(super) entries: Vec<TrustEntry>,
    pub(super) seen: std::collections::HashSet<[u8; 32]>,
    /// Epoch keys this device can open, and (as owner) whom to wrap next.
    pub(super) epochs: EpochBook,
    /// Access requests received from would-be writers (owner side), deduped by
    /// requesting device id — the "someone asked" inbox the UI renders.
    pub(super) requests: Vec<JoinRequest>,
    /// Our own outstanding access request (viewer side), re-announced (see
    /// `ask_schedule`) so a late-arriving owner still sees it. Persisted per board
    /// (`ASK_STORE_PREFIX`); cleared once granted.
    pub(super) my_request: Option<JoinRequest>,
    /// When to re-announce `my_request`.
    pub(super) ask_schedule: AskReannounce,
    /// This board is known to be claimed (an OPFS marker next to its files)
    /// even if the trust log hasn't arrived — e.g. localStorage was cleared but
    /// OPFS kept. Treated as claimed: nothing goes out in plaintext and the
    /// Claim button can't race the real founder.
    pub(super) claimed_hint: bool,
    /// The OPFS claimed-marker is (being) written for this board.
    pub(super) claim_marked: bool,
    /// Admin: when to re-send our auth state to a wrapped member that still asks.
    pub(super) auth_resend: AuthResend,
    /// When to re-send the winning `Access` entry to a member writing in another mode's format.
    pub(super) access_resend: AccessResend,
    /// The mode last acted on (see note_mode_change).
    pub(super) last_mode: AccessMode,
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
        let epochs = EpochBook::new(&identity);
        let mut trust = TrustLog::new();
        trust.set_board(binding);
        Auth {
            identity,
            binding,
            delegation: None,
            trust,
            entries: Vec::new(),
            seen: Default::default(),
            epochs,
            requests: Vec::new(),
            my_request: None,
            ask_schedule: AskReannounce::default(),
            claimed_hint: false,
            claim_marked: false,
            auth_resend: AuthResend::new(),
            access_resend: AccessResend::new(),
            last_mode: AccessMode::LinkEditor,
            deferred_trust: Vec::new(),
            installed: None,
            #[cfg(test)]
            legacy_test_storage: false,
            #[cfg(test)]
            installs: 0,
        }
    }

    /// This board's gossip topic (`binding.topic`).
    pub(super) fn topic(&self) -> [u8; 32] {
        self.binding.topic
    }

    #[cfg(test)]
    pub fn load(identity: DeviceKey, binding: BoardBinding) -> Self {
        let mut a = Self::new(identity, binding);
        a.legacy_test_storage = true;
        for e in load_trust_entries(&binding, &a.identity.id(), true) {
            a.add_trust(e);
        }
        for an in load_epochs(&binding.topic) {
            a.epochs.ingest(an, &a.trust);
        }
        a.last_mode = a.mode();
        // Anything this produces is in the book and goes out with the catch-up.
        let _ = a.maintain();
        a.restore_ask();
        a
    }

    /// Ingest a trust entry (idempotent), remember it for neighbor catch-up, and
    /// persist. The wire/load is the source; we persist our own converged view.
    pub fn add_trust(&mut self, e: TrustEntry) {
        // An equivalent of an entry already applied (a passkey link re-sent with the
        // other valid ECDSA signature) is nothing new: don't store or re-send it.
        if self.trust.holds(&e) {
            return;
        }
        // Only applied entries are stored, persisted and re-sent: one still waiting for
        // its signer stays in the (capped) trust-log buffer until it applies.
        if self.trust.apply(e.clone()) {
            self.store_entry(e);
        }
        for d in self.trust.take_newly_applied() {
            self.store_entry(d);
        }
        #[cfg(test)]
        if self.legacy_test_storage {
            persist_trust_entries(&self.topic(), &self.entries);
        }
        // A grant may have resolved pending asks: drop any request whose device
        // is now authorized, and clear our own once we're in.
        let trust = &self.trust;
        self.requests.retain(|r| !trust.is_authorized(&r.device_id));
        if self.my_request.is_some() && self.trust.is_authorized(&self.my_id()) {
            self.my_request = None;
            self.ask_schedule.clear();
            forget_ask(&self.topic());
        }
        if self.trust.founder().is_some() {
            self.delegation = None;
            clear_delegation(&self.topic());
        }
    }

    pub(super) fn ingest_gossip_delegation(&mut self, d: ClaimDelegation) -> bool {
        let Some(creator) = self.binding.creator else { return false };
        if !self.locked()
            && d.delegate == self.my_id()
            && self.delegation.is_none()
            && d.verify(&self.topic(), &creator)
        {
            persist_delegation(&self.topic(), &d);
            self.delegation = Some(d);
            true
        } else {
            false
        }
    }

    /// Remember an applied trust entry for catch-up (deduped); `true` if new.
    pub(super) fn store_entry(&mut self, e: TrustEntry) -> bool {
        let fresh = self.seen.insert(trust_entry_id(&e));
        if fresh {
            self.entries.push(e);
        }
        fresh
    }

    /// Repair for a member that missed an `Access` entry (see `AccessResend`): `gm` is
    /// content an authorized peer sent in another mode's format than ours. Re-sends our
    /// winning entry.
    pub(super) fn access_repair(&mut self, gm: &MeshMsg, acc: &mut Accepted) {
        let MeshMsg::SignedSync(sw) = gm else { return };
        let Some(author) = sw.author_verified() else { return };
        let me = Some(self.my_id());
        if let Some(entry) = self.access_resend.due(&author, me, &self.trust, js_sys::Date::now() as u64) {
            acc.send.push(MeshMsg::Trust(entry));
        }
    }

    /// A board is locked once it has an author (genesis) — or once we know it
    /// was claimed even before its trust log arrives ([`Self::set_claimed_hint`]).
    pub(super) fn locked(&self) -> bool {
        self.trust.founder().is_some() || self.claimed_hint
    }

    /// The board's OPFS marker says it is claimed: treat it as claimed until the
    /// trust log arrives (restricted, holding no key: nothing goes out unsealed).
    pub fn set_claimed_hint(&mut self) {
        self.claimed_hint = true;
        self.claim_marked = true;
    }

    /// `true` once, when the board first has a founder and the OPFS claimed
    /// marker hasn't been written yet — the driver writes it.
    pub(super) fn take_claim_to_mark(&mut self) -> bool {
        let due = self.trust.founder().is_some() && !self.claim_marked;
        self.claim_marked |= due;
        due
    }

    /// How this board gates reads and writes — the **only** place the browser
    /// decides: open until claimed (or known claimed via the OPFS hint), then the
    /// Admin-signed general-access setting, defaulting to `Restricted` (see
    /// `core::epoch::board_mode`).
    pub(super) fn mode(&self) -> AccessMode {
        board_mode(&self.trust, self.claimed_hint)
    }

    /// Can we read new content? Always on an open or Viewer board; on a restricted
    /// one only while we hold the latest epoch key.
    pub(super) fn can_read(&self) -> bool {
        !self.mode().seals_content() || self.epochs.holds_latest()
    }

    /// A link-holder on an Anyone-with-link Viewer board that isn't a member.
    pub(super) fn view_only(&self) -> bool {
        self.mode() == AccessMode::LinkViewer && !self.authorized()
    }

    /// May this device's edits go out (UI: `canWrite`)?
    pub(super) fn can_write(&self) -> bool {
        self.mode() == AccessMode::LinkEditor || self.authorized()
    }

    /// The dial moved: log it, and — unless view-only — ask for our full state wrapped for the
    /// new mode, so newly admitted readers catch up and peers that missed the switch are repaired.
    pub(super) fn note_mode_change(&mut self, acc: &mut Accepted) {
        let m = self.mode();
        if m == self.last_mode {
            return;
        }
        self.last_mode = m;
        web_sys::console::info_1(&format!("[access] board access is now {} ({})", m.as_str(), m.describe()).into());
        if !self.view_only() {
            acc.send_full_state = true;
        }
    }

    pub(super) fn my_id(&self) -> [u8; 32] {
        self.identity.id()
    }
    pub(super) fn authorized(&self) -> bool {
        self.trust.is_authorized(&self.my_id())
    }
    pub(super) fn is_author(&self) -> bool {
        self.trust.founder() == Some(self.my_id())
    }
    pub(super) fn is_admin(&self) -> bool {
        self.trust.role(&self.my_id()) == Some(Role::Admin)
    }
    pub(crate) fn can_claim(&self) -> bool {
        !self.locked()
            && match self.binding.creator {
                None => true,
                Some(c) => self.my_id() == c || self.delegation.is_some(),
            }
    }

    pub(super) fn make_genesis(&self) -> TrustEntry {
        if self.binding.creator.is_some() {
            let delegation = if self.binding.creator == Some(self.my_id()) {
                None
            } else {
                self.delegation.clone()
            };
            self.identity.bound_genesis(&self.topic(), delegation)
        } else {
            self.identity.genesis()
        }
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
        if self.locked() {
            return None;
        }
        let g = self.make_genesis();
        self.add_trust(g.clone());
        self.last_mode = self.mode();
        let mut acc = self.maintain();
        acc.send.insert(0, MeshMsg::Trust(g));
        Some(acc)
    }

    /// Grant `device` Member access (we must be an Admin) and wrap it into the
    /// current epoch if we know its encryption key. Returns what to broadcast.
    #[cfg(test)]
    pub(super) fn make_grant(&mut self, device: [u8; 32]) -> Option<Accepted> {
        if !self.is_admin() {
            return None;
        }
        let e = self.identity.grant(device, Role::Member, Self::fresh_nonce());
        self.add_trust(e.clone());
        let mut acc = self.maintain();
        acc.send.insert(0, MeshMsg::Trust(e));
        Some(acc)
    }

    /// Remove `device` (we must be an Admin; never the founder, never ourselves):
    /// a signed revoke, then a rotation to a new epoch it isn't wrapped into, so it
    /// can't read anything new. Returns what to broadcast.
    pub(super) fn prepare_revoke(&self, device: [u8; 32]) -> Option<TrustEntry> {
        if !self.is_admin() || self.trust.founder() == Some(device) || device == self.my_id() {
            return None;
        }
        Some(self.identity.revoke(device, Self::fresh_nonce()))
    }

    #[cfg(test)]
    pub(super) fn make_revoke(&mut self, device: [u8; 32]) -> Option<Accepted> {
        let e = self.prepare_revoke(device)?;
        self.add_trust(e.clone());
        let mut acc = self.maintain();
        acc.send.insert(0, MeshMsg::Trust(e));
        Some(acc)
    }

    /// Move the general-access dial to `mode` (we must be an Admin of a claimed board): a
    /// signed `Access` entry; entering Restricted from a link mode also rotates the epoch.
    /// `None` if we can't, or it's already `mode`.
    #[cfg(test)]
    pub(super) fn set_access(&mut self, mode: AccessMode) -> Option<Accepted> {
        if !self.is_admin() || self.mode() == mode {
            return None;
        }
        let old = self.mode();
        let clock = self.trust.next_access_clock()?;
        let e = self.identity.set_access(mode, clock, Self::fresh_nonce());
        self.add_trust(e.clone());
        let mut acc = Accepted { send: vec![MeshMsg::Trust(e)], ..Default::default() };
        if old != AccessMode::Restricted && mode == AccessMode::Restricted {
            if let Some(a) = self.epochs.rotate(&self.identity, &self.trust) {
                web_sys::console::info_1(&format!("[epoch] rotated to epoch {} for the switch to restricted", a.seq).into());
                persist_epochs(&self.topic(), self.epochs.announces());
                acc.send.push(MeshMsg::Epoch(a));
            }
        }
        acc.merge(self.maintain());
        self.note_mode_change(&mut acc);
        Some(acc)
    }

    /// Register `cred` as a board passkey conferring Admin (we must be an Admin): a
    /// device of ours presenting an assertion from it later joins with no approve click.
    /// `None` if we can't, or it's already registered.
    #[cfg(test)]
    pub(super) fn register_passkey(&mut self, cred: PasskeyCredential) -> Option<Accepted> {
        if !self.is_admin() || self.trust.passkeys().iter().any(|(c, _)| c.id == cred.id) {
            return None;
        }
        let e = self.identity.register_passkey(cred, Role::Admin, Self::fresh_nonce());
        self.add_trust(e.clone());
        Some(Accepted { send: vec![MeshMsg::Trust(e)], ..Default::default() })
    }

    /// "Claim with passkey": claim the board if unclaimed, then register `cred`.
    /// `(registered, what to broadcast)` — broadcast even when registration fails
    /// (the claim itself must still go out).
    #[cfg(test)]
    pub(super) fn claim_with_passkey(&mut self, cred: PasskeyCredential) -> (bool, Accepted) {
        let mut acc = Accepted::default();
        if !self.locked() {
            if let Some(l) = self.lock_as_author() {
                acc.merge(l);
            }
        }
        let reg = self.register_passkey(cred);
        let ok = reg.is_some();
        acc.merge(reg.unwrap_or_default());
        (ok, acc)
    }

    /// Registered passkeys that can link a device from relying party `rp_id`: their
    /// registrant is still an Admin, and a credential asserts only on its own RP id.
    pub(super) fn passkeys_for(&self, rp_id: &str) -> Vec<PasskeyCredential> {
        self.trust.linking_passkeys().into_iter().filter(|c| c.rp_id == rp_id).collect()
    }

    /// What a passkey-link ceremony needs: `(challenge, nonce, credentials to allow)`.
    /// `None` if there's nothing to link: no genesis yet, already authorized, or no
    /// passkey registered for `rp_id`.
    pub(super) fn passkey_link_ask(&self, rp_id: &str) -> Option<([u8; 32], [u8; 16], Vec<PasskeyCredential>)> {
        let founder = self.trust.founder()?;
        if self.authorized() {
            return None;
        }
        let creds = self.passkeys_for(rp_id);
        if creds.is_empty() {
            return None;
        }
        let nonce = Self::fresh_nonce();
        Some((passkey_link_challenge(&self.topic(), &founder, &self.my_id(), &nonce), nonce, creds))
    }

    /// Join with a passkey assertion (from the ceremony `passkey_link_ask` set up). It
    /// is verified locally first, so an assertion that doesn't verify is neither
    /// stored nor sent. One that verifies but doesn't authorize us yet (its
    /// registrant isn't an Admin in our log) is kept in the log — it applies if that
    /// changes — but not sent. On success: the `PasskeyLink` entry, then our read
    /// request (so an online Admin wraps us into the current epoch). `None` unless
    /// it authorized us.
    #[cfg(test)]
    pub(super) fn link_by_passkey(&mut self, cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion) -> Option<Accepted> {
        let founder = self.trust.founder()?;
        let (cred, _) = self.trust.passkeys().into_iter().find(|(c, _)| c.id == cred_id)?;
        if !cred.verify(&assertion, &passkey_link_challenge(&self.topic(), &founder, &self.my_id(), &nonce)) {
            return None;
        }
        let e = TrustEntry::PasskeyLink { device: self.my_id(), cred_id, nonce, assertion };
        self.add_trust(e.clone());
        if !self.authorized() {
            return None;
        }
        let mut acc = self.maintain();
        acc.send.insert(0, MeshMsg::Trust(e));
        acc.send.extend(self.read_request());
        Some(acc)
    }

    /// Wrap an outgoing write: a `SignedSync` when the mode requires signed writes,
    /// else a plain `Sync` — then, on a restricted board, sealed under the latest
    /// epoch we hold. `None` when restricted and we hold no epoch key (the edit
    /// stays in the syncer and goes out with our full state once we're wrapped in),
    /// and for anything but a read request while view-only.
    pub(super) fn sign(&self, msg: SyncMsg) -> Option<MeshMsg> {
        if self.view_only() && !msg.is_read_request() {
            return None;
        }
        let mode = self.mode();
        let signed = if mode.requires_signed_writes() {
            let payload = postcard::to_allocvec(&msg).unwrap_or_default();
            MeshMsg::SignedSync(self.identity.sign_write(payload))
        } else {
            MeshMsg::Sync(msg)
        };
        if mode.seals_content() {
            self.epochs.seal(&signed, &self.trust)
        } else {
            Some(signed)
        }
    }

    /// Ask to become a writer on a locked board: build a join request signed with
    /// display name `name` (cleaned to the canonical form every peer accepts, see
    /// `is_canonical_name`), remember it for re-announce, and return it to
    /// broadcast. `None` when there's nothing to ask (open board, or we're
    /// already authorized).
    pub(super) fn request_access(&mut self, name: &str) -> Option<MeshMsg> {
        if !self.locked() || self.authorized() {
            return None;
        }
        let req = JoinRequest::create(&self.identity, clean_name(name));
        persist_ask(&self.topic(), &req);
        self.my_request = Some(req.clone());
        self.ask_schedule.on_sent(js_sys::Date::now() as u64);
        Some(MeshMsg::Request(req))
    }

    /// Our ask while it still stands: on a claimed board we're not authorized on.
    pub(super) fn pending_ask(&self) -> Option<MeshMsg> {
        if !self.locked() || self.authorized() {
            return None;
        }
        self.my_request.clone().map(MeshMsg::Request)
    }

    /// The backed-off re-announce of our pending ask, if it's due at `now` (the driver's tick):
    /// gossip is ephemeral, so an ask made while no Admin was listening is otherwise lost.
    pub(super) fn ask_due(&mut self, now: u64) -> Option<MeshMsg> {
        let ask = self.pending_ask()?;
        self.ask_schedule.due(now).then_some(ask)
    }

    /// An Admin's trust / epoch state just reached us (it came online, e.g. reloaded, and
    /// flooded its catch-up): re-send our pending ask now. iroh-gossip raises NeighborUp only
    /// on the side that sees the new peer, so this is how a requester learns of an owner who
    /// came back.
    pub(super) fn ask_nudge(&mut self) -> Option<MeshMsg> {
        let ask = self.pending_ask()?;
        self.ask_schedule.nudge(js_sys::Date::now() as u64).then_some(ask)
    }

    /// Reload: pick our persisted ask on this board back up — still waiting, same safety
    /// code — unless we've been granted since (then it's dropped).
    pub(super) fn restore_ask(&mut self) {
        let Some(req) = load_ask(&self.topic()) else { return };
        if req.device_id != self.my_id() || !req.verify() || self.authorized() {
            forget_ask(&self.topic());
            return;
        }
        self.my_request = Some(req);
        self.ask_schedule.on_sent(js_sys::Date::now() as u64);
    }

    /// Our signed join request while we're approved but can't read or write yet (a
    /// gated mode, not holding the latest epoch key) — broadcast to the whole swarm
    /// so an Admin (maybe not a direct neighbor) learns our encryption key and wraps us in.
    pub(super) fn read_request(&self) -> Option<MeshMsg> {
        (self.mode() != AccessMode::LinkEditor && self.authorized() && !self.epochs.holds_latest())
            .then(|| MeshMsg::Request(JoinRequest::create(&self.identity, String::new())))
    }

    /// Record an incoming access request: an authentic one with a canonical name
    /// (`is_canonical_name`: the safety code hashes the signed name, so the name
    /// shown must be exactly that) teaches the epoch book the device's encryption
    /// key (owner side: whom to wrap); it joins the inbox if the device isn't
    /// already authorized. One entry per device: a re-signed request (new name)
    /// replaces the older one, so the inbox shows the code the requester shows.
    pub(super) fn ingest_request(&mut self, req: JoinRequest) {
        if !req.verify() || !is_canonical_name(&req.name) {
            return;
        }
        self.epochs.learn_request(&req);
        if self.trust.is_authorized(&req.device_id) {
            return;
        }
        match self.requests.iter_mut().find(|r| r.device_id == req.device_id) {
            Some(old) => *old = req,
            None => self.requests.push(req),
        }
    }

    /// Pending asks awaiting our approval (only meaningful when we can grant).
    pub(super) fn pending(&self) -> &[JoinRequest] {
        &self.requests
    }

    /// Authorized devices with their roles, sorted by id.
    pub(super) fn members(&self) -> Vec<([u8; 32], Role)> {
        self.trust.devices()
    }

    /// The messages to catch a neighbor up (gossip is ephemeral): every trust
    /// entry, then every accepted epoch announce (trust first, so their signers
    /// are known Admins), plus our own outstanding ask so a late-arriving owner
    /// sees it.
    pub(super) fn catchup(&self) -> Vec<MeshMsg> {
        let mut out: Vec<MeshMsg> = self.entries.iter().cloned().map(MeshMsg::Trust).collect();
        out.extend(self.epochs.announces().iter().cloned().map(MeshMsg::Epoch));
        if !self.authorized() {
            if let Some(req) = &self.my_request {
                out.push(MeshMsg::Request(req.clone()));
            }
        }
        out
    }

    /// Classify content (already opened if it arrived sealed) through the write gate
    /// (`AccessMode::admit`): into `acc.apply`, into `acc.read_only`, or dropped. A
    /// signed write whose signature doesn't verify is dropped.
    pub(super) fn admit_into(&self, gm: MeshMsg, acc: &mut Accepted) {
        let (msg, writer) = match gm {
            MeshMsg::Sync(s) => (s, Writer::Unsigned),
            MeshMsg::SignedSync(sw) => {
                let Some(author) = sw.author_verified() else { return };
                let Ok(m) = postcard::from_bytes::<SyncMsg>(&sw.payload) else { return };
                (m, Writer::Signed { authorized: self.trust.is_authorized(&author) })
            }
            _ => return,
        };
        match self.mode().admit(&msg, writer) {
            Admit::Apply => acc.apply.push(msg),
            Admit::ReadOnly => acc.read_only.push(msg),
            Admit::Drop => {}
        }
    }

    /// Admin repair for lost auth state (see `AuthResend`): a wrapped member that
    /// still asks gets our trust log and the latest epoch's announces again.
    pub(super) fn auth_resend(&mut self, requester: [u8; 32]) -> Vec<MeshMsg> {
        let now = js_sys::Date::now() as u64;
        if !self.auth_resend.due(&requester, &self.my_id(), &self.trust, &self.epochs, now) {
            return Vec::new();
        }
        let trust = self.entries.iter().cloned().map(MeshMsg::Trust);
        trust.chain(self.epochs.latest_announces().into_iter().map(MeshMsg::Epoch)).collect()
    }

    /// Admin housekeeping on a claimed board, any access mode (see
    /// `EpochBook::maintain`): the founder mints epoch 1, an epoch still wrapping a
    /// revoked device is rotated away, newly authorized devices are wrapped in (then
    /// our full state goes out so they catch up). Empty on an open board or for non-admins.
    pub(super) fn maintain(&mut self) -> Accepted {
        let mut acc = Accepted::default();
        if self.trust.founder().is_none() {
            return acc;
        }
        let m = self.epochs.maintain(&self.identity, &self.trust);
        if let Some((seq, n)) = m.rotated {
            web_sys::console::info_1(&format!("[epoch] rotated to epoch {seq} — {n} device(s) wrapped in").into());
        }
        if !m.announces.is_empty() {
            persist_epochs(&self.topic(), self.epochs.announces());
        }
        acc.send = m.announces.into_iter().map(MeshMsg::Epoch).collect();
        acc.send_full_state = m.added > 0;
        acc
    }

    /// Are our writes held back right now (restricted, and `EpochBook::can_seal`
    /// says no: no key, the epoch we hold isn't the latest, or it still wraps a
    /// revoked device — or view-only on a Viewer board)?
    pub(super) fn writes_held(&self) -> bool {
        (self.mode().seals_content() && !self.epochs.can_seal(&self.trust)) || self.view_only()
    }

    /// A hold that lifted without a new key (e.g. the revoked device was
    /// re-granted before the rotation reached us): send the held writes too.
    pub(super) fn release_if_unheld(&self, was_held: bool, acc: &mut Accepted) {
        if was_held && !self.writes_held() {
            acc.send_full_state = true;
        }
    }

    /// Act on what accepting announce(s) changed: persist, apply content parked
    /// for a newly-held key, broadcast our full state on any newly-held key (it
    /// carries edits held back while keyless or while our latest epoch still
    /// wrapped a revoked device), then run Admin maintenance.
    pub(super) fn followups(&mut self, ing: Ingested) -> Accepted {
        if ing.changed {
            persist_epochs(&self.topic(), self.epochs.announces());
        }
        if let Some(seq) = ing.unheld {
            web_sys::console::info_1(
                &format!("[epoch] no key for epoch {seq} — this device is not wrapped in (revoked, or not yet approved)").into(),
            );
        }
        let mut acc = Accepted {
            // A newly-held epoch releases writes held back: edits made while
            // keyless, or between a revoke and its rotation (`EpochBook::seal`).
            send_full_state: ing.held.is_some(),
            ..Default::default()
        };
        for m in ing.released {
            self.admit_into(m, &mut acc);
        }
        acc.merge(self.maintain());
        acc
    }

    /// Auth-aware receive for every data message (`Trust` / `Request` / `Epoch` /
    /// `Sealed` / `Sync` / `SignedSync`): ingest auth state, or gate content and
    /// return it to apply. On a restricted board reads are epoch-gated: only
    /// `Sealed` content is accepted, and only if we hold its epoch key.
    pub(super) fn accept(&mut self, gm: MeshMsg) -> Accepted {
        match gm {
            #[cfg(test)]
            MeshMsg::Trust(e) => {
                let (was_authorized, was_held) = (self.authorized(), self.writes_held());
                self.add_trust(e);
                let ing = self.epochs.retry_pending(&self.trust);
                let mut acc = self.followups(ing);
                acc.send.extend(self.ask_nudge());
                self.release_if_unheld(was_held, &mut acc);
                // Just approved but keyless: announce ourselves so an Admin wraps us in.
                if !was_authorized {
                    acc.send.extend(self.read_request());
                }
                self.note_mode_change(&mut acc);
                acc
            }
            MeshMsg::Request(req) => {
                let requester = req.verify().then_some(req.device_id);
                self.ingest_request(req);
                let mut acc = self.maintain();
                if let Some(requester) = requester {
                    acc.send.extend(self.auth_resend(requester));
                }
                acc
            }
            MeshMsg::Epoch(a) => {
                let ing = self.epochs.ingest(a, &self.trust);
                let mut acc = self.followups(ing);
                acc.send.extend(self.ask_nudge());
                acc
            }
            // Sealed content opens in any mode once claimed, so writes sealed before
            // a switch away from Restricted still land.
            MeshMsg::Sealed(s) => {
                let mut acc = Accepted::default();
                if self.locked() {
                    if let Ok(inner) = self.epochs.open(s) {
                        // Sealed on a board we think is open: its author missed the switch.
                        if !self.mode().seals_content() {
                            self.access_repair(&inner, &mut acc);
                        }
                        self.admit_into(inner, &mut acc);
                    }
                }
                acc
            }
            // Restricted: content travels sealed only — an unsealed write is dropped. If an
            // authorized member sent it, it missed the switch to Restricted and is leaking
            // unsealed content to link-holders: re-send it the board's access setting.
            gm @ (MeshMsg::Sync(_) | MeshMsg::SignedSync(_)) => {
                let mut acc = Accepted::default();
                if self.mode().seals_content() {
                    self.access_repair(&gm, &mut acc);
                } else {
                    self.admit_into(gm, &mut acc);
                }
                acc
            }
            _ => Accepted::default(),
        }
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
            let (was_authorized, was_held) = (self.authorized(), self.writes_held());
            for e in decode_hex_postcard::<Vec<TrustEntry>>(value).unwrap_or_default() {
                if !self.seen.contains(&trust_entry_id(&e)) {
                    self.add_trust(e);
                }
            }
            // The sibling stored its epochs right after its trust change: take
            // them before maintenance, or this tab (same device — so also the
            // founder) would mint a duplicate epoch of its own.
            let mut ing = self.epochs.retry_pending(&self.trust);
            for a in load_epochs(&self.topic()) {
                ing.absorb(self.epochs.ingest(a, &self.trust));
            }
            acc = self.followups(ing);
            self.release_if_unheld(was_held, &mut acc);
            if !was_authorized {
                acc.send.extend(self.read_request());
            }
            self.note_mode_change(&mut acc);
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
            ordered_auth(binding, a.identity.seed(), state.accepted_trust().expect("initialized trust"))?;
            a.install_trust(&state, Vec::new(), false);
            if !a.locked() {
                a.delegation = load_delegation(&binding, &a.my_id());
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
        let (was_authorized, was_held) = (self.authorized(), self.writes_held());
        // The ledger is append-only: iterating in accepted order preserves access and re-grants.
        for e in state.accepted_trust().expect("initialized trust") {
            if !self.trust.holds(e) { self.add_trust(e.clone()); }
        }
        if self.trust.founder().is_some() {
            self.delegation = None;
            clear_delegation(&self.topic());
        }
        self.deferred_trust = deferred;
        let mut ing = self.epochs.retry_pending(&self.trust);
        for an in load_epochs(&self.topic()) { ing.absorb(self.epochs.ingest(an, &self.trust)); }
        let mut acc = Accepted::default();
        if rotate && self.mode() == AccessMode::Restricted {
            if let Some(a) = self.epochs.rotate(&self.identity, &self.trust) {
                persist_epochs(&self.topic(), self.epochs.announces());
                acc.send.push(MeshMsg::Epoch(a));
            }
        }
        acc.merge(self.followups(ing));
        self.release_if_unheld(was_held, &mut acc);
        if !was_authorized && self.authorized() { acc.send.extend(self.read_request()); }
        self.note_mode_change(&mut acc);
        // Read last: epochs this install stored itself are already in this Auth's book.
        self.installed = Some(InstalledTrust::read(&self.topic(), state));
        acc
    }
}
