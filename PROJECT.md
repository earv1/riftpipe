# riftpipe — project status & resume notes

> Resume doc for picking the project back up (e.g. after reopening in a new
> directory / fresh session). Deep architecture + decision trail lives in
> **DESIGN.md**; this file is the "where are we, what's next, how to run it."

## What it is
A Unix-like terminal construct for **live, peer-to-peer collaborative text** —
"pipe a document to other computers and converge." eg-walker CRDT
(diamond-types) over **iroh** QUIC, end-to-end encrypted, no central server. The
flagship use is the **`--pipe` editor protocol + a neovim bridge** for live
char-level collaborative editing.

(Name: was `autoshare`, renamed to **riftpipe** — unique, free crate/org,
riftpipe.io/.sh available. "Open a rift, pipe through it.")

## Repo / branch state
- GitHub: **https://github.com/earv1/riftpipe** (public).
- Current state: PRs #2–#10 are merged (2026-11-22 … 11-24): #2 protocol
  versioning + security series, #3 post-merge cleanup, #4 CLI request/approve,
  #5 passkey ceremony, #6 live reconnection, #7 history view, #8 restricted-host
  persistence, #9 mesh anti-entropy, #10 tree/mesh deletes (`PROTOCOL_VERSION`
  6). New work goes on feature branches + PRs.
- **Guardrail:** a hook blocks committing/pushing to `main` (and any command
  containing the word "main") — the user pushes branches and merges PRs. Claude
  does not commit on `main`; current work is left in the working tree.
- Local dir renamed to `riftpipe/` (this file moved with it).
- Branch `discovery`: board-record discovery (`connect --discovery
  n0|dht|both`, `--pkarr-relay <url>|none`, `--direct-dht` (opt-in, client-only); browser
  `setDiscovery`, kanban `?discovery=`/`?pkarr=`). `n0` is still the default;
  no wire/`PROTOCOL_VERSION` change. Real-network checks are ignored tests:
  `cargo test --test rendezvous_real -- --ignored`, `cargo test --test dht_real
  -- --ignored`. See roadmap item 3 and SECURITY.md "Discovery metadata".

## How to build / run
```sh
cargo test --workspace --all-features   # library suite (riftpipe + core), 0 warnings (under hermetic-net.sh)
```
The standalone `riftpipe` CLI binary lives in [`earv1/riftpipe-cli`](https://github.com/earv1/riftpipe-cli), board-specific sync (`riftboard-sync`) lives in [`earv1/riftboard`](https://github.com/earv1/riftboard), and the TimescaleDB/Postgres telemetry collector (`riftpipe-telemetry`) lives in [`earv1/riftpipe-telemetry`](https://github.com/earv1/riftpipe-telemetry).
CLI (all generic — no app verbs, see `agent.md`):
`riftpipe share <file|dir> [--mode rw|ro|drop] [--ttl <dur>] [--uses <n>] [--auto-approve] [--format text|md|json] [--name <label>] [--state-dir <dir>] [--service] [--resume]` ·
`riftpipe join <inv1...> [dest] [--once] [--timeout <dur>] [--file] [--name <label>] [--state-dir <dir>] [--service] [--resume]` ·
`riftpipe shares list|status|stop [id] [--state-dir <dir>] [--json] [--keep-service]` ·
`riftpipe invite add|create|list|revoke|serve|join` (mint, inspect, and revoke `inv1.` invites by share name/ID or `--state-dir`) ·
`riftpipe peers list|revoke <device-id-or-prefix> [id] [--state-dir <dir>] [--json]` (live or offline epoch-rotating peer revocation) ·
`riftpipe pipe share <file|dir> [--pipe] [--metrics <path>]` ·
`riftpipe pipe join <ticket> <file|dir> [--pipe]` ·
`riftpipe boards host|join|list|link|remove|run|status` (manage
`~/.config/riftpipe/boards.toml` and sync every listed board in one `boards run`
process, one OS thread per board) ·
`riftpipe boards reset-auth-mark <slug>` (drop a stopped host's auth.state
high-water mark, to resume a trust log restored from a backup) ·
`riftpipe connect <connection-id> <dir> [--signal ws://…]` (tree sync with a
core-protocol peer, e.g. a browser board) ·
`riftpipe connect … <dir> --restricted [--name <text>]` (a restricted board;
a keyless joiner auto-asks for access) ·
`riftpipe requests|approve|members <dir>` (the running restricted peer's
pending requests / approve by safety code or id / member list) ·
`riftpipe serve <dir> [--port]` (generic static host + SSE change events) ·
`riftpipe query <dir> <table> [--where f=v]... [--sort f] [--desc] [--limit n]`
(rows — `<table>/<id>/row.toml` — as JSON lines, typed by `[[table]]` hints) ·
`riftpipe signal [--port]` ·
`riftpipe server [add|status|remove]` (on-demand scale-to-zero board server and enrollment) ·
`riftpipe pkarr-relay [--port 0] [--bind 127.0.0.1]` (in-memory pkarr relay
for tests / self-hosted board discovery). The kanban app has **no server** — its board
domain is TypeScript in the page over riftpipe's wasm file API;
`riftpipe serve` hosts the static bundle.

nvim bridge (session-local, no install):
```sh
RIFTPIPE_BIN=./target/debug/riftpipe RIFTPIPE_ARGS="pipe share /path/file --pipe" \
  nvim -c 'luafile nvim/riftpipe.lua' /path/file
# RIFTPIPE_MODE=snapshot forces the Phase 1 (whole-buffer snapshot) fallback.
# Tests: nvim --headless -u NONE -l nvim/test/unit.lua
#        cargo build && nvim --headless -u NONE -l nvim/test/e2e.lua
#        cargo test --test nvim_bridge -- --include-ignored
```

## Module map
Crates: `core/` (`riftpipe-core`: pure, wasm-safe — text CRDT, tree sync
protocol, `record`, wal frames, epoch keys, anti-entropy, outbound queue, reconnect
backoff, crypto/identity/keywrap/onboard/passkey, capture), `src/`
(`riftpipe`: native library crate, default features `["mesh", "tree"]`), `web/` (`riftpipe-web`: app-generic wasm/browser — WebRTC/iroh
links, gossip mesh, `opfs`, `tree_sync`, `secrets` (sealed IndexedDB), the
`file` API, the `events` log, auto-capture; workspace-excluded). Standalone binaries live in their own repos consuming `riftpipe` as an external Rust dependency: [`earv1/riftpipe-cli`](https://github.com/earv1/riftpipe-cli) (`riftpipe`), [`earv1/riftboard`](https://github.com/earv1/riftboard) (`riftboard-sync`, `riftboard-tui`, `kanban-wasm`), and [`earv1/riftpipe-telemetry`](https://github.com/earv1/riftpipe-telemetry) (`riftpipe-telemetry`). See `docs/architecture.md` for the diagram.

src/:
- `net/`   — link (Link trait + mock + counters), transport (iroh), webrtc
  (data-plane + upgrade + browser signaling client), negotiate (capability
  ladder)
- `file_types/` — the per-file-type sync algorithms behind the Strategy seam
  - `strategy` — the `SyncStrategy` adapter trait + `Kind` (the Strategy seam, DESIGN §17)
  - `backing` — where bytes live: FileBacking vs MemoryBacking + MemoryRegistry (§17.5)
  - `text/` — the text CRDT adapter; re-exports `riftpipe_core::file_types::text`'s
    `EgWalkerText` (eg-walker document, diamond-types): diff-to-ops, delta
    encode/merge, version vectors
  - `binary/` — rsync (block diff) and image (PNG tile merge over
    `riftpipe_core::file_types::binary::image`)
  - `record/` — lww_record (per-key LWW) and rows: rows-as-documents read helpers
    behind `riftpipe query` (scan `<table>/<id>/row.toml`, decode with `[[table]]`
    hints, filter/sort/limit)
  - `wal/` — the WAL db adapter (core primitive: `riftpipe_core::file_types::wal`)
- `security/` — auth_store (a restricted board's persisted trust log + epochs),
  secrets (device master key — OS keychain / `secret-tool` / 0600 file — and
  `rpsealed1:` secret-file sealing for `boards`-managed dirs), secure (ticket + auth)
- `sync/`  — sync_full (the shared full-state driver), pipe (the `--pipe`
  protocol: event-driven session, reconciliation, reconnection), mirror
  (file-mirror loop), folder (multiplexed reconnecting folder session), tree
  (the riftpipe_core::sync file-tree driver — wire-compatible with browser peers),
  mesh (the iroh-gossip mesh driver — joins browser share links), wake_client (head check + wake),
  share_registry (`shares.toml` + `share.toml` external share index), share_format (`text`/`md`/`json`
  and progress/table renderers), service (macOS `launchd` / Linux `systemd --user` lifecycle),
  share_session (`ShareHostSession` / `ShareJoinSession`), share_control (`shares`/`invite`/`peers` control APIs)
  - `manifest`/`workspace` — riftpipe.toml glob→Kind rules; a folder of resources
- `server/` — on-demand board server (`storage.rs`, `bundle.rs`, `http.rs`, `wake_loop.rs`)
- `monitor/` — metrics (one-line status to a file for tmux; connection-kind detection), process (the in-memory `process` sidecar: size+hash for all RAM resources, §17.6)
- `app/`   — generic runnables: host (static dir hosting + SSE change events —
  `riftpipe serve`, also consumable as a library) and signal (WebSocket
  signaling relay). No app servers anywhere: the kanban app's backend is its
  TypeScript domain over the wasm file API, in the page.

`npm/` (the `riftpipe` npm package): typed glue over the CLI, plus
`riftpipe/rows` (`src/rows.ts`) — a platform-neutral rows helper (`Table` over
any file API: row.toml codec, query + equality index, ordered deletes) that the
kanban board uses in the browser.

## What's done
- **Share 5/7 UX (`riftpipe share`, `join`, `shares`, `invite add|list|revoke`, `peers`, `--service`):**
  invite-first file & folder sharing with zero `.riftpipe*` files in content dirs,
  external share registry (`shares.toml` + `share.toml`), `ShareMode` (`core/src/sync/share_mode.rs`,
  `ro`/`drop` fail closed until Share 3/7), `Command::Stop` control IPC, OS user service
  integration (`launchd` / `systemd --user`), legacy 1-to-1 commands under `riftpipe pipe`,
  and hermetic E2E CLI suite (`cli/tests/share_ux.rs`).
- **On-demand board server (`PROTOCOL_VERSION` 9, `docs/server.md`):** scale-to-zero
  sync relay (`riftpipe server`) enrolled as a revocable `Role::Member`
  (`TrustEntry::Server`), with `RPB1` at-rest encrypted bundles, 161-byte epoch-keyed
  head objects (`core::sync::head`), wake/head clients (`src/sync/wake_client.rs`,
  `web/src/wake.rs`), SSRF & rollback guards, K8s/KEDA manifests (`deploy/k8s/`), and
  hermetic E2E suite (`cli/tests/server_e2e.rs`).
- **DB rows as documents (roadmap item 7):** `<table>/<id>/row.toml` merges per
  field over the core record channel (`is_record_path`, `SyncMsg::Record` = index
  11, folded into protocol v7; `DurableKind::Record`/`RecordReborn` = 5/6; row
  deletes reuse tree tombstones). Query helpers: `npm/src/rows.ts` and
  `riftpipe query`; kanban tickets are rows (legacy `meta.toml` read + migrated).
  *Resume:* DESIGN.md §17.8 (design + known limits).
- **wal-db over the tree/mesh — browser peers speak WAL (roadmap item 6):** a
  `*.wal` path is an append-only log (protocol v7, `SyncMsg::WalFrames` = index 10):
  frames are the synced state, the file holds them in agreed order as
  `@writer seq deps payload` lines, a raw `>>` line is a local append, views are
  folded locally and never synced; logs are never tombstoned. Native
  (`src/sync/tree.rs`), browser (`walAppend`/`walEntries`), `examples/db.sh`
  (`append`/`view`) — proved by riftboard's `e2e/run-wal.sh` (browser↔CLI, github.com/earv1/riftboard)
  and `tests/mesh.rs::mesh_wal_appends_*`. No app consumes the WAL at the moment,
  only `examples/db.sh` (kanban's 👍 votes were removed).
  *Resume:* design + known limits in `docs/planned/wal-db.md`.
- **Folder sync — CLI-wired (DESIGN §17):** `share <dir>` /
  `join <ticket> <dir>` sync a whole tree; each file gets the algorithm
  `riftpipe.toml` assigns (glob → `Kind`). Multiplexed reconnecting session
  (`sync::folder`, resource-id framing, REQ/REP advertise, poll-based local
  change detection, peer-driven discovery). `--memory` (RAM backing) + `--process
  <path>` (size+hash of all in-memory resources). **Verified end-to-end over
  loopback**: text-crdt + rsync files sync into nested subdirs, live edits
  converge, memory/process file works. Unit-tested in `sync::folder` /
  `sync::workspace`.
- **The adapter seam:** `SyncStrategy` trait + `Kind` factory; **rsync**
  (rolling weak + blake3 strong checksums, postcard wire, LWW `(version,hash)`
  convergence); text-crdt adapter; file/memory backings + `MemoryRegistry`.
  Example `riftpipe.toml` at repo root.
- Event-driven `--pipe` (split link halves + `select!` loop; **idle = silent**).
- Neovim bridge (`nvim/riftpipe.lua`): buffer↔pipe, cursor-preserving, echo-suppressed.
- Delta fix: `ENCODE_PATCH` (deltas carry only the change, not the whole doc).
- Desync handling: **version-vector reconciliation** (on connect / after-settle / 5s heartbeat).
- **Reconnection**: a dropped link no longer kills the session — persistent doc +
  stdin/stdout, re-dial with backoff, on-connect SYNC reconciles. QUIC liveness
  tuned (keep-alive 2s, idle 6s) for fast drop detection. (DESIGN.md §16)
- Module reorg, `.luarc.json` (silences nvim `vim` global errors), rename.
- **July 2026 restructure + review series** (this branch): `app/` split from
  plumbing; transport-blind drivers via `net::{Sink, Source}`; `SyncStrategy`
  rename (no more `Syncer` collision with `riftpipe_core::sync::Syncer`); board
  sync rewritten as the generic `sync::tree` select!-loop driver (dotfile leak
  + lock-across-await fixed, blake3 `seen` map, degrade-to-poll, first tests
  over mock halves); negotiation consolidated (`NegotiatedSession` /
  `negotiate_link`, one policy, the binary's divergent copy deleted); **kanban
  fully extracted from the binary** (generic `connect`/`serve` verbs,
  `app::host`) and then **all kanban servers removed** (Deno + the brief
  `kanban-server` crate) — the wasm payload is the backend;
  `docs/architecture.md` with validated mermaid diagrams; `agent.md` with the
  durable working rules.
- **Protocol + security series** (branch `protocol-versioning`, July 2026):
  protocol version announcements (`PROTOCOL_VERSION`, mismatch surfaced on
  stderr / `riftpipe:protocol-mismatch`); mesh sealing (secret-derived topic +
  AEAD frames); signed writes + trust-log enforcement (`--restricted`,
  `--grant`, `device-id`); `core::keywrap`/`onboard`/`passkey` lib backends;
  the browser on signed boards with a **claim / request-to-join / approve** UI
  (`MeshMsg::Request`). Then **"filify the API"**: the wasm bundle is a
  generic file library (`readFile`/`writeFile`/`listDir`,
  `riftpipe:file-changed`), the kanban domain moved to TypeScript
  (`board.ts`/`fs.ts`) and `kanban-wasm`'s `format`/`handler` Rust was
  deleted; plus a generic synced **event log** (`logEvent`/`readEvents`,
  `events/<device-id>.jsonl`, `riftpipe:event`), now rendered by the kanban
  Activity panel (board-wide) and per-card History (branch `history-view`):
  segment rotation at 16 KiB, a per-tab writer queue, coalesced
  `mesh.merge`/`card.edit` logging, and reserved `ts`/`device`/`kind` fields.
  Details: `docs/planned/roadmap.md` §Security and items 8/17.
- **Epoch-key mesh seal** (branch `epoch-seal`, July 2026): restricted/claimed
  boards now seal content under a rotating epoch key (`core::epoch`,
  `PROTOCOL_VERSION` 4) — read revocation by rotation, not just write-revoke.
  `riftpipe revoke|grant <dir> <device-id>` drives it live on a running CLI
  peer; the kanban owner gets a members list with "Remove". E2E:
  `run-epoch-revoke.sh` (native), `run-browser-auth.sh` /
  `e2e/epoch-revoke.mjs` (browser). Details: `docs/planned/roadmap.md`
  §Security.
- **CLI request/approve parity** (branch `cli-request-approve`): a keyless
  `connect … --restricted [--name]` joiner auto-broadcasts a signed join
  request (re-announced every 15 s); any restricted peer keeps a request list
  and writes `.riftpipe-auth.json`; `riftpipe requests|members <dir> [--json]`
  read it and `riftpipe approve <dir> <safety-code|device-id>` grants + wraps
  through `.riftpipe-control`. Interoperates with the browser both ways. E2E:
  `run-request-approve-native.sh`, `run-request-approve-browser.sh` /
  `e2e/request-approve.mjs`; npm `requests`/`approve`/`members`. Details:
  `docs/planned/roadmap.md` §Security ("CLI request/approve").
- **Passkey ceremony** (branch `passkey-ceremony`): claim/add/link with a
  passkey, verified offline (`core::passkey`, `TrustEntry::Passkey`/
  `PasskeyLink`, `web/src/security/passkey.rs`); e2e `passkey-link.mjs` in
  `run-browser-auth.sh`; `PROTOCOL_VERSION` 5. Details: `SECURITY.md`
  §"Passkey device linking".
- **Live reconnection** (branch `live-reconnect`): a reloaded/restarted host or
  joiner rejoins the same board and both sides exchange their gap edits —
  durable sync records (`.riftpipe-sync/`), one reused page `gossip::Node`,
  backoff rejoin + per-board peer book, Hello on NeighborUp, a persisted CLI
  host identity (`<dir>/.riftpipe-host`, `--new-board`), and a status pill
  (`meshStatus()` / `riftpipe:mesh-status`). Details: `docs/planned/roadmap.md`
  §Networking ("Live reconnection — done"); e2e `run-reconnect.sh`,
  `run-cli-host-restart.sh`. A restricted CLI host/joiner persists its trust
  log + epoch announces (`.riftpipe-sync/<board>/auth.state`, MAC'd, 0600) and
  resumes without `--new-board`; e2e `run-cli-host-restart-restricted.sh`.
- **Mesh anti-entropy** (branch `mesh-anti-entropy`): periodic neighbor
  `Hello`s repair any dropped gossip broadcast (Trickle-style backoff, silent
  when neighbors agree), Hello replies go swarm-wide (plumtree lazy peers miss
  neighbors-only ones), one ordered outbound queue per driver, `meshStats()`.
  No wire change. Details + follow-ups: `docs/planned/roadmap.md` item 21; e2e
  gate riftboard's `e2e/run-repeat.sh run-iroh-mesh-n.sh 10 9` (github.com/earv1/riftboard).
- **Tree/mesh (browser) deletes** (PR #10, `PROTOCOL_VERSION` 6):
  `SyncMsg::Delete`/`Restore` tombstones with stale-safe apply, durable
  `Deleted` records, `deleteFile`/`isDeleted` in the file API, kanban
  card/comment delete + leftovers. Details: `docs/planned/roadmap.md`
  §Smaller ("tree/mesh (browser) deletes"); e2e `run-delete-sync.sh`.
- **General-access dial** (branch `access-dial`, `PROTOCOL_VERSION` 7): a
  claimed board is Restricted (default), Anyone-with-link Viewer or Editor —
  one Admin-signed `TrustEntry::Access`, `core::epoch::board_mode` +
  `AccessMode::admit` in both drivers. Viewer: content unsealed inside the frame
  seal, members' signed writes only, link-holders' `Hello`/`Resync` answered
  untrusted, view-only devices send nothing. Set from the kanban Share dialog,
  `connect --accept --access <mode>`, or `riftpipe access <dir> [mode]`. E2E:
  `run-access-dial-native.sh`, `run-access-dial.sh` / `e2e/access-dial.mjs`.
  Details: `SECURITY.md` §"General access (protocol v7)".
- **nvim bridge Phase 2 + pipe protocol v2** (branch `nvim-phase2`): unique
  CRDT agent name per `--pipe` process (a shared `"pipe"` name silently
  diverged concurrent peers); version-anchored text edits
  (`content_at`/`*_at_version`); opt-in pipe protocol v2
  (`RIFTPIPE_PIPE_PROTO=2`: `hello`, atomic `seq`/`lseq` batches, `ack`-anchored
  frontend edits) fixing the DESIGN §16 snapshot race; the nvim bridge sends
  granular `on_bytes` ops and applies batches cursor-preserving, with the
  Phase 1 snapshot fallback; headless unit + two-instance e2e
  (`nvim/test/`, `tests/nvim_bridge.rs`); npm `PipeSession { proto: 2 }` /
  `onMessage`. Details: DESIGN §15, roadmap item 22.

- **Images + kanban sketch** (branch `image-canvas`, `PROTOCOL_VERSION` 7):
  `core::file_types::binary::image::TileImage` (PNG → 64×64 per-tile LWW, canonical re-encode);
  folder `algo = "image"`; boards carry `.png` as tile images on the strategy
  channel (`DurableKind::Image`); binary-safe browser file API
  (`readFileBytes`/`writeFileBytes`); kanban attachments + a collaborative
  per-card sketch (per-writer stroke logs `canvas/<writer>.md`). Details:
  DESIGN §17.4, roadmap item 23; e2e `run-sketch.sh`, `run-image-merge.sh`.
- **One tree per named board, board lists & key stores** (branch `named-boards`):
  each board is its own riftpipe tree (with `riftpipe-board.toml` holding the
  synced name). Native `riftpipe boards host|join|list|link|remove|run|status`
  manages `~/.config/riftpipe/boards.toml` (0600) and syncs every listed board
  in one `boards run` process (one OS thread and tokio runtime per board).
  Secrets at rest are sealed with a device master key: native `src/security/secrets.rs`
  (macOS Keychain / `secret-tool` / `<config>/keys/master`, `rpsealed1:`
  XChaCha20-Poly1305) and browser `web/src/security/secrets.rs` (`riftpipe-secrets`
  IndexedDB encrypted under a non-extractable WebCrypto AES-GCM key, holding
  device/iroh/board secrets and the browser's board list). Kanban uses a
  board switcher (`?b=<slug>`), New board / Add board, one live board per tab,
  and an All view (`?view=all`, other boards' OPFS copies read-only).
- **Kanban card view** (branch `pi/card-view`): the card opens as a wide
  centred modal with sanitised markdown rendering (markdown-it + DOMPurify,
  code highlighted by a lazy-loaded highlight.js) for the description and
  comments, inline images from the card's own `attachments/` (blob URLs), and
  `riftboard attach`. Details: riftboard's `docs/planned.md` Status (github.com/earv1/riftboard).

- **Sync state for the CLI** (branch `pi/sync-state`, tk_7e33c614): every mesh session keeps
  `<dir>/.riftpipe-sync.json` (`sync::status`: neighbors, since when, when it last had one, and why local edits
  are held, from `TreePeer::write_block`), written only on change and "stopped" at session end. riftboard prints
  one line on stderr after each write (`sync: connected …` / `saved here; not synced yet: <why>`), and
  `riftboard boards [--json]` and `riftpipe boards status` show each board's link. Plan: `maintainer/plans/plan-sync-state.md`.
- **Creator-bound claims** (`v0.1.17`, `PROTOCOL_VERSION` 8, `docs/creator-bound-claims.md`):
  new boards use `BoardSecret::CreatorBound { nonce, creator }`, `t2.` tickets, `v2` KDFs, and
  `.riftpipe-host.v2`, restricting genesis claims (`TrustEntry::BoundGenesis`) to the creator
  or a `ClaimDelegation` (`d1.` / `MeshMsg::ClaimDelegation`, `delegate-claim`, `claim --force`,
  `acceptClaimDelegation`, `authState().canClaim`). Legacy v1 bare-hex boards remain compatible
  with v7 peers.

## Planned (design docs)
- **P2P kanban — files as the database** — *built*; the app's own roadmap is
  [riftboard's `docs/planned.md`](https://github.com/earv1/riftboard/blob/HEAD/docs/planned.md). Each
  board is its own directory tree — `riftpipe-board.toml` + `board.md` +
  `tickets/<id>/{card.md, row.toml, comments/*.md, attachments/*}` +
  `events/<device>.jsonl` — synced by the tree/mesh protocol
  (`core::sync`: `.md` as text CRDT, `row.toml` per-field, `.wal` append-only,
  everything else whole-file LWW) in the browser and via `riftpipe boards run` /
  `riftpipe connect`; `share`/`join` folder mode syncs the same tree by
  `riftpipe.toml` (there `meta.toml` is `lww-record`). There is no server: the
  page's TypeScript (`board.ts`) reads/writes the files via the wasm file API;
  vim and any markdown editor are interchangeable views. SQLite/cr-sqlite was
  considered and set aside (`docs/planned/db-sync.md`).

## TODO / next steps (rough priority)
Folder sync (DESIGN.md §17) is CLI-wired with text-crdt + rsync. Next:
1. ~~Finish `wal-db`~~ — *done:* core primitive + the real `Kind::WalDb`
   folder-mode adapter (postcard-framed frames, push + reconcile, linearized
   materialization). Remaining design nuance lives in the roadmap.
   Browser peers speak it too (tree dialect `.wal`, v7). Next: WAL compaction
   (logs + per-session writer lists grow) and the DB binding (item 7) on top.
2. ~~**Implement `image`**~~ — *done* (PNG tile merge, folder + boards,
   protocol v7; roadmap item 23).
3. ~~**Per-resource backing in the manifest**~~ — *done* (roadmap item 18).
4. ~~**Phase 2 nvim bridge**~~ — *done* (branch nvim-phase2).
5. Robustness: rsync v1 caveat (Copy references advertiser's blocks — stale-basis
   reconstruction is rejected by hash + retried; consider basis-pinning).
   Folder deletes now sync (tombstones, edit-wins, `.riftpipe-folder-index`) —
   see `docs/planned/roadmap.md` §Smaller ("Folder deletes sync");
   browser/kanban (`sync::tree`/`sync::mesh`) deletes now sync too (protocol
   v6; roadmap "tree/mesh (browser) deletes").
6. **Architecture/hygiene backlog** — see `docs/planned/roadmap.md` §"Architecture
   / hygiene": all items done (kanban out of the riftpipe crates — and, since
   "filify", no kanban Rust at all; one wire protocol; `connect` over iroh +
   negotiation; `web/Cargo.lock` tracked; signaling demoted; real-relay test
   de-flaked).
7. ~~**Auth follow-through**~~ (roadmap §Security) — *done:* the mesh seal now
   runs on epoch keys, read revocation by rotation, and
   `riftpipe revoke|grant <dir> <id>` on the native CLI (see `What's done`).
   The WebAuthn browser ceremony shipped too (passkey device-linking).
   Remaining: passkey revocation; the QR / short-code link variant; the CLI
   has no passkey ceremony (it only verifies). The Anyone-with-link Viewer
   mode shipped with the general-access dial (protocol v7); `--access` isn't
   in the npm wrapper yet.
8. ~~**History view**~~ — *done:* `readEvents()` is rendered by the kanban
   board-wide Activity panel and per-card History (branch `history-view`),
   verified end-to-end over the real sealed mesh by
   riftboard's `e2e/run-history.sh` (github.com/earv1/riftboard).
9. **Mesh anti-entropy follow-ups** — roadmap item 21 *Follow-ups* (compact
   digest, trust-log/epoch anti-entropy, dropping the NeighborUp `full_state`
   flood, removing the event log's segment re-push).
10. **Folder text-crdt agent-name collision** — `Kind::build(name)` uses the
    resource path (the same on both peers) as the CRDT agent, and the
    file-mirror `TextPeer::new(file)` uses the path too, so concurrent edits
    from two peers may silently diverge. Fix like `pipe_agent_name()` (a
    per-replica unique name).
11. **Discovery default** — flip `--discovery` (and the browser's
    `setDiscovery`) default from `n0` to `dht` (or `both` first) after a
    real-network soak of the board record; then the `share`/`join` and legacy
    browser bind sites, unpublish on clean shutdown (roadmap item 3 *Remaining*).
12. **Fast loop + periodic tier** (docs/ci.md): ship with `deploy/fastloop.sh`; check
    `deploy/ci/periodic-status.sh` before starting, and file a card for a periodic failure that has none.
13. **Provenance phase 2** — per-op device signatures for LWW/records/WAL/images/Delete
    (wire v8), see maintainer/plans/plan-provenance.md § Out of scope.
Older/parallel: file-mirror reconnection;
verify connect-anywhere on real networks (§14.1); verify reconnection on real
networks (see roadmap, "Live reconnection — done"); domain + landing page —
**not planned for now** (the project is local-only).

## Key gotchas / decisions to remember
- **Deltas must use ENCODE_PATCH**, not ENCODE_FULL (ENCODE_FULL embeds the whole
  doc → every "delta" shipped the full file).
- **`session` returns LinkClosed on any link error** (never a hard error) so the
  reconnect loop can re-dial; `StdinClosed` means the frontend quit → exit.
- **Bridge snapshot race** (DESIGN.md §16): fixed in pipe protocol v2; v1
  snapshot mode (`RIFTPIPE_MODE=snapshot`, v1 clients) is still racy.
- **CRDT agent names must be unique per replica** — diamond-types keys ops by
  (agent, seq); a shared name silently diverges.
- **Lockstep is gone from text sync.**
- iroh `presets::N0` relays are dev-only / metadata-exposing — fine for bootstrap,
  go-direct removes them from the data path; self-host a relay for production.
