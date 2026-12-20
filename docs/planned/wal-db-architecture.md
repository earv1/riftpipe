# Hardening `riftpipe` WAL for a Production Database — Architecture

**Status:** Planned architecture (card `riftpipe/tk_e3b28ae8`). Builds on [`wal-db.md`](wal-db.md) (what is shipped today), [`db-integration.md`](db-integration.md) (DB engine survey), and [`../telemetry.md`](../telemetry.md) (two-layer confirmation, segmented WALs, and retention caps).

---

## 1. Executive Summary & Honest Scope

Riftpipe's current `.wal` implementation (`core/src/file_types/wal/mod.rs`, `SyncMsg::WalFrames`) is a **multi-writer, causal-DAG append-only log** with deterministic `(writer, seq)` linearization. It converges cleanly across offline peers, but it was designed for lightweight event streams and shell-friendly `.wal` files — **not** for backing an ACID database.

Compared to PostgreSQL's WAL, Riftpipe's WAL differs on a fundamental axis:
- **PostgreSQL's WAL** is a **single-leader, physically immutable, fsync-before-commit** redo log. Once a transaction commits at an LSN, its position in history never changes, and constraints (`UNIQUE`, `FOREIGN KEY`, `CHECK`) are enforced synchronously before commit.
- **Riftpipe's WAL** is a **leaderless, multi-writer logical log**. Offline peers append independently; when they reconnect, a concurrent frame can sort *earlier* in the canonical linearization than frames already observed locally.

You should **not** try to turn a leaderless P2P log into a drop-in synchronous ACID primary without adding consensus (Raft/Paxos). However, you **can** make Riftpipe's WAL solid enough to back two genuinely production-grade database architectures:

1. **Single-writer P2P replicated database** (closest to Postgres logical replication / Litestream, but over iroh P2P): one writer owns commits; read replicas receive a strictly monotonic append-only stream with zero re-ordering, zero rewind, and cryptographic provenance.
2. **Multi-writer local-first database** (Autobase / ElectricSQL / event-sourced SQLite or DuckDB): every replica writes logical transactions to the replicated WAL and maintains a **local disposable SQLite/DuckDB materialized view**, using either commutative/CRDT-safe logical ops (zero-rewind fast path) or checkpointed rewind-and-replay for general ordered reducers.

This document specifies the five architectural layers required to bridge the gap from today's `.wal` prototype to a database-grade replication engine while preserving Riftpipe's crate boundaries (`core/` sans-I/O + wasm-safe, `src/` native I/O, `web/` browser OPFS, thin `cli/`).

---

## 2. Gap Analysis: Current WAL vs. Real Database Requirements

| # | Requirement | Today in `riftpipe` (`v0.1.21`) | Failure Mode for a Real DB | Target Layer |
|---|---|---|---|---|
| 1 | **Local crash durability** | Text `.wal` rewrites without `fsync`; temp+rename replaces inode and has a microsecond append race. | Power loss drops acknowledged writes; concurrent local writer appends to unlinked inode and silently loses rows. | Layer 1: Segmented binary WAL + CRC32C + `fsync` + `flock` |
| 2 | **Atomic transactions** | One line = one frame, UTF-8 only, capped at `WAL_MAX_PAYLOAD` (`16 KiB`), no multi-op tx envelope. | Multi-row or large mutations split across frames; crashes or partial gossip delivery expose half-committed transactions. | Layer 2: `TxFrame` / multi-frame atomic `TxEnvelope` |
| 3 | **Bounded memory & seq space** | `Syncer.wals` keeps every `Replica` and every frame payload in RAM; `Hello` watermarks are `u32`-bounded (`WAL_MAX_SEQ = u32::MAX`) and grow linearly with historical writers. | OOM on multi-GB DBs; slow restarts; `Hello` overhead grows unbounded over months of sessions. | Layer 1 + Layer 4: Disk-backed index, segment streaming, `u64` seqs |
| 4 | **Safe view materialization** | `WalApplyDelta` emits either `Append` or `FullRewrite`; no rewind index, no materialized-view harness. | Naive incremental apply to SQLite silently diverges across peers when a late offline frame sorts before already-applied frames. | Layer 5: Dual-mode SQLite/DuckDB materializer (commutative fast path + checkpoint/rewind-replay) |
| 5 | **Snapshots & log compaction** | Append-only forever; no state snapshots; no prefix truncation; new peers replay from `seq 0`. | Unbounded disk growth; unacceptable bootstrap time for new devices; gossip chunk cap (~15 MiB) cannot carry DB snapshots. | Layer 4: Signed causal-cut snapshots over direct iroh streams + two-layer confirmed pruning |
| 6 | **Writer authenticity & anti-equivocation** | Writer IDs are random 64-bit session strings, unbound to `DeviceId`; equivocation silently picks the smaller postcard encoding. | Any board member can impersonate another writer, rewrite conflicting slots via smaller encodings, or park frames far ahead to exhaust RAM. | Layer 3: `DeviceId`-bound writers, hash-chained Ed25519 frames, equivocation proofs |
| 7 | **Schema evolution & determinism** | Opaque payloads; no schema version fencing or deterministic reducer contract. | `CURRENT_TIMESTAMP`, `RANDOM()`, `rowid` keys, or mismatched schema versions cause replicas to diverge from identical logs. | Layer 5: Migrations as WAL frames + deterministic reducer contract |
| 8 | **Application invariants** | No built-in distinction between commutative ops, conflict-resolved ops, and leader-checked invariants. | Developers accidentally assume synchronous `UNIQUE` or non-negative balance checks across offline partitions. | §10: Explicit consistency patterns & constraint recipes |

---

## 3. Target Layered Architecture

Keep the existing text `.wal` tree dialect (`is_wal_path`) intact for shell-friendly logs and telemetry (`echo '{"k":"v"}' >> log.wal`). Add a dedicated database-grade storage and replication stack (`WalDbV2` / `crates/riftpipe-db`) layered cleanly onto `riftpipe-core` and `riftpipe`:

```mermaid
flowchart TD
    App["App / SQL API (Single local process)"]
    Mat["Layer 5: Deterministic Materializer (SQLite / DuckDB + Shadow Rewind)"]
    Rep["Layer 4: Replication & Snapshot Sync (Scoped Gossip + Direct Iroh QUIC Streams)"]
    Auth["Layer 3: Cryptographic Writer Binding (DeviceId + Hash Chain + Equivocation Proofs)"]
    Tx["Layer 2: Transaction Framing (TxEnvelope + u64 Seq + Causal DAG Linearizer)"]
    Store["Layer 1: Durable Local WAL Store (Segmented Binary Log + CRC32C + fsync + Index)"]

    App -->|"Read queries (SQL)"| Mat
    App -->|"Write tx (BEGIN..COMMIT)"| Tx
    Tx -->|"Sign with DeviceKey"| Auth
    Auth -->|"Append + fsync before ACK"| Store
    Store -->|"Emit WalApplyDelta"| Mat
    Store <-->|"Delta stream / Snapshot stream"| Rep
    Rep <-->|"Verify TrustLog + Ed25519"| Auth
```

### Crate Placement (Preserving `riftpipe` Boundaries)
- **`core/` (`riftpipe-core`, pure Rust, sans-I/O, wasm-safe, explicit `now_ms`)**:
  - `core/src/file_types/wal/`: binary record codec + CRC32C framing, `TxEnvelope`, `u64` seqs, `SignedFrame` + equivocation proof verification, `WalApplyDelta::Reorder { diverge_index }`, and a storage-agnostic `WalLogIndex` trait so `Replica` no longer owns every frame payload in RAM.
  - `core/src/sync/`: `SnapshotManifest`, `floor_cut` watermark negotiation, `Syncer::forget_wal_prefix` / retention accounting, and `SyncConfirmSnapshot` / `ConsumerCheckpoint` integration.
- **`src/` (`riftpipe`, native I/O + iroh)**:
  - `src/storage/wal_store.rs`: segmented append-only files, `fdatasync`/`fsync`, `flock`, crash-recovery tail truncation, and disk-backed `(writer, seq) -> (seg_id, offset, len)` index.
  - `src/net/snapshot_stream.rs`: direct point-to-point iroh QUIC stream protocol for resumable, BLAKE3-verified snapshot transfer.
- **`web/` (`riftpipe-web`, browser WASM)**:
  - Dedicated Worker OPFS `FileSystemSyncAccessHandle` implementation of the same segmented `WalStore` trait (smaller default local retention cap than native).
- **Optional consumer crate (`crates/riftpipe-db` or app repo)**:
  - SQLite / DuckDB materializer, Mode 1 (commutative) and Mode 2 (checkpoint + rewind-replay) runners, and migration coordinator. Zero SQLite/DuckDB dependencies enter `riftpipe-core` or `riftpipe`.

---

## 4. Layer 1: Durable Local Storage & Crash Safety

A real database cannot rely on watching a `.wal` file and rewriting it via temp+rename. Even with the in-place tail-append optimization shipped in `tk_4e755621`, a local app appending to the same file as the sync driver still faces torn writes, missing `fsync` barriers, and rewrite races on out-of-order merges.

### 4.1 Exclusive Local Ownership & Append API
- **Invert control for DB WALs:** the database process embeds or talks directly to `WalStore::append_tx(...)` instead of piping raw lines into a watched file.
- **Process lock:** acquire an advisory exclusive lock (`.waldb.lock` via `flock` on Unix / `LockFileEx` on Windows; Web Locks API in browser) on open. Two local processes never concurrently write the same segment.
- **Immutability of synced frames:** local writes append to the active segment only; remote frames are persisted into the segment store and indexed without ever rewriting existing files on disk.

### 4.2 Binary Segment Format (CRC32C-Protected)
Store frames in fixed-cap, append-only segments (`segments/000000000001.wseg`, default `32 MiB` for DBs; smaller e.g. `256 KiB` for telemetry/OPFS):

```text
Segment Header (32 bytes):
  magic:          [u8; 8]   // b"RPWAL002"
  format_version: u32       // 2
  segment_id:     u64
  created_at_ms:  u64
  header_crc32c:  u32

Record (repeated until EOF):
  record_len:     u32       // payload + envelope bytes
  flags:          u16       // bit 0: compressed (zstd), bit 1: multi-part tx, bit 2: snapshot marker
  reserved:       u16
  record_crc32c:  u32       // CRC32C over (record_len || flags || reserved || body)
  body:           [u8; record_len]  // postcard-encoded SignedFrame
```

### 4.3 Commit Path & Group Commit
1. Validate transaction envelope and compute `prev_hash` + Ed25519 signature.
2. Append framed record(s) to the active segment file.
3. Call **`fdatasync` / `fsync`** on the segment file (and directory `fsync` once when creating a new segment file).
4. **Only after `fsync` returns `Ok`**: acknowledge commit to the application, update the in-memory frontier/index, apply to the local materialized view, and enqueue `SyncMsg::WalFrames` to `OutQueue` asynchronously.
5. **Group commit (optional throughput tuning):** when multiple local transactions arrive within a 1–5 ms window, write all pending records contiguously and issue a single `fdatasync` before acknowledging the batch.

### 4.4 Crash Recovery on Boot
On startup, scan only the **tail of the active segment** starting from the last persisted index checkpoint:
- Verify `record_crc32c` on every record.
- If the final record is truncated or fails CRC32C (power loss mid-write), log a warning and **`ftruncate` the active segment back to the last valid record boundary**.
- If a corruption occurs *before* the final record (bit rot / storage fault), refuse to open read-write, surface an explicit corruption error, and allow automated self-heal by re-fetching the damaged `(writer, seq)` range from a verified peer.
- **Browser OPFS:** run `WalStore` inside a Dedicated Web Worker using `FileSystemSyncAccessHandle` (`write` + `flush` + `truncate`), which gives synchronous crash-safe semantics equivalent to native `write` + `fdatasync` + `ftruncate`.

---

## 5. Layer 2: Atomic Transactions & Bounded Memory

### 5.1 Atomic Transaction Boundaries
A database transaction mutating 10 rows must either apply **all 10 rows or 0 rows** on every replica:

- **Single-frame transaction (default fast path):** serialize all operations of one commit into a single `TxPayload`:
  ```rust
  pub struct TxPayload {
      pub tx_id: u64,              // monotonic per writer
      pub schema_version: u32,
      pub hlc_ms: u64,             // hybrid logical clock for LWW/conflict tie-breaks
      pub ops: Vec<LogicalOp>,     // row upserts, column sets, deletes, migrations
  }
  ```
  Lift the `16 KiB` text-line limit for binary `WalDbV2` frames (e.g., `4 MiB` soft cap, transported via existing `MeshMsg::Chunk` up to ~15 MiB or streamed over direct iroh QUIC for bulk payloads).
- **Multi-frame transaction envelope (large transactions):** for commits exceeding the single-frame cap (e.g., bulk imports or blobs), emit:
  1. `TxBegin { tx_id, total_parts, total_bytes, blake3_root, schema_version }`
  2. `TxPart { tx_id, part_idx, chunk_bytes }` (each part is a regular causal frame)
  3. `TxCommit { tx_id }`
  The linearizer holds incomplete `TxBegin`/`TxPart` frames in a staging buffer and **never emits any part to the materializer** until `TxCommit` arrives and the assembled bytes match `blake3_root`. An aborted or incomplete multi-frame tx times out/is ignored without touching the materialized DB.

### 5.2 Decoupling RAM from Total History
Today `Syncer.wals` holds a full `Replica` (`BTreeMap<FrameId, Frame>`) in RAM for every `.wal` file, and `Hello` carries `u32`-bounded watermarks. For a real DB:

1. **Cold on-disk index + hot frontier in RAM:**
   - **In RAM (`HotReplicaState`, O(writers + pending)):**
     - `floor_cut: BTreeMap<WriterId, u64>` (compacted snapshot floor)
     - Per active writer: `contiguous_seq: u64`, `tip_hash: [u8; 32]`, `prefix_hash: u64` (rolling BLAKE3/SipHash accumulator)
     - Current causal frontier (`deps`, capped at `WAL_MAX_DEPS`)
     - Pending (gap-waiting) frames bounded by `MAX_PENDING_FRAMES`
   - **On disk (`.idx` sidecar per closed segment + SQLite/redb index table):**
     - Maps `(writer, seq) -> (segment_id, byte_offset, byte_len, frame_hash)`.
     - `delta_since(peer_watermarks)` resolves missing `(writer, seq)` ranges from the index and streams bytes directly from segment files in bounded `WAL_REPLY_MAX_BYTES` chunks — constant RAM regardless of DB size.
2. **Explicit `u64` sequence numbers on wire:**
   - Remove the `usize` (wasm32 `u32::MAX`) ceiling by introducing an appended wire message (e.g. `SyncMsg::WalV2Hello` / `SyncMsg::WalV2Frames`) carrying `u64` contiguous watermarks and 64-bit prefix hashes.
3. **Compacting retired writers out of `Hello`:**
   - Because writers are bound to persistent `DeviceId`s (§6) instead of random per-session 64-bit IDs, the writer table stays **O(devices)** instead of **O(restarts)**.
   - Writers with no activity since `floor_cut` are folded into the signed `floor_cut` hash and omitted from routine `Hello` payloads.

---

## 6. Layer 3: Cryptographic Writer Binding & Anti-Equivocation

Today `docs/planned/wal-db.md` explicitly warns: *"Writer ids are not bound to device ids on claimed boards: any member can write as any writer id — forge or equivocate another writer's frames, or park frames far above its prefix."* A real database cannot accept that.

### 6.1 Bind Writer Identity to `DeviceId`
- On claimed/restricted boards (`TrustLog` active), **`writer` MUST be the author's `DeviceId`** (32-byte Ed25519 public key from `core/src/security/identity.rs`, encoded compactly). This aligns directly with `riftpipe/tk_23d5fe80` (per-edit author seals).
- Each device maintains a persistent monotonic `seq: u64` in its local `WalStore` (recovered from its own segment tail on boot, never reset to `0` on restart).
- If a user restores a backup on a new machine, the new machine generates a fresh `DeviceId` (new writer stream) rather than reusing an old device's `seq` space — preventing accidental self-equivocation.

### 6.2 Hash-Chained Signed Frames
Every frame carries a hash link to the writer's previous frame and an Ed25519 signature over its canonical commitment:

```rust
pub struct SignedFrame {
    pub writer: DeviceId,
    pub seq: u64,
    pub prev_hash: [u8; 32],        // blake3(prev frame commitment), or [0; 32] for seq == 0
    pub deps: Vec<(DeviceId, u64)>, // causal frontier at append time
    pub payload_hash: [u8; 32],     // blake3(payload)
    pub sig: [u8; 64],              // Ed25519 over domain || topic || db_id || writer || seq || prev_hash || deps || payload_hash
    pub payload: Vec<u8>,
}
```

Verification rules before any frame is written to disk or indexed:
1. `TrustLog::can_write(writer, at_epoch)` must hold (rejects revoked or read-only peers).
2. `Ed25519::verify(writer, commitment, sig)` must succeed.
3. `blake3(payload) == payload_hash`.
4. `seq <= local_contiguous_seq(writer) + MAX_PENDING_GAP` (e.g. `4096`) to stop memory/disk parking DoS.
5. When `seq - 1` is held, `frame.prev_hash == commitment_hash(writer, seq - 1)`.

### 6.3 Cryptographic Equivocation Detection & Quarantine
With hash-chained signed frames, equivocation becomes **provable fraud** instead of a silent tie-break:
- If a replica holds a valid `SignedFrame` for `(writer, seq)` with commitment `H1`, and receives another validly signed frame for the same `(writer, seq)` with commitment `H2 != H1`, the pair `(H1, sig1, H2, sig2)` is an unforgeable **EquivocationProof**.
- **Response:**
  1. Keep `H1` frozen locally (do not oscillate or silently overwrite history).
  2. Broadcast `EquivocationProof` to the board so all honest peers independently verify the double-sign and **quarantine `writer`** (stop accepting frames `>= seq` from `writer`).
  3. Surface an Admin security alert to revoke `writer` via `TrustEntry::Revoke` + epoch rotation.

---

## 7. Layer 4: Snapshots, Compaction & Local Retention Budget

Without snapshots and prefix truncation, startup time and disk usage grow linearly forever.

### 7.1 Signed Causal-Cut Snapshots
A snapshot captures the materialized DB state at a precise **causal cut** (`cut: BTreeMap<DeviceId, u64>`): every frame `(w, s)` with `s <= cut[w]` is baked into the snapshot; every frame with `s > cut[w]` is replayed on top.

```rust
pub struct SnapshotManifest {
    pub version: u32,
    pub db_id: String,
    pub schema_version: u32,
    pub cut: BTreeMap<DeviceId, u64>,   // inclusive causal frontier
    pub cut_hash: [u8; 32],             // blake3 over sorted (writer, seq, tip_hash)
    pub state_blake3: [u8; 32],         // blake3 of canonical snapshot artifact
    pub size_bytes: u64,
    pub chunk_size: u32,                // e.g. 256 KiB
    pub created_at_ms: u64,
    pub signed_by: DeviceId,            // Admin (or quorum of writers)
    pub sig: [u8; 64],
}
```

- **Canonical snapshot artifact:** either (a) a deterministic canonical row dump (tables sorted by name, rows sorted by primary key, canonical JSONL/Parquet/SQLite-rebuilt) so any peer at `cut` computes the **exact same `state_blake3`**, or (b) an Admin-signed SQLite `VACUUM INTO` file compressed with zstd. Canonical deterministic dumps are strongly preferred because any peer can independently audit a snapshot against its own replay.
- **Data-plane separation (crucial):**
  - **Gossip carries only `SnapshotManifest`** (~1 KiB) — never multi-MB snapshot payloads (which would blow past `MESH_MAX_CHUNKS` / 15 MiB and flood every peer).
  - **Direct iroh QUIC streams carry snapshot chunks:** a joining or far-behind peer reads `SnapshotManifest`, connects directly to a peer advertising that `state_blake3` (board server or any online replica), fetches chunks with resume support, verifies `blake3` per chunk + whole artifact, loads the materialized DB at `cut`, and then uses normal WAL anti-entropy to pull only frames `> cut`.

```mermaid
sequenceDiagram
    autonumber
    participant New as New / Behind Peer
    participant Mesh as Gossip Mesh
    participant Seed as Peer or Board Server

    New->>Mesh: Hello (floor_cut = empty)
    Seed-->>Mesh: SnapshotManifest (cut, state_blake3, size_bytes, sig)
    Note over New: Verify Admin sig against TrustLog
    New->>Seed: Direct iroh QUIC stream: GetSnapshot(state_blake3, offset)
    Seed-->>New: Resumable verified chunks
    New->>New: Verify state_blake3, load SQLite at cut, set floor_cut = cut
    New->>Mesh: Hello (watermarks starting from cut)
    Seed-->>Mesh: SyncMsg::WalV2Frames (only frames strictly > cut)
    New->>New: Materialize tail frames -> caught up
```

### 7.2 Safe Prefix Truncation & Local Redundancy Cap
Separate **logical floor** (when old frames are no longer required for convergence) from **local retention** (how much history a device keeps on disk for redundancy and rewind):

- **Logical floor (`floor_cut`):** advances only after a `SnapshotManifest` at `cut` is durably replicated to at least `K` peers / board server (verified via Layer 1 `SyncConfirmSnapshot` and/or Layer 2 `ConsumerCheckpoint` from `core/src/sync/{confirm,checkpoint}.rs`).
- **Configurable local retention cap (default `1 GiB` native, e.g. `64–128 MiB` browser OPFS):**
  - Keep closed WAL segments on disk **for redundancy** even after they are confirmed and covered by `floor_cut`, up to `retention_cap_bytes`.
  - Once total local WAL bytes exceed `retention_cap_bytes`, evict the oldest closed segments strictly `<= floor_cut` first (preferring confirmed segments older than today), falling back to oldest unconfirmed segments only if offline past the hard disk cap (incrementing `pruned_unconfirmed_total` and raising an operator alert).
  - Eviction uses local-only `Syncer::forget_wal_prefix` / segment GC — **never** emits network delete tombstones.
  - Export `wal.bytes`, `wal.cap_bytes`, `wal.buildup_pct`, and `wal.unconfirmed_pct` via `SyncTelemetrySnapshot` (`docs/telemetry.md`) so operators can graph backlog and ensure buildup stays low across every device.

### 7.3 Late Offline Peers (Offline Past `floor_cut`)
If a peer was offline for weeks and reconnects with uncommitted local frames whose `deps` fall below the board's current `floor_cut`, there are two well-defined policies (configured per DB):
- **Policy A — Rebase / Quarantine (required for Mode 2 ordered reducers):** the late peer downloads the latest `SnapshotManifest` at `floor_cut`, extracts its unsynced local `TxPayload`s, and either (i) re-appends them as new frames with `deps = floor_cut` if the app declares them rebaseable, or (ii) moves them into a local `_riftpipe_conflicts` table for app/user resolution. Old un-rebased frames below `floor_cut` are never injected into the compacted log.
- **Policy B — Accept-at-Floor (valid only for Mode 1 commutative / CRDT ops):** because commutative ops converge regardless of ordering, incoming frames from a late peer can be lifted onto `floor_cut` and applied directly without rewinding past the snapshot.

---

## 8. Layer 5: Deterministic Materializer (SQLite / DuckDB)

The materialized database (local SQLite or DuckDB file, stored in a non-synced dot-path like `.riftpipe/view.sqlite`) is a **strict deterministic projection** of the linearized WAL.

### 8.1 The Re-Ordering Hazard
Suppose Peer A has applied `[A:0, A:1, A:2]` to SQLite. Offline Peer B reconnects with `B:0` whose causal dep is `A:0`. Deterministic linearization places `(B, 0)` between `A:0` and `A:1`:

```text
Peer A before merge:  A:0  ->  A:1  ->  A:2
Canonical after merge: A:0  ->  B:0  ->  A:1  ->  A:2
```

If Peer A naively appends `B:0` to SQLite (`A:0, A:1, A:2, B:0`), while Peer B builds from scratch (`A:0, B:0, A:1, A:2`), **the two databases silently diverge** whenever `B:0` and `A:1`/`A:2` touch overlapping state non-commutatively.

### 8.2 Two Materialization Modes

#### Mode 1 — Commutative / CRDT-Safe Ops (Zero-Rewind Fast Path)
If every `LogicalOp` is **associative, commutative, and idempotent (ACI)** — for example:
- Per-column LWW upsert keyed by `(hlc_ms, writer_id, seq, op_idx)` (higher tuple wins),
- Tombstone-marked row delete with `(hlc_ms, writer_id, seq)`,
- Append-only immutable event rows, or
- Per-writer PN-counter deltas (`SUM(delta)` grouped by key),

then **linearization re-ordering cannot change the final database state**. The materializer simply tracks `applied_watermarks: BTreeMap<DeviceId, u64>` inside `_riftpipe_state` and applies every newly received frame **once**, in a single SQLite transaction (`BEGIN IMMEDIATE ... COMMIT`), with zero rewinds ever.

*Recommendation:* **Default to Mode 1 for 90% of local-first apps.** It gives Postgres-like incremental apply speed with full multi-writer offline convergence.

#### Mode 2 — General Ordered Reducers (Checkpoint + Rewind-Replay)
When an app genuinely needs non-commutative sequential state transitions (e.g., an inventory reservation queue, sequential ticket numbering, or arbitrary state-machine transitions):

1. **Extend `WalApplyDelta` in `core/src/file_types/wal/mod.rs`:**
   Replace coarse `FullRewrite` with a precise divergence point:
   ```rust
   pub enum WalApplyDelta {
       NoOp,
       Append { start_index: u64, frames: Vec<FrameRef> },
       Reorder { diverge_index: u64 }, // frames[0..diverge_index] unchanged; replay from diverge_index
   }
   ```
2. **Maintain rolling local view checkpoints:**
   - Every `N` applied frames (e.g. `1,000` frames or `5` minutes), take a fast local copy of `view.sqlite` (SQLite Online Backup API / `VACUUM INTO` / APFS/btrfs clonefile) tagged with `(linearized_index, linearized_hash)`. Keep a short ring buffer of recent local checkpoints (e.g. last 5–10) covering typical offline windows.
3. **Apply algorithm:**
   - On `WalApplyDelta::Append`: run `BEGIN IMMEDIATE`, apply `frames`, update `_riftpipe_state(applied_index, linearized_hash)`, `COMMIT`.
   - On `WalApplyDelta::Reorder { diverge_index }`:
     1. Pick the newest local checkpoint with `checkpoint_index <= diverge_index` (falling back to the latest `SnapshotManifest` if `diverge_index` predates all local checkpoints).
     2. Clone that checkpoint into a **shadow SQLite file** (`.riftpipe/view.replay.sqlite`) so concurrent readers on the live DB are never blocked or shown half-replayed state.
     3. Replay `frames[checkpoint_index..tip]` deterministically in one transaction inside the shadow DB, verify `linearized_hash`, `fsync` the shadow DB, and atomically swap the live read handle (rename + reconnect pool).
   - **Single-writer optimization:** when only one `DeviceId` has write authority in `TrustLog`, `Reorder` is impossible — Mode 2 runs permanently on the `Append` fast path with zero rewinds.

### 8.3 Deterministic Reducer Contract (Mandatory Rules)
Every materializer (Mode 1 or Mode 2) MUST enforce these rules so identical frame sets produce bit-for-bit identical database state across macOS, Linux, and WASM:

| Forbidden inside reducer | Required deterministic alternative |
|---|---|
| `CURRENT_TIMESTAMP`, `datetime('now')`, `SystemTime::now()` | Use `tx.hlc_ms` or explicit timestamp stored inside the WAL frame payload. |
| `RANDOM()`, `uuid_v4()` generated during apply | Generate IDs at write time and embed them in the frame, or derive deterministically via `blake3(writer \|\| seq \|\| op_idx)`. |
| SQLite `AUTOINCREMENT` / implicit `rowid` as logical FK | Use explicit deterministic primary keys (`TEXT` / `BLOB` UUID/ULID/hash). |
| `SELECT ... LIMIT N` without total-order `ORDER BY` | Always end `ORDER BY` with the primary key tie-breaker. |
| Unbounded IEEE-754 float aggregation across varying order | Use integer minor units (`i64` cents/millis) or canonical fixed-point decimals for financial/ledger state. |
| Locale-dependent `COLLATE` or `LOWER()` on Unicode | Pin `COLLATE BINARY` or explicit versioned normalization in Rust before writing frames. |

---

## 9. Schema Evolution & Migrations

Schema changes must converge identically with data mutations:

1. **Migrations are WAL frames:** emit `LogicalOp::Migrate { from_version, to_version, migration_id, sql }` into the WAL (signed by an Admin `DeviceId`). Because it sits in the causal DAG, every peer executes the migration at the exact same logical position relative to surrounding data frames.
2. **Expand-and-contract discipline:**
   - **Additive changes** (`CREATE TABLE`, `ADD COLUMN ... DEFAULT ...`, `CREATE INDEX`) are safe across concurrent offline writers: older frames lacking the new column materialize using the deterministic default.
   - **Breaking changes** (`DROP COLUMN`, type rewrite, constraint tightening) require a two-phase rollout: (a) ship reader/writer code supporting `schema_version N+1`, (b) once active devices upgrade, Admin emits a fenced `Migrate` frame advancing `min_schema_version`.
3. **Unknown future version safety:** if a peer receives a frame with `schema_version > supported_schema_version`, it **continues persisting and replicating raw WAL frames** (so it never drops data or stalls the mesh) but **pauses local materialization** and surfaces an explicit `UpgradeRequired { have, need }` status instead of corrupting the local DB.

---

## 10. Choosing the Right Consistency Pattern

| Use Case | Recommended Architecture on Riftpipe WAL | Guarantees |
|---|---|---|
| **Single-writer app + P2P read replicas** (personal analytics, homelab catalog, publishing DB, leader-elected service) | Layers 1 + 2 + 3 + 4 + Mode 2 (`Append`-only fast path) | Strict monotonic order, zero rewinds, fsynced durability, E2E-encrypted P2P replicas, fast snapshot catch-up. |
| **Multi-writer local-first app DB** (kanban, CRM, notes, structured records, collaborative tables) | Layers 1–4 + **Mode 1 (Commutative / per-column HLC LWW)** | Offline writes on every device, zero rewinds, full SQL queries via local SQLite/DuckDB, bounded disk & RAM. |
| **Multi-writer deterministic state machine** (game state, audit-ordered workflows, collaborative queues) | Layers 1–4 + **Mode 2 (Checkpoint + shadow rewind-replay)** | Identical total order across all devices, deterministic conflict resolution after reconnect. |
| **Global synchronous invariants** (banking ledger preventing offline double-spend, real-time unique username registry) | **Not a fit for leaderless P2P WAL.** Use a consensus DB (Postgres/Raft) or route only invariant-checking ops through an authoritative leader/escrow service. | Requires synchronous quorum before commit, which offline P2P fundamentally trades away (CAP/PACELC). |

---

## 11. Phased Implementation Plan

Each phase delivers standalone value and stays aligned with active `riftpipe` work (including `tk_d5de2ccf` telemetry pruning and `tk_23d5fe80` per-edit seals):

### Phase 1 — Durable Local WAL Store & Retention Primitives
- Add `WalStore` in `src/storage/wal_store.rs`: segmented binary format (`RPWAL002`), CRC32C per record, `fdatasync`/`fsync` before ack, `flock` single-writer guard, and crash-recovery tail truncation.
- Add `WalApplyDelta::Reorder { diverge_index }` in `core/src/file_types/wal/mod.rs`.
- Land `Syncer::forget_wal_prefix` + configurable local retention cap (`1 GiB` native default) + `wal.buildup_pct` / `wal.unconfirmed_pct` telemetry (shared with `tk_d5de2ccf` PR 3).

### Phase 2 — Disk-Backed Streaming Index & `u64` Wire Seq
- Introduce `WalLogIndex` trait in `core/src/file_types/wal/` so `Syncer` holds only the hot frontier + pending window in RAM and streams historical ranges from disk segments.
- Append `SyncMsg::WalV2Hello` / `SyncMsg::WalV2Frames` (`PROTOCOL_VERSION` bump) with explicit `u64` watermarks, 64-bit prefix hashes, and `floor_cut` negotiation.

### Phase 3 — Atomic Transactions & Materializer Crate (`riftpipe-db`)
- Add `TxPayload` and multi-frame `TxBegin`/`TxPart`/`TxCommit` atomic staging in `core/`.
- Build an optional `crates/riftpipe-db` crate wrapping `rusqlite` (and/or browser `sqlite-wasm`) with:
  - Mode 1 commutative/HLC-LWW applier,
  - Mode 2 rolling local checkpoints + shadow-DB rewind-and-replay,
  - `_riftpipe_state` cursor tracking + `Migrate` frame execution + `UpgradeRequired` gating.

### Phase 4 — Signed Causal-Cut Snapshots over Direct Iroh Streams
- Add `SnapshotManifest` gossip announcement + `src/net/snapshot_stream.rs` resumable BLAKE3-verified chunk transfer over direct iroh QUIC streams.
- Wire two-layer confirmed prefix truncation (`SyncConfirmSnapshot` + `ConsumerCheckpoint`) and configurable late-offline-peer policy (Rebase/Quarantine vs Accept-at-Floor).

### Phase 5 — Cryptographic Writer Binding & Equivocation Proofs
- Bind `writer` to `DeviceId` in `TrustLog`, add `prev_hash` + Ed25519 `SignedFrame` verification, enforce `MAX_PENDING_GAP`, and implement `EquivocationProof` broadcast + writer quarantine (coordinated with `riftpipe/tk_23d5fe80`).

---

## 12. Verification & Chaos Testing Matrix

A database replication engine is only as reliable as its failure-injection suite. Before calling any phase production-ready, add deterministic + chaos tests in the gate/periodic tiers:

1. **Crash & Torn-Write Recovery:** inject `SIGKILL` / simulated partial writes at every byte offset of header, record length, CRC, and payload; verify boot truncates cleanly to the last fsynced commit and never loses an acknowledged tx.
2. **Permutation & Convergence Fuzzing (Property Tests):** generate `N` concurrent writers with arbitrary offline partitions, duplicate frames, dropped packets, and random delivery orders; assert all `N` replicas produce **bit-for-bit identical SQLite table dumps** under both Mode 1 and Mode 2 (including repeated `Reorder` shadow replays).
3. **Snapshot + Replay Equivalence:** verify that a peer bootstrapping from `SnapshotManifest(cut)` + replaying `frames > cut` reaches the **exact same database hash** as a peer replaying from `seq 0`.
4. **Late Offline Peer & Retention Cap:** fill WAL past `retention_cap_bytes`, advance `floor_cut`, confirm oldest confirmed segments evict without emitting tombstones, then reconnect a peer offline since before `floor_cut` and verify the configured Rebase/Quarantine or Accept-at-Floor policy.
5. **Adversarial & Equivocation Suite:** verify forged `DeviceId` frames, tampered `prev_hash`, gap-parking (`seq = contiguous + 100_000`), and double-signed `(writer, seq)` equivocations are rejected/quarantined without corrupting honest peers' views.
6. **Hermetic Network Soak (`deploy/ci/hermetic-net.sh`):** sustain continuous multi-peer DB writes across simulated packet loss, relay failover, and periodic node restarts while asserting `wal.unconfirmed_pct` drains back to `0%` and RAM stays flat.
