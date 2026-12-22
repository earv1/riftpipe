# Architecture & Design: Auto-Captured File & Record Events in `riftpipe`

- **Primary ticket:** `riftpipe/tk_214fe44b` — *riftboard: auto-capture board/card events in riftpipe instead of ~20 hand-written logEvent calls*
- **Follow-up ticket:** `riftpipe/tk_56d31e5a` — *riftboard: retire editSettle.ts once events are auto-captured*
- **Status:** Read-only architecture & design proposal (awaiting owner sign-off on Decision Points in §5)
- **Hard invariants preserved:**
  - `riftpipe` stays **100% generic / kanban-unaware** (`riftboard` remains a thin layer on top).
  - `riftpipe-core` (`core/`) remains **pure Rust, sans-I/O, wasm32-safe, explicit `now_ms: u64`**.
  - **Zero wire-protocol breakage** (`PROTOCOL_VERSION` stays `10`) and **100% backward compatibility** with all existing `events/<device>.jsonl` and `events/<device>.NNNNNN.jsonl` segments.

---

## 1. Current State Map

### 1.1 Event Writers (Producers)

Today, semantic board events are hand-crafted in **three separate frontends**, while `riftpipe` itself only logs transport/auth events (`mesh.merge`, `mesh.delete`, `auth.*`):

| Layer / Surface | Files & Entry Points | How Events Are Written | Envelope / Provenance |
|---|---|---|---|
| **Riftpipe Core (pure)** | `riftpipe/main/core/src/sync/events.rs` | `plan_append`, `event_line`, `plan_flush`, `should_log_merge`, `delete_log_data`; `SEGMENT_MAX_BYTES = 16 KiB`, `RESERVED_FIELDS = ["ts","device","kind","scope"]` | Pure formatting & rotation |
| **Riftpipe Web (WASM/OPFS)** | `riftpipe/main/web/src/storage/events.rs`, `web/src/sync/tree_sync.rs`, `web/src/storage/file.rs` | `logEvent(kind, data, dir)` appends to `[<dir>/]events/<device>.jsonl`, dispatches `riftpipe:event`, schedules debounced push (`DEBOUNCE_MS=500`, `EVENT_PUSH_MAX_WAIT_MS=2000`). `log_merge` / `log_delete` run on remote merges (`MERGE_LOG_COALESCE_MS=10s`, `DELETE_LOG_BATCH_MS=1.5s`). | `ts`, `device` (signing Ed25519 pubkey hex), `kind`, `...data` |
| **Riftpipe Native (Rust)** | `riftpipe/main/src/sync/events.rs` | `append_event(root, dir, device, kind, data, now_iso)` with lockfile `.{device}.lock` + exclusive segment creation | `ts`, `device`, `kind`, `...data` |
| **Riftboard Web + CLI shared core** | `riftboard/main/src/boardCore.ts` (~20 `deps.logEvent` sites) + `src/editSettle.ts` (`EDIT_SETTLE_MS = 1500`) | Every mutation writes files via `deps.fsOf(project)` and then manually calls `deps.logEvent(kind, data, project)`. `editCard` / `patchCard` route title/description edits through `createEditSettler` so live-typing (`CardDetail.tsx` `liveSaver`) produces 1 `card.edit` after 1.5s idle. | Web (`src/history/events.ts`) adds `client: "web"`, `clientVersion`; CLI (`cli/cliEvents.ts`) adds `author`, `client: "cli"`, `clientVersion`, using `deviceIdFor(author, installId)` |
| **Riftboard TUI (Native Rust)** | `riftboard/main/crates/riftboard-tui/src/store.rs` (~11 `self.log_event` sites: lines 620, 646, 703, 730, 795, 871, 954, 1140, 1219, 1278, 1291) | Mutates files with `std::fs`, then calls `self.log_event` → `riftpipe::sync::events::append_event`. | `author`, `client: "tui"`, `clientVersion`, `device_id_for(author, install_id)` |

### 1.2 Event Consumers (Readers)

All consumers read the merged union of `[<dir>/]events/*.jsonl` across all devices (time-sorted):

| Consumer | Files | What It Reads From Events | Sensitivity to Schema Change |
|---|---|---|---|
| **Web History Store** | `riftboard/main/src/history/historyStore.ts`, `src/history/events.ts` | Subscribes to `riftpipe:event` + `riftpipe:file-changed` (`affectsEventLog`), loads merged events, calls `wellFormed` → `dedupe` → `keepIdentity`. | Expects `{ ts, device, kind, ... }` (`isWellFormedEvent`). |
| **Web Activity & Card History UI** | `riftboard/main/src/history/history.ts` | `CARD_KINDS`, `isCardEvent`, `cardHistory`, `boardActivity` (hides `mesh.*` by default), `describe(e, titleOf, v, inCard)`, `eventWho`, `eventClient`, `knownTitles`, `lastKnownRow` (Unknown-column restore), `commentWho` (comment author/device label), `lastChangeByCard` + `staleness`. | **High** — currently switches on `card.*`, `comment.*`, `attachment.*`, `column.*`, `project.*`, `auth.*`, `mesh.*`, and expects `e.id`, `e.title`, `e.column`, `e.from`, `e.to`, `e.comment`, `e.name`, `e.assignee`, `e.added`, `e.removed`. |
| **Web Unread / Seen Tracker** | `riftboard/main/src/seen.ts` | Calls `lastChangeByCard` / filters out own `device`, compares newest card event timestamp against local watermark. | **High** — relies on per-card ID extraction + ignoring non-meaningful churn (e.g., position-only reorders). |
| **Rust Core / TUI Seen Tracker** | `riftboard/main/crates/riftboard-core/src/seen.rs` | `CardEvent { ts, device, kind, id }` → `last_change_by_others(events, my_device)` skips events with missing/empty `id`. | **Critical** — auto-captured events carry `path` instead of `id`; `seen.rs` MUST learn to derive card ID from `path` (via a pure extractor or riftboard-core projection) or TUI unread badges will silently break! |
| **Tests** | `src/boardCore.test.ts`, `src/history/history.test.ts`, `src/editSettle.test.ts`, `cli/riftboard.test.ts`, `crates/riftboard-tui/src/store.rs` tests | Assert specific `kind` and payload fields after mutations. | Must be updated in the migration phase (legacy reader tests stay to prove backward compatibility). |

### 1.3 Core Problem With Today's Architecture

1. **Duplication & drift across 3 frontends:** Web, CLI, and TUI each duplicate mutation-to-event logic (`boardCore.ts` ~20 sites + `store.rs` ~11 sites). Adding a new mutation or field requires touching every writer.
2. **Double source of truth:** Every mutation writes files AND writes a hand-crafted summary of what it *thinks* it wrote. Any direct file write or bug causes event/state divergence.
3. **App-side debounce boilerplate (`editSettle.ts`):** `riftboard` maintains its own `createEditSettler` timer map, board-switch guard, and visibility-change flush just to avoid emitting one `card.edit` per keystroke on `card.md`.

---

## 2. Generic Auto-Captured Event Model

### 2.1 Design Principles

1. **Zero domain concepts in `riftpipe`:** `riftpipe` only knows **paths**, **bytes**, **generic file formats** (its own `row.toml` records, generic Markdown headings/frontmatter, generic flat TOML key-value files, and opaque blobs), **batches**, **settle windows**, and **opaque context tags** (`author`, `client`, `clientVersion`).
2. **Opt-in declarative capture policy (`CaptureConfig`):** Auto-capture is disabled by default so existing `riftpipe` apps and tests see zero unsolicited log growth. An app registers a small, pure declarative `CaptureConfig` describing which path patterns are captured, how they are diffed, which fields to ignore, and optional per-rule settle timers.
3. **Sans-I/O state machine in `riftpipe-core`:** All path matching, snapshot extraction, diffing, settle coalescing, batching, and JSONL event generation live in a new pure module `riftpipe_core::sync::capture` (zero I/O, explicit `now_ms: u64`, wasm32-safe).
4. **Full backward compatibility:** Auto-captured events are ordinary JSONL lines written to the exact same `[<dir>/]events/<device>.jsonl` segments with the exact same `ts`, `device`, `kind`, `RESERVED_FIELDS`, rotation (`16 KiB`), and `PROTOCOL_VERSION = 10` LWW sync.

### 2.2 Declarative Capture Configuration (`riftpipe-core`)

```rust
/// How riftpipe summarizes changes for matching paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureFormat {
    /// Do not auto-capture matching paths.
    Off,
    /// Path + byte size only (images, PDFs, opaque attachments). Never embeds content.
    Blob,
    /// Riftpipe `row.toml` CRDT record (parsed via `riftpipe_core::file_types::record`).
    /// Emits exact per-key structural diffs (`fields`, `set`, `removed`).
    Record,
    /// Generic flat key-value TOML/INI file (e.g. `riftpipe-board.toml`).
    /// Emits exact per-key diffs (`fields`, `set`, `removed`) when <= `max_kv_bytes` (default 8 KiB).
    KvToml,
    /// Generic Markdown file: extracts optional YAML frontmatter key-value diff,
    /// first ATX H1 (`# ...`) as `heading`, optional ATX H2 (`## ...`) list as `sections`,
    /// and a boolean `bodyChanged` flag (never embeds full markdown body).
    Markdown {
        #[serde(default)]
        frontmatter: bool,
        #[serde(default)]
        heading: bool,
        #[serde(default)]
        sections: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRule {
    /// Simple glob matched against tree-relative path (`*` = one segment, `**` = any depth).
    /// First matching rule wins.
    pub pattern: String,
    pub format: CaptureFormat,
    /// Structural keys excluded from diffing (for `Record`, `KvToml`, or Markdown frontmatter).
    /// If an update ONLY changes ignored fields, NO event is emitted.
    #[serde(default)]
    pub ignore_fields: Vec<String>,
    /// Optional trailing settle window (ms) to coalesce rapid writes to the same path
    /// (e.g., 1500ms for live-edited Markdown). `0` = emit immediately on write/batch end.
    #[serde(default)]
    pub settle_ms: u64,
    /// Upper bound (ms) before a continuously-edited path flushes anyway (0 = wait for settle/explicit flush).
    #[serde(default)]
    pub max_wait_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureConfig {
    /// Ordered rules; first match wins. Unmatched paths default to `CaptureFormat::Off`.
    pub rules: Vec<CaptureRule>,
    /// Static or mutable per-writer provenance tags merged into every auto-captured event
    /// (e.g. `{"author": "alice", "client": "web", "clientVersion": "0.2.0"}`).
    /// `RESERVED_FIELDS` (`ts`, `device`, `kind`, `scope`) are stripped automatically.
    #[serde(default)]
    pub context: BTreeMap<String, serde_json::Value>,
}
```

**Hardcoded non-overridable exclusions in `riftpipe-core`:**
- `is_event_log_path(path)` (`events/*`, `*/events/*`) → **always `Off`** (prevents infinite recursion).
- `is_wal_path(path)` (`*.wal`) → **always `Off`** (WALs are already append-only logs).
- Dot-leading segments (`.*`, `*/.*`) → **always `Off`** (never synced).

**Example `riftboard` configuration (100% declarative, passed at startup):**
```ts
const RIFTBOARD_CAPTURE: CaptureConfig = {
  rules: [
    { pattern: "tickets/*/row.toml",     format: "record", ignore_fields: ["position"] },
    { pattern: "tickets/*/card.md",      format: { markdown: { heading: true } }, settle_ms: 1500 },
    { pattern: "tickets/*/comments/*.md",format: "blob" },
    { pattern: "tickets/*/attachments/*",format: "blob" },
    { pattern: "archive/*/row.toml",     format: "record", ignore_fields: ["position"] },
    { pattern: "archive/*/card.md",      format: { markdown: { heading: true } } },
    { pattern: "archive/*/comments/*",   format: "blob" },
    { pattern: "archive/*/attachments/*",format: "blob" },
    { pattern: "board.md",               format: { markdown: { heading: true, sections: true } } },
    { pattern: "riftpipe-board.toml",    format: "kv_toml" },
  ],
  context: { client: "web", clientVersion: VERSION },
};
```
*(Note: For multi-project layouts where boards live in `<project>/...`, the rule engine matches relative to the board's log dir `dir`, or strips the leading log dir cleanly via `path_log_dir` / board-scoped `fsOf(project)`.)*

### 2.3 JSONL Event Shapes

Every auto-captured event uses the existing JSONL envelope (`ts`, `device`, `kind`) plus `path`, optional `batch` (for multi-file atomic operations), optional provenance (`author`, `client`, `clientVersion`), and format-specific compact metadata:

#### 1. Structural Record / Key-Value Events (`Record`, `KvToml`)

- **Create (`record.create`):**
```json
{"ts":"2026-12-22T04:00:00.123Z","device":"<64-hex>","kind":"record.create","path":"tickets/tk_abc/row.toml","batch":"b1","fields":{"column":"Todo","done":false,"tag_bug":true,"assignee":"alice"},"client":"web","clientVersion":"0.2.0"}
```
- **Update (`record.update`):** Only non-ignored changed keys are emitted. If all changed keys are in `ignore_fields` (e.g., `position`-only drag reorder) or net diff is empty, **no event is emitted**.
```json
{"ts":"2026-12-22T04:01:00.000Z","device":"<64-hex>","kind":"record.update","path":"tickets/tk_abc/row.toml","set":{"column":{"from":"Todo","to":"Doing"},"assignee":{"from":"alice","to":"bob"}},"removed":{"tag_ungroomed":true},"client":"web","clientVersion":"0.2.0"}
```
  *(Values use native JSON primitives matching `RowValue`: string, number, bool. `set.<k>` carries `{ "from"?: old, "to": new }` where `from` is omitted if key is newly added; `removed` maps deleted keys to their previous value.)*
- **Delete (`record.delete`):**
```json
{"ts":"2026-12-22T04:05:00.000Z","device":"<64-hex>","kind":"record.delete","path":"tickets/tk_abc/row.toml","batch":"b2","fields":{"column":"Doing","done":false},"client":"web","clientVersion":"0.2.0"}
```

#### 2. Markdown File Events (`Markdown`)

Never embeds full body text (keeping segments well under the 16 KiB rotation cap and avoiding leaking megabytes of prose into event logs).

- **Create (`file.create`):**
```json
{"ts":"...","device":"...","kind":"file.create","path":"tickets/tk_abc/card.md","batch":"b1","heading":"Fix login","bytes":142,"client":"web","clientVersion":"0.2.0"}
```
  *(For `board.md` with `sections: true`, also includes `"sections":["Todo","Doing","Done"]`; if `frontmatter: true` and YAML frontmatter exists, includes `"frontmatter":{...}`.)*
- **Update (`file.update`):** Emitted only when at least one tracked facet (`heading`, `sections`, `frontmatter`, or `bodyChanged`) actually differs between baseline and settled bytes.
```json
{"ts":"...","device":"...","kind":"file.update","path":"tickets/tk_abc/card.md","heading":{"from":"Fix login","to":"Fix OAuth login"},"bodyChanged":true,"client":"web","clientVersion":"0.2.0"}
```
  For `board.md` column edits:
```json
{"ts":"...","device":"...","kind":"file.update","path":"board.md","batch":"b3","sections":{"from":["Todo","Doing","Done"],"to":["Backlog","Doing","Done"]},"client":"web","clientVersion":"0.2.0"}
```
- **Delete (`file.delete`):** Includes last-known `heading` (if `heading: true`) so consumers can still render `deleted "Fix OAuth login"` even if the original `file.create` segment was pruned or compacted.
```json
{"ts":"...","device":"...","kind":"file.delete","path":"tickets/tk_abc/card.md","batch":"b2","heading":"Fix OAuth login","client":"web","clientVersion":"0.2.0"}
```

#### 3. Opaque / Blob File Events (`Blob`)

Used for `attachments/*` and `comments/*.md` (where path alone identifies comment ID / attachment name and body doesn't need diffing in the event log):

- **Create (`file.create`):**
```json
{"ts":"...","device":"...","kind":"file.create","path":"tickets/tk_abc/attachments/screenshot.png","bytes":48120,"client":"web","clientVersion":"0.2.0"}
```
- **Update (`file.update`):** Emitted only when content hash changes (`bytes` + `changed: true`).
- **Delete (`file.delete`):**
```json
{"ts":"...","device":"...","kind":"file.delete","path":"tickets/tk_abc/comments/2026-12-22T04-00-00.000Z__alice.md","client":"web","clientVersion":"0.2.0"}
```

### 2.4 Payload Size Guardrails

Because `SEGMENT_MAX_BYTES = 16 KiB` (`core/src/sync/events.rs`), `riftpipe-core` enforces hard bounds on auto-captured metadata:
- `heading`: truncated to 256 UTF-8 chars (at char boundary).
- `sections`: capped to 64 items, each ≤ 128 chars.
- `fields` / `set` / `removed`: string values truncated to 256 chars; max 64 keys per event.
- `bytes`: integer byte length only; raw file content is NEVER written to the event log.

---

## 3. Sync, CRDT Merge, Deduplication & `editSettle.ts` Retirement Semantics

### 3.1 Local Write vs. Remote CRDT Merge (The Golden Rule)

> **Auto-capture ONLY runs on local mutations authored by the local device. It NEVER runs on remote writes/merges landing via `Syncer::apply` / `opfs_on_merged` / `TreePeer::apply_and_persist`.**

Why this is non-negotiable:
1. **No N² amplification:** The authoring peer already captured its local mutation into its own `events/<author_device>.jsonl`, which syncs to all peers. If receiving peers re-captured on CRDT merge, 1 edit in a 10-peer mesh would generate 10 redundant events and 10 log pushes.
2. **Accurate authorship & unread tracking (`seen.rs` / `seen.ts`):** Every event's `device` field is the author's signing identity. Re-capturing on merge would stamp the *receiver's* device ID on someone else's edit, breaking `eventWho()` and `last_change_by_others()`.
3. **Clean CRDT concurrency semantics:**
   - Concurrent `row.toml` edits (Peer A sets `column="Doing"`, Peer B sets `tag_bug=true`): Peer A captures `set.column` in `events/<A>.jsonl`; Peer B captures `set.tag_bug` in `events/<B>.jsonl`. `LwwRecord` merges both fields cleanly on both peers, and the merged timeline truthfully shows both actions!
   - Concurrent `card.md` text edits: Both peers capture their own settled `file.update` (`bodyChanged: true` / `heading`). Text CRDT merges the document; both peers' edits appear in history.
   - Losing LWW write: Peer A truthfully records what Peer A locally wrote; remote `mesh.merge` (hidden by default) records the transport convergence.
4. **Remote sync telemetry stays unchanged:** `mesh.merge` and `mesh.delete` continue to work identically via `web/src/storage/events.rs` (`MERGE_LOG_COALESCE_MS = 10s`, `DELETE_LOG_BATCH_MS = 1.5s`), hidden in Activity unless `showSync` is enabled.

### 3.2 Where Auto-Capture Hooks In Across All 3 Platforms

| Platform | Write Entry Point | Pre-Write Snapshot Source | Where Events Land | Deduplication Against `riftpipe connect` |
|---|---|---|---|---|
| **Web (Browser WASM/OPFS)** | `riftpipe/main/web/src/storage/file.rs` (`write_file`, `write_bytes`, `delete_file`) | Existing OPFS bytes read right before overwrite/delete (or cached in-memory `CaptureCoalescer` baseline for unsettled paths) | `web/src/storage/events.rs` (same writer queue, `riftpipe:event`, 500ms push debounce) | N/A (single writer in browser OPFS) |
| **Native Rust (`riftboard-tui`)** | New `riftpipe::sync::capture_fs::CaptureStore` wrapping a board dir (`write_text`, `write_bytes`, `remove_file`, `batch`) | Existing disk bytes read before write/remove | `riftpipe::sync::events::append_event` (with `.{device}.lock`, `author`, `client: "tui"`, `clientVersion`) | Writes `(rel_path, blake3_hash)` to local-only dotfile `.riftpipe-captured` (see §3.3) |
| **Native CLI (`riftboard` Deno)** | Thin `CapturedBoardFs` wrapper around `DiskFs` calling pure `riftpipe-core` diff/capture logic (WASM or synced `vendor/riftpipe/capture.ts`) | Existing disk bytes read via `DiskFs.read` / `readBytes` | `cli/cliEvents.ts` (same `.{device}.lock`, `deviceIdFor(author, installId)`, `author`, `client: "cli"`, `clientVersion`) | Writes `(rel_path, blake3_hash)` to local-only dotfile `.riftpipe-captured` (see §3.3) |
| **Native Daemon (`riftpipe connect` `TreePeer`)** | `riftpipe/main/src/sync/tree/io.rs` (`local_changes` / `detect_missing_in`) — **opt-in Phase 4** | Previous synced content from `Syncer` / last-seen snapshot | `riftpipe::sync::events::append_event` using daemon's own `device_id` (for raw `vim`/script edits outside CLI/TUI) | Checks `.riftpipe-captured` ring buffer; if `(rel_path, blake3_hash)` is present, skips watcher capture! |

### 3.3 Preventing Duplicate Capture Between CLI/TUI and `riftpipe connect`

When `riftpipe connect` watches a directory on disk while `riftboard` CLI or `riftboard-tui` writes to that same directory:
1. CLI / TUI **must** capture directly at write time because:
   - Offline edits (when `riftpipe connect` is not running) must still produce immediate events with accurate timestamps.
   - CLI / TUI know the user's `--author`, `client` (`cli`/`tui`), and `clientVersion`, which `fs_watch` cannot infer from an OS inotify/FSEvents notification.
2. In Phase 1–3, `riftpipe connect` does **not** run auto-capture on `fs_watch` (preserving today's exact behavior, zero risk of duplicates).
3. In optional Phase 4 (capturing raw `vim` / external script edits via `riftpipe connect`), CLI/TUI record `(rel_path, content_blake3_or_delete_sentinel, ts_ms)` into a local-only, dot-prefixed file `.riftpipe-captured` (never synced because `riftpipe` ignores dot-paths). When `TreePeer::local_changes` sees a disk change, it skips emitting an auto-captured event if `.riftpipe-captured` already contains a matching `(rel_path, hash)` entry.

### 3.4 Generic Settle / Coalescing (`CaptureCoalescer`) & Retiring `editSettle.ts` (`tk_56d31e5a`)

Today, `riftboard/main/src/editSettle.ts` (`createEditSettler`, `EDIT_SETTLE_MS = 1500`) solves a completely generic problem: **live-saved files edited on every keystroke (`CardDetail.tsx` `liveSaver`) shouldn't emit 40 events for a 40-character sentence, and shouldn't emit anything if the user reverts back to what they started with.**

Moving this into `riftpipe-core` as `CaptureCoalescer`:

```rust
pub struct PendingCapture {
    pub scope: String,        // board/tree ID (prevents cross-board leaks!)
    pub log_dir: String,      // "" or "<project>"
    pub path: String,
    pub baseline: Snapshot,   // state BEFORE the first edit in this burst
    pub latest: Snapshot,     // state AFTER the most recent edit in this burst
    pub context: BTreeMap<String, Value>,
    pub first_ms: u64,
    pub due_ms: u64,
}
```

State transitions (all pure, driven by `now_ms: u64`):
1. **`record_write(scope, log_dir, path, before_bytes, after_bytes, context, now_ms)`**:
   - Matches `path` against `CaptureConfig::rules`. If `Off`, returns `None`.
   - Extracts compact `Snapshot` (never holds full multi-MB file bodies in RAM — only parsed record fields, or `{ heading, sections, frontmatter, body_hash }` for Markdown, or `{ bytes, hash }` for blobs!).
   - If `rule.settle_ms == 0` and not inside an open batch: diffs `before -> after` immediately; if non-empty, returns `EmitNow(event)`.
   - If `rule.settle_ms > 0`:
     - If a `PendingCapture` already exists for `(scope, log_dir, path)`: keeps its original `baseline`, updates `latest = after`, bumps `due_ms = min(now_ms + settle_ms, first_ms + max_wait_ms)` (if `max_wait_ms > 0`).
     - Otherwise creates a new `PendingCapture` with `baseline = before`, `latest = after`, `first_ms = now_ms`, `due_ms = now_ms + settle_ms`.
     - Returns `ScheduleWake(due_ms)`.
2. **`poll_due(active_scope, now_ms)`**:
   - Any pending entry with `entry.scope != active_scope` is **dropped** (exact same cross-board leak guarantee as `editSettle.ts`!).
   - Any entry with `due_ms <= now_ms` is removed and diffed (`baseline -> latest`). If the net diff is empty (e.g., user typed a letter and backspaced it), **nothing is emitted**!
3. **`flush_scope(scope)`**:
   - Called automatically on board switch (BEFORE `active_board` changes), tab hide (`visibilitychange` → `hidden`), `pagehide`, and explicit `flushCapture()` in tests.
   - Emits all pending non-empty diffs for `scope` immediately.
4. **Interaction with deletes / creates on a pending path**:
   - If a path with a pending unsettled `file.update` is subsequently deleted before `settle_ms`, the pending update is cancelled (or flushed before delete if baseline differed; simplest: delete compares against `baseline`, so creating and immediately deleting within `settle_ms` cancels cleanly, while editing then deleting emits `file.delete` with the baseline/latest heading).

**Exact retirement path for `tk_56d31e5a`:**
Once `riftpipe-web` wires `CaptureCoalescer` into `write_file`/`delete_file` and exposes `flushCapture()` (and automatically calls it inside `switchBoard` / `pagehide` / `visibilitychange`), `riftboard`:
- Deletes `src/editSettle.ts` and `src/editSettle.test.ts`.
- Removes `settlers`, `settlerOf`, and `EDIT_SETTLE_MS` from `src/boardCore.ts` (replacing `flushEdits()` with a passthrough to `deps.flushCapture?.()`).
- Removes `boardId()` from `BoardDeps` if no other caller needs it (currently ONLY `createEditSettler` uses `deps.boardId`).

### 3.5 Generic Multi-File Batching (`batch` ID)

Several high-level app operations touch multiple files as one logical action (`card.create` writes `card.md` + `row.toml`; `card.archive` writes `archive/<id>/*` + deletes `tickets/<id>/*`; `column.rename` writes `board.md` + patches N `tickets/*/row.toml`; `board.rename` writes `riftpipe-board.toml` + `board.md`).

`riftpipe` provides a completely generic **transaction/batch scope**:
- **WASM / JS API:** `beginBatch(): string` / `endBatch(token: string)` (and ergonomic `withBatch(fn)` helper).
- **Native Rust API:** `store.batch(|tx| { ... })`.
- **Semantics:**
  - Every auto-captured event emitted while a batch is open receives the same compact `"batch": "<short-id>"` field (e.g., 8-char random/monotonic token).
  - Nested `withBatch` calls join the outer batch (re-entrant).
  - Events inside a batch with `settle_ms == 0` are buffered until `endBatch()` and flushed together (in order) in a single event-log write + single `riftpipe:event` burst!
  - If a batch fails/throws mid-way after writing some files, already-written files still flush their events in `finally` (truthful audit log of what actually hit storage).
- **Fallback for unbatched writers** (e.g., external `vim` edits or crashed/partial ops): `riftboard`'s event projector (§4.2) still handles unbatched individual events gracefully and can optionally fold same-device events within a tight time window (`≤ 2000ms`) for pairs like `card.md` + `row.toml`.

---

## 4. Complete Mapping: `boardCore.ts` (~20 `deps.logEvent` Sites) → Auto-Captured Events & `history.ts`

### 4.1 Complete 1-to-1 Call-Site Mapping Table

Every `deps.logEvent` site in `riftboard/main/src/boardCore.ts` (all 20 occurrences, including `settlerOf` and `comment.add`/`comment.delete`), plus the corresponding TUI sites in `crates/riftboard-tui/src/store.rs`:

| # | `boardCore.ts` Line & Function | Legacy Event (`kind` + payload) | Underlying File Writes (wrapped in `withBatch` when multi-file) | Auto-Captured Event(s) from `riftpipe` | Projected / Described Output in `history.ts` |
|---|---|---|---|---|---|
| 1 | L372 `addCard` | `card.create` `{ id, column, title, tags?, assignee? }` | `tickets/<id>/card.md` (create) + `tickets/<id>/row.toml` (create) | Batch: `file.create(tickets/<id>/card.md, heading)` + `record.create(tickets/<id>/row.toml, fields:{column,done,tag_*,assignee?})` | `created “<title>” in <column>` (`inCard`: `created in <column>`) |
| 2 | L384/L440/L505 `editCard`/`patchCard` (title via `editSettle`) | `card.edit` `{ id, field:"title", value }` | `tickets/<id>/card.md` (write, settled 1.5s) | `file.update(tickets/<id>/card.md, heading:{from,to}, bodyChanged:false)` | `renamed a card to “<to>”` (`inCard`: `renamed to “<to>”`) |
| 3 | L384/L442/L506 `editCard`/`patchCard` (desc via `editSettle`) | `card.edit` `{ id, field:"description" }` | `tickets/<id>/card.md` (write, settled 1.5s) | `file.update(tickets/<id>/card.md, bodyChanged:true)` *(if both title & desc changed in same settle window: emits both `heading` & `bodyChanged:true` in 1 event, projected to 2 items or combined)* | `edited the description of “<T>”` (`inCard`: `edited the description`) |
| 4 | L439 `editCard` (move) | `card.move` `{ id, from, to }` | `tickets/<id>/row.toml` (patch `column`, `position`, `done`) | `record.update(tickets/<id>/row.toml, set:{column:{from,to}, done?:...})` (`position` ignored!) | `moved “<T>” from <from> to <to>` (`inCard`: `moved from <from> to <to>`) |
| 5 | L502 `patchCard` (move) | `card.move` `{ id, from, to }` | `tickets/<id>/row.toml` (patch `column`, `position`, `done`) | Same as #4 (batched with #6/#7 if multiple fields changed in one `patchCard`) | Same as #4 |
| 6 | L503 `patchCard` (tags) | `card.tag` `{ id, added, removed }` | `tickets/<id>/row.toml` (patch `tag_<t>`) | `record.update(tickets/<id>/row.toml, set:{tag_a:{to:true}}, removed:{tag_b:true})` *(or `to:false`)* | `tagged #a, untagged #b on “<T>”` (or `groomed “<T>”` if only `ungroomed` removed) |
| 7 | L504 `patchCard` (assign) | `card.assign` `{ id, assignee }` | `tickets/<id>/row.toml` (patch/delete `assignee`) | `record.update(tickets/<id>/row.toml, set:{assignee:{from?,to}})` or `removed:{assignee:old}` | `assigned “<T>” to “<assignee>”` / `unassigned “<T>”` |
| 8 | L532 `tagCard` | `card.tag` `{ id, added, removed }` | `tickets/<id>/row.toml` (patch `tag_<t>`) | Same as #6 | Same as #6 |
| 9 | L543 `addComment` *(Subtask 4)* | `comment.add` `{ id, comment: name }` | `tickets/<id>/comments/<name>.md` (create) | `file.create(tickets/<id>/comments/<name>.md, bytes)` | `commented on “<T>”` (`inCard`: `commented`); **`commentWho()`** extracts `<name>` from `path`! |
| 10 | L597 `deleteCard` | `card.delete` `{ id, title }` | Deletes `tickets/<id>/row.toml`, `card.md`, `comments/*`, `attachments/*` | Batch: `record.delete(tickets/<id>/row.toml)` + `file.delete(tickets/<id>/card.md, heading)` + `file.delete(...)` | Folded by batch into 1 entry: `deleted “<heading>”` (`inCard`: `deleted the card`) |
| 11 | L705 `archiveCard` | `card.archive` `{ id, title }` | Creates `archive/<id>/*` (`row.toml` with `archived_at`, `card.md`, comments, attachments) + deletes `tickets/<id>/*` | Batch: `record.create(archive/<id>/row.toml)` + `file.create(archive/<id>/card.md, heading)` + `record.delete(tickets/<id>/row.toml)` + `file.delete(tickets/<id>/card.md, heading)` + ... | Batch has `archive/<id>/row.toml` create + `tickets/<id>/row.toml` delete → folded into 1 entry: `archived “<heading>”` (`inCard`: `archived the card`) |
| 12 | L748 `unarchiveCard` | `card.unarchive` `{ id, title, to }` | Creates `tickets/<id>/row.toml` (`column: to`) + `card.md` + restores comments/attachments + deletes `archive/<id>/*` | Batch: `record.create(tickets/<id>/row.toml, fields:{column:to,...})` + `file.create(tickets/<id>/card.md, heading)` + `record.delete(archive/<id>/row.toml)` + ... | Batch has `tickets/<id>/row.toml` create + `archive/<id>/row.toml` delete → folded into 1 entry: `brought “<heading>” back from the archive to <to>` |
| 13 | L774 `addAttachment` | `attachment.add` `{ id, name }` | `tickets/<id>/attachments/<name>` (writeBytes) | `file.create(tickets/<id>/attachments/<name>, bytes)` | `attached “<name>” to “<T>”` (`inCard`: `attached “<name>”`) |
| 14 | L787 `deleteAttachment` | `attachment.delete` `{ id, name }` | `tickets/<id>/attachments/<name>` (remove) | `file.delete(tickets/<id>/attachments/<name>)` | `deleted attachment “<name>” from “<T>”` (`inCard`: `deleted attachment “<name>”`) |
| 15 | L794 `deleteComment` *(Subtask 4)* | `comment.delete` `{ id, comment: commentId }` | `tickets/<id>/comments/<commentId>.md` (remove) | `file.delete(tickets/<id>/comments/<commentId>.md)` | `deleted a comment on “<T>”` (`inCard`: `deleted a comment`) |
| 16 | L834 `renameBoard` | `board.rename` `{ name }` | `riftpipe-board.toml` (write `name`) + optional `board.md` (retitle H1) | Batch: `record.update(riftpipe-board.toml, set:{name:{from,to}})` + optional `file.update(board.md, heading:{from,to})` | Folded into 1 entry: `renamed the board to “<to>”` |
| 17 | L846 `initBoard` | `board.create` `{ name, columns }` | `riftpipe-board.toml` (create) + optional `board.md` (create) | Batch: `record.create(riftpipe-board.toml, fields:{name})` + optional `file.create(board.md, heading, sections)` | Folded into 1 entry: `created this board, “<name>”` |
| 18 | L874 `addColumn` | `column.add` `{ column }` | `board.md` (write) | `file.update(board.md, sections:{from,to})` where `to` adds 1 item `column` | `added the column “<column>”` |
| 19 | L895 `renameColumn` | `column.rename` `{ from, to, cards }` | `board.md` (write) + N `tickets/<id>/row.toml` patches (`column: from -> to`) | Batch: `file.update(board.md, sections:{from,to})` + N `record.update(tickets/<id>/row.toml, set:{column:{from,to}})` | Folded in board Activity into 1 entry: `renamed the column “<from>” to “<to>”` *(suppresses the N bulk card moves from Activity spam; still updates `lastKnownRow`!)* |
| 20 | L908 `moveColumn` | `column.move` `{ column, to }` | `board.md` (write) | `file.update(board.md, sections:{from,to})` where `to` is a single-move permutation of `from` | `moved the column “<column>” to position <idx+1>` |
| 21 | L923 `removeColumn` | `column.remove` `{ column }` | `board.md` (write) | `file.update(board.md, sections:{from,to})` where `to` removes 1 item `column` | `removed the column “<column>”` |

*(Count note: `boardCore.ts` has 19 direct `deps.logEvent` call lines + 1 inside `settlerOf` invoked at 4 sites = 20 distinct `deps.logEvent(...)` expressions covering all 21 rows above; TUI `store.rs` has ~11 `self.log_event` calls covering a subset of the exact same file operations.)*

### 4.2 `riftboard` Event Projection & `history.ts` Architecture

Rather than bloating `describe()` with sprawling `if/else` branches over raw paths, `riftboard` introduces a single pure, zero-I/O projection function in `src/history/project.ts` (mirrored in Rust inside `crates/riftboard-core/src/events.rs` for TUI `seen.rs`):

```ts
/**
 * Normalize a chronological stream of mixed events (legacy semantic events +
 * new riftpipe auto-captured `file.*`/`record.*` events) into canonical
 * display/query events.
 *
 * - Legacy events (`card.*`, `comment.*`, `attachment.*`, `column.*`, `board.*`,
 *   `project.*`, `auth.*`, `mesh.*`) pass through unchanged (100% backward compat).
 * - Auto-captured events sharing a `(device, batch)` are folded as a group
 *   (archive, unarchive, card create, card delete, board create/rename,
 *   column rename + bulk card row updates, multi-field patchCard).
 * - Single unbatched auto-captured events map directly by path regex + diff payload.
 * - Unrecognized auto-captured paths fall back cleanly to `"updated <path>"` /
 *   `"created <path>"` / `"deleted <path>"` (never crashing or dropping unknown files).
 */
export function projectEvents(raw: readonly HistoryEvent[]): HistoryEvent[];
```

Let's verify every subtle edge case in `projectEvents()` and `history.ts`:

1. **`card.archive` vs `card.unarchive` vs `card.create` vs `card.delete`:**
   - **Archive:** batch contains `record.create` on `archive/<id>/row.toml` (or `file.create` on `archive/<id>/card.md`) AND `record.delete` / `file.delete` on `tickets/<id>/*` → emits single projected `card.archive { id, title }`, absorbing all per-attachment/comment copy+delete noise!
   - **Unarchive:** batch contains `record.create` on `tickets/<id>/row.toml` AND `record.delete` / `file.delete` on `archive/<id>/*` → emits single projected `card.unarchive { id, title, to: fields.column }`, absorbing copy+delete noise!
   - **Create:** batch contains `record.create` on `tickets/<id>/row.toml` (without `archive/<id>/*` delete) → emits single projected `card.create { id, column, title, tags?, assignee? }` (reading `title` from paired `file.create` on `tickets/<id>/card.md`).
   - **Delete:** batch contains `record.delete` on `tickets/<id>/row.toml` (without `archive/<id>/*` create) → emits single projected `card.delete { id, title }` (reading `title` from paired `file.delete` on `tickets/<id>/card.md`'s `heading`).
2. **`board.md` `sections` diff → `column.add` / `column.remove` / `column.rename` / `column.move`:**
   Pure diff of `from: string[]` vs `to: string[]`:
   - `to.length === from.length + 1` and removing the 1 extra element `c` from `to` equals `from` → `column.add { column: c }`.
   - `from.length === to.length + 1` and removing the 1 missing element `c` from `from` equals `to` → `column.remove { column: c }`.
   - `from.length === to.length` and exactly 1 index `i` differs (`from[i] !== to[i]`) → `column.rename { from: from[i], to: to[i], cards: batchCardMoveCount }`. Any `record.update` events in the same batch whose `set.column` matches `from[i] -> to[i]` are absorbed into `cards` count (not emitted as individual `card.move` spam!).
   - `from.length === to.length` and `to` is a permutation of `from` where moving 1 element `c` to index `idx` reproduces `to` → `column.move { column: c, to: idx }`.
   - Any multi-column manual edit of `board.md` (e.g., edited in `vim`) → fallback `board.columns` (`updated board columns`).
3. **Subtask 4 (`comment.add` & `comment.delete`) and `commentWho()`:**
   - `file.create` on `tickets/<id>/comments/<commentId>.md` projects to `{ ...env, kind: "comment.add", id, comment: commentId }`.
   - `file.delete` on `tickets/<id>/comments/<commentId>.md` projects to `{ ...env, kind: "comment.delete", id, comment: commentId }`.
   - Because `projectEvents` runs at the boundary of `historyStore.ts` (before `describe`, `commentWho`, `knownTitles`, `lastKnownRow`, `cardHistory`, `boardActivity`, `lastChangeByCard`), **every downstream helper in `history.ts` and `seen.ts` works with zero duplicated logic!**
4. **`patchCard` changing multiple `row.toml` fields at once:**
   - A single `record.update` on `tickets/<id>/row.toml` may contain `set.column`, `set.assignee`, and `set.tag_*` / `removed.tag_*` simultaneously.
   - `projectEvents` expands one multi-field `record.update` into the exact corresponding projected events (`card.move`, `card.assign`, `card.tag`) — matching today's UI behavior 1:1 (or keeps `card.check` fallback if `done` flipped without `column` changing).
   - **Tag field decoding:** `riftboard`'s `ticketRow.ts` stores tags as `tag_<name> = true` (removed by deleting key or setting `false`). `projectEvents` inspects `set`/`removed` keys starting with `tag_`, deriving `added` and `removed` arrays identically to `tagChanges()`.
5. **`board.create` & `board.rename` (currently missing from `describe()`):**
   - Today `boardCore.ts` logs `board.create` and `board.rename`, while `history.ts` `describe()` only had `case "project.create"` / `case "project.rename"`. Adding `case "board.create"` and `case "board.rename"` in `describe()` fixes that pre-existing gap cleanly.
6. **`crates/riftboard-core/src/seen.rs` (TUI unread badges):**
   - `CardEvent` adds `#[serde(default)] pub path: Option<String>` (and optional `set`/`removed` check if needed).
   - Helper `CardEvent::card_id(&self) -> Option<&str>`:
     - If `self.kind.starts_with("mesh.")`, returns `None`.
     - If `self.id` is `Some(non_empty)`, returns `Some(id)` (legacy events).
     - Else if `self.path` starts with `tickets/` or `archive/`, extracts the second path segment `<id>` (ignoring dot-leading dirs).
   - Because `position` is in `ignore_fields` for `row.toml`, drag-reordering never emits a `record.update` event in the first place, so `last_change_by_others` never false-positives!
   - Special case: bulk `column.rename` emits `record.update` for each moved card in the same `batch` as `board.md`; `seen.rs` can either accept that (same as before or slightly stricter) OR skip `record.update` events whose `batch` also contains a `board.md` `sections` rename! Skipping `board.md`-batched bulk renames is a 10-line pass over `events` and matches today's exact behavior (where `column.rename` had no `id` and didn't mark every card in that column unread!).
7. **`keepIdentity` in `history.ts`:**
   - Because `projectEvents` is deterministic, running `keepIdentity` on the projected list preserves Solid `<For>` row identity identically to today.

---

## 5. Decision Points Requiring Owner Sign-Off

Only the minimal architectural decisions where two reasonable options exist:

### Decision 1: Auto-capture event kind taxonomy in `riftpipe`
How should `riftpipe` name the generic auto-captured event kinds?
1. **(Recommended)** **Two format families: `record.create` / `record.update` / `record.delete` (for `Record` & `KvToml`) and `file.create` / `file.update` / `file.delete` (for `Markdown` & `Blob`).** Mirrors `riftpipe`'s own data model (`row.toml` CRDT records vs files), makes diff payloads self-describing (`fields`/`set`/`removed` vs `heading`/`sections`/`bodyChanged`/`bytes`), and keeps schemas small and unambiguous.
2. **Single unified `file.create` / `file.update` / `file.delete` namespace** with a `format` discriminator field (`"record" | "kv" | "markdown" | "blob"`). Fewer kind strings, slightly flatter switch statements, but mixes structural row diffs and opaque file metadata under one kind.

### Decision 2: `board.md` column change extraction (`Markdown { sections: true }`)
How should `riftpipe` capture changes to `board.md` (which stores columns as `## Column` headings)?
1. **(Recommended)** **Generic ATX Markdown outline support (`heading: bool` for `# H1`, `sections: bool` for `## H2` list, `frontmatter: bool` for YAML `---`)** in `CaptureFormat::Markdown`. 100% generic Markdown semantics (useful to any docs/notes/kanban app on `riftpipe`), tiny payload, and captures `column.add`, `column.rename`, `column.move`, and `column.remove` automatically with zero hand-written `logEvent` calls.
2. **Keep `column.*` (4 calls) as explicit app `logEvent` calls** and only extract `# H1` + `bodyChanged` for Markdown. Slightly simpler Markdown parser in `riftpipe-core`, but leaves 4 hand-written `logEvent` calls in `boardCore.ts` instead of retiring all ~20.

### Decision 3: Multi-file grouping mechanism (`batch` ID)
How should compound operations (`card.create`, `card.archive`, `card.unarchive`, `card.delete`, `column.rename`, `board.rename`) be grouped so the Activity feed shows 1 clean line instead of 4–20 raw file events?
1. **(Recommended)** **Generic `withBatch(fn)` / `beginBatch()`–`endBatch()` API in `riftpipe` stamping an optional `"batch": "<id>"` field on events emitted within the scope** (plus reader-side temporal fallback for unbatched external edits). Zero domain knowledge in `riftpipe` (pure transaction ID), 100% deterministic even under slow OPFS/disk I/O or concurrent peers, and batches disk/OPFS log writes into 1 append.
2. **No `batch` API in `riftpipe`; rely purely on reader-side temporal heuristic folding** (same `device` within N ms). Slightly smaller `riftpipe` API surface, but fragile when an archive/rename of many attachments takes >2s on slow storage or when two fast user actions collide in the same window.

### Decision 4: Scope of `riftpipe connect` filesystem-watcher auto-capture (Phase 4)
Should `riftpipe connect` (`src/sync/tree/io.rs`) also auto-capture raw disk edits made outside CLI/TUI (e.g., editing `card.md` in `vim`)?
1. **(Recommended)** **Defer `TreePeer` fs-watcher auto-capture to a separate follow-up PR (Phase 4, opt-in via config + `.riftpipe-captured` dedupe ring buffer).** Phases 1–3 deliver 100% of `tk_214fe44b` and `tk_56d31e5a` across Web, CLI, and TUI with zero risk of duplicate events or watcher races, while preserving a clean extension path for raw editor capture later.
2. **Include `TreePeer` fs-watcher auto-capture in the initial rollout** and make CLI/TUI stop logging directly whenever `riftpipe connect` is running. Avoids `.riftpipe-captured` dedupe, but loses CLI/TUI `author`/`client`/`clientVersion` provenance when the daemon is active and creates inconsistent behavior between online vs offline CLI runs.

### Decision 5: CLI (`cli/riftboard.ts`) capture engine implementation
How should the Deno CLI share `riftpipe-core`'s capture/diff logic?
1. **(Recommended)** **Export `riftpipe-core`'s `CaptureEngine` via WASM (same package `riftboard/wasm` already builds) OR a small zero-dep TypeScript mirror in `vendor/riftpipe/capture.ts` generated/tested against shared JSON fixtures from `riftpipe-core`.** Specifically, keeping a tiny pure TS `vendor/riftpipe/capture.ts` (matching `vendor/riftpipe/rows.ts`'s existing pattern!) keeps `deno test` fast with zero WASM boot in CLI and unit tests, verified by cross-language golden fixtures.
2. **Load `riftpipe-web` / `kanban_wasm` WASM inside Deno CLI.** Single Rust implementation with zero TS duplication, at the cost of WASM startup latency on every short-lived `riftboard` CLI invocation.

---

## 6. Phased Implementation Plan

Each phase is independently mergeable, builds cleanly, passes all existing tests plus new tests, and preserves full backward compatibility with peers running older versions.

### Phase 1 — `riftpipe`: Pure Sans-I/O Capture Engine in `riftpipe-core`
- **Repo:** `riftpipe`
- **Files to add / edit:**
  - `core/src/sync/capture.rs` (new) + re-export from `core/src/sync/mod.rs`:
    - `CaptureFormat`, `CaptureRule`, `CaptureConfig`, `glob_match` (supporting `*` and `**`, pure Rust, no regex dep).
    - Pure snapshot extractors:
      - `extract_record_snapshot(bytes)` (reuses `crate::file_types::record::parse_row` / `RowValue`).
      - `extract_kv_toml_snapshot(bytes)` (lightweight flat key-value TOML parser with 8 KiB cap).
      - `extract_markdown_snapshot(bytes, opts)` (ATX `# H1`, `## H2`, optional YAML frontmatter, blake3 body hash).
      - `extract_blob_snapshot(bytes)` (`bytes` len + blake3 hash).
    - Pure diff engine: `diff_snapshots(before, after, &rule) -> Option<CapturedEvent>`.
    - Pure `CaptureCoalescer`: `record_write`, `record_delete`, `begin_batch`, `end_batch`, `poll_due`, `flush_scope`, `drop_other_scopes` — explicit `now_ms: u64`, zero I/O, zero clocks.
    - Hardcoded invariant checks: `is_event_log_path`, `is_wal_path`, dot-segments always ignored.
  - `core/src/sync/capture_tests.rs` (or `#[cfg(test)]` module in `capture.rs`):
    - Unit tests for glob matching, `ignore_fields` suppression (e.g. `position`-only change → `None`), Markdown H1/H2/frontmatter/body-only diffs, payload truncation bounds, settle coalescing (`A -> B -> C` emits `A -> C`; `A -> B -> A` emits nothing), cross-scope drop on board switch, batch grouping & nesting, event-log/WAL/dotfile exclusion.
- **Verification:**
  - `cargo test -p riftpipe-core`
  - `cargo check -p riftpipe-core --target wasm32-unknown-unknown`
  - `deploy/hal-check.sh` (in `riftpipe/main`)

### Phase 2 — `riftpipe`: Web (WASM/OPFS) & Native Rust Capture Shells
- **Repo:** `riftpipe`
- **Files to add / edit:**
  - `web/src/storage/capture.rs` (new) + wire into `web/src/storage/file.rs` and `web/src/storage/events.rs`:
    - Thread-local `CaptureCoalescer` + `CaptureConfig`.
    - `#[wasm_bindgen]` exports:
      - `configureAutoCapture(configJson: string): void`
      - `setCaptureContext(contextJson: string): void`
      - `beginCaptureBatch(): string`
      - `endCaptureBatch(token: string): Promise<void>`
      - `flushAutoCapture(): Promise<void>`
    - Hook `write_file`, `write_bytes`, `delete_file` in `web/src/storage/file.rs` to snapshot existing OPFS bytes before mutation and feed `CaptureCoalescer` after write succeeds.
    - **Crucial:** Confirm `opfs_on_merged` / `TreeSync` remote apply paths in `web/src/sync/tree_sync.rs` do NOT pass through `capture.rs`!
    - Hook board switch (`set_active_board`) to call `flush_scope(prev_board)` before switching, and arm `gloo_timers::future::TimeoutFuture` for settled writes.
    - Batch emission appends all due events for a batch through `web/src/storage/events.rs`'s single writer queue.
  - `src/sync/capture_fs.rs` (new) + export from `src/sync/mod.rs`:
    - Native `CaptureStore` struct wrapping `(root_dir, log_dir, device_id, CaptureConfig, CaptureCoalescer)`.
    - Methods: `write_text`, `write_bytes`, `remove_file`, `batch(|tx| ...)`, `flush(now_ms)`.
    - Appends captured events via `crate::sync::events::append_event`.
- **Verification:**
  - `cargo test` (native unit + integration tests for `CaptureStore`: single write, `ignore_fields`, batching, lock-safe append, rotation).
  - `wasm-pack` / web build + browser/headless tests verifying local OPFS write captures event, remote CRDT merge does NOT capture event, `settle_ms` coalesces rapid writes, board switch flushes without cross-board leak.
  - `deploy/hal-check.sh` (in `riftpipe/main`).

### Phase 3 — `riftboard`: Event Projection, `seen.rs` Compatibility, & Dual-Read Safety
*(Land reader support BEFORE switching writers so mixed-version peers never see raw unformatted events!)*
- **Repo:** `riftboard`
- **Files to add / edit:**
  - `src/history/project.ts` (new):
    - `projectEvents(raw)` implementing the complete §4.1–§4.2 mapping table (both legacy pass-through and auto-captured `file.*`/`record.*` projection, batch folding, `board.md` `sections` diff → `column.*`, `row.toml` tag/column/assignee decoding, archive/unarchive recognition).
  - `src/history/history.ts`:
    - Add `case "board.create"` and `case "board.rename"` in `describe()`.
    - Ensure `describe`, `knownTitles`, `lastKnownRow`, `commentWho`, `lastChangeByCard`, `cardHistory`, `boardActivity` operate on projected events (via `historyStore.ts` calling `projectEvents` right after `dedupe`).
  - `src/history/project.test.ts` (new) + `src/history/history.test.ts`:
    - Exhaustive tests covering every single row in §4.1, mixed legacy + auto-captured timelines, unbatched fallback, unknown paths, `commentWho`, `lastKnownRow` across `column.rename`, and `seen.ts` unread detection.
  - `crates/riftboard-core/src/seen.rs`:
    - Extend `CardEvent` with `path: Option<String>` and `batch: Option<String>`, implement `card_id()` fallback from `tickets/<id>/...` and `archive/<id>/...`, skip `mesh.*` and `board.md`-batched bulk column-rename row updates.
    - Add Rust unit tests covering legacy events, auto-captured events, mixed logs, `mesh.*`, and bulk `column.rename` batches.
- **Verification:**
  - `deno test` (all history/project/seen tests pass)
  - `cargo test -p riftboard-core`
  - `deploy/hal-check.sh` (in `riftboard/main`)

### Phase 4 — `riftboard`: Switch Web, CLI, and TUI Writers to Auto-Capture (`tk_214fe44b`)
- **Repo:** `riftboard`
- **Files to add / edit:**
  - `wasm/src/lib.rs` (re-export `configureAutoCapture`, `setCaptureContext`, `beginCaptureBatch`, `endCaptureBatch`, `flushAutoCapture` from `riftpipe-web` if re-exported via `kanban_wasm`).
  - `vendor/riftpipe/capture.ts` (new, if Decision 5 = Option 1) + `cli/capturedFs.ts` wrapping `DiskFs` with `CaptureConfig` + `withBatch` + `cliEventLogger`.
  - `src/fs.ts` + `src/board.ts`:
    - Register `RIFTBOARD_CAPTURE` config on startup (`configureAutoCapture`) and wire `withBatch` + `flushCapture` onto `BoardFs` / `BoardDeps`.
  - `src/boardCore.ts`:
    - Wrap compound ops (`addCard`, `patchCard`, `deleteCard`, `archiveCard`, `unarchiveCard`, `renameBoard`, `initBoard`, `renameColumn`) in `deps.withBatch(project, async () => { ... })`.
    - **Remove all ~20 hand-written `deps.logEvent(...)` calls** (and remove `logEvent` from `BoardDeps`).
  - `crates/riftboard-tui/src/store.rs`:
    - Wire `riftpipe::sync::capture_fs::CaptureStore` with `RIFTBOARD_CAPTURE` + `{ author, client: "tui", clientVersion }`.
    - Replace all ~11 `self.log_event(...)` calls with `CaptureStore` writes inside `.batch(...)`.
  - Update `src/boardCore.test.ts`, `cli/riftboard.test.ts`, `crates/riftboard-tui/src/store.rs` tests to verify projected activity/history output and raw auto-captured JSONL structure.
- **Verification:**
  - `deno test`
  - `cargo test` (workspace: `riftboard-core` + `riftboard-tui`)
  - Web UI manual/smoke check: create/edit/move/tag/assign/comment/attach/archive/unarchive/delete card, add/rename/move/remove column, rename board, verify Activity feed, per-card History, `commentWho`, unread dots, and cross-peer sync with zero duplicate events.
  - `deploy/hal-check.sh` (in `riftboard/main`)

### Phase 5 — `riftboard`: Retire `editSettle.ts` (`tk_56d31e5a`)
- **Repo:** `riftboard`
- **Files to delete / edit:**
  - Delete `src/editSettle.ts` and `src/editSettle.test.ts`.
  - Remove `createEditSettler`, `EDIT_SETTLE_MS`, `settlers`, `settlerOf`, and `deps.boardId` (if unused) from `src/boardCore.ts`.
  - Wire `flushEdits()` (called on board switch, `visibilitychange`, `pagehide`) directly to `riftpipe`'s `flushAutoCapture()`.
  - Verify `CardDetail.tsx`'s `liveSaver` produces exactly 1 `file.update` event after 1.5s typing pause, 0 events if text is reverted back to baseline before settle, and flushes cleanly on tab hide or board switch without cross-board leaks.
- **Verification:**
  - `deno test`
  - `rg "editSettle|createEditSettler|EDIT_SETTLE_MS"` returns 0 matches.
  - `deploy/hal-check.sh` (in `riftboard/main`)

### Phase 6 (Optional Follow-Up) — `riftpipe`: Native `TreePeer` Watcher Auto-Capture for External Editors
- **Repo:** `riftpipe`
- **Scope (per Decision 4):**
  - Add local-only `.riftpipe-captured` ring buffer written by `CaptureStore` / CLI `CapturedFs`.
  - Opt-in `CaptureConfig` on `TreePeer` (`src/sync/tree/io.rs`) so edits made by external tools (`vim`, shell scripts) in a synced folder are also auto-captured without duplicating events already captured by CLI/TUI.
- **Verification:**
  - Integration tests in `src/sync/tree/tests/` verifying external edit capture, CLI+daemon zero-duplicate guarantee, and remote merge non-capture.
  - `deploy/hal-check.sh` (in `riftpipe/main`)

---

## 7. Out of Scope

- Changing `PROTOCOL_VERSION` (`10`), mesh wire framing, or event-log segment format/rotation (`SEGMENT_MAX_BYTES = 16 KiB`).
- Migrating or rewriting existing historical `events/*.jsonl` segments on disk/OPFS (all legacy events remain natively readable forever).
- Storing full Markdown descriptions or binary attachment payloads inside event logs.
- Adding any kanban/ticket/board/column/tag/comment identifiers or logic into `riftpipe` or `riftpipe-core`.
