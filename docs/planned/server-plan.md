# On-Demand Board Server — Step-by-Step Implementation Plan (Cards 2–9)

**Source design:** [`docs/server.md`](../server.md) (Card 1/9, `riftpipe/tk_cee35d6d`).
**Target branch / PR:** `pi/server-design` (PR #131).

## Execution Order & Parallelism

```
Card 2 (tk_1d3998da)
  ├──► Card 3 (tk_4336872e) ──► Card 4 (tk_cee281b1) ──┬──► Card 6 (tk_6719228c) ──────────┐
  │                                                    └──┐                                ▼
  └──► Card 5 (tk_51bd6169) ──────────────────────────────┴──► Card 7 (tk_c5b00a31) ──► Card 8 (tk_9f276394) ──► Card 9 (tk_f31b6da7)
```

- **Global rule:** one `riftpipe` implementation worker at a time on overlapping crates; Card 5 (`deploy/server.Dockerfile` + `.github/workflows/release.yml`) touches nothing in Rust and can run in parallel with Card 3 once Card 2 lands.
- **Worker tags:**
  - `agy`: ≤ 3 files, mechanical, zero design judgement required.
  - `pi`: > 3 files or requires crypto, protocol, auth, SSRF, or live-cluster judgement.
- **Open-question tags (using agreed defaults from `docs/server.md`):**
  - `[Q5]` — `#inv1.` stays admin-mediated (unchanged); immediate wake + head check applies only to `t2.` share links carrying `ServerHint` (`EXT_SERVER_HINT = 1`).
  - `[Q6]` — Public-read `heads/` prefix served directly from MinIO/S3 bypassing KEDA (separate public-read Ingress path).
  - `[Q7]` — KEDA + KEDA HTTP Add-on (`http.keda.sh/v1alpha1`, `min: 0, max: 1`, `scaledownPeriod: 60`, `terminationGracePeriodSeconds: 90`) deployed via Flux GitOps on the `<tailnet>` cluster.
- **Check convention:** all checks run on `hal` via `BUILDQ_TIER=low deploy/hal-check.sh -- '<cmd>'` (never compile on the laptop). Gemini review before merge for Cards 2, 3, 4, 6, and 9 (`SECURITY.md` / protocol / auth / crypto).

---

## Card 2 (`tk_1d3998da`) — Core additions (`riftpipe-core`)

*Repo:* `riftpipe`. *Dependencies:* none.
*Internal parallelism:* after `2.1` lands, `2.2`, `2.3`, and `2.4` touch disjoint files and can run in parallel; `2.5` runs last.

### Step 2.1 — `TrustEntry::Server`, `ServerSpec`, SSRF URL validator & `TrustLog::server()`
- **Worker:** `pi`
- **Files:** `core/src/identity.rs` (around `TrustEntry` line 213, signing helpers lines 269–289, `MAX_PENDING_ACCESS` / `TrustLog` apply & drain).
- **Change:**
  1. Add `pub const MAX_SERVER_URL_LEN: usize = 256;` and `pub const MAX_PENDING_SERVER: usize = 64;`.
  2. Add `pub fn validate_server_url(raw: &str, allow_dev: bool) -> bool`:
     - Must be ASCII, non-empty, `raw.len() <= MAX_SERVER_URL_LEN`, contain no `@`, `?`, or `#`, and no trailing whitespace.
     - Scheme must be `https://` (or `http://` **only** when `allow_dev == true` and host is loopback `127.0.0.1`, `[::1]`, or `localhost`).
     - Parse host (strip optional `:port` and IPv6 `[...]` brackets) and reject private, loopback, link-local, and unspecified hosts/IP literals even under `https://` unless `allow_dev == true`: `localhost`, `*.localhost`, `127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `169.254.0.0/16`, `0.0.0.0/8`, `::1`, `::`, `fc00::/7`, `fe80::/10`, and IPv4-mapped IPv6 (`::ffff:0:0/96`) whose mapped v4 address falls in those ranges.
  3. Define `pub struct ServerSpec { pub wake_url: String, pub head_base_url: Option<String>, pub endpoint_id: [u8; 32], pub device_id: DeviceId }` (`Serialize, Deserialize, Clone, Debug, PartialEq, Eq`) with `pub fn validate_urls(&self, allow_dev: bool) -> bool`.
  4. Append `TrustEntry::Server { server: Option<ServerSpec>, clock: u64, by: DeviceId, nonce: [u8; 16], sig: Vec<u8> }` as variant index `7` (immediately after `BoundGenesis` at index `6`).
  5. Add signing helper `fn server_msg(board: &[u8; 32], server: &Option<ServerSpec>, clock: u64, by: &DeviceId, nonce: &[u8; 16]) -> Vec<u8>` encoding `postcard::to_allocvec(&("riftpipe-server-v1", board, server, clock, by, nonce))` and `DeviceKey::set_server(&self, board: &[u8; 32], server: Option<ServerSpec>, clock: u64, nonce: [u8; 16]) -> TrustEntry`.
  6. Update `TrustLog`:
     - Add `pending_server: Vec<TrustEntry>` (capped at `MAX_PENDING_SERVER = 64`) and `server_entries: Vec<(u64, DeviceId, [u8; 16], Option<ServerSpec>)>` (or track applied `TrustEntry::Server` entries).
     - In `TrustLog::apply`: reject `clock == u64::MAX`, reject if `server.as_ref().is_some_and(|s| !s.validate_urls(false))` (provide `TrustLog::set_allow_dev_urls(&mut self, allow: bool)` for hermetic tests), require `self.board` topic for signature verification, defer to `pending_server` when signer is not yet Admin (mirroring `TrustEntry::Access`), and drain `pending_server` in `drain_pending`.
     - Add `pub fn next_server_clock(&self) -> u64` (highest applied server clock + 1, saturated safely below `u64::MAX`) and `pub fn server(&self) -> Option<&ServerSpec>`: pick highest `(clock, by, nonce)` among entries whose `by` is **currently** `Role::Admin`; return `None` if winning entry is `None` or if `!self.is_authorized(&spec.device_id)` (revoked server).
     - Expose `pub fn applied_entry_ids(&self) -> Vec<[u8; 32]>` returning sorted `entry_id(e)` of all applied entries (excluding pending buffers) for `core::head`.
  7. Add unit tests in `core/src/identity.rs`: LWW by `(clock, by, nonce)`, non-Admin rejection, cross-board replay rejection, revoked `spec.device_id` yields `None`, `server: None` clears previous server, `MAX_PENDING_SERVER` cap, and SSRF URL rejection for private/loopback/link-local/unspecified/IPv4-mapped `https://` targets.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run -p riftpipe-core identity::'` — all `identity::` tests pass, including new `server_*` and SSRF URL tests.
- **Commit:** `core(identity): add TrustEntry::Server, ServerSpec and SSRF URL validation`

### Step 2.2 — `MeshMsg::InboxOverflow` (index 12), `PROTOCOL_VERSION` 8 → 9 & wire-compat pins
- **Worker:** `agy`
- **Parallelizable with:** `2.3`, `2.4` (after `2.1`).
- **Files:** `core/src/sync.rs` (`PROTOCOL_VERSION` line 162, `MeshMsg` lines 335–393, `wire_compat` lines 3228–3295, `PROTOCOL_VERSION` assertion line 4743), `tests/mesh.rs` (lines 2907–2910).
- **Change:**
  1. Bump `pub const PROTOCOL_VERSION: u32 = 9;` in `core/src/sync.rs`.
  2. Append `MeshMsg::InboxOverflow { by: crate::identity::DeviceId, sig: Vec<u8> }` at variant index `12` (immediately after `ClaimDelegation` at index `11`).
  3. Add helpers `pub fn sign_inbox_overflow(key: &crate::identity::DeviceKey, board: &[u8; 32]) -> MeshMsg` and `pub fn verify_inbox_overflow(board: &[u8; 32], by: &crate::identity::DeviceId, sig: &[u8], trust: &crate::identity::TrustLog) -> bool` using `postcard::to_allocvec(&("riftpipe-inbox-overflow-v1", board, by))` and requiring `trust.is_authorized(by)`.
  4. In `core/src/sync.rs` `mod wire_compat`:
     - Add `mesh_msg_variant_indexes_are_pinned()` pinning `MeshMsg` indexes `0..=12` (including `ClaimDelegation` = 11 and `InboxOverflow` = 12).
     - Add `trust_entry_variant_indexes_are_pinned()` pinning `TrustEntry` indexes `0..=7` (including `BoundGenesis` = 6 and `Server` = 7).
     - Add `v8_decoder_rejects_v9_variants_cleanly()` asserting a v8-shaped enum without `TrustEntry::Server` or `MeshMsg::InboxOverflow` returns `Err` on both (so v8 peers skip them cleanly).
     - Update line 4743 assertion to `assert_eq!(PROTOCOL_VERSION, 9);`.
  5. Update `tests/mesh.rs` lines 2907–2910 to expect `PROTOCOL_VERSION == 9` (and mismatch test `(8, 9)`).
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run -p riftpipe-core sync::wire_compat'` — pinned index and v8-skip tests pass.
- **Commit:** `core(sync): append MeshMsg::InboxOverflow, bump PROTOCOL_VERSION to 9 and pin wire compat`

### Step 2.3 — `ServerHint` on `TicketV2` extension tag `EXT_SERVER_HINT = 1` `[Q5]`
- **Worker:** `agy`
- **Tags:** `[Q5]`
- **Parallelizable with:** `2.2`, `2.4` (after `2.1`).
- **Files:** `core/src/ticket.rs` (around `EXT_SERVER_HINT` and `TicketV2` lines 1–130).
- **Change:**
  1. Define `pub struct ServerHint { pub wake_url: String, pub head_base_url: Option<String>, pub endpoint_id: [u8; 32] }` (`Serialize, Deserialize, Clone, Debug, PartialEq, Eq`).
  2. Add `impl ServerHint`:
     - `pub fn encode_ext(&self, allow_dev: bool) -> Result<(u8, Vec<u8>), TicketError>` (validates URLs via `crate::identity::validate_server_url`, returns `(EXT_SERVER_HINT, postcard::to_allocvec(self))`; add `TicketError::InvalidExt(u8)`).
     - `pub fn decode_ext(bytes: &[u8], allow_dev: bool) -> Option<Self>` (uses `postcard::take_from_bytes`, rejects trailing bytes and invalid URLs).
  3. Add `TicketV2::server_hint(&self, allow_dev: bool) -> Option<ServerHint>` looking up `EXT_SERVER_HINT` in `self.exts`.
  4. Add unit tests in `core/src/ticket.rs`: round-trip on both `BoardSecret::CreatorBound` and `BoardSecret::Legacy` (confirming Legacy + `ServerHint` emits `t2.` while extension-free Legacy stays bare hex), trailing bytes rejected, private/loopback URL rejected unless `allow_dev`, unknown extension tags still ignored.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run -p riftpipe-core ticket::'` — all ticket & `ServerHint` tests pass.
- **Commit:** `core(ticket): add ServerHint codec on EXT_SERVER_HINT tag 1`

### Step 2.4 — `core::wake` signing, MAC verification & replay cache
- **Worker:** `agy`
- **Parallelizable with:** `2.2`, `2.3` (after `2.1`).
- **Files:** `core/src/wake.rs` (new), `core/src/lib.rs` (export `pub mod wake;`).
- **Change:**
  1. Create `core/src/wake.rs`:
     - `pub const WAKE_MAX_SKEW_SECS: u64 = 60;`
     - `pub const WAKE_REPLAY_TTL_SECS: u64 = 120;`
     - `pub const WAKE_REPLAY_CAP: usize = 4096;`
     - `#[repr(u8)] pub enum WakeReason { Edit = 0, Catchup = 1, Invite = 2 }` with `as_u8`, `as_str` (`"edit"|"catchup"|"invite"`), `parse`.
     - `pub enum WakeAuth { Device { device_id: DeviceId, sig: Vec<u8> }, Link { mac: [u8; 32] } }`.
     - `pub fn wake_signing_bytes(topic: &[u8; 32], server_endpoint_id: &[u8; 32], ts: u64, nonce: &[u8; 16], peer_addr_bytes: &[u8], reason: WakeReason) -> Vec<u8>`: exact `postcard::to_allocvec(&("riftpipe-wake-v1", topic, server_endpoint_id, ts, nonce, peer_addr_bytes, reason.as_u8()))`.
     - `pub fn sign_wake_device(key: &DeviceKey, topic: &[u8; 32], server_endpoint_id: &[u8; 32], ts: u64, nonce: [u8; 16], peer_addr_bytes: &[u8], reason: WakeReason) -> WakeAuth`.
     - `pub fn verify_wake_device(auth: &WakeAuth, topic: &[u8; 32], server_endpoint_id: &[u8; 32], ts: u64, nonce: &[u8; 16], peer_addr_bytes: &[u8], reason: WakeReason) -> Option<DeviceId>` (calls `core::identity::verify`).
     - `pub fn mac_wake_link(board: &BoardSecret, topic: &[u8; 32], server_endpoint_id: &[u8; 32], ts: u64, nonce: &[u8; 16], peer_addr_bytes: &[u8], reason: WakeReason) -> WakeAuth` using `blake3::keyed_hash(&board.wake_key(), &msg)`.
     - `pub fn verify_wake_link(board: &BoardSecret, auth: &WakeAuth, ...) -> bool` using constant-time `blake3::Hash::eq`.
     - `pub fn within_clock_skew(now_secs: u64, ts: u64) -> bool` (`now_secs.abs_diff(ts) <= WAKE_MAX_SKEW_SECS`).
     - `pub struct WakeReplayCache` (bounded `VecDeque`/`HashMap<([u8; 32], [u8; 16]), u64>` purging entries older than `WAKE_REPLAY_TTL_SECS` and failing closed at `WAKE_REPLAY_CAP = 4096` without evicting unexpired entries) with `pub fn contains(&self, topic: [u8; 32], nonce: [u8; 16], now_secs: u64) -> bool` and `pub fn insert(&mut self, topic: [u8; 32], nonce: [u8; 16], now_secs: u64) -> bool`.
  2. Export `pub mod wake;` in `core/src/lib.rs`.
  3. Add unit tests in `core/src/wake.rs`: device sign/verify, link MAC verify (v1 vs v2 separation), tampered `server_endpoint_id` or `peer_addr_bytes` or `reason` fails, `ts ±61 s` fails, replay cache rejects duplicate within 120 s and enforces 4096 cap.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run -p riftpipe-core wake::'` — all wake auth and replay cache tests pass.
- **Commit:** `core(wake): add wake signing, link MAC verification and replay cache`

### Step 2.5 — `EpochBook::epoch_key`, `Syncer` state snapshot helpers & `core::head` 161-byte two-layer head format
- **Worker:** `pi`
- **Files:** `core/src/epoch.rs` (`EpochBook` lines 260–295), `core/src/sync.rs` (`Syncer` lines 1060–1450), `core/src/head.rs` (new), `core/src/lib.rs` (export `pub mod head;`).
- **Change:**
  1. In `core/src/epoch.rs`:
     - Add `pub fn epoch_key(&self, id: EpochId) -> Option<&EpochKey>` on `EpochBook` returning the held key for `id`.
     - Add `pub fn accepted_announce_ids(&self) -> Vec<[u8; 32]>` returning sorted `*blake3::hash(&a.sig).as_bytes()` for all accepted `EpochAnnounce`s.
  2. In `core/src/sync.rs`:
     - Add `pub fn all_durable(&self) -> Vec<DurablePath>` collecting `self.durable(path)` for every tracked path (`docs`, `wals`, `lww`, `records`, `images`, `tombs`), sorted by path.
     - Add `pub fn materialize_files(&self) -> Vec<(String, Vec<u8>)>` returning non-text file bytes needed by `Syncer::restore` (`lww`, `wals`, `records`, `images`), sorted by path.
     - Add `pub struct HeadStateInput` and `pub fn head_state_input(&self) -> HeadStateInput` producing the 6 deterministic, sorted canonical lists specified in `docs/server.md` §2:
       1. Text docs (`docs`): sorted `(path, origin, sorted version_vector)`.
       2. WALs (`wals`): sorted `(path, sorted [(writer, watermark, prefix_hash)])`.
       3. LWW (`lww`): sorted `(path, version, *blake3::hash(bytes).as_bytes())`.
       4. Records (`records`): sorted `(path, crate::record::digest(fields))`.
       5. Images (`images`): sorted `(path, canonical ImageSv bytes)`.
       6. Tombstones (`tombs`): sorted `(path, sorted deletion_ids, version)`.
  3. Create `core/src/head.rs`:
     - Constants: `pub const HEAD_VERSION: u8 = 1;`, `pub const HEAD_BLOB_LEN: usize = 161;`, `pub const STATE_BOX_LEN: usize = 80;`, `pub const HEAD_OUTER_LEN: usize = 121;`.
     - Key derivation from `hk = board.head_key()`:
       - `pub fn head_id(board: &BoardSecret) -> [u8; 32]` (`blake3::derive_key("riftpipe head object name v1", &hk)`).
       - `pub fn head_id_hex(board: &BoardSecret) -> String` (64 lowercase hex).
       - `head_auth_mac_key` (`"riftpipe head auth digest key v1"`), `head_outer_aead_key` (`"riftpipe head aead v1"`).
       - Non-Restricted: `epoch_id = [0u8; 8]`, `state_mac_key` (`"riftpipe head state digest key v1"`, `&hk`), `state_aead_key` (`"riftpipe head state aead v1"`, `&hk`).
       - Restricted: `state_mac_key` (`"riftpipe head epoch state digest v1"`, `epoch_key`), `state_aead_key` (`"riftpipe head epoch state aead v1"`, `epoch_key`).
     - Digest functions: `pub fn auth_digest(board: &BoardSecret, trust: &TrustLog, epochs: &EpochBook) -> [u8; 32]` and `pub fn state_digest(board: &BoardSecret, mode: AccessMode, epoch_key: Option<&EpochKey>, auth_digest: &[u8; 32], input: &HeadStateInput) -> [u8; 32]`.
     - Wire structs & codecs:
       - `pub struct HeadOuter { pub version: u8, pub auth_digest: [u8; 32], pub epoch_id: EpochId, pub state_box: [u8; STATE_BOX_LEN] }`
       - `pub struct StatePayload { pub state_digest: [u8; 32], pub updated_ms: u64 }`
       - `pub fn seal_head(board: &BoardSecret, mode: AccessMode, epoch: Option<(EpochId, &EpochKey)>, auth_digest: [u8; 32], state_digest: [u8; 32], updated_ms: u64) -> [u8; HEAD_BLOB_LEN]` (handles Restricted with `epoch == None` via random throwaway inner key + `epoch_id = [0u8; 8]`; binds `head_id` in outer AAD and `head_id || epoch_id || auth_digest` in inner AAD).
       - `pub fn open_head_outer(board: &BoardSecret, blob: &[u8]) -> Option<HeadOuter>` (checks `blob.len() == 161` and `version == 1`).
       - `pub fn open_head_state(board: &BoardSecret, mode: AccessMode, outer: &HeadOuter, epochs: &EpochBook) -> Option<StatePayload>` (for Restricted, requires `outer.epoch_id` present in `epochs.epoch_key(...)` and matching `latest_held`; for non-Restricted, requires `outer.epoch_id == [0u8; 8]`).
  4. Export `pub mod head;` in `core/src/lib.rs`.
  5. Add unit tests in `core/src/head.rs`: exact 161-byte size in both Open and Restricted, round-trip open, cross-board/cross-epoch AAD splice rejected, post-revocation Restricted `state_box` unopenable without new `EpochKey` while `HeadOuter` stays readable, deterministic `state_digest` across two converged `Syncer`s.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run -p riftpipe-core'` — entire `riftpipe-core` suite passes.
- **Commit:** `core(head): add 161-byte two-layer epoch-keyed head digest and codec`

---

## Card 3 (`tk_4336872e`) — Storage adapter (S3-compatible + `DATA_DIR`), encryption at rest & public head object

*Repo:* `riftpipe`. *Dependencies:* Card 2 (`tk_1d3998da`).
*Parallelism:* can run in parallel with Card 5 (`tk_51bd6169`).

### Step 3.1 — `Storage` trait, `LocalDirStorage` & `S3Storage` SigV4 client
- **Worker:** `pi`
- **Files:** `Cargo.toml`, `src/lib.rs`, `src/server/mod.rs` (new), `src/server/storage.rs` (new).
- **Change:**
  1. In `Cargo.toml`, add dependencies matching versions already in `Cargo.lock` where possible: `chacha20poly1305 = "0.11"`, `hmac = "0.12"`, `sha2 = "0.11"`, `reqwest = { version = "0.13", default-features = false, features = ["rustls", "json", "stream"] }`, `zstd = "0.13"`.
  2. Export `pub mod server;` in `src/lib.rs` and create `src/server/mod.rs` exporting `pub mod storage;`.
  3. In `src/server/storage.rs`, define:
     - `pub struct StoredObject { pub bytes: Vec<u8>, pub etag: String }`
     - `pub enum StorageError { NotFound, PreconditionFailed, TooLarge, Http(u16, String), Io(String) }`
     - `#[async_trait] pub trait Storage: Send + Sync`:
       - `async fn get(&self, key: &str, max_bytes: usize) -> Result<StoredObject, StorageError>`
       - `async fn put_if_match(&self, key: &str, body: Vec<u8>, etag: &str) -> Result<String, StorageError>`
       - `async fn put_if_absent(&self, key: &str, body: Vec<u8>) -> Result<String, StorageError>`
       - `async fn put_public(&self, key: &str, body: Vec<u8>, content_type: &str, cache_control: &str) -> Result<String, StorageError>`
       - `async fn delete(&self, key: &str) -> Result<(), StorageError>`
  4. Implement `LocalDirStorage` (`DATA_DIR` backend): maps keys safely under root (rejecting `..` and leading `/`), uses an advisory lock file (`.lock`) + atomic temp file + `sync_all` + `rename`, computes ETag as `blake3(bytes)` hex, enforces `max_bytes`, and emulates `If-Match` / `If-None-Match: *` returning `PreconditionFailed`.
  5. Implement `S3Storage` (`S3_ENDPOINT`, `S3_BUCKET`, `S3_REGION`, `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`, `S3_PATH_STYLE`, optional `HEAD_S3_BUCKET`, optional `S3_PREFIX`): pure-Rust AWS SigV4 request signer (`hmac` + `sha2`), streaming response read capped at `max_bytes`, maps HTTP `404` → `NotFound`, `412` → `PreconditionFailed`, routes `heads/*` to `HEAD_S3_BUCKET` when configured, sets `Content-Type` and `Cache-Control` on `put_public`.
  6. Add `pub fn storage_from_env() -> Result<Arc<dyn Storage>, String>` selecting `S3Storage` when `S3_BUCKET` is set else `LocalDirStorage` from `DATA_DIR`.
  7. Add unit tests for `LocalDirStorage` (`put_if_absent` race, `put_if_match` mismatch, `max_bytes` bomb cap, path traversal rejection) and SigV4 canonical signature test vectors.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run --lib server::storage::'` — `LocalDirStorage` and SigV4 tests pass.
- **Commit:** `server(storage): add Storage trait with DATA_DIR and S3 SigV4 backends`

### Step 3.2 — `RPB1` at-rest sealing, `ServerIdentity`, `BoardRegistry`, `BoardMetaV1` & `BoardBundleV1`
- **Worker:** `pi`
- **Files:** `src/server/bundle.rs` (new), `src/server/mod.rs` (export `pub mod bundle;`).
- **Change:**
  1. In `src/server/bundle.rs`, define size & envelope constants:
     - `pub const RPB1_MAGIC: &[u8; 4] = b"RPB1";`
     - `pub const MAX_META_COMPRESSED: usize = 256 * 1024;` (`1 MiB` decoded cap)
     - `pub const MAX_BUNDLE_COMPRESSED: usize = 64 * 1024 * 1024;` (`256 MiB` decoded cap)
     - `pub const REQUEST_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;`
  2. Implement `StorageCrypto`:
     - `pub fn from_env() -> Result<Self, String>` reading mandatory `SERVER_STORAGE_KEY` (32 bytes, hex or base64url; **fail closed** if unset or malformed) and optional `SERVER_STORAGE_KEY_PREV` for zero-downtime key rotation.
     - `fn object_key(root: &[u8; 32], object_name: &str) -> [u8; 32]`: `blake3::keyed_hash(root, &postcard::to_allocvec(&("riftpipe-server-storage-v1", object_name)))`.
     - `pub fn seal<T: Serialize>(&self, object_name: &str, body: &T, max_decoded: usize) -> Result<Vec<u8>, BundleError>`: `postcard` → `zstd` level 3 → `RPB1 || nonce(24) || XChaCha20-Poly1305(key=obj_key, nonce, aad=b"RPB1" || object_name)`.
     - `pub fn open<T: DeserializeOwned>(&self, object_name: &str, framed: &[u8], max_decoded: usize) -> Result<T, BundleError>`: tries primary key, then `SERVER_STORAGE_KEY_PREV`; uses streaming zstd decoder with `Take` cap (`max_decoded + 1`) so zip bombs abort before allocation.
  3. Define serde structs matching `docs/server.md` §3 verbatim:
     - `ServerIdentityV1 { format: u32, device_seed: [u8; 32], endpoint_seed: [u8; 32], enc_seed: [u8; 32] }` (`server/identity.enc`)
     - `EnrolledBoard { board: BoardSecret, host_addr: Vec<u8>, enrolled_ms: u64 }` and `BoardRegistryV1 { format: u32, boards: BTreeMap<[u8; 32], EnrolledBoard> }` (`server/boards.enc`)
     - `BoardMetaV1` (`meta/<topic_hex>.rpm`: `format`, `topic`, `meta_gen`, `min_bundle_gen`, `claimed`, `auth_caught_up`, `seed_device_id`, `last_member_wake_ms`, `last_link_wake_ms`, `trust`)
     - `BoardBundleV1` (`bundles/<topic_hex>.rpb`: `format`, `topic`, `bundle_gen`, `board`, `claimed`, `auth_caught_up`, `inbox_overflow`, `durable_paths`, `files`, `trust`, `epochs`, `pending_requests: Vec<(JoinRequest, u64)>`, `peers`).
  4. Implement `load_or_create_identity(storage, crypto)`: `get("server/identity.enc")`, on `NotFound` generate fresh seeds + `put_if_absent`, on `PreconditionFailed` re-GET winner's identity.
  5. Add unit tests for `RPB1` round-trip, wrong-key rejection, key rotation (`_PREV` opens, re-seal uses primary), cross-object swap AAD failure, and zstd bomb rejection.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run --lib server::bundle::'` — sealing, rotation, swap-rejection, and bomb-guard tests pass.
- **Commit:** `server(bundle): add RPB1 at-rest sealing, identity, registry, meta and bundle codecs`

### Step 3.3 — `If-Match` bundle→meta→head write path, CRDT-merge retry & rollback guard `[Q6]`
- **Worker:** `pi`
- **Tags:** `[Q6]`
- **Files:** `src/server/bundle.rs`, `src/server/mod.rs`.
- **Change:**
  1. In `src/server/bundle.rs`, add `BoardStore` wrapping `Arc<dyn Storage>`, `StorageCrypto`, and warm in-memory generation watermarks `Mutex<HashMap<[u8; 32], (u64, u64)>>` (`(high_meta_gen, high_bundle_gen)`).
  2. Implement `BoardStore::load_meta(&self, board: &BoardSecret) -> Result<(BoardMetaV1, String), BundleError>`:
     - Loads `meta/<topic_hex>.rpm` with `MAX_META_COMPRESSED`, checks `meta.topic == board.topic()`, enforces `meta.meta_gen >= watermark.0`, re-verifies every `TrustEntry` against `BoardBinding::from_secret(board)`.
  3. Implement `BoardStore::load_bundle(&self, board: &BoardSecret, meta: &BoardMetaV1, enc_key: &ClientEncKey) -> Result<(BoardBundleV1, String), BundleError>`:
     - Loads `bundles/<topic_hex>.rpb` with `MAX_BUNDLE_COMPRESSED`, enforces `bundle.bundle_gen >= meta.min_bundle_gen` and `bundle.bundle_gen >= watermark.1` (fail closed on rollback), re-verifies `trust` and opens `epochs` with `enc_key`, prunes `pending_requests` older than `REQUEST_TTL_MS`.
  4. Implement `merge_bundles(local: &BoardBundleV1, remote: &BoardBundleV1, now_ms: u64) -> BoardBundleV1` and `merge_metas(local: &BoardMetaV1, remote: &BoardMetaV1) -> BoardMetaV1`:
     - CRDT-merge `Syncer` (restore both durable sets & merge deltas), `TrustLog` (union applied entries), `EpochBook` (union announces), `pending_requests` (dedup by `DeviceId`, cap 64, TTL 7 d), `max(meta_gen/bundle_gen/last_*_wake_ms)`, logical OR of `claimed`/`auth_caught_up`/`inbox_overflow` (clearing `inbox_overflow` only when merged `pending_requests.is_empty()`).
  5. Implement `BoardStore::commit_state(...)` executing strict write order with up to `3` `If-Match` retries on `PreconditionFailed`:
     1. `PUT bundles/<topic_hex>.rpb` (`If-Match`, `bundle_gen + 1`) — skipped when `state_changed == false` (e.g. `no_peer` cooldown-only update).
     2. `PUT meta/<topic_hex>.rpm` (`If-Match`, `meta_gen + 1`, `min_bundle_gen = max(prev, bundle_gen)`).
     3. `PUT heads/<head_id_hex>` via `put_public(..., "application/octet-stream", "no-store")` using `core::head::seal_head` — only after steps (1) & (2) succeed.
     - Update warm watermarks on success.
  6. Add unit tests for `commit_state` concurrent `If-Match` merge retry, cooldown-only meta update without bundle rewrite, rollback guard (`bundle_gen < min_bundle_gen` rejected), and epoch-keyed Restricted head write.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run --lib server::bundle::'` — rollback, `If-Match` retry, and head-write tests pass.
- **Commit:** `server(bundle): add If-Match CRDT-merge retry, rollback guard and head writer`

### Step 3.4 — Storage integration tests against `DATA_DIR` & ephemeral MinIO `[Q6]`
- **Worker:** `agy`
- **Tags:** `[Q6]`
- **Files:** `tests/server_storage.rs` (new).
- **Change:**
  1. Add integration tests exercising `BoardStore` against `LocalDirStorage` unconditionally and against `S3Storage` when `MINIO_ENDPOINT` / `S3_ENDPOINT` is provided (or spawning `minio` if on `PATH`, skipping cleanly with a clear notice only if absent in local env, while running against MinIO in hal-check when started).
  2. Cover: atomic `server/identity.enc` first-boot race (`If-None-Match`), wrong-key and swapped-object rejection, `If-Match` concurrent writer CRDT merge converging both edits, `bundle_gen < min_bundle_gen` rollback failure, `no_peer` cooldown persistence without bundle rewrite, and public `heads/<head_id_hex>` 161-byte Restricted head readable for `HeadOuter` by revoked peer while `state_box` fails to decrypt.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run --test server_storage'` — all storage integration tests pass.
- **Commit:** `test(server): add storage adapter, rollback guard and head object integration tests`

---

## Card 5 (`tk_51bd6169`) — Portable OCI image published to GHCR (GitHub-hosted runners only)

*Repo:* `riftpipe`. *Dependencies:* Card 2 (and can be written/verified in parallel with Card 3; runtime `riftpipe server` subcommand lands in Card 4).

### Step 5.1 — Multi-arch `deploy/server.Dockerfile` & `.dockerignore`
- **Worker:** `agy`
- **Parallelizable with:** Card 3 (`3.1`–`3.4`).
- **Files:** `deploy/server.Dockerfile` (new), `.dockerignore`.
- **Change:**
  1. Create `deploy/server.Dockerfile` accepting `ARG TARGETARCH` and copying the prebuilt Linux release binary (`dist/riftpipe-x86_64-unknown-linux-gnu/riftpipe` for `amd64`, `dist/riftpipe-aarch64-unknown-linux-gnu/riftpipe` for `arm64`) — plus an optional fallback build stage (`--target builder`) for local `docker build` — into `debian:bookworm-slim`:
     - Install only `ca-certificates` (`rm -rf /var/lib/apt/lists/*`).
     - Create non-root user `riftpipe` (UID `10001`).
     - Set `ENV RIFTPIPE_PORTMAPPER=off PORT=8080`.
     - `EXPOSE 8080`, `USER 10001:10001`, `ENTRYPOINT ["/usr/local/bin/riftpipe"]`, `CMD ["server"]`.
  2. Verify `.dockerignore` allows `dist/` artifacts needed by CI builds while continuing to ignore `target/`, `web/`, `.git/`.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo build --release --bin riftpipe && mkdir -p dist/riftpipe-x86_64-unknown-linux-gnu && cp target/release/riftpipe dist/riftpipe-x86_64-unknown-linux-gnu/ && sh -c "test -f deploy/server.Dockerfile && grep -q RIFTPIPE_PORTMAPPER=off deploy/server.Dockerfile"'` (plus multi-arch `docker buildx build` verified in Step 5.2 on GitHub-hosted runners).
- **Commit:** `deploy: add multi-arch slim server.Dockerfile`

### Step 5.2 — Add `publish-server-image` job to `.github/workflows/release.yml`
- **Worker:** `agy`
- **Files:** `.github/workflows/release.yml` (after `release-linux` job, lines 120–157; also add `deploy/server.Dockerfile` to `on.pull_request.paths`).
- **Change:**
  1. Add `'deploy/server.Dockerfile'` to `on.pull_request.paths` so PRs editing the Dockerfile exercise the build without pushing.
  2. Add job `publish-server-image` (`needs: build-linux`, `runs-on: ubuntu-latest`, `permissions: { contents: read, packages: write }`):
     - Checkout repo and download both `riftpipe-*-linux-gnu` artifacts from `build-linux` (`tar -xzf` into `dist/`).
     - Set up QEMU + Buildx (`docker/setup-qemu-action@v3`, `docker/setup-buildx-action@v3`).
     - Login to `ghcr.io` (`docker/login-action@v3` with `github.token`) only when `startsWith(github.ref, 'refs/tags/v')`.
     - Run `docker/build-push-action@v6` with `file: deploy/server.Dockerfile`, `platforms: linux/amd64,linux/arm64`, `push: ${{ startsWith(github.ref, 'refs/tags/v') }}`, tags `ghcr.io/${{ github.repository_owner }}/riftpipe-server:${{ github.ref_name }}` and `:latest` (lowercased owner via `docker/metadata-action@v5`).
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'actionlint -color .github/workflows/release.yml'` (or download `actionlint` matching `.github/workflows/ci.yml`), plus PR CI workflow run confirming multi-arch build passes on GitHub-hosted runners without pushing.
- **Commit:** `ci(release): publish multi-arch riftpipe-server image to GHCR`

---

## Card 4 (`tk_cee281b1`) — `riftpipe server` subcommand & multi-board wake loop

*Repo:* `riftpipe`. *Dependencies:* Card 2 (`tk_1d3998da`) and Card 3 (`tk_4336872e`).

### Step 4.1 — `TreePeer` server-mode hooks & `MeshConn` SSRF `peer_addr` sanitization
- **Worker:** `pi`
- **Files:** `src/sync/tree.rs` (`TreePeer` struct lines 193–280, `ingest_request` lines 975–1025, `authorize_and_apply` lines 920–975), `src/sync/mesh.rs` (`JoinOpts` lines 644–725, `MeshConn` lines 613–642).
- **Change:**
  1. In `src/sync/tree.rs`:
     - Add `server_auth_caught_up: bool` (default `true` for normal clients, configurable via `TreePeer::set_auth_caught_up(&mut self, caught_up: bool)` and `TreePeer::is_auth_caught_up(&self) -> bool`): while `!server_auth_caught_up`, suppress outgoing `MeshMsg::AuthComplete` and refuse fallback to `LinkEditor` on a `claimed` board.
     - Handle incoming `MeshMsg::InboxOverflow { by, sig }` in `authorize_and_apply`: verify with `core::sync::verify_inbox_overflow(&board_topic, &by, &sig, &self.trust)`; if valid, set `self.inbox_overflow = true`.
     - Add `TreePeer::make_inbox_overflow(&self, board: &[u8; 32]) -> Option<MeshMsg>` returning signed `MeshMsg::InboxOverflow` when `self.inbox_overflow == true` and we hold a `DeviceKey`.
     - Add `TreePeer::ingest_request_limited(&mut self, req: JoinRequest, from_endpoint: [u8; 32], dir: &Path, wake_deposits: &mut HashMap<[u8; 32], usize>, total_deposits: &mut usize)`: enforces cap of `4` new deposits per wake session and `1` per caller `EndpointId` per wake before delegating to `ingest_request`; sets `inbox_overflow = true` on full inbox and clears `inbox_overflow = false` only when `self.requests.is_empty()`.
     - Add `TreePeer::export_bundle_state(&self) -> BundleSnapshot` and `TreePeer::restore_bundle_state(&mut self, bundle: &BoardBundleV1)` bridging `Syncer`, `TrustLog`, `EpochBook`, `requests`, and `inbox_overflow`.
  2. In `src/sync/mesh.rs`:
     - Add `pub fn sanitize_peer_addr(raw: &EndpointAddr, allowed_relays: &[Url]) -> EndpointAddr`: strips **all** `TransportAddr::Ip` addresses and retains only `TransportAddr::Relay(url)` whose origin matches `allowed_relays` (falling back to configured server relays if stripped to empty).
     - Add `MeshConn::dial_sanitized_peer(&self, addr: &EndpointAddr, allowed_relays: &[Url])` calling `self.lookup.add_endpoint_addr(...)` and gossip neighbor join.
     - Add `JoinOpts::relay_only: bool` forcing relay-only transport (`RIFTPIPE_PORTMAPPER=off`) for server pods.
  3. Add unit tests in `src/sync/tree.rs` and `src/sync/mesh.rs`: `AuthComplete` holdback while `!auth_caught_up`, 4-per-wake / 1-per-caller `JoinRequest` cap, `InboxOverflow` verification & sticky clear-on-empty, and `sanitize_peer_addr` stripping all IPs and non-allowlisted relays.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run --lib sync::tree:: sync::mesh::'` — all tree & mesh unit tests pass.
- **Commit:** `sync: add server auth-holdback, InboxOverflow handling and peer_addr SSRF sanitization`

### Step 4.2 — HTTP server (`axum`): `/healthz`, `/info`, `/admin/boards` & `/wake` admission gate
- **Worker:** `pi`
- **Files:** `Cargo.toml`, `src/server/http.rs` (new), `src/server/mod.rs`.
- **Change:**
  1. Add `axum = { version = "0.8", default-features = false, features = ["http1", "json", "tokio"] }` to `Cargo.toml`.
  2. Create `src/server/http.rs` defining `ServerConfig` (env vars: `PORT` default `8080`, `ADMIN_TOKEN` ≥ 32 bytes required, `HEAD_BASE_URL`, `MAX_BOARDS` default `64`, `ALLOWED_RELAYS`, `ALLOW_DEV_URLS` default `false`, `WAKE_GRACE_SECS` default `5`, `WAKE_CAP_SECS` default `60`, `WAKE_NO_PEER_SECS` default `15`, `COOLDOWN_MEMBER_SECS` default `30`, `COOLDOWN_RESTRICTED_SECS` default `300`) and `ServerState` (cached `BoardRegistryV1`, `BoardStore`, `ServerIdentityV1`, `WakeReplayCache`, per-caller rate-limit map, active wake session map).
  3. Implement routes:
     - `GET /healthz` → `200 ok\n` (no CORS; documented kubelet-only).
     - `GET /info` → `200` JSON `{ protocol_version, endpoint_id, device_id, enc_pubkey, head_base_url }` with wildcard CORS (`Access-Control-Allow-Origin: *`, `GET, POST, OPTIONS`, `Content-Type`).
     - `POST /admin/boards` (body cap `64 KiB`, `Bearer <ADMIN_TOKEN>` constant-time compared via BLAKE3 keyed hash, no wildcard CORS): decodes ticket via `core::ticket::decode`, verifies optional `trust_entries` against `BoardBinding::from_secret(&board)`, requires verified initial `trust_entries` when `claimed == true`, enforces `MAX_BOARDS`, persists `server/boards.enc` + initial `meta/<topic_hex>.rpm` (`claimed`, `auth_caught_up = false`, `seed_device_id`), returns `{ topic, head_id, head_url }` idempotently.
     - `DELETE /admin/boards/{topic_hex}` (`Bearer <ADMIN_TOKEN>`): removes board from `server/boards.enc`, deletes `meta/`, `bundles/`, `heads/`, returns `204`.
     - `OPTIONS /wake` (wildcard CORS preflight) and `POST /wake` (body cap `4 KiB`, wildcard CORS): strictly **before** returning `200 OK`, loading the bundle, or starting iroh:
       1. Lookup `topic` in cached `boards.enc` → unknown = `401`.
       2. Check `within_clock_skew` and `WakeReplayCache::contains` → fail = `401`.
       3. Verify Ed25519 signature or `BoardSecret::wake_key()` MAC over `wake_signing_bytes`, then call `WakeReplayCache::insert` (fail closed at cap) → fail = `401`.
       4. Load/read cached `meta/<topic_hex>.rpm` (re-verifying `trust` on cold load) and enforce pre-seed gate (`!meta.auth_caught_up`: reject all `"link"` wakes with `401`; allow `"device"` only from Admin in `meta.trust` when `claimed` or `seed_device_id` when unclaimed) and post-seed authorization.
       5. Enforce persisted cooldown (`meta.last_member_wake_ms` / `meta.last_link_wake_ms`: 30 s member/open, 5 min unapproved Restricted link-holder or `invite`), per-caller window, and global cap (`4` concurrent sessions/pod, `16` callers/board) → over limit = `429 Too Many Requests` with `Retry-After` header.
  4. Add unit tests for HTTP admission (`401` on unknown topic/bad sig/replay/pre-seed link, `429` before `200` on persisted cooldown, constant-time `ADMIN_TOKEN`, `MAX_BOARDS` enforcement, CORS headers).
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run --lib server::http::'` — all HTTP auth, pre-seed, CORS, and `429` unit tests pass.
- **Commit:** `server(http): implement /healthz, /info, /admin/boards and /wake admission gate`

### Step 4.3 — Multi-board streaming wake coordinator & graceful SIGTERM flush
- **Worker:** `pi`
- **Files:** `src/server/wake_loop.rs` (new), `src/server/mod.rs`, `src/server/http.rs` (connect `POST /wake` to `WakeCoordinator::attach_or_start`).
- **Change:**
  1. Create `src/server/wake_loop.rs` with `WakeCoordinator`:
     - Tracks active board sessions (`HashMap<[u8; 32], ActiveSession>`, max `4` concurrent sessions/pod, max `16` callers/board).
     - On `attach_or_start`: immediately flushes HTTP `200 OK` with `Content-Type: application/x-ndjson`, `Cache-Control: no-store`, `X-Accel-Buffering: no`, and first line `{"status":"waking"}\n`.
     - If a session is already active for `topic`, attaches the new caller's sanitized `peer_addr` (`MeshConn::dial_sanitized_peer`) and subscribes to its broadcast status channel (sharing the session's `60 s` hard cap).
     - Otherwise spawns the board wake task:
       1. Loads `bundles/<topic_hex>.rpb` via `BoardStore::load_bundle` (checking `bundle_gen >= meta.min_bundle_gen`; initializes empty bundle on first wake).
       2. Boots relay-only `MeshConn` with server's persistent `ServerIdentityV1` (`DeviceKey`, `SecretKey`, `ClientEncKey`), `TreePeer::set_auth_caught_up(meta.auth_caught_up)`.
       3. Dials sanitized `peer_addr` (all `TransportAddr::Ip` stripped, relay filtered against `ALLOWED_RELAYS`).
       4. Emits `{"status":"syncing"}\n` every `5 s` to all attached NDJSON streams.
       5. Sets `auth_caught_up = true` only after syncing `TrustLog` (and `EpochAnnounce`s if Restricted) from an authoritative peer (an Admin in `TrustLog`, or `seed_device_id` on an unclaimed board).
       6. When an Admin connects, replays persisted `pending_requests` and, if `inbox_overflow == true`, broadcasts signed `MeshMsg::InboxOverflow`.
       7. Enforces `15 s` `no_peer` timeout: persists updated `last_*_wake_ms` to `meta/<topic_hex>.rpm` via `BoardStore::commit_state(..., state_changed = false)` and emits `{"status":"no_peer","saved":false}\n`.
       8. Settles when all connected neighbors are `AntiEntropy::confirmed` (or unapproved Restricted caller received `AuthComplete` and sent no new `JoinRequest` for `5 s`) and `Syncer::generation()`, `TrustLog`, `EpochBook`, and `pending_requests` have been quiet for `WAKE_GRACE_SECS` (`5 s`) — or when `WAKE_CAP_SECS` (`60 s`) or a SIGTERM `CancellationToken` fires: commits bundle→meta→head via `BoardStore::commit_state`, tears down `MeshConn`, emits `{"status":"settled"|"timeout","head":"<64-hex>","saved":bool}\n`, and closes stream.
  2. Wire `POST /wake` in `src/server/http.rs` to return the streaming NDJSON `axum::body::Body` from `WakeCoordinator::attach_or_start`.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run --lib server::'` — all `server::` unit tests build and pass.
- **Commit:** `server(wake): implement streaming multi-board wake coordinator and SIGTERM flush`

### Step 4.4 — Wire `riftpipe server [--always-on]` subcommand
- **Worker:** `agy`
- **Files:** `src/main.rs` (command dispatch around line 520 + `cmd_server`), `src/server/mod.rs` (`pub async fn run_server(always_on: bool)`).
- **Change:**
  1. In `src/server/mod.rs`, implement `pub async fn run_server(always_on: bool) -> Result<(), String>`:
     - Loads `ServerConfig`, `StorageCrypto::from_env()` (fails closed if `SERVER_STORAGE_KEY` missing), `storage_from_env()`, and `load_or_create_identity`.
     - Binds `0.0.0.0:$PORT`, serves the `axum` router with graceful shutdown on `SIGINT`/`SIGTERM` (draining active wake sessions before exit).
     - When `always_on == true`, also runs a background supervisor keeping relay-only `MeshConn` sessions open for all enrolled boards in `server/boards.enc`, flushing dirty state to bundle→meta→head after `5 s` quiet intervals and on shutdown.
  2. In `src/main.rs`, dispatch `"server"` (supporting `--always-on` and `--help`) to `riftpipe::server::run_server(always_on).await`; update usage help text.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo build --bin riftpipe && target/debug/riftpipe server --help'` — binary compiles cleanly and prints `server [--always-on]` usage.
- **Commit:** `cli: wire riftpipe server [--always-on] subcommand`

### Step 4.5 — Hermetic integration tests for `riftpipe server` wake lifecycle
- **Worker:** `pi`
- **Files:** `tests/server_wake.rs` (new).
- **Change:**
  1. Add hermetic tests (run under `deploy/ci/hermetic-net.sh` with `ALLOW_DEV_URLS=1` and `ALLOWED_RELAYS=$RIFTPIPE_IROH_RELAY`, local `DATA_DIR`):
     - `admin_enroll_and_info`: `GET /healthz`, `GET /info`, `POST /admin/boards` auth/idempotency, `DELETE /admin/boards/{topic}`.
     - `wake_auth_and_preseed_gate`: `401` on unknown topic, bad sig/MAC, replayed nonce, skewed timestamp, and pre-seed `"link"` wake; Admin `"device"` seed wake succeeds and unlocks post-seed wakes.
     - `no_peer_persists_cooldown_and_429_before_200`: cold wake with unreachable peer times out with `no_peer`, persists `last_*_wake_ms`, and a fresh server restart against the same `DATA_DIR` returns `429 Retry-After` without flushing `200 OK`.
     - `peer_addr_ssrf_sanitization`: caller passing direct loopback/private `ip_addrs` + disallowed relay URL has IPs stripped and connects strictly over the allowlisted hermetic relay.
     - `offline_join_request_cap_and_inbox_overflow`: 64 requests + overflow trigger persists `inbox_overflow` and sends verified `MeshMsg::InboxOverflow` to reconnecting Admin.
     - `always_on_mode_syncs_and_flushes`: `--always-on` accepts edits without `/wake` and writes bundle + head.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_wake'` — all `server_wake` tests pass.
- **Commit:** `test(server): add hermetic wake lifecycle, cooldown and security tests`

---

## Card 6 (`tk_6719228c`) — Client wake trigger (native + web), head check first

*Repo:* `riftpipe`. *Dependencies:* Card 2 (`tk_1d3998da`) and Card 4 (`tk_cee281b1`).
*Internal parallelism:* native steps (`6.1` → `6.2`) and browser steps (`6.3` → `6.4`) touch disjoint crates (`src/` vs `web/`) and can run in parallel; `6.5` runs last.

### Step 6.1 — Native wake & two-layer head-check client `[Q5]` `[Q6]`
- **Worker:** `pi`
- **Tags:** `[Q5]` `[Q6]`
- **Parallelizable with:** `6.3`, `6.4`.
- **Files:** `src/sync/wake_client.rs` (new), `src/sync/mod.rs` (export `pub mod wake_client;`).
- **Change:**
  1. In `src/sync/wake_client.rs`, define:
     - `pub struct ActiveServer { pub wake_url: String, pub head_base_url: Option<String>, pub endpoint_id: [u8; 32], pub device_id: Option<DeviceId>, pub trusted: bool }`.
     - `pub fn resolve_active_server(claimed: bool, trust: &TrustLog, hint: Option<&ServerHint>, allow_dev: bool) -> Option<ActiveServer>`: on a claimed board, `TrustLog::server()` always overrides `hint` (including `None` suppressing a stale `ServerHint`); before `TrustLog` arrives or on unclaimed boards, returns `hint` with `trusted = false` (forcing `"link"` auth only, never `"device"`).
     - `pub fn build_safe_http_client(allow_dev: bool) -> reqwest::Client`: sets `redirect::Policy::none()` and a custom `reqwest::dns::Resolve` wrapper verifying every resolved `SocketAddr` IP against the private/loopback/link-local/unspecified deny-list (DNS rebinding guard) unless `allow_dev == true`.
     - `pub enum HeadCheck { UpToDate { updated_ms: u64 }, NeedsWake, PendingNoChange, Unavailable }`.
     - `pub async fn check_head(client, server, board, mode, trust, epochs, syncer, is_pending) -> HeadCheck`: implements `docs/server.md` §2 compare rules verbatim (`GET {head_base_url}/{head_id_hex}`, `open_head_outer`, `Admit::Pending` compares `auth_digest` only, Open/Restricted compares both `auth_digest` and `state_digest` under held `EpochKey` and returns `updated_ms` on match).
     - `pub struct WakeBackoff` implementing `30 s` cooldown + exponential backoff (`30 s → 60 s → 5 min`) on `429`/`5xx`, honoring `Retry-After`.
     - `pub async fn send_wake(client, server, board, device_key: Option<&DeviceKey>, peer_addr: &EndpointAddr, reason: WakeReason) -> Result<WakeOutcome, WakeError>`: signs with `"device"` only when `server.trusted && device_key.is_some()`, else `"link"` MAC; streams NDJSON lines until `settled` / `timeout` / `no_peer`.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run --lib sync::wake_client::'` — precedence, DNS-rebinding deny-list, head-check compare, and backoff unit tests pass.
- **Commit:** `sync(native): add SSRF-safe head check and wake HTTP client`

### Step 6.2 — Integrate native wake triggers & `riftpipe server add|remove|status` CLI `[Q5]`
- **Worker:** `pi`
- **Tags:** `[Q5]`
- **Parallelizable with:** `6.3`, `6.4` (after `6.1`).
- **Files:** `src/sync/mesh.rs` (`run` event loop lines 970–1500), `src/boards/cmd.rs`, `src/main.rs`.
- **Change:**
  1. In `src/sync/mesh.rs`:
     - Carry optional `ServerHint` decoded from `DecodedMeshTicket` (`t2.` `EXT_SERVER_HINT = 1`) into `MeshConn` / `run`.
     - Drive wake triggers inside the `run` `select!` loop using `WakeBackoff` + `check_head` first:
       - Edit debounce: `10 s` (configurable via `RIFTPIPE_WAKE_EDIT_SECS`) after local edit with `0` online peers that confirmed it → `WakeReason::Edit`.
       - Missing-peer delay: `5 s` (`RIFTPIPE_WAKE_MISSING_SECS`) with `0` neighbors on returning member → `WakeReason::Catchup`.
       - Immediate (`0 s`) on fresh `t2.` share link carrying `ServerHint` (`WakeReason::Invite`, still running `check_head` first).
     - On `WakeOutcome` or `HeadCheck::UpToDate`, record `last_server_sync_ms` into board status.
  2. In `src/boards/cmd.rs` and `src/main.rs`:
     - Add `riftpipe server add <dir> --url <WAKE_URL> --token <ADMIN_TOKEN>` (fetches `GET /info`, calls `POST /admin/boards` with `claimed` + verified initial `trust_entries` or `seed_device_id`, grants server `Role::Member`, wraps epoch, appends `TrustEntry::Server { server: Some(spec) }`, triggers initial `"device"` seed wake).
     - Add `riftpipe server remove <dir> [--token <ADMIN_TOKEN>]` (appends `TrustEntry::Revoke(server.device_id)`, rotates epoch, appends `TrustEntry::Server { server: None }`, calls `DELETE /admin/boards/{topic}` when token supplied).
     - Add `riftpipe server status <dir>` (reads head object via `check_head` without waking and prints `last_synced` + server `wake_url`).
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo nextest run --lib boards:: sync::mesh::'` — CLI and mesh wake-trigger tests pass.
- **Commit:** `cli(sync): wire native wake triggers and riftpipe server add|remove|status`

### Step 6.3 — Browser wake & head-check module (`web/src/wake.rs`) `[Q5]` `[Q6]`
- **Worker:** `pi`
- **Tags:** `[Q5]` `[Q6]`
- **Parallelizable with:** `6.1`, `6.2`.
- **Files:** `web/Cargo.toml`, `web/src/wake.rs` (new), `web/src/lib.rs` (export `pub mod wake;`).
- **Change:**
  1. In `web/Cargo.toml`, enable `web-sys` features: `"Request"`, `"RequestInit"`, `"RequestCredentials"`, `"RequestRedirect"`, `"Headers"`, `"Response"`, `"ReadableStream"`, `"ReadableStreamDefaultReader"`.
  2. Create `web/src/wake.rs` mirroring `src/sync/wake_client.rs` over `web_sys::Window::fetch_with_request`:
     - Always sets `credentials: RequestCredentials::Omit` and `redirect: RequestRedirect::Error` on both `GET head` and `POST /wake`.
     - Reuses `riftpipe_core::identity::validate_server_url`, `riftpipe_core::head::{head_id_hex, open_head_outer, open_head_state, auth_digest, state_digest}`, and `riftpipe_core::wake::{sign_wake_device, mac_wake_link}`.
     - Implements `resolve_active_server`, `check_head` (including `Admit::Pending` outer-only `auth_digest` compare), `WakeBackoff` (`30 s` cooldown + `30 s → 60 s → 5 min` backoff), `send_wake` (draining NDJSON chunks via `ReadableStreamDefaultReader`), `fetch_server_info`, `enroll_board_admin`, and `unenroll_board_admin`.
  3. Export `pub mod wake;` in `web/src/lib.rs`.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cd web && cargo check --target wasm32-unknown-unknown'` — `riftpipe-web` compiles cleanly for wasm32.
- **Commit:** `web(wake): add browser head check and CORS streaming wake client`

### Step 6.4 — Wire browser wake triggers, `InboxOverflow` & `addServer`/`removeServer`/`serverStatus` exports `[Q5]`
- **Worker:** `pi`
- **Tags:** `[Q5]`
- **Parallelizable with:** `6.1`, `6.2` (after `6.3`).
- **Files:** `web/src/network/gossip/mod.rs` (`Auth` lines 340–1050, `GossipTreeSync` lines 1742–2200), `web/src/sync/tree_sync.rs` (wasm exports lines 409–525), `web/src/network/iroh_link.rs`.
- **Change:**
  1. In `web/src/network/iroh_link.rs`: expose `ServerHint` extraction from decoded `t2.` tickets and allow encoding `t2.` tickets with optional `ServerHint` (`EXT_SERVER_HINT = 1`) when `TrustLog::server()` is active.
  2. In `web/src/network/gossip/mod.rs`:
     - Add `inbox_overflow: bool` to `Auth` and include `"inboxOverflow"` + `"server"` (`Option<{ wakeUrl, headBaseUrl, endpointId, deviceId }>`) in `active_auth_state()` JSON.
     - Handle incoming `MeshMsg::InboxOverflow { by, sig }` via `verify_inbox_overflow`, setting `auth.inbox_overflow = true` (clearing only once pending requests are drained).
     - Add `Auth::add_server(spec: ServerSpec, enc_pub: EncPublic)` (grants `Role::Member`, wraps current epoch key, appends `TrustEntry::Server { server: Some(spec) }`) and `Auth::remove_server()` (revokes `server.device_id`, rotates epoch, appends `TrustEntry::Server { server: None }`).
     - In `GossipTreeSync`, schedule `web::wake` checks on: `10 s` un-acked local edit, `5 s` zero-neighbor delay for returning members, and `0 s` immediate check on fresh `t2.` link with `ServerHint`; always run `check_head` first and cache `last_synced_ms`.
  3. In `web/src/sync/tree_sync.rs`, add `#[wasm_bindgen]` exports:
     - `addServer(wake_url: String, admin_token: String) -> Result<String, JsValue>` (fetches `/info`, calls `POST /admin/boards` passing `claimed` + verified initial `trust_entries` or `seed_device_id`, runs `Auth::add_server`, fires initial Admin `"device"` seed wake, returns server status JSON).
     - `removeServer(admin_token: Option<String>) -> Result<bool, JsValue>` (runs `Auth::remove_server` and calls `DELETE /admin/boards/{topic}` when token given).
     - `serverStatus() -> Result<String, JsValue>` (runs `check_head` without waking and returns `{ configured, wakeUrl, headBaseUrl, deviceId, lastSyncedMs, state }` JSON).
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cd web && cargo check --target wasm32-unknown-unknown'` — `riftpipe-web` compiles cleanly with all new bindings.
- **Commit:** `web(gossip): integrate wake triggers, InboxOverflow and server management bindings`

### Step 6.5 — Native & headless-Chrome WASM client wake tests
- **Worker:** `agy`
- **Files:** `tests/server_wake.rs`, `web/src/wake.rs` (`#[cfg(test)]` `#[wasm_bindgen_test]` module).
- **Change:**
  1. In `tests/server_wake.rs`, add client-driven tests:
     - `client_head_match_skips_wake`: peer syncs with server, head matches, subsequent edit/catchup timer skips `POST /wake` (wake counter stays `0`).
     - `client_edit_debounce_and_invite_immediate_wake`: offline edit triggers wake after configured debounce; fresh `t2.` link with `ServerHint` wakes immediately after head mismatch.
     - `cli_server_add_status_remove`: `riftpipe server add` → `status` (reads `updated_ms` without waking) → `remove` (revokes + rotates epoch + deletes board).
  2. In `web/src/wake.rs`, add `#[wasm_bindgen_test]` tests verifying `resolve_active_server` precedence (claimed `TrustLog::server()` overrides `ServerHint`, including `None`), `WakeBackoff` schedule (`30 s → 60 s → 5 min`), and `InboxOverflow` state propagation in `Auth`.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_wake && web/test-headless.sh'` — both native `server_wake` and headless Chrome `riftpipe-web` tests pass.
- **Commit:** `test(wake): add native and headless-browser client wake and head-check tests`

---

## Card 7 (`tk_c5b00a31`) — Kubernetes scale-to-zero deploy (Flux on hal) & Docker Compose

*Repos:* `riftpipe` (`7.1`, `7.2`, `7.4`) and `homeserver` (`7.3`). *Dependencies:* Card 4 (`tk_cee281b1`) and Card 5 (`tk_51bd6169`).
*Internal parallelism:* `7.1` and `7.2` touch disjoint files and can run in parallel.

### Step 7.1 — Generic Kustomize KEDA scale-to-zero package (`deploy/k8s/`) `[Q6]` `[Q7]`
- **Worker:** `pi`
- **Tags:** `[Q6]` `[Q7]`
- **Parallelizable with:** `7.2`.
- **Files:** `deploy/k8s/kustomization.yaml` (new), `deploy/k8s/deployment.yaml` (new), `deploy/k8s/service.yaml` (new), `deploy/k8s/httpscaledobject.yaml` (new), `deploy/k8s/ingress.yaml` (new), `deploy/k8s/README.md` (new).
- **Change:**
  1. `deployment.yaml`: `Deployment` `riftpipe-server` (`replicas: 0` managed by KEDA, image `ghcr.io/<owner>/riftpipe-server:latest`, `RIFTPIPE_PORTMAPPER=off`, `PORT=8080`, `SERVER_STORAGE_KEY`/`ADMIN_TOKEN`/S3 credentials from `secretKeyRef`, `resources: { requests: { cpu: 50m, memory: 64Mi }, limits: { cpu: 250m, memory: 256Mi } }`, `terminationGracePeriodSeconds: 90`, `securityContext` non-root UID `10001` read-only rootfs, kubelet `livenessProbe`/`readinessProbe` on `GET /healthz` port `8080`).
  2. `service.yaml`: `ClusterIP` `Service` `riftpipe-server` port `8080`.
  3. `httpscaledobject.yaml`: `http.keda.sh/v1alpha1` `HTTPScaledObject` targeting `riftpipe-server:8080` with `replicas: { min: 0, max: 1 }`, `scaledownPeriod: 60`, `timeouts: { responseHeader: 20s }`, `pathPrefixes: ["/wake", "/info", "/admin"]` (**explicitly excluding `/healthz`**).
  4. `ingress.yaml`: Ingress routing `/wake` and `/info` to `keda-add-ons-http-interceptor-proxy:8080` with per-IP rate-limiting annotations (`10 req/min`, burst `5`), separate public-read `/heads/` route directly to S3/MinIO bypassing KEDA (with `Access-Control-Allow-Origin: *`, `GET`/`HEAD` only), and optional tailnet-only `/admin/` route.
  5. `kustomization.yaml` assembling the resources and `deploy/k8s/README.md` documenting secrets, bucket policy (`heads/*` public RO, `server/*`/`meta/*`/`bundles/*` private), max-1-pod cost bound, and storage-rollback trust boundary.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'kubectl kustomize deploy/k8s | grep -q "kind: HTTPScaledObject" && ! grep -q "/healthz" deploy/k8s/httpscaledobject.yaml'` (or `kubectl apply --dry-run=client -f -` when `kubectl` is present in container).
- **Commit:** `deploy(k8s): add KEDA scale-to-zero Kustomize package with ingress rate limiting`

### Step 7.2 — Docker Compose stack (`deploy/docker-compose.server.yml`) `[Q6]`
- **Worker:** `agy`
- **Tags:** `[Q6]`
- **Parallelizable with:** `7.1`.
- **Files:** `deploy/docker-compose.server.yml` (new).
- **Change:**
  1. Define services:
     - `minio` (`minio/minio:latest`, persistent volume, healthcheck).
     - `minio-init` (`minio/mc:latest`, creates bucket `riftpipe`, sets anonymous `download` policy **only** on `riftpipe/heads/*` while keeping `server/*`, `meta/*`, `bundles/*` private).
     - `riftpipe-server` (`ghcr.io/<owner>/riftpipe-server:latest`, `command: ["server", "--always-on"]` with comment showing on-demand mode, `RIFTPIPE_PORTMAPPER=off`, `S3_ENDPOINT=http://minio:9000`, `S3_PATH_STYLE=true`, `HEAD_BASE_URL`, `SERVER_STORAGE_KEY`, `ADMIN_TOKEN`, port `8080`).
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'python3 -c "import yaml; d=yaml.safe_load(open(\"deploy/docker-compose.server.yml\")); assert {\"minio\",\"minio-init\",\"riftpipe-server\"} <= set(d[\"services\"])"'` — valid Compose YAML defining all 3 services.
- **Commit:** `deploy: add docker-compose.server.yml with MinIO public heads policy`

### Step 7.3 — Flux GitOps deploy on `<tailnet>` cluster *(in `homeserver` repo)* `[Q6]` `[Q7]`
- **Worker:** `pi`
- **Tags:** `[Q6]` `[Q7]`
- **Files:** *(in `homeserver` repo)* `kubernetes/yaml/infra/helm-repos.yaml`, `kubernetes/yaml/infra/keda/keda-helmrelease.yaml` (new), `kubernetes/yaml/infra/keda/keda-http-helmrelease.yaml` (new), `kubernetes/yaml/infra/kustomization.yaml`, `kubernetes/yaml/apps/src/misc/riftpipe-server.ts` (new), `kubernetes/yaml/apps/main.ts`, `kubernetes/yaml/apps/secrets/riftpipe-server.sops.yaml` (new), synthesized `kubernetes/yaml/apps/dist/riftpipe-server.k8s.yaml`.
- **Change:**
  1. In `kubernetes/yaml/infra/helm-repos.yaml`, add `HelmRepository` `kedacore` (`https://kedacore.github.io/charts`).
  2. Add `keda-helmrelease.yaml` (`keda` chart) and `keda-http-helmrelease.yaml` (`keda-add-ons-http` chart, `interceptor.replicas.min: 1`, `responseHeaderTimeout: 20s`) in `kubernetes/yaml/infra/keda/` and register both in `kubernetes/yaml/infra/kustomization.yaml`.
  3. Add `RiftpipeServerChart` in `kubernetes/yaml/apps/src/misc/riftpipe-server.ts` (registered in `main.ts`) pulling `ghcr.io/<owner>/riftpipe-server:<v-tag>` (never built on home hardware):
     - Dedicated MinIO StatefulSet/Deployment backed by a `democratic-csi` PVC (since no cluster MinIO exists yet in `homeserver/main/kubernetes/`) + init Job applying private-by-default / public-read `heads/*` bucket policy.
     - `riftpipe-server` `Deployment` (`replicas: 0`, `RIFTPIPE_PORTMAPPER=off`, `terminationGracePeriodSeconds: 90`, `250m`/`256Mi`, kubelet-only `/healthz`), `Service`, and `HTTPScaledObject` (`min: 0, max: 1`, `scaledownPeriod: 60`, excluding `/healthz`).
     - Traefik `Middleware` (`rateLimit`: `average: 10`, `period: 1m`, `burst: 5`) applied to `/wake` and `/info` routes pointing at `keda-add-ons-http-interceptor-proxy`; separate Traefik route serving `/heads/*` directly from MinIO; tailnet-only Ingress for `/admin/*`.
     - SOPS-encrypted `kubernetes/yaml/apps/secrets/riftpipe-server.sops.yaml` containing `SERVER_STORAGE_KEY`, `ADMIN_TOKEN`, and MinIO credentials.
  4. Synthesize `dist/riftpipe-server.k8s.yaml` via cdk8s (`npm run synth` in `kubernetes/yaml/apps/`).
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh <homeserver-checkout> -- 'cd kubernetes/yaml/apps && npm test && npm run synth'` (plus `kubectl kustomize kubernetes/yaml/infra | grep -q keda-add-ons-http`) — cdk8s tests/synth and kustomize build pass cleanly before git push for Flux reconcile.
- **Commit:** `k8s(riftpipe-server): install KEDA HTTP add-on and deploy scale-to-zero board server via Flux`

### Step 7.4 — Live scale-to-zero smoke script & `<tailnet>` cluster verification `[Q6]` `[Q7]`
- **Worker:** `pi`
- **Tags:** `[Q6]` `[Q7]`
- **Files:** `deploy/k8s/smoke.sh` (new).
- **Change:**
  1. Add `deploy/k8s/smoke.sh` taking `WAKE_URL`, `HEAD_BASE_URL`, `ADMIN_TOKEN`, and `RIFTPIPE_BIN`:
     - Asserts `GET $WAKE_URL/healthz` is rejected externally (`404`/`403`, never `200`).
     - Verifies pod starts at `0` replicas, enrolls a throwaway board via `POST /admin/boards`, fires cold `POST /wake` scaling `0 → 1`, syncs a test file, confirms `GET $HEAD_BASE_URL/<head_id>` returns `200` (161 bytes, `Cache-Control: no-store`, `Access-Control-Allow-Origin: *`), unenrolls test board via `DELETE /admin/boards/{topic}`, waits `> 60 s`, and asserts pod scales back to `0`.
  2. Run `deploy/k8s/smoke.sh` against the live `<tailnet>` cluster after Flux reconciles `7.3`.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'bash -n deploy/k8s/smoke.sh && shellcheck deploy/k8s/smoke.sh'` — script syntax/lint passes, followed by live cluster smoke pass recorded in `tk_c5b00a31`.
- **Commit:** `deploy(k8s): add live scale-to-zero smoke verification script`

---

## Card 8 (`tk_9f276394`) — `riftboard` Share → Add server, status & revoke

*Repo:* `riftboard`. *Dependencies:* Card 6 (`tk_6719228c`) and Card 7 (`tk_c5b00a31`).

### Step 8.1 — Bridge `riftpipe-web` server bindings & local server config helper
- **Worker:** `agy`
- **Files:** *(in `riftboard`)* `src/api.ts` (imports lines 13–28, `AuthState` lines 128–150, `auth` object lines 150–164), `src/server.ts` (new), `src/server.test.ts` (new).
- **Change:**
  1. In `src/api.ts`:
     - Import `addServer`, `removeServer`, `serverStatus` from `riftpipe-web` (`../wasm/pkg/kanban_wasm.js`).
     - Extend `AuthState` with `inboxOverflow: boolean` and `server: ServerSummary | null`.
     - Export `export type ServerStatus = { configured: boolean; wakeUrl: string | null; headBaseUrl: string | null; deviceId: string | null; lastSyncedMs: number | null; state: "synced" | "behind" | "pending" | "unavailable" | "none" }`.
     - Export `export const boardServer = { add: (wakeUrl: string, token: string): Promise<ServerStatus>, remove: (token?: string): Promise<boolean>, status: (): Promise<ServerStatus> }`.
  2. Create `src/server.ts` with pure helpers:
     - `loadSavedServerConfig(storage)` / `saveServerConfig(storage, { wakeUrl, adminToken })` (local-only `localStorage`, never written to board files or synced).
     - `formatServerSynced(lastSyncedMs: number | null, nowMs: number): string` (`"Server synced just now"` / `"Server synced 3m ago"` / `"Server not synced yet"`).
     - `validateServerForm(wakeUrl: string, adminToken: string): string | null` (validates `https://` URL and non-empty token).
  3. Add Deno unit tests in `src/server.test.ts`.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh <riftboard-checkout> -- 'deno test src/server.test.ts'` — all `server.test.ts` unit tests pass.
- **Commit:** `feat(api): bridge riftpipe-web server bindings and local server config helper`

### Step 8.2 — Share dialog "Add server", status indicator, `inboxOverflow` warning & "Remove server" `[Q5]` `[Q6]`
- **Worker:** `pi`
- **Tags:** `[Q5]` `[Q6]`
- **Files:** *(in `riftboard`)* `src/App.tsx` (Share dialog lines 522–660 and 2096–2190, pending-requests approval UI), `src/styles.css`.
- **Change:**
  1. In `src/App.tsx`, add a "Board server" section inside `.share-dialog` (visible to Admins when claiming/claimed, status read-only for Members):
     - **When no server configured (Admin only):** collapsible "Add server" form pre-filled from `loadSavedServerConfig`, taking `WAKE_URL` and `ADMIN_TOKEN`; on submit saves config locally and calls `boardServer.add(wakeUrl, adminToken)` (which enrolls via `POST /admin/boards`, grants `Role::Member`, wraps epoch, appends `TrustEntry::Server`, and runs the initial Admin `"device"` seed wake).
     - **When server configured:** displays `wakeUrl` host + status badge (`formatServerSynced(status.lastSyncedMs, now)`) polled lazily via `boardServer.status()` (reads head object only — never wakes the server), plus an Admin "Remove server" button calling `boardServer.remove(savedToken)` (revokes server `device_id`, rotates epoch, appends `TrustEntry::Server { server: None }`, and calls `DELETE /admin/boards/{topic}`).
     - **Inbox overflow warning:** when `authState().inboxOverflow` is `true`, display a prominent banner on the pending-requests list warning that the inbox overflowed and requiring approval by full device ID (hiding/disabling 32-bit safety-code quick approval per `SECURITY.md`).
  2. Style the Share server section, status pill, and overflow warning in `src/styles.css`.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh <riftboard-checkout> -- 'deno task build && deno test src/'` — Vite production bundle builds and all Deno unit tests pass.
- **Commit:** `feat(share): add board server setup, head status badge, overflow warning and revoke`

### Step 8.3 — Browser E2E test for Share → Add server, head status & revoke
- **Worker:** `agy`
- **Files:** *(in `riftboard`)* `e2e/server.mjs` (new), `e2e/run-server.sh` (new), `e2e/smoke.txt`.
- **Change:**
  1. Create `e2e/run-server.sh` (mirroring `e2e/run-browser-auth.sh`): starts a local `riftpipe server` (`DATA_DIR` temp dir, `ALLOW_DEV_URLS=1`, `ALLOWED_RELAYS=$RIFTPIPE_IROH_RELAY`, random `SERVER_STORAGE_KEY` & `ADMIN_TOKEN`, serving `heads/*` over a tiny local static route), launches `vite preview`, and runs `node e2e/server.mjs`.
  2. Create `e2e/server.mjs`:
     - Browser A creates a Restricted board, opens Share → Add server, enters `WAKE_URL` + `ADMIN_TOKEN`, verifies enrollment + initial seed wake + "Server synced" badge populated from the epoch-keyed head object without waking a second time.
     - Browser A closes (host offline); Browser B opens the `t2.` share link carrying `ServerHint`, wakes the server, catches up/submits a join request.
     - Browser A returns, approves Browser B, then clicks "Remove server"; verifies `TrustEntry::Server` cleared, epoch rotated, and server removed from members.
  3. Add `server` to `e2e/smoke.txt` if hermetic runtime < 30 s (or keep as standalone periodic `run-server.sh` if it requires launching the `riftpipe server` process outside shared `vite preview` — document in `e2e/run-server.sh` header).
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh <riftboard-checkout> -- 'bash e2e/run-server.sh'` — `e2e/run-server.sh` exits `0`.
- **Commit:** `test(e2e): add browser Share board-server add, head status and revoke spec`

---

## Card 9 (`tk_f31b6da7`) — Hermetic E2E suite, security docs & cluster soak

*Repo:* `riftpipe`. *Dependencies:* Card 6 (`tk_6719228c`), Card 7 (`tk_c5b00a31`), and Card 8 (`tk_9f276394`).
*Internal parallelism:* `9.1` and `9.2` touch disjoint files and can run in parallel; `9.3` runs against the live `<tailnet>` cluster.

### Step 9.1 — Comprehensive hermetic board-server E2E test suite (`tests/server_e2e.rs`) `[Q5]` `[Q6]`
- **Worker:** `pi`
- **Tags:** `[Q5]` `[Q6]`
- **Parallelizable with:** `9.2`.
- **Files:** `tests/server_e2e.rs` (new).
- **Change:**
  1. Add `tests/server_e2e.rs` running under `deploy/ci/hermetic-net.sh` covering all 10 required end-to-end & security scenarios from `docs/server.md` §6:
     1. **Offline-host joiner catch-up:** Host seeds server, goes offline; new member wakes server and converges full tree (text, WAL, record, image, tombstones).
     2. **Offline-peer edit handoff:** Member A edits with no peer online → 10 s (shortened via env in test) debounce wakes server and pushes edit; Member A goes offline; Member B catches up from server.
     3. **Head-match skips wake:** Converged peer checks `heads/<head_id>` and skips `POST /wake` (server wake count unchanged).
     4. **Restricted post-revocation `state_box` confidentiality:** Revoked member can open `HeadOuter` (`auth_digest`, `epoch_id`) after epoch rotation, but `open_head_state` returns `None` (`updated_ms` and `state_digest` hidden).
     5. **Pre-seed link refusal & `AuthComplete` holdback:** Unseeded server returns `401` on `"link"` wake and never emits `AuthComplete` until synced from authoritative Admin/`seed_device_id`.
     6. **`no_peer` persisted `429` before `200`:** `no_peer` exit persists `last_*_wake_ms`; restarted server returns `429 Retry-After` without flushing `200 OK` or reading bundle.
     7. **`peer_addr` IP-strip & relay-allowlist SSRF guard:** Malicious `peer_addr` with private/loopback `ip_addrs` and rogue relay URL is sanitized to allowlisted relay only.
     8. **Inbox cap + `InboxOverflow` refusal of safety-code approval:** 64 requests + overflow persists `inbox_overflow`, delivers verified `MeshMsg::InboxOverflow` to returning Admin, and sets `inboxOverflow: true` in Admin `auth_state_json()`.
     9. **Concurrent `If-Match` merge:** Two concurrent writers racing bundle commit both converge via 3× CRDT-merge retry with zero lost edits.
     10. **Bundle rollback detection:** Replacing `bundles/<topic>.rpb` with an older `bundle_gen < meta.min_bundle_gen` fails closed on load.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_e2e'` — all 10 hermetic E2E scenarios pass.
- **Commit:** `test(server): add hermetic e2e suite covering sync, head check and security invariants`

### Step 9.2 — Update `SECURITY.md`, `docs/architecture.md`, `docs/planned/roadmap.md` & `PROJECT.md`
- **Worker:** `pi`
- **Parallelizable with:** `9.1`.
- **Files:** `SECURITY.md`, `docs/architecture.md`, `docs/planned/roadmap.md`, `PROJECT.md`.
- **Change:**
  1. `SECURITY.md`: add "On-demand board server (`PROTOCOL_VERSION` 9)" section covering: server as revocable `Role::Member`, `RPB1` at-rest encryption under `SERVER_STORAGE_KEY`, two-layer epoch-keyed 161-byte head object (including residual ETag-observation note), SSRF defenses (`validate_server_url`, DNS-rebinding guard, `peer_addr` IP stripping & `ALLOWED_RELAYS`), pre-seed `AuthComplete` holdback, `InboxOverflow` propagation, max-1-pod cost bound, and the explicit whole-bucket storage-rollback trust boundary.
  2. `docs/architecture.md`: add `src/server/` (`storage.rs`, `bundle.rs`, `http.rs`, `wake_loop.rs`), `core::{wake, head}`, `src/sync/wake_client.rs`, and `web/src/wake.rs` to the repo layout and crate map.
  3. `docs/planned/roadmap.md` & `PROJECT.md`: record protocol v9 and on-demand board server status.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'cargo test --doc -p riftpipe-core && grep -q "PROTOCOL_VERSION.*9" SECURITY.md'` — doc checks and references valid.
- **Commit:** `docs: document board server threat model, storage-rollback boundary and architecture`

### Step 9.3 — 24 h cluster soak script & `<tailnet>` cluster soak run `[Q7]`
- **Worker:** `pi`
- **Tags:** `[Q7]`
- **Files:** `deploy/k8s/soak.sh` (new).
- **Change:**
  1. Add `deploy/k8s/soak.sh` driving periodic real wakes, head-match no-ops, `401`/`429` probes, and idle scale-to-zero cycles against `WAKE_URL`/`HEAD_BASE_URL` for a configurable duration (`SOAK_HOURS`, default `24`), logging pass/fail metrics and asserting zero leaked pods (`<= 1` replica ceiling) and monotonic head updates.
  2. Run a 24 h soak against the `<tailnet>` cluster and attach the pass log summary to `tk_f31b6da7`.
- **Check:** `BUILDQ_TIER=low deploy/hal-check.sh -- 'bash -n deploy/k8s/soak.sh && shellcheck deploy/k8s/soak.sh'` — script syntax/lint passes, followed by 24 h live `<tailnet>` cluster soak pass log.
- **Commit:** `deploy(k8s): add 24h board-server cluster soak harness`

---

## Out of Scope

- Cloud-provider templates (Cloud Run, Fly.io, AWS Lambda + Web Adapter) — tracked separately in `tk_47eaa558`.
- Server-mediated approval of expiring `#inv1.` links (remains Admin-only in v1 under `[Q5]`).
- Storage-layer whole-bucket anti-rollback enforcement (IAM append-only policies / S3 Object Lock are operator-configured outside Rust).
- Kanban-specific code inside `riftpipe` (all kanban UI and board logic stays in `riftboard`).
