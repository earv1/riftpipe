# Creator-bound claims

**Status:** Design (card `tk_4ccb7365`, owner decision on `tk_b5b0eccc`: option 3).

## Goal

Today, any device holding a board's share link can sign `TrustEntry::Genesis` on an unclaimed board. Two competing claims fork the board, and a third device sticks with whichever claim reaches it first forever (`a_stray_claim_heard_first_splits_a_third_device`). v0.1.6 stops honest stray claims while syncing, but a link-holder that never reached the host — or a modified client — can still split the board.

On **new boards**, only the device that created the board (or one specific device it delegates to) can sign the genesis claim. Every other peer rejects a genesis from anyone else, so a stray claim cannot land or split a third device. Existing boards and old links keep working unchanged.

## 1. Link & secret format, and where the check sits

### Board secret and key derivation (`core::crypto::BoardSecret`)

Replace raw `[u8; 32]` board secrets with an enum:

- `BoardSecret::Legacy([u8; 32])` — existing boards; uses the existing `v1` BLAKE3 contexts (`"riftpipe board topic v1"`, `"riftpipe mesh aead v1"`, rendezvous `v1`).
- `BoardSecret::CreatorBound { nonce: [u8; 32], creator: DeviceId }` — new boards. First derives `secret = blake3::derive_key("riftpipe creator secret v1", nonce || creator)` (fixed 64-byte input), then derives topic, mesh AEAD, and rendezvous keys with **`v2` contexts** (`"riftpipe board topic v2"`, `"riftpipe mesh aead v2"`, `"riftpipe board rendezvous key/aead v2"`).

**Why `v2` contexts (not reusing `v1` on `secret`):** If a creator-bound board fed `secret` into the `v1` topic/AEAD contexts, a malicious link-holder could compute `secret` and hand a victim a legacy `v1` link for the exact same swarm — stripping `creator` and downgrading the victim back to first-claim-wins. Separate `v2` contexts make that downgrade cryptographically impossible: no `v1` link can join a creator-bound board's topic or decrypt its frames.

### Share link (`core::ticket`)

Move ticket encoding into `riftpipe-core` (shared by native and web; `host` is opaque `postcard(EndpointAddr)` bytes so `core` stays iroh-free):

- **Legacy v1 (unchanged):** `#<hex(postcard((secret, addr)))>`.
- **New v2:** `#t2.<base64url(postcard(TicketV2))>` (unpadded RFC 4648 §5, using `data-encoding` already in `core`):
  ```rust
  struct TicketV2 {
      board: BoardSecret,        // Legacy([u8; 32]) | CreatorBound { nonce, creator }
      host: Vec<u8>,             // postcard(EndpointAddr)
      exts: Vec<(u8, Vec<u8>)>,  // TLV extensions; unknown tags ignored on decode
  }
  ```

### Local persistence

- **Native `.riftpipe-host`:** line 2 stays 64 hex chars for legacy boards; new boards write `v2:<nonce_hex>:<creator_hex>` (an old binary refuses it cleanly rather than treating `nonce` as a legacy secret). Creating any new CLI board (`boards host`, `connect --accept` on a fresh dir or `--new-board`) now ensures `<dir>/.device` exists so `creator` is always backed by a persisted `DeviceKey`.
- **Browser `riftpipe:board_secret`:** same `v2:<nonce_hex>:<creator_hex>` encoding for newly hosted boards. Joiners keep the `t2.` ticket in their board list; invite approvals (`web/src/invite.rs`) seal the full `t2.` ticket (not raw `secret`), so invite-approved peers enforce `creator` too.

### Genesis entry and enforcement

Append one `TrustEntry` variant (never reorder existing variants):

- **`TrustEntry::BoundGenesis { founder: DeviceId, delegation: Option<ClaimDelegation>, sig: Vec<u8> }`**
  - `sig` is `founder`'s Ed25519 signature over `postcard(("riftpipe-bound-genesis-v1", board, founder, &delegation))`, where `board` is the gossip topic (`TrustLog::board`). Binding `board` prevents replaying a creator's genesis from one board to prematurely lock another unclaimed board by the same creator.
  - Dedup id (`entry_id`): `blake3::hash(sig)` (Ed25519 `verify_strict`, non-malleable).

Where the check sits:
1. **`core::identity::TrustLog::try_apply` (authoritative rule):** `TrustLog` stores `creator: Option<DeviceId>`, set alongside `board` before applying any wire or persisted entry (`set_board_with_creator`).
   - When `creator` is `None` (legacy): accepts `Genesis` as today; rejects `BoundGenesis`.
   - When `creator` is `Some(c)`: rejects legacy `Genesis`. Accepts `BoundGenesis` only if `self.founder.is_none()`, `self.board` is set, `sig` verifies under `founder` over `(board, founder, &delegation)`, and either:
     - `delegation` is `None` and `founder == c`, or
     - `delegation` is `Some(d)` and `d` verifies under `c` for `(board, founder)` (Section 3).
2. **`web/src/gossip.rs` (`Auth::accept` and `update_trust_locked`) & `src/sync/tree.rs` (`TreePeer`):** Pass `creator` into `Auth::new`, `Auth::load_authoritative`, `ordered_auth`, and `TreePeer::set_board_with_creator`. Rejected entries are never stored, never re-sent, and never set `founder`. Local `lockBoard()` / `claimWithPasskey()` also reject immediately before prompting or writing storage if `creator.is_some()` and this device is neither `creator` nor holding a verified delegation. Expose `canClaim` in `authState()` so the UI hides Claim for non-creators.

## 2. Compatibility

- **Protocol version:** Bump `PROTOCOL_VERSION` **7 → 8** (appending `BoundGenesis` to `TrustEntry`, matching every prior `TrustEntry` addition; share v8 with `TrustEntry::Server` if both ship together).
- **Old peer (≤ v7) with a new `t2.` link:** `decode_ticket` / `parse_ticket` rejects the `t2.` prefix (`not a board link` / update prompt). Old peers cannot join a creator-bound board and therefore cannot accept a stray claim or fork it.
- **Old peer with a crafted v1 link to a new board:** Impossible — `v2` KDF contexts produce a different topic and AEAD key from any `v1` link.
- **New peer (v8+) with an old v1 link or existing local board:** Loads `BoardSecret::Legacy(secret)` with `creator = None`. Keeps first-claim-wins + v0.1.6 `AuthComplete` catch-up guard, and interoperates with v7 peers (which show the standard newer-version banner and keep syncing).

## 3. Delegation (CLI-created board → browser)

An open CLI board (`boards host <slug>` without `--access`, or `connect --accept <dir>`) is created by the CLI's `.device`, but the owner may want to claim it from a browser (e.g., to attach a passkey and make the browser the permanent founder).

### Recommended mechanism: targeted delegation

```rust
pub struct ClaimDelegation {
    pub delegate: DeviceId,
    pub nonce: [u8; 16],
    pub sig: Vec<u8>, // creator signs ("riftpipe-claim-delegate-v1", board, delegate, nonce)
}
```

1. The browser joins the board and exposes its `deviceId()` (already exported by `web/src/tree_sync.rs`, or visible via `JoinRequest`).
2. On the CLI creator, the owner runs `riftpipe delegate-claim <dir> <device-id>` (or `riftpipe boards delegate-claim <slug> <device-id>`).
3. The CLI signs `ClaimDelegation`, marks `.riftpipe-host` as delegated (refusing to self-claim or issue a second delegation without `--force`, to avoid creator-caused splits), sends a transient `MeshMsg::ClaimDelegation` (appended wire variant, not persisted in `TrustLog`), and prints a pasteable token for offline handoff.
4. The browser verifies `ClaimDelegation` against `(board, creator, my_id)`, caches it locally, enables Claim, and on click emits `TrustEntry::BoundGenesis { founder: my_id, delegation: Some(d), sig }`. Once applied, `my_id` is the permanent `founder` (`Role::Admin`); the CLI creator is not automatically Admin unless granted.

**Alternative (open decision):** a one-time bearer claim link carrying an ephemeral delegation keypair `K_del` in the URL fragment (1-step UX, no copying `deviceId`, but anyone who intercepts that link can claim).

### Revocation and expiry

- **No wall-clock expiry in `TrustLog::try_apply`:** `TrustLog` is clockless and must replay persisted logs deterministically years later; a clock check would split skewed peers and break reloads. An optional soft expiry may exist only on the transient delivery offer (stop broadcasting after 24 h).
- **Revoking an unused delegation:** The creator claims the board itself (`BoundGenesis` with `delegation: None`) and syncs it to the swarm; once applied, no `DelegatedGenesis` can land on peers that have it. (Offline cancellation against a stolen delegate that reaches a third peer first isn't possible without a server; in that case mint a new board.)

### Creator device lost before anyone claims

Nobody can claim the board — any non-creator genesis is rejected, because peers cannot tell "creator permanently lost" apart from "creator offline" (allowing fallback claims would re-open the stray-claim attack). **No data is lost:** an unclaimed board is open (`LinkEditor`), so every member already has all files and recovers by creating a new creator-bound board, copying the files, claiming it, and sharing the new link. Mitigation: claim at creation (`boards host --access restricted`) and register a passkey or second Admin.

## 4. Passkey claims (`claimWithPasskey`)

`claimWithPasskey()` (`web/src/passkey.rs`) writes two entries: a genesis (if unclaimed) and `TrustEntry::Passkey { role: Admin, by: my_id }`.

- **Creator browser (`my_id == creator`):** emits `BoundGenesis { delegation: None }` + `Passkey`. Works identically to today.
- **Delegated browser:** emits `BoundGenesis { delegation: Some(d) }` + `Passkey`. `PasskeyLink` challenges already hash `(board, founder, device, nonce)` and work unchanged with `founder = my_id`.
- **Non-creator browser on an unclaimed board (no delegation):** `active_claim_ready()` rejects **before** the OS WebAuthn prompt (`"Only the board's creator (or a delegated device) can claim this board."`).
- **Already-claimed board, browser is an Admin:** skips genesis and registers the passkey as today (no creator check needed once claimed).

## 5. Coordination with board-server cards (`tk_cee35d6d`, `tk_1d3998da`)

- **One link change:** `TicketV2.exts` reserves TLV tag `1` for `ServerHint { wake_url: String, endpoint_id: [u8; 32] }`. Unknown tags are ignored on decode, so neither card needs a second link format.
- **Legacy boards adding a server:** A legacy board without a server keeps bare v1 hex; when it adds a server, it can either emit `t2.` with `BoardSecret::Legacy(secret)` + tag `1` (requires v8+ peers) or keep v1 hex for old peers (open coordination point with `tk_cee35d6d`).
- **Invite links (`#inv1.`):** Unchanged by creator-bound claims; invite approvals simply seal the `t2.` ticket (preserving both `creator` and any `ServerHint`).
- **`TrustEntry` & `PROTOCOL_VERSION`:** Both `BoundGenesis` and `TrustEntry::Server` append to `TrustEntry` (currently indices `0..=5`) and pin their indices in `wire_compat` tests. Shipped together they share v8; shipped separately, first takes index 6 / v8 and second takes index 7 / v9.
- **Wake/head keys (`tk_1d3998da`):** Derive from `BoardSecret::secret()` (v1 secret for legacy; `derive_key("riftpipe creator secret v1", nonce || creator)` for creator-bound).

## 6. Threats & `SECURITY.md` changes

| Threat | Status |
| --- | --- |
| Honest stray claim before catch-up on a new board | **Closed** (rejected locally and by every peer) |
| Modified/malicious link-holder claiming a new board or splitting a third device | **Closed** (every peer rejects non-creator `BoundGenesis` and legacy `Genesis`) |
| Link downgrade (stripping `creator` into a v1 link) | **Closed** (`v2` KDF contexts isolate topic and AEAD keys) |
| Cross-board replay of creator's genesis onto another unclaimed board | **Closed** (`BoundGenesis` binds `board` topic) |
| Compromised/leaked creator `.device` key (or double-delegation by creator) | **Not closed** (attacker *is* the creator; same trust as founder key) |
| Existing legacy (v1) boards and links | **Not closed** (stay first-claim-wins + v0.1.6 catch-up guard; recreate board to upgrade) |

**`SECURITY.md` updates:** Document `t2.` ticket + `v2` KDF separation, `BoundGenesis` and `ClaimDelegation`, update the "Known limits" stray-claim bullets to scope them to legacy v1 boards, and add the lost-unclaimed-creator recovery note.

## 7. Implementation task list

1. **Core crypto & ticket codec (`core::crypto`, `core::ticket`) — M:** Add `BoardSecret`, `v2` KDF contexts, `TicketV2` (`t2.<b64url>` with TLV `exts`, reserving tag 1 for `ServerHint`), legacy v1 fallback, and unit tests (downgrade separation, unknown TLV skipped, round-trip).
2. **Core trust log (`core::identity`, `core::sync`) — M:** Add `ClaimDelegation`, `TrustEntry::BoundGenesis`, `MeshMsg::ClaimDelegation`, `TrustLog::set_board_with_creator`, `PROTOCOL_VERSION` 7 → 8, `wire_compat` tests, and unit tests (non-creator rejected, cross-board replay rejected, delegated genesis accepted, legacy unchanged).
3. **Native CLI (`src/sync/`, `src/boards/`, `src/main.rs`) — M:** Wire `core::ticket` & `BoardSecret`, `.riftpipe-host` v2 line format, ensure `.device` on new open boards, `delegate-claim` CLI command, and hermetic tests (stray claim rejected on 3rd peer, delegated claim accepted, legacy board unchanged).
4. **Web WASM (`web/src/`) — M:** Wire `core::ticket` & `BoardSecret`, `riftpipe:board_secret` v2 format, pass `creator` through `Auth::new`/`load_authoritative`/`ordered_auth`/`accept`, update `lockBoard`/`claimWithPasskey`/`active_claim_ready`/`authState().canClaim`, seal `t2.` in `invite.rs`, and `web/test-headless.sh` tests (including third-device stray-claim rejection, delegated claim, passkey claim, legacy parity).
5. **Docs & riftboard pin (`SECURITY.md`, `riftboard`) — S:** Update `SECURITY.md` and diagrams; verify `riftboard` link handling (`linkTopic`, `canClaim` button hiding, delegation UX) and bump pin.
