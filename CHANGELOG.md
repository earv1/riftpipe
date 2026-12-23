# Changelog

All notable changes to riftpipe are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). riftpipe makes no compatibility promise before 1.0: any
release may change the wire protocol or the on-disk formats.

## [Unreleased]

## [0.2.1] - 2026-12-23

### Changed
- **Standalone CLI install snippets** (`tk_9460e96d`, #216): updated `share_format.rs` Markdown footers (`format_share_output`, `format_invite_output`) and `README.md` to advertise `brew install earv1/tap/riftpipe`, `curl -fsSL https://raw.githubusercontent.com/earv1/riftpipe-cli/main/install.sh | sh`, static `linux-musl` targets, and `SHA256SUMS.txt`.

## [0.2.0] - 2026-12-23

### Changed (Breaking)
- **Library-only repository split** (`tk_88cacdb7`, #214):
  - Removed the `cli/` workspace member (`riftpipe-cli`), `deploy/server.Dockerfile`, `deploy/signal.Dockerfile`, and `deploy/docker-compose.server.yml`. The standalone `riftpipe` CLI binary, prebuilt release archives, and `ghcr.io/earv1/riftpipe-server` container image now live in [`earv1/riftpipe-cli`](https://github.com/earv1/riftpipe-cli).
  - Removed app-specific `src/boards/` (now `crates/riftboard-boards` and `crates/riftboard-sync` in [`earv1/riftboard`](https://github.com/earv1/riftboard)).
  - Removed `src/sync/telemetry_postgres.rs`, the `telemetry-postgres` Cargo feature, `postgres` dependency, and `deploy/telemetry-collector.Dockerfile` (now [`earv1/riftpipe-telemetry`](https://github.com/earv1/riftpipe-telemetry)). Generic `TelemetryProducer`, `TelemetryCollector`, `TelemetrySink`, and WAL checkpoint primitives remain in `riftpipe`.
  - Added self-contained `examples/pkarr_relay.rs` (`http-server`) and `examples/signal_server.rs` (`ws`) for hermetic CI and `web/test-headless.sh`, and streamlined `.github/workflows/release.yml` for library releases.

## [0.1.26] - 2026-12-22

### Added
- **Opt-in Markdown `list_items` auto-capture** (`tk_214fe44b`, #212):
  - Added `#[serde(default)] pub list_items: bool` on `MarkdownOptions`, `MarkdownSnapshot::list_items`, and `MAX_LIST_ITEMS` (64) / `MAX_LIST_ITEM_CHARS` (128) constants. Extracts top-level `- ` / `* ` items outside fenced code blocks, excludes captured list items from `body_hash`, and emits `"listItems"` on create/delete and `{"from": ..., "to": ...}` on update.

### Fixed
- **Prevent stray board secret minting in `riftpipe-web` `set_active_board()`** (`tk_214fe44b`, #212):
  - Stopped falling back to `page_board_topic()` when `ACTIVE_BOARD` is `None` on invite-joined page reloads; `capture::on_board_switch()` now takes `Option<[u8; 32]>` and flushes any pending non-new scopes via `CaptureCoalescer::pending_scopes()` while treating a fresh empty load as a no-op.
## [0.1.25] - 2026-12-22

### Added
- **Share 2/7 — Shared `MeshNode`, `RestrictedHost`, signed `InvitePolicy`, & external state dir** (`tk_0bba41f0`, #183, #184):
  - Added signed `InvitePolicy`, `StateLayout` decoupling, single-file sync, `InviteHost` hot-reload, and shared-endpoint `MeshNode` + `RestrictedHost` runtime.
- **Share 3/7 — Protocol-enforced directional roles (`Viewer`, `Editor`, `Drop`) & blind drop-boxes** (`tk_fa97de6e`, #205, #207, #208, #209):
  - Added `Role::Viewer` (read-only) and `Role::Drop` (create/append-only) enforcement across `TrustLog`, `AuthSession`, `Syncer`, `TreePeer`, `BlobAuth`, `riftpipe server`, and `riftpipe-web`, plus V4 `InviteGrant` role binding, per-invite isolated `DropBoxHost`, `--mode ro|drop`, and 7 hermetic E2E + adversarial security tests.
- **Share 4/7 — File/folder transfer ergonomics & large-file streaming** (`tk_7e94b47f`, #185, #186, #187):
  - Added atomic file writes, symmetric `PathFilter` / `.riftpipeignore`, chunked `BLOB_ALPN` large-file transfer with staging/auth, `SyncProgressSnapshot`, and `wait_converged()`.
- **Share 5/7 — `riftpipe share` / `join` / `shares` / `peers` UX & service mode** (`tk_0c9e3c77`, #188–#193):
  - Moved legacy 1-to-1 commands under `riftpipe pipe`; added `ShareHostSession`, `ShareJoinSession`, share registry, stop IPC, output formatters, service mode, and hermetic CLI E2E coverage.
- **Share 6/7 — Optional zero-knowledge E2EE offline pickup via `riftpipe server`** (`tk_7edcb9c7`, #194–#198):
  - Added zero-knowledge E2EE offline pickup crypto and server endpoints/store, user `config.toml` resolution, and `--server` / `--offline` / pickup revocation wiring.
- **Auto-captured file/record events engine & native/browser shells** (`tk_214fe44b`, #201, #203, #206):
  - Added pure sans-I/O auto-capture engine (`CaptureFormat::{Record, KvToml, Markdown, Blob}`, `record.*` / `file.*` diffs, `withBatch` / `beginBatch`–`endBatch`) and native/browser (`riftpipe-web`) auto-capture shells.
- **Reusable `riftpipe::sync::connect` session driver** (`tk_88cacdb7`, #210):
  - Promoted `ConnectOptions`, `run_connect_accept`, `run_connect_dial`, `write_ticket_sidecar`, `announce_ticket`, and `format_progress_line` from `cli/src/main.rs` into `riftpipe::sync::connect`.
- **Board server Cloud Run, AWS Lambda, & Fly.io templates** (`tk_47eaa558`, #199).

### Changed
- **Lean library default features & feature-matrix isolation** (`tk_88cacdb7`, #202, #204):
  - Trimmed `riftpipe` default features to `["mesh", "tree"]`, fixed feature-gating leaks across optional features, and added CI feature-matrix verification.

### Fixed
- **Test stability**: waited for pkarr record relay URL propagation in `iroh_net_dials_by_id_over_a_local_relay_and_pkarr` (`tk_eb47ddfc`, #200).
## [0.1.24] - 2026-12-21

### Added
- **Board server KEDA scale-to-zero manifests, Docker Compose, & smoke script** (`tk_c5b00a31`, #177, #178, #179):
  - Added Kubernetes Kustomize manifests under `deploy/k8s/` (`Deployment` with `replicas: 0`, `ClusterIP` `Service`, KEDA HTTP Add-on `HTTPScaledObject` scaling `0 -> 1 -> 0` on `/wake`, `/info`, `/admin`, and split `/heads/` + rate-limited `/wake` Ingresses), `deploy/docker-compose.server.yml` using Chainguard MinIO images with anonymous public `heads/*` policy, and `deploy/k8s/smoke.sh` end-to-end scale-to-zero verification.
- **Board server hermetic E2E suite, threat model, & cluster soak harness** (`tk_f31b6da7`, #181):
  - Added 10-scenario hermetic E2E & security-invariant suite (`cli/tests/server_e2e.rs`) covering offline-host catch-up, edit handoff, head-match no-op, post-revocation `state_box` confidentiality, pre-seed wake refusal, `401`/`429 Retry-After` persistence, `peer_addr` IP-strip + `ALLOWED_RELAYS` SSRF guard, and `REQUEST_INBOX_CAP` overflow propagation.
  - Updated `SECURITY.md` with the board server threat model and added the cluster soak harness.

### Fixed
- **Browser board-server CORS, host-ticket refresh, seed wake, & `RequestAccess` wake auth** (#180):
  - Fixed browser board-server CORS handling, host-ticket refresh, seed wake, revoke-before-clear ordering, session-staleness guards, and `RequestAccess` wake authorization in `riftpipe-web` and server routes.

## [0.1.23] - 2026-12-21

### Added
- **Native invite shell & CLI** (`tk_d5de2ccf`, #169):
  - Added reusable `InviteHost` and `InviteJoiner` APIs in `riftpipe` (`src/sync/invite.rs`) and `riftpipe invite` CLI subcommands (`create`, `join`, `pending`, `approve`, `deny`) over the existing `Restricted` / `JoinRequest` / `TrustLog` flow.
- **Shared WAL segment rotation, bounded local retention, & buildup telemetry** (`tk_d5de2ccf`, #170):
  - Added shared WAL rotation & retention policy in `riftpipe-core` (`1 GiB` native / `64 MiB` OPFS defaults), `Syncer::forget_wal` + `TreePeer::evict_local_wal` oldest-confirmed-then-unconfirmed eviction (never evicting `active_tip`), and `buildup_pct` / `unconfirmed_pct` metrics.
- **Optional per-board WAL telemetry producer, collector, & Postgres/TimescaleDB sink** (`tk_d5de2ccf`, #171, #172, #173):
  - Added signed telemetry manifests, periodic sampler, `TelemetryProducer`, and `riftpipe boards telemetry` CLI controls (three-way opt-in).
  - Added `TelemetryCollector` host (`SyncMode::sink_allowing(["checkpoints/"])`), incremental WAL tailer, `riftpipe telemetry collect` CLI, Postgres/TimescaleDB sink (`riftpipe.telemetry_snapshots`), `/healthz` probe, collector Dockerfile, and Grafana dashboard JSON.
- **Board server multi-arch OCI image & release publishing** (`tk_51bd6169`, #174):
  - Added `deploy/server.Dockerfile` (`linux/amd64`, `linux/arm64`, `debian:bookworm-slim`, non-root `riftpipe` `10001:10001`, `RIFTPIPE_PORTMAPPER=off`) and the `publish-server-image` GHCR job in `.github/workflows/release.yml`.
- **Board server client wake trigger (native + web, head check first)** (`tk_6719228c`, #175):
  - Added sans-I/O head-check and wake/backoff state machine in `riftpipe-core`, native `wake_client` + mesh triggers + `riftpipe server` CLI commands, and browser CORS head-check/wake integration in `riftpipe-web`.

## [0.1.22] - 2026-12-20

### Fixed
- **LinkViewer Hello-first tile-image convergence** (`tk_5e355ddd`, #166):
  - `SyncMsg::is_read_request()` now permits `SyncMsg::StratAdvert { path, .. }` only when `is_image_path(path)` (`.png`), unblocking read-only `LinkViewer` peers after `v0.1.20` `Hello`-first diffing while preserving non-image write gates and text-channel isolation.
  - `Syncer::receive_untrusted_read()` saves and restores `image_answered` alongside `peer_vv` so untrusted/viewer reads never mutate receiver state or poison image digest deduplication.

### Added
- **Structured sync telemetry counters & snapshot** (`tk_d5de2ccf`, #165):
  - Added pure sans-I/O `riftpipe_core::sync::telemetry` (`SyncTelemetryCounters`, `OutQueueStats`, `ConfirmLagStats`, `SyncTelemetrySnapshot`, `TelemetryKind`, `TelemetryClient`, `ConnKind`) and `OutOfSyncTracker::mismatch_resends`.
  - Wired mesh-session counters (`lagged_total`, `assembler_evicted_total`, `hello_sent_total`, `hello_diff_files_total`, `hello_diff_bytes_total`, `state_digest_sent_total`, `resync_req_sent_total`, `mismatch_resends_total`) and `MeshHandle::telemetry_snapshot()` / `BoardStatus::telemetry`.
- **Architecture docs**: optional per-board WAL telemetry design (`docs/telemetry.md`, #164) and 5-layer WAL-for-real-DB architecture (`docs/planned/wal-db-architecture.md`, #167).

## [0.1.21] - 2026-12-20

### Performance
- **WAL `prefix_hash` incremental cache & `TreePeer` stat-skip** (`tk_a2626c3d`, #162):
  - `riftpipe_core::file_types::wal::Replica` caches per-writer incremental `blake3` prefix hashes so `prefix_hash()` / `watermarks()` / `next_seq()` run in O(1) instead of rehashing every frame `0..=upto` on every `Hello` round-trip (~91% of steady-state aggregator CPU).
  - `TreePeer::local_changes_for_rel` caches file metadata `(len, mtime, dev, ino)` with a coarse-mtime safety guard (`>= 2s`) and pre-read length verification to skip re-reading and re-hashing unchanged non-text files during periodic rescans.

## [0.1.20] - 2026-12-20

### Changed
- **`Hello`-first `NeighborUp` diffing & paced out-of-sync recovery** (`PROTOCOL_VERSION = 10`, `tk_2711c87f`, #159): `NeighborUp` now exchanges a compact `Hello` diff instead of unconditionally dumping `full_state()` into the outbound queue; adds a 3-lane priority `OutQueue`, sans-I/O `BulkPacer` for catch-up replies, and periodic/on-demand `StateDigest` / `ResyncRequest` out-of-sync detection with paced full resend.
- **WAL & scoped-sync performance** (`tk_4e755621`, #160):
  - `Replica::apply_remote_frames_tracked` & `Syncer::remote_wal` short-circuit duplicate WAL frames before `linearize()`/`encode_lines()` and emit `Change::WalAppend` on O(delta) causal tail appends instead of rewriting the full file.
  - Native `TreePeer` appends remote `.wal` tail bytes in-place with open-fd stat verification and incremental `blake3` hashing, falling back to atomic tmp+rename on any mismatch or reorder.
  - Scoped peers send wire-compatible `SyncMsg::ScopedHello` carrying their `WirePathFilter`; full peers filter `Hello` replies (before `WAL_REPLY_MAX_BYTES`) and `compare_hello` `we_ahead` checks against the peer's scope, track `PeerScopeTable`, and suppress `StateDigest` / `ResyncRequest` false alarms across scoped/full boundaries.

## [0.1.19] - 2026-12-20

### Added
- Native filesystem event-log store (`riftpipe::sync::events`, gated behind the `events` Cargo feature, enabled in `default` and `tree`) built on `riftpipe_core::sync::events`: `install_id`, `device_id_for`, `with_file_lock`, `append_event` (16 KiB rotation + exclusive segments), and `read_events` (`tk_39e8c209`).
- Cargo feature gates (`mesh`, `tree`, `events`, `dht`, `webrtc`, `http-server`, `ws`, `server`, `manifest`) so slim headless library consumers can build with `--no-default-features --features mesh,tree` or `--features events` (`tk_aff00cdd`).
- First-class read-only / sink sync mode with optional outbound path allow-list (`tk_9465ddb7`).
- Layer 1 `Hello` sync confirmation (`sync_confirmed`) and Layer 2 consumer checkpoints (`tk_bfb2b670`).
- Optional scoped / upstream-only peer sync mode for hub-and-spoke deployments (`tk_917813ae`).

## [0.1.18] - 2026-12-18

### Added
- On-demand board server foundation (protocol v9, cards 1–4):
  - `core` server primitives (`wake`, `head`, `ServerHint`, `InboxOverflow`, `AuthComplete`).
  - Encrypted-at-rest storage adapter, bundle snapshot/restore, and public head object (`src/server/`).
  - `riftpipe server [--always-on]` subcommand, HTTP control plane (`/healthz`, `/info`, `/admin/boards`, `/wake`), multi-board streaming wake coordinator, and `SIGTERM` flush.
- `riftpipe boards status [--json] [<slug>]` exposing per-board `topic`, `fingerprint`, and `SyncHealth` JSON so external consumers stop probing internal dot-files.
- Browser `riftpipe:auth` window event fired whenever `authState()`, `boardMembers()`, or `pendingRequests()` changes (local or remote), letting web apps drop auth polling (`tk_31ba100a`).

### Changed
- **Architecture & thin-layer refactor (`tk_95be7eb4`)**:
  - Organized `core/src/`, `src/`, and `web/src/` into domain folders (`file_types/`, `security/`, `network/`, `sync/`, `storage/`) and split the four largest monolith files into focused submodules.
  - Moved shared sans-I/O logic out of `src/` and `web/` into `riftpipe-core`: event-log format/rotation (`core/src/sync/events.rs`), file-type strategies/`rsync`/`Manifest`/typed `rows` (`core/src/file_types/`), invite & rendezvous state machines, unified `AuthSession` + `auth_store` MAC codec, `RecoveryCoordinator`/`RetryQueue`/witness rules, and sans-I/O `MeshSession` + `board_meta`/`status`.
  - Extracted the `riftpipe` CLI binary into a thin workspace member crate (`cli/`, package `riftpipe-cli`) depending strictly on public `riftpipe` and `riftpipe-core` APIs.
- Bumped `PROTOCOL_VERSION` from 8 to 9.

## [0.1.17] - 2026-12-17

### Added
- Creator-bound claims (`riftpipe-core`, `riftpipe`, `riftpipe-web`):
  - `t2.` (`t2.<base64url>`) versioned board tickets (`TICKET_V2_PREFIX`) and `BoardSecret::CreatorBound { nonce, creator }`
    with `v2` domain-separated KDFs (`TOPIC_V2_CONTEXT`, `AEAD_V2_CONTEXT`, `RENDEZVOUS_KEY_V2_CONTEXT`,
    `RENDEZVOUS_AEAD_V2_CONTEXT`, `WAKE_KEY_V2_CONTEXT`, `HEAD_KEY_V2_CONTEXT`).
  - `TrustEntry::BoundGenesis { founder, delegation, sig }` (appended at variant index 6) and `ClaimDelegation`
    (`delegate`, `nonce`, `sig`, no expiry), encoded as offline `d1.<base64url>` tokens (`ClaimDelegation::decode_token`)
    or broadcast via `MeshMsg::ClaimDelegation` (appended at variant index 11).
  - `.riftpipe-host.v2` (`HOST_FILE_V2`) postcard-encoded host file storing the `version` and optional pending
    `delegated: Option<ClaimDelegation>`.
  - Native CLI commands `riftpipe delegate-claim <dir|board> <device-id> [--force]` (and `riftpipe boards delegate-claim`),
    plus `riftpipe claim <dir|board> [--force]` (`claim-force` control command) to cancel an active unused delegation
    and claim as creator.
  - Browser wasm exports `acceptClaimDelegation(token)` (`d1.`) and `authState()` fields `canClaim`, `creator`, and
    `delegated`.

### Changed
- `PROTOCOL_VERSION` bumped from `7` to `8` (`riftpipe-core`) for appended `TrustEntry::BoundGenesis` and
  `MeshMsg::ClaimDelegation`; `v2` creator-bound boards use `t2.` tickets and `v2` KDF contexts so v7 peers do not
  join them, while legacy v1 bare-hex boards remain compatible with v7 peers.

## [0.1.16] - 2026-12-17

### Added
- Browser perf spans `recovery:read-unlocked-hit` and `recovery:read-unlocked-fallback` (riftpipe/tk_fac7070c).

### Changed
- Lock-free app text reads (`riftpipe-web`, riftpipe/tk_fac7070c): `readFile`, `readFileBytes`, `readFileIn`, and
  `readFileBytesIn` now bypass `RecoveryLock` via a double-checked `readonly` IndexedDB snapshot (`RecoveryState`,
  `TextActivity` counter and 128-entry ring, `record_token`) around a single-attempt OPFS byte read when no recovery
  intent or direct text writer is active on `path`.
- All 6 intent-less OPFS text writers mark `TextActivity` under `RecoveryLock`, self-healing stale `in_flight` markers
  on fallback.
- Older-build gate (`riftpipe-v2-<topic>` shared lock held alongside `riftpipe-recovery-v2-<topic>` and before
  `riftpipe-late-<topic>`) disables unlocked app reads and `KNOWN_RECORDS` whenever an older build tab holds or awaits
  either lock, or `navigator.locks.query()` cannot be inspected. No wire or format change.

## [0.1.15] - 2026-12-17

### Changed
- Catch-up order (`riftpipe-core`, riftpipe/tk_54ec1181): `Hello` replies and `full_state` now send LWW files and
  records (`row.toml`) ahead of text deltas, each section sorted by path, so small structural metadata isn't
  queued behind slow durable text commits on a loaded receiver and `board.md` ships ahead of `tickets/*`.
  No wire or format change.

## [0.1.14] - 2026-12-17

### Added
- Browser perf spans `opfs:recovery-text-paths` and `opfs:clear-record-temps`, and `opfs:known-record-hit` (a
  zero-length span counting the publication check's known-record answers) (riftpipe/tk_89ce1599).

### Changed
- Browser mesh under load (riftpipe/tk_89ce1599): a text check reads the path's text record and its text together
  instead of one after the other. A recovery commit reads its record once, carrying it through every transition and
  over from the check that planned it, instead of reading it again at each transition. Records still come from OPFS
  on every check, never from this tab's known records. No wire or format change.

## [0.1.13] - 2026-12-17

### Added
- Browser perf span `opfs:known-record-miss`: a text-record check that this tab's known records couldn't answer
  and read from OPFS (riftpipe/tk_1325ef64).

### Changed
- Browser mesh under load (riftpipe/tk_1325ef64): a tab keeps one IndexedDB connection to the recovery store
  instead of opening one per recovery-lock hold and per record-token write (reopened after `versionchange`,
  `close`, or a transaction that can't start); a hold reads the text-record token once; a text-record write keeps
  the tab's other known records, re-keyed to the new token, unless another tab wrote a record since they were
  read; a trust refresh still reads the ledger in the recovery lock but skips the trust rebuild when the ledger's
  trust and the stored epochs are what it last installed and no revoke is prepared. New perf spans
  `recovery:record-token` and `recovery:record-token-bump`; `recovery:idb-open` now counts connection opens.
  No wire or format change.

## [0.1.12] - 2026-12-16

### Changed
- Browser invite links: every link is a new invite (riftpipe/tk_828c437d). `createInvite()` no longer reuses this
  device's live invite. `draftInvite()` makes an unrecorded invite and `activateInvite(fragment, target, title,
  byName)` records it when the link is copied, resolving once the record is stored. `createInvite(ttlMs, target,
  title, byName)` does both. `boardInvites()` adds `target`, `title`, `byName` and `mayRevoke`, and
  `parseInviteLink()` adds `id`.
- Invite records carry an optional label signed by their maker (what the link opens, a title, the maker's
  name), APPENDED to the record: older devices skip it. No protocol bump.
- Owner devices delete invite records a day past their expiry (`INVITE_PRUNE_GRACE_MS`).

### Removed
- `INVITE_REUSE_MIN_LEFT_MS` and `reusable_invite`.

## [0.1.11] - 2026-12-16

### Fixed
- Browser: a tab's own text commit no longer wakes its own recovery (riftpipe/tk_397eaa8f). The recovery wake
  reached the tab that posted it too, so every commit re-ran a full retry there, holding the board's recovery lock
  for about a second over every text path; under load that was most of the mesh's retry time. A wake now carries
  its tab's id and that tab's listener skips it; a wake from an older build (no id) still wakes.
- Browser: the once-a-second retry while something is pending checks only the blocked paths, the journal's intents
  and the rest of an unfinished sweep. Startup, a sibling tab's wake and the 30 s idle sweep still sweep every text
  path: a retry checks 8 paths, so the following ticks carry a sweep on until it has checked them all, and run a
  sweep that failed again.

### Added
- Browser perf spans (`globalThis.__riftpipePerf`): `mesh:retry:<reason>` (startup, sibling-wake, sibling-trust,
  lease, idle-sweep, pending) beside `mesh:retry`, and `mesh:path:<input>` (admitted, save, remove, scan, retry)
  beside `mesh:path`.

## [0.1.10] - 2026-12-16

### Changed
- Browser invite links: a waiting requester's invite channel resolve gap now adapts to how long it has waited
  (`ResolveGate::channel`, riftpipe/tk_1b3ba92e). After the existing 2, 5, 10 s quick retries on an empty or
  undialable record, it resolves about every 3 s for the first minute of the wait
  (`CHANNEL_RESOLVE_FAST_GAP_MS`/`CHANNEL_RESOLVE_FAST_WINDOW_MS`), backs off to the previous flat 10 s
  (`CHANNEL_RESOLVE_GAP_MS`), and backs off further, to 30 s, past a 5-minute wait
  (`CHANNEL_RESOLVE_LONG_GAP_MS`/`CHANNEL_RESOLVE_LONG_WAIT_MS`). The fast phase's floor caps a requester at
  `CHANNEL_RESOLVE_MAX_PER_MIN` (20) resolves/minute.

## [0.1.9] - 2026-12-16

### Fixed
- Browser: a link-joined device's claim wait forgets every member's `AuthComplete` when gossip reports dropped
  messages (`Lagged`), not only when that member stops being a neighbor (riftpipe/tk_3956b458). A dropped newer
  `AuthComplete` naming a claim left the older "unclaimed" one in place, so the member's next Hello could end the
  wait as unclaimed and the device could claim and fork itself off the owner's board. Only an `AuthComplete` that
  arrives after the gap counts now. The same goes for a batch of received messages that can't take the storage
  lock, for a Hello received before the loss (still being applied, or waiting to confirm), and for the link's host,
  which after a loss, or once it has sent an `AuthComplete`, counts only by its latest one.

### Added
- Wire: `MeshMsg::AuthCompleteRequest`. After such a loss a waiting browser asks its neighbors every 10 s for a fresh
  `AuthComplete` until it catches up; a browser or CLI that would send one on a new neighbor answers with its auth
  log, `AuthComplete` and a Hello, at most once per neighbor per 5 s. Older peers skip the request.

## [0.1.8] - 2026-12-16

### Changed
- Browser invite links: an owner device that reopens the board lists itself in each live invite's channel record
  within about 2–8 s on the live pkarr relays, down from 10–17 s, so a waiting requester's request shows within
  about 7–13 s (riftpipe/tk_a5966f64). A record publish merges its task's last resolve when that is at most
  `PUBLISH_REUSES_RESOLVE_MS` (10 s) old instead of resolving first, and every resolve and publish goes to all
  pkarr relays at once rather than one after the other. A relay without the key took about 2.5 s to answer each
  resolve.
- Browser logs: each record task logs its first publish's timing (when it had an address, the resolve and each
  relay's PUT, the first accept) and a channel record's first resolve; the invite listener logs when it starts and
  joins its channels.

## [0.1.7] - 2026-12-16

### Changed
- Browser: a link-joined device's claim wait (0.1.6) also ends once the session has caught up with any member that
  holds the board's full auth log, not only the link's host, so a board whose host is gone for good can still be
  claimed (riftpipe/tk_6c0785de). A peer says so with a new APPENDED `MeshMsg::AuthComplete { id, founder }`, sent
  after its trust log and ahead of its Hello, only when its session hosts the board (a browser that made it, the
  CLI on `share`) or has itself caught up this way. A joiner counts it only straight from that peer, and only when
  it names no founder or the one the joiner holds, and forgets it when that peer stops being a neighbor. Older
  peers skip it and count only as the link's host; no protocol bump. SECURITY.md → *Known limits* has the
  reasoning and the window that remains.

## [0.1.6] - 2026-12-16

### Changed
- Browser: `lockBoard()` and `claimWithPasskey()` reject with "Board still syncing: …" on a board this device
  joined by a link until the session has caught up with the link's host (`meshCaughtUpTopic()`). A board already
  known to be claimed still returns `false`, and the host's own session never waits. A claim made before the
  owner's claim arrived forked the claiming device off the board (riftpipe/tk_b5b0eccc). Such a claim also splits
  off a third device that hears it before the owner's claim; that is unchanged, see SECURITY.md → *Known limits*.

## [0.1.5] - 2026-12-16

### Fixed
- Browser invite links: a requester whose owner wasn't reachable yet reached it only after 60–300 s, because its
  channel rendezvous backed off as if the board were idle (riftpipe/tk_a083285c). Now the invite channel's
  resolves are paced by `ResolveGate::channel`: 2, 5 and 10 s apart while the channel record is empty or lists no
  peer with a relay URL, then every `CHANNEL_RESOLVE_GAP_MS` (10 s) while the requester has no peers. A
  requester's request reaches an owner device within about 10 s of that device opening the board. An owner device
  publishes a new invite's channel record as soon as it joins the channel, before its first resolve.

## [0.1.4] - 2026-12-16

### Added
- Expiring invite links (`core::invite`, browser `web/src/invite.rs`; riftpipe/tk_8ee4d876). An invite link's
  fragment is `#inv1.<key>.<board id>.<expires_ms>`: a random invite key, never the board secret. Each invite
  lasts 24 h and is recorded on the board as a signed `invites/<id>.rec`. While the board is open, owner devices
  listen on a private channel derived from each live invite. A requester sends the signed join request that Ask to
  edit uses, and both screens show its `safety_code()`. An Admin (anyone, on an unclaimed board) approves or
  denies. On approval the requester is granted Member, and the board link is sealed to its device key, bound to
  the invite. The requester accepts only a link to the board the invite names. Invites can be revoked, and
  requests are rate-limited. Browser exports: `createInvite`, `boardInvites`, `revokeInvite`, `inviteRequests`,
  `answerInviteRequest`, `requestInvite`, `inviteState`, `cancelInviteRequest`, `parseInviteLink`,
  `boardIdOf`, and the `riftpipe:invite` window event. Native peers don't listen on invites yet. Links that
  carry the board's ticket keep working (SECURITY.md → *Expiring invite links*).

## [0.1.3] - 2026-12-16

### Changed
- Browser: text recovery no longer runs on the mesh receive loop. Messages, anti-entropy Hellos and new-neighbour
  catch-ups queue in order to one worker, which lands them in batches under one recovery-lock hold. A batch hands
  the lock back after 250 ms, or as soon as an app `readFile` in the tab is waiting for it, and the retry sweep
  yields the same way between paths. A held path no longer suppresses anti-entropy, and recovery retries every
  second only while a path is held (else a 30 s sweep). A Hello's publication check reuses the text records this
  tab read or wrote while the board's record token (in the recovery IndexedDB store, set before and after every
  record write) is unchanged, and one recovery-lock hold reads the IndexedDB ledger once. Anti-entropy compares a
  Hello with held paths left out on both sides (`Syncer::compare_hello_excluding`), and each Hello or
  neighbour publication waits in the lane at most once.
  Together these cut how long other peers' edits keep a tab's own reads waiting under load: in comparison runs on
  a loaded mesh, a hashchange join opened the board every time (riftpipe/tk_37b39ae6). Peers joining a loaded mesh
  still open their board more slowly than before the #62 read fence.
- Browser, after a deploy: while a tab on an older build stays open on a board, a newer tab may keep publishing a
  text record the older tab just replaced, until the older tab's wake or for at most 30 s. Reload every tab of the
  board after a deploy (SECURITY.md, late edits).
- Browser: opt-in timing spans for the text lane (`performance.measure`), on only when the page sets
  `globalThis.__riftpipePerf`.

## [0.1.2] - 2026-12-15

### Fixed
- Browser: `readFile` could resolve `null` for a file that exists while a write to that same file was in flight
  (a write closing mid-read makes the read's `File` snapshot unreadable). Reads of a file that is there are now
  retried, so `null` means absent; a file that still can't be read rejects instead (`readFile`, `readFileBytes`,
  `readFileIn`, `readFileBytesIn`).
- `rows.ts`: `Table.patch` treated an unreadable `row.toml` as an empty row and wrote back only the fields it
  changed, dropping every other field. It now throws, writing nothing, when the row file is there but reads as
  `null`.

## [0.1.1] - 2026-12-15

### Changed
- riftboard (`projects/kanban`) moved to its own repo, github.com/earv1/riftboard (AGPL-3.0-only). The gate keeps
  the rust and release lanes; the periodic tier runs riftboard's e2e suite against trunk.

### Fixed
- Browser: an access request ("Ask to join" / "Ask to edit") made while the owner's browser was away or reloading
  never reached it: the owner's inbox stayed empty and the requester showed "waiting" for good. A pending request
  is now re-sent until it's granted: at once when an admin's state arrives, else after 5 s, 15 s, then every 60 s.
  It also survives the requester's reload (still waiting, same safety code).

## [0.1.0] - 2026-12-14

First tagged release, and the first under an open-source license.

### Highlights
- `share`/`join` a file or a folder, and `connect` a folder to a gossip mesh of native and browser peers, over iroh
  QUIC: end-to-end encrypted, with the secret in the ticket.
- Text merges as an eg-walker CRDT (diamond-types); binaries sync by rsync block diff (last writer wins); per-file
  algorithms from `riftpipe.toml` for `share`/`join`.
- `--memory` mode, the `--pipe` JSON-lines protocol and the Neovim bridge, reconnection with catch-up.
- Restricted folders: per-device access, epoch keys and revocation.
- The `riftpipe-core` (CRDT and wire encoding) and `riftpipe-web` (browser/wasm) crates.

### Added
- Release binaries for macOS (arm64, x86_64) and Linux (x86_64, arm64), built by GitHub Actions on each `v*` tag.
- GitHub Actions CI: the Rust tests under a local iroh relay and pkarr relay (`deploy/ci/hermetic-net.sh`), the
  Deno tests, and a wasm check of `web/`.
- CONTRIBUTING.md and this changelog.

### Changed
- License: riftpipe is `MIT OR Apache-2.0` (was Elastic-2.0); `projects/kanban` is `AGPL-3.0-only`.
- Security issues are reported through GitHub private vulnerability reporting (SECURITY.md), not public issues.
