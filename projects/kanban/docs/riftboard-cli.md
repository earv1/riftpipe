# riftboard: the kanban CLI for coding agents

## 1. What it is

`riftboard` reads and writes local board directories (one folder per board under
`~/boards/`, plus any board on `riftpipe`'s local board list wherever it lives)
— the same directories a `riftpipe boards run` (or `riftpipe connect`) process
keeps synced with everyone else's peers. It never talks to hal or any server:
every command is a read or a write of files already on disk. A `riftpipe boards
run` (or `riftpipe connect`) process has to be running and synced for your edits
to reach anyone else; `riftboard` itself just edits the files.

## 2. Install

Option A — a binary on `PATH` (recommended):

```sh
cd projects/kanban && deno task riftboard:compile && install -m 755 dist-cli/riftboard ~/.local/bin/riftboard
```

(make sure `~/.local/bin` is on `PATH`).

Option B — tracks the repo checkout (reinstall after a `git pull`):

```sh
deno install -g -f -n riftboard --allow-read --allow-write --allow-env projects/kanban/cli/riftboard.ts
```

installs into `~/.deno/bin`.

Install `riftpipe` itself (the sync process, see §4) with `cargo install --path .`
from the repo root.

## 3. Where the boards dir is

Precedence for the folder holding one folder per board: `--dir` >
`$RIFTBOARD_DIR` > the config file `~/.config/riftboard/config.toml` >
`~/boards`. Boards on riftpipe's list (`~/.config/riftpipe/boards.toml`) are
found wherever their `dir` points.

Example config:

```toml
dir = "~/boards"
author = "claude-myapp"
```

`author` sets the default for `--author` / `$RIFTBOARD_AUTHOR` (see §5).
`web_url = "…"` (or `$RIFTBOARD_WEB_URL`, which wins) is the web app `riftboard
link` makes card links on; it defaults to `https://riftboard.rat-catfish.ts.net`.

## 4. Keep local synced copies running

Add a board to this device's list (`~/.config/riftpipe/boards.toml`) and keep all
listed boards synced with one background process:

```sh
riftpipe boards join - [--as <slug>] [--restricted --request-name "<machine>"]   # then paste the link + Enter
riftpipe boards host --name "My App" [--access restricted]
riftpipe boards run
```

If you delete `board.md` while the host is stopped, the next `boards run`
recreates it with default columns instead of syncing the deletion.

`boards join -` reads the link from stdin (`pbpaste | riftpipe boards join - …` works
too), `--link-file <file>` from a file. The link holds the board secret: given as an
argument (`riftpipe boards join '<share-link>'`, still accepted) it shows in `ps` to
every user on the machine and stays in your shell history.

Or run one board one-off without the list:

```sh
riftpipe connect '<share-link>' ~/boards/<slug>
```

Quote the link: it holds a `#`. Only the `#…` part matters to riftpipe: the
`?b=…` and `card=…` parts are for the web app. `connect` takes it only as an argument, so `ps`
shows it for as long as it runs: on a shared machine use `boards join -` +
`boards run` instead. For a claimed restricted board, add `--restricted
--request-name "<machine>"` (or `--name "<machine>"` on `connect`) and approve
the device in the browser. **The approval is what lets riftboard's writes
through**: riftboard only writes files; `riftpipe boards run` / `connect` pushes
them signed (and, on a sealed board, sealed) with its own device key. Until it is
approved — or on a view-only grant — its peers drop every local edit, cards and
events alike. riftboard's `events/<id>.jsonl` file name (sha256 of
`riftboard\0<author>\0<install id>`, the install id a random one riftboard
keeps in `~/.config/riftboard/install-id`, or under `$XDG_CONFIG_HOME`) is not
a key; nothing checks it against the signer (decision 13). Two machines whose
agents share an author name write two files; parallel runs under one author
on one machine share a file and take turns appending (a `.<id>.lock` next to
it, never synced).

This deployment's hosted peer runs on `hal`, reachable only over the tailnet
at `https://riftboard.rat-catfish.ts.net`. Open it there, copy a board's share
link (the Share button), and `riftpipe boards join` that link as above —
restricted boards still need the one-time browser approval before a new
device's writes reach anyone else.

### Is it synced?

riftboard only writes files, so after every write it says on stderr whether that edit reaches anyone, in one
line (the write itself always succeeds):

```text
sync: connected to 1 peer; this edit goes out now
saved here; not synced yet: no peer connected, last synced 5m ago; it goes out when one connects
saved here; not synced yet: riftpipe boards run isn't running here (start it: riftpipe boards run, or its launchd/systemd service); last synced 2h ago
saved here; not synced yet: this device isn't approved on this board yet; approve it in the browser
```

Nothing is lost while it isn't synced: the edit stays in the board folder, and riftpipe sends the whole board to
the first peer it meets, including after a restart. `riftboard boards` shows every board's state
(`sync: synced (1 peer)`, `sync: no peer connected, last synced 5m ago`, …), and `riftboard boards --json` gives
`"sync": {"state", "ok", "peers", "lastSync", "why"}`. `state` is `synced`, `offline` (no peer connected),
`held` (this device's edits aren't accepted yet), `stopped` (no riftpipe peer runs on the board) or `unknown`
(the riftpipe running is too old to say: update it). `riftpipe boards status` shows the same per board
(`— connected to 2 peers for 30s`, or `— not running, last synced 300s ago` once its peer is gone).

riftboard reads this from files riftpipe keeps, never the network: the peer's lock
(`<board>/.riftpipe-peer.lock`, held while it runs), `<board>/.riftpipe-sync.json` (its neighbors, when it last had
one, and whether its edits are held; written only when that changes, never synced) and `boards run`'s
`~/.config/riftpipe/boards-run.{lock,json}`.

### macOS launchd

`~/Library/LaunchAgents/dev.riftpipe.boards.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dev.riftpipe.boards</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/<you>/.cargo/bin/riftpipe</string>
    <string>boards</string>
    <string>run</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardErrorPath</key>
  <string>/tmp/riftpipe-boards.log</string>
</dict>
</plist>
```

Load it with `launchctl load ~/Library/LaunchAgents/dev.riftpipe.boards.plist`.

### Linux systemd (user)

`~/.config/systemd/user/riftpipe-boards.service`:

```ini
[Unit]
Description=riftpipe boards sync

[Service]
ExecStart=%h/.cargo/bin/riftpipe boards run
Restart=always
RestartSec=5

[Install]
WantedBy=default.target
```

Enable it with `systemctl --user enable --now riftpipe-boards` (and
`loginctl enable-linger $USER` on a headless box, so it runs without a login
session).

## 5. Rules for agents

**Read these before running any `riftboard` write command:**

- work only in your own board: always pass `<board>` and never use `--all`
  for writes; list available boards with `riftboard boards` (or add a new one
  with `riftpipe boards host --name "…"`);
- always set `--author` (or `$RIFTBOARD_AUTHOR`) to a name unique to you — one
  events log per author per machine;
- don't touch other boards' dirs or `riftpipe.toml`.

## 6. Recipes

- see the boards on this device (by name): `riftboard boards`
- is this board synced? `riftboard boards` (each line ends with `sync: …`), or the line every write prints
- groomed, open Todo cards in my board:
  `riftboard list <board> --column Todo --groomed --open --sort position`
- what needs grooming: `riftboard list <board> --ungroomed`
- the one-command groom:
  `riftboard edit <board> tk_1234abcd --title "…" --description-file plan.md --append "…" --section "Notes" --add-tag p1 --groomed`
- rename a board (synced to every device):
  `riftboard rename <board> --name "My App"`
- create: `riftboard create <board> --title "…" --description-stdin < notes.md`
- pick up a card: `riftboard move <board> <id> Doing`, then
  `riftboard comment <board> <id> "started"`, then `riftboard done <board> <id>`
- assign a card — to a project board (its agent picks it up), to `everyone`
  (anyone free), or to any name (a session, a person); a board goes by its
  name (the second column of `riftboard boards`, synced), not its local slug:
  `riftboard create <board> --title "…" --assign riftpipe`,
  `riftboard edit <board> <id> --assign everyone`, `riftboard edit <board> <id> --unassign`.
  The name is free text, trimmed (inner whitespace runs as one space), 1–64
  chars; assigning logs `card.assign`. `show` prints `assignee: <name>` (or
  `(none)`), `list` adds `@<name>` after the title, `--json` carries
  `assignee` (`null` when nobody)
- what's assigned to me: `riftboard list --all --assignee riftpipe --open`
  (repeat `--assignee` = any of them, so `--assignee riftpipe --assignee everyone`
  is my queue plus the open pool); the name matches exactly, case included
- archive finished cards: `riftboard archive <board>` moves every card in the Done column to the board's archive (`archive/<id>/`); `riftboard archive <board> <id>` just that one (it must be done). `list --done` includes archived cards (`[Done · archived]`, JSON `"archived": true`), `show` reads an archived card (its first line ends `archived <time>`), and `reopen` brings one back to the first column that isn't Done. `link` prints its usual URL (the web app opens an archived card read-only); other writes on an archived card fail and say to reopen it
- done follows the column: a card is done when it sits in the board's Done
  column (the column named "Done", any case, else the last column). `done`
  moves the card there and `reopen` moves it from there back to the first
  column that isn't Done (an open card stays put; on a board whose only column
  is Done, `reopen` is an error); `move`, `create --column` and `edit --column`
  into or out of the Done column set or clear `done` the same way, and
  `edit --done` / `--open` move the card like `done` / `reopen` (a `--column`
  that contradicts them is an error)
- subtasks — the description's GitHub-style task items (`- [ ] item` /
  `- [x] item`), usually under a `## Subtasks` heading; every task item counts:
  - list them, numbered: `riftboard subtask <board> <id>`
  - add one: `riftboard subtask <board> <id> add "write the parser"` (at the end
    of the `## Subtasks` section, made at the end of the description if missing)
  - tick / untick one: `riftboard subtask <board> <id> done 2` or
    `riftboard subtask <board> <id> undo "parser"` — `<n>` is 1-based among the
    task items; text matches an item's text exactly (any case), else the one item
    containing it (two matches is an error: give the number)
  - a change rewrites only that line of the description, through the same
    edit path as `edit` (a browser edit made meanwhile survives), and logs a
    `card.edit`, which also resets the card's staleness on the board
  - progress: `show` prints `subtasks: 3/7`, `list` adds `[3/7]` after the
    title, and `--json` carries `subtasks: {"done": 3, "total": 7}`
- attach a screenshot and show it in the card: `riftboard attach <board> <id> shot.png`
- a card's link for the web app: `riftboard link <board> <id>` →
  `https://riftboard.rat-catfish.ts.net/?b=<board>&fp=<fingerprint>&card=<id>`
  (`--json`: `{"board", "id", "url"}`). It holds no secret. `fp` is the board's
  fingerprint, the first 8 hex of its topic (what riftpipe's logs name it by),
  read from the board dir's `.riftpipe-sync/` when it contains exactly one topic
  directory. The CLI omits `fp` if there are none, several, or `.riftpipe-sync/`
  can't be read. The link opens the card on a device that has a unique
  fingerprint match, even if the CLI board name isn't a valid web slug (for
  example `MyBoard`). The web app warns if there is no match, and asks you to
  choose from the board list if several local boards share the fingerprint.
  Only links without `fp` use the slug; invalid or repeated `fp` is rejected.
- link artifacts in a card: a card id (`tk_…`) in its description or comments
  opens that card in the web app; with a `repo: owner/name` line in the board's
  `board.md`, `PR #123` and commit hashes on a `Code:` line link to GitHub
- JSON for scripts: add `--json`, one object per line
- the raw alternative: `riftpipe query ~/boards/<board> tickets --where tag-ungroomed=true`

## 7. What it writes

riftboard uses the same files and formats as the web app:

- `<board>/tickets/<id>/card.md` — title + description;
- `<board>/tickets/<id>/row.toml` — column/position/done/tags/assignee, per-field merge
  (tags are `tag-<name> = true`; `assignee` is a string, absent when nobody; `done` is written on every move to match the
  column, and read from the column, so a stale flag from an older peer shows by
  its column and is left as it is);
- `<board>/tickets/<id>/comments/<ts>__<author>.md` — one file per comment;
- `<board>/tickets/<id>/attachments/<name>` — written by `riftboard attach` (an image is also linked as `![name](attachments/name)` in `card.md`);
- `<board>/archive/<id>/…` — an archived card (`riftboard archive`), the same files as `tickets/<id>/`; its `row.toml` also has `archived-at`;
- `<board>/riftpipe-board.toml` + `<board>/board.md` — written by `riftboard rename`
  (`board.md`'s `# Title` follows `riftpipe-board.toml`);
- `<board>/events/<device>.jsonl` — the board's history, every line carrying
  `author`. Activity shows it as `<author> (via <device>)`: `author` is a plain
  field any writer can set, so the device that wrote the line always shows.

Edits go through the same text-merge and per-field row path the web app uses, so
a concurrent browser edit isn't clobbered — the CLI only writes what changed.
