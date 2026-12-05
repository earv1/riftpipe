# Planned: the kanban app & frontends

**Status:** the serve layer is **gone — the page is the backend.** There is no
JSON/HTTP API any more: the board domain is plain TypeScript in `src/board.ts`
(`getBoard`, `getCardDetail`, `addCard`, `patchCard`, `addComment`) reading and
writing the board files through riftpipe-web's generic wasm file API
(`src/fs.ts` over `readFile`/`writeFile`/`listDir`, OPFS-backed); the UI ships
as a static bundle. (A Rust in-page handler, `kanbanHandle`, briefly served the
`/api/…` routes below before the "filify" change ported it to TypeScript; the
route list is kept as the original plan.) Two server implementations existed
along the way (the Deno reference `server/main.ts`, then a Rust
`kanban-server` crate) — both removed once the browser path made them
redundant. Per the generic-core principle (`agent.md`), the riftpipe **binary
has no kanban verbs**; the app composes with generic ones.

## Commands

```
deno task build                          # static bundle (incl. wasm) -> dist/
riftpipe serve ./dist [--port 8080]      # host the bundle (or Pages / any static host)
riftpipe boards host|join|list|link|remove|run|status   # manage + sync local boards
riftpipe connect <conn-id> <board-dir>   # sync one browser board to real files
riftpipe share <board-dir>               # …or folder-mode between machines
riftpipe join <ticket> <board-dir>
```

One process does three things:
1. **Sync** — folder mode (the §17 path) over `<board-dir>`, with the kanban
   manifest (`card.md`/`comments/*.md` → text-crdt, `meta.toml`/`attachments`
   → rsync). Reconnects on drop. Writes/loads the ticket like `share`/`join`.
2. **Serve** — a tiny HTTP server on `127.0.0.1:<port>` (loopback only).
3. **Bundle** — a single-file web UI embedded in the binary (`include_str!`), so
   there's nothing to install.

The browser talks **only to localhost**; the **files are the source of truth**;
riftpipe carries file changes to the peer:
`browser ⇄ localhost ⇄ <board-dir> ⇄ riftpipe ⇄ peer …` — no shared server,
e2e-encrypted.

## HTTP surface

The server reads/writes the board directory (it does not re-implement sync — it
just edits files, and the folder loop picks them up):

- `GET  /`                        → the embedded kanban page
- `GET  /api/board`               → board state JSON: columns (from `board.md`) +
  cards (folded from each ticket's `meta.toml` + `card.md` title), ordered
- `GET  /api/ticket?id=`          → one ticket (description, meta, comments)
- `POST /api/ticket`              → create a ticket folder (`card.md` + `meta.toml`)
- `PATCH /api/ticket?id=`         → edit fields → write `card.md` / `meta.toml`
  (a **move** is just `column`/`position` in `meta.toml`)
- `POST /api/comment?id=`         → write a new `comments/<ts>__<author>.md`
- `POST /api/attachment?id=`      → write into `attachments/`
- `GET  /api/poll?since=`         → long-poll; returns changed ticket ids when
  files change on disk (so a peer's merged edit re-renders)

Edits are **small, targeted file writes**, which keeps the §16 snapshot-race
window tiny (one card's file, not a whole board), and the CRDT/LWW per file means
nothing is lost on overlap.

Server impl: a small dep (e.g. `tiny_http`, synchronous) rather than hand-rolling
HTTP — only a handful of routes.

## The bundled web UI

A single self-contained HTML/JS file (no framework — truly bundled and hackable):
- fetch `/api/board`, render columns and cards;
- drag/click to move/edit/check → `PATCH /api/ticket`;
- ticket detail panel: description + comments + attachments;
- `/api/poll` to live-update from the peer.

**Your "plugins" live here** — vanilla-JS modules you drop in (filters, swimlanes,
a detail panel). The HTTP API is the stable contract; no host app to fight.

The detail panel's title/description box is a **plain `<textarea>` that writes the
whole `card.md`** (with clobber-safety) — deliberately *not* a homegrown
collaborative editor. See the principle below: better prose editing comes from
bridging a *real* editor, never from growing a CRDT textarea in the browser.

In the shipped SolidJS app the detail panel is now a wide centred modal
(`<dialog>`); description and comments render as sanitised markdown by
default, and Edit shows the same plain textarea — the principle above is
unchanged.

## Editor integrations (not a homegrown editor)

> **Principle: we will NEVER build our own text editor.** Description/comment
> editing always ties into an *existing* editor — Neovim via riftpipe's `--pipe`
> bridge, VS Code, or "open in `$EDITOR`". The file-backed data model is what
> makes this work: any editor that opens the file is a frontend. "Better editing"
> therefore always means *better editor integration* (bridges/plugins), never a
> homegrown editor or an in-app CRDT textarea.
> See [`planned.md`](planned.md) for the full statement and the OUT-OF-SCOPE note.

Because the board is just files, integrations come in layers — all reuse, no new
protocol:

- **Zero-effort (any editor):** open `<board-dir>/tickets/<id>/card.md` in vim,
  VS Code, or whatever `$EDITOR` is — riftpipe's existing folder sync already
  keeps it converged. Editing a description or adding a comment file Just Works.
- **Live Neovim bridge:** point `nvim/riftpipe.lua` at a card's `card.md` with
  `--pipe` (`RIFTPIPE_ARGS="share .../card.md --pipe"`). The buffer syncs
  char-by-char through the existing text-crdt session — the editor *is* the
  collaborative surface, so the app never reimplements one. The web UI can offer
  "open this card in Neovim" as a one-click handoff.
- **Board view (plugin):** render `board.md` + folded ticket summaries; commands
  `:KanbanMove`, `:KanbanAdd`, `:KanbanComment` that write the right files
  (`meta.toml` / a new `comments/*.md`). A thin Lua layer over the file
  convention — no new protocol.

Because every frontend reads/writes the *same* files, the web UI, Neovim, VS Code,
and a plain `$EDITOR` are interchangeable — open whichever; they converge.

## Multi-board: browser switcher & native `riftpipe boards`

- **Browser (one live board per tab):** each board is its own riftpipe tree. The
  device's board list lives in sealed IndexedDB (`riftpipe-secrets`, encrypted
  with a non-extractable WebCrypto key) and maps local slugs to board links.
  The topbar **switcher** (`?b=<slug>`) reconnects the tab's single live
  session to the selected board; **New board** creates a fresh board (keeping
  the browser's iroh identity) and **Add board** joins one from a share link.
  The **All** view (`?view=all`) unions columns across listed boards, reading
  the other boards' local OPFS copies **read-only** (no drag or
  checkbox; clicking a card switches to that board and opens it; Activity shows
  the live board's history).
- **Native (`riftpipe boards`):** `riftpipe boards host|join|list|link|remove|run|status`
  manages `~/.config/riftpipe/boards.toml` (0600, each entry pointing to its
  board folder, defaulting to `~/boards/<slug>/`). `riftpipe boards run`
  syncs every listed board in one process (one OS thread and tokio runtime per
  board), sealing board secrets under a device master key in the OS keychain (or
  `<config>/keys/master`).

## riftboard (agent CLI)

Coding agents don't drive the browser; they read and write local board
directories directly through [`riftboard`](riftboard-cli.md), a Deno CLI that
reuses the same board code (`boardCore.ts`, `tags.ts`, `boardName.ts`,
`eventLog.ts`) the browser uses, so a CLI edit and a browser edit are the same
operation — a `card.md` write, a `row.toml` patch, a logged event. It only edits
local files; `riftpipe boards run` (or `riftpipe connect`) is what pushes those
edits to everyone else. The generic `riftpipe` binary stays kanban-free either
way: `riftpipe boards` and the per-log-dir event log (`web/src/events.rs`) are
app-agnostic (`agent.md`).

## Notes

- **`--memory`** keeps the tree in RAM (memory backings) and surfaces resources
  in the `process` file (size+hash) — ephemeral boards.
- **Security** = riftpipe's: the ticket is the secret; loopback-only HTTP keeps
  the UI off the network.
