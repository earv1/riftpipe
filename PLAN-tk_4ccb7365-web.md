# Implementation Plan (Web WASM) — `tk_4ccb7365`: Creator-Bound Claims (Steps 8–10)

**Worktree:** `/Users/earv1/Documents/git/personal/riftpipe/riftpipe-creator-claims` (branch `pi/creator-claims`)
**Base commits:** Steps 1–7 complete at `87b6b6ac`; WIP Step 8 partial commit at `122d0a57` (`HEAD`).
**Parent plan:** `PLAN-tk_4ccb7365.md` (Steps 8–10 re-cut below into 7 concrete sub-steps: `8a`, `8b`, `9a`, `9b`, `10a`, `10b`, `10c`).

**Working rules (`agent.md`):**
- `web/` is excluded from the root Cargo workspace: run `cd web && cargo check ...` / `web/test-headless.sh` via `deploy/hal-check.sh` (never `cargo check -p riftpipe-web` from the repo root, never compile locally).
- Run one riftpipe build/test worker at a time on hal (`deploy/hal-check.sh`, default `BUILDQ_TIER=low`).
- Never hit n0 public relays from tests; use `WebDiscovery { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![]), ..Default::default() }` when a unit test needs a `Node` / `Mesh`.
- Commit each sub-step cleanly on top of `122d0a57` (the PR squash-merges).

---

## State of WIP `122d0a57`

`git show 122d0a57 --stat`:
```text
 web/src/file.rs       |   9 +-
 web/src/gossip.rs     | 244 ++++++++++++++++++++++++++------------------------
 web/src/invite.rs     |  29 +++---
 web/src/iroh_link.rs  |  41 +++++----
 web/src/rendezvous.rs |  83 +++++++++--------
 5 files changed, 221 insertions(+), 185 deletions(-)
```

### Already done correctly (no Step 8 rework needed)
1. **`web/src/iroh_link.rs`** — Complete for Step 8:
   - Added `pub struct DecodedTicket { pub board: BoardSecret, pub addr: EndpointAddr, pub exts: Vec<(u8, Vec<u8>)> }` (lines 54–58).
   - Updated `ticket_of(board: &BoardSecret, addr: &EndpointAddr, exts: &[(u8, Vec<u8>)]) -> String` via `riftpipe_core::ticket::encode` (lines 64–67).
   - Updated `parse_ticket(ticket: &str) -> Result<DecodedTicket, String>` via `riftpipe_core::ticket::decode` + `postcard::take_from_bytes::<EndpointAddr>` rejecting trailing bytes (lines 71–79).
2. **`web/src/file.rs`** — Complete for Step 8:
   - `link_topic` (lines 368–374) uses `parse_ticket(ticket)` → `decoded.board.topic()`.
   - `tests::read_another_board_and_link_topic` (lines 411–418) updated to pass `&BoardSecret::Legacy(secret)` and `&[]` to `ticket_of`.
3. **`web/src/invite.rs`** — Complete for Step 8:
   - `topic_of_link` (lines 91–95) uses `parse_ticket(ticket)` → `decoded.board.topic()`.
   - `Owner` (lines 106–112) holds `board_id: BoardId`, `board: BoardSecret`, `exts: Vec<(u8, Vec<u8>)>`.
   - `listen(node, board: BoardSecret, exts: Vec<(u8, Vec<u8>)>, topic)` (line 170), `owner_handle` (line 357), and `answer_invite_request` (line 571, calling `ticket_of(&o.board, &o.node.addr(), &o.exts)`) are updated.
4. **`web/src/rendezvous.rs`** — Complete for Step 8:
   - `board_key`, `open_packet`, `resolve_record`, `resolve_once`, `sign_record`, `publish_once`, `verify_publish`, `Rendezvous::spawn`, `Rendezvous::start` all take `&BoardSecret` / `BoardSecret` via `core::rendezvous::{signing_seed_for, seal_txt_for, open_txt_for}`.
   - `Rendezvous::spawn_channel` (lines 511–519) wraps `secret` in `BoardSecret::Legacy(secret)`.
   - Unit tests `rendezvous_packet_round_trips` and `sign_record_outruns_a_fast_clock` (lines 688–712) updated.
5. **`web/src/gossip.rs`** — Partially done:
   - `Node::join` (lines 114–154) takes `board: BoardSecret`, subscribes to `TopicId::from_bytes(board.topic())`, passes `board` to `Rendezvous::spawn`, builds `board.mesh_cipher()`.
   - `Auth` struct (lines 338–347) has `binding: BoardBinding` and `delegation: Option<ClaimDelegation>`.
   - `Auth::new(identity, binding)` (line 386), `Auth::topic(&self)` (line 416), `#[cfg(test)] Auth::load(identity, binding)` (line 421) updated, along with `self.topic()` inside `Auth` methods and `GossipTreeSync::with_rebirths` (line 2237).
   - `load_trust_entries(binding: &BoardBinding, me, migrate)` (line 1585) guards `migrate` with `binding.creator.is_none()` and calls `s.topic() == topic`.
   - `legacy_trust_founder()` (line 1620) calls `legacy.set_board(BoardBinding::legacy([0; 32]))`.
   - Most `#[cfg(test)] Auth::load(...)` calls in `web/src/gossip.rs::tests` updated to `BoardBinding::legacy(...)`.

### Broken or incomplete (why `122d0a57` does NOT compile)
1. **`web/src/gossip.rs` (lib + tests):**
   - `Mesh::join` (lines 207–213) still takes `secret: [u8; 32]` and passes it to `Node::join` (which expects `BoardSecret`) → **compile error**.
   - `Auth::load_authoritative` (lines 1054–1060) still takes `topic: [u8; 32]` and passes it to `Auth::new` (which expects `BoardBinding`) → **compile error**.
   - `ordered_auth` (line 1120), `load_trust_locked` (line 1133), `update_trust_locked` (line 1175), and `#[cfg(test)] trust_action` (line 1296) still take `topic: [u8; 32]`:
     - `load_trust_locked` (line 1142) calls `load_trust_entries(&topic, &device, false)` passing `&[u8; 32]` where `&BoardBinding` is required → **compile error**.
     - `ordered_auth` (line 1121) and `load_trust_locked` (line 1141) hardcode `BoardBinding::legacy(topic)` → **functional/security bug** (breaks `BoundGenesis` verification on creator-bound boards).
   - `update_trust_locked` (lines 1234, 1244) and `#[cfg(test)] Auth::lock_as_author` (line 574) still emit legacy `genesis()` unconditionally instead of `bound_genesis(...)` for creator-bound boards.
   - `Auth::can_claim(&self) -> bool` is missing; `GossipTreeSync::auth_state` (line 2784) and `active_auth_state` fallback JSON (line 3123) omit `"canClaim"`, `"creator"`, `"delegated"`.
   - Gossip recv `match gm` (lines 2470–2522) has no `MeshMsg::ClaimDelegation` arm (falls through to `other =>` / `TrustAction::Refresh`).
   - Test callers in `web/src/gossip.rs::tests` still pass `[u8; 32]` to `persist_board_secret` (lines 3391, 3399), `Auth::load_authoritative` / `trust_action` / `ordered_auth` / `load_trust_locked` (lines 3556–3614, 4501–4637), `Mesh::join` (lines 4022, 4031, 4067, 4078, 4112, 4124), and `Node::join` (lines 4318, 4328, 4338, 4371, 4380, 4412, 4440).
2. **`web/src/tree_sync.rs` (untouched in `122d0a57`):**
   - `load_or_create_board_secret` / `persisted_board_secret` / `persist_board_secret` (lines 528–546) still return/take `[u8; 32]`, breaking `gossip.rs:1593` (`s.topic()`) → **compile error**.
   - `announce_host_ticket` (line 148), `iroh_connect` (lines 193–278), `page_board_topic` (lines 283–291), `legacy_root_decision` (line 331) still use old 2-arg `ticket_of`, tuple-returning `parse_ticket`, 3-arg `invite::listen`, `[u8; 32]` `node.join`, and missing hardened `ticket_is_host` / malformed-ticket rejection → **compile errors**.
   - Test `going_live_pushes_writes_and_deletes_made_after_restore` (lines 1538–1552) passes `[u8; 32]` to `Mesh::join` and `Auth::load` → **compile error**.
3. **`web/src/gossip/text_recovery.rs` (untouched in `122d0a57`):**
   - 3 calls to `update_trust_locked` (lines 429, 804, 972) pass `topic: [u8; 32]` instead of `BoardBinding`.
   - Test helpers `Tab::with_link` (line 1149) and `recovery_web_review_board_switch_releases_compensator` (lines 2281, 2285) pass `[u8; 32]` to `Auth::new` and `node.join` → **compile errors**.
4. **`web/src/events.rs` (untouched in `122d0a57`):**
   - Tests `rotation_never_archives_over_a_segment_the_syncer_holds` (lines 792, 795) and `push_unsynced_pushes_event_lines_the_session_lacks` (lines 939, 942) pass `[u8; 32]` to `Mesh::join` and `Auth::load` → **compile errors**.
5. **Steps 9 and 10:** Not started yet (`ClaimDelegation` receive/cache/token accept, `claim_waits_for_catch_up` bypass, `active_claim_ready` / `lane_trust` / `passkey.rs` gating, and all new WASM tests).

---

## Core API Reference (already implemented in Steps 1–7)

### `core/src/crypto.rs`
```rust
pub const SECRET_LEN: usize = 32;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardSecret {
    Legacy([u8; SECRET_LEN]),
    CreatorBound { nonce: [u8; SECRET_LEN], creator: [u8; 32] },
}

impl BoardSecret {
    pub fn generate_bound(creator: [u8; 32]) -> Self;
    pub fn creator(&self) -> Option<[u8; 32]>;
    pub fn topic(&self) -> [u8; 32];
    pub fn mesh_cipher(&self) -> MeshCipher;
    pub fn rendezvous_signing_seed(&self) -> [u8; 32];
    pub fn rendezvous_cipher(&self) -> MeshCipher;
    pub fn wake_key(&self) -> [u8; 32];
    pub fn head_key(&self) -> [u8; 32];
}
```

### `core/src/ticket.rs`
```rust
pub const TICKET_V2_PREFIX: &str = "t2.";
pub const MAX_TICKET_LEN: usize = 8 * 1024;
pub const MAX_TICKET_EXTS: usize = 16;
pub const EXT_SERVER_HINT: u8 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TicketV2 {
    pub board: BoardSecret,
    pub host: Vec<u8>,
    pub exts: Vec<(u8, Vec<u8>)>,
}

pub enum TicketError { Empty, TooLong, InvalidPrefix, InvalidEncoding, TrailingBytes, TooManyExts, DuplicateExtTag(u8) }

pub fn encode_v1(secret: &[u8; 32], host_postcard: &[u8]) -> String;
pub fn encode_v2(ticket: &TicketV2) -> Result<String, TicketError>;
pub fn encode(board: &BoardSecret, host_postcard: &[u8], exts: &[(u8, Vec<u8>)]) -> Result<String, TicketError>;
pub fn decode(ticket: &str) -> Result<TicketV2, TicketError>;
pub fn is_prefixed_link(s: &str) -> bool;
```

### `core/src/identity.rs`
```rust
pub type DeviceId = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardBinding {
    pub topic: [u8; 32],
    pub creator: Option<DeviceId>,
}

impl BoardBinding {
    pub fn legacy(topic: [u8; 32]) -> Self;
    pub fn creator_bound(topic: [u8; 32], creator: DeviceId) -> Self;
    pub fn from_secret(secret: &crate::crypto::BoardSecret) -> Self;
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ClaimDelegation {
    pub delegate: DeviceId,
    pub nonce: [u8; 16],
    pub sig: Vec<u8>,
}

impl ClaimDelegation {
    pub fn verify(&self, board: &[u8; 32], creator: &DeviceId) -> bool;
    pub fn encode_token(&self) -> String;            // "d1.<base64url>"
    pub fn decode_token(s: &str) -> Option<Self>;     // rejects >1024 B or trailing bytes
}

impl DeviceKey {
    pub fn delegate_claim(&self, board: &[u8; 32], delegate: DeviceId, nonce: [u8; 16]) -> ClaimDelegation;
    pub fn bound_genesis(&self, board: &[u8; 32], delegation: Option<ClaimDelegation>) -> TrustEntry;
}

pub enum TrustEntry {
    // ... variants 0..=5 ...
    BoundGenesis { founder: DeviceId, delegation: Option<ClaimDelegation>, sig: Vec<u8> }, // index 6
}

impl TrustLog {
    pub fn set_board(&mut self, board: BoardBinding);
}
```

### `core/src/rendezvous.rs`
```rust
pub fn signing_seed_for(board: &BoardSecret) -> [u8; 32];
pub fn seal_txt_for(board: &BoardSecret, record: &Record) -> Result<Vec<String>, RecordTooLarge>;
pub fn open_txt_for(board: &BoardSecret, txt: &[String]) -> Option<Record>;
```

### `core/src/sync.rs`
```rust
pub const PROTOCOL_VERSION: u32 = 8;

pub enum MeshMsg {
    // ... variants 0..=10 ...
    ClaimDelegation(crate::identity::ClaimDelegation), // index 11
}
```

---

## Security Invariants (Step 9 — Verbatim from `PLAN-tk_4ccb7365.md`)

1. **Gossip recv loop ordering & pre-filter:** `MeshMsg::ClaimDelegation(d)` is matched **explicitly before `other =>`** (so it never triggers `TrustAction::Refresh` lock contention) and pre-filters `creator.is_some()`, `!locked()`, `d.delegate == my_id`, `delegation.is_none()` **before** Ed25519 verify (`d.verify(&a.topic(), &creator)`).
2. **`update_trust_locked` delegation threading & parity:** Capture `delegation = a.delegation.clone()` alongside `(seed, device, claimed, pending)` from `au.borrow()`, copy `draft.delegation = delegation;` right after `ordered_auth(binding, seed, entries)?`, and when signing `BoundGenesis` for `TrustAction::Claim` or `TrustAction::ClaimPasskey` (and in `#[cfg(test)] Auth::lock_as_author`), pass `None` if `binding.creator == Some(my_id)` else `delegation.clone()`.
3. **Delegation cache lifecycle:** Load cached delegation in `Auth::load_authoritative` (verified against `(binding.topic, creator, my_id)`); clear cached delegation (and `self.delegation = None`) whenever `self.trust.founder().is_some()` inside `install_trust` / `add_trust`.
4. **Lock-state-aware passkey & claim gate:**
   - In `active_claim_ready() -> Result<bool, JsValue>`:
     - No active session → `Ok(false)`.
     - `a.locked()` → `Ok(a.is_admin())` (so a non-creator Admin on an already-claimed board can still register a passkey; non-Admin returns `Ok(false)` without prompting!).
     - `!a.locked()`:
       - `a.binding.creator.is_some() && !a.can_claim()` → `Err(JsValue::from_str(CLAIM_CREATOR_ONLY_ERROR))`.
       - `bs.text.claim_waits_for_catch_up()` → `Err(JsValue::from_str(CLAIM_SYNCING_ERROR))`.
       - Else `Ok(true)`.
   - In `lane_trust`: for `TrustAction::Claim | TrustAction::ClaimPasskey(_)`, **guard with `if !a.locked()`** before checking `a.binding.creator.is_some() && !a.can_claim()` (matching `active_claim_ready()` so an already-claimed board's non-creator Admin is NOT rejected on `TrustAction::ClaimPasskey`!), then check `text.claim_waits_for_catch_up()`.
   - In `web/src/passkey.rs::claim_with_passkey`: replace `crate::gossip::active_claim_ready()?;` with `if !crate::gossip::active_claim_ready()? { return Ok(false); }`.
5. **Catch-up bypass:** In `claim_waits_for_catch_up`: if `a.locked()` return `false`; if `a.binding.creator.is_some() && a.can_claim()` return `false` (creator or verified delegate bypasses catch-up wait); else `self.joined && !self.caught_up()`.
6. **Ticket & `is_host` hardening (from Step 8):** Non-empty unparseable `ticket` in `iroh_connect` returns `Err` (never silently falls back to hosting); `is_host` is true only when `t.addr.id == my_id && t.board.creator().is_none_or(|c| c == my_device_id)`, and `persist_board_secret(&board)` runs only when `is_host`.

---

## Sub-Step Dependency & Parallelism Map

```text
8a (lib compiles: tree_sync + gossip lib + text_recovery)
 └─► 8b (tests + clippy compile: gossip tests + events tests)
      └─► 9a (delegation receive/cache + acceptClaimDelegation: gossip.rs)
           └─► 9b (catch-up bypass + claim/passkey gate: text_recovery + gossip + passkey)
                ├── 10a (ticket & iroh_connect tests: file.rs + tree_sync.rs) ──┐ [parallel file-wise]
                └── 10b (stray-claim & delegation tests: gossip.rs)             │
                     └─► 10c (passkey roles + legacy parity + full suite) ◄─────┘
```
*(Code edits for `10a` and `10b` touch disjoint files and can be authored in parallel; serialize `deploy/hal-check.sh` runs per `agent.md`.)*

---

## Sub-Steps

### Step `8a` — Complete `BoardSecret`, `core::ticket`, and `BoardBinding` wiring in library code
- **Files (3):** `web/src/tree_sync.rs`, `web/src/gossip.rs`, `web/src/gossip/text_recovery.rs`
- **Changes:**
  1. **`web/src/tree_sync.rs`:**
     - **`persist_board_secret`, `persisted_board_secret`, `load_or_create_board_secret` (lines 528–546):**
       - Change types from `[u8; 32]` to `riftpipe_core::crypto::BoardSecret`:
         ```rust
         pub(crate) fn load_or_create_board_secret() -> riftpipe_core::crypto::BoardSecret {
             if let Some(board) = persisted_board_secret() {
                 return board;
             }
             let board = riftpipe_core::crypto::BoardSecret::generate_bound(load_or_create_device().id());
             persist_board_secret(&board);
             board
         }

         pub(crate) fn persisted_board_secret() -> Option<riftpipe_core::crypto::BoardSecret> {
             let raw = crate::secrets::get(BOARD_SECRET_KEY)?;
             if let Some(rest) = raw.strip_prefix("v2:") {
                 let (n, c) = rest.split_once(':')?;
                 return Some(riftpipe_core::crypto::BoardSecret::CreatorBound {
                     nonce: hex32(n)?,
                     creator: hex32(c)?,
                 });
             }
             hex32(&raw).map(riftpipe_core::crypto::BoardSecret::Legacy)
         }

         pub(crate) fn persist_board_secret(board: &riftpipe_core::crypto::BoardSecret) {
             let encoded = match board {
                 riftpipe_core::crypto::BoardSecret::Legacy(s) => to_hex(s),
                 riftpipe_core::crypto::BoardSecret::CreatorBound { nonce, creator } => {
                     format!("v2:{}:{}", to_hex(nonce), to_hex(creator))
                 }
             };
             crate::secrets::set(BOARD_SECRET_KEY, &encoded);
         }
         ```
     - **`announce_host_ticket` (lines 148–167):**
       - Change signature to `async fn announce_host_ticket(node: crate::gossip::Node, board: riftpipe_core::crypto::BoardSecret, exts: Vec<(u8, Vec<u8>)>, topic: [u8; 32])`.
       - Line 160: call `crate::iroh_link::ticket_of(&board, &addr, &exts)`.
     - **Add helper `ticket_is_host` directly above `iroh_connect` (before line 193):**
       ```rust
       fn ticket_is_host(
           parsed: Option<&crate::iroh_link::DecodedTicket>,
           my_id: iroh::EndpointId,
           my_device_id: riftpipe_core::identity::DeviceId,
       ) -> bool {
           match parsed {
               Some(t) => t.addr.id == my_id && t.board.creator().is_none_or(|c| c == my_device_id),
               None => true,
           }
       }
       ```
     - **`iroh_connect` (lines 193–278):**
       - Line 206: replace `let parsed = ... .ok();` with:
         ```rust
         let parsed = if ticket.is_empty() {
             None
         } else {
             Some(parse_ticket(&ticket).map_err(|e| JsValue::from_str(&format!("not a board link: {e}")))?)
         };
         let device = load_or_create_device();
         let is_host = ticket_is_host(parsed.as_ref(), my_id, device.id());
         ```
       - Lines 215–224:
         ```rust
         let (board, exts) = match &parsed {
             Some(t) => (t.board, t.exts.clone()),
             None => (load_or_create_board_secret(), Vec::new()),
         };
         if is_host {
             persist_board_secret(&board);
         }
         let binding = riftpipe_core::identity::BoardBinding::from_secret(&board);
         let topic = enter_board(binding.topic).await;
         ```
       - Lines 230–234: compute `let writer = crate::gossip::device_gossip_agent(&device);` **before** moving `device` into `crate::gossip::Auth::load_authoritative(device, binding, claimed).await?`.
       - Lines 245–259: pass `board` to `node.join(board, ...)`; in `is_host` pass `(node.clone(), board, exts.clone(), topic)` to `announce_host_ticket` and `ticket_of(&board, &addr, &exts)`; in `else` extract `let addr = parsed.unwrap().addr;`.
       - Line 268: `wasm_bindgen_futures::spawn_local(crate::invite::listen(node.clone(), board, exts, topic));`.
     - **`page_board_topic` (lines 283–291):**
       ```rust
       let board = match crate::iroh_link::parse_ticket(ticket) {
           Ok(t) if !ticket.is_empty() => t.board,
           _ => load_or_create_board_secret(),
       };
       board.topic()
       ```
     - **`legacy_root_decision` (line 331):** change `persisted_board_secret().map(|s| riftpipe_core::crypto::topic_from_secret(&s))` to `persisted_board_secret().map(|s| s.topic())`.
     - **`tests::going_live_pushes_writes_and_deletes_made_after_restore` (lines 1537–1552):** wrap `secret` in `let board = riftpipe_core::crypto::BoardSecret::Legacy(secret);`, pass `board` to `Mesh::join`, and pass `riftpipe_core::identity::BoardBinding::legacy(topic)` to `Auth::load`.
  2. **`web/src/gossip.rs` (non-test code):**
     - **`Mesh::join` (lines 207–213):** change parameter `secret: [u8; 32]` → `board: riftpipe_core::crypto::BoardSecret`, forwarding `board` to `Node::bind(sk).await?.join(board, bootstrap, &[]).await`.
     - **Add on `Auth` (near `is_admin`, around line 560):**
       ```rust
       pub(crate) fn can_claim(&self) -> bool {
           !self.locked()
               && match self.binding.creator {
                   None => true,
                   Some(c) => self.my_id() == c || self.delegation.is_some(),
               }
       }

       fn make_genesis(&self) -> TrustEntry {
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
       ```
     - **`Auth::load_authoritative` (lines 1054–1067):** change signature `topic: [u8; 32]` → `binding: BoardBinding`; pass `binding.topic` to `with_recovery_lock`, `binding` to `Self::new`, `load_trust_locked`, and `ordered_auth`.
     - **`ordered_auth` (lines 1120–1130):** change `topic: [u8; 32]` → `binding: BoardBinding`; call `Auth::new(DeviceKey::from_seed(&seed), binding)`.
     - **`load_trust_locked` (lines 1133–1162):** change `topic: [u8; 32]` → `binding: BoardBinding`; use `binding.topic` for `RecoveryState::new` and `trust_store_key`, and pass `binding` / `&binding` to `Auth::new`, `load_trust_entries(&binding, &device, false)`, and `ordered_auth(binding, ...)`.
     - **`update_trust_locked` (lines 1175–1293):**
       - Change `topic: [u8; 32]` → `binding: BoardBinding`.
       - Use `binding.topic` for `InstalledTrust::read` (line 1192) and `trust_store_key` (line 1277); pass `binding` to `load_trust_locked` (lines 1202, 1228) and `ordered_auth` (lines 1205, 1220).
       - Lines 1234 and 1244: replace `draft.identity.genesis()` with `draft.make_genesis()`.
     - **Gossip recv `match gm` (line 2501, right after `MeshMsg::AuthCompleteRequest => { ... }` and before `other =>`):** add temporary stub `MeshMsg::ClaimDelegation(_) => {}` (wired in `9a`).
     - **`GossipTreeSync::auth_state` (lines 2784–2805):** add `"canClaim": a.can_claim()`, `"creator": a.binding.creator.map(|c| hex32(&c)).unwrap_or_default()`, `"delegated": a.delegation.is_some()`.
     - **`active_auth_state` (line 3123):** add `"canClaim":false,"creator":"","delegated":false` to the idle fallback JSON string.
  3. **`web/src/gossip/text_recovery.rs`:**
     - **3 `update_trust_locked` calls (lines 429, 804, 972):** read `let binding = this.au.borrow().binding;` (or `self.au.borrow().binding`) before the call (dropping the `Ref` before `.await`) and pass `binding` instead of `this.topic` / `self.topic`.
     - **`tests::Tab::with_link` (line 1149):** change `Auth::new(key, topic)` → `Auth::new(key, BoardBinding::legacy(topic))`.
     - **`tests::recovery_web_review_board_switch_releases_compensator` (lines 2281, 2285):** pass `riftpipe_core::crypto::BoardSecret::Legacy(secret)` to `node.join(...)` and `BoardBinding::legacy(topic)` to `Auth::new(...)`.
- **Check:**
  `deploy/hal-check.sh -- 'cd web && cargo check --lib --target wasm32-unknown-unknown'`
  Passing: exits 0 with no compile errors on the library target.
- **Commit:** `web: finish BoardSecret, core::ticket, and BoardBinding wiring in lib`

---

### Step `8b` — Update remaining WASM test call sites and pass clippy
- **Files (2):** `web/src/gossip.rs`, `web/src/events.rs`
- **Changes:**
  1. **`web/src/gossip.rs` (`#[cfg(test)]` only):**
     - **`Auth::lock_as_author` (line 574):** replace `let g = self.identity.genesis();` with `let g = self.make_genesis();` (keeping test and production claim paths in parity).
     - **`trust_action` (lines 1296–1306):** change `topic: [u8; 32]` → `binding: BoardBinding`; call `with_recovery_lock(binding.topic, ...)` and `update_trust_locked(&lock, binding, &au, &sy, action, &session)`.
     - **`tests::claim_persists_per_board` (lines 3391, 3399):** pass `&riftpipe_core::crypto::BoardSecret::Legacy(own_secret)` to `crate::tree_sync::persist_board_secret`.
     - **`tests::hear` (line 3556):** change `topic: [u8; 32]` → `binding: BoardBinding` and pass `binding` to `trust_action`.
     - **`tests::a_stray_claim_heard_first_splits_a_third_device` (lines 3591–3621):** pass `BoardBinding::legacy(c_topic)` / `BoardBinding::legacy(d_topic)` to `Auth::load_authoritative` and `hear`.
     - **`Mesh::join` test callers (lines 4022, 4031, 4067, 4078, 4112, 4124):** wrap `secret` in `riftpipe_core::crypto::BoardSecret::Legacy(secret)`.
     - **`Node::join` test callers (lines 4318, 4328, 4338, 4371, 4380, 4412, 4440):** wrap `s1` / `s2` / `secret` / `generate_secret()` in `riftpipe_core::crypto::BoardSecret::Legacy(...)`.
     - **`tests::recovery_web_refresh_installs_only_a_changed_ledger` (lines 4501, 4508, 4523, 4569, 4583)** and **`tests::recovery_web_revoke_crash` (lines 4599–4637):** define `let binding = BoardBinding::legacy(topic);` and pass `binding` to `Auth::load_authoritative`, `trust_action`, `ordered_auth`, and `load_trust_locked`.
  2. **`web/src/events.rs` (`#[cfg(test)]` only):**
     - **`tests::rotation_never_archives_over_a_segment_the_syncer_holds` (lines 792, 795):** pass `riftpipe_core::crypto::BoardSecret::Legacy(secret)` to `Mesh::join` and `riftpipe_core::identity::BoardBinding::legacy(topic)` to `Auth::load`.
     - **`tests::push_unsynced_pushes_event_lines_the_session_lacks` (lines 939, 942):** pass `riftpipe_core::crypto::BoardSecret::Legacy(secret)` to `Mesh::join` and `riftpipe_core::identity::BoardBinding::legacy(topic)` to `Auth::load`.
- **Check:**
  `deploy/hal-check.sh -- 'cd web && cargo check --target wasm32-unknown-unknown --tests && cargo clippy --target wasm32-unknown-unknown --all-targets -- -D warnings'`
  Passing: exits 0 with zero errors and zero warnings across all wasm targets.
- **Commit:** `web(tests): update existing wasm test call sites to BoardSecret and BoardBinding`

---

### Step `9a` — Delegation persistence, `update_trust_locked` threading, gossip pre-filter, and `acceptClaimDelegation`
- **Files (1):** `web/src/gossip.rs`
- **Changes:**
  1. **Store key + helpers (near `ASK_STORE_PREFIX` line 301 and `persist_ask`/`load_ask`/`forget_ask` lines 1536–1554):**
     - Add `const DELEGATION_STORE_PREFIX: &str = "riftpipe:claim_delegation:";`.
     - Add:
       ```rust
       fn delegation_store_key(topic: &[u8; 32]) -> String {
           format!("{DELEGATION_STORE_PREFIX}{}", hex32(topic))
       }

       fn persist_delegation(topic: &[u8; 32], d: &ClaimDelegation) {
           store_hex_postcard(&delegation_store_key(topic), d);
       }

       fn load_delegation(binding: &BoardBinding, me: &[u8; 32]) -> Option<ClaimDelegation> {
           let creator = binding.creator?;
           let d: ClaimDelegation = load_hex_postcard(&delegation_store_key(&binding.topic))?;
           if d.delegate == *me && d.verify(&binding.topic, &creator) {
               Some(d)
           } else {
               None
           }
       }

       fn clear_delegation(topic: &[u8; 32]) {
           if let Some(store) = local_storage() {
               let _ = store.remove_item(&delegation_store_key(topic));
           }
       }
       ```
     - Add `fn dispatch_auth_change(topic: &[u8; 32]) { dispatch_mesh_event("riftpipe:auth-change", &hex32(topic)); }` right after `dispatch_mesh_event` (line 2180).
  2. **Delegation lifecycle on `Auth`:**
     - In `Auth::add_trust` (lines 438–468): right after applying/storing entries, if `self.trust.founder().is_some()` and (`self.delegation.is_some()` or cached), clear `self.delegation = None; clear_delegation(&self.topic());`.
     - In `Auth::install_trust` (lines 1069–1096): after the `for e in state.accepted_trust()` loop, if `self.trust.founder().is_some()`, set `self.delegation = None; clear_delegation(&self.topic());`.
     - In `Auth::load_authoritative` (lines 1054–1067): after `a.install_trust(&state, Vec::new(), false);`, if `!a.locked()`, set `a.delegation = load_delegation(&binding, &a.my_id());`.
     - Add `Auth::ingest_gossip_delegation(&mut self, d: ClaimDelegation) -> bool` (pre-filters **before** Ed25519 verify):
       ```rust
       fn ingest_gossip_delegation(&mut self, d: ClaimDelegation) -> bool {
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
       ```
  3. **`update_trust_locked` delegation threading (lines 1179–1207):**
     - Capture `delegation = a.delegation.clone()` alongside `(seed, device, claimed, pending)` from `au.borrow()`.
     - Immediately after `let mut draft = ordered_auth(binding, seed, entries)?;` (line 1205), restore `draft.delegation = delegation;` (right next to `draft.claimed_hint = claimed;`).
     - Confirm `TrustAction::Claim` and `TrustAction::ClaimPasskey` both call `draft.make_genesis()`, which emits `draft.identity.bound_genesis(&draft.topic(), if draft.binding.creator == Some(device) { None } else { draft.delegation.clone() })` for creator-bound boards.
  4. **Gossip recv loop (line 2501, explicitly before `other =>`):**
     - Replace `MeshMsg::ClaimDelegation(_) => {}` with:
       ```rust
       MeshMsg::ClaimDelegation(d) => {
           if ask_au.borrow_mut().ingest_gossip_delegation(d) {
               dispatch_auth_change(&topic);
           }
       }
       ```
  5. **WASM export `acceptClaimDelegation` (near `active_auth_state`, around line 3128):**
     ```rust
     #[wasm_bindgen::prelude::wasm_bindgen(js_name = acceptClaimDelegation)]
     pub fn accept_claim_delegation(token: String) -> Result<bool, JsValue> {
         let Some(d) = ClaimDelegation::decode_token(&token) else {
             return Ok(false);
         };
         let accepted = GOSSIP.with(|c| {
             let guard = c.borrow();
             let Some(bs) = guard.as_ref() else { return None };
             let mut a = bs.auth.borrow_mut();
             let creator = a.binding.creator?;
             if !a.locked() && d.delegate == a.my_id() && d.verify(&a.topic(), &creator) {
                 let topic = a.topic();
                 persist_delegation(&topic, &d);
                 a.delegation = Some(d);
                 Some(topic)
             } else {
                 None
             }
         });
         if let Some(topic) = accepted {
             dispatch_auth_change(&topic);
             Ok(true)
         } else {
             Ok(false)
         }
     }
     ```
- **Check:**
  `deploy/hal-check.sh -- 'cd web && cargo check --target wasm32-unknown-unknown --tests && cargo clippy --target wasm32-unknown-unknown --all-targets -- -D warnings'`
  Passing: exits 0 with zero errors and zero warnings.
- **Commit:** `web(auth): receive, cache, and accept ClaimDelegation`

---

### Step `9b` — Catch-up bypass and lock-state-aware claim / passkey gate
- **Files (3):** `web/src/gossip/text_recovery.rs`, `web/src/gossip.rs`, `web/src/passkey.rs`
- **Changes:**
  1. **`web/src/gossip/text_recovery.rs`:**
     - **`MeshText::claim_waits_for_catch_up` (lines 665–667):** replace body with:
       ```rust
       pub(super) fn claim_waits_for_catch_up(&self) -> bool {
           let a = self.au.borrow();
           if a.locked() {
               return false;
           }
           if a.binding.creator.is_some() && a.can_claim() {
               return false; // creator or verified delegate bypasses catch-up wait
           }
           self.joined && !self.caught_up()
       }
       ```
     - **Add helper `MeshText::claim_creator_blocked` right below `claim_waits_for_catch_up` (so `gossip.rs::lane_trust` checks `!a.locked()` without exposing private field `au`):**
       ```rust
       pub(super) fn claim_creator_blocked(&self) -> bool {
           let a = self.au.borrow();
           !a.locked() && a.binding.creator.is_some() && !a.can_claim()
       }
       ```
  2. **`web/src/gossip.rs`:**
     - **Constant (right after `CLAIM_SYNCING_ERROR` at line 1049):**
       ```rust
       const CLAIM_CREATOR_ONLY_ERROR: &str =
           "Only the board's creator (or a delegated device) can claim this board.";
       ```
     - **`lane_trust` (lines 2991–2995):** replace the single `if` with:
       ```rust
       if matches!(action, TrustAction::Claim | TrustAction::ClaimPasskey(_)) {
           if text.claim_creator_blocked() {
               return Err(JsValue::from_str(CLAIM_CREATOR_ONLY_ERROR));
           }
           if text.claim_waits_for_catch_up() {
               return Err(JsValue::from_str(CLAIM_SYNCING_ERROR));
           }
       }
       ```
       *(Because `claim_creator_blocked()` requires `!a.locked()`, an already-claimed board's non-creator Admin is NOT rejected on `TrustAction::ClaimPasskey`.)*
     - **`active_claim_ready` (lines 3013–3016):** change return type to `Result<bool, JsValue>`:
       ```rust
       pub(crate) fn active_claim_ready() -> Result<bool, JsValue> {
           GOSSIP.with(|c| {
               let guard = c.borrow();
               let Some(bs) = guard.as_ref() else {
                   return Ok(false);
               };
               let (locked, is_admin, creator_blocked) = {
                   let a = bs.auth.borrow();
                   (a.locked(), a.is_admin(), a.binding.creator.is_some() && !a.can_claim())
               };
               if locked {
                   return Ok(is_admin);
               }
               if creator_blocked {
                   return Err(JsValue::from_str(CLAIM_CREATOR_ONLY_ERROR));
               }
               if bs.text.claim_waits_for_catch_up() {
                   return Err(JsValue::from_str(CLAIM_SYNCING_ERROR));
               }
               Ok(true)
           })
       }
       ```
  3. **`web/src/passkey.rs`:**
     - **`claim_with_passkey` (line 131):** replace `crate::gossip::active_claim_ready()?;` with:
       ```rust
       if !crate::gossip::active_claim_ready()? {
           return Ok(false);
       }
       ```
- **Check:**
  `deploy/hal-check.sh -- 'web/test-headless.sh -- gossip::tests::'`
  Passing: all existing `gossip::tests::*` tests compile and pass in headless Chrome.
- **Commit:** `web(auth): bypass catch-up for creator/delegate and gate claim/passkey by role`

---

### Step `10a` — Ticket, trailing-byte, and `iroh_connect` security tests *(parallelizable with `10b`)*
- **Files (2):** `web/src/file.rs`, `web/src/tree_sync.rs`
- **Changes:**
  1. **`web/src/file.rs::tests::read_another_board_and_link_topic` (after line 424):**
     - Mint `let creator = [0x42; 32]; let bound = riftpipe_core::crypto::BoardSecret::CreatorBound { nonce: secret, creator };`.
     - Encode `let bound_ticket = crate::iroh_link::ticket_of(&bound, &addr, &[]);` (assert `bound_ticket.starts_with("t2.")`).
     - Assert `link_topic(bound_ticket.clone()).as_deref() == Some(hex32(&bound.topic()).as_str())` and `link_topic(format!("https://example.test/#{bound_ticket}")).as_deref() == Some(hex32(&bound.topic()).as_str())`.
     - Assert `bound.topic() != board.topic()` (same 32-byte nonce derives distinct v2 vs v1 topic).
     - Build a `TicketV2 { board: bound, host: [postcard::to_allocvec(&addr).unwrap(), vec![0x01]].concat(), exts: vec![] }`, encode via `riftpipe_core::ticket::encode_v2`, and assert `crate::iroh_link::parse_ticket(&trailing_ticket).is_err()`.
  2. **`web/src/tree_sync.rs::tests` (at end of `mod tests`, around line 1590):**
     - Add `#[wasm_bindgen_test] async fn iroh_connect_rejects_malformed_ticket_and_guards_is_host()`:
       - Save `let prior = crate::secrets::get(BOARD_SECRET_KEY);` and restore it at the end (via `set` / `remove`).
       - (a) Assert `iroh_connect("t2.not-valid".into(), js_sys::Function::new_no_args("")).await.is_err()`.
       - (b) Set a known board secret via `persist_board_secret(&own_board)` where `own_board = BoardSecret::generate_bound(my_device_id)`, then construct `DecodedTicket` values with `addr.id == my_id`:
         - `foreign = DecodedTicket { board: BoardSecret::generate_bound([0x99; 32]), addr, exts: vec![] }` (where `[0x99; 32] != my_device_id`): assert `!ticket_is_host(Some(&foreign), my_id, my_device_id)`.
         - `own = DecodedTicket { board: own_board, addr, exts: vec![] }`: assert `ticket_is_host(Some(&own), my_id, my_device_id)`.
         - `legacy = DecodedTicket { board: BoardSecret::Legacy(generate_secret()), addr, exts: vec![] }`: assert `ticket_is_host(Some(&legacy), my_id, my_device_id)`.
         - `None`: assert `ticket_is_host(None, my_id, my_device_id)`.
       - Assert `persisted_board_secret() == Some(own_board)` (still untouched).
- **Check:**
  `deploy/hal-check.sh -- 'web/test-headless.sh -- read_another_board_and_link_topic iroh_connect_rejects_malformed_ticket_and_guards_is_host'`
  Passing: both named tests run and pass in headless Chrome.
- **Commit:** `web(tests): verify t2 linkTopic, trailing-byte rejection, and iroh_connect guards`

---

### Step `10b` — Creator-bound stray-claim rejection and delegation/pre-filter tests *(parallelizable with `10a`)*
- **Files (1):** `web/src/gossip.rs`
- **Changes:** Add 2 `#[wasm_bindgen_test]` async tests at the end of `web/src/gossip.rs::tests`:
  1. **`creator_bound_stray_claim_rejected_on_third_device`:**
     - Keys: creator A (`[131; 32]`), non-creator B (`[132; 32]`), third device C (`[133; 32]`).
     - `let board = riftpipe_core::crypto::BoardSecret::generate_bound(a_key.id()); let binding = BoardBinding::from_secret(&board);`.
     - B produces both a stray `b_key.bound_genesis(&binding.topic, None)` and a stray legacy `b_key.genesis()`.
     - A produces `a_key.bound_genesis(&binding.topic, None)`.
     - Load C via `Auth::load_authoritative(c_key, binding, false).await.unwrap()`.
     - Deliver B's stray `BoundGenesis` and legacy `Genesis` to C via `hear(binding, &c, &session, ...)` FIRST → assert `c.borrow().trust.founder().is_none()` and `c.borrow().entries.is_empty()`.
     - Deliver A's `BoundGenesis` to C via `hear` → assert `c.borrow().trust.founder() == Some(a_key.id())`.
     - Reload C via `Auth::load_authoritative(DeviceKey::from_seed(&[133; 32]), binding, true).await.unwrap()` → assert `reloaded.trust.founder() == Some(a_key.id())`.
  2. **`creator_bound_delegated_claim_accepted_and_prefilter_rejects_invalid`:**
     - Keys: CLI creator A (`[141; 32]`), browser B (`[142; 32]`), other device X (`[143; 32]`), third device C (`[144; 32]`).
     - `let board = BoardSecret::generate_bound(a_key.id()); let binding = BoardBinding::from_secret(&board);`.
     - **Pre-filter negatives (on `Auth::load_authoritative(b_key, binding, false)`):**
       - Wrong delegate (`a_key.delegate_claim(&binding.topic, x_key.id(), [1; 16])`) → `ingest_gossip_delegation` returns `false`, `delegation.is_none()`, `local_storage` key absent.
       - Bad signature (flip a byte in `sig` of a valid delegation for B) → returns `false`, `delegation.is_none()`, `local_storage` key absent.
       - Already locked (on a claimed copy of B where A's `BoundGenesis` is applied) → valid delegation returns `false`, `delegation.is_none()`.
       - Second delegation: ingest valid `d1 = a_key.delegate_claim(&binding.topic, b_key.id(), [2; 16])` (returns `true`, cached), then ingest second valid `d2 = a_key.delegate_claim(&binding.topic, b_key.id(), [3; 16])` → returns `false`, `delegation == Some(d1)` unchanged, `local_storage` still holds `d1`.
     - **Positive path (live gossip + offline `d1.` token + claim + third-device accept):**
       - Clear delegation cache, spin up offline active session with `WebDiscovery { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![]), ..Default::default() }` for B on `board` (`joined = true`, not caught up — or check `MeshText::claim_waits_for_catch_up()` directly before and after delegation):
         - Before delegation: `canClaim` is `false` in `auth_state()`, `accept_claim_delegation("d1.invalid".into()) == Ok(false)`.
         - Call `accept_claim_delegation(d1.encode_token())` → returns `Ok(true)`, persists in `localStorage`, `auth_state()` JSON has `"canClaim": true` and `"delegated": true`.
         - Construct a link-joined `MeshText` (`joined = true`, not caught up) wrapping B's `Auth` with `delegation = Some(d1)` → assert `!text.claim_waits_for_catch_up()`.
         - Claim via `trust_action(binding, b_rc.clone(), sy, session, TrustAction::Claim).await` → returns `Ok((true, acc))`, `acc.send` contains `MeshMsg::Trust(TrustEntry::BoundGenesis { founder, delegation: Some(got_d), .. })` with `founder == b_key.id()` and `got_d == d1` (proving `draft.delegation` threading in `update_trust_locked`!).
         - Assert delegation cache is cleared (`b_rc.borrow().delegation.is_none()` and `local_storage().unwrap().get_item(&delegation_store_key(&binding.topic)).unwrap().is_none()`).
         - Deliver `acc` to third device C (`Auth::load_authoritative(c_key, binding, false)`) via `hear` → assert `c.borrow().trust.founder() == Some(b_key.id())`.
       - Call `clear_active()` at end so global `GOSSIP` stays clean.
- **Check:**
  `deploy/hal-check.sh -- 'web/test-headless.sh -- creator_bound_stray_claim_rejected_on_third_device creator_bound_delegated_claim_accepted_and_prefilter_rejects_invalid'`
  Passing: both named tests run and pass in headless Chrome.
- **Commit:** `web(tests): add creator-bound stray rejection and delegation pre-filter tests`

---

### Step `10c` — Passkey claim role matrix, legacy v1 parity tests, and full headless suite
- **Files (1):** `web/src/gossip.rs`
- **Changes:** Add 2 `#[wasm_bindgen_test]` async tests at the end of `web/src/gossip.rs::tests`:
  1. **`creator_bound_passkey_claim_roles`:**
     - Helper using offline `Node::bind_with(SecretKey::generate(), &WebDiscovery { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![]), ..Default::default() })` + `set_active(...)` (with `clear_active()` cleanup) and existing `soft_passkey(n, "localhost")` helper in `web/src/gossip.rs::tests`.
     - Verify all 5 cases against BOTH `active_claim_ready()` and `lane_trust(text, TrustAction::ClaimPasskey(cred))`:
       - **(a) Non-creator joiner on unclaimed creator-bound board:** `active_claim_ready()` returns `Err` matching `CLAIM_CREATOR_ONLY_ERROR`; `lane_trust(..., ClaimPasskey)` returns `Err` matching `CLAIM_CREATOR_ONLY_ERROR` (before any WebAuthn prompt).
       - **(b) Creator on unclaimed creator-bound board:** `active_claim_ready()` returns `Ok(true)`; `lane_trust(..., ClaimPasskey)` returns `Ok(true)`; trust log has `TrustEntry::BoundGenesis { founder: creator_id, delegation: None, .. }` + `TrustEntry::Passkey { .. }`.
       - **(c) Delegated browser on unclaimed creator-bound board:** install verified `ClaimDelegation` (e.g. via `accept_claim_delegation`), assert `active_claim_ready()` returns `Ok(true)`, `lane_trust(..., ClaimPasskey)` returns `Ok(true)`, trust log has `TrustEntry::BoundGenesis { founder: delegate_id, delegation: Some(_), .. }` + `TrustEntry::Passkey { .. }`.
       - **(d) Non-creator Admin on already-claimed creator-bound board:** creator claims (`BoundGenesis`) and grants non-creator `Role::Admin`; non-creator loads/receives those entries, then assert `active_claim_ready()` returns `Ok(true)` and `lane_trust(..., ClaimPasskey)` returns `Ok(true)` (does NOT reject!) and registers the passkey.
       - **(e) Non-Admin Member on already-claimed creator-bound board:** creator claims and grants non-creator `Role::Member`; assert `active_claim_ready()` returns `Ok(false)`.
  2. **`legacy_v1_board_unchanged_and_no_legacy_migration_for_v2`:**
     - Save/restore `crate::secrets::get("riftpipe:board_secret")` and clean `LEGACY_TRUST_STORE_KEY`.
     - Legacy joiner (`BoardBinding::legacy(topic)`, link-joined `MeshText` with `joined = true`, not caught up): assert `text.claim_waits_for_catch_up()` is `true` and `lane_trust(text, TrustAction::Claim).await` returns `Err` matching `CLAIM_SYNCING_ERROR`.
     - Store `me`'s own legacy `vec![me_key.genesis()]` in `LEGACY_TRUST_STORE_KEY`, persist a v2 `BoardSecret::CreatorBound { nonce, creator: me_id }` via `crate::tree_sync::persist_board_secret(&v2_board)`, and call `load_trust_entries(&BoardBinding::from_secret(&v2_board), &me_id, true)` → assert it returns empty `Vec` and leaves `LEGACY_TRUST_STORE_KEY` untouched in `localStorage`.
     - *(Existing `a_stray_claim_heard_first_splits_a_third_device` continues to pass unchanged on `BoardBinding::legacy`.)*
- **Check:**
  `deploy/hal-check.sh -- 'web/test-headless.sh'`
  Passing: full headless Chrome WASM test suite passes with zero failures.
- **Commit:** `web(tests): add passkey role matrix and legacy v1 parity tests`

---

## Out of Scope
- Native CLI / core changes (Steps 1–7 are already merged on this branch at `87b6b6ac`).
- Cross-version v7↔v8 interop tests (`Step 11`), `SECURITY.md` / docs (`Step 12`), and `v0.1.17` release bump (`Step 13`).
- `riftboard` repo pin bump, TypeScript API, UI, and e2e changes (`Steps R1–R4`).
- Board-server `ServerHint` encoding/decoding, wake/head HTTP client, and `TrustEntry::Server` (`PROTOCOL_VERSION = 9`).
