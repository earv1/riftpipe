# Kanban — planning, roadmap & TODO

The authoritative planning doc for the **riftpipe kanban** project (this is a
*separate* project from the riftpipe core — SolidJS UI over a file-backed
board, deployed as an **in-browser wasm app**; made collaborative by riftpipe).
It composes with riftpipe purely through the filesystem (OPFS in the browser).
There is **no server** — the wasm payload handles the API in-page — and the
riftpipe binary has **no kanban code** (see `agent.md`): native machines use
the generic verbs (`riftpipe connect` / `share` / `join` / `serve`). The
earlier Deno reference server and the short-lived Rust `kanban-server` have
both been removed.

Companion design docs (co-located here):

- [`data-model.md`](data-model.md) — the directory layout, per-file sync
  algorithm, ordering, conflict semantics.
- [`app-and-frontends.md`](app-and-frontends.md) — the serve/connect wrapper,
  HTTP surface, web UI, and **editor integrations**.
- [`cm6-editor.md`](cm6-editor.md) — **RETIRED** (an in-app CodeMirror editor;
  out of scope per the principle below, kept only as historical analysis).
- background: [`../../../docs/planned/db-sync.md`](../../../docs/planned/db-sync.md)
  (why files, not SQLite/cr-sqlite) and the core
  [`DESIGN.md`](../../../DESIGN.md) (the `Syncer` seam, folder sync §17,
  snapshot-race §16).

---

## Status — what's built

A working vertical slice over a board *directory* (no SQLite, no new sync engine):

- **Board** with columns, add-card, drag-to-column, toggle done.
- **Board reload:** every change to the tree (this tab's, a sibling tab's, a peer's) reloads the board.
  A change to a card's files (`tickets/<id>/…`, `archive/<id>/…`) rereads only that card and patches
  the board the last reload read (`src/boardReload.ts`, tk_76692241); a full reload runs when the board
  opens, the view changes, a user action asks for one, a change touches anything else (board.md, the
  board's name), the All view shows, more than max(16, half the board's) cards changed at once, or the
  last reload failed. One reload runs at a time and a finished one always paints; changes that land
  meanwhile queue one more, which rereads them all. A full reload reads 16 cards at once. Before, a
  newer change discarded the running reload, so under CPU load, with changes arriving faster than a
  reload took, a card a tab had just added didn't show for 60+ s (tk_4d7772ed). `e2e/run-tab-add.sh`
  times two same-profile tabs adding cards while a peer types. A page that sets
  `globalThis.__riftpipePerf = true` before the app loads records User Timing measures for the add
  path, the reload (`refresh:full`, `refresh:patch`, `refresh:stale`, `refresh:painted`) and the file
  API; `e2e/addTiming.mjs` reads them.
- **Archive:** "Archive done cards" in the Done column moves every Done card to `archive/<id>/`; "Archive (N)" opens the archive page (newest first, search, Reopen); an archived card opens read-only in the card pop-up, also from its link; `riftboard archive`. See [`data-model.md`](data-model.md#archive).
- **Card view:** the card opens as a wide centred modal (`<dialog>`; Esc,
  backdrop click or Back closes it, focus returns to the card). Description
  and comments render as sanitised markdown (GFM, code blocks highlighted by a
  lazy-loaded highlight.js); `![alt](attachments/<name>)` shows the card's own
  attachment images (blob URLs, revoked on close), and `riftboard attach`
  copies a file in and links it. Edit shows the same plain, live-saving
  textarea (debounce-free, clobber-safe) and Done returns to the rendered
  view. Comments stay one file each under `comments/` (conflict-free), shown
  with relative times (local date-time on hover).
- **Themes**: a topbar switcher (System, Classic + 6 palettes from unseen),
  saved per device, all passing WCAG 2.2 AA contrast (`themes.test.ts`). A
  device with no saved choice opens in Night & Brass.
- **Per-device append-only event log** (`events/<device-id>.jsonl`, one file
  per device → merges with zero conflicts) — a generic riftpipe-web primitive
  (`logEvent`/`readEvents`); `board.ts` logs card/comment events through
  `src/events.ts`, the library adds `mesh.merge` + `auth.*`. Now rendered:
  Activity panel + card History (see below).
- **Realtime:** in-page — mutations go straight to the Solid store; remote
  merges fire `riftpipe:file-changed`, which `fs.ts`'s `watch` funnels (with
  local writes and sibling tabs) into a reconcile (only the changed card
  re-renders).
- **Claim / request-to-join auth bar, with epoch-sealed read revocation:** the
  first opener claims the board (becomes the owner; content is now sealed
  under a rotating epoch key); others see "no access" until approved and can
  "Ask to join" under a name (prefilled "<browser> on <OS>", like the CLI's
  `--name`), then see their request's safety code while they wait, to compare
  with the owner's inbox or `riftpipe requests` (`e2e/request-approve.mjs`);
  the owner approves from an inbox and can **Remove** a member
  from the auth bar's members list, which rotates the read key — the removed
  device decrypts nothing new (`e2e/lock-grant.mjs`, `e2e/epoch-revoke.mjs`).
  Passkey buttons (shown only on a secure domain origin, not an IP):
  **🔑 Claim with passkey** next to "Claim board", **🔑 Add passkey** for an
  owner without one, and **🔑 Link with my passkey** on a claimed board whose
  passkey is usable here — the owner's other devices join as admins with no
  approve click (`e2e/passkey-link.mjs`).
- **Share dialog + general access:** the topbar's **Share** button opens the
  link (with Copy link) and a **General access** dropdown — Restricted /
  Anyone with the link — Viewer / Anyone with the link — Editor — that an owner
  (Admin) changes live (`setBoardAccess`; protocol v7). On a Viewer board a
  non-member gets a read-only board and card view ("👁 View only", no add-card,
  drag, checkbox, delete or comment controls) with **Ask to edit**; once
  approved it edits. Switching to Restricted rotates the read key
  (`e2e/access-dial.mjs`).
- **Recovered files:** files a pre-board-scoping version left in the never-synced
  `.legacy-root/` quarantine are listed under the topbar's "Recovered files (N)";
  "Restore here" / "Restore all" move them into the current board (out of the
  quarantine) and sync them (never over an existing file; a board switch mid-run
  stops the restore) — generic `listQuarantine`/`restoreQuarantine` in the file
  API (`e2e/run-quarantine.sh`).
- **Demos:** two/three-browser e2e flows over iroh + the gossip mesh
  (`e2e/run-iroh*.sh`).
- **One tree per named board & device board lists:** each board is its own
  riftpipe tree (`riftpipe-board.toml` holds the synced name, `board.md`'s
  title follows it; `tickets/`, `events/` live at the tree root).
  The browser stores its board list and secrets in sealed IndexedDB
  (`riftpipe-secrets`, encrypted under a non-extractable WebCrypto key), with a
  board switcher (`?b=<slug>`), **New board** / **Add board**, one live board
  per tab, and the **All** view (`?view=all`, reading other boards' OPFS copies
  read-only). Native devices keep `~/.config/riftpipe/boards.toml` via
  `riftpipe boards host|join|list|link|remove|run|status` (one OS thread per
  board in `boards run`, secrets sealed under a device master key). See the
  [README](../README.md#boards-one-tree-per-board).
- **Join-only sites:** a `config.json` beside `index.html` with
  `{"newBoards": false}` hides New board and the first-board form; links and
  the device's boards still open. hal's image ships it (UX, not a security
  boundary; `e2e/run-join-only.sh`). See the
  [README](../README.md#join-only-sites).
- **Per-board history:** `events/<device-id>.jsonl` at the board root.
  Generic log-dir support lives in riftpipe-web (`web/src/events.rs`), not in
  kanban code.
- **Card links:** the open card is in the URL (`?b=<slug>&card=<id>`, in the
  All view `card=<slug>/<id>`), so the address bar links straight to it; a
  reload or a fresh tab opens it once the board lists it, Back closes it. The
  address bar never holds the board's link (stored on the list, then dropped);
  **Copy link** in the card pop-up and `riftboard link` give the secret-free
  card link, which also names the board by its fingerprint (`fp=`, the first 8
  hex of its topic): it opens the right board whatever slug each device gave
  it, and says so on a device without the board, also when that device has
  another board under the link's slug. If several local boards match, it
  names them without opening any (`e2e/run-card-links.sh`,
  `e2e/run-link-fingerprint.sh`). Card ids, `PR #n` and `Code:` commit hashes in card
  markdown link (`repo:` in `board.md`; `e2e/run-artifact-links.sh`). See the
  [README](../README.md#boards-one-tree-per-board).
- **Tags + grooming:** a tag is a row field, `tag-<name> = true` (per-field
  merge, so concurrent tag edits never clobber unless they touch the same
  tag); `ungroomed` is a reserved tag new CLI cards get, removed via "Mark
  groomed" or `riftboard edit --groomed`.
- **Board search:** a search box above the columns, next to the tag filter,
  narrows every column (both views) to the cards whose title, description or
  `#tags` hold every typed term, any case, together with the tag filter. It
  filters the cards the board already holds (no writes, nothing synced); a
  status line counts the matches or says none match, with Clear search. `/`
  focuses it, Esc clears it (`src/boardSearch.ts`, `e2e/board-search.mjs`).
- **Tab title and changed dots:** the tab title shows how many cards wait in
  a Review column, e.g. "(3) riftpipe". A card another device changed since
  this device last opened it (its newest card event from another device) gets
  a small dot until it is opened. What this device has seen is kept per board
  in localStorage (`riftboard:seen:<topic>`): never synced, and a first visit
  starts clean (`src/seen.ts`, `e2e/card-seen.mjs`).
- **Who is on a Doing card:** a card in a Doing column shows who picked it
  up (the author of its newest comment starting `started:`) and how long
  since they last wrote to it: the newest of their comments on the card and
  the card's history events carrying their name (the CLI's `author`). Read
  from what agents already write; no new fields (`src/worker.ts`,
  `e2e/card-worker.mjs`).
- **Keyboard shortcuts:** `n` starts a card in Todo, `/` searches, the arrow
  keys move between cards, `[` / `]` move the focused card a column left or
  right, Enter opens it, `?` (or the top bar's ? button) lists them, Esc closes.
  One keydown handler; none fire while typing in a field or with a card or
  dialog open (`src/shortcuts.ts`, `e2e/shortcuts.mjs`). None fire with
  Ctrl, Meta or Alt held, so on layouts that need AltGr or Option for `[`,
  `]` or `?` (German, Nordic, many on macOS) those three don't work; the
  help says so.
- **View filters in the URL:** the filter bar combines the search, several
  tags (a card needs every wanted tag and none of the excluded ones; the Tag
  select adds one, its chip drops it), hidden columns (the Columns
  checklist) and, in the All view, hidden boards. They live in the address
  bar next to `b` and `card` (`q`, `tag`, `notag`, `hide`, `hideboard`), so a
  bookmark or a link opens the same view, and reload and Back keep it. A
  filter change rewrites the current history entry; switching boards starts
  unfiltered; Clear filters drops them all (`src/viewFilter.ts`,
  `e2e/view-filters.mjs`).
- **Columns in the browser:** in the board view a column's ⋯ menu renames
  it (its cards follow), moves it left or right, and removes it when no
  card is in it; dragging a column's title onto another column moves it
  there; + Add column adds one before the Done column. An edit that would
  change which column is Done is refused (edit `board.md` for that). Each
  rewrites only `board.md`'s `- ` lines (the title, `repo:` and the rest
  are kept), so every device and the CLI read the change, and logs
  `column.add`, `column.rename`, `column.move` or `column.remove`
  (`src/columnEdit.ts`, `e2e/column-edit.mjs`).
- **Assignee:** one `assignee` row field per card (its own LWW register): a
  board name (that project's agent picks it up), `everyone`, or any name. The
  card pop-up's Assignee picker offers `everyone` + this device's boards and
  takes free text; the card shows an `@name` chip; `riftboard create/edit
  --assign <name>` / `--unassign`, `list --assignee <name>`, `assignee` in
  `--json`; logs `card.assign`. See [`data-model.md`](data-model.md#assignee).
- **`riftboard` CLI:** a Deno CLI for coding agents (`boards`, `list`, `show`,
  `create`, `edit`, `move`, `done`/`reopen`, `tag`/`untag`, `comment`,
  `rename`, `archive`) over the same board code the browser uses, finding boards under
  `~/boards/` or on `~/.config/riftpipe/boards.toml`. See
  [`riftboard-cli.md`](riftboard-cli.md).

The board is just files: `board.md` + `tickets/<id>/{card.md, row.toml,
comments/*.md, attachments/*}` + `events/<device-id>.jsonl`. Prose (`card.md`,
comments) syncs via **text-crdt**; each ticket's structural scalars are a **row**
(`row.toml`, merged per field — riftpipe rows, DESIGN.md §17.8; a legacy
`meta.toml` is still read and migrated on the first patch); binaries
(`attachments/`) via **rsync** (LWW). `riftpipe query board tickets` lists the
rows as JSON lines. See [`data-model.md`](data-model.md).

---

## Principle: no homegrown editor

> **We will NEVER build our own text editor.** Text/description editing always
> ties into **existing** editors — Neovim via riftpipe's `--pipe` bridge, VS Code,
> "open in `$EDITOR`", etc. The file-backed data model is what makes this work:
> **any editor that opens the file is a frontend.** So "better editing" always
> means better *editor integration* (bridges/plugins), **never** a homegrown
> editor or an in-app CRDT textarea.

Concretely:

- The web UI's title/description box is a plain `<textarea>` that writes the whole
  `card.md` (with clobber-safety). It is deliberately *not* a collaborative
  editor — we do not grow a CRDT editor in the browser.
- Char-level collaborative prose editing comes from **bridging a real editor** to
  riftpipe's `--pipe` protocol (the [`nvim/riftpipe.lua`](../../../nvim/riftpipe.lua)
  bridge already does exactly this for an arbitrary file). The editor *is* the
  collaborative surface; the app just hands it the file.
- This is why [`cm6-editor.md`](cm6-editor.md) (an in-app CodeMirror 6 CRDT pane)
  is **retired**: it is the homegrown-editor approach this principle rejects.

---

## TODO / next

Roughly priority order. Most of this is *wiring and UI*, not new sync code.

- **Drag-to-reorder within a column** — set the moved card's `position`
  (fractional index in `row.toml`); reorder touches only that one card. The
  cross-column drag already exists; this is the within-column case.
- ~~**Markdown rendering** for descriptions and comments~~ *(done — a pure,
  extensible markdown-it + DOMPurify pipeline (`src/markdown.ts`), fenced code
  highlighted by a lazy-loaded highlight.js, images from the card's own
  attachments; editing still happens over the raw file — see the principle,
  this is *render*, not a homegrown editor)*.
- **Markdown plugins, later**: mermaid fenced diagrams as a lazy plugin — its
  `renderFence` shows the raw source until a dynamic `import("mermaid")`
  renders an SVG shown as `<img src="blob:...">` (never put in `innerHTML`, so
  it can't run script or fetch), revoked on cleanup; KaTeX math (fence `math`)
  would follow the same shape. Also deferred, per the open owner questions
  (3-4 in the card-view plan): card-to-card links in markdown, and comment
  editing (today comments render but can only be added and deleted).
- **Editor integrations** (the sanctioned path for "better editing"):
  - **Neovim bridge** — open a card's `card.md` through riftpipe's `--pipe` for
    live, char-level editing, reusing [`nvim/riftpipe.lua`](../../../nvim/riftpipe.lua)
    (`RIFTPIPE_ARGS="share .../tickets/<id>/card.md --pipe"`). The web UI can
    offer a one-click "open this card in Neovim" handoff.
  - **VS Code** — open the card file / workspace; folder sync keeps it converged.
  - **"open in `$EDITOR`"** — the zero-effort fallback that already Just Works
    because the board is files.
- **True multi-tab networking (single-owner endpoint)** — tabs in one browser
  profile share OPFS *and* the persisted iroh identity. Stale-UI across tabs
  is fixed (BroadcastChannel pings on every mutation + remote merge), but two
  tabs still both bind the same key for networking. Proper shape: Web Locks
  leader election — one tab owns the endpoint/mesh session, siblings proxy
  their pushes through it over the BroadcastChannel.
- **WebSocket-based presence** — "who's viewing/editing this card" (a separate
  channel; cursors/avatars are decorations, never part of the text/file model).
- ~~**History view** over `readEvents()`~~ *(done — board-wide Activity panel
  + per-card History; see Status)*.
- **Auto-claim from the dial** — picking Restricted or Viewer in the Share
  dialog on an unclaimed board should claim it first (today the dropdown is
  disabled there, with a Claim button beside it).
- ~~**Attachments UI**~~ *(done — upload/preview/download/delete in the card
  view, `attachments/`; a `.png` merges per 64×64 tile, other binaries LWW)*.
- ~~**Sketch canvas**~~ *(done — a collaborative per-card sketch,
  `canvas/<writer>.md` per-writer stroke logs: pen, colour, width, whole-stroke
  eraser, session undo, live in-progress strokes, PNG export / save to the card)*.
  Not planned for now: redo, pixel eraser, shapes/text, pan/zoom, more than one
  canvas per card, compaction of old per-writer files.
- ~~**Per-field `meta.toml` merge**~~ *(done — tickets are rows: `row.toml` merges
  per field in the riftpipe core, so concurrent edits to *different* fields of the
  *same* card both survive; see
  [`data-model.md`](data-model.md#done-per-field-merge-riftpipe-rows))*.
- **Servers removed — finish the follow-through.** `server/main.ts` (Deno),
  `server-rs/` (Rust), and `run-demo.sh` are gone; the page is the backend.
  ~~(a) restore the change-event log~~ *(done — now a generic riftpipe-web
  event log, see Status)*; (b) Vite-via-Deno remains as *build tooling only* —
  swap to plain npm/vite (or keep, it's contained) when convenient.
- ~~**Own the kanban code riftpipe still carries**~~ *(done, then taken
  further)* — the format parser + handler briefly lived in this project's own
  wasm crate; the "filify" change ported them to TypeScript (`src/board.ts`
  over the generic file API in `src/fs.ts`) and deleted the Rust. `kanban-wasm`
  is now a thin passthrough linking `riftpipe-web`; `riftpipe-core`/`web` are
  app-blind.
- **Several live boards in one browser tab:** today one tab holds one live
  gossip session (switching boards reconnects) and the All view reads other
  boards' OPFS copies read-only. Planned shape: turn `riftpipe-web`'s global
  `ACTIVE` session (`gossip::set_active` / `clear_active`) and
  `opfs::active_board()` into a `topic → session` map; pass a board/topic to
  every file export (`readFileIn` already takes one); join several gossip
  topics on one iroh endpoint; carry the topic in `riftpipe:file-changed`
  details; and have `fsOf` give every board a writable fs so the All view
  loses its read-only cards (plus browser-side board removal and OPFS cleanup).
- **Move cards between boards / local slug rename:** moving a card across
  boards or renaming a board's local slug after it is added (remove + add
  again does it today).

### Out of scope (per the principle)

- **Building our own live/collaborative editor** — an in-app CRDT textarea, a
  browser-side CodeMirror/ProseMirror CRDT pane, a "Word-like" WYSIWYG editor,
  etc. All retired in favor of **editor integrations**. The previous design for
  this is preserved (marked RETIRED) in [`cm6-editor.md`](cm6-editor.md).

---

## Later / optional (depends on core)

These need work in the riftpipe *core*, not just the app:

- **Folder move/delete sync** — deletes are *done*: "delete a card" really
  deletes `tickets/<id>/` and syncs (tree/mesh deletes, see
  [`data-model.md`](data-model.md) §Deletes). Moves are still open: track
  resources by stable id, not path ([`DESIGN.md`](../../../DESIGN.md) §17 TODO);
  a move/rename is a delete + create today. Tombstone GC follows.
- **`--memory` boards** — keep the tree in RAM (memory backings) and surface
  resources in the `process` file (size + hash) for ephemeral boards.

---

## Notes / invariants

- **Edits are small, targeted file writes** (one card's file, not a whole-board
  rewrite), so the snapshot-race window ([`DESIGN.md`](../../../DESIGN.md) §16)
  stays tiny and the per-file CRDT/LWW means overlap never loses data.
- **No native build, no external DB** — pure reuse of riftpipe's shipped folder
  sync (text-crdt + rsync via the manifest globs).
- **Stable ticket ids** (`tickets/<id>/`, e.g. `tk_8f3a`) so a move/edit always
  refers to the same ticket and never collides on merge. Column membership lives
  on the card (`row.toml`), not in `board.md`.
