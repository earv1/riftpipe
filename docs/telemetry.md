# Optional Per-Board WAL Telemetry — Design & Plan

**Status:** Design (card `riftpipe/tk_d5de2ccf`). Built on `riftpipe-core` WAL sync, `SyncMode::scoped` / `sink_allowing`, `SyncConfirmTracker` (Layer 1), `ConsumerCheckpoint` (Layer 2), and `Restricted` `InviteLink` / `TrustLog` auth — **zero wire-protocol changes** (`PROTOCOL_VERSION` unchanged).

---

## 1. Goals & Non-Goals

### Goals
- **Grafana observability into `riftpipe` sync health** for opted-in boards: queue pressure (`OutQueue` len/bytes/bulk/shed/coalesced), gossip `Event::Lagged`, `MeshAssembler` evictions, `Hello`/`ScopedHello` diff volume, `StateDigest`/`ResyncRequest`/head-mismatch resends, transport byte counters & `ConnKind` (direct vs relay), peer counts, `SyncHealthState`, and Layer 1/2 confirmation lag.
- **Zero hardcoded infrastructure in `riftpipe`:** no built-in collector URLs, SaaS keys, or vendor SDKs; any operator can host a collector using standard `riftpipe` primitives.
- **Strict content isolation:** collectors never join the main board and never receive main-board `MeshMsg::Sealed` keys, card text, attachments, or member names.
- **Bounded storage & zero board bloat:** telemetry travels over a separate telemetry topic in daily segmented `.wal` files with two-layer confirmed local pruning.
- **Reuse one auth & WAL stack:** reuse `Restricted` `InviteLink` (`inv1.`) / `TicketV2` (`t2.`) + `JoinRequest` + `TrustLog` approval, and consolidate duplicated WAL rotation/tailing/pruning helpers from `pi-kit/metrics-daemon` into `riftpipe-core` / `riftpipe`.

### Non-Goals
- Mandatory or default-on telemetry (off by default on every peer and every board).
- Collecting board content, file paths inside the main board, card titles, or user PII.
- Replacing `.riftpipe-sync.json` or `riftpipe boards status --json` (local status stays local; telemetry streams time-series snapshots to an external collector).
- Breaking wire compatibility with existing `SyncMsg` or `TrustEntry` variants.

---

## 2. Two-Sided Opt-In via Existing `Restricted` Invite & `TrustLog` Flow

Telemetry uses a **dedicated `Restricted` telemetry topic** hosted by the collector, never the main board's topic. A board only emits telemetry when **three independent consents** align: (1) Board Admin attaches the collector invite, (2) the local peer opts in, and (3) the collector Admin explicitly approves that peer on the telemetry topic.

```mermaid
sequenceDiagram
    autonumber
    participant C as Collector (Telemetry Topic Admin)
    participant A as Board Admin (Main Board)
    participant P as Peer (Native or Browser)

    C->>C: Create Restricted telemetry topic (SyncMode::sink_allowing(["checkpoints/"]))
    C-->>A: Out-of-band: share inv1. InviteLink (or t2. TicketV2)
    A->>A: Sign riftpipe-telemetry.json with Admin DeviceKey
    A->>P: Syncs riftpipe-telemetry.json over main board (LWW)
    Note over P: Peer verifies Admin sig against main board TrustLog<br/>AND checks local opt-in (default: off)
    P->>C: Join invite channel (InviteJoinMachine) + send signed JoinRequest
    Note over C,P: Optional safety_code check; collector Admin approves (AuthSession::grant)
    C->>P: Seal telemetry topic TicketV2 (seal_board_link) + Restricted epoch key
    P->>C: SyncMode::scoped(["checkpoints/"], ["metrics/<board-fp>/<device-id>/"])
    C->>P: SyncMode::sink_allowing(["checkpoints/"]) -> checkpoints/aggregator.json
```

### 2.1 Collector-Hosted `Restricted` Telemetry Topic
- The collector initializes a `Restricted` board (`AccessMode::Restricted`, collector as founding `Admin` in `TrustLog`) and runs `riftpipe` in `SyncMode::sink_allowing(["checkpoints/"])`.
- To onboard peers without exposing the telemetry `BoardSecret` up front, the collector creates an expiring `InviteLink` (`inv1.<key>.<board>.<expires_ms>`) backed by an `InviteRecord` (`invites/<id>.rec`) and listens on `link.channel_secret()` via `InviteHostMachine`. For long-lived non-expiring fleet setups, a `TicketV2` (`t2.`) with `JoinRequest` is also supported.
- Because the telemetry topic is `Restricted`, an unapproved requester can only deposit a `JoinRequest`; it cannot read or write `metrics/` until the collector Admin calls `AuthSession::grant(..., Role::Member)`.

### 2.2 Board Admin Opt-In: Signed Manifest vs `TrustEntry`
How does a Board Admin advertise the collector's invite to members of the main board?

| Option | Wire Impact | Pros | Cons |
|---|---|---|---|
| **A. New `TrustEntry` variant** | Wire enum change in `core/src/security/identity.rs` | Rides `TrustLog` catch-up automatically; immutable history. | Couples membership log with optional observability config; breaks/complicates mixed-version peers; cannot be deleted cleanly without a second "clear" entry. |
| **B. Signed board file `riftpipe-telemetry.json` (Recommended)** | **Zero wire changes** (normal LWW file in board tree, parallel to `riftpipe-board.toml` and `invites/<id>.rec`) | No `PROTOCOL_VERSION` bump; Admin updates/removes by overwriting or deleting the file; verified against main-board `TrustLog` (`is_admin(signed_by)`). | Relies on LWW sync (already guaranteed for board members). |

**Recommendation — Option B (`riftpipe-telemetry.json`):**
```json
{
  "version": 1,
  "board_fp": "a1b2c3d4",
  "collector_invite": "inv1.<key>.<board>.<expires_ms>",
  "collector_label": "earv1-homeserver",
  "interval_ms": 15000,
  "signed_by": "<64-hex Admin DeviceId>",
  "updated_at_ms": 1766000000000,
  "sig": "<128-hex Ed25519 signature over canonical postcard(tag, fields)>"
}
```
- **Verification rule:** peers ignore `riftpipe-telemetry.json` unless `signed_by` is currently an active `Role::Admin` in the main board's `TrustLog` (`trust.role(&signed_by) == Some(Role::Admin)`), `board_fp` matches the first 8 hex chars of `topic`, and the Ed25519 signature verifies with domain tag `"riftpipe-telemetry-manifest-v1"`.
- **Revocation:** deleting `riftpipe-telemetry.json` (or replacing it with `"collector_invite": null`) causes opted-in peers to stop emitting and close the telemetry session cleanly. Revoking the signing Admin in `TrustLog` also invalidates the manifest on next check.

### 2.3 Per-Peer Local Opt-In & Collector Approval
- **Native (`riftpipe boards run`):** opt-in is stored per board (or globally) in `boards.toml` (`telemetry = false` by default). Running `riftpipe boards telemetry enable <board>` opts the local device in, triggers `InviteJoin` against `collector_invite`, prints `JoinRequest::safety_code`, and persists the sealed telemetry `TicketV2` in `secrets` once approved.
- **Browser (`riftpipe-web`):** opt-in is an explicit per-board toggle stored in local browser storage (default `false`). When enabled, `riftpipe-web` uses its existing `InviteJoinMachine` shell (`web/src/security/invite.rs`), keeps lightweight in-memory counters, and flushes telemetry WAL frames periodically through the separate telemetry OPFS/gossip handle without touching main-board OPFS files.
- **Collector approval:** the collector sees pending `JoinRequest`s (carrying requester `DeviceId`, device name, and `safety_code`) and approves/denies via `riftpipe invite approve` / `riftpipe approve` (or an operator-configured allowlist policy on the collector). Collector revocation (`TrustEntry::Revoke` + epoch rotation) immediately cuts off any noisy or retired peer.

### 2.4 Native `InviteHost` / `InviteJoin` Extraction
Today `InviteHostMachine` and `InviteJoinMachine` live sans-I/O in `core/src/security/invite.rs`, but only `web/src/security/invite.rs` drives them. Native `src/` and `cli/` only support `TicketV2` + `JoinRequest`.
- Extract a native driver in `src/security/invite.rs` mirroring `web/src/security/invite.rs`: reads/prunes `invites/<id>.rec` on disk, joins `link.channel_secret()` gossip topics, routes `InviteHostEffect` / `InviteJoinEffect`, and persists sealed links.
- Expose generic CLI verbs in `cli/` (`riftpipe invite create|list|revoke|requests|approve|join`) so people, boards, and telemetry collectors share **one** native + browser invite path.

---

## 3. WAL Telemetry Transport, Schema, and Retention

### 3.1 Topic & Path Layout
- **Separate topic:** one collector-hosted `Restricted` telemetry topic can serve multiple boards (keyed by `<board-fp>`), or an operator can run one telemetry topic per board for strict blast-radius isolation. The path layout supports both without changes:
  ```
  metrics/<board-fp>/<device-id>/<YYYY-MM-DD>.<NNNN>.wal
  checkpoints/aggregator.json
  ```
  - `<board-fp>`: 8-hex lowercase prefix of the main board's gossip topic (matches `SECURITY.md` log hygiene — never the `BoardSecret` or full topic).
  - `<device-id>`: 16-hex lowercase prefix of the emitting peer's `DeviceId` (non-PII, unique per device).
  - `<YYYY-MM-DD>.<NNNN>.wal`: UTC date + 4-digit zero-padded segment index (`0000`, `0001`, …), rolling over at `DEFAULT_WAL_SEGMENT_MAX_BYTES` (`256 KiB`) so no single `.wal` grows unbounded or triggers large gossip bursts.
- **Scoped sync modes (zero wasted bandwidth):**
  - **Producer (peer):** `SyncMode::scoped(["checkpoints/"], ["metrics/<board-fp>/<device-id>/"])`. The producer never downloads other peers' or other boards' telemetry WALs (`ScopedHello` filters replies at the sender), and only pulls `checkpoints/` to read the collector's durable cursor.
  - **Collector (sink):** `SyncMode::sink_allowing(["checkpoints/"])`. Accepts all `metrics/` WALs from approved peers and publishes only `checkpoints/aggregator.json` (`ConsumerCheckpoint`).

### 3.2 Telemetry WAL JSONL Frame Schema
Each WAL `Frame` payload (wrapped in `riftpipe_core::file_types::wal::Frame` with `writer = "<device-id>"`, monotonic `seq`, and causal `deps`) is a compact JSON object (`WAL_MAX_PAYLOAD`-safe, ~450–700 bytes):

```json
{
  "v": 1,
  "kind": "periodic",
  "ts_ms": 1766000015000,
  "board_fp": "a1b2c3d4",
  "device_id": "9f8e7d6c5b4a3210",
  "client": "native",
  "client_version": "0.1.21",
  "protocol_version": 10,
  "sync": {
    "health": "synced",
    "link_state": "connected",
    "write_block": null,
    "peers": 2,
    "conn_kind": "direct"
  },
  "out_queue": {
    "len": 0,
    "bytes": 0,
    "bulk_bytes": 0,
    "max_bytes": 4194304,
    "buildup_pct": 0.0,
    "shed_total": 0,
    "coalesced_total": 14
  },
  "mesh": {
    "lagged_total": 0,
    "assembler_evicted_total": 0,
    "hello_sent_total": 4,
    "hello_diff_files_total": 2,
    "hello_diff_bytes_total": 18432,
    "state_digest_sent_total": 12,
    "resync_req_sent_total": 0,
    "mismatch_resends_total": 0
  },
  "net": {
    "bytes_sent_total": 94208,
    "bytes_recv_total": 61440
  },
  "confirm": {
    "lag_ms": 420,
    "unconfirmed_paths": 0
  },
  "wal": {
    "bytes": 131072,
    "unconfirmed_bytes": 0,
    "cap_bytes": 1073741824,
    "buildup_pct": 0.0122,
    "unconfirmed_pct": 0.0,
    "segments": 2,
    "pruned_total": 0,
    "pruned_unconfirmed_total": 0
  }
}
```

- **Field semantics:**
  - `kind`: `"periodic"` | `"anomaly"` (event-triggered snapshot).
  - `client`: `"native"` | `"web"` | `"server"`.
  - `sync.health`: `SyncHealthState` (`"synced"` | `"syncing"` | `"offline"` | `"blocked"`).
  - `sync.conn_kind`: `ConnKind` (`"direct"` | `"relay"` | `"unknown"`).
  - `*_total` fields are monotonic per-process counters so Grafana `rate()` / `increase()` handles missed intervals and restarts cleanly.
  - `confirm.lag_ms`: `now_ms.saturating_sub(min_confirmed_ts_ms)` across tracked paths in `SyncConfirmSnapshot` (or `null` when idle/no peers).
  - `out_queue.max_bytes` / `out_queue.buildup_pct`: configured outbound queue byte cap and `bytes / max_bytes * 100.0` (`0.0` when `max_bytes == 0`); backward-compatible with v1 snapshots via `#[serde(default)]`.
  - `wal` (optional, omitted when `None`): local WAL retention and backlog summary (`bytes`, `unconfirmed_bytes`, `cap_bytes`, `buildup_pct`, `unconfirmed_pct`, `segments`, `pruned_total`, `pruned_unconfirmed_total`).

### 3.3 Sampling Cadence & Bounded Overhead
- **Periodic:** default every `15 s` (clamped by peer to `[10 s, 300 s]` regardless of manifest `interval_ms`). Skip emission when the board is completely idle (zero counter deltas and unchanged `sync` state) except for a `60 s` heartbeat.
- **Event-triggered anomaly snapshots:** emit immediately (debounced to at most `1 / 5 s` per board) on any increment of `lagged_total`, `shed_total`, `assembler_evicted_total`, `mismatch_resends_total`, `resync_req_sent_total`, or any `link_state` / `health` transition.
- **Overhead bound:** ~600 B/frame × 1–4 frames/min ≈ `36–144 KiB/hour` per active board-peer; in-process writes append directly into the telemetry `Syncer` / `WalDbSyncer` (zero external watcher races, incremental `WalApplyDelta::Append`).

### 3.4 Bounded Local WAL Retention & Two-Layer Confirmed Eviction
Producers retain local `.wal` segments on disk for redundancy up to a configurable local retention cap (default `1 GiB` native via `DEFAULT_LOCAL_WAL_CAP_BYTES`, `64 MiB` browser OPFS via `DEFAULT_WEB_WAL_CAP_BYTES`). When total local WAL bytes exceed `cap_bytes`, segments are evicted oldest-first using explicit local-only eviction (`TreePeer::evict_local_wal` -> `Syncer::forget_wal`, never emitting network `Delete` tombstones or triggering rewrite-back):
1. **Keep while under cap:** while total retained bytes `<= cap_bytes`, keep closed segments on disk for redundancy and rewind even after confirmation.
2. **Pass 1 — Confirmed & strictly older than today (`segment_date < today_utc`):** evict oldest segments first that satisfy BOTH:
   - **Layer 1 (`SyncConfirmSnapshot`):** `SyncConfirmTracker` confirms at least one peer's `Hello`/`ScopedHello` digest covers the segment's final `seq` and matching `prefix_hash`.
   - **Layer 2 (`ConsumerCheckpoint`):** `checkpoints/aggregator.json` contains a `CommittedOffset` covering the segment's final `frame_seq` (and `byte_offset` when present).
3. **Pass 2 — Hard-cap fallback (offline valve):** if total local WAL bytes still exceed `cap_bytes` after Pass 1 (e.g., collector unreachable), evict oldest remaining segments (preferring `segment_date < today_utc` and never evicting the active tip) and increment `pruned_unconfirmed_total` for any segment evicted without full Layer 1 + Layer 2 confirmation.

---

## 4. Shared Library Extractions (`riftpipe-core` & `riftpipe`)

Auditing `riftpipe` alongside `pi-kit/main/metrics-daemon` revealed three reusable building blocks that belong in `riftpipe-core` / `riftpipe` so `metrics-daemon` and `riftpipe` telemetry share one tested implementation:

| Primitive | Target Location | Source / Deduplication |
|---|---|---|
| **Native `InviteHost` / `InviteJoin` shell + CLI verbs** | `src/security/invite.rs`, `cli/src/invite.rs` | Mirrors `web/src/security/invite.rs` over `core::security::invite::{InviteHostMachine, InviteJoinMachine}`. |
| **Segmented daily WAL rotation, discovery, incremental tailing, and two-layer confirmed pruning** | Pure types/logic in `core/src/file_types/wal/segments.rs` (`wal_segment_path`, `parse_wal_date`, `WalProgress`, `prune_candidates(SyncConfirmSnapshot, ConsumerCheckpoint, today)`); native filesystem helpers in `src/file_types/wal/segments.rs` (rewrite-safe `(dev, ino)` append, discovery, atomic prune) | Deduplicates `pi-kit/main/metrics-daemon/src/{wal.rs,tailer.rs}` (`WalFrame`/`WalState` replaced directly by `riftpipe_core::file_types::wal::Replica`). |
| **Structured `SyncTelemetrySnapshot` & counters** | `core/src/sync/telemetry.rs` (pure counters + snapshot struct), wired into `MeshSession`, `OutOfSyncTracker` (expose `mismatch_resends()`), `OutQueue`, `Syncer` (`Hello` diff counts/bytes), and `src/sync/mesh.rs` / `src/server/wake_loop.rs` | Replaces `eprintln!`-only handling of `MeshEffect::{LogLagged, LogAssemblerEvicted, LogOutboundShed}` and makes `ConnKind` + `Counters` readable outside the tmux monitor. |

*Note:* Native `riftpipe` telemetry emitters write directly through `Syncer` / `WalDbSyncer` (avoiding filesystem races); the rewrite-safe `(dev, ino)` append helper in `src/file_types/wal/segments.rs` remains useful for external out-of-band producers like `pi-kit/metrics-daemon`.

---

## 5. Collector & Grafana Pipeline (Outside `riftpipe` Core)

The collector lives outside `riftpipe` core (e.g. `homeserver` / `pi-kit` deployment) as a small service built on the `riftpipe` library crate:

1. **Sync:** runs `riftpipe` on the `Restricted` telemetry topic in `SyncMode::sink_allowing(["checkpoints/"])`, persisting incoming `metrics/<board-fp>/<device-id>/<YYYY-MM-DD>.<NNNN>.wal` files.
2. **Ingest:** tails newly appended linearized WAL frames incrementally (`WalProgress`), validates JSON schema `v == 1`, and upserts idempotently into **TimescaleDB / Postgres** keyed by `(board_fp, device_id, wal_path, writer, seq)` (a hypertable partitioned by `ts_ms`).
3. **Checkpoint:** only after the Postgres `COMMIT` succeeds, atomically updates `checkpoints/aggregator.json` via `riftpipe::sync::checkpoint::write_checkpoint` with the new `CommittedOffset { frame_seq, prefix_hash, committed_at_ms }`. `riftpipe` automatically replicates `checkpoints/aggregator.json` back to scoped producers, unlocking Layer 2 pruning.
4. **Grafana dashboards:** query TimescaleDB directly with board-fingerprint template variable (`$board_fp`), surfacing:
   - Sync health & peer connectivity (`health`, `peers`, `conn_kind` direct vs relay ratio).
   - Backpressure & loss (`rate(shed_total)`, `rate(lagged_total)`, `rate(assembler_evicted_total)`, `out_queue.bytes` / `bulk_bytes`).
   - Convergence & anti-entropy (`rate(hello_diff_bytes_total)`, `rate(mismatch_resends_total)`, `rate(resync_req_sent_total)`, `confirm.lag_ms`).
   - Throughput (`rate(bytes_sent_total)`, `rate(bytes_recv_total)`).

### 5.1 Standalone PostgreSQL / TimescaleDB Collector (`earv1/riftpipe-telemetry`)
- **Dedicated repo & binary:** The TimescaleDB/Postgres sink, `riftpipe-telemetry` collector CLI, and `deploy/telemetry-collector.Dockerfile` live in [`earv1/riftpipe-telemetry`](https://github.com/earv1/riftpipe-telemetry), which consumes `riftpipe`'s generic `TelemetryCollector`, `TelemetrySink`, and WAL checkpoint primitives as an external Rust dependency.
- **Connection config:** supports `--postgres-url <url>`, `DATABASE_URL`, or standard libpq env vars (`PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE`, `PGPASSWORD`, `PGSSLMODE` with `disable`/`prefer`/`allow`). Schema/table identifiers are validated strictly (`[a-z_][a-z0-9_]*`, max 63 bytes) and DDL initializes `riftpipe.telemetry_snapshots` idempotently (with TimescaleDB hypertable, compression, and retention policies when the extension is installed, falling back cleanly on plain PostgreSQL).
- **Container & probes:** runs as uid/gid `1000` with `--auto-init` and `--health-port 8080` (`/livez`, `/readyz`, `/healthz`). Pre-authorized devices can be supplied via `--allow-device` or `RIFTPIPE_TELEMETRY_ALLOW_DEVICES`.
- **Grafana dashboard:** import `docs/grafana/riftpipe-telemetry.json` and bind `${DS_POSTGRES}` to your PostgreSQL / TimescaleDB datasource.

---

## 6. Implementation Slices & Open Decisions

### Ordered PR Slices
1. **PR 1 — Structured sync telemetry counters (`core/` + `src/`):** add `SyncTelemetryCounters` / `SyncTelemetrySnapshot` in `core/src/sync/telemetry.rs`, expose `OutOfSyncTracker::mismatch_resends()`, wire `MeshSession`, `src/sync/mesh.rs`, and `src/server/wake_loop.rs` (zero behavior change; unit-tested).
2. **PR 2 — Native `InviteHost` / `InviteJoin` shell + CLI verbs (`src/security/invite.rs` + `cli/`):** unify `inv1.` expiring invites across native and browser.
3. **PR 3 — Shared WAL segment rotation, discovery & two-layer pruner (`core/` + `src/`):** extract pure segment/pruner logic into `core/src/file_types/wal/segments.rs` + native FS helpers in `src/file_types/wal/segments.rs` (follow-up PR in `pi-kit/metrics-daemon` deletes duplicated code).
4. **PR 4 — Signed `riftpipe-telemetry.json` manifest & opt-in producer wiring (`core/` + `src/` + `cli/` + `web/`):** manifest sign/verify against `TrustLog`, `boards.toml` opt-in, periodic + anomaly WAL emitter, and two-layer pruner loop.
5. **PR 5 — Collector ingester + TimescaleDB schema + Grafana dashboard (`homeserver` / `pi-kit`):** sink runner, idempotent TimescaleDB writer, `checkpoints/aggregator.json` committer, and dashboard JSON.

### Open Decisions Needing Owner Sign-Off
1. **Telemetry topic topology (one shared collector topic vs one topic per board):** a single collector-hosted `Restricted` topic partitioned by `metrics/<board-fp>/<device-id>/` keeps collector ops simple (1 gossip topic, 1 `checkpoints/aggregator.json`) while `SyncMode::scoped` still isolates peers from each other's metrics. Confirm whether **single shared collector topic** is preferred as the default, or if per-board telemetry topics are required.
2. **Collector approval UX (manual per-device approval vs optional auto-approve for known board Admins):** manual `riftpipe invite approve` matches the exact people-invite flow (`Restricted` default). Confirm whether manual approval only is sufficient for v1, or if the collector should also support an allowlist of pre-authorized `DeviceId`s for headless daemons/servers.
3. **Browser (`riftpipe-web`) telemetry scope in v1:** confirm whether PR 4 should wire both native (`boards run`) and browser (`riftpipe-web`) opt-in producers together, or land native-first and follow up with browser UI toggle in `riftboard`.
