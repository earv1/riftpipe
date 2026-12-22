# docs/planned — forward-looking design

This folder holds **design docs for things not yet built**. It's the staging area
for plans before they become code; once something ships, its authoritative design
moves into the top-level [`DESIGN.md`](../../DESIGN.md) and its status into
[`PROJECT.md`](../../PROJECT.md).

Several docs now also record what shipped — each one's **Status** line says how much.

- `DESIGN.md` — what *is* built and why (source of truth for shipped design).
- `docs/planned/` — what we *intend* to build (proposals, schemas, roadmaps).

## Index

### kanban — a P2P kanban (files as the database) — planning lives with the project
Flagship use case: a serverless, e2e-encrypted collaborative kanban. **Decision
(June 2026): the board is a directory tree** synced by riftpipe's tree sync
(`*.md` prose as text CRDTs, every other file as whole-file LWW —
`riftpipe_core::sync::is_text_path`) — the "database" is a *convention*, not
new code. Source of truth = files; the web UI and any editor
are **interchangeable views** (we never build our own editor — we integrate).
The kanban's planning + design now live **with the project**:

- [`projects/kanban/docs/planned.md`](../../projects/kanban/docs/planned.md) — status, roadmap, TODO + the "no homegrown editor" principle
- [`projects/kanban/docs/data-model.md`](../../projects/kanban/docs/data-model.md) — directory layout, per-file algorithm, ordering, conflicts
- [`projects/kanban/docs/app-and-frontends.md`](../../projects/kanban/docs/app-and-frontends.md) — the wrapper, web UI, editor integrations

### [`transport-negotiation.md`](transport-negotiation.md) — connection negotiation & multi-peer transport
**iroh = control plane, data plane = negotiated.** Every peer always has the iroh
`Link` (the floor + WebRTC signaling channel); on connect they negotiate the best
mutually-supported transport (a ladder: webrtc-direct → iroh-direct → iroh-relay)
and upgrade if it wins, never regressing below the floor. Extends the §8 handshake
with a capability phase; folds in §14.1 (direct-first). Plus the **multi-peer**
generalization — a session is a *peer set* with fan-out, made safe by §16's
idempotent reconciliation (duplicate/multi-path delivery is a no-op). **Partly
built:** the capability ladder + WebRTC upgrade for point-to-point native links
(`src/net/negotiate.rs`, `riftpipe connect <ticket>`); the multi-peer half
shipped differently, as the iroh-gossip mesh (roadmap item 5).

### [`db-integration.md`](db-integration.md) — using a real DB with riftpipe (brainstorm)
Forward-looking options for backing riftpipe's sync pattern with an actual
database: **Shape A** (the DB provides CRDT merge — Automerge/Yrs, or the now-
frozen cr-sqlite) vs **Shape B** (DB as plain storage, our op-log stays the merge
engine — redb/sled, GlueSQL for SQL). Recommendations + non-fits. Builds on
`db-sync.md`.

### [`db-sync.md`](db-sync.md) — SQLite substrate — CONSIDERED, NOT CHOSEN
The earlier cr-sqlite / SQLite-session analysis we evaluated and set aside.
Superseded by `db-integration.md`'s broader survey; kept for rationale.

### [`roadmap.md`](roadmap.md) — the core roadmap
The core roadmap and its status — the authoritative "what's next".

### [`auth.md`](auth.md) — identity and capabilities
Device keys, trust log, passkey device-linking (built); Biscuit capabilities
and Google OIDC (not built).

### [`invite-links.md`](invite-links.md) — expiring invite links
Share links carry a random invite key that works for 24 hours, not the board secret. Opening one asks the owner,
who approves after comparing safety codes, and the board arrives sealed to the requester's device (built).

### [`wal-db.md`](wal-db.md) — append-only WAL replication
`core::wal`, folder-mode `Kind::WalDb`, and the tree/mesh `.wal` dialect (`SyncMsg::WalFrames`) are built; the DB binding on top is not.

### [`wal-db-architecture.md`](wal-db-architecture.md) — hardening WAL for a production database
Five-layer target architecture for making Riftpipe's WAL solid enough to back a real local-first or replicated database: crash-safe binary segments (`CRC32C` + `fsync` + `flock`), atomic transactions, disk-backed indexing with `u64` seqs, cryptographic `DeviceId` writer binding + equivocation proofs, signed causal-cut snapshots over direct iroh streams, retention/truncation, and a dual-mode deterministic SQLite/DuckDB materializer (commutative fast path + checkpoint/rewind-replay).

### [`auto-capture-events.md`](auto-capture-events.md) — generic auto-captured file & record events
Declarative opt-in write-diff capture (`CaptureConfig` + pure sans-I/O `CaptureCoalescer` in `riftpipe-core`) emitting compact `record.*` / `file.*` JSONL events on local writes with `ignore_fields`, settle coalescing, and generic multi-file `batch` IDs, letting apps like `riftboard` replace hand-written `logEvent` calls and `editSettle.ts` (`tk_214fe44b`, `tk_56d31e5a`).

### [`iroh-gossip-upstream.md`](iroh-gossip-upstream.md) — internal note (not filed upstream)
Same-key restart and `Scope::Neighbors` vs lazy peers; the workarounds are
shipped in the tree. Kept as an internal record, not planned to file with
upstream iroh-gossip (the project is local-only).

### [`design-review.md`](design-review.md) — historical review
A review of the serverless-browser-kanban branch, July 2026.
