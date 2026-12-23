# On-Demand Board Server — Design & Plan

**Status:** Design (card `tk_cee35d6d`, parent decisions `tk_58b734ae`). Built on protocol v8 / `t2.` creator-bound tickets (`docs/creator-bound-claims.md`).

## Goals & Locked Decisions

An on-demand board server keeps a board available when no member device is online (catching up joiners and handing off offline edits) while scaling to zero at idle:

- **One portable OCI image (`riftpipe server`, `--always-on` optional):** no cloud-provider code in Rust; platform differences live only in thin manifests/templates.
- **Trust model:** the server is a **`Role::Member`** peer (never `Admin`), revocable via `TrustEntry::Revoke` + epoch rotation. All private storage is encrypted at rest under `SERVER_STORAGE_KEY`.
- **Multi-board:** one deployment serves many boards enrolled via `ADMIN_TOKEN`.
- **Public head object:** devices fetch a small keyed, fixed-size head blob directly from storage before waking; a matching digest skips the wake.
- **Deploy templates** (all using `ghcr.io/earv1/riftpipe-server`, zero provider code in Rust):
  - Kubernetes scale-to-zero (KEDA HTTP Add-on, `max = 1`): [`deploy/k8s/`](../deploy/k8s/README.md)
  - Docker Compose (plain host / VPS with MinIO): [`earv1/riftpipe-cli/deploy/docker-compose.server.yml`](https://github.com/earv1/riftpipe-cli/blob/main/deploy/docker-compose.server.yml)
  - Google Cloud Run (`minScale: 0`, `maxScale: 1` + budget guard): [`deploy/cloud-run/`](../deploy/cloud-run/README.md)
  - AWS Lambda (Lambda Web Adapter `RESPONSE_STREAM`, ECR mirror script, SAM + AWS Budgets guard): [`deploy/lambda/`](../deploy/lambda/README.md)
  - Fly.io Machines (`auto_stop_machines = "stop"`, single machine + spend guard): [`deploy/fly/`](../deploy/fly/README.md)
- **Wake timings (all configurable):** `10 s` edit debounce, `5 s` missing-peer delay (returning member), `0 s` host wait on an invite/share link carrying a server hint (head check still runs first), `5 s` settled grace, `60 s` hard wake cap (configurable up to `120 s`), `30 s` minimum client cooldown.

---

## 1. Wake HTTP Contract & Auth

The container binds `0.0.0.0:$PORT` (default `8080`). TLS terminates at the platform ingress/proxy.

### Endpoints

| Method & Path | Auth | Purpose |
|---|---|---|
| `GET /healthz` | Internal (kubelet only) | Liveness/readiness probe (`200 ok\n`) on pod port only; **never** routed through public Ingress or KEDA `HTTPScaledObject`. |
| `GET /info` | None (ingress rate-limited) | Public identity JSON: `{ protocol_version, endpoint_id, device_id, enc_pubkey, head_base_url? }`. |
| `POST /admin/boards` | `Bearer <ADMIN_TOKEN>` | Enroll a board from `{ "ticket": "<t2. or v1>", "claimed": bool, "trust_entries"?: [...], "seed_device_id"?: "<64-hex>" }` (body cap `64 KiB`). Decodes via `core::ticket::decode`, verifies any `trust_entries` against `BoardBinding`, persists registry + initial `meta/<topic_hex>.rpm` (`claimed`, `auth_caught_up = false`), returns `{ topic, head_id, head_url? }`. Idempotent. |
| `DELETE /admin/boards/{topic_hex}` | `Bearer <ADMIN_TOKEN>` | Unenroll board, delete metadata, bundle, and head object, return `204`. |
| `OPTIONS /wake`, `POST /wake` | Device sig or link MAC (ingress rate-limited) | Held-open wake & sync session (body cap `4 KiB`). |

- **Admin auth:** `ADMIN_TOKEN` (≥ 32 random bytes, env var, never synced to any board or logged) compared in constant time via BLAKE3 keyed hash. Enforce `MAX_BOARDS` (default `64`, configurable).
- **CORS:** `GET /info` and `OPTIONS`/`POST /wake` emit `Access-Control-Allow-Origin: *`, `Access-Control-Allow-Methods: GET, POST, OPTIONS`, `Access-Control-Allow-Headers: Content-Type`. No cookies (`credentials: "omit"` on browsers). Admin endpoints never emit wildcard CORS; when `ADMIN_CORS_ORIGINS` is configured (or loopback `http://` origins under `ALLOW_DEV_URLS=1`), `/admin/*` echoes the exact allowlisted `Origin` with `Vary: Origin` and `Access-Control-Allow-Headers: Authorization, Content-Type` so browser admin UIs (such as `riftboard`'s Share → Add server) can enroll and unenroll boards.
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

Verification & admission order (**strictly before flushing `200 OK`, loading the 64 MiB bundle, or starting iroh**):
1. Look up `topic` in the cached enrolled-board map (`server/boards.enc`). Unknown `topic` → `401` (identical error for all auth failures to prevent topic probing).
2. Check `|now_secs - ts| <= 60` and reject `(topic, nonce)` if `WakeReplayCache::contains` finds it in the in-memory 120 s replay cache (4096-entry cap) → `401`.
3. Verify cryptographic proof (<1 ms, zero storage I/O): for `"device"`, verify Ed25519 signature via `core::identity::verify` against `device_id`; for `"link"`, constant-time verify `blake3::keyed_hash(&board.wake_key(), &msg) == mac` (`BoardSecret::wake_key()`, `v1`/`v2` separated). Only after proof verification succeeds, call `WakeReplayCache::insert` (which fails closed at 4096 unexpired entries without evicting unexpired entries). Fail → `401`.
4. Load (or read from warm cache) the small per-board auth/cooldown metadata **`meta/<topic_hex>.rpm`** (§3, ≤ 256 KiB, re-verifying `TrustEntry`s on cold load) and enforce authorization + pre-seed gate:
   - **Pre-seed window (`!meta.auth_caught_up`):** refuse all `"type": "link"` wakes (`401`) until `TrustLog` has synced from an authoritative peer. Accept only `"type": "device"` from an Admin in `meta.trust` (for `claimed: true`, where `POST /admin/boards` requires verified initial `trust_entries`) or `meta.seed_device_id` (for `claimed: false`).
   - **Post-seed (`meta.auth_caught_up == true`):** `"type": "device"` requires `device_id` authorized in `meta.trust` (clients only send `"device"` for an authenticated `TrustEntry::Server` or during Admin enrollment, never for an untrusted `ServerHint`; newly granted devices not yet in `meta.trust` fall back to `"link"` on first wake); `"type": "link"` proceeds subject to board mode & cooldown.
5. **Check persisted cooldown & concurrency cap before `200 OK`:** check `meta.last_member_wake_ms` / `meta.last_link_wake_ms` (and per-caller memory window + global `4`-session cap). If within cooldown or over cap, return **`429 Too Many Requests`** with `Retry-After` immediately — never flush `200 OK` and never load the bundle.

### Rate Limits, Coalescing & Cost Ceiling

| Caller / Board mode | Per-caller limit | Per-board limit | Action |
|---|---|---|---|
| Authorized Member (`"device"`) | `1 / 30 s` per `device_id` | `1 / 30 s` | Full sync; coalesced if board session active. |
| Link-holder on Open / `LinkEditor` / `LinkViewer` | `1 / 30 s` (`1 / 5 min` if `reason == "invite"`) per `EndpointId` | `1 / 30 s` | Full sync (read-only enforced on `LinkViewer`). |
| Unapproved link-holder on `Restricted` | `1 / 5 min` per `EndpointId` | `1 / 5 min` | Pull `TrustLog`/`AuthComplete`, deposit `JoinRequest` only (no `MeshMsg::Sealed` access). |
| Bad auth / unknown topic / pre-seed link | — | — | `401` before bundle read or iroh. |

- **Edge rate-limiting (0→1 wake DoS guard):** KEDA HTTP Add-on scales `0→1` before the container can return `401`. Public endpoints that do not carry an edge-verifiable token (`POST /wake`, `GET /info`) are **rate-limited per IP at the ingress/WAF** (e.g., `10 req/min`, burst `5`), and `/healthz` is **kubelet-only** (excluded from public Ingress and `HTTPScaledObject`).
- **Coalescing:** if a wake session for `topic` is already running, additional valid callers attach to it (up to 16 callers/board): the server dials the sanitized `peer_addr` and shares the settle/grace timer (bounded by the session's `60 s` cap). Global cap: `4` concurrent board sessions per pod (`429 Retry-After: 15` above cap).
- **Persisted cooldowns (`no_peer` included):** `last_member_wake_ms` and `last_link_wake_ms` live in `meta/<topic_hex>.rpm`, are checked before `200 OK`, and are persisted on **every** wake exit — including `no_peer` — so scale-to-zero cycles cannot reset the `5 min` Restricted throttle. A captured token is still bounded to its `60 s` timestamp window and this persisted cooldown across restarts.
- **Explicit cost bound:** even under sustained unauthenticated floods that stay below per-IP ingress rate limits, `replicas: { min: 0, max: 1 }` hard-caps compute to **one small pod** (`250m` CPU / `256 MiB` RAM; zero horizontal scaling, zero S3/iroh amplification on `401`, `60 s` max per-wake cap). On self-hosted k8s this is ~$0 marginal cost; on metered clouds it caps spend at a single small instance.

### Held-Open Streaming Wake Lifecycle

Request-based serverless runtimes (KEDA HTTP, Knative, Cloud Run, Lambda) keep CPU alive only while an HTTP request is active. Therefore `POST /wake` holds the response open:
1. After auth, pre-seed gate, concurrency cap, and persisted cooldown all pass, flush HTTP `200 OK` headers (`Content-Type: application/x-ndjson`, `Cache-Control: no-store`, `X-Accel-Buffering: no`) and `{"status":"waking"}\n`.
2. Load `bundles/<topic_hex>.rpb` (checking `bundle_gen >= meta.min_bundle_gen`, §3) or join the active session. Boot relay-only `MeshConn` (`RIFTPIPE_PORTMAPPER=off`, outbound TCP 443). **SSRF sanitization on `peer_addr`:** strip **all** direct `ip_addrs` (`TransportAddr::Ip`) and filter `relay_url` against the server's configured `ALLOWED_RELAYS` allowlist (defaulting to the server's configured `RelayMap` / `n0` relays; reject non-allowlisted relays or fall back to configured relays) before inserting into `MeshAddressLookup` and dialing `peer_addr.id`.
3. **Pre-seed `AuthComplete` holdback:** while `!auth_caught_up`, suppress outgoing `MeshMsg::AuthComplete` and never fall back to `LinkEditor` on a `claimed` board. Set `auth_caught_up = true` only after syncing `TrustLog` (and `EpochAnnounce`s if Restricted) from an authoritative peer (an Admin in `TrustLog`, or the enrolled `seed_device_id` on an unclaimed board).
4. Stream `{"status":"syncing"}\n` every `5 s` as a proxy keepalive.
5. If no neighbor connects within `15 s`, persist updated `last_*_wake_ms` to `meta/<topic_hex>.rpm` (via `If-Match`) and close with `{"status":"no_peer","saved":false}\n`.
6. **Settle:** once every connected neighbor is `confirmed` in `AntiEntropy` (or, for an unapproved Restricted caller, `AuthComplete` was sent and no new `JoinRequest` arrived for `5 s`) AND `Syncer` generation, `TrustLog`, `EpochBook`, and `pending_requests` have been quiet for the **`5 s` grace window** — or the **`60 s` hard cap** hits — flush bundle (if state changed), flush `meta/<topic_hex>.rpm` (always on state change or cooldown update), and write `heads/<head_id>` (only after bundle + meta succeed). Tear down `MeshConn`, write `{"status":"settled"|"timeout","head":"<64-hex>","saved":bool}\n`, and close.
7. **Offline `JoinRequest` durability & inbox-flood defense:** on a `Restricted` board, verified `MeshMsg::Request(JoinRequest)` entries (canonical name rule enforced) are deduplicated by `DeviceId`, capped at **`4` new deposits per wake session (`1` per caller `EndpointId` per wake)**, and stored in `BoardBundleV1` (`REQUEST_INBOX_CAP = 64`, 7-day TTL). When full, new requests and re-signed renames are refused and **`inbox_overflow: bool`** is set and persisted in `BoardBundleV1` (clearing only once `pending_requests` is drained empty). Whenever an Admin connects on a later wake, the server replays `pending_requests` and, if `inbox_overflow == true`, also sends a server-signed **`MeshMsg::InboxOverflow`** (§4) so the Admin sets local `inboxOverflow` and refuses 32-bit safety-code approval (`SECURITY.md`).

---

## 2. Public Head Object

To skip unneeded wakes, the server writes a small public head object directly to public-read object storage (`HEAD_BASE_URL`) after each bundle save. Devices fetch it via plain HTTPS `GET` **without hitting the wake URL or waking the pod**.

### Key Derivation & Wire Format

From `hk = board_secret.head_key()` (`core/src/security/crypto.rs`, `v1`/`v2` separated):
- **Object name (`head_id`):** `blake3::derive_key("riftpipe head object name v1", &hk)` → 64 lowercase hex chars at `{head_base_url}/{head_id_hex}`.
- **Outer auth keys (BoardSecret-derived, readable by `Admit::Pending` joiners):**
  - `head_auth_mac_key = blake3::derive_key("riftpipe head auth digest key v1", &hk)`
  - `head_outer_aead_key = blake3::derive_key("riftpipe head aead v1", &hk)`
- **Inner state keys (epoch-keyed on `Restricted` boards):**
  - **Non-Restricted (`!mode.seals_content()`):** `epoch_id = [0u8; 8]`; `state_mac_key = blake3::derive_key("riftpipe head state digest key v1", &hk)`; `state_aead_key = blake3::derive_key("riftpipe head state aead v1", &hk)`.
  - **`Restricted` (`mode.seals_content()`):** derived from the server's **current held `EpochKey`** (`latest_held` in `EpochBook`, `epoch_id: EpochId = [u8; 8]`): `state_mac_key = blake3::derive_key("riftpipe head epoch state digest v1", &epoch_key)`; `state_aead_key = blake3::derive_key("riftpipe head epoch state aead v1", &epoch_key)`. (If no epoch key is held yet, `epoch_id = [0u8; 8]` and `state_box` is sealed under a random throwaway key so only `auth_digest` is usable.)

Two-layer fixed-size wire format (**161 bytes total**, identical size in Open and Restricted modes):
- **Inner `StatePayload` (fixed 40 B, big-endian):** `state_digest: [u8; 32] || updated_ms: u64`.
- **Inner `state_box` (fixed 80 B):** `inner_nonce (24 B random) || XChaCha20-Poly1305(key = state_aead_key, nonce = inner_nonce, aad = head_id_bytes || epoch_id || auth_digest, plaintext = StatePayload)`.
- **Outer `HeadOuter` (fixed 121 B, big-endian):** `version: u8 (1) || auth_digest: [u8; 32] || epoch_id: [u8; 8] || state_box: [u8; 80]`.
- **Stored blob (fixed 161 B):** `outer_nonce (24 B random) || XChaCha20-Poly1305(key = head_outer_aead_key, nonce = outer_nonce, aad = head_id_bytes, plaintext = HeadOuter)`.

- **Privacy & post-revocation confidentiality:** outsiders see only an opaque 64-hex name and 161 random-looking bytes. On a **`Restricted`** board after revocation + epoch rotation, a revoked member can still open `HeadOuter` (`auth_digest`, `epoch_id` — matching what it already sees in gossip `TrustLog`/`EpochAnnounce`), but **cannot decrypt `state_box`** (`updated_ms` hidden) and **cannot compute `state_mac_key`** (offline guessing against `state_digest` eliminated). *(Residual metadata note: direct polling of the public object's HTTP ETag/ciphertext bytes can still observe whether a save occurred between polls, without learning `updated_ms` or content.)* Binding `head_id_bytes` in outer AAD and `head_id_bytes || epoch_id || auth_digest` in inner AAD prevents cross-board or cross-epoch splicing.
- **HTTP headers:** PUT with `Content-Type: application/octet-stream`, `Cache-Control: no-store`. Public bucket/ingress allows `GET`/`HEAD` only (no listing) with `Access-Control-Allow-Origin: *`. Clients may send `If-None-Match` for `304`.

### Canonical State Coverage (`core::head`)

Per-device noise (peer books, local `.device`/`.riftpipe-host*`, recovery drafts, dot-paths) is excluded so converged peers compute identical bytes. Canonical `postcard` inputs, all sorted deterministically by path/id:
- **`auth_digest` (`keyed_hash(head_auth_mac_key, ...)`):**
  1. Sorted `entry_id(e)` of all **applied** entries in `TrustLog` (pending unverified entries excluded).
  2. Sorted `announce_id(a)` (`blake3(a.sig)`) of all **accepted** `EpochAnnounce`s.
- **`state_digest` (`keyed_hash(state_mac_key, ...)`):** includes `auth_digest` plus:
  1. Text docs (`*.md`): `(path, origin, sorted version_vector)`.
  2. WALs (`*.wal`): `(path, sorted [(writer, watermark, prefix_hash)])` (same as `Syncer::hello`).
  3. LWW files: `(path, version, blake3(bytes))`.
  4. Records (`row.toml`): `(path, record::digest(r))`.
  5. Images (`*.png`): `(path, canonical ImageSv bytes)` (covered here even though images ride `StratAdvert`, not `Hello`).
  6. Tombstones (`tombs`): `(path, sorted deletion_ids, version)`.

### Device-Side Compare Rules

1. **Before any wake** (edit debounce `10 s`, missing-peer `5 s`, or immediate `0 s` invite/share link with server hint): if `head_base_url` is set, `GET {head_base_url}/{head_id}` (no redirects, `credentials: "omit"`), open `HeadOuter` with `head_outer_aead_key`, and verify `version == 1`.
2. **Normal member / open-board peer:**
   - Select `state_key`: on `Restricted`, look up `epoch_id` in local `EpochBook` (must match `latest_held`); on non-Restricted, require `epoch_id == [0u8; 8]` and use `BoardSecret`-derived keys. Open `state_box`.
   - `head.auth_digest == local_auth_digest` AND `head.state_digest == local_state_digest` → server already matches local state → **skip wake** (and update UI "last synced" from `state.updated_ms`).
   - Mismatch, unknown `epoch_id`, `state_box` decrypt failure, or `404` → **wake server** (`reason`: `"edit"` if dirty local state, `"invite"` on fresh link open, else `"catchup"`).
3. **View-only (`LinkViewer`):** `local_state_digest` reflects only admitted `Syncer` state (never rejected local scratch), so viewers only wake when behind the server.
4. **Unapproved Restricted joiner (`Admit::Pending`) or revoked device:** only `HeadOuter` is opened (`state_box` is unreadable without the current `EpochKey`). First open has empty `TrustLog` (or no sent `JoinRequest`) → mismatch → immediate `"invite"` wake to fetch `TrustLog` and deposit `JoinRequest`. On subsequent checks while `Admit::Pending`, compare `head.auth_digest == local_auth_digest`: if equal, no new grant/epoch has landed → **skip wake**.
5. **Head GET failure** (5xx/network) or `head_base_url == None`: fall back to normal wake rules (still subject to cooldown); log a warning on outer AEAD tag failure.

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
| `meta/<topic_hex>.rpm` | Private | Small per-board auth/cooldown/generation metadata (`BoardMetaV1`, ≤ 256 KiB). Read **before** `200 OK`, bundle load, or iroh. |
| `bundles/<topic_hex>.rpb` | Private | Single zstd-compressed, encrypted state bundle per board (`BoardBundleV1`, ≤ 64 MiB). |
| `heads/<head_id_hex>` | Public RO | 161-byte two-layer AEAD-sealed head object (§2). |

### Metadata, Bundle Payload & At-Rest Sealing

Plaintext `BoardMetaV1` and `BoardBundleV1` (each postcard → zstd level 3, sealed under `RPB1`):
```rust
struct BoardMetaV1 {
    format: u32,                      // 1
    topic: [u8; 32],
    meta_gen: u64,                    // monotonic counter, +1 on every meta write
    min_bundle_gen: u64,              // highest committed BoardBundleV1.bundle_gen
    claimed: bool,                    // from POST /admin/boards or TrustLog genesis
    auth_caught_up: bool,             // false until TrustLog synced from authoritative peer
    seed_device_id: Option<DeviceId>, // enrolling device allowed for pre-seed wake on unclaimed board
    last_member_wake_ms: u64,
    last_link_wake_ms: u64,
    trust: Vec<TrustEntry>,           // re-verified on load with BoardBinding::from_secret(&board)
}

struct BoardBundleV1 {
    format: u32,                      // 1
    topic: [u8; 32],
    bundle_gen: u64,                  // monotonic counter, +1 on every bundle write
    board: BoardSecret,
    claimed: bool,
    auth_caught_up: bool,
    inbox_overflow: bool,             // sticky while pending_requests is non-empty after a drop
    durable_paths: Vec<DurablePath>,  // Syncer durable records (text oplogs, LWW/WAL/image/record/tomb meta)
    files: Vec<(String, Vec<u8>)>,    // materialized non-text bytes needed by Syncer::restore
    trust: Vec<TrustEntry>,           // re-verified on load with BoardBinding::from_secret(&board)
    epochs: Vec<EpochAnnounce>,       // re-opened on load with server's ClientEncKey
    pending_requests: Vec<JoinRequest>, // deduped by DeviceId, capped at 64, 7-day TTL
    peers: Vec<u8>,                   // persisted PeerBook
}
```

- **At-rest encryption:** `SERVER_STORAGE_KEY` (32 bytes, hex or base64url) is **mandatory**; the server fails closed at startup if unset. Per-object subkey: `obj_key = blake3::keyed_hash(&root_key, &postcard(("riftpipe-server-storage-v1", object_name)))`.
- **Envelope (`RPB1`):** `b"RPB1" || nonce (24 B random) || XChaCha20-Poly1305(key = obj_key, nonce, aad = b"RPB1" || object_name, plaintext = zstd(postcard(body)))`. Binding `object_name` in both key and AAD prevents cross-board object swapping. Optional `SERVER_STORAGE_KEY_PREV` supports zero-downtime key rotation (fallback on read, re-encrypt under primary on write).
- **Bomb guards:** cap compressed download at `256 KiB` for `meta/` (`1 MiB` decoded) and `64 MiB` for `bundles/` (`256 MiB` streaming zstd decode).
- **Write order & optimistic concurrency (`If-Match`):** on state save: (1) `PUT bundles/<topic_hex>.rpb` (`If-Match`, `bundle_gen + 1`), (2) `PUT meta/<topic_hex>.rpm` (`If-Match`, `meta_gen + 1`, `min_bundle_gen = max(prev, bundle_gen)`, updated `trust`, `claimed`, `auth_caught_up`, `last_*_wake_ms`), (3) `PUT heads/<head_id>`. On `no_peer` or unchanged state, step (2) runs alone to persist `last_*_wake_ms` without rewriting the bundle. On `412`, re-GET remote, CRDT-merge `Syncer`/`TrustLog`/`EpochBook`/`pending_requests` + `max(meta_gen/bundle_gen/last_*_wake_ms)` + logical OR of `claimed`/`auth_caught_up`/`inbox_overflow`, re-seal, and retry up to `3` times.
- **Monotonic generation rollback guard & storage trust boundary:** warm pods retain per-board `(high_meta_gen, high_bundle_gen)` watermarks and fail closed on any lower generation; across cold starts, bundle load requires `bundle.bundle_gen >= meta.min_bundle_gen` (recovering forward if a crash left `bundle_gen > min_bundle_gen`). **Trust boundary:** a stateless scaled-to-zero pod cannot detect a **whole-bucket snapshot rollback** where an attacker with storage write/admin access restores *both* `meta/` and `bundles/` to an older consistent snapshot while `replicas == 0`. Storage anti-rollback (IAM append-only/versioning, S3 Object Lock, or trusted operator bucket) is an explicit trust boundary matching `SECURITY.md`'s `.riftpipe-host.v2` backup-rollback model (and any returning online Member/Admin re-converges newer `Revoke`s and epoch rotations on the next sync).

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
- **URL validation & SSRF guard:** `wake_url` and `head_base_url` (in both `ServerSpec` and `ServerHint`) must be ASCII, ≤ 256 bytes, scheme `https://`, no userinfo (`@`), query, or fragment, and **reject private, loopback, link-local, and unspecified hosts/IP literals** (`localhost`, `*.localhost`, `127.0.0.0/8`, `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `169.254.0.0/16`, `0.0.0.0/8`, `::1`, `fc00::/7`, `fe80::/10`, and IPv4-mapped IPv6 equivalents) **even for `https://`** unless an explicit dev/test flag is enabled (which is also required for loopback `http://`). Native clients additionally verify resolved socket IPs against the same deny-list before connecting (DNS rebinding guard) unless the dev flag is set. All clients disable HTTP redirects (`redirect: "error"`) on both `GET head` and `POST /wake`.
- **Inbox overflow signal & wire compat (`PROTOCOL_VERSION` 8 → 9):** also append `MeshMsg::InboxOverflow { by: DeviceId, sig: Vec<u8> }` at `MeshMsg` index 12 (Ed25519 over `("riftpipe-inbox-overflow-v1", board, by)` by a current `TrustLog` member). When an Admin receives a verified `InboxOverflow`, it sets local `inboxOverflow = true` (refusing 32-bit safety-code approval). v8 peers fail to decode `TrustEntry` index 7 and `MeshMsg` index 12 and skip those frames cleanly while continuing normal sync. Pin both indexes and `PROTOCOL_VERSION = 9` in `core/src/sync.rs` `wire_compat` tests.

### Link Server Hint (`TicketV2` TLV tag `1`)

Uses `EXT_SERVER_HINT: u8 = 1` already reserved in `core/src/security/ticket.rs`:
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

**Trade-off & mitigation:** KEDA HTTP Add-on's `HTTPScaledObject` is `http.keda.sh/v1alpha1` (beta), whereas Knative Serving is `v1` GA. We mitigate its streaming pitfall by flushing `200 OK` headers immediately after auth/cooldown pass (<50 ms) with `X-Accel-Buffering: no` and `5 s` NDJSON keepalives, while setting `scaledownPeriod: 60`, `replicas: { min: 0, max: 1 }`, and `timeouts.responseHeader: 20s`. Because KEDA scales `0→1` before the pod sees a request, the Ingress enforces per-IP rate limits on `/wake` and `/info` and excludes `/healthz` (kubelet probe only), bounding worst-case unauthenticated cost to a single `250m`/`256 MiB` pod (§1). Swapping to Knative Serving or Cloud Run later requires zero Rust changes.

**Reference k8s topology (generic package + Flux GitOps):**
- `Deployment` (`riftpipe server`, `replicas: 0` managed by KEDA, `RIFTPIPE_PORTMAPPER=off`, `SERVER_STORAGE_KEY` & `ADMIN_TOKEN` from k8s `Secret`, `terminationGracePeriodSeconds: 90` so an active 60 s wake flushes cleanly on SIGTERM; kubelet `livenessProbe`/`readinessProbe` hit `/healthz` on the pod port directly).
- `Service` + `HTTPScaledObject` (`min: 0, max: 1`, `scaledownPeriod: 60`, path-scoped to `/wake`, `/info`, and `/admin/*` — **excluding `/healthz`**) behind an Ingress with per-IP rate limiting on `/wake` and `/info` (and optional tailnet-only restriction on `/admin/*`).
- Storage: S3/MinIO (recommended; public-read `heads/*` routed via separate Ingress path directly to MinIO, bypassing the KEDA interceptor) or PVC (`DATA_DIR`, single-node `ReadWriteOnce`).

---

## 6. Numbered Plan for Cards 2–9

Execution order: `2 → (3, 5) → 4 → 6 → 7 → 8 → 9` (one riftpipe worker at a time; gate on hal; Gemini review before merge for protocol/crypto/auth changes).

1. **Card 2 (`tk_1d3998da`) — Core additions (`riftpipe-core`)**
   - **Files:** `core/src/identity.rs`, `core/src/epoch.rs`, `core/src/ticket.rs`, `core/src/sync.rs`, `core/src/wake.rs` (new), `core/src/head.rs` (new), `core/src/lib.rs`.
   - **Change:** Append `TrustEntry::Server` (index 7, `ServerSpec`, `next_server_clock`, `TrustLog::server()`) and `MeshMsg::InboxOverflow` (index 12), bump `PROTOCOL_VERSION` 8 → 9 with `wire_compat` pins; enforce SSRF URL validation on `ServerSpec`/`ServerHint` rejecting private, loopback, link-local, and unspecified `https://` targets unless the dev flag is set; add `ServerHint` on `EXT_SERVER_HINT = 1`; expose `EpochBook::epoch_key(EpochId)`; add `core::wake` (Ed25519 + `BoardSecret::wake_key()` MAC, `ts ±60 s`, replay helper); add `core::head` (161-byte two-layer head: `auth_digest` under `BoardSecret`, `state_digest`/`updated_ms` keyed and AEAD-sealed from current `EpochKey` on `Restricted` boards).
   - **Check:** `deploy/hal-check.sh -- 'cargo nextest run -p riftpipe-core'` (wire-compat v8-skip for index 7 & 12, private/loopback/link-local `https://` URL rejection, wake/head round-trip & Restricted post-rotation `state_box` unopenable without new epoch key).
   - **Commit:** `core: add TrustEntry::Server, ServerHint, wake auth and epoch-keyed head digest (tk_1d3998da)`.

2. **Card 3 (`tk_4336872e`) — Storage adapter + at-rest metadata, bundle & head**
   - **Files:** `Cargo.toml`, `src/server/mod.rs` (new), `src/server/storage.rs` (new), `src/server/bundle.rs` (new), `src/lib.rs`, `tests/server_storage.rs` (new).
   - **Change:** Add `Storage` trait (S3 SigV4 + local `DATA_DIR`); implement `BoardMetaV1` (`meta/<topic_hex>.rpm`: `meta_gen`, `min_bundle_gen`, `claimed`, `auth_caught_up`, `seed_device_id`, `last_*_wake_ms`, `trust`, ≤ 256 KiB) and `BoardBundleV1` (`bundles/<topic_hex>.rpb`: `bundle_gen`, `claimed`, `auth_caught_up`, `inbox_overflow`, deduped `pending_requests`, state, ≤ 64 MiB) sealed under `RPB1` (`SERVER_STORAGE_KEY` + `_PREV`); enforce monotonic generation rollback guard (`bundle_gen >= min_bundle_gen` + warm watermarks) and bundle→meta→head `If-Match` write order with CRDT-merge retry (3×); atomic `server/identity.enc`; epoch-keyed public `heads/<head_id>` writer (`Cache-Control: no-store`).
   - **Check:** `deploy/hal-check.sh -- 'cargo nextest run --test server_storage'` (ephemeral MinIO + `DATA_DIR`: seal/unseal, wrong-key/swap reject, `If-Match` merge, rollback `bundle_gen < min_bundle_gen` rejection, Restricted epoch-keyed head write).
   - **Commit:** `server: add encrypted meta/bundle storage adapter, rollback guard and head writer (tk_4336872e)`.

3. **Card 5 (`tk_51bd6169`) — Portable OCI image & GHCR publish** *(can run in parallel with Card 3 once Card 2 merges)*
   - **Files:** `deploy/server.Dockerfile` (new), `.github/workflows/release.yml`, `.dockerignore`.
   - **Change:** Multi-arch (`linux/amd64`, `linux/arm64`) slim Debian image running `riftpipe server` with `RIFTPIPE_PORTMAPPER=off`, non-root user, `ca-certificates`, `PORT=8080`; add `publish-server-image` job to `release.yml` on GitHub-hosted runners pushing `ghcr.io/<owner>/riftpipe-server:<tag>` + `:latest` on `v*` tags (using Linux artifacts built by `build-linux`).
   - **Check:** Trigger PR workflow run verifying multi-arch `docker build` of `deploy/server.Dockerfile` succeeds on GitHub-hosted runner (no push on PR).
   - **Commit:** `deploy: add multi-arch server Dockerfile and GHCR release job (tk_51bd6169)`.

4. **Card 4 (`tk_cee281b1`) — `riftpipe server` subcommand & multi-board wake loop**
   - **Files:** `src/server/http.rs` (new), `src/server/wake_loop.rs` (new), `src/server/mod.rs`, `src/main.rs`, `src/sync/mesh.rs`, `src/sync/tree.rs`, `tests/server_wake.rs` (new).
   - **Change:** Wire `riftpipe server [--always-on]`: `GET /healthz`, `GET /info`, `POST/DELETE /admin/boards` (accepting `claimed`, verified initial `trust_entries`, `seed_device_id`), held-open streaming `POST /wake` reading `meta/<topic_hex>.rpm` first to enforce auth, pre-seed link-wake refusal, and persisted cooldown **before flushing `200 OK`** or loading the bundle; persist `last_*_wake_ms` to `meta` on `no_peer` as well as settle/timeout; strip direct `ip_addrs` from `peer_addr` and enforce `ALLOWED_RELAYS` allowlist before dialing; suppress `AuthComplete` until `auth_caught_up` from an authoritative peer; dedupe `JoinRequest`s by `DeviceId`, cap at `4`/wake (`1`/caller), persist `inbox_overflow`, and emit signed `MeshMsg::InboxOverflow` to Admins (and handle incoming `InboxOverflow` in `TreePeer`); coalescing up to 16 callers, `AntiEntropy` settle + 5 s grace + 60 s cap, graceful SIGTERM flush.
   - **Check:** `deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_wake'` (device/link auth, `401`, `429` before `200` + `no_peer` cooldown persistence, pre-seed refusal & `AuthComplete` holdback, `peer_addr` IP-strip/relay-allowlist, inbox cap + `InboxOverflow` propagation, `--always-on`).
   - **Commit:** `server: implement multi-board riftpipe server and hardened wake loop (tk_cee281b1)`.

5. **Card 6 (`tk_6719228c`) — Client wake trigger (native + web), head check first**
   - **Files:** `src/sync/wake_client.rs` (new), `src/sync/mesh.rs`, `src/boards/cmd.rs`, `src/main.rs`, `web/src/wake.rs` (new), `web/src/network/gossip/mod.rs`, `web/src/sync/tree_sync.rs`, `web/src/lib.rs`, `tests/server_wake.rs`.
   - **Change:** Resolve active server (`TrustLog::server()` over `ServerHint`, enforcing SSRF URL validation + native resolved-IP private/loopback/link-local guard unless dev flag set, `redirect: "error"`); implement two-layer `GET head` check (outer `auth_digest` under `BoardSecret`; inner `state_box` under held `EpochKey` on `Restricted`, or `BoardSecret` on Open) before waking; trigger wake on 10 s un-acked edit, 5 s missing peer, or 0 s on fresh share link carrying `ServerHint`; 30 s cooldown + exponential backoff (`30 s → 60 s → 5 min`) on `429`/`5xx`; handle `MeshMsg::InboxOverflow` in browser `tree_sync`; expose `serverStatus` / `addServer` / `removeServer` bindings in `riftpipe-web` and `riftpipe server add|remove` in CLI (passing `claimed` + initial `trust_entries` to `POST /admin/boards`).
   - **Check:** `deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_wake && web/test-headless.sh'`.
   - **Commit:** `sync: add epoch-keyed head check and hardened client wake triggers (tk_6719228c)`.

6. **Card 7 (`tk_c5b00a31`) — Kubernetes scale-to-zero package, Flux deploy & Docker Compose**
   - **Files:** `deploy/k8s/kustomization.yaml` (new), `deploy/k8s/deployment.yaml` (new), `deploy/k8s/service.yaml` (new), `deploy/k8s/httpscaledobject.yaml` (new), `deploy/k8s/ingress.yaml` (new), `deploy/k8s/README.md` (new), `deploy/docker-compose.server.yml` (new); plus Flux manifests in the homeserver GitOps repo.
   - **Change:** Add generic Kustomize package (`Deployment` with kubelet-only `/healthz` probes + `Service` + KEDA `HTTPScaledObject` with `min: 0, max: 1`, `scaledownPeriod: 60`, `terminationGracePeriodSeconds: 90`, excluding `/healthz`; Ingress with per-IP rate limiting on `/wake` and `/info`, separate public-read `heads/*` route directly to MinIO, optional tailnet-only `/admin/*`, documenting the max-1-pod cost bound and storage rollback trust boundary); add `deploy/docker-compose.server.yml` (with MinIO); deploy via Flux GitOps on `<tailnet>` cluster pulling from GHCR.
   - **Check:** `kubectl kustomize deploy/k8s | kubectl apply --dry-run=client -f -` plus live smoke on `<tailnet>` cluster: `/healthz` unreachable externally, cold `POST /wake` scales 0 → 1, syncs a test board, writes head, scales back to 0 after 60 s.
   - **Commit:** `deploy: add KEDA scale-to-zero k8s manifests with ingress rate-limiting (tk_c5b00a31)`.

7. **Card 8 (`tk_9f276394`) — `riftboard` Share → Add server, status & revoke** *(in `riftboard` repo)*
   - **Files:** `riftboard` repo (Share dialog UI, server enrollment/head-status helper, `riftpipe-web` sync bridge, and Playwright e2e spec).
   - **Change:** Add "Add server" UI (paste `WAKE_URL` + `ADMIN_TOKEN`, saved locally for reuse), enroll board via `POST /admin/boards` (passing `claimed` + verified initial `trust_entries` or `seed_device_id`), auto-grant `Role::Member`, wrap epoch, append `TrustEntry::Server`, fire initial Admin `"device"` seed wake; display "Server synced <relative time>" from decrypted `StatePayload.updated_ms` without waking; surface `inboxOverflow` warning on pending requests; add "Remove server" flow (revoke + epoch rotation + `TrustEntry::Server { server: None }` + `DELETE /admin/boards/{topic}`).
   - **Check:** `riftboard` Playwright e2e (`server.spec`) covering add/seed, status badge from epoch-keyed head object, and revoke + epoch rotation.
   - **Commit:** `feat(share): add board server setup, head status and revoke (tk_9f276394)`.

8. **Card 9 (`tk_f31b6da7`) — Hermetic E2E suite & cluster soak**
   - **Files:** `tests/server_e2e.rs` (new), `SECURITY.md`, `docs/architecture.md`, `docs/planned/roadmap.md`, `PROJECT.md`.
   - **Change:** Add hermetic E2E suite covering all core + security scenarios (offline-host joiner catch-up, offline-peer edit handoff, head-match skips wake, Restricted post-revocation `state_box` confidentiality, pre-seed link refusal & `AuthComplete` holdback, `no_peer` persisted `429` before `200`, `peer_addr` IP-strip/relay-allowlist SSRF guard, inbox cap + `InboxOverflow` refusal of safety-code approval, concurrent `If-Match` merge, bundle rollback detection); run 24 h soak against the `<tailnet>` cluster; document the server threat model and storage-rollback trust boundary in `SECURITY.md` and update tracking docs.
   - **Check:** `deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_e2e'` + soak pass log on `<tailnet>` cluster.
   - **Commit:** `test: add hermetic board-server e2e scenarios and update security docs (tk_f31b6da7)`.

---

## Open Owner Questions (with Recommended Defaults)

1. **Expiring `#inv1.` invites:** keep `#inv1.` admin-mediated (no server hint in v1) and apply immediate wake + head check only to `t2.` share links carrying `ServerHint`? *(Default: yes — server is a `Member`, not an `Admin`, so it cannot approve `#inv1.` requests.)*
2. **Public head hosting on k8s:** serve `heads/*` from public-read MinIO/S3 bypassing KEDA (vs. a tiny static sidecar on a PVC)? *(Default: public-read `heads/*` prefix on MinIO/S3.)*
3. **Scale-to-zero controller on cluster:** install KEDA + KEDA HTTP Add-on via Flux (vs. Knative Serving if already present on the cluster)? *(Default: KEDA + KEDA HTTP Add-on.)*
