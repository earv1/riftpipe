# On-Demand Board Server — Design & Plan

**Status:** Design (card `tk_cee35d6d`, parent decisions `tk_58b734ae`). Built on protocol v8 / `t2.` creator-bound tickets (`docs/creator-bound-claims.md`).

## Goals & Locked Decisions

An on-demand board server keeps a board available when no member device is online (catching up joiners and handing off offline edits) while scaling to zero at idle:

- **One portable OCI image (`riftpipe server`, `--always-on` optional):** no cloud-provider code in Rust; platform differences live only in thin manifests/templates.
- **Trust model:** the server is a **`Role::Member`** peer (never `Admin`), revocable via `TrustEntry::Revoke` + epoch rotation. All private storage is encrypted at rest under `SERVER_STORAGE_KEY`.
- **Multi-board:** one deployment serves many boards enrolled via `ADMIN_TOKEN`.
- **Public head object:** devices fetch a small keyed, fixed-size head blob directly from storage before waking; a matching digest skips the wake.
- **Kubernetes first** (Flux GitOps, `max = 1` replica), plus Docker Compose; cloud templates follow separately (`tk_47eaa558`).
- **Wake timings (all configurable):** `10 s` edit debounce, `5 s` missing-peer delay (returning member), `0 s` host wait on an invite/share link carrying a server hint (head check still runs first), `5 s` settled grace, `60 s` hard wake cap (configurable up to `120 s`), `30 s` minimum client cooldown.

---

## 1. Wake HTTP Contract & Auth

The container binds `0.0.0.0:$PORT` (default `8080`). TLS terminates at the platform ingress/proxy.

### Endpoints

| Method & Path | Auth | Purpose |
|---|---|---|
| `GET /healthz` | None | Liveness/readiness probe (`200 ok\n`). |
| `GET /info` | None | Public identity JSON: `{ protocol_version, endpoint_id, device_id, enc_pubkey, head_base_url? }`. |
| `POST /admin/boards` | `Bearer <ADMIN_TOKEN>` | Enroll a board from `{ "ticket": "<t2. or v1>" }` (body cap `16 KiB`). Decodes via `core::ticket::decode`, persists `BoardSecret` + bootstrap `EndpointAddr` in `server/boards.enc`, returns `{ topic, head_id, head_url? }`. Idempotent. |
| `DELETE /admin/boards/{topic_hex}` | `Bearer <ADMIN_TOKEN>` | Unenroll board, delete bundle and head object, return `204`. |
| `OPTIONS /wake`, `POST /wake` | Device sig or link MAC | Held-open wake & sync session (body cap `4 KiB`). |

- **Admin auth:** `ADMIN_TOKEN` (≥ 32 random bytes, env var, never synced to any board or logged) compared in constant time via BLAKE3 keyed hash. Enforce `MAX_BOARDS` (default `64`, configurable).
- **CORS:** `GET /info` and `OPTIONS`/`POST /wake` emit `Access-Control-Allow-Origin: *`, `Access-Control-Allow-Methods: GET, POST, OPTIONS`, `Access-Control-Allow-Headers: Content-Type`. No cookies (`credentials: "omit"` on browsers). Admin endpoints emit no wildcard CORS.
- **Log hygiene:** never log tickets, `BoardSecret`, `ADMIN_TOKEN`, or `SERVER_STORAGE_KEY`; identify boards by 8-hex topic fingerprint only (`SECURITY.md`).

### `POST /wake` Request & Auth

```json
{
  "topic": "<64-hex>",
  "ts": 1766000000,
  "nonce": "<32-hex (16 bytes)>",
  "peer_addr": "<base64url(postcard(EndpointAddr))>",
  "reason": "edit | catchup | invite",
  "auth": { "type": "device", "device_id": "<64-hex>", "sig": "<128-hex>" }
       |  { "type": "link",   "mac": "<64-hex>" }
}
```

Canonical signed/MAC'd message (`core::wake::wake_signing_bytes`):
`postcard::to_allocvec(&("riftpipe-wake-v1", topic, server_endpoint_id, ts, nonce, &peer_addr_bytes, reason_u8))`
(`reason_u8`: `0 = edit`, `1 = catchup`, `2 = invite`). Binding `server_endpoint_id` prevents a tampered `ServerHint` from relaying a captured token to the real server; binding `peer_addr` prevents dial redirection.

Verification order (**strictly before loading the board bundle or starting iroh**):
1. Look up `topic` in the cached enrolled-board map (`server/boards.enc`). Unknown `topic` → `401` (identical error for all auth failures to prevent topic probing).
2. Check `|now_secs - ts| <= 60` and reject `(topic, nonce)` seen in an in-memory 120 s bounded replay cache (4096 entries) → `401`.
3. Verify `auth` (<1 ms):
   - **`"type": "device"`:** verify Ed25519 signature via `core::identity::verify` AND check `device_id` is authorized in the board's cached `TrustLog`. (Clients only send `"device"` when the server came from an authenticated `TrustEntry::Server`, never from an untrusted `ServerHint`. A newly granted device not yet in the server's cached `TrustLog` falls back to `"link"` on its first wake.)
   - **`"type": "link"`:** constant-time verify `blake3::keyed_hash(&board.wake_key(), &msg) == mac`, using `BoardSecret::wake_key()` (`v1`/`v2` domain-separated in `core/src/crypto.rs`).

### Rate Limits, Coalescing & Cost Ceiling

| Caller / Board mode | Per-caller limit | Per-board limit | Action |
|---|---|---|---|
| Authorized Member (`"device"`) | `1 / 30 s` per `device_id` | `1 / 30 s` | Full sync; coalesced if board session active. |
| Link-holder on Open / `LinkEditor` / `LinkViewer` | `1 / 30 s` (`1 / 5 min` if `reason == "invite"`) per `EndpointId` | `1 / 30 s` | Full sync (read-only enforced on `LinkViewer`). |
| Unapproved link-holder on `Restricted` | `1 / 5 min` per `EndpointId` | `1 / 5 min` | Pull `TrustLog`/`AuthComplete`, deposit `JoinRequest` only (no `MeshMsg::Sealed` access). |
| Bad auth / unknown topic | — | — | `401` in <1 ms, no bundle read, no iroh. |

- **Coalescing:** if a wake session for `topic` is already running, additional valid callers attach to it (up to 16 callers/board): the server immediately dials the new `peer_addr` and shares the settle/grace timer (bounded by the session's `60 s` cap). Global cap: `4` concurrent board sessions per pod (`429 Retry-After: 15` above cap).
- **Cold-start persistence:** `last_member_wake_ms` and `last_link_wake_ms` are persisted inside the board bundle so a scale-to-zero cycle cannot reset the `5 min` Restricted link-holder throttle. Checked immediately after bundle load, before booting iroh (`429` + `Retry-After` if within cooldown). Note: a captured token can still only be replayed within its `60 s` timestamp window across a cold restart, bounded by this persisted cooldown.
- **Hard billing ceiling:** `max = 1` replica/instance + `60 s` per-wake cap + <1 ms `401` reject.

### Held-Open Streaming Wake Lifecycle

Request-based serverless runtimes (KEDA HTTP, Knative, Cloud Run, Lambda) keep CPU alive only while an HTTP request is active. Therefore `POST /wake` holds the response open:
1. After auth & quota pass, immediately flush HTTP `200 OK` headers (`Content-Type: application/x-ndjson`, `Cache-Control: no-store`, `X-Accel-Buffering: no`) and `{"status":"waking"}\n`.
2. Load bundle (or join active session), boot relay-only `MeshConn` (`RIFTPIPE_PORTMAPPER=off`, outbound TCP 443 to configured/n0 relay), inject caller's `peer_addr` into `MeshAddressLookup`, and dial `peer_addr.id` directly (no DNS/pkarr wait).
3. Stream `{"status":"syncing"}\n` every `5 s` as a proxy keepalive.
4. If no neighbor connects within `15 s`, close with `{"status":"no_peer","saved":false}\n`.
5. **Settle:** once every connected neighbor is `confirmed` in `AntiEntropy` (or, for an unapproved Restricted caller, `AuthComplete` was sent and no new `JoinRequest` arrived for `5 s`) AND `Syncer` generation, `TrustLog`, `EpochBook`, and `pending_requests` have been quiet for the **`5 s` grace window** — or the **`60 s` hard cap** hits — flush bundle + head object (only if state or Restricted `last_link_wake_ms` changed), tear down `MeshConn`, write `{"status":"settled"|"timeout","head":"<64-hex>","saved":bool}\n`, and close.
6. **Offline `JoinRequest` durability:** on a `Restricted` board, verified `MeshMsg::Request(JoinRequest)` entries deposited while no Admin is online are persisted in the bundle (capped at `REQUEST_INBOX_CAP = 64`, 7-day TTL) and re-broadcast whenever an Admin connects on a later wake.

---

## 2. Public Head Object

To skip unneeded wakes, the server writes a small public head object directly to public-read object storage (`HEAD_BASE_URL`) after each bundle save. Devices fetch it via plain HTTPS `GET` **without hitting the wake URL or waking the pod**.

### Key Derivation & Wire Format

From `hk = board_secret.head_key()` (already in `core/src/crypto.rs`, `v1`/`v2` separated):
- **Object name (`head_id`):** `blake3::derive_key("riftpipe head object name v1", &hk)` → 64 lowercase hex chars at `{head_base_url}/{head_id_hex}`.
- **State digest key (`head_mac_key`):** `blake3::derive_key("riftpipe head digest key v1", &hk)`.
- **Envelope key (`head_aead_key`):** `blake3::derive_key("riftpipe head aead v1", &hk)`.

Plaintext `HeadRecord` (fixed **73 bytes**, big-endian):
`version: u8 (1) || state_digest: [u8; 32] || auth_digest: [u8; 32] || updated_ms: u64`.

Stored blob (fixed **113 bytes**):
`nonce (24 B random) || XChaCha20-Poly1305(key = head_aead_key, nonce, aad = head_id_bytes, plaintext = HeadRecord)`.

- **Privacy:** outsiders see only an opaque 64-hex name and 113 random-looking bytes (even `updated_ms` and file counts are hidden). Binding `head_id` as AAD prevents swapping head objects between boards.
- **HTTP headers:** PUT with `Content-Type: application/octet-stream`, `Cache-Control: no-store`. Public bucket/ingress allows `GET`/`HEAD` only (no listing) with `Access-Control-Allow-Origin: *`. Clients may send `If-None-Match` for `304`.

### Canonical State Coverage (`core::head`)

Per-device noise (peer books, local `.device`/`.riftpipe-host*`, recovery drafts, dot-paths) is excluded so converged peers compute identical bytes. Canonical `postcard` inputs, all sorted deterministically by path/id:
- **`auth_digest` (`keyed_hash(head_mac_key, ...)`):**
  1. Sorted `entry_id(e)` of all **applied** entries in `TrustLog` (pending unverified entries excluded).
  2. Sorted `announce_id(a)` (`blake3(a.sig)`) of all **accepted** `EpochAnnounce`s.
- **`state_digest` (`keyed_hash(head_mac_key, ...)`):** includes `auth_digest` plus:
  1. Text docs (`*.md`): `(path, origin, sorted version_vector)`.
  2. WALs (`*.wal`): `(path, sorted [(writer, watermark, prefix_hash)])` (same as `Syncer::hello`).
  3. LWW files: `(path, version, blake3(bytes))`.
  4. Records (`row.toml`): `(path, record::digest(r))`.
  5. Images (`*.png`): `(path, canonical ImageSv bytes)` (covered here even though images ride `StratAdvert`, not `Hello`).
  6. Tombstones (`tombs`): `(path, sorted deletion_ids, version)`.

### Device-Side Compare Rules

1. **Before any wake** (edit debounce `10 s`, missing-peer `5 s`, or immediate `0 s` invite/share link with server hint): if `head_base_url` is set, `GET {head_base_url}/{head_id}` (no redirects, `credentials: "omit"`), decrypt and verify `version == 1`.
2. **Normal member / open-board peer:**
   - `head.state_digest == local_state_digest` → server already has everything we have and nothing we lack → **skip wake** (and update UI "last synced" from `head.updated_ms`).
   - Mismatch or `404` → **wake server** (`reason`: `"edit"` if dirty local state, `"invite"` on fresh link open, else `"catchup"`).
3. **View-only (`LinkViewer`):** `local_state_digest` reflects only admitted `Syncer` state (never rejected local scratch), so viewers only wake when behind the server.
4. **Unapproved Restricted joiner:** first open has empty `TrustLog` (or no sent `JoinRequest`) → mismatch → immediate `"invite"` wake to fetch `TrustLog` and deposit `JoinRequest`. On subsequent checks while `Admit::Pending`, compare `head.auth_digest == local_auth_digest`: if equal, no new grant/epoch has landed → **skip wake**.
5. **Head GET failure** (5xx/network) or `head_base_url == None`: fall back to normal wake rules (still subject to cooldown); log a warning on AEAD tag failure.

---

## 3. Bundle Format & Encryption at Rest

### Storage Adapter (`src/server/storage.rs`)

One async `Storage` trait (`get`, `put_if_match`, `put_if_absent`, `put_public`, `delete`) with two backends:
- **S3-compatible** (AWS S3, MinIO, GCS XML/HMAC, R2): SigV4 HTTP client (`S3_ENDPOINT`, `S3_BUCKET`, `S3_REGION`, `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`, `S3_PATH_STYLE`, optional `HEAD_S3_BUCKET` / `S3_PREFIX`). Bucket policy keeps `server/*` and `bundles/*` strictly private and allows public `s3:GetObject` on `heads/*` only.
- **Local `DATA_DIR`** (PVC, Docker volume, unit tests): atomic tmp + `fsync` + `rename` under an advisory file lock emulating ETag/`If-Match`.

### Object Layout

| Object | Visibility | Contents |
|---|---|---|
| `server/identity.enc` | Private | Server's persistent `DeviceKey` seed, iroh `SecretKey` seed, and X25519 `ClientEncKey` seed. Created once on first boot with `If-None-Match: *` (on `412`, re-GET winner's identity). |
| `server/boards.enc` | Private | Enrolled board registry (`topic -> { board, host_addr, enrolled_ms }`). Mutated only by `/admin/boards`, so board wakes never contend across boards. |
| `bundles/<topic_hex>.rpb` | Private | Single zstd-compressed, encrypted state bundle per board. |
| `heads/<head_id_hex>` | Public RO | 113-byte AEAD-sealed `HeadRecord` (§2). |

### Bundle Payload & At-Rest Sealing

Plaintext `BoardBundleV1` (postcard → zstd level 3):
```rust
struct BoardBundleV1 {
    format: u32,                     // 1
    topic: [u8; 32],
    board: BoardSecret,
    last_member_wake_ms: u64,
    last_link_wake_ms: u64,
    durable_paths: Vec<DurablePath>, // Syncer durable records (text oplogs, LWW/WAL/image/record/tomb meta)
    files: Vec<(String, Vec<u8>)>,   // materialized non-text bytes needed by Syncer::restore
    trust: Vec<TrustEntry>,          // re-verified on load with BoardBinding::from_secret(&board)
    epochs: Vec<EpochAnnounce>,      // re-opened on load with server's ClientEncKey
    pending_requests: Vec<JoinRequest>, // capped at 64, 7-day TTL
    peers: Vec<u8>,                  // persisted PeerBook
}
```

- **At-rest encryption:** `SERVER_STORAGE_KEY` (32 bytes, hex or base64url) is **mandatory**; the server fails closed at startup if unset. Per-object subkey: `obj_key = blake3::keyed_hash(&root_key, &postcard(("riftpipe-server-storage-v1", object_name)))`.
- **Envelope (`RPB1`):** `b"RPB1" || nonce (24 B random) || XChaCha20-Poly1305(key = obj_key, nonce, aad = b"RPB1" || object_name, plaintext = zstd(postcard(body)))`. Binding `object_name` in both key and AAD prevents cross-board object swapping. Optional `SERVER_STORAGE_KEY_PREV` supports zero-downtime key rotation (fallback on read, re-encrypt under primary on write).
- **Bomb guards:** cap compressed bundle download at `64 MiB` and zstd streaming decode at `256 MiB`.
- **Optimistic concurrency (`If-Match`):** save issues `PUT` with `If-Match: <loaded_etag>` (or `If-None-Match: *` on first write). On `412`, re-GET the remote bundle, CRDT-merge `Syncer`, `TrustLog`, `EpochBook`, `pending_requests`, and `max(last_*_wake_ms)`, re-seal, and retry up to `3` times. Write `heads/<head_id>` only after the bundle `PUT` succeeds.

---

## 4. `TrustEntry::Server` & Link Server Hint (`TicketV2`)

### `TrustEntry::Server` (wire index 7, `PROTOCOL_VERSION` 8 → 9)

Appended to `TrustEntry` after `BoundGenesis` (index 6, v8), following `TrustEntry::Access`'s LWW-by-Admin pattern:

```rust
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ServerSpec {
    pub wake_url: String,              // https://... (≤ 256 B)
    pub head_base_url: Option<String>, // https://... (≤ 256 B)
    pub endpoint_id: [u8; 32],         // server's iroh EndpointId
    pub device_id: DeviceId,           // server's Ed25519 DeviceId (Role::Member)
}

// TrustEntry variant index 7 (APPENDED, PROTOCOL_VERSION = 9):
TrustEntry::Server {
    server: Option<ServerSpec>,        // Some = set/replace; None = remove server
    clock: u64,                        // TrustLog::next_server_clock() (u64::MAX rejected)
    by: DeviceId,                      // must be a current Admin
    nonce: [u8; 16],
    sig: Vec<u8>,                      // Ed25519 over ("riftpipe-server-v1", board, &server, clock, by, nonce)
}
```

- **Replay & removal safety:** signature binds `board` (`[u8; 32]` topic) to stop cross-board replay. `TrustLog::server()` returns the winning entry by `(clock, by, nonce)` among signers who are **currently Admin**, returning `None` if the winner is `None` **or** if `spec.device_id` has been revoked. Pending buffer capped at `MAX_PENDING_SERVER = 64`.
- **Add / revoke flow:** adding a server appends `TrustEntry::Grant(device_id, Role::Member)`, wraps the current epoch key to `enc_pubkey`, and appends `TrustEntry::Server { server: Some(spec), .. }`. Removing a server appends `TrustEntry::Revoke(device_id)`, rotates the epoch key, and appends `TrustEntry::Server { server: None, .. }`.
- **URL validation & SSRF guard:** `wake_url` and `head_base_url` must be ASCII, ≤ 256 bytes, scheme `https://` (loopback `http://127.0.0.1` / `http://localhost` / `http://[::1]` allowed only under an explicit dev/test flag), no userinfo (`@`), query, or fragment. Clients disable HTTP redirects (`redirect: "error"`) on both `GET head` and `POST /wake`.
- **Wire compat:** v8 peers fail to decode `TrustEntry` index 7 in `MeshMsg::Trust` and skip that frame cleanly while continuing normal sync. Pin index 7 and `PROTOCOL_VERSION = 9` in `core/src/sync.rs` `wire_compat` tests.

### Link Server Hint (`TicketV2` TLV tag `1`)

Uses `EXT_SERVER_HINT: u8 = 1` already reserved in `core/src/ticket.rs`:
```rust
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ServerHint {
    pub wake_url: String,
    pub head_base_url: Option<String>,
    pub endpoint_id: [u8; 32],
}
```
- **Encoding:** `core::ticket::encode` already keeps legacy extension-free links as bare hex and emits `t2.<b64url>` whenever `CreatorBound` or `exts` is non-empty (so legacy v1 boards adding a server upgrade to `t2.` with `BoardSecret::Legacy` + tag `1`). Decode uses `postcard::take_from_bytes` (no trailing bytes) + URL validation; unknown tags remain ignored.
- **Precedence:** on a **claimed** board, `TrustLog::server()` always overrides `ServerHint` (including `None` suppressing a stale hint). Before `TrustLog` arrives (or on an unclaimed board), `ServerHint` is used with `"type": "link"` auth only (never `"device"`), and `server_endpoint_id` is bound into the MAC and verified by iroh QUIC TLS.
- **Expiring invites (`#inv1.`):** unchanged in v1 (`docs/creator-bound-claims.md` §5). An `#inv1.` link deliberately omits `BoardSecret` and requires an online `Admin` to approve; the server is a `Member` and cannot approve `#inv1.` requests. Decision 5's immediate wake applies to board share/invite links (`t2.`) carrying `ServerHint`.

---

## 5. Kubernetes Scale-to-Zero: Choice & Rationale

**Choice: KEDA + KEDA HTTP Add-on** (over Knative Serving).

| Criterion | KEDA + KEDA HTTP Add-on (**chosen**) | Knative Serving |
|---|---|---|
| Cluster networking | Works behind **any existing Ingress / Gateway / Tunnel** — just route to `keda-add-ons-http-interceptor-proxy`. | Requires installing Knative's own networking layer (Kourier / Contour / Istio) alongside existing Ingress. |
| Manifest universality | App stays a **standard `Deployment` + `Service`**; `HTTPScaledObject` is one additive CRD (`min: 0, max: 1`). Dropping KEDA runs `--always-on` unchanged. | Requires Knative `Service` CRD; cannot apply to a plain cluster without Knative installed. |
| Footprint (home/single-node k8s) | Small (~120 MiB RAM across KEDA + HTTP add-on). | Heavier (~350–600 MiB RAM for Serving + Kourier). |
| Held-open `POST /wake` | Interceptor buffers during 0→1 cold start and streams chunks cleanly once headers flush. | Native activator + queue-proxy (v1 GA, mature). |

**Trade-off & mitigation:** KEDA HTTP Add-on's `HTTPScaledObject` is `http.keda.sh/v1alpha1` (beta), whereas Knative Serving is `v1` GA. We mitigate its main streaming pitfall by design: `POST /wake` flushes `200 OK` headers immediately after auth (<50 ms) with `X-Accel-Buffering: no` and sends `5 s` NDJSON keepalives, while setting `scaledownPeriod: 60`, `replicas: { min: 0, max: 1 }`, and `timeouts.responseHeader: 20s` (covering pod cold start). Because the container only exposes HTTP on `$PORT` + `/healthz`, swapping to Knative Serving or Cloud Run later requires zero Rust changes.

**Reference k8s topology (generic package + Flux GitOps):**
- `Deployment` (`riftpipe server`, `replicas: 0` managed by KEDA, `RIFTPIPE_PORTMAPPER=off`, `SERVER_STORAGE_KEY` & `ADMIN_TOKEN` from k8s `Secret`, `terminationGracePeriodSeconds: 90` so an active 60 s wake flushes cleanly on SIGTERM).
- `Service` + `HTTPScaledObject` (`min: 0, max: 1`, `scaledownPeriod: 60`).
- Storage: S3/MinIO (recommended; public-read `heads/*` routed via separate Ingress path directly to MinIO, bypassing the KEDA interceptor) or PVC (`DATA_DIR`, single-node `ReadWriteOnce`).

---

## 6. Numbered Plan for Cards 2–9

Execution order: `2 → (3, 5) → 4 → 6 → 7 → 8 → 9` (one riftpipe worker at a time; gate on hal; Gemini review before merge for protocol/crypto/auth changes).

1. **Card 2 (`tk_1d3998da`) — Core additions (`riftpipe-core`)**
   - **Files:** `core/src/identity.rs`, `core/src/ticket.rs`, `core/src/sync.rs`, `core/src/wake.rs` (new), `core/src/head.rs` (new), `core/src/lib.rs`.
   - **Change:** Append `TrustEntry::Server` (index 7, `ServerSpec`, `next_server_clock`, `TrustLog::server()`, URL validation) and bump `PROTOCOL_VERSION` 8 → 9 with `wire_compat` pins; add `ServerHint` encode/decode on `EXT_SERVER_HINT = 1`; add `core::wake` (sign/verify Ed25519 + `BoardSecret::wake_key()` MAC, `ts ±60 s`, replay window helper); add `core::head` (`head_id`, canonical `state_digest`/`auth_digest`, 113-byte AEAD `HeadRecord` seal/open).
   - **Check:** `deploy/hal-check.sh -- 'cargo nextest run -p riftpipe-core'` (wire-compat v8-skip, URL validation, wake/head round-trip & cross-board replay rejection).
   - **Commit:** `core: add TrustEntry::Server, ServerHint, wake auth and head digest (tk_1d3998da)`.

2. **Card 3 (`tk_4336872e`) — Storage adapter + at-rest bundle & head**
   - **Files:** `Cargo.toml`, `src/server/mod.rs` (new), `src/server/storage.rs` (new), `src/server/bundle.rs` (new), `src/lib.rs`, `tests/server_storage.rs` (new).
   - **Change:** Add `Storage` trait with S3 SigV4 (`reqwest`/`hmac` or minimal SigV4) and local `DATA_DIR` backends; `BoardBundleV1` zstd pack/unpack + `RPB1` XChaCha20-Poly1305 sealing under `SERVER_STORAGE_KEY` (+ `_PREV` rotation, size caps); `If-Match` optimistic PUT with CRDT-merge retry (3×); atomic `server/identity.enc` init; public `heads/<head_id>` PUT (`Cache-Control: no-store`).
   - **Check:** `deploy/hal-check.sh -- 'cargo nextest run --test server_storage'` (against ephemeral MinIO container + `DATA_DIR`: seal/unseal, wrong-key/swap reject, `If-Match` concurrent merge, head write).
   - **Commit:** `server: add encrypted bundle storage adapter and public head writer (tk_4336872e)`.

3. **Card 5 (`tk_51bd6169`) — Portable OCI image & GHCR publish** *(can run in parallel with Card 3 once Card 2 merges)*
   - **Files:** `deploy/server.Dockerfile` (new), `.github/workflows/release.yml`, `.dockerignore`.
   - **Change:** Multi-arch (`linux/amd64`, `linux/arm64`) slim Debian image running `riftpipe server` with `RIFTPIPE_PORTMAPPER=off`, non-root user, `ca-certificates`, `PORT=8080`; add `publish-server-image` job to `release.yml` on GitHub-hosted runners pushing `ghcr.io/<owner>/riftpipe-server:<tag>` + `:latest` on `v*` tags (using Linux artifacts built by `build-linux`).
   - **Check:** Trigger PR workflow run verifying multi-arch `docker build` of `deploy/server.Dockerfile` succeeds on GitHub-hosted runner (no push on PR).
   - **Commit:** `deploy: add multi-arch server Dockerfile and GHCR release job (tk_51bd6169)`.

4. **Card 4 (`tk_cee281b1`) — `riftpipe server` subcommand & multi-board wake loop**
   - **Files:** `src/server/http.rs` (new), `src/server/wake_loop.rs` (new), `src/server/mod.rs`, `src/main.rs`, `src/sync/mesh.rs`, `src/sync/tree.rs`, `tests/server_wake.rs` (new).
   - **Change:** Wire `riftpipe server [--always-on]`: `GET /healthz`, `GET /info`, `POST/DELETE /admin/boards`, held-open streaming `POST /wake` (auth/replay/CORS before I/O, per-caller + per-board persisted cooldowns, coalescing up to 16 callers, relay-only `MeshConn` dialing `peer_addr`, `AntiEntropy` settle + 5 s grace + 60 s cap, persisted `JoinRequest` replay to Admins, graceful SIGTERM flush).
   - **Check:** `deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_wake'` (device/link auth, `401`/`429`, settle & flush, `--always-on`).
   - **Commit:** `server: implement multi-board riftpipe server and held-open wake loop (tk_cee281b1)`.

5. **Card 6 (`tk_6719228c`) — Client wake trigger (native + web), head check first**
   - **Files:** `src/sync/wake_client.rs` (new), `src/sync/mesh.rs`, `src/boards/cmd.rs`, `src/main.rs`, `web/src/wake.rs` (new), `web/src/gossip.rs`, `web/src/tree_sync.rs`, `web/src/lib.rs`, `tests/server_wake.rs`.
   - **Change:** Resolve active server (`TrustLog::server()` over `ServerHint`); implement `GET head` check (`state_digest`, or `auth_digest` when `Admit::Pending`) before waking; trigger wake on 10 s un-acked edit, 5 s missing peer, or 0 s on fresh share link carrying `ServerHint`; 30 s cooldown + exponential backoff (`30 s → 60 s → 5 min`) on `429`/`5xx`; no redirects; expose `serverStatus` / `addServer` / `removeServer` bindings in `riftpipe-web` and `riftpipe server add|remove` in CLI.
   - **Check:** `deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_wake && web/test-headless.sh'`.
   - **Commit:** `sync: add head-checked client wake triggers for native and web (tk_6719228c)`.

6. **Card 7 (`tk_c5b00a31`) — Kubernetes scale-to-zero package, Flux deploy & Docker Compose**
   - **Files:** `deploy/k8s/kustomization.yaml` (new), `deploy/k8s/deployment.yaml` (new), `deploy/k8s/service.yaml` (new), `deploy/k8s/httpscaledobject.yaml` (new), `deploy/k8s/README.md` (new), `deploy/docker-compose.server.yml` (new); plus Flux manifests in the homeserver GitOps repo.
   - **Change:** Add generic Kustomize package (`Deployment` + `Service` + KEDA `HTTPScaledObject` with `min: 0, max: 1`, `scaledownPeriod: 60`, `terminationGracePeriodSeconds: 90`, MinIO/S3 public `heads/*` route + PVC overlay); add `deploy/docker-compose.server.yml` (with MinIO); deploy via Flux GitOps on `<tailnet>` cluster pulling from GHCR.
   - **Check:** `kubectl kustomize deploy/k8s | kubectl apply --dry-run=client -f -` plus live smoke on `<tailnet>` cluster: cold `POST /wake` scales 0 → 1, syncs a test board, writes head, scales back to 0 after 60 s.
   - **Commit:** `deploy: add KEDA scale-to-zero k8s manifests and Docker Compose (tk_c5b00a31)`.

7. **Card 8 (`tk_9f276394`) — `riftboard` Share → Add server, status & revoke** *(in `riftboard` repo)*
   - **Files:** `riftboard` repo (Share dialog UI, server enrollment/head-status helper, `riftpipe-web` sync bridge, and Playwright e2e spec).
   - **Change:** Add "Add server" UI (paste `WAKE_URL` + `ADMIN_TOKEN`, saved locally for reuse), enroll board via `POST /admin/boards`, auto-grant `Role::Member`, wrap epoch, append `TrustEntry::Server`, fire initial seed wake; display "Server synced <relative time>" from `HeadRecord.updated_ms` without waking; add "Remove server" flow (revoke + epoch rotation + `TrustEntry::Server { server: None }` + `DELETE /admin/boards/{topic}`).
   - **Check:** `riftboard` Playwright e2e (`server.spec`) covering add, status badge from head object, and revoke + epoch rotation.
   - **Commit:** `feat(share): add board server setup, head status and revoke (tk_9f276394)`.

8. **Card 9 (`tk_f31b6da7`) — Hermetic E2E suite & cluster soak**
   - **Files:** `tests/server_e2e.rs` (new), `SECURITY.md`, `docs/architecture.md`, `docs/planned/roadmap.md`, `PROJECT.md`.
   - **Change:** Add hermetic E2E suite covering all 6 scenarios (offline-host joiner immediate catch-up, offline-peer edit handoff, head-match skips wake, concurrent wakes merge via `If-Match`, bad token `401` + burst `429`, Restricted unapproved link-holder `1 / 5 min` persisted throttle + offline `JoinRequest` delivery to returning Admin); run 24 h soak against the `<tailnet>` cluster; update `SECURITY.md` and tracking docs.
   - **Check:** `deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_e2e'` + soak pass log on `<tailnet>` cluster.
   - **Commit:** `test: add hermetic board-server e2e scenarios and update security docs (tk_f31b6da7)`.

---

## Open Owner Questions (with Recommended Defaults)

1. **Expiring `#inv1.` invites:** keep `#inv1.` admin-mediated (no server hint in v1) and apply immediate wake + head check only to `t2.` share links carrying `ServerHint`? *(Default: yes — server is a `Member`, not an `Admin`, so it cannot approve `#inv1.` requests.)*
2. **Public head hosting on k8s:** serve `heads/*` from public-read MinIO/S3 bypassing KEDA (vs. a tiny static sidecar on a PVC)? *(Default: public-read `heads/*` prefix on MinIO/S3.)*
3. **Scale-to-zero controller on cluster:** install KEDA + KEDA HTTP Add-on via Flux (vs. Knative Serving if already present on the cluster)? *(Default: KEDA + KEDA HTTP Add-on.)*
