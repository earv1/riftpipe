# Planned: kanban data model (files as the database)

**Status:** planned (design only). The board is a **directory tree** — no SQLite,
no new sync engine. Each file type is bound to a `Syncer` we already ship
(text-crdt / rsync) via the manifest, so the "database" is a *convention*, not
code. (For why not SQLite/cr-sqlite, see
[`db-sync.md`](../../../docs/planned/db-sync.md).)

## Layout

```
<board>/                          # one synced tree = one board (e.g. ~/boards/<slug>/)
  riftpipe.toml                   # optional manifest (globs -> algorithm; native folder mode only)
  riftpipe-board.toml             # synced board name (`name = "..."`; generic riftpipe, LWW)
  board.md                        # columns: names + order, board title (follows riftpipe-board.toml), optional `repo: owner/name`
  tickets/
    <ticket-id>/                  # one folder per ticket (card)
      card.md                     # title + markdown description (prose)
      row.toml                    # the ticket's row: column, position, done, tag-<name>, … (per-field merge)
      comments/
        <ts>__<author>.md         # one file per comment
      attachments/
        # shown inline in card.md via ![alt](attachments/<name>) (png/jpg/gif/webp ≤ 16 MiB)
        <whatever>                # arbitrary attached files (a .png tile-merges)
      canvas/
        <writer>.md               # one sketch stroke log per writer (page session)
  archive/
    <ticket-id>/                  # an archived card: its tickets/<id>/ folder moved whole
      card.md, row.toml, …        # row.toml also has archived-at = "<ISO 8601>"
  events/
    <device-id>.jsonl             # the board's history, one log per device
```

`<ticket-id>` is a client-generated stable id (e.g. `tk_8f3a`), so it never
collides on merge and a move/edit always refers to the same ticket.

## One tree per board & the device board list

Each board is its own riftpipe tree (its own link, topic, trust log, and keys)
rather than a subfolder in one shared tree. Its synced name lives in
`riftpipe-board.toml` at the tree root (`name = "…"`), and `board.md`'s `# Title`
follows it on rename so text editors and older readers still see the right
title.

Each device keeps a **local, never-synced board list** that maps a local slug
(`<slug>`) to the board:

- **Browser:** stored in `riftpipe-secrets` (IndexedDB, sealed under a
  non-extractable WebCrypto AES-GCM key); OPFS holds each board's tree under
  `.boards/<topic>/`.
- **Native:** `~/.config/riftpipe/boards.toml` (0600, managed by `riftpipe boards`;
  secrets in the board dir are sealed with a device master key in the OS
  keychain or `<config>/keys/master`). Each entry stores the board's absolute
  `dir` (defaulting to `~/boards/<slug>/`).

See the [README](../README.md#boards-one-tree-per-board) for routes, the
switcher, and `riftpipe boards`.

## Votes (removed)

Cards no longer have a 👍 vote button: the Activity log already says who did what.
A board may still hold a `votes.wal` from an earlier version (a riftpipe `.wal`
log, which is never deleted); it stays where it is, still syncs as a `.wal` log,
and nothing reads it.

## Why prose and structure are separate files

They want **opposite** merge behavior, and we already have both algorithms:

| File | Content | Algorithm | Why |
|---|---|---|---|
| `card.md` | title + description (prose) | **text-crdt** | concurrent edits *merge* char-level |
| `comments/*.md` | one comment each | **text-crdt** | + each is its own file → **conflict-free** |
| `row.toml` | scalars: `column`, `position`, `done`, `tag-<name>` (one bool field per tag), `assignee` | **per-field LWW** (riftpipe rows) | char-merging `column="doing"` vs `"todo"` = garbage; want last-writer-wins *per field* |
| `attachments/*.png` | images | **image** (per-tile LWW) | concurrent edits to different 64×64 tiles both survive |
| `attachments/**` (other) | binaries/opaque | **rsync** | efficient block transfer |
| `canvas/<writer>.md` | sketch strokes: header + one JSON record per line | **text-crdt** | one writer per file → appends never race; every peer folds all files in Lamport order |
| `board.md` | column defs + order | **text-crdt** | rarely concurrent; lists merge |

Manifest:
```toml
default = "rsync-file"
[[rule]]
glob = "**/board.md"
algo = "text-crdt"
[[rule]]
glob = "**/card.md"
algo = "text-crdt"
[[rule]]
glob = "**/comments/*.md"
algo = "text-crdt"
[[rule]]
glob = "**/meta.toml"     # legacy (pre-rows boards)
algo = "rsync-file"
[[rule]]
glob = "**/attachments/*.png"
algo = "image"
[[rule]]
glob = "**/canvas/*.md"
algo = "text-crdt"
[[rule]]
glob = "**/row.toml"
algo = "lww-record"
# other attachments fall to the default (rsync-file)
[[table]]                 # query hints only (`riftpipe query board tickets`)
name = "tickets"
fields = { column = "string", position = "int", done = "bool" }
text = ["card"]
index = ["column"]
```

On the tree/mesh sync (`connect`, the browser) the channel is picked by path in
riftpipe core, not by the manifest: every `row.toml` merges per field
(DESIGN.md §17.8).

## row.toml

Each ticket is a **row** (DESIGN.md §17.8): `tickets/<id>/row.toml` holds its
structural fields, and riftpipe merges it **per field** — concurrent edits to
*different* fields of one card both survive; the same field resolves
last-writer-wins. The app reads and writes it through the rows helper
(`npm/src/rows.ts`'s `Table`), which writes the canonical form (sorted
`key = value` lines). A legacy `meta.toml` (boards from before rows) is still
read, and is migrated to `row.toml` the first time the card is patched.

```toml
column   = "doing"     # which column this card is in (a "move" edits this)
position = "an"        # fractional index within the column (ordering)
done     = false       # follows the column: written on every move (true in the Done column)
tag-bug  = true        # tags are one bool field per tag: tag-<name> = true
tag-p1   = true
assignee = "riftpipe"  # who should pick it up: a board name, "everyone", or any name (absent = nobody)
created  = "2026-06-27T10:00:00Z"
```

- **Move a card** → edit `column` (+ `position`) in *its* `row.toml`. Different
  cards are different files → never conflict. The *same* card moved twice
  concurrently → per-field LWW picks one winner deterministically (no duplication —
  the failure mode a single board-text-file can't avoid); a concurrent edit of
  another field (e.g. `done`) survives.
- **Ordering** → `position` is a **fractional index**: a string that sorts
  lexicographically; insert between two cards = pick a key strictly between
  theirs (`"a"`,`"b"` → `"an"`); reorder touches only the moved card; ties break
  on ticket id. (Figma/Logoot/LSEQ style.)

## Tags

A tag is one `row.toml` field, `tag-<name> = true`; removing a tag deletes
that field (a per-field tombstone, `core/src/record.rs`). That makes every tag
its own LWW register, so concurrent adds/removes of *different* tags on the
same card all survive — only an add and a remove of the *same* tag race, and
that resolves last-writer-wins, same as any other field. A single `labels`
field holding an array (the obvious alternative) would be ONE register for the
whole list: a concurrent add on one peer and any edit to the list on another
would drop a tag. Tag names are `[a-z0-9-]`, 1–32 chars. `ungroomed` is a
reserved tag: `riftboard create` adds it unless `--groomed` is passed; cards
made in the web UI get none. Grooming a card removes `ungroomed`, via the
card view's "Mark groomed" button or `riftboard edit … --groomed`.

## Assignee

`assignee` is one `row.toml` string field: who should pick the card up — a
board name (a project agent watching that board), `everyone` (anyone free),
or any other name (a session, a person). A board is named by its synced name
(`riftpipe-board.toml`'s `name`, the second column of `riftboard boards`), not
its slug: a slug is this device's own folder name and can differ elsewhere. There is no registry of assignees; the
name is free text, trimmed with inner whitespace runs as one space, 1–64 chars,
no control characters (`src/assignee.ts`). Unassigning deletes the field, so a
card with nobody on it has no `assignee` line. Being one field, it is its own
LWW register: a concurrent assign on one peer and a move, tag or rename on
another both survive; two concurrent assigns resolve last-writer-wins.
One assignee per card, not several (decided for tk_48694ef0): several done
right would be one field per name (`assignee-<name> = true`, like tags, so
concurrent adds both survive), and free-text names don't fit a field key the
way `[a-z0-9-]` tag names do, so it would cost key escaping plus a new picker
and filter shape. `everyone` already covers "anyone of several".
Assigning logs `card.assign` (`{ id, assignee }`, `assignee: null` when
unassigned); a card created with one carries `assignee` in its `card.create`.
Set it with `riftboard create/edit --assign <name>` / `edit --unassign`, filter
with `riftboard list --assignee <name>`, or in the card pop-up's Assignee picker
(it offers `everyone` and the boards on this device, and takes free text).

## Card membership lives on the card, not the board

`board.md` defines the **columns** (one per `- ` line, in order), the title (`# `),
and optionally the board's GitHub repo (a `repo: owner/name` line: card markdown
links `PR #n` and `Code:` commit hashes to it). Every other line is ignored, so
older versions skip `repo:`. It does *not* list which
cards are in each column. A column's cards = "every ticket whose `row.toml`
`column ==` this one, ordered by `position`." This keeps moves isolated to one
small file and keeps `board.md` quiet (low-conflict).

The web app edits columns by rewriting only the `- ` lines (`src/columnEdit.ts`): a new column goes
before the Done column, a renamed column's cards get the new `column` in their `row.toml`, and only an
empty column can be removed. An edit that would change which column is Done (removing or renaming it,
or, with no column named Done, moving the last one) is refused: that takes editing `board.md` by hand.
Two devices editing columns at once merge as text; a column listed twice counts once. A card whose
`row.toml` names a column the board no longer has (another device put it there before a rename or remove
reached it) shows in the web app's first column, marked, until it is moved; its row is not rewritten.

## Deletes

"Delete card" is a real delete of `tickets/<id>/` through the file API's
`deleteFile`, which syncs a tombstone to every peer (riftpipe tree/mesh deletes,
protocol v6). Order matters: `card.md` goes **first**, then every other file
(comments, a legacy `meta.toml` and anything else under the ticket), `row.toml` **last**. A ticket without `card.md` never
renders, so no peer ever shows a half-deleted card while the rest of the delete
is in flight. A single comment can be deleted the same way
(`comments/<ts>__<author>.md`). A concurrent edit beats a delete: a peer that
changed a file of the card without having seen that content keeps its copy
and sends it back, so the edited file survives on every peer rather than the
edit being lost. If only `row.toml` or a comment was edited, the card still
doesn't render (it has no `card.md`). When that `card.md` is **tombstoned**
(the file API's `isDeleted`), the board lists the ticket as **leftovers**
("Deleted card … left files behind") with a **Remove leftovers** button, which
deletes the rest of `tickets/<id>/` everywhere (a no-op unless `card.md` is
still deleted). A `card.md` that is merely missing — not tombstoned — is a card
still arriving (its other files synced first) and is never listed. Nothing is
swept automatically: an automatic cascade would undo the concurrent edit that
just won. Deleting a card or
a comment asks for confirmation first.
There is no undo; to get finished cards off the board, archive them (below).

## Archive

The Done column's "Archive done cards" (and `riftboard archive <board> [<id>]`) moves each Done
card's folder from `tickets/<id>/` to `archive/<id>/` (other files first, then `row.toml` with
`archived-at`, `card.md` last; then `tickets/<id>/` is deleted card.md first, row.toml last).
Nothing is archived automatically; a card is archived exactly when `archive/<id>/card.md` exists,
so the board lists `archive/` (names only) and skips those ids, and the archive page reads the
cards only when it opens; an archived card opens read-only in the card pop-up (from the archive
page or a card link, the same Viewer-mode switch hiding every control); Reopen moves the folder
back to the bottom of the first column that isn't Done. The late-edit rule (edit-wins) brings a
late edit back as `tickets/<id>/…`: the board hides it (its id is also under `archive/`), the
archived card reads through it, and Reopen keeps it; it isn't moved automatically because two
devices moving it at once would duplicate the text, and a late move (a peer dragging the card out
of Done while it was archived) is dropped. The known limit: two devices archiving or reopening the
same card at the same moment can duplicate its text.

## Conflict semantics users will see

- **Description / comments:** concurrent edits merge (text-crdt); nothing lost.
- **Different cards:** fully independent (different files) — no conflicts ever.
- **Same card, structural field:** last-writer-wins *per field* (riftpipe rows).
  Worst case, two people moving the *same* card at the *same* moment → one move
  wins; never a duplicate or corrupt value. Different fields of one card (one moves
  it, another ticks `done`) both survive.
- **Comments:** never conflict (one file each).

## Change-event log (history) — IMPLEMENTED in the app

Every mutation also appends a line to `events/<device-id>.jsonl` (JSONL) at
the board root — alongside sign-in/access (`auth.*`) and `mesh.merge`/
`mesh.delete` lines for that board:

```json
{"ts":"2026-06-27T12:28:20.883Z","device":"<64-hex>","kind":"card.create","id":"tk_…","column":"Todo","title":"…"}
{"ts":"…","device":"<64-hex>","kind":"card.move","id":"tk_…","from":"Todo","to":"Doing"}
{"ts":"…","device":"<64-hex>","kind":"card.check","id":"tk_…","done":true}
{"ts":"…","device":"<64-hex>","kind":"card.edit","id":"tk_…","field":"title","value":"…"}
```

The board files stay the **source of truth**; the log is a **purely additive
audit trail** (history/undo later, not event-sourcing). It's conflict-free by the
same principle as comments: **one file per device**, named by the device's
signing id. The log itself is a generic riftpipe-web primitive
(`logEvent`/`readEvents`, live `riftpipe:event`); `board.ts` logs the app's
semantic events (above, plus `comment.add`) and the library adds `mesh.merge`
and `auth.*` lines. `events/*.jsonl` syncs as LWW (one writer per file, so
whole-file newest-wins converges); "history" = `readEvents()` over the board's
`events/*.jsonl`, sorted by `ts`. Every returned event carries `scope` (`""` for
the board root).

## Done: per-field merge (riftpipe rows)

The legacy `meta.toml` under whole-file LWW lost the *other* edit when two people
changed *different* fields of the *same* card simultaneously. Tickets are now rows:
`row.toml` merges per field (each key a `(version, value-hash)` register, the
`riftpipe_core::record` model shared with folder mode's `lww-record`), so
independent field edits both survive — proven browser↔CLI by the per-field gap
check in `e2e/run-cli-host-restart.sh`. See DESIGN.md §17.8.
