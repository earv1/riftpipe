# riftpipe kanban

A super-simple, file-backed kanban board. **SolidJS + Vite** frontend — and
**there is no server**: the board domain is plain TypeScript (`src/board.ts`:
parse/serialize `board.md`, `row.toml`, `card.md`, comments, card positions)
on top of riftpipe's generic **file API** (`src/fs.ts` wraps the wasm exports
`readFile`/`writeFile`/`listDir` + a `watch` fed by `riftpipe:file-changed`).
The wasm comes from [`wasm/pkg`](wasm/) — `kanban-wasm`, a thin passthrough that
links the generic `riftpipe-web` crate (no kanban Rust), so one bundle exports
the file API, the sync entries (`irohConnect`, …), the auth surface, and the
event log. The board lives in the browser's private filesystem (OPFS); peers
sync directly over iroh / the gossip mesh. The app is a static bundle plus a
wasm payload.

Native machines participate through riftpipe's **generic verbs** (the binary
has no kanban code):

- `riftpipe connect <connection-id> ./board` — sync a browser peer's board
  into a real on-disk directory (edit `card.md` in vim, it converges);
- `riftpipe serve ./dist` — statically host the built app (or any dir) with
  live SSE change events.

(Earlier server implementations — a Deno reference server and a Rust
`kanban-server` — have been removed: the wasm payload *is* the backend.)

> This is a **separate project** from the riftpipe core (different stack, own
> tooling). They compose through the filesystem (or OPFS in the browser).

## The board is just files

```
board/
  board.md                       # columns (one per "- " line) + board title
  tickets/
    <id>/
      card.md                    # "# Title" + markdown description
      row.toml                   # column, position, done — a row, merged per field
      comments/<ts>-<author>.md  # one file per comment
      attachments/*              # uploaded files; a .png tile-merges (64×64 tiles),
                                 # other binaries are last-writer-wins
      canvas/<writer>.md         # the card's sketch: one stroke log per page session
  events/<device-id>.jsonl       # append-only event log, one file per device
```

### Change-event log (history)

Every mutation appends a line to `events/<device-id>.jsonl`. The trick: each
device writes its **own** file (named by its signing device id), so two peers
never touch the same file — the log merges across machines with **zero
conflicts**. Past 16 KiB the active file rotates into immutable
`events/<device-id>.NNNNNN.jsonl` segments. Board files stay the source of
truth; this is a purely additive trail. The log is a generic riftpipe-web
primitive (`logEvent`/`readEvents`, live `riftpipe:event`): the library records
remote merges and auth transitions, and `board.ts` logs `card.create`/`move`/
`check`/`edit` (one per settled edit) and `comment.add` via `src/events.ts`.
It's rendered as the **Activity** panel (topbar button) and each card's
**History** in the detail drawer (`ActivityPanel.tsx`, `historyStore.ts`,
pure helpers in `history.ts`); on a claimed board it's sealed like content.

Why split prose (`card.md`) from structure (`row.toml`): they sync differently
under riftpipe — prose merges (text CRDT), scalars are a **row** that merges per
field (concurrent edits to different fields of one card both survive; DESIGN.md
§17.8). Boards from before rows keep a `meta.toml`; it's still read and migrated
on the card's first patch. Query the rows natively:

```sh
riftpipe query board tickets --where column=Todo --sort position   # JSON lines
```
See the planning & design docs in [`docs/`](docs/planned.md).

## Run it

One script drives everything (rebuilds the wasm payload only when Rust
sources changed, and handles the macOS wasm-clang setup):

```sh
./run.sh            # dev server → http://localhost:5173 (API runs in-page)
./run.sh build      # static bundle (wasm + vite) → dist/
./run.sh serve      # build + host dist/ via `riftpipe serve` → :8080
./run.sh demo       # two-browser convergence demo
./run.sh mesh       # three-browser gossip-mesh demo

WASM=force ./run.sh # rebuild the wasm even if fresh · WASM=skip to never
PORT=9090 ./run.sh serve
```

(Manually, that's `(cd wasm && wasm-pack build --target web)` + `deno task
dev|build`; production hosting is any static host / GitHub Pages.)

## Two-browser demo

Open the app, share the link in the header (it carries the iroh ticket), and
open it in a second browser/machine — both converge over the gossip mesh, no
server anywhere. Scripted versions live in [`e2e/`](e2e/)
(`run-iroh.sh`, `run-iroh-mesh.sh` for three browsers).

## Bring it to disk (vim, scripts, native tools)

```sh
riftpipe connect <connection-id> ./board   # the board materializes as files
$EDITOR board/tickets/<id>/card.md         # edit; it converges back to the browser
riftpipe query board tickets --sort position   # the ticket rows as JSON lines
```
`riftpipe share ./board` / `join <ticket> ./board` similarly keep two on-disk
copies converged (folder mode) — the board is just files either way.

## Status
Vertical slice: columns, add card, move (←/→), toggle done, live refresh —
running fully in-browser (wasm + OPFS + gossip mesh), deployed on GitHub Pages.
Comments, card attachments (upload/preview/download/delete; concurrent edits to
different tiles of a `.png` both survive), a collaborative per-card sketch
(pen, colour, width, eraser, undo, live peer strokes, PNG export / save to the
card) and a history view are in; drag-and-drop is next
([`docs/planned.md`](docs/planned.md)).
