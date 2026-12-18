# riftpipe-core Sans-I/O Boundary & Extraction Plan

> Audit and target architecture for `riftpipe/tk_20464651` (Subtask 1).
> Maps the exact boundary between `core/` (`riftpipe-core`), the native runtime (`src/`), the browser runtime (`web/`), and downstream consumers (`riftpipe` CLI, `npm/`, and `riftboard`).

## 1. Guiding Principles

1. **Sans-I/O in `core/` (`riftpipe-core`)**: Every protocol invariant, merge engine, wire/storage codec, policy decision, cadence/retry schedule, and state transition lives once in `core/` as pure, deterministic, wasm-safe Rust. Time (`now_ms: u64`) and randomness (`rng` / caller-minted IDs & nonces) are passed explicitly as inputs; side effects are returned as plain data enums (`Effect` / `Vec<Effect>`), matching the existing style in `core/src/sync/recovery.rs` (`TextEffect`), `core/src/sync/antientropy.rs`, and `core/src/network/reconnect.rs`.
2. **Thin platform shells (`src/` and `web/`)**:
   - `src/` owns OS filesystem + `flock` locks, OS keychain/secret-tool sealing, `tokio` select loops, `notify` watchers, `iroh` / `iroh-gossip` / `webrtc` / `mainline` DHT / pkarr HTTP transport, and CLI/HTTP/SSE presentation.
   - `web/` owns OPFS, IndexedDB, `localStorage`, `Web Locks` / async lanes, `gloo-timers`, `iroh` relay / `iroh-gossip` / WebRTC JS bindings, `window` custom-event dispatch, and `wasm_bindgen` FFI shims.
3. **Consumer duplication litmus test**: Whenever logic is duplicated between the native `riftpipe` CLI (`src/`) and `riftboard` (or `npm/src/`), treat that as a missing shared primitive in `core/` (for pure format/query/state rules) or on the public `riftpipe` library / `--json` CLI surface (for native-only workspace files). Never maintain parallel TypeScript ports of riftpipe file formats or health state machines.
4. **Dependency discipline for `core/Cargo.toml`**:
   - `core/` must remain pure Rust and `wasm32-unknown-unknown`-clean (no `tokio`, `std::fs`, `iroh`, `web-sys`, `js-sys`, or C/ring deps).
   - Today `core/Cargo.toml` has `serde` + `postcard` and intentionally omits `serde_json` and `toml`.
   - **Rule for new extractions**: Prefer zero new deps where practical (e.g. `events.rs` can format/escape JSONL lines directly or behind a small helper; `rows.rs` can use a core `RowValue` enum instead of `serde_json::Value`). Where full TOML parsing is unavoidable (`manifest.rs`, `rows.rs`, `riftpipe-board.toml`), add pure-Rust `toml` behind a default-on or opt-in Cargo feature (e.g. `manifest`, enabled by `src/` and `web/` only when needed) so wasm bundle size stays controlled.

```mermaid
flowchart TB
    subgraph Consumers["Consumers (thin, app-specific or CLI)"]
        CLI["riftpipe CLI / server (src/main.rs, src/app/, src/boards/)"]
        RB_WEB["riftboard Web UI (SolidJS + kanban-wasm)"]
        RB_CLI["riftboard CLI (Node/TS)"]
    end

    subgraph Runtimes["Platform Runtimes (I/O, clocks, locks, transport)"]
        NATIVE["Native runtime (src/net/, src/sync/, src/security/)<br/>tokio · iroh QUIC · WebRTC · DHT · OS fs · flock · keychain"]
        WEB["Browser runtime (web/src/)<br/>wasm-bindgen · iroh relay · WebRTC · OPFS · IndexedDB · timers"]
    end

    subgraph Core["riftpipe-core (core/src/ — pure, sans-I/O, wasm-safe)"]
        FT["file_types/<br/>text · image · record · wal · strategy · rsync · manifest · rows"]
        SEC["security/<br/>crypto · identity · epoch · invite · auth_session · passkey · ticket"]
        NET["network/<br/>reconnect · rendezvous · wake"]
        SYNC["sync/<br/>Syncer · MeshSession · recovery · antientropy · outqueue · head · events"]
    end

    CLI --> NATIVE
    RB_CLI -. "--json CLI / lib API" .-> NATIVE
    RB_WEB --> WEB
    NATIVE -->|"inputs (msgs, bytes, now_ms)"| Core
    Core -->|"effects (send, persist, timer, notify)"| NATIVE
    WEB -->|"inputs (msgs, bytes, now_ms)"| Core
    Core -->|"effects (send, persist, timer, notify)"| WEB
```

---

## 2. Codebase Baseline

Approximate production line counts (excluding `#[cfg(test)]` modules):
- `core/src/`: ~12.7k prod lines (25 files; `core/src/sync/mod.rs` is 3,375 prod / 7,832 total)
- `src/`: ~22.0k prod lines (49 files; `src/sync/tree.rs` is ~3,400 prod / 7,521 total; `src/sync/mesh.rs` is ~1,500 prod / 2,449 total)
- `web/src/`: ~13.4k prod lines (19 files; `web/src/network/gossip/mod.rs` is 1,345 prod / 5,205 total; `web/src/sync/recovery.rs` is ~1,700 prod / 4,053 total; `web/src/network/gossip/text_recovery.rs` is 1,085 prod / 3,141 total)
- `npm/src/`: ~515 lines (`rows.ts` 443, `auth.ts` 72) plus `riftboard` CLI ports (`eventLog.ts`, `cliEvents.ts`, `boardList.ts`, `boardTopic.ts`, `syncState.ts`, `query.ts`).

---

## 3. Audit of the Six Areas

### Area 1 — Event Log Format, Rotation & Coalescing

**Current state & duplication**:
- `web/src/storage/events.rs` mixes pure event-log pathing, segment rotation (`SEGMENT_MAX_BYTES = 16 * 1024`), JSONL formatting, merge filtering, and delete-payload construction with OPFS I/O, `setTimeout` debouncing, and `wasm_bindgen` calls.
- `riftboard/src/history/eventLog.ts` is an explicit TypeScript port of `web/src/storage/events.rs` (commented as such), consumed by `riftboard/cli/cliEvents.ts` because native `riftpipe` has no event-log primitive.

**File & function map**:
| Layer | Current location | Symbols | Disposition |
| --- | --- | --- | --- |
| **Move to `core/`** | `web/src/storage/events.rs` | `SEGMENT_MAX_BYTES` (`16 * 1024`), `EVENTS_DIR`, `DEBOUNCE_MS`, `REPUSH_MS`, `path_log_dir`, `valid_log_dir`, `events_dir`, `log_path`, `segment_path`, `next_segment_seq`, `plan_append`, `event_line`, `should_log_merge`, `delete_log_data`, coalescing/debounce state | Move to `core/src/sync/events.rs` |
| **Keep in `web/`** | `web/src/storage/events.rs` | OPFS `read_file`/`write_file`, `gloo_timers`/`setTimeout` handle, `tree_sync::push_lww`, `wasm_bindgen` `log_event`/`flush_events` | Thin I/O shell over `core::sync::events` |
| **Add to `src/` (follow-up)** | `src/sync/` or `src/main.rs` | Native file-backed event append + optional `riftpipe events append` CLI verb | Enables retiring `riftboard/src/history/eventLog.ts` & unblocks `tk_214fe44b` |

**Proposed sans-I/O shape (`core/src/sync/events.rs`)**:
```rust
pub const SEGMENT_MAX_BYTES: usize = 16 * 1024;
pub const DEBOUNCE_MS: u64 = 500;
pub const REPUSH_MS: u64 = 5_000;

pub enum AppendPlan {
    /// Write `content` to the active `events/<device>.jsonl`.
    AppendActive { path: String, content: String },
    /// Rotate current active log into `archive_path` (`events/<device>-<seq>.jsonl`),
    /// then start a fresh active log with `fresh_content`.
    Rotate {
        archive_path: String,
        archive_content: String,
        active_path: String,
        fresh_content: String,
    },
}

pub fn plan_append(
    log_dir: &str,
    device_hex: &str,
    existing_active: &str,
    existing_segments: &[String],
    line: &str,
) -> Result<AppendPlan, EventLogError>;

pub fn event_line(ts_ms: u64, device_hex: &str, kind: &str, data_json: &str) -> String;
pub fn should_log_merge(path: &str) -> bool;
pub fn delete_log_data(path: &str) -> String;
```

---

### Area 2 — File-Type Strategies, Rsync, Manifest & Typed Row Queries

**Current state & duplication**:
- `core/src/file_types/` already holds the core CRDT/codec engines: `text` (`EgWalkerText`), `binary/image` (`TileImage`), `record` (field LWW), and `wal` (`Replica`, `Frame`).
- Pure strategy and query logic is stranded in `src/`:
  - `src/file_types/strategy.rs`: `SyncStrategy` trait and `Kind` enum (`Text`, `Image`, `Record`, `Wal`, `Rsync`, `Lww`).
  - `src/file_types/binary/rsync.rs`: `BLOCK = 1024`, rolling Adler-like checksum, blake3 block matching, delta apply, and LWW fallback — 100% pure Rust (zero `std::fs` or `tokio`).
  - `src/file_types/text/mod.rs`, `record/lww_record.rs`, `binary/image.rs`, `wal/mod.rs`: thin `SyncStrategy` wrappers around `core/src/file_types/*`.
  - `src/sync/manifest.rs`: `Manifest`, `Rule`, `TableSpec`, `FieldType`, glob matching, path→strategy resolution — pure Rust except for one `Manifest::load(path)` wrapper calling `std::fs::read_to_string`.
  - `src/file_types/record/rows.rs`: `ROW_FILE = "row.toml"`, `is_valid_id`, typed value decoding (`FieldType`), filter/sort query evaluation — mixes pure parsing/filtering with `std::fs::read_dir` walking and `serde_json::Value`.
- `npm/src/rows.ts` (443 lines, vendored into `riftboard/vendor/riftpipe/rows.ts` and used by `riftboard/cli/query.ts`) duplicates `rows.rs` + `manifest.rs` parsing, typing, filtering, and sorting in TypeScript.

**File & function map**:
| Layer | Current location | Symbols | Disposition |
| --- | --- | --- | --- |
| **Move to `core/`** | `src/file_types/strategy.rs` | `SyncStrategy`, `Kind`, strategy wire delta/state traits | Move to `core/src/file_types/strategy.rs` |
| **Move to `core/`** | `src/file_types/binary/rsync.rs` | `BLOCK`, `RsyncStrategy`, rolling checksum + blake3 delta/apply | Move to `core/src/file_types/binary/rsync.rs` |
| **Move to `core/`** | `src/file_types/{text,record/lww_record,binary/image,wal}` | `SyncStrategy` impls | Move/merge into `core/src/file_types/*` |
| **Move to `core/`** | `src/sync/manifest.rs` | `Manifest::parse(&str)`, `Rule`, `TableSpec`, `FieldType`, glob matcher, `strategy_for(path)` | Move to `core/src/file_types/manifest.rs` (feature-gated `toml` if needed) |
| **Move to `core/`** | `src/file_types/record/rows.rs` | `ROW_FILE`, `is_valid_id`, `RowValue`, `parse_row`, `Query`, `Filter`, `Sort`, `eval_query` | Move to `core/src/file_types/record/rows.rs` |
| **Keep in `src/`** | `src/file_types/backing.rs`, `src/sync/manifest.rs`, `src/file_types/record/rows.rs` | `std::fs` manifest load, directory walking for `row.toml`, `Backing` file handles, `riftpipe query` JSON/table output | Thin filesystem & CLI adapter |

**Proposed sans-I/O shape (`core/src/file_types/`)**:
```rust
// core/src/file_types/record/rows.rs
#[derive(Debug, Clone, PartialEq)]
pub enum RowValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<RowValue>),
}

pub struct RowRecord {
    pub id: String,
    pub fields: BTreeMap<String, RowValue>,
    pub raw_body: Option<String>,
}

pub fn parse_row(id: &str, toml_text: &str, spec: Option<&TableSpec>) -> Result<RowRecord, RowError>;
pub fn query_rows<'a>(rows: &'a [RowRecord], q: &Query) -> Vec<&'a RowRecord>;
```
This removes `serde_json::Value` from the query engine core (native `src/` converts `RowValue → serde_json::Value` at the CLI boundary; `web/` can expose `query_rows` to JS/TS directly via wasm if needed, and `tk_214fe44b` can diff two `RowRecord`s directly in `core/`).

---

### Area 3 — Text Recovery Coordination, Retry/Hold Queue & Publication Fencing

**Current state & duplication**:
- `core/src/sync/recovery.rs` (1,156 prod lines) already owns the foundational data model and single-step transition function: `RecoveryState`, `TextIntent`, `Projection`, `ProjectionPhase`, `VisibleBase`, `ProducerBase`, `ReadyFence`, `DraftTextInput`, `TextDraft`, `TextEffect`, `next_text_effect`, `record_proves_intent`.
- However, the *coordination and scheduling state machine* around `next_text_effect` is still implemented twice — with subtle divergences — across four files:
  - `src/sync/recovery.rs`: `TextRecovery` (alias/hold tracking, `Barrier`, `check_other_namespaces`, atomic record persistence).
  - `src/sync/tree.rs`: `retry_text`, `install_text_intent`, `draft_text`, `draft_confirmed_delete`, `observe_text` (empty-over-tomb & follow-up rules).
  - `web/src/sync/recovery.rs` (~1,700 prod lines): `RecoveryLock`, `TextActivity`, `run_text`, `plan_text`, `fence_producer`, `resume_intent`, `observe_ready`, `read_visible_text` (projection witness comparison).
  - `web/src/network/gossip/text_recovery.rs` (1,085 prod lines): `MeshText`, `Work`/`Sweep`, `RetryReason`, `DirectHello`, `LANE_HOLD_BUDGET_MS = 250.0`, `checked_publication_locked`, `check_cached_path`.

**File & function map**:
| Layer | Current location | Symbols | Disposition |
| --- | --- | --- | --- |
| **Already in `core/`** | `core/src/sync/recovery.rs` | `RecoveryState`, `TextIntent`, `Projection`, `ReadyFence`, `TextDraft`, `TextEffect`, `next_text_effect`, `record_proves_intent` | Retain as core kernel |
| **Move to `core/`** | `src/sync/recovery.rs`, `src/sync/tree.rs` | Hold/alias set (`TextRecovery` pure state), `observe_text` empty-over-tomb & confirmed-delete drafting rules, retry decision predicates | Move into `core/src/sync/recovery/` (`coordinator.rs`, `retry.rs`, `witness.rs`) |
| **Move to `core/`** | `web/src/sync/recovery.rs`, `web/src/network/gossip/text_recovery.rs` | `plan_text` decision tree, projection witness classification (`Installed`/`NotInstalled`/`Diverged`), `Work`/`Sweep`/`RetryReason` queue, publication-gate check (`can_publish_path`), `LANE_HOLD_BUDGET_MS` | Unify into `core/src/sync/recovery/` |
| **Keep in `src/` & `web/`** | `src/sync/recovery.rs`, `web/src/sync/recovery.rs`, `web/src/network/gossip/text_recovery.rs` | `flock`/temp-file `write_private`, OPFS `RecoveryLock`/Web Locks, async `MeshText` lane serializer, `performance.now()` / `Instant::now()` budget measurement | Thin I/O + lock executor |

**Proposed sans-I/O shape (`core/src/sync/recovery/coordinator.rs`)**:
```rust
pub enum RecoveryInput {
    LocalEdit { path: String, text: String, base: VisibleBase },
    LocalDelete { path: String, confirmed: bool },
    RemoteApplied { path: String, change: Change },
    StorageLoaded { path: String, record: Lookup<DurablePath>, visible: Option<String> },
    ProjectionWritten { path: String, id: u64 },
    RecordCommitted { path: String, id: u64 },
    RetryTick { now_ms: u64 },
}

pub enum CoordinatorEffect {
    LoadPath { path: String },
    WriteRecord { path: String, record: DurablePath },
    WriteVisible { path: String, content: Option<String>, projection_id: u64 },
    PersistState(RecoveryState),
    Publish(Vec<SyncMsg>),
    FenceProducer { path: String, fence: ReadyFence },
    SetPathHeld { path: String, held: bool },
    ScheduleSweep { after_ms: u64, reason: RetryReason },
}

pub struct RecoveryCoordinator {
    state: RecoveryState,
    holds: BTreeMap<String, HoldState>,
    retries: RetryQueue,
}
```
Native (`src/sync/tree.rs`) and web (`web/src/sync/recovery.rs` + `text_recovery.rs`) become loops that acquire their platform lock, feed `RecoveryInput`, and interpret `Vec<CoordinatorEffect>`.

---

### Area 4 — Invite & Rendezvous Policy

**Current state & duplication**:
- **Invite**: `core/src/security/invite.rs` (671 prod lines) already holds the crypto, wire framing, `InviteRecord`, `InviteLink`, and timing constants. However, `web/src/security/invite.rs` (767 prod lines) owns all host/joiner lifecycle policy: `TICK_MS`, `RECORDS_EVERY_MS`, `PRUNE_EVERY_MS`, `PRUNE_MAX`, record pruning (`prune_records`), active-channel reconciliation (`sync_channels`), and `request_invite` retry/expiry state. Native `src/` has no invite host/joiner yet; porting today would copy `web/src/security/invite.rs`.
- **Rendezvous**: `core/src/network/rendezvous.rs` (613 prod lines) already holds `Record`, `Entry`, `ResolveGate`, sealing, and cadence constants. Yet both `src/net/rendezvous.rs` and `web/src/network/rendezvous.rs` (682 prod lines) duplicate:
  - Key & record helpers: `board_key`, `entry_of`, `addr_of`, `open_packet`, `sign_record`, `RecordKind`.
  - The resolve → merge → publish → verify (`VERIFY_DELAY_MS`) state machine and retry scheduling.

**File & function map**:
| Layer | Current location | Symbols | Disposition |
| --- | --- | --- | --- |
| **Move to `core/`** | `web/src/security/invite.rs` | `TICK_MS`, `RECORDS_EVERY_MS`, `PRUNE_EVERY_MS`, `PRUNE_MAX`, `prune_records`, channel diff (`sync_channels`), host inbox + joiner retry/expiry FSM | Move to `core/src/security/invite.rs` (`InviteHostMachine`, `InviteJoinMachine`) |
| **Keep in `web/`** | `web/src/security/invite.rs` | OPFS record read/write, `gossip::Node` subscribe/broadcast, `gloo_timers`, `riftpipe:invite` DOM event | Thin executor |
| **Move to `core/`** | `src/net/rendezvous.rs`, `web/src/network/rendezvous.rs` | `board_key`, `entry_of`, `addr_of`, `open_packet`, `sign_record`, `RecordKind`, `VERIFY_DELAY_MS`, resolve-merge-publish-verify FSM | Move to `core/src/network/rendezvous.rs` (`RendezvousMachine`) |
| **Keep in `src/` & `web/`** | `src/net/rendezvous.rs`, `web/src/network/rendezvous.rs` | `mainline` DHT + pkarr HTTP relay (native), `iroh-dns` resolver/publisher + `gloo_timers` (web), `EndpointAddr` ↔ core `PeerAddr` conversion | Thin transport adapters |

**Proposed sans-I/O shapes**:
```rust
// core/src/security/invite.rs
pub enum InviteHostEffect {
    SubscribeTopic([u8; 32]),
    UnsubscribeTopic([u8; 32]),
    Broadcast { topic: [u8; 32], frame: Vec<u8> },
    PersistRecord(InviteRecord),
    DeleteRecord([u8; 32]),
    ApproveMember(JoinRequest),
    NotifyUi,
    ScheduleTick { at_ms: u64 },
}

// core/src/network/rendezvous.rs
pub enum RendezvousEffect {
    LookupTxt { key: [u8; 32] },
    PublishTxt { key: [u8; 32], signed_packet: Vec<u8> },
    SeedPeers(Vec<Entry>),
    ScheduleTick { at_ms: u64 },
}
```
Notice `EndpointAddr` (an `iroh` type) does not enter `core/`: `core/src/network/rendezvous.rs` already has its own `Entry` (`node_id: [u8; 32]`, `relay_url: Option<String>`, `addrs: Vec<String>`), so `entry_of` / `addr_of` become trivial 5-line conversions in each runtime.

---

### Area 5 — Board Auth Session & Mesh / Gossip / Tree-Sync Driver

**Current state & duplication** (largest duplication in the repository):
- `core/src/sync/mod.rs` already owns `Syncer`, `SyncMsg`, `MeshMsg`, `HelloCmp`, `MeshAssembler`, `encode_mesh_frames`, `VersionMonitor`, `AuthCompleteAnswers`, plus sibling modules `antientropy.rs`, `head.rs`, `outqueue.rs`, and `core/src/security/{identity,epoch}.rs` (`TrustLog`, `EpochBook`, `AskReannounce`, `AuthResend`, `AccessResend`).
- **Duplication 5a — Board Auth Controller**: Both `src/sync/tree.rs` (`TreePeer` auth half, lines 444–1550) and `web/src/network/gossip/mod.rs` (`Auth` + `ordered_auth` + `TrustAction`, lines 340–1345) independently assemble the exact same controller on top of `TrustLog` + `EpochBook`:
  - `add_trust`, `store_entry`/`store_trust`, `access_repair`, `locked`, `set_claimed_hint`, `mode`, `writes_held`, `auth_catchup`, `auth_resend`, `maintain`/`maintenance`, `followups`/`epoch_followups`, `accept`/`route`, `sign_mesh`/`sign_local`, `grant`/`revoke`/`set_access`/`claim`, `pending_requests`, `members`, `ingest_request`, `release_if_unheld`/`after_trust_change`.
  - `src/security/auth_store.rs`'s authenticated postcard+BLAKE3 MAC framing (`Body`, `encode`, `decode`, `trust_id`, `announce_id`) is pure Rust and mirrors `web`'s `trust_entry_id` + persisted trust/epochs.
- **Duplication 5b — Mesh Session Driver**: Both `src/sync/mesh.rs` (~1,500 prod lines) and `web/src/network/gossip/mod.rs` (~1,345 prod lines) wire the exact same gossip session loop around `Auth` + `Syncer` + `AntiEntropy` + `OutQueue` + `MeshAssembler` + `VersionMonitor` + `Rejoin` + `AuthCompleteAnswers` + `PeerBook`:
  - `neighbor_up_catchup`, `auth_catchup`, `NeighborDown` → `Rejoin` backoff, anti-entropy escalation on `Lagged`/eviction/shedding, outbound coalescing & chunk framing, and held-path publication gating (`without_blocked_paths`).
- **Link-sync (`web/src/sync/tree_sync.rs` & `src/sync/tree.rs`)**: Pairwise link-sync (`TreeSync` in web, `tree::run` in native) is already much thinner because it delegates directly to `Syncer`. Unifying `AuthSession` + `MeshSession` keeps pairwise link-sync simple and eliminates drift between mesh and link modes.

**File & function map**:
| Layer | Current location | Symbols | Disposition |
| --- | --- | --- | --- |
| **Move to `core/`** | `src/sync/tree.rs` (L444–1550), `web/src/network/gossip/mod.rs` (L340–1345) | `Auth` / `TreePeer` auth state, `TrustAction`, `ordered_auth`, `add_trust`, `accept`/`route`, `sign_mesh`/`sign_local`, `auth_catchup`, `auth_resend`, `access_repair`, `maintain`, `followups`, `writes_held`, `ingest_request` | Unify into `core/src/security/auth_session.rs` (`AuthSession`, `AuthEffect`) |
| **Move to `core/`** | `src/security/auth_store.rs` | `AuthState`, `trust_id`, `announce_id`, MAC-framed `encode`/`decode`, read-union merge | Move codec to `core/src/security/auth_session.rs` (or `auth_codec.rs`) |
| **Move to `core/`** | `src/sync/mesh.rs`, `web/src/network/gossip/mod.rs` | `neighbor_up_catchup`, `NeighborUp`/`NeighborDown`/`Lagged`/frame-ingest/tick orchestration over `AuthSession` + `Syncer` + `AntiEntropy` + `OutQueue` + `MeshAssembler` + `VersionMonitor` + `Rejoin` + `PeerBook` | Unify into `core/src/sync/session.rs` (`MeshSession`, `MeshInput`, `MeshEffect`) |
| **Keep in `src/` & `web/`** | `src/sync/mesh.rs`, `src/sync/tree.rs`, `src/security/auth_store.rs`, `web/src/network/gossip/mod.rs`, `web/src/sync/tree_sync.rs` | `iroh`/`iroh-gossip` streams, `tokio::select!`, `notify` watcher, OS `0600` file writes, `localStorage`/OPFS/IndexedDB storage, `window` events (`riftpipe:auth`, `riftpipe:mesh-status`), `wasm_bindgen` globals | Thin transport/storage/UI adapters |

**Proposed sans-I/O shapes**:
```rust
// core/src/security/auth_session.rs
pub enum TrustAction {
    Claim { delegation: Option<ClaimDelegation> },
    ClaimWithPasskey(PasskeyCredential),
    Grant(DeviceId),
    Revoke(DeviceId),
    SetAccess(AccessMode),
    LinkByPasskey { cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
}

pub struct AuthEffects {
    pub send: Vec<(Scope, MeshMsg)>,
    pub admitted_sync: Vec<SyncMsg>,
    pub persist_auth: bool,
    pub auth_changed: bool,      // drives riftpipe:auth (tk_31ba100a)
    pub writes_unheld: bool,     // trigger full-state release
    pub claimed_marked: bool,
}

// core/src/sync/session.rs
pub enum MeshInput {
    NeighborUp { peer: [u8; 32], now_ms: u64 },
    NeighborDown { peer: [u8; 32], now_ms: u64 },
    GossipFrame { from: [u8; 32], bytes: Vec<u8>, now_ms: u64 },
    GossipLagged { now_ms: u64 },
    LocalSync(Vec<SyncMsg>),
    TrustAction { action: TrustAction, now_ms: u64 },
    Tick { now_ms: u64 },
}

pub enum MeshEffect {
    SendFrames { scope: Scope, frames: Vec<Vec<u8>> },
    ApplyLocalChanges(Vec<Change>),
    PersistAuth(AuthState),
    PersistPeerBook(PeerBook),
    DialPeers(Vec<[u8; 32]>),
    TriggerRendezvousResolve,
    LinkStatusChanged { state: LinkState, peers: usize, blocked: Option<&'static str> },
    AuthChanged,
    ProtocolMismatch(Vec<PeerVersion>),
}
```
Notice how `AuthEffects::auth_changed` / `MeshEffect::AuthChanged` makes `tk_31ba100a` (`riftpipe:auth` replacing `riftboard`'s 2s poll) a direct, guaranteed consequence of the core state machine rather than a set of ad-hoc DOM dispatch sites.

---

### Area 6 — CLI vs `riftboard` Consumer Duplication

Applying the owner's litmus test across `src/`, `npm/src/`, and `riftboard/cli/` reveals **six concrete duplications**, splitting cleanly into two categories:

| # | Duplicated logic | `riftpipe` location | Consumer duplicate | Root cause & fix |
| --- | --- | --- | --- | --- |
| 1 | Event-log format, 16 KiB segment rotation, JSONL framing | `web/src/storage/events.rs` | `riftboard/src/history/eventLog.ts`, `riftboard/cli/cliEvents.ts` | Missing `core` primitive → **Slice 1** (`core/src/sync/events.rs`) + native append helper |
| 2 | Typed `row.toml` decoding, manifest table specs, query filter/sort | `src/file_types/record/rows.rs`, `src/sync/manifest.rs` | `npm/src/rows.ts` (vendored in `riftboard/vendor/riftpipe/rows.ts`), `riftboard/cli/query.ts` | Missing `core` primitive → **Slice 2** (`core/src/file_types/{manifest,record/rows}.rs`) |
| 3 | Board slug validation & synced `riftpipe-board.toml` metadata | `src/boards/list.rs` (`is_valid_slug`, `slugify`, `fallback_slug`), `src/boards/meta.rs` (`clean_name`, `render`, `parse`) | `riftboard` web (`boardFormat.ts` / slug rules) & CLI | Small pure rules shared by web + native → move pure slug/meta rules to `core/src/sync/board_meta.rs` (**Slice 6B**) |
| 4 | Sync health classification (live vs stale vs reconnecting vs blocked) | `src/sync/status.rs` (`SyncStatus`, `SyncTracker`), `src/boards/cmd.rs` (`RunStatus`, `BoardRunState`) | `riftboard/cli/syncState.ts` (re-parses `.riftpipe-sync.json`, `boards-run.json`, `.riftpipe-peer.lock`, `boards-run.lock`) | Missing pure health projection + missing `riftpipe boards status --json` → **Slice 6B** |
| 5 | Board registry (`boards.toml`) & XDG config dir discovery | `src/boards/list.rs` (`config_dir`, `boards_root`, `BoardList`) | `riftboard/cli/boardList.ts` | Native-only config file; consumer parsed it directly instead of calling `riftpipe boards list --json` (which already exists) or a native library API → **Slice 6B** (document & stabilize `--json` contract; do **not** put XDG/TOML host registry into wasm `core/`) |
| 6 | `.riftpipe-sync/<topic>/` scanning & auth CLI wrapper | `src/sync/tree.rs` (`SYNC_DIR`), `src/main.rs` (`requests`/`members`/`approve`/`grant`/`revoke`) | `riftboard/cli/boardTopic.ts`, `npm/src/auth.ts` | Consumer probes private `.riftpipe-sync/<topic>/` internals because no public status/topic `--json` output exposes the board topic/fingerprint → expose `topic` + `fingerprint` in `riftpipe boards list --json` / `boards status --json` (**Slice 6B**) |

**Key boundary insight for Area 6**:
- Items 1, 2, 3, and the pure health projection of 4 belong in `core/` (or pure `core` types) because both native and browser/TS runtimes need identical semantics.
- Items 5 and 6 (XDG paths, `boards.toml`, `flock` liveness probes, `.riftpipe-control` IPC) are **native-host concerns**, not wasm-core concerns. They stay in the native `riftpipe` library (exposed via stable public Rust API + `--json` CLI verbs) so `riftboard` CLI stops reaching into private dot-files and `tk_e4d323c8` (splitting `riftpipe` CLI into a thin crate) has a clean library surface.

---

## 4. Ordered PR Slices

Ordered by **leverage ÷ merge-conflict risk**, taking `tk_c7948172` (monolith splits) into account.

| Order | Card | Slice | Target `core/` module(s) | Primary files refactored | Overlap with `tk_c7948172` | Unblocks |
| --- | --- | --- | --- | --- | --- | --- |
| **1** | `tk_53aa4edb` | **Event log format, rotation & coalescing** | `core/src/sync/events.rs` | `web/src/storage/events.rs` | **None** — start immediately | Native event append, retiring `riftboard/src/history/eventLog.ts`, `tk_214fe44b` |
| **2** | `tk_c1af46a4` | **File-type strategies, rsync, manifest & typed rows** | `core/src/file_types/{strategy,manifest,binary/rsync,record/rows}.rs` | `src/file_types/*`, `src/sync/manifest.rs` | **None** — start immediately (can run in parallel with Slice 1) | Shared manifest/row engine for `web/` & `tk_214fe44b`; retires `npm/src/rows.ts` duplication |
| **3** | `tk_ba4b1bf5` | **Invite cadence/pruning & rendezvous publish-verify FSMs** | `core/src/security/invite.rs`, `core/src/network/rendezvous.rs` | `web/src/security/invite.rs`, `src/net/rendezvous.rs`, `web/src/network/rendezvous.rs` | **None** — start immediately | Eliminates cross-runtime rendezvous drift; enables native invite hosting/joining |
| **4** | `tk_ae4209ef` | **Unified board `AuthSession` & auth codec** | `core/src/security/auth_session.rs` | `src/sync/tree.rs` (auth submodule), `src/security/auth_store.rs`, `web/src/network/gossip/mod.rs` (auth submodule) | **High** — land *after* `tk_c7948172` splits `tree.rs` & `gossip/mod.rs` | Deduplicates ~1,000 prod lines; unlocks `tk_31ba100a` (`riftpipe:auth`) & Slice 6A |
| **5** | `tk_14455b78` | **Text recovery coordinator, retry/hold queue & publication fencing** | `core/src/sync/recovery/` | `src/sync/recovery.rs`, `src/sync/tree.rs` (text submodule), `web/src/sync/recovery.rs`, `web/src/network/gossip/text_recovery.rs` | **High** — land *after* `tk_c7948172` splits `recovery.rs` & `text_recovery.rs` | Single source of truth for crash/reload recovery invariants across native & browser |
| **6** | `tk_7e1f73bf` | **Sans-I/O `MeshSession` driver + consumer status/board-meta primitives** | `core/src/sync/session.rs`, `core/src/sync/board_meta.rs`, `core/src/sync/status.rs` | `src/sync/mesh.rs`, `web/src/network/gossip/mod.rs`, `src/boards/{list,meta,cmd}.rs`, `src/sync/status.rs` | **High** (Part A) / **Low** (Part B) — land *after* Slice 4 & `tk_c7948172` | Unifies mesh loops; eliminates `riftboard/cli/` dot-file probing; unblocks `tk_e4d323c8` (CLI crate split) |

**Recommended first slice**: **Slice 1 (Event log)**. It is small (~180 prod lines moved), completely disjoint from `tk_c7948172`, directly tests the sans-I/O effect boundary on `web/`, and unlocks both `tk_214fe44b` and retiring `riftboard`'s TS port. Slice 2 and Slice 3 can proceed right alongside or immediately after Slice 1 while `tk_c7948172` splits the four monoliths.

---

## 5. Sequencing with `tk_c7948172` & Related Work

`tk_c7948172` performs **pure mechanical, no-behavior-change submodule splits** on four monoliths:
1. `core/src/sync/mod.rs` (7.8k lines)
2. `src/sync/tree.rs` (7.5k lines)
3. `web/src/network/gossip/mod.rs` + `web/src/network/gossip/text_recovery.rs` (5.2k + 3.1k lines)
4. `web/src/sync/recovery.rs` (4.1k lines)

**Sequencing rule**:
- **Do not** run Slices 4, 5, or 6A concurrently with `tk_c7948172` — moving logic out of unsplit monoliths while another branch splits the same files guarantees painful merge conflicts.
- **Do** run Slices 1, 2, and 3 **before or in parallel with** `tk_c7948172` — their target files (`web/src/storage/events.rs`, `src/file_types/*`, `src/sync/manifest.rs`, `web/src/security/invite.rs`, `{src/net,web/src/network}/rendezvous.rs`) have zero overlap with `tk_c7948172`.
- Once `tk_c7948172` isolates the `auth`, `recovery`, and `mesh` submodules inside `src/sync/` and `web/src/`, Slices 4 → 5 → 6 become clean, surgical replacements of single submodules.

```mermaid
flowchart LR
    subgraph Now["Parallel Track A (no conflict with tk_c7948172)"]
        S1["Slice 1: Event log in core"]
        S2["Slice 2: Strategies, rsync, manifest, rows in core"]
        S3["Slice 3: Invite & rendezvous FSMs in core"]
    end

    subgraph Split["Parallel Track B"]
        SPLIT["tk_c7948172: Mechanical split of 4 monoliths"]
    end

    subgraph After["Sequential Track C (after tk_c7948172)"]
        S4["Slice 4: AuthSession & auth codec in core"]
        S5["Slice 5: Text recovery coordinator in core"]
        S6["Slice 6: MeshSession + consumer status/meta APIs"]
    end

    subgraph Downstream["Downstream Cards"]
        EV["tk_214fe44b: Auto-capture write-diff events"]
        AUTH["tk_31ba100a: riftpipe:auth window event"]
        CLI["tk_e4d323c8: Split riftpipe CLI into thin crate"]
    end

    S1 --> EV
    S2 --> EV
    SPLIT --> S4
    SPLIT --> S5
    S4 --> S6
    S4 --> AUTH
    S6 --> CLI
```

---

## 6. Explicit Non-Goals

These intentionally stay **outside** `riftpipe-core`:
- **Async runtime & transport traits**: Do not introduce `async-trait`, `futures` streams, `iroh` types (`EndpointAddr`, `TopicId`, `SecretKey`), `webrtc`, or HTTP/DNS clients into `core/`. Runtimes translate transport events into plain bytes / `[u8; 32]` peer IDs.
- **Filesystem, locking, and secret-storage backends**: OS `std::fs`, `flock` (`control.rs`, `BoardListLock`), OS keychain / `secret-tool` / `0600` files (`src/security/secrets.rs`), OPFS, IndexedDB, `localStorage`, and Web Locks stay in `src/` and `web/`.
- **Native multi-board daemon & XDG layout**: `boards.toml` file I/O, `boards run` process supervision, `RIFTPIPE_CONFIG_DIR`/`XDG_CONFIG_HOME`, and `.riftpipe-control` local IPC belong in the native `riftpipe` library / CLI layer, not in wasm-compiled `core/`.
- **App/domain semantics**: Kanban nouns (cards, columns, comments, English event descriptions in `riftboard/src/history.ts`) stay in `riftboard`. `core/` stays strictly app-generic.
- **Behavior or wire-protocol changes during extraction**: Every PR slice must preserve existing wire compatibility (`PROTOCOL_VERSION = 9`), persisted storage formats, and test assertions (both native `cargo test` and wasm tests).
