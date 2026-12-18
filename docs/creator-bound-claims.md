# Creator-bound claims

**Status:** Shipped (v0.1.17) (card `tk_4ccb7365`, owner decision on `tk_b5b0eccc`: option 3). Security-reviewed with Gemini (`gemini-4-neon-medium`).

## Goal

Today, any holder of a board's share link can sign `TrustEntry::Genesis` on an unclaimed board. Two competing claims fork the board, and a third device sticks with whichever claim reaches it first forever (`a_stray_claim_heard_first_splits_a_third_device`). v0.1.6 stops honest stray claims while syncing, but a link-holder that never reached the host — or a modified client — can still split the board.

On **new boards**, only the device that created the board (or one specific device it delegates to) can sign the genesis claim. Every other peer rejects a genesis from anyone else, so no stray claim can land or split a third device. Existing boards and old links keep working unchanged.

## 1. Link & secret format, and where the check sits

### Board secret and key derivation (`core::crypto::BoardSecret`)

Replace raw `[u8; 32]` board secrets with an enum that exposes only typed derivation methods (never a version-stripped raw secret for downstream KDFs):

- `BoardSecret::Legacy([u8; 32])` — existing boards; uses the existing `v1` BLAKE3 contexts (`topic`, `mesh aead`, `rendezvous key/aead`, plus `wake`/`head` `v1` for board-server).
- `BoardSecret::CreatorBound { nonce: [u8; 32], creator: DeviceId }` — new boards. Computes `base = blake3::derive_key("riftpipe creator secret v1", nonce || creator)` (fixed 64-byte input), then derives **every** board key — `topic()`, `mesh_aead_key()`, `rendezvous_key()` + `rendezvous_aead_key()`, and board-server `wake_key()` / `head_key()` — with **`v2` contexts**.

**Why `v2` contexts everywhere:** If a creator-bound board reused `v1` contexts on `base`, a link-holder could compute `base` and craft a legacy `v1` link for the exact same swarm (or server wake/head slot), stripping `creator` and downgrading victims back to first-claim-wins. Separate `v2` contexts make link downgrade cryptographically impossible. (Invite channels in `core::invite` keep their own `channel_secret` KDF unchanged.)

### Share link (`core::ticket`)

Move ticket encoding into `riftpipe-core` (shared by native and web; `host` is opaque `postcard(EndpointAddr)` bytes so `core` stays iroh-free):

- **Legacy v1 (unchanged):** `#<hex(postcard((secret, addr)))>`.
- **New v2:** `#t2.<base64url(postcard(TicketV2))>` (unpadded RFC 4648 §5 via `data-encoding` already in `core`):
  ```rust
  struct TicketV2 {
      board: BoardSecret,        // Legacy([u8; 32]) | CreatorBound { nonce, creator }
      host: Vec<u8>,             // postcard(EndpointAddr)
      exts: Vec<(u8, Vec<u8>)>,  // TLV extensions; unknown tags ignored on decode
  }
  ```
- **Parser hardening (`core::ticket::decode`):** Cap input (8 KiB) and `exts` count; decode with `postcard::take_from_bytes` rejecting non-empty trailing bytes (both `TicketV2` and `EndpointAddr`); reject duplicate TLV tags; require `is_ascii()` + even length for v1 hex. In native `connect_dial`, a malformed `t2.` or `inv1.` link errors immediately (never falling through to WebRTC signaling, which would leak truncated secrets). In browser `iroh_connect`, an unparseable non-empty ticket returns `Err`, and a link sets `is_host` / persists `riftpipe:board_secret` only when `addr.id == my_id` **and** `creator` is `None` or `Some(my_device_id)`.

### Local persistence

- **Native:** Keep `.riftpipe-host` untouched for legacy boards and store new v2 hosts in **`.riftpipe-host.v2`** (a typed `HostFile { sk, board, auth_mark, delegated }` struct so `raise_auth_mark`/`drop_auth_mark` never clobber `delegated`, and an older binary pointed at the dir cannot overwrite the v2 key). Make v8+ `read_host` fail closed (`Err`) on unparseable existing files. Creating any new CLI board ensures `<dir>/.device` exists, and open v2 CLI hosts load `.device` and persist received `TrustEntry`s in `auth.state` so they remember a delegated claim across restarts.
- **Browser:** Store `v2:<nonce_hex>:<creator_hex>` in `riftpipe:board_secret` (guarding `LEGACY_TRUST_STORE_KEY` migration to `Legacy` only). Route `linkTopic`, `page_board_topic`, and `web/src/security/invite.rs` (`Owner` + `topic_of_link`) through `core::ticket` + `BoardSecret`, sealing the full `t2.` ticket (including `exts`) on invite approval.

### Genesis entry and enforcement

Append one `TrustEntry` variant (wire index 6; never reorder existing `0..=5`):

- **`TrustEntry::BoundGenesis { founder: DeviceId, delegation: Option<ClaimDelegation>, sig: Vec<u8> }`**
  - `sig` is `founder`'s Ed25519 signature over `postcard::to_allocvec(&("riftpipe-bound-genesis-v1", board, founder, &delegation))`, where `board` is the gossip topic. Binding `board` prevents replaying a creator's genesis onto another unclaimed board by the same creator. Dedup id (`entry_id`): `blake3::hash(sig)`.

Where the check sits:
1. **`core::identity::TrustLog::try_apply` (authoritative rule):** Replace `TrustLog::set_board(topic)` with `set_board(BoardBinding { topic, creator: Option<DeviceId> })` so the compiler forces every reconstruction site to pass `creator`. While `self.board` is `None`, `Genesis` and `BoundGenesis` defer (small pending cap, e.g. 8). Once bound:
   - `creator == None` (legacy): accepts `Genesis` as today; rejects `BoundGenesis`.
   - `creator == Some(c)`: rejects legacy `Genesis`. Accepts `BoundGenesis` iff `self.founder.is_none()`, `sig` verifies under `founder` over `(board, founder, &delegation)`, and either (`delegation` is `None` and `founder == c`) or (`delegation` is `Some(d)` with `d.delegate == founder` and `d.sig` verified under `c` over `(board, d.delegate, d.nonce)`).
2. **All `Auth` / `TreePeer` seams:** Thread `BoardBinding` through `Auth::new`, `Auth::load_authoritative`, `ordered_auth`, `load_trust_locked`, `Auth::accept` (test path kept in parity with `update_trust_locked`), `TreePeer`, `TreePeer::prepare_revoke`, `MeshConn` / `mesh::run`, `found_restricted_host`, and `apply_auth`. Rejected genesis entries are never stored, never re-sent, and never set `founder`. Expose `canClaim` in `authState()` so UI hides Claim for non-creators.

## 2. Compatibility

- **Protocol version:** Bump `PROTOCOL_VERSION` **7 → 8** (appending `TrustEntry::BoundGenesis` at index 6 and `MeshMsg::ClaimDelegation` at index 11, both pinned in `wire_compat` tests; share v8 with `TrustEntry::Server` if shipped together).
- **Old peer (≤ v7) with a new `t2.` link:** `decode_ticket` / `parse_ticket` rejects `t2.` (`not a board link` / update prompt). Old peers cannot join a creator-bound board and cannot fork it.
- **Old peer with a crafted v1 link to a new board:** Impossible — `v2` KDF contexts isolate topic and AEAD keys from every `v1` link.
- **New peer (v8+) with an old v1 link or existing local board:** Loads `BoardSecret::Legacy(secret)` (`creator = None`), keeping first-claim-wins + v0.1.6 `AuthComplete` catch-up guard and full v7 interop (v7 shows the standard version banner and keeps syncing).

## 3. Delegation (CLI-created board → browser)

An open CLI board (`boards host <slug>` without `--access`, or `connect --accept <dir>`) is created by the CLI's `.device`, but the owner may want to claim it from a browser (e.g., to attach a passkey and make the browser the permanent founder).

### Recommended mechanism: targeted delegation

```rust
pub struct ClaimDelegation {
    pub delegate: DeviceId,
    pub nonce: [u8; 16],
    pub sig: Vec<u8>, // creator signs postcard(("riftpipe-claim-delegate-v1", board, delegate, nonce))
}
```

1. The browser joins the board and exposes its `deviceId()` (already exported by `web/src/sync/tree_sync.rs`, or via `JoinRequest`).
2. On the CLI creator, the owner runs `riftpipe delegate-claim <dir> <device-id>` (or `riftpipe boards delegate-claim <slug> <device-id>`).
3. The CLI signs `ClaimDelegation`, saves it in `.riftpipe-host.v2` (refusing to self-claim or issue a second delegation without `--force`), sends `MeshMsg::ClaimDelegation` (re-sent on `NeighborUp` while unclaimed), and prints a pasteable token for offline handoff.
4. In the browser gossip loop, `MeshMsg::ClaimDelegation` is matched explicitly before `other =>` (avoiding `TrustAction::Refresh` lock contention) and discarded before Ed25519 verification unless `creator.is_some()`, `founder.is_none()`, `d.delegate == my_id`, and no valid delegation is held yet. Once verified, it is cached in `localStorage` keyed by topic (cleared once `founder.is_some()`), enabling Claim.
5. On creator-bound boards, `claim_waits_for_catch_up()` is bypassed for `creator` and a verified delegate (so offline handoff works without deadlocking on `AuthComplete`). Clicking Claim emits `BoundGenesis { founder: my_id, delegation: Some(d), sig }`, making `my_id` the permanent `founder` (`Role::Admin`); the CLI creator is not automatically Admin unless granted.

**Alternative (open decision — not recommended):** a one-time bearer claim link carrying an ephemeral keypair `K_del` in the fragment (1-step UX, but re-introduces link-interception claim hijacking and loses creator-to-device accountability).

### Revocation and expiry

- **No wall-clock expiry in `TrustLog::try_apply`:** `TrustLog` is clockless and must replay persisted logs years later; a clock check would split skewed peers and break reloads. An optional soft expiry applies only to re-sending the transient gossip offer (e.g., stop after 24 h).
- **Revoking an unused delegation:** The creator self-claims via `riftpipe claim <dir> --force` (or `riftpipe boards claim <slug> --force`), emitting `BoundGenesis { delegation: None }` and syncing it to the swarm; peers that apply it reject the delegate thereafter. (Against a stolen delegate that reaches an offline third peer first, mint a new board.)

### Creator device lost before anyone claims

Nobody can claim the board — peers cannot distinguish "creator lost" from "creator offline", and a fallback would re-open stray claims. **No data is lost:** an unclaimed board is `LinkEditor`, so any member already has all files and recovers by creating a new creator-bound board, copying the files, claiming it, and sharing the new link. Mitigation: claim at creation (`boards host --access restricted`) and register a passkey or second Admin.

## 4. Passkey claims (`claimWithPasskey`)

`claimWithPasskey()` (`web/src/security/passkey.rs`) writes a genesis (if unclaimed) plus `TrustEntry::Passkey { role: Admin, by: my_id }`. `active_claim_ready()` checks lock state **before** the OS WebAuthn prompt:

- **Already claimed (`locked()`):** allow iff `is_admin()` (so a non-creator Admin can still register a passkey); otherwise return `false` without prompting.
- **Unclaimed (`!locked()`):** if `creator.is_some()` and this device is neither `creator` nor a verified delegate, reject with `"Only the board's creator (or a delegated device) can claim this board."` (legacy boards keep `claim_waits_for_catch_up()`).
- **Creator or delegated browser:** emits `BoundGenesis` (`delegation: None` or `Some(d)`) + `Passkey`. `PasskeyLink` challenges already hash `(board, founder, device, nonce)` and work unchanged.

## 5. Coordination with board-server cards (`tk_cee35d6d`, `tk_1d3998da`)

- **One link format:** `TicketV2.exts` reserves TLV tag `1` for `ServerHint { wake_url: String, endpoint_id: [u8; 32] }`; unknown tags are ignored on decode.
- **Legacy boards adding a server:** Keep bare v1 hex when no server is set; when adding a server, emit `t2.` with `BoardSecret::Legacy(secret)` + tag `1` (requires v8+ peers) — or coordinate in `tk_cee35d6d` if v7 compat is wanted on legacy-plus-server links.
- **Invite links (`#inv1.`):** Unchanged; `InviteAsk::receive` checks `board_id_of(&topic) == invite.board`, which prevents an impostor on an invite channel from substituting a legacy ticket once `topic_of_link` uses `BoardSecret::topic()`.
- **`TrustEntry` & `PROTOCOL_VERSION`:** Both `BoundGenesis` and `TrustEntry::Server` append to `TrustEntry` (`0..=5`) and pin indices in `wire_compat`. Together they share v8; separately, first takes index 6 / v8 and second takes index 7 / v9.
- **Wake/head keys (`tk_1d3998da`):** Use `BoardSecret::wake_key()` and `BoardSecret::head_key()` (v1 vs v2 contexts) — never a raw `secret()`.

## 6. Threats & `SECURITY.md` changes

| Threat | Status |
| --- | --- |
| Honest stray claim before catch-up on a new board | **Closed** (rejected locally and by every peer) |
| Malicious link-holder claiming a new board or splitting a 3rd device | **Closed** (every peer rejects non-creator `BoundGenesis` and legacy `Genesis`) |
| Link downgrade (stripping `creator` into v1 link, or invite substitution) | **Closed** (`v2` KDFs across topic/AEAD/rendezvous/wake/head + invite `board_id` check) |
| Cross-board replay of creator's genesis onto another unclaimed board | **Closed** (`BoundGenesis` signs `board` topic) |
| Insider writes/deletes while a new board is still unclaimed | **Not closed** (unclaimed boards stay `LinkEditor` until claimed) |
| Leaked creator `.device` key, `--force` double-delegation, or `.riftpipe-host.v2` backup rollback after delegation | **Not closed** (creator key is root of trust; backup rollback clears local delegated guard) |
| Existing legacy (v1) boards and links | **Not closed** (stay first-claim-wins + v0.1.6 guard; recreate board to upgrade) |

**`SECURITY.md` updates:** Document `t2.` tickets + `v2` KDFs, `BoundGenesis` and `ClaimDelegation`, scope existing stray-claim "Known limits" bullets to legacy v1 boards, and add the unclaimed open-board and lost-creator notes.

## 7. Implementation task list

1. **Core crypto & ticket codec (`core::crypto`, `core::ticket`, `core::rendezvous`) — M:** Add `BoardSecret` with typed v1/v2 derivations (`topic`, `mesh_aead`, `rendezvous`, `wake`, `head`), hardened `TicketV2` (`t2.<b64url>`, 8 KiB cap, `take_from_bytes`, unique TLV tags, tag 1 reserved for `ServerHint`), legacy v1 decoder, and unit tests.
2. **Core trust log (`core::identity`, `core::sync`) — M:** Add `BoardBinding`, `ClaimDelegation`, `TrustEntry::BoundGenesis` (index 6), `MeshMsg::ClaimDelegation` (index 11), `PROTOCOL_VERSION` 7 → 8, `wire_compat` pins, and unit tests (non-creator rejected, cross-board replay rejected, delegated genesis accepted, legacy unchanged).
3. **Native CLI (`src/sync/`, `src/boards/`, `src/main.rs`) — M:** Thread `BoardBinding` through `TreePeer` (incl. `prepare_revoke`), `MeshConn`, `found_restricted_host`, `apply_auth`; add typed `HostFile` / `.riftpipe-host.v2` (fail-closed `read_host`), no signaling fallthrough on `t2.`/`inv1.`, ensure `.device` + `auth.state` persistence on open v2 hosts, add `delegate-claim` and `claim --force`, and hermetic tests (stray claim rejected on 3rd peer, delegated claim accepted, legacy unchanged).
4. **Web WASM (`web/src/`) — M:** Wire `core::ticket` & `BoardSecret` into `iroh_connect` (hardened `is_host` check), `linkTopic`, `page_board_topic`, `invite.rs` (`Owner` + `topic_of_link`), `load_trust_entries` (legacy-only migration); thread `BoardBinding` through `Auth::new`/`load_authoritative`/`ordered_auth`/`load_trust_locked`/`accept`; explicit `ClaimDelegation` match + `localStorage` cache; lock-state-aware `active_claim_ready()` + `authState().canClaim`; `web/test-headless.sh` tests (3rd-device stray rejection, delegated claim, passkey claim by creator/delegate/non-creator Admin, legacy parity).
5. **Docs & riftboard pin (`SECURITY.md`, `riftboard`) — S:** Update `SECURITY.md` and diagrams; verify `riftboard` link handling (`linkTopic`, `canClaim`, delegation UI) and bump pin.

## Review notes

Security review by Gemini (`gemini-4-neon-medium`, read-only against the codebase, 13 findings + 4 nits) was folded into the design above. Key items caught and addressed:
- **Compiler-enforced `BoardBinding`:** Caught 4 reconstruction sites (`load_trust_locked`, `TreePeer::prepare_revoke`, `mesh::run`, `found_restricted_host`/`apply_auth`) that would have dropped `creator` and broken revokes/reloads.
- **`.riftpipe-host.v2` + `HostFile` struct:** Caught that old binaries treat unparseable line 2 in `.riftpipe-host` as absent and overwrite it, and that `raise_auth_mark`/`drop_auth_mark` would drop extra lines.
- **Typed `BoardSecret` KDFs for `wake`/`head`:** Removed raw `secret()` exposure so server slots stay domain-separated between v1 and v2.
- **Delegation liveness & DoS:** Bypass `claim_waits_for_catch_up()` for creator/delegate; persist delegation on both sides + `auth.state` on open v2 CLI hosts; pre-filter `MeshMsg::ClaimDelegation` before `other =>` and before Ed25519 verify; add `riftpipe claim --force` for cancelling an unused delegation.
- **Parser & passkey edge cases:** Hardened `core::ticket::decode`, blocked signaling fallthrough on malformed `t2.`/`inv1.`, tightened `iroh_connect` `is_host` check, fixed `active_claim_ready()` for already-claimed non-creator Admins, and noted `Auth::accept` (`#[cfg(test)]`) parity with `update_trust_locked`.
