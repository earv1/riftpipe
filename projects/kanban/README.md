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
      comments/<ts>__<author>.md  # one file per comment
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
**History** in the card view (`ActivityPanel.tsx`, `historyStore.ts`,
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

### Done follows the column

A card is done when it sits in the board's Done column: the column named
"Done" (any case), else the last column. There is no done checkbox. Moving a
card into that column (drag, `riftboard move`/`done`, `create --column`) writes
`done = true` to its `row.toml`, and moving it out writes `done = false`, so
older peers and row queries (`--where done=true`) agree; the app and
`riftboard` read done from the column, so a card whose stored flag disagrees
(written by an older version) shows by its column and isn't rewritten.
"Archive done cards" in the Done column moves its cards to the board's archive ("Archive (N)" opens it; a card there opens read-only, also from its link; Reopen brings one back).

### Subtasks and staleness

Subtasks are GitHub-style task items in a card's description (`- [ ] item` /
`- [x] item`), conventionally under a `## Subtasks` heading; every task item
in the description counts (none inside code). The card view renders them as
checkboxes: a writer ticks one and only that line of the description changes.
The tick is applied to the description as stored when it's written (the item
found by its number and text in the text the writer saw), the way
`riftboard subtask done` applies one, so an edit that synced in meanwhile, or
a tick still being written, is kept. A tile
shows the progress (a thin bar and `3/7`), and so does the Subtasks heading in
the card view. `riftboard subtask` lists, adds, ticks and unticks them
([docs/riftboard-cli.md](docs/riftboard-cli.md)).

A tile in any column but Done shows how long since the card last changed
(`5d`) once that's more than 2 days, more strongly after 7. "Last changed" is
the card's newest event in the board's synced history (create, edit, move,
comment, tag, attachment; from any peer or `riftboard`); a card with no events
shows none.

### Tags

A tag is a row field: `tag-<name> = true` in `row.toml`; removing a tag deletes
the field. Each tag is its own per-field register (riftpipe rows), so
concurrent tag edits on one card never clobber each other unless they touch
the very same tag, which resolves last-writer-wins. `ungroomed` is a reserved
tag: `riftboard create` adds it unless you pass `--groomed`; cards made in the
web UI start with none. Groom a card — remove `ungroomed` — from the card view's
**Mark groomed** button or `riftboard edit … --groomed`.

## Boards (one tree per board)

```
<board>/                # one synced tree = one board (e.g. ~/boards/<slug>/)
  riftpipe-board.toml   # synced board name (`name = "..."`)
  board.md              # columns + board title (follows riftpipe-board.toml), optional `repo: owner/name`
  tickets/              # cards (card.md, row.toml, comments/, attachments/, canvas/)
  archive/              # archived cards, same layout as tickets/ (the Done column's "Archive done cards")
  events/               # board history (<device>.jsonl)
```

Each board is its own riftpipe tree (its own link, topic, trust log, and keys).
Every device keeps a **local, never-synced board list** mapping a local slug
to the board:

- **Browser:** stored in `riftpipe-secrets` (IndexedDB, sealed under a
  non-extractable WebCrypto key); OPFS holds each board under `.boards/<topic>/`.
  One tab holds **one live board** at a time: the topbar **switcher** (`?b=<slug>`)
  reconnects to the selected board, **New board** founds a board (keeping the
  browser's iroh identity), and **Add board** joins a link. No param (or
  `?view=all`) opens the **All view**, which unions every listed board's columns
  by exact name, gives each card a coloured board chip, and shows other boards'
  local OPFS copies **read-only** (clicking a card switches to that board and
  opens it). **Rename** updates both `riftpipe-board.toml` and `board.md`'s `# Title`.
- **Native:** `~/.config/riftpipe/boards.toml` (0600, managed by
  `riftpipe boards host|join|list|link|remove|run|status`), defaulting to
  `~/boards/<slug>/`, with secrets sealed under a device master key in the OS
  keychain or `<config>/keys/master`. `riftpipe boards run` syncs every listed
  board in one process (one OS thread per board).

**The address bar never shows a board's link** (its secret). A link arriving in
the hash — a first join, an invite from **Share** — is stored on the board list
(a newer link for a board already listed replaces its stored one, unless this
device hosts it) and then dropped from the URL (`history.replaceState`); the URL names the board by
its slug, `?b=<slug>`, and a reload opens it from the list. **Share** still builds
the full invite (`?b=<slug>#<link>`) from the stored link, keeping only the
URL's `?discovery=` / `?pkarr=` (how to find the board's peers; card links keep
them too). (The `?transport=ws`
bridge mode keeps its signaling room in the hash: it has no list.)

**Card links:** the open card is in the URL too, so the address bar is a link
straight to it — `?b=<slug>&card=<card id>`, the id as the CLI shows it
(`tk_` + 8 hex; a new card's id is drawn again if the board has a card with it
— in the web app, also if it had one that was deleted; the CLI doesn't see
deleted cards, so it could reuse one's id, a 1-in-2³² chance), e.g. `?b=riftpipe&card=tk_3f9a01c2`. The card pop-up's **Copy link**
copies that link with the board's fingerprint added —
`?b=<slug>&fp=<fingerprint>&card=<card id>`, the fingerprint being the first 8
hex of the board's topic, which riftpipe's logs name it by — and
`riftboard link <board> <id>` prints the same when the board's `.riftpipe-sync/`
directory contains exactly one topic directory. The CLI omits `fp` if there are
no topic directories, several, or `.riftpipe-sync/` can't be read. The link holds
no secret: it opens the card on a device that already has a unique fingerprint
match, even if the sender's slug isn't valid in the browser. The address bar
then names the board by the local slug. On a device without the board it says
"You don't have board <slug> on this device. Ask its owner for an invite." —
creating nothing — or, when that
device has another board under the link's slug, "You don't have this link's
board on this device: your board
<slug> is a different one. Ask its owner for an invite." If several local
boards share the fingerprint, no card opens: the message names the candidates
so you can choose from the board list, where the candidates are labeled with
their slugs. A link without `fp=` (an older one)
finds the board by slug. If `fp` is present, it must appear once and be exactly
eight lowercase hex characters; otherwise the app rejects the link. Native
bridge links must omit `fp` because a bridge room has no board fingerprint.
In the All
view, which names no board, the card carries its board: `?view=all&card=<slug>/<card id>` (written `%2F`).
Opening a card is a new history entry, so **Back** closes it; closing it, or
switching to another card, rewrites the entry. A link opens its card once the
board lists it — on a fresh tab, after the cards sync in. A card the board
doesn't have (deleted, or not synced) just leaves the board showing; a `card`
naming another board is dropped from the URL.

**Artifact links:** in a card's rendered description and comments, a card id
(`tk_` + 8 hex) links to that card on the same board, opening it in place (same
tab, no reload). When `board.md` names the board's GitHub repo with a
`repo: owner/name` line, `PR #123` and commit hashes (7–40 hex) on a line
starting `Code:` link to GitHub. None of these link inside code spans or
blocks. Older versions ignore the `repo:` line (only `- ` lines are columns).

Cards have no 👍 vote button any more (the Activity log covers it): a board's
`votes.wal` from an older version stays in the tree, still syncs, and nothing
reads it.

An agent working on board `X` works inside `~/boards/X/` (or wherever `boards.toml`
points it) — query it directly (`riftpipe query ~/boards/X tickets --where column=Todo`)
or use [`riftboard`](docs/riftboard-cli.md), the agent CLI (`riftboard boards`,
`riftboard list X`, `riftboard rename X --name "…"`).

### Join-only sites

A host can serve a `config.json` next to `index.html`; the app reads it once at startup. `{"newBoards": false}`
makes the site join-only: no **New board** button, and a browser with no boards and no link sees "Open a board
link" (paste an invite) instead of the first-board form. Board links (`?b=…#<link>`), card links and the boards
already on the device open as before. A missing or invalid `config.json` (local dev, the e2e preview, GitHub Pages)
changes nothing. hal's image ships one (`deploy/riftboard.Dockerfile`), so riftboard.manoapp.net is join-only.

This is UX, not a security boundary: anyone can serve the same open bundle without the file, or start a board
elsewhere. What protects a board is its access (restricted: only approved devices read or write it) and hal
hosting only the boards an admin listed in its `boards.toml`.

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

## Removing a device

An Admin removes a device with "Remove" next to it in the board's member list. Card
text the removed device wrote after that — and that still reached a member — is
undone everywhere by the removing device. "After" is measured against what the
removing device holds, so **let the board sync before you remove a device**: its
card edits the removing device hasn't received yet are undone too, even ones
made before the removal. The member list warns while the browser isn't
connected to any peer. Details and caveats: SECURITY.md, "Late edits from a
revoked device".

## Bring it to disk (vim, scripts, native tools)

```sh
riftpipe boards join - --as myboard                    # paste the link + Enter; adds it to ~/.config/riftpipe/boards.toml
                                                       # (a link argument also works, but shows in ps / shell history)
riftpipe boards run                                    # keep every listed board synced
# or one-off: riftpipe connect <connection-id> ~/boards/myboard
$EDITOR ~/boards/myboard/tickets/<id>/card.md          # edit; it converges back to the browser
riftpipe query ~/boards/myboard tickets --sort position   # the ticket rows as JSON lines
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

**Card view**: the modal; markdown rendered (code highlighted); `![](attachments/<file>)`
shows the card's own images; Edit is the plain textarea; `riftboard attach`.

**Themes**: a topbar switcher (System, Classic + 6 palettes from unseen), saved per device,
all passing WCAG 2.2 AA contrast (`themes.test.ts`).

## License

`AGPL-3.0-only` ([LICENSE](LICENSE)). The riftpipe crates it builds on (`riftpipe-core`, `riftpipe-web`) are
`MIT OR Apache-2.0`.
