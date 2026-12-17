# Implementation Plan — `tk_4ccb7365`: Creator-Bound Claims

**Design doc:** `docs/creator-bound-claims.md` (merged)
**Owner decisions (`riftboard show riftpipe tk_4ccb7365`):**
1. CLI → browser hand-over uses targeted `delegate-claim` (not a one-time bearer claim link).
2. Board-server `ServerHint` shares the new `t2.` link format (reserved TLV tag `1`), so links change once.
3. `tk_4ccb7365` takes `PROTOCOL_VERSION = 8` alone (`TrustEntry::BoundGenesis` at index `6`, `MeshMsg::ClaimDelegation` at index `11`); the later board-server work (`TrustEntry::Server`) will take index `7` / `PROTOCOL_VERSION = 9`.
4. Lost creator device before any claim is accepted with no fallback (recover by copying files into a new board).
5. Ordering: read lock (`tk_fac7070c`, `v0.1.16`) ships first, then this build (`v0.1.17`), then the board server.

**Working rules (`agent.md`):**
- Never commit or push to the default branch; work on a feature branch.
- Run `deploy/ci/periodic-status.sh` before starting Step 1 and again before tagging `v0.1.17`.
- One riftpipe build/test worker at a time on hal (`deploy/hal-check.sh`, `BUILDQ_TIER=low`).
- Every networking/mesh test runs under `deploy/ci/hermetic-net.sh` (never hit n0 from the gate or ad-hoc loops).
- Protocol/crypto/security changes require an independent review before merge.

## Parallelism Map

```
Step 1 (agy: core::crypto + core::rendezvous)
 ├── Step 2 (agy: core::ticket) ─────────────────────────────┐
 ├── Step 3 (pi:  core::identity) ─► Step 4 (agy: core::sync) ┼─► Web track (needs Steps 1–4 only):
 │                                                            │    Step 8 (pi) ─► Step 9 (pi) ─► Step 10 (agy)
 └── Step 5 (agy: net::rendezvous + secrets, native-only) ────┴─► Native track (needs Steps 1–5):
                                                                   Step 6 (pi) ─► Step 7 (pi) ─► Step 11 (agy: v7↔v8)
                                                              (Native 5–7 and Web 8–10 touch nothing in common)
Step 12 (agy: SECURITY.md + docs) — touches nothing in common with Steps 1–11 (parallelizable any time)
Step 13 (pi:  gate + review + release v0.1.17) — after Steps 7, 10, 11, 12
Riftboard repo (after v0.1.17 release is non-draft): Step R1 (agy) ─► Step R2 (agy) ─► Step R3 (pi) ─► Step R4 (pi)
```

---

## Task 1 — Core Crypto & Ticket Codec

### Step 1 — `BoardSecret` enum and typed v1/v2 KDFs (`agy`)
- **Files:** `core/src/crypto.rs`, `core/src/rendezvous.rs`
- **Changes:**
  - In `core/src/crypto.rs`:
    - Add constants:
      - `const CREATOR_BASE_CONTEXT: &str = "riftpipe creator secret v1";`
      - `const TOPIC_V2_CONTEXT: &str = "riftpipe board topic v2";`
      - `const AEAD_V2_CONTEXT: &str = "riftpipe mesh aead v2";`
      - `const RENDEZVOUS_KEY_V1_CONTEXT: &str = "riftpipe board rendezvous key v1";`
      - `const RENDEZVOUS_KEY_V2_CONTEXT: &str = "riftpipe board rendezvous key v2";`
      - `const RENDEZVOUS_AEAD_V2_CONTEXT: &str = "riftpipe board rendezvous aead v2";`
      - `const WAKE_KEY_V1_CONTEXT: &str = "riftpipe board wake key v1";`
      - `const WAKE_KEY_V2_CONTEXT: &str = "riftpipe board wake key v2";`
      - `const HEAD_KEY_V1_CONTEXT: &str = "riftpipe board head key v1";`
      - `const HEAD_KEY_V2_CONTEXT: &str = "riftpipe board head key v2";`
    - Add `#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)] pub enum BoardSecret { Legacy([u8; SECRET_LEN]), CreatorBound { nonce: [u8; SECRET_LEN], creator: [u8; 32] } }`. Never expose a raw `secret(&self) -> [u8; 32]` method.
    - Implement on `BoardSecret`:
      - `pub fn generate_bound(creator: [u8; 32]) -> Self` (calls `generate_secret()` for `nonce`).
      - `pub fn creator(&self) -> Option<[u8; 32]>`.
      - Private `fn creator_base(nonce: &[u8; 32], creator: &[u8; 32]) -> [u8; 32]`: build fixed 64-byte `[u8; 64]` = `nonce || creator`, return `blake3::derive_key(CREATOR_BASE_CONTEXT, &buf)`.
      - `pub fn topic(&self) -> [u8; 32]`: `Legacy(s) => topic_from_secret(s)`, `CreatorBound { nonce, creator } => blake3::derive_key(TOPIC_V2_CONTEXT, &Self::creator_base(nonce, creator))`.
      - `pub fn mesh_cipher(&self) -> MeshCipher`: `Legacy(s) => MeshCipher::from_secret(s)`, `CreatorBound { nonce, creator } => MeshCipher::from_key(blake3::derive_key(AEAD_V2_CONTEXT, &Self::creator_base(nonce, creator)))`.
      - `pub fn rendezvous_signing_seed(&self) -> [u8; 32]`: `v1` on `s` vs `v2` on `base`.
      - `pub fn rendezvous_cipher(&self) -> MeshCipher`: `Legacy(s) => MeshCipher::from_rendezvous(s)` vs `v2` on `base`.
      - `pub fn wake_key(&self) -> [u8; 32]`: `WAKE_KEY_V1_CONTEXT` on `s` vs `WAKE_KEY_V2_CONTEXT` on `base`.
      - `pub fn head_key(&self) -> [u8; 32]`: `HEAD_KEY_V1_CONTEXT` on `s` vs `HEAD_KEY_V2_CONTEXT` on `base`.
    - Keep existing `topic_from_secret`, `MeshCipher::from_secret`, `MeshCipher::from_rendezvous` unchanged for legacy/invite-channel callers.
    - Add unit tests in `core/src/crypto.rs`:
      - `board_secret_legacy_matches_v1_functions`
      - `board_secret_v2_contexts_prevent_downgrade_to_legacy` (construct `base = creator_base(nonce, creator)` and assert `BoardSecret::Legacy(base)` yields different `topic`, `mesh_cipher` open failure, `rendezvous_signing_seed`, `rendezvous_cipher` open failure, `wake_key`, `head_key` from `CreatorBound { nonce, creator }`)
      - `board_secret_v2_changes_with_nonce_and_creator`
  - In `core/src/rendezvous.rs`:
    - Add `pub fn signing_seed_for(board: &BoardSecret) -> [u8; 32]`, `pub fn seal_txt_for(board: &BoardSecret, record: &Record) -> Result<Vec<String>, RecordTooLarge>`, `pub fn open_txt_for(board: &BoardSecret, txt: &[String]) -> Option<Record>` delegating to `board.rendezvous_signing_seed()` and `board.rendezvous_cipher()`.
    - Keep existing `signing_seed(&[u8; 32])`, `seal_txt(&[u8; 32], _)`, `open_txt(&[u8; 32], _)` delegating via `BoardSecret::Legacy(*secret)` so invite channels stay untouched.
    - Add unit test `creator_bound_rendezvous_roundtrip_and_v1_isolation` proving `seal_txt_for(&bound, _)` opens with `&bound` and fails with `Legacy(base)` or wrong `creator`.
- **Check:** `deploy/hal-check.sh -- 'cargo test -p riftpipe-core crypto:: rendezvous::'` (all tests pass).
- **Commit:** `core(crypto): add BoardSecret enum with domain-separated v1/v2 KDFs`

### Step 2 — Hardened `core::ticket` codec (`agy`) — *parallel with Steps 3, 5*
- **Files:** `core/src/ticket.rs` (new), `core/src/lib.rs`
- **Changes:**
  - Export `pub mod ticket;` in `core/src/lib.rs`.
  - Create `core/src/ticket.rs`:
    - Constants:
      - `pub const TICKET_V2_PREFIX: &str = "t2.";`
      - `pub const MAX_TICKET_LEN: usize = 8 * 1024;`
      - `pub const MAX_TICKET_EXTS: usize = 16;`
      - `pub const EXT_SERVER_HINT: u8 = 1;` (reserved for board-server `ServerHint { wake_url: String, endpoint_id: [u8; 32] }`)
    - Types:
      - `#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)] pub struct TicketV2 { pub board: BoardSecret, pub host: Vec<u8>, pub exts: Vec<(u8, Vec<u8>)> }`
      - `#[derive(Clone, Debug, PartialEq, Eq)] pub enum TicketError { Empty, TooLong, InvalidPrefix, InvalidEncoding, TrailingBytes, TooManyExts, DuplicateExtTag(u8) }` (implement `Display` + `std::error::Error`).
    - Functions:
      - `pub fn encode_v1(secret: &[u8; 32], host_postcard: &[u8]) -> String`: lowercase hex of `secret || host_postcard` (exact match to `postcard::to_allocvec(&(secret, addr))` because `[u8; 32]` has no length prefix in postcard).
      - `pub fn encode_v2(ticket: &TicketV2) -> Result<String, TicketError>`: validate `exts.len() <= MAX_TICKET_EXTS` and unique tags; `format!("t2.{}", data_encoding::BASE64URL_NOPAD.encode(&postcard::to_allocvec(ticket).expect("encode")))`; reject if result exceeds `MAX_TICKET_LEN`.
      - `pub fn encode(board: &BoardSecret, host_postcard: &[u8], exts: &[(u8, Vec<u8>)]) -> Result<String, TicketError>`: if `matches!(board, BoardSecret::Legacy(s))` and `exts.is_empty()` return `Ok(encode_v1(s, host_postcard))`, else `encode_v2(&TicketV2 { board: *board, host: host_postcard.to_vec(), exts: exts.to_vec() })`.
      - `pub fn decode(ticket: &str) -> Result<TicketV2, TicketError>`:
        - Reject empty or `ticket.len() > MAX_TICKET_LEN`.
        - If `let Some(body) = ticket.strip_prefix(TICKET_V2_PREFIX)`:
          - Decode with `data_encoding::BASE64URL_NOPAD.decode(body.as_bytes())`.
          - Decode with `postcard::take_from_bytes::<TicketV2>(&bytes)`; reject if `!rem.is_empty()` (`TrailingBytes`).
          - Reject if `t.exts.len() > MAX_TICKET_EXTS` or any duplicate TLV tag in `t.exts` (`DuplicateExtTag(tag)`).
          - Reject if `t.host.is_empty()`.
          - Return `Ok(t)`.
        - Else (legacy v1 hex):
          - Require `ticket.is_ascii()`, `ticket.len() % 2 == 0`, `ticket.len() > 64` (32-byte secret + ≥1 host byte).
          - Hex-decode into `bytes`, split `(secret, host) = bytes.split_at(32)`.
          - Return `Ok(TicketV2 { board: BoardSecret::Legacy(secret), host: host.to_vec(), exts: Vec::new() })`.
      - `pub fn is_prefixed_link(s: &str) -> bool`: returns `s.starts_with(TICKET_V2_PREFIX) || s.starts_with("inv1.")` (used by native `connect_dial` to refuse signaling fallthrough).
    - Unit tests in `core/src/ticket.rs`:
      - `v2_roundtrip_creator_bound_and_legacy_with_exts` (including tag `EXT_SERVER_HINT` and unknown tag `99` preserved/ignored)
      - `v1_hex_roundtrip_and_encoding_matches_raw_concat`
      - `decode_rejects_trailing_bytes_duplicate_tags_oversize_and_malformed_v1` (tests >8 KiB, >16 exts, duplicate tag `1`, appended extra byte on postcard, non-ASCII / odd-length / 64-hex-only v1, padded base64url)
      - `board_secret_and_ticket_v2_wire_layout_pinned` (pins `BoardSecret::Legacy` = discriminant `0`, `BoardSecret::CreatorBound` = discriminant `1`).
- **Check:** `deploy/hal-check.sh -- 'cargo test -p riftpipe-core ticket::'` (all tests pass).
- **Commit:** `core(ticket): add hardened v1/t2 ticket codec with reserved TLV extensions`

---

## Task 2 — Core Trust Log & Protocol Version 8

### Step 3 — `BoardBinding`, `ClaimDelegation`, and `TrustEntry::BoundGenesis` (`pi`) — *parallel with Steps 2, 5*
- **Files:** `core/src/identity.rs`, `core/src/epoch.rs` (tests), `core/src/recovery.rs` (tests), `core/src/onboard.rs` (tests), `src/sync/tree.rs` (2-line bridge so workspace compiles)
- **Changes:**
  - In `core/src/identity.rs`:
    - Add:
      ```rust
      #[derive(Clone, Copy, Debug, PartialEq, Eq)]
      pub struct BoardBinding {
          pub topic: [u8; 32],
          pub creator: Option<DeviceId>,
      }
      impl BoardBinding {
          pub fn legacy(topic: [u8; 32]) -> Self { Self { topic, creator: None } }
          pub fn creator_bound(topic: [u8; 32], creator: DeviceId) -> Self { Self { topic, creator: Some(creator) } }
          pub fn from_secret(secret: &crate::crypto::BoardSecret) -> Self {
              Self { topic: secret.topic(), creator: secret.creator() }
          }
      }
      ```
    - Add `ClaimDelegation`:
      ```rust
      #[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
      pub struct ClaimDelegation {
          pub delegate: DeviceId,
          pub nonce: [u8; 16],
          pub sig: Vec<u8>,
      }
      ```
      with domain-separated signing helper `claim_delegate_msg(board: &[u8; 32], delegate: &DeviceId, nonce: &[u8; 16])` over `("riftpipe-claim-delegate-v1", board, delegate, nonce)`, `ClaimDelegation::verify(&self, board: &[u8; 32], creator: &DeviceId) -> bool`, and offline pasteable token helpers `ClaimDelegation::encode_token(&self) -> String` (`"d1." + BASE64URL_NOPAD(postcard(self))`) and `ClaimDelegation::decode_token(s: &str) -> Option<Self>` (rejecting >1 KiB, bad prefix, trailing bytes via `postcard::take_from_bytes`).
    - Append variant index `6` to `TrustEntry` (never reorder `0..=5`):
      ```rust
      /// Creator-bound board root (protocol v8, APPENDED at index 6).
      BoundGenesis { founder: DeviceId, delegation: Option<ClaimDelegation>, sig: Vec<u8> },
      ```
      with `bound_genesis_msg(board: &[u8; 32], founder: &DeviceId, delegation: &Option<ClaimDelegation>)` over `("riftpipe-bound-genesis-v1", board, founder, delegation)`.
    - Add methods on `DeviceKey`:
      - `pub fn delegate_claim(&self, board: &[u8; 32], delegate: DeviceId, nonce: [u8; 16]) -> ClaimDelegation`
      - `pub fn bound_genesis(&self, board: &[u8; 32], delegation: Option<ClaimDelegation>) -> TrustEntry`
    - Update `entry_id(e: &TrustEntry)`: include `TrustEntry::BoundGenesis { sig, .. } => *blake3::hash(sig).as_bytes()`.
    - In `TrustLog`:
      - Change field `board: Option<[u8; 32]>` → `board: Option<BoardBinding>`.
      - Add `const MAX_PENDING_GENESIS: usize = 8;`.
      - Change `pub fn set_board(&mut self, board: BoardBinding)` (and add `pub fn binding(&self) -> Option<BoardBinding>`).
      - Update `apply`: enforce `MAX_PENDING_GENESIS` when buffering deferred `Genesis` or `BoundGenesis`.
      - Update `try_apply`:
        - `TrustEntry::Genesis { founder, sig }`:
          - Verify signature first (`Rejected` if invalid).
          - If `self.board` is `None`: return `Outcome::Deferred`.
          - If `binding.creator.is_some()` or `self.founder.is_some()`: return `Outcome::Rejected`.
          - Otherwise apply `founder` as `Role::Admin`.
        - `TrustEntry::BoundGenesis { founder, delegation, sig }`:
          - If `self.board` is `None`: return `Outcome::Deferred`.
          - Let `Some(creator) = binding.creator` else return `Outcome::Rejected`.
          - If `self.founder.is_some()`: return `Outcome::Rejected`.
          - Verify `sig` under `founder` over `bound_genesis_msg(&binding.topic, founder, delegation)` (`Rejected` if invalid).
          - Check authorization:
            - `None` => require `*founder == creator`
            - `Some(d)` => require `d.delegate == *founder && d.verify(&binding.topic, &creator)`
            else return `Outcome::Rejected`.
          - Set `self.founder = Some(*founder)`, `self.roles.insert(*founder, Role::Admin)`, return `Outcome::Applied`.
        - `TrustEntry::PasskeyLink`: extract `binding.topic` from `self.board`.
    - Update existing `TrustLog::new()` unit tests in `core/src/identity.rs`, `core/src/epoch.rs` (lines 550, 652, 673, 803), `core/src/recovery.rs` (line 1544), `core/src/onboard.rs` (line 347) to call `.set_board(BoardBinding::legacy(...))`.
    - Update the 2 direct `TrustLog::set_board` calls in `src/sync/tree.rs` (lines 437, 1193) to `BoardBinding::legacy(board)` as a compile bridge until Step 6.
    - Add required unit tests in `core/src/identity.rs`:
      - `bound_genesis_rejects_stray_non_creator_on_third_device` (stray non-creator `BoundGenesis` and legacy `Genesis` both rejected; creator `BoundGenesis` subsequently applied)
      - `bound_genesis_accepts_creator_delegated_claim_and_rejects_wrong_delegate`
      - `bound_genesis_rejects_cross_board_replay` (same creator's `BoundGenesis` signed for topic A rejected on topic B; same for `ClaimDelegation` replayed across boards)
      - `legacy_board_accepts_genesis_and_rejects_bound_genesis`
      - `genesis_defers_until_board_bound_and_respects_pending_cap`
      - `claim_delegation_token_roundtrip_and_rejects_trailing_bytes`
- **Check:** `deploy/hal-check.sh -- 'cargo test -p riftpipe-core identity:: epoch:: recovery:: onboard::'` (all tests pass).
- **Commit:** `core(identity): enforce BoardBinding, BoundGenesis, and ClaimDelegation in TrustLog`

### Step 4 — `MeshMsg::ClaimDelegation`, `PROTOCOL_VERSION` 7 → 8, and `wire_compat` pins (`agy`)
- **Files:** `core/src/sync.rs`
- **Changes:**
  - Bump `pub const PROTOCOL_VERSION: u32 = 8;` (line 158).
  - Append variant index `11` to `MeshMsg` (after `AuthCompleteRequest` at index `10`):
    ```rust
    /// Creator's signed delegation allowing one target device to sign `BoundGenesis`
    /// on an unclaimed creator-bound board (protocol v8, APPENDED at index 11).
    ClaimDelegation(crate::identity::ClaimDelegation),
    ```
  - Update `VersionMonitor` test asserting `PROTOCOL_VERSION` (line 4654: `assert_eq!(PROTOCOL_VERSION, 8);`).
  - In `mod wire_compat`:
    - Append `(MeshMsg::ClaimDelegation(k.delegate_claim(&[1; 32], [2; 32], [3; 16])), 11)` to `mesh_msg_indexes_pinned_and_legacy_peers_skip_chunks`.
    - Add test `v8_bound_genesis_and_claim_delegation_pinned_and_v7_peers_skip_them`:
      - Pin `TrustEntry::BoundGenesis` postcard discriminant = `6`, and `MeshMsg::Trust(BoundGenesis)` prefix = `[4, 6]`.
      - Pin `MeshMsg::ClaimDelegation` postcard discriminant = `11`.
      - Define `LegacyV7TrustEntry` (variants `0..=5`) and `LegacyV7MeshMsg` (variants `0..=10`) exactly as `v0.1.16` (latest v7) knows them.
      - Assert `postcard::from_bytes::<LegacyV7TrustEntry>(&bound_genesis_bytes).is_err()`, `postcard::from_bytes::<LegacyV7MeshMsg>(&mesh_bound_genesis_bytes).is_err()`, and `postcard::from_bytes::<LegacyV7MeshMsg>(&mesh_delegation_bytes).is_err()`.
      - Assert `LegacyV7MeshMsg` still decodes v8's `MeshMsg::Trust(k.genesis())`, `MeshMsg::Trust(k.set_access(...))`, `MeshMsg::AuthComplete { .. }`, and `MeshMsg::Sync(SyncMsg::Hello { .. })` cleanly.
- **Check:** `deploy/hal-check.sh -- 'cargo test -p riftpipe-core sync::wire_compat'` (all tests pass).
- **Commit:** `core(sync): bump PROTOCOL_VERSION to 8, append MeshMsg::ClaimDelegation, and pin wire_compat`

---

## Task 3 — Native CLI (`src/net/`, `src/secrets.rs`, `src/sync/`, `src/boards/`, `src/main.rs`)

### Step 5 — `BoardSecret` rendezvous helpers and `.riftpipe-host.v2` sealing (`agy`) — *parallel with Steps 2–4*
- **Files:** `src/net/rendezvous.rs`, `src/secrets.rs`, `src/sync/mesh.rs`
- **Changes:**
  - In `src/sync/mesh.rs`: add `pub const HOST_FILE_V2: &str = ".riftpipe-host.v2";` right after `HOST_FILE`.
  - In `src/secrets.rs::seal_dir` (line 435): include `Some(dir.join(crate::sync::mesh::HOST_FILE_V2))` in `files` so sealing a board dir seals `.riftpipe-host.v2` as well as `.riftpipe-host`. Add unit test in `src/secrets.rs` verifying `.riftpipe-host.v2` is sealed and verified in place.
  - In `src/net/rendezvous.rs`:
    - Add `BoardSecret`-taking functions `board_key_for(board: &BoardSecret) -> SecretKey`, `open_packet_for(board: &BoardSecret, p: &SignedPacket) -> Option<Record>`, `sign_record_for(board: &BoardSecret, txt: &[String], newest_seen_us: Option<u64>) -> Result<SignedPacket>`, `publish_once_for(backends: &[Backend], board: &BoardSecret, me: &EndpointAddr) -> Result<(usize, usize)>`, and `Rendezvous::spawn_for(..., board: BoardSecret, cfg: &DiscoveryConfig)` using `core::rendezvous::{signing_seed_for, seal_txt_for, open_txt_for}`.
    - Keep existing `[u8; 32]` wrappers delegating via `BoardSecret::Legacy(*secret)` so all existing callers stay green until Step 6.
    - Add unit test proving a `CreatorBound` rendezvous record signs/opens under `CreatorBound` and cannot be opened under `Legacy`.
- **Check:** `deploy/hal-check.sh -- 'cargo test --lib net::rendezvous:: secrets::'` (all tests pass).
- **Commit:** `net(rendezvous)+secrets: add BoardSecret rendezvous API and seal .riftpipe-host.v2`

### Step 6 — Native `HostFile` / `.riftpipe-host.v2`, ticket codec, and `BoardBinding` threading (`pi`)
- **Files:** `src/sync/mesh.rs`, `src/sync/tree.rs`, `src/boards/cmd.rs`, `src/main.rs`, `tests/boards_cli.rs`, `tests/mesh.rs`
- **Changes:**
  - In `src/sync/mesh.rs`:
    - Replace `encode_ticket` / `decode_ticket` to wrap `riftpipe_core::ticket::{encode, decode}` + `postcard::take_from_bytes::<EndpointAddr>(&t.host)` (rejecting trailing bytes on `EndpointAddr`). Return `Option<DecodedMeshTicket>` (`pub struct DecodedMeshTicket { pub board: BoardSecret, pub addr: EndpointAddr, pub exts: Vec<(u8, Vec<u8>)> }`), keeping `encode_ticket(board: &BoardSecret, addr: &EndpointAddr, exts: &[(u8, Vec<u8>)]) -> String` and `board_fingerprint(board: &BoardSecret) -> String`.
    - Add typed `HostFile`:
      ```rust
      #[derive(Serialize, Deserialize, Clone, Debug)]
      pub struct HostFile {
          pub version: u8, // 1 = legacy .riftpipe-host, 2 = .riftpipe-host.v2
          pub sk: [u8; 32],
          pub board: BoardSecret,
          pub auth_mark: u64,
          pub delegated: Option<ClaimDelegation>,
      }
      ```
    - Update `read_host(dir: &Path) -> std::io::Result<Option<HostFile>>`:
      1. If `dir.join(HOST_FILE_V2)` exists: read via `secrets::read_secret_file`, decode `HostFile` via `postcard::take_from_bytes` (reject trailing bytes or `version != 2`); fail closed (`Err(InvalidData)`) on any unparseable existing file.
      2. Else if `dir.join(HOST_FILE)` exists: read via `secrets::read_secret_file`, parse line 1 (`sk`), line 2 (`secret`), optional line 3 (`auth_mark`); fail closed (`Err(InvalidData)`) if unparseable — never return `Ok(None)` for a corrupt existing file.
      3. Else return `Ok(None)`.
    - Update `write_host(dir, &HostFile)` and `write_host_verified(dir, &HostFile)`: version 1 writes legacy 2/3-line `.riftpipe-host`; version 2 writes postcard `.riftpipe-host.v2` via `secrets::write_secret_file[_verified]`.
    - Update `raise_auth_mark` and `drop_auth_mark` to read `HostFile`, mutate only `auth_mark`, and write back — never clobbering `delegated`.
    - Update `load_or_create_host(dir, fresh) -> Result<HostFile>`:
      - On `fresh` (`--new-board`): after `check_other_namespaces`, remove both `.riftpipe-host.v2` and `.riftpipe-host` if present.
      - When minting a new board: call `load_or_create_device(dir)` first, mint `BoardSecret::generate_bound(device.id())`, write `HostFile { version: 2, sk, board, auth_mark: 0, delegated: None }` to `.riftpipe-host.v2`.
    - Thread `BoardSecret` through `JoinOpts`, `MeshConn` (storing `binding: BoardBinding`, `board.mesh_cipher()`, `Rendezvous::spawn_for(..., board, ...)`), `join_and_run` / `join_and_run_with`, and `mesh::run` (`peer.set_board(binding)`).
    - Update `found_restricted_host(dir, access)`: read `HostFile`, set `BoardBinding::from_secret(&host.board)`, emit `key.bound_genesis(&topic, None)` for `CreatorBound` or `key.genesis()` for `Legacy`.
    - Add unit tests in `src/sync/mesh.rs`:
      - `read_host_and_load_or_create_fail_closed_on_corrupt_host_files`: verify `read_host` and `load_or_create_host(..., false)` return `Err(InvalidData)` and leave both corrupt `.riftpipe-host.v2` and corrupt `.riftpipe-host` untouched on disk (never overwriting them).
      - `decode_ticket_rejects_trailing_bytes_in_endpoint_addr`: build a `TicketV2` whose `host` field is `postcard(EndpointAddr) || [0x01]` and assert `decode_ticket` returns `None`.
  - In `src/sync/tree.rs`:
    - Store `binding: Option<BoardBinding>` alongside `board: Option<[u8; 32]>` (or replace `board` with `binding: Option<BoardBinding>` and helper `fn board(&self) -> Option<[u8; 32]>`).
    - Change `pub fn set_board(&mut self, binding: BoardBinding)` so every caller must supply `creator`.
    - Update `TreePeer::prepare_revoke` (line 1193) to call `authoritative.set_board(binding)` (passing `creator` so `BoundGenesis` replays during revoke preparation!).
    - Add helper `pub fn make_genesis(&self, delegation: Option<ClaimDelegation>) -> Option<TrustEntry>` (signs `BoundGenesis` when `creator.is_some()` else `Genesis`).
  - In `src/main.rs`:
    - In `connect_dial`: before signaling fallthrough, if `riftpipe_core::ticket::is_prefixed_link(target)` and `decode_ticket(target)` fails, return `Err(anyerr("invalid or unsupported board ticket (t2./inv1.)"))` immediately (never fall through to WebRTC signaling!).
    - In `apply_auth`: take `binding: BoardBinding`. For `AuthRole::Host { .. }` when `binding.creator.is_some()` and neither `--restricted` nor `--access` is set (open v2 CLI host): load `<dir>/.device`, call `peer.set_identity(key, false)` and `peer.restore_auth(dir)` so received `TrustEntry`s (such as a delegated claim) persist in `auth.state` across restarts without self-claiming. When `--restricted`/`--access` is set on a host, emit `BoundGenesis` (v2) or `Genesis` (v1) via `peer.make_genesis(None)`.
    - In `connect_accept`: use `load_or_create_host` returning `HostFile`, `encode_ticket(&host.board, &addr, &[])`, and `BoardBinding::from_secret(&host.board)`.
  - In `src/boards/cmd.rs`:
    - Update `cmd_host` (on rollback remove `HOST_FILE_V2` too), `cmd_join` (use new `decode_ticket` and `board.topic()`), `cmd_reset_auth_mark` (check whichever of `.riftpipe-host.v2` / `.riftpipe-host` exists).
  - Update existing tests in `src/sync/mesh.rs`, `src/sync/tree.rs`, `tests/boards_cli.rs`, `tests/mesh.rs` for the new `BoardBinding` / `BoardSecret` signatures (including updating `drop_auth_mark_removes_only_the_mark` for fail-closed `read_host` and verifying legacy `.riftpipe-host` tests still pass).
- **Check:** `deploy/hal-check.sh -- 'deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --workspace --profile gate'` (full workspace compiles and passes under hermetic net).
- **Commit:** `cli(mesh): add .riftpipe-host.v2 HostFile, wire core::ticket, and enforce BoardBinding`

### Step 7 — Native `delegate-claim`, `claim --force`, and required native tests (`pi`)
- **Files:** `src/sync/control.rs`, `src/sync/mesh.rs`, `src/sync/tree.rs`, `src/boards/cmd.rs`, `src/main.rs`, `tests/mesh.rs`, `tests/boards_cli.rs`
- **Changes:**
  - In `src/sync/control.rs`:
    - Add `Command::DelegateClaim(ClaimDelegation)` (`delegate-claim <d1.token>`) and `Command::Claim { force: bool }` (`claim` / `claim-force`) to `Command` and `parse_line`.
  - In `src/sync/mesh.rs`:
    - Add `pub fn set_delegated(dir: &Path, delegation: Option<ClaimDelegation>) -> std::io::Result<()>` using `read_host` + `write_host_verified` (preserves `sk`, `board`, `auth_mark`).
    - In `mesh::run`:
      - For a host (`bootstrap.is_none()`), load `active_delegation: Option<(ClaimDelegation, Instant)>` from `read_host(dir)?.delegated` at startup.
      - Handle `Command::DelegateClaim(d)`: store in `active_delegation` (with fresh `Instant::now()`), broadcast `MeshMsg::ClaimDelegation(d)` to swarm while `peer.founder().is_none()`.
      - Handle `Command::Claim { force }`: refuse if `active_delegation.is_some() && !force`; else call `peer.claim_self(dir)` (signs `BoundGenesis { delegation: None }`, enables auth-mark tracking, saves `auth.state`, raises `auth_mark`, mints epoch 1), clear `active_delegation` and call `set_delegated(dir, None)`, broadcast trust + epoch to swarm.
      - On `Event::NeighborUp`: if `bootstrap.is_none() && peer.founder().is_none()`, and `active_delegation` is `Some((d, since))` with `since.elapsed() < Duration::from_secs(86_400)`, include `(Scope::Swarm, None, MeshMsg::ClaimDelegation(d.clone()))` in catch-up. Once `peer.founder().is_some()`, clear `active_delegation`.
      - In `Event::Received`: explicitly match `MeshMsg::ClaimDelegation(_) => {}` (native joiners ignore it; browsers act on it).
  - In `src/sync/tree.rs`:
    - Add `pub fn claim_self(&mut self, dir: &Path) -> Vec<MeshMsg>`: checks `self.trust.founder().is_none()`, calls `self.track_auth_mark()` (required so `save_auth` raises `auth_mark` in `.riftpipe-host.v2` on an open v2 host), signs `make_genesis(None)`, applies via `add_trust`, runs `startup()` (mints epoch 1), calls `save_auth(dir)`, returns `[MeshMsg::Trust(genesis), MeshMsg::Epoch(ep1)]`.
  - In `src/main.rs` and `src/boards/cmd.rs`:
    - Add `riftpipe delegate-claim <dir|board> <device-id> [--force]` and `riftpipe boards delegate-claim <slug> <device-id> [--force]`:
      - Verify `HostFile` is `CreatorBound { creator, .. }` and `<dir>/.device` matches `creator`.
      - Check persisted `auth.state` (if any) under `BoardBinding::from_secret(&host.board)`: refuse if already claimed.
      - Refuse if `host.delegated` targets another device unless `--force`; if same target, re-use existing delegation idempotently.
      - Sign `key.delegate_claim(&topic, target, rand::random())`, save via `set_delegated(dir, Some(d))`, append `delegate-claim <token>` to `.riftpipe-control` if `control::peer_running(dir)`, and print `<token>` (`d1.…`) to stdout.
    - Add `riftpipe claim <dir|board> [--force]` and `riftpipe boards claim <slug> [--force]`:
      - Verify `HostFile` is `CreatorBound` and `.device` matches `creator`. Refuse if `host.delegated.is_some() && !force`.
      - If `control::peer_running(dir)`, append `claim` / `claim-force` to `.riftpipe-control`; else claim offline (apply `BoundGenesis { delegation: None }`, `track_auth_mark()`, mint epoch 1, save `auth.state`, clear `delegated`).
  - Add required hermetic integration tests in `tests/mesh.rs` and `tests/boards_cli.rs`:
    1. `tests/mesh.rs::creator_bound_stray_claim_rejected_on_third_peer` — 3-peer hermetic mesh: creator host A, non-creator joiner B sending forged `BoundGenesis` and legacy `Genesis`, third peer C hearing B before A → C rejects both of B's entries, accepts A's `BoundGenesis`, persists across restart.
    2. `tests/mesh.rs::creator_bound_delegated_claim_accepted_and_persisted_on_open_host` — open v2 CLI host A runs `delegate-claim` for peer B; B signs `BoundGenesis { delegation: Some(d) }`; third peer C and host A both accept B as founder; A restarts and restores B as founder from `auth.state`.
    3. `tests/mesh.rs::creator_bound_claim_force_cancels_unused_delegation` — A delegates to B, then runs `claim --force` (verifying `auth_mark` is raised in `.riftpipe-host.v2`); third peer C applies A's `BoundGenesis { delegation: None }` and rejects B's later delegated genesis.
    4. `tests/boards_cli.rs::legacy_v1_host_file_and_link_unchanged` — pre-existing `.riftpipe-host` loads as `BoardSecret::Legacy`, emits bare v1 hex link, accepts legacy `Genesis`, rejects `BoundGenesis`; also verifies `raise_auth_mark`/`drop_auth_mark` preserve `delegated` on `.riftpipe-host.v2`.
    5. `tests/boards_cli.rs::malformed_t2_and_inv1_reject_without_signaling` — `riftpipe connect t2.bad <dir>` and `riftpipe connect inv1.bad <dir>` exit non-zero immediately without touching `--signal`.
- **Check:** `deploy/hal-check.sh -- 'deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test mesh --test boards_cli -E "test(/creator_bound|legacy_v1|malformed_t2/)"'` (all 5 tests pass).
- **Commit:** `cli(auth): add delegate-claim, claim --force, and creator-bound mesh tests`

---

## Task 4 — Web WASM (`web/src/`) — *parallel with Task 3 (Steps 5–7); depends on Steps 1–4 only*

### Step 8 — Wire `core::ticket`, `BoardSecret`, and `BoardBinding` through `web/src/` (`pi`)
- **Files:** `web/src/iroh_link.rs`, `web/src/rendezvous.rs`, `web/src/file.rs`, `web/src/invite.rs`, `web/src/tree_sync.rs`, `web/src/gossip.rs`
- **Changes:**
  - `web/src/iroh_link.rs`:
    - `pub struct DecodedTicket { pub board: BoardSecret, pub addr: EndpointAddr, pub exts: Vec<(u8, Vec<u8>)> }`.
    - `pub fn ticket_of(board: &BoardSecret, addr: &EndpointAddr, exts: &[(u8, Vec<u8>)]) -> String`: encodes `addr` with `postcard::to_allocvec` and calls `riftpipe_core::ticket::encode`.
    - `pub fn parse_ticket(ticket: &str) -> Result<DecodedTicket, String>`: calls `riftpipe_core::ticket::decode(ticket)`, decodes `addr` with `postcard::take_from_bytes::<EndpointAddr>(&t.host)` rejecting non-empty remainder.
  - `web/src/rendezvous.rs`:
    - Update `board_key`, `open_packet`, `sign_record`, `publish_once`, `resolve_record`, `resolve_once`, `Rendezvous::spawn` to take `&BoardSecret` / `BoardSecret` (via `core::rendezvous::{signing_seed_for, seal_txt_for, open_txt_for}`).
    - In `Rendezvous::spawn_channel`: wrap `channel_secret: [u8; 32]` in `BoardSecret::Legacy(secret)`.
  - `web/src/file.rs`:
    - `link_topic`: use `iroh_link::parse_ticket(ticket)` → `decoded.board.topic()`.
  - `web/src/invite.rs`:
    - `topic_of_link`: use `iroh_link::parse_ticket(ticket)` → `decoded.board.topic()`.
    - `Owner`: replace `secret: [u8; 32]` with `board: BoardSecret` and `exts: Vec<(u8, Vec<u8>)>`. Update `listen(node, board, exts, topic)` and `answer_invite_request` to seal the full ticket via `iroh_link::ticket_of(&o.board, &o.node.addr(), &o.exts)` (preserving `exts` such as `ServerHint`).
  - `web/src/tree_sync.rs`:
    - `persist_board_secret(&BoardSecret)` / `persisted_board_secret() -> Option<BoardSecret>` / `load_or_create_board_secret() -> BoardSecret`:
      - Store `BoardSecret::CreatorBound { nonce, creator }` in `riftpipe:board_secret` as `"v2:<nonce_hex>:<creator_hex>"` and `BoardSecret::Legacy(s)` as 64-hex (backward-compatible read).
      - Minting a fresh browser board calls `BoardSecret::generate_bound(load_or_create_device().id())`.
    - `iroh_connect(ticket, on_change)`:
      - If `!ticket.is_empty()`, call `parse_ticket(&ticket).map_err(|e| JsValue::from_str(&format!("not a board link: {e}")))?` (never fall back to hosting on an unparseable non-empty ticket!).
      - Compute `my_device_id = load_or_create_device().id()`.
      - Hardened `is_host` helper `fn ticket_is_host(parsed: Option<&DecodedTicket>, my_id: EndpointId, my_device_id: DeviceId) -> bool`: `match parsed { Some(t) => t.addr.id == my_id && t.board.creator().is_none_or(|c| c == my_device_id), None => true }`.
      - Only call `persist_board_secret(&board)` when `is_host`.
      - Build `binding = BoardBinding::from_secret(&board)`; pass `binding` into `Auth::load_authoritative`, `board` into `node.join`, and `(board, exts)` into `crate::invite::listen` and `ticket_of`.
    - `page_board_topic`: parse `location.hash` via `parse_ticket` → `board.topic()`, else `load_or_create_board_secret().topic()`.
  - `web/src/gossip.rs`:
    - `Node::join`: accept `board: BoardSecret` (use `board.topic()`, `board.mesh_cipher()`, `Rendezvous::spawn(..., board, ...)`).
    - Thread `BoardBinding` through `Auth` (`binding: BoardBinding` replacing `topic: [u8; 32]`, with helper `self.topic()` and `delegation: Option<ClaimDelegation>`), `Auth::new(identity, binding)`, `Auth::load_authoritative(identity, binding, claimed)`, `ordered_auth(binding, seed, entries)`, `load_trust_locked(lock, binding, device)`, `update_trust_locked(lock, binding, au, sy, action, session)` (line 1165), `trust_action(binding, au, sy, action, session)` (line 1286), `Auth::accept` (`#[cfg(test)]`, keeping parity with `update_trust_locked`), and `load_trust_entries(binding, me, migrate)` (guard `LEGACY_TRUST_STORE_KEY` migration to `binding.creator.is_none()` only!).
    - In `legacy_trust_founder()` (line 1527): call `legacy.set_board(BoardBinding::legacy([0; 32]))` before applying entries so deferred `Genesis` still resolves.
    - In `update_trust_locked` (`TrustAction::Claim` and `TrustAction::ClaimPasskey`) and `#[cfg(test)] Auth::lock_as_author`: emit `BoundGenesis` when `binding.creator.is_some()` (else legacy `Genesis`).
    - In `Auth::can_claim(&self) -> bool`: `!self.locked() && match self.binding.creator { None => true, Some(c) => self.my_id() == c || self.delegation.is_some() }`.
    - In `GossipTreeSync::auth_state(&self)` (line 2691): add `"canClaim": a.can_claim()`, `"creator": a.binding.creator.map(|c| hex32(&c)).unwrap_or_default()`, `"delegated": a.delegation.is_some()`.
    - Temporarily match `MeshMsg::ClaimDelegation(_) => {}` in the receive loop (wired fully in Step 9).
- **Check:** `deploy/hal-check.sh -- 'cd web && cargo check --target wasm32-unknown-unknown --tests && cargo clippy --target wasm32-unknown-unknown --all-targets -- -D warnings'` (compiles cleanly with zero warnings).
- **Commit:** `web: wire core::ticket, BoardSecret, and BoardBinding through wasm crate`

### Step 9 — Browser delegation receive/cache, `acceptClaimDelegation`, catch-up bypass, and passkey gate (`pi`)
- **Files:** `web/src/gossip.rs`, `web/src/gossip/text_recovery.rs`, `web/src/passkey.rs`
- **Changes:**
  - In `web/src/gossip.rs`:
    - Add `const DELEGATION_STORE_PREFIX: &str = "riftpipe:claim_delegation:";` with `load_delegation(binding: &BoardBinding, me: &[u8; 32]) -> Option<ClaimDelegation>`, `persist_delegation(topic: &[u8; 32], d: &ClaimDelegation)`, `clear_delegation(topic: &[u8; 32])`.
    - Load cached delegation in `Auth::load_authoritative` (verified against `(binding.topic, creator, my_id)`); clear cached delegation (and `self.delegation = None`) whenever `self.trust.founder().is_some()` inside `install_trust` / `add_trust`.
    - In `update_trust_locked`:
      - Capture `delegation = a.delegation.clone()` alongside `(seed, device, claimed, pending)` from `au.borrow()`.
      - Copy `draft.delegation = delegation;` right after `let mut draft = ordered_auth(binding, seed, entries)?;` so `draft` retains the verified delegation!
      - When signing `BoundGenesis` for `TrustAction::Claim` or `TrustAction::ClaimPasskey`, pass `None` if `draft.binding.creator == Some(device)` else `draft.delegation.clone()`.
    - In `#[cfg(test)] Auth::lock_as_author`: pass `if self.binding.creator == Some(self.my_id()) { None } else { self.delegation.clone() }` to `self.identity.bound_genesis(&self.topic(), ...)` so test and production claim paths stay in parity.
    - In the gossip recv `match gm` loop (line 2401, **explicitly before `other =>`** so it never triggers `TrustAction::Refresh` lock contention):
      ```rust
      MeshMsg::ClaimDelegation(d) => {
          let mut a = ask_au.borrow_mut();
          if let Some(creator) = a.binding.creator {
              if !a.locked() && d.delegate == a.my_id() && a.delegation.is_none()
                  && d.verify(&a.topic(), &creator)
              {
                  persist_delegation(&a.topic(), &d);
                  a.delegation = Some(d);
                  dispatch_auth_change();
              }
          }
      }
      ```
      (Pre-filters `creator.is_some()`, `!locked()`, `d.delegate == my_id`, `delegation.is_none()` **before** Ed25519 verify.)
    - Export `#[wasm_bindgen(js_name = acceptClaimDelegation)] pub fn accept_claim_delegation(token: String) -> Result<bool, JsValue>`: decodes `ClaimDelegation::decode_token(&token)` (`d1.…`), verifies against active session's `(topic, creator, my_id)`, caches in `localStorage`, installs on `Auth`, dispatches auth-change event, returns `Ok(true)` (or `Ok(false)` if already claimed/wrong delegate/bad sig/legacy board).
    - Add `const CLAIM_CREATOR_ONLY_ERROR: &str = "Only the board's creator (or a delegated device) can claim this board.";`.
    - Update `active_claim_ready() -> Result<bool, JsValue>` and `lane_trust`:
      - In `active_claim_ready()`:
        - Inspect active session's `Auth` and `MeshText`:
        - If no active session: `Ok(false)`.
        - If `a.locked()`: return `Ok(a.is_admin())` (so a non-creator Admin on an already-claimed board can still register a passkey; non-Admin returns `Ok(false)` without prompting!).
        - If `!a.locked()`:
          - If `a.binding.creator.is_some() && !a.can_claim()`: return `Err(JsValue::from_str(CLAIM_CREATOR_ONLY_ERROR))`.
          - If `bs.text.claim_waits_for_catch_up()`: return `Err(JsValue::from_str(CLAIM_SYNCING_ERROR))`.
          - Else `Ok(true)`.
      - In `lane_trust`: for `TrustAction::Claim | TrustAction::ClaimPasskey(_)`, **guard with `if !a.locked()`** before checking `a.binding.creator.is_some() && !a.can_claim()` (matching `active_claim_ready()` so an already-claimed board's non-creator Admin is NOT rejected on `TrustAction::ClaimPasskey`!), then check `text.claim_waits_for_catch_up()`.
  - In `web/src/gossip/text_recovery.rs`:
    - Update `claim_waits_for_catch_up(&self) -> bool` (line 656):
      ```rust
      let a = self.au.borrow();
      if a.locked() { return false; }
      if a.binding.creator.is_some() && a.can_claim() { return false; } // creator or verified delegate bypasses catch-up wait
      self.joined && !self.caught_up()
      ```
  - In `web/src/passkey.rs`:
    - In `claim_with_passkey()` (line 131): replace `crate::gossip::active_claim_ready()?;` with `if !crate::gossip::active_claim_ready()? { return Ok(false); }`.
- **Check:** `deploy/hal-check.sh -- 'web/test-headless.sh -- gossip::tests::'` (all existing gossip wasm tests pass).
- **Commit:** `web(auth): handle ClaimDelegation, offline token accept, catch-up bypass, and passkey gate`

### Step 10 — Required browser WASM tests (`agy`)
- **Files:** `web/src/gossip.rs`, `web/src/file.rs`, `web/src/tree_sync.rs`
- **Changes:**
  - In `web/src/file.rs::tests::read_another_board_and_link_topic`: also assert `link_topic` decodes a `t2.` `CreatorBound` ticket (bare and full URL) to `board.topic()`, differs from a `Legacy` ticket of the same nonce, and `iroh_link::parse_ticket` rejects trailing bytes in `TicketV2.host` (after `EndpointAddr`).
  - In `web/src/tree_sync.rs::tests`: add `iroh_connect_rejects_malformed_ticket_and_guards_is_host` asserting (a) `iroh_connect("t2.not-valid", ...)` returns `Err` (never silently hosts), and (b) `ticket_is_host` returns `false` (and `riftpipe:board_secret` is not overwritten) when `addr.id == my_id` but `creator != my_device_id`.
  - In `web/src/gossip.rs::tests`:
    1. `creator_bound_stray_claim_rejected_on_third_device`: creator A (`BoardBinding::creator_bound(topic, A)`), non-creator B (attempts `BoundGenesis` and legacy `Genesis`), third device C hearing B first then A → C rejects B's claims, accepts A's `BoundGenesis`, persists A across `Auth::load_authoritative` reload.
    2. `creator_bound_delegated_claim_accepted_and_prefilter_rejects_invalid`:
       - Pre-filter negatives first: wrong-delegate, bad-signature, already-locked, and second-delegation `ClaimDelegation` frames are ignored without mutating `a.delegation` or `localStorage`.
       - Positive path: CLI creator key delegates to browser B → `ClaimDelegation` (both live gossip message and `acceptClaimDelegation("d1.…")`) caches in `localStorage`, sets `canClaim = true`, bypasses `claim_waits_for_catch_up()`, B claims via `update_trust_locked(TrustAction::Claim)` (proving `draft.delegation` threading) emitting `BoundGenesis { delegation: Some(d) }`, third device C accepts B as founder, cache clears after claim.
    3. `creator_bound_passkey_claim_roles`: tests `active_claim_ready()` and `lane_trust(TrustAction::ClaimPasskey(_))` for (a) non-creator joiner on unclaimed board → `Err(CLAIM_CREATOR_ONLY_ERROR)` before WebAuthn prompt, (b) creator → `BoundGenesis` + `Passkey`, (c) delegated browser → `BoundGenesis { delegation: Some }` + `Passkey`, (d) non-creator Admin on already-claimed board → `active_claim_ready() == Ok(true)` and `lane_trust` succeeds (does NOT reject!), (e) non-Admin Member on already-claimed board → `Ok(false)`.
    4. `legacy_v1_board_unchanged_and_no_legacy_migration_for_v2`: verifies existing `a_stray_claim_heard_first_splits_a_third_device` passes on `BoardBinding::legacy`, legacy joiner keeps `claim_waits_for_catch_up()`, and `load_trust_entries` does NOT migrate `LEGACY_TRUST_STORE_KEY` when `binding.creator.is_some()`.
- **Check:** `deploy/hal-check.sh -- 'web/test-headless.sh'` (full headless Chrome suite passes).
- **Commit:** `web(tests): add creator-bound stray rejection, delegation, passkey, and legacy parity tests`

---

## Cross-Version Interop & Documentation

### Step 11 — v7↔v8 interop test and `v0.1.16`↔v8 binary probe (`agy`)
- **Files:** `tests/mesh.rs`
- **Changes:**
  - Add hermetic test `tests/mesh.rs::v7_peer_interops_on_legacy_board_and_skips_v8_frames`:
    - Creates a legacy v1 board (`BoardSecret::Legacy`), starts a v8 host and a simulated v7 peer announcing `MeshMsg::Version { proto: 7 }` on the same legacy topic.
    - Verifies: (a) files sync cleanly both ways, (b) v8 `VersionMonitor` flags `theirs=7 ours=8`, (c) legacy `Genesis` claim from the v7 peer applies on v8 and both converge, (d) any v8-only frames (`BoundGenesis`, `ClaimDelegation`) fail decoding cleanly under the v7 wire enum (`LegacyV7MeshMsg`) without breaking the session.
  - Also run a one-shot pre-release interop probe on hal pairing the released `v0.1.16` (latest v7) Linux binary with the new v8 binary under `deploy/ci/hermetic-net.sh`:
    1. `v0.1.16` hosts a legacy board (`.riftpipe-host`, v1 hex ticket) → v8 joins it, writes a file, `v0.1.16` receives it (and logs `protocol-mismatch theirs=8 ours=7`), and v8 receives `v0.1.16`'s file.
    2. v8 hosts a new creator-bound board (`.riftpipe-host.v2`, `t2.` ticket) → `v0.1.16 connect <t2-ticket> <dir>` fails to decode `t2.` (falling through to its signaling path, which fails under hermetic-net), never joins the v8 gossip swarm, and cannot fork the board. (The v8 binary's no-signaling-fallthrough guarantee is tested in Step 7's `malformed_t2_and_inv1_reject_without_signaling`.)
- **Check:** `deploy/hal-check.sh -- 'deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test mesh -E "test(v7_peer_interops_on_legacy_board_and_skips_v8_frames)"'` (test passes; then run the `v0.1.16` binary interop probe on hal before Step 13).
- **Commit:** `tests(mesh): add v7/v8 legacy-board interop test`

### Step 12 — Update `SECURITY.md` and architecture docs (`agy`) — *parallel with Steps 1–11*
- **Files:** `SECURITY.md`, `docs/architecture.md`, `likec4/security.likec4`
- **Changes:**
  - In `SECURITY.md`:
    - **TL;DR:** add bullet for creator-bound claims (`PROTOCOL_VERSION` 8, `t2.` tickets, `v2` KDFs, `BoundGenesis`, `ClaimDelegation`).
    - **What a share link grants / Rendezvous id / Every frame is sealed:** document `t2.<base64url>` (`TicketV2` with `BoardSecret::CreatorBound { nonce, creator }` and reserved TLV tag `1` for `ServerHint`) and separate `v2` BLAKE3 contexts across topic, mesh AEAD, rendezvous key/AEAD, wake, and head (preventing v1 downgrade).
    - **New section `## Creator-bound claims (protocol v8)`:** document `BoundGenesis` (board-topic bound against cross-board replay), targeted `ClaimDelegation` (`delegate-claim` / `d1.` offline token / `claim --force`, clockless `TrustLog`), `.riftpipe-host.v2` (`HostFile`), unclaimed boards remaining `LinkEditor` until claimed, and the lost-creator recovery path (copy files to a new board).
    - **Known limits (lines 666–690):** explicitly scope the competing-genesis / stray-claim bullets (`a_stray_claim_heard_first_splits_a_third_device`) to **legacy v1 boards** (`BoardSecret::Legacy`), and add creator-bound limits (unclaimed `LinkEditor` window, leaked creator `.device`, `--force` double-delegation, `.riftpipe-host.v2` backup rollback, lost creator before claim).
    - **Local state (lines 728–795):** add `.riftpipe-host.v2` (`HostFile`) alongside `.riftpipe-host` and note fail-closed `read_host`.
  - In `docs/architecture.md`: update prose at lines 250–256 (`.riftpipe-host.v2` + open v2 host `auth.state`) and lines 410–416 (`t2.` creator-bound tickets + `BoundGenesis`). No mermaid blocks changed.
  - In `likec4/security.likec4`: add `PROTOCOL_VERSION` 8 note (`t2.` + `BoundGenesis`) to the shipped security elements.
- **Check:** `deploy/hal-check.sh -- 'grep -q "BoundGenesis" SECURITY.md && grep -q "ClaimDelegation" SECURITY.md && grep -q "riftpipe-host.v2" SECURITY.md && grep -q "PROTOCOL_VERSION.*8" SECURITY.md && git diff --check'` (exits 0).
- **Commit:** `docs(security): document creator-bound claims, t2 tickets, v2 KDFs, and legacy limits`

---

## Task 5a — Release `v0.1.17` (riftpipe repo)

### Step 13 — Full gate, security review, version bump, and release `v0.1.17` (`pi`)
- **Files:** `Cargo.toml`, `core/Cargo.toml`, `web/Cargo.toml`, `Cargo.lock`, `web/Cargo.lock`, `CHANGELOG.md`, `PROJECT.md`, `docs/planned/roadmap.md`, `docs/creator-bound-claims.md`
- **Changes:**
  - Run `deploy/ci/periodic-status.sh` and confirm no unticketed periodic failures (`agent.md`).
  - Bump crate versions `0.1.16` → `0.1.17` in `Cargo.toml`, `core/Cargo.toml`, `web/Cargo.toml`; refresh `Cargo.lock` and `web/Cargo.lock`.
  - Add `## [0.1.17]` entry to `CHANGELOG.md` documenting `PROTOCOL_VERSION` 7 → 8, `t2.` tickets, `v2` KDFs, `BoundGenesis`, `ClaimDelegation`, `.riftpipe-host.v2`, `delegate-claim`, `claim --force`, and `acceptClaimDelegation` / `authState().canClaim`.
  - Update `PROJECT.md`, `docs/planned/roadmap.md`, and mark `docs/creator-bound-claims.md` status as **Shipped (v0.1.17)**.
  - Run full gate and headless web suite on hal.
  - Obtain independent protocol/crypto/security review before merge (`agent.md`).
  - Push feature branch, open PR, squash-merge once CI + review are green, tag `v0.1.17`, push tag.
  - Wait until Linux release archives are published: `gh release view v0.1.17 --json isDraft --jq .isDraft` returns `false` (no need to wait for macOS archives before bumping riftboard's pin).
  - Clean up merged hal slot volumes: `deploy/hal-volumes.sh cleanup-merged --all`.
- **Check:** `deploy/hal-check.sh -- deploy/ci/gate.sh && deploy/hal-check.sh -- 'web/test-headless.sh'` (both pass; after tagging, `gh release view v0.1.17 --json isDraft --jq .isDraft` prints `false`).
- **Commit:** `release: v0.1.17 (creator-bound claims, protocol v8)`

---

## Task 5b — Riftboard Pin Bump, Delegate & Claim UI (separate repo: `riftboard`)

> All steps below run in the **`riftboard`** repository (`/Users/earv1/Documents/git/personal/riftboard`), on a new feature branch, after riftpipe `v0.1.17` is published (`isDraft == false`).

### Step R1 — Bump riftpipe pin to `v0.1.17` (`agy`)
- **Files (in `riftboard`):** `wasm/Cargo.toml`, `wasm/Cargo.lock`, `vendor/riftpipe/README.md` (and `vendor/riftpipe/rows.ts` if changed in `v0.1.17`)
- **Changes:**
  - In `wasm/Cargo.toml` line 12: change `tag = "v0.1.16"` → `tag = "v0.1.17"`.
  - Re-copy `vendor/riftpipe/rows.ts` from riftpipe `v0.1.17` (`npm/src/rows.ts`) and update `vendor/riftpipe/README.md` tag reference to `v0.1.17`.
  - Update `wasm/Cargo.lock` via `cargo metadata --format-version 1 --manifest-path wasm/Cargo.toml >/dev/null`.
- **Check (in `riftboard`):** `deploy/hal-check.sh -- 'cargo metadata --format-version 1 --manifest-path wasm/Cargo.toml >/dev/null && test "$(deploy/riftpipe.sh version)" = "v0.1.17"'` (exits 0).
- **Commit:** `deps: bump riftpipe pin to v0.1.17 (protocol v8, creator-bound claims)`

### Step R2 — Surface `canClaim`, `creator`, `delegated`, and `acceptClaimDelegation` in `src/api.ts` (`agy`)
- **Files (in `riftboard`):** `src/api.ts`
- **Changes:**
  - Import `acceptClaimDelegation` from `../wasm/pkg/kanban_wasm.js` (automatically re-exported by `wasm/src/lib.rs`'s `pub use riftpipe_web::*;`).
  - Extend `AuthState` type (lines 118–134) with `canClaim: boolean; creator: string; delegated: boolean;`.
  - Add `acceptClaimDelegation: (token: string): Promise<boolean> => Promise.resolve(acceptClaimDelegation(token))` on `auth` (line 138) and `window.riftpipe.acceptClaimDelegation` (line 200), and document it in the comment block.
- **Check (in `riftboard`):** `deploy/hal-check.sh -- '( cd wasm && wasm-pack build --no-opt --target web --out-dir pkg ) && deno check src/api.ts'` (exits 0).
- **Commit:** `auth(api): expose canClaim, creator, delegated, and acceptClaimDelegation`

### Step R3 — Claim & delegation UI in `src/App.tsx` (`pi`)
- **Files (in `riftboard`):** `src/App.tsx`, `src/App.css`, `docs/planned.md`
- **Changes:**
  - Update the default `authState` signal in `src/App.tsx` (lines 347–350) with `canClaim: false, creator: "", delegated: false`.
  - Update `offerClaim()` (line 932):
    ```ts
    const offerClaim = () =>
      liveReady() &&
      authState().device !== "" &&
      !authState().locked &&
      authState().canClaim &&
      (!authWait() || authState().creator !== "");
    ```
    - Legacy v1 boards (`creator === ""`): keeps `!authWait()` unchanged.
    - Creator-bound boards (`creator !== ""`): hides Claim (`.lock-btn`, `.passkey-claim-btn`, `.share-claim-btn`) for non-creators, and allows the creator or verified delegate to claim immediately even without waiting for `AuthComplete` (enabling offline CLI→browser handoff).
  - Add `const awaitingDelegation = () => liveReady() && authState().device !== "" && !authState().locked && !authState().canClaim && authState().creator !== "";`.
  - In the auth bar (around line 2205) and Share dialog (around line 2079):
    - When `authState().delegated && offerClaim()`: show badge/hint `"Delegated to this device — claim to become the owner"` next to `.lock-btn` / `.passkey-claim-btn`.
    - When `awaitingDelegation()`:
      - Show subtle status `"Unclaimed · created on another device"` (no Claim button).
      - Add a compact **"Claim from creator…"** disclosure/controls (in Share dialog and/or auth bar) showing:
        1. This browser's device id with a **Copy device ID** button (and copyable CLI command hint: `riftpipe delegate-claim <board> <device-id>`).
        2. A **"Paste delegation token (`d1.…`)"** input + **Apply** button calling `auth.acceptClaimDelegation(token.trim())`; on `true`, clear input and call `refreshAuth()` (immediately revealing Claim / Claim with passkey); on `false`/error, show inline error `"Invalid delegation token for this board and device"`.
  - Keep `linkTopic(...)` calls unchanged (already routed through wasm `linkTopic`, which now supports `t2.`).
  - Update `docs/planned.md` with creator-bound claim/delegation UI status.
- **Check (in `riftboard`):** `deploy/hal-check.sh -- '( cd wasm && wasm-pack build --no-opt --target web --out-dir pkg ) && deno task build && deno test -q src/ && deno check src/index.tsx cli/riftboard.ts'` (builds and passes).
- **Commit:** `ui(auth): gate Claim on authState().canClaim and add CLI delegation handoff UI`

### Step R4 — Update e2e tests, run riftboard gate, deploy, and live check (`pi`)
- **Files (in `riftboard`):** `e2e/claim-any-member.mjs`, `e2e/delegate-claim.mjs` (new), `e2e/run-suite.sh` (register smoke/periodic entry)
- **Changes:**
  - Update `e2e/claim-any-member.mjs`:
    - A's freshly created `t2.` board is now creator-bound: assert non-creator M and F have `authState().canClaim === false`, are never offered `.lock-btn`, `.passkey-claim-btn`, or `.share-claim-btn`, and both `lockBoard()` and `claimWithPasskey()` reject with the creator-only error.
    - Add a sub-scenario (or companion legacy test) opening a pre-v2 hex ticket hosted by a legacy `.riftpipe-host` fixture so the v0.1.7 catch-up-from-any-member guard on legacy boards remains covered.
  - Add `e2e/delegate-claim.mjs`:
    - Starts an open v2 CLI host (`riftpipe connect --accept <dir>` / `boards host`).
    - Browser B joins the `t2.` link: verifies `canClaim === false`, no Claim button shown, device ID copyable.
    - CLI runs `riftpipe delegate-claim <dir> <B-device-id>`: verifies B receives `MeshMsg::ClaimDelegation` live (and tests offline `d1.` token paste in a second profile/reload), `canClaim` flips to `true`, Claim button appears, B clicks Claim, B becomes founder, and the CLI host persists B as founder across restart.
  - Run full riftboard gate on hal, open PR, squash-merge, deploy, and run a live check on a freshly created `t2.` board + CLI `delegate-claim`.
- **Check (in `riftboard`):** `deploy/hal-check.sh -- deploy/ci/gate.sh` (all three lanes — `web`, `bin`, `smoke` — pass).
- **Commit:** `e2e(auth): verify creator-bound claim gating and CLI-to-browser delegation`

---

## Out of Scope
- Board-server `ServerHint` encoding/decoding and wake/head HTTP client (`tk_cee35d6d`, `tk_1d3998da` — only TLV tag `1` and `BoardSecret::wake_key()` / `head_key()` are prepared here).
- `TrustEntry::Server` (lands later in the board-server work at index `7` / `PROTOCOL_VERSION = 9`).
- Automatic migration of existing legacy v1 boards to creator-bound (existing boards stay v1 unchanged; recreate to upgrade).
- Recovery fallback when a creator device is lost before any claim (owner accepted the lost-creator trade-off).
- Blocking insider writes/deletes while a new board is still unclaimed (`LinkEditor`).

## Risks / Open Questions
1. **Protocol sequencing (`v8` vs `v9`):** `tk_4ccb7365` ships alone as `v0.1.17` / `PROTOCOL_VERSION = 8` (`BoundGenesis` = index `6`, `ClaimDelegation` = index `11`); the subsequent board-server work will take `TrustEntry::Server` at index `7` / `PROTOCOL_VERSION = 9`.
2. **Existing `riftboard` e2e `e2e/claim-any-member.mjs`:** Today it assumes a non-creator joiner (M/F) can claim a freshly created browser board. Step R4 updates it so the pin bump gate does not fail on that intentional behavior change.
3. **macOS release timing vs riftboard pin:** `release-linux` publishes `v0.1.17` non-draft before macOS finishes (`agent.md`); Step R1 only needs `isDraft == false`, while macOS users receive the archive once `release-macos` completes.
4. **Offline `d1.` token UX vs live gossip:** Live `MeshMsg::ClaimDelegation` handles online CLI→browser handoff automatically (zero paste); the `d1.` paste input in Step R3 is a small fallback for offline/air-gapped handoff and uses the exact same `ClaimDelegation` struct and signature.
5. **Fail-closed `read_host` on corrupt legacy `.riftpipe-host`:** Existing test `drop_auth_mark_removes_only_the_mark` already expects `Err` on an unparseable host file, while `host_resumes` previously treated an unparseable file as `false` (mint over). Step 6 changes `read_host` to fail closed (`Err`) per design doc §1, so any test relying on minting over garbage `.riftpipe-host` must be updated to expect refusal.

## Review Fixes Applied
1. **Release version & v8 scope:** Updated all release/pin targets from `v0.1.16` to `v0.1.17` (after `tk_fac7070c` `v0.1.16`), paired Step 11's interop probe with `v0.1.16` (latest v7), and stated cleanly that `tk_4ccb7365` takes `PROTOCOL_VERSION = 8` alone (board-server takes v9 later).
2. **`update_trust_locked` `BoardBinding` & delegation threading:** Threaded `BoardBinding` through `update_trust_locked`/`trust_action` (Step 8), copied `au.borrow().delegation` onto `draft` in `update_trust_locked` (Step 9), and matched `#[cfg(test)] Auth::lock_as_author` to pass `self.delegation` for delegates.
3. **`lane_trust` `!a.locked()` guard:** Added `!a.locked()` before the creator-only check in `lane_trust` (Step 9) so already-claimed non-creator Admins can still register passkeys.
4. **Step 9 owner:** Reassigned Step 9 from `agy` to `pi` (both heading and Parallelism Map).
5. **Step 11 interop probe accuracy:** Corrected probe #2 to state that `v0.1.16` fails to decode `t2.` (falling through to signaling, which fails under hermetic-net) and never joins/forks the v8 swarm, while v8's no-signaling-fallthrough check stays in Step 7.
6. **4 missing security tests:** Added fail-closed `read_host`/`load_or_create_host` tests and `EndpointAddr` trailing-byte test (Step 6), `parse_ticket` trailing-byte + `iroh_connect` malformed-ticket & `is_host` guard tests (Step 10), and `ClaimDelegation` pre-filter negative tests (Step 10).
7. **`TreePeer::claim_self` `auth_mark`:** Added `self.track_auth_mark()` before `save_auth(dir)` in `TreePeer::claim_self` and offline `claim` (Step 7).
8. **DAG & e2e tightening:** Clarified Web Step 8 depends only on Steps 1–4 (not native Step 5) in the Parallelism Map, and added `.passkey-claim-btn` / `claimWithPasskey()` rejection assertions to Step R4.
