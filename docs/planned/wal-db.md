# `wal-db` — append-only WAL replication (design)

The log-native multi-writer case, for syncing **state** (a write-ahead log)
separately from a **view** (a rendered projection). Where text uses a CRDT, a WAL
uses an append-only log + a **deterministic linearizer** — the Autobase lesson
(`docs/planned/roadmap.md`, "deliberately NOT migrating to Pear"), applied in Rust.

## Why not the text CRDT

eg-walker is right when concurrent edits must *merge* character-by-character. A WAL
is different: each writer appends **whole frames** (rows, ops, transactions) that
should stay intact and be applied in a single agreed order. You don't want to
interleave two transactions' bytes; you want to order the two transactions. That's
linearization of logs, not text merge.

## Model

- **Frame** — one append-only entry: `{ writer, seq, deps, payload }`. `writer` is a
  stable id, `seq` is that writer's monotonic counter, `deps` are the frames this
  one causally follows (its knowledge at append time), `payload` is opaque bytes.
- **Wal** — one writer's own append-only sequence of frames (`seq` 0,1,2,…).
- **Replica** — the union of every writer's frames seen so far (a DAG via `deps`).
- **Linearize** — fold the DAG into one **total order**, deterministically:
  1. respect causality (a frame comes after all its `deps`);
  2. break concurrency ties by `(writer, seq)` — a fixed total order over writers.
  Only causally complete frames are emitted — every dep, and the writer's previous
  seq, held — so a frame that arrives ahead of a lost predecessor waits (`pending`).
  This is order-independent + idempotent: two replicas with the same frame *set*
  produce the identical sequence, regardless of arrival order. Convergence for N
  writers, same as the CRDT (a total order on writers → one linearization).
- **Apply** — the caller folds the linearized frames through a reducer to get state
  (rows → a table, ops → a document). Riftpipe ships the ordering; the reducer is
  the app's (the DB-rows-as-documents pattern generalized).

## State vs view

- **State (synced)** — the frames. The `Syncer` holds them per `.wal` path and peers
  exchange them as `SyncMsg::WalFrames`.
- **The file** — a `.wal` file (on disk, or in the browser's OPFS) holds the frames in
  their agreed (linearized) order as UTF-8 lines. It is always rebuilt from the frames.
- **View (never synced)** — an app's reducer folds the frames in that order (today
  only `examples/db.sh`'s `view`: no app consumes the WAL at the moment). Views live in memory, in a dot-path, or on stdout — never in
  a synced file. Same frame set → same order → same view.

## Tree dialect (`.wal`)

A path ending in `.wal` is a WAL resource on the tree dialect
(`core::sync::is_wal_path`, checked before `is_text_path`). The line format (core
owns it — `core::wal::{encode_line, parse_lines}`) keeps the log readable and
`jq`/`grep`-able:

- A **frame line** is `@<writer> <seq> <deps> <payload>`. `deps` is `-` or a
  comma-joined list of `writer:seq`; the payload is the rest of the line, verbatim.
- A **raw line** is any non-empty, newline-terminated line not starting with `@` — a
  *local append*. The driver frames it under this peer's writer id and rewrites the
  file, so "snapshot is the interface" holds: `echo '{"row":"x"}' >> log.wal`.
- A leading `\` escapes a raw payload that itself starts with `@` or `\`.
- An **unterminated last line** (a torn or in-progress append) is kept as-is at the end.
- A malformed `@` line is dropped (and reported: the native driver logs how many — an
  unescaped `echo '@mention' >> log.wal` is one).
- A frame line whose `(writer, seq)` is already held never replaces the held frame:
  editing an `@` line in the file can't rewrite history — the file is rewritten back.
- Payloads are UTF-8, one line (no `\n`/`\r`), at most 16 KiB; writer ids match
  `[A-Za-z0-9_.~-]{1,64}`; seq ≤ `u32::MAX`; at most 64 deps. The writer id is the
  session's sync agent (64-bit random per session — `n…` native, `g…`/`p…` browser — so
  seqs are never reused and two sessions practically never collide). A writer's next
  seq follows its *contiguous* prefix, and appends past `u32::MAX` are refused (a new
  session writes under a new id).
- Appending from outside: open, append whole lines, close — per append. The driver
  replaces the file (temp + rename) whenever it frames raw lines, so a writer that keeps
  the file open would keep writing into the replaced inode.

`examples/db.sh` shows it from a shell (`append` / `view`); the browser has
`walAppend(path, payload)` / `walEntries(path)` (`writeFile` on a `.wal` path is
observed as a snapshot — the log only grows).

## Transport

- **Folder mode** — frames ride the strategy channel (`StratAdvert`/`StratDelta`)
  between native folder peers (`Kind::WalDb`, binary payloads).
- **Tree/mesh** (native and browser) — a local append is broadcast as
  `SyncMsg::WalFrames { path, frames }` (wire index 10, protocol v7).
- **Anti-entropy** — a `.wal` path's entry in `Hello.versions` carries its per-writer
  **contiguous** watermarks (the highest seq with every earlier seq held) plus, as a
  `("#<writer>", h)` entry, a 32-bit hash of that writer's frames up to the watermark. A
  peer answers with every frame past them, so a frame lost on the mesh is re-sent until
  the gap fills. Frames above a gap are held but not linearized (they wait on their
  causal predecessors).
- **Bounded replies** — one `Hello` answer (and the WAL part of `full_state`) carries at
  most `WAL_REPLY_MAX_BYTES` (¼ MiB, well under the 4 MiB outbound queue), lowest seqs
  first, in batches of ≤ 256 frames / ~64 KiB. A catch-up larger than the queue so takes
  several rounds instead of being shed down to its highest frames (which would wait
  forever on the shed ones).
- **Catch-up** — `full_state` (on `NeighborUp`) starts a new neighbor or a restarted peer
  off; `Hello` rounds bring the rest.
- **Equivocation** — two different frames claiming one `(writer, seq)`: the smaller
  postcard encoding wins on every replica. Equal watermarks with different prefix hashes
  make both peers re-send that writer's prefix, so anti-entropy repairs it
  (`anti_entropy_sim::lossy_wal_equivocation_converges_on_the_winner`). Honest sessions
  don't equivocate (64-bit ids); a malicious member can, and is out-voted only by
  encoding size.

## Claimed boards

`WalFrames` is a plain `SyncMsg`, so on a claimed (restricted) board it is signed and
sealed like all content, and unsigned or unauthorized copies are dropped
(`tree::tests::restricted_board_seals_wal_frames`).

## Deletes

`.wal` logs are **append-only and never tombstoned**: `local_delete` refuses, an
incoming `Delete`/`Restore`/`TextDelta`/`Resync`/`Lww` naming a `.wal` path is
ignored, a deleted file is rewritten from the frames (native) and `deleteFile` is an
error (browser). To delete state, append a frame your reducer understands.

## Known limits

- No compaction: logs and per-session writer lists grow, and so does the `Hello` entry
  (two entries per writer, plus hashing each writer's prefix per `Hello`). Every remote
  message that changes the order re-encodes the whole log (twice) and, natively,
  rewrites the whole file — cost grows with the log.
- Native rewrite race: an append landing between the driver's re-read and its rename
  can be lost (a microsecond window, the same class as text merges).
- Temp + rename replaces the file's inode: its permissions and a symlink at that path
  are not kept, and an appender holding the file open writes into the replaced file
  (append with open–write–close per line).
- Browser: read-then-rewrite of a `.wal` file is serialized per tab (a `.wal` lock); two
  tabs appending offline to one board's log at once can still race.
- A failed `.wal` write that is retried can duplicate raw lines appended since (fails
  toward duplication, never loss).
- Writer ids are not bound to device ids on claimed boards: any member can write as any
  writer id — forge or equivocate another writer's frames, or park frames far above its
  prefix (they wait on a gap; the writer's own next appends are unaffected).
- A re-ordering arrival forces a full re-fold of the view.
- The legacy WebRTC path frames appends but has no records or reconnection.
- v6 peers don't take part in WAL sync (they skip `WalFrames`; their anti-entropy
  retries on the `.wal` Hello entry are bounded by the 128 s backoff).

## Status

- [x] `core::wal` — `Frame`, `Wal`, `Replica`, `linearize()` (`core/src/wal.rs`).
- [x] Missing-frame catch-up — in folder mode, per-writer watermarks (`src/file_types/wal/mod.rs`).
- [x] A folder-mode resource kind (`Kind::WalDb`, `algo = "wal-db"` in `riftpipe.toml`).
- [x] A `core::sync` resource kind, so browser (tree/mesh) peers speak WAL — the tree
  dialect `.wal` (`SyncMsg::WalFrames`, `Syncer::{local_wal, wal_observe}`).
- [ ] The DB binding (rows-as-documents) on top — see [`wal-db-architecture.md`](wal-db-architecture.md) for the full 5-layer architecture to harden Riftpipe's WAL for a production database (crash safety, atomic transactions, disk-backed index, snapshots, writer binding, and deterministic SQLite/DuckDB materialization).
