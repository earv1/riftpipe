# riftboard: the kanban CLI for coding agents

## 1. What it is

`riftboard` reads and writes the local `boards/` directory tree — the same tree a
local `riftpipe connect` process keeps synced with everyone else's peers. It never
talks to hal or any server: every command is a read or a write of files already
on disk. A `riftpipe connect` process has to be running and synced for your edits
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

Precedence: `--dir` > `$RIFTBOARD_DIR` > the config file
`~/.config/riftboard/config.toml` > `~/boards`.

Example config:

```toml
dir = "~/boards"
author = "claude-myapp"
```

`author` sets the default for `--author` / `$RIFTBOARD_AUTHOR` (see §5).

## 4. Keep a local synced copy running

One-off:

```sh
riftpipe connect '<share-link>' ~/boards
```

Quote the link: it holds a `#`. Only the `#…` ticket matters: the `?b=…` and
`card=…` parts are for the web app.

For a claimed restricted board, add `--restricted --name "<machine>"` and approve
the device in the browser. **The approval is what lets riftboard's writes
through**: riftboard only writes files; this `riftpipe connect` process pushes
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
at `https://riftboard.rat-catfish.ts.net`. Open it there, copy its share link
(the Share button), and `riftpipe connect` that link as above — it's a
restricted board, so each new device still needs the one-time browser
approval before its writes reach anyone else.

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
    <string>connect</string>
    <string><share-link></string>
    <string>/Users/<you>/boards</string>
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
ExecStart=%h/.cargo/bin/riftpipe connect '<share-link>' %h/boards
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

- work only in your own project: always pass `<project>` and never use `--all`
  for writes; you may create a board for a new repo
  (`riftboard project create <repo-slug> --title "…"`) and then work only in it;
- always set `--author` (or `$RIFTBOARD_AUTHOR`) to a name unique to you — one
  events log per author per machine;
- don't touch other projects' dirs, the tree-level `events/`, or `riftpipe.toml`;
- if riftboard says an old single board is at the tree root, ask the owner:
  `riftboard migrate` (or the web app's *Move it into a project*) must run on
  exactly one device, while that device is synced.

## 6. Recipes

- groomed, open Todo cards in my project:
  `riftboard list myapp --column Todo --groomed --open --sort position`
- what needs grooming: `riftboard list myapp --ungroomed`
- the one-command groom:
  `riftboard edit myapp tk_1234abcd --title "…" --description-file plan.md --append "…" --section "Notes" --add-tag p1 --groomed`
- a board for a new repo:
  `riftboard project create myapp --title "My App" --columns "Todo,Doing,Review,Done"`
- create: `riftboard create myapp --title "…" --description-stdin < notes.md`
- pick up a card: `riftboard move myapp <id> Doing`, then
  `riftboard comment myapp <id> "started"`, then `riftboard done myapp <id>`
- JSON for scripts: add `--json`, one object per line
- the raw alternative: `riftpipe query ~/boards/myapp tickets --where tag-ungroomed=true`

## 7. What it writes

riftboard uses the same files and formats as the web app:

- `<project>/tickets/<id>/card.md` — title + description;
- `<project>/tickets/<id>/row.toml` — column/position/done/tags, per-field merge
  (tags are `tag-<name> = true`);
- `<project>/tickets/<id>/comments/<ts>__<author>.md` — one file per comment;
- `<project>/board.md` — written by `project create` / `project rename`;
- `<project>/events/<device>.jsonl` — the project's history, every line carrying
  `author`. Activity shows it as `<author> (via <device>)`: `author` is a plain
  field any writer can set, so the device that wrote the line always shows.

Edits go through the same text-merge and per-field row path the web app uses, so
a concurrent browser edit isn't clobbered — the CLI only writes what changed.
`riftboard migrate` moves an old root board into a project, which peers see as
the root files deleted and the project's created (riftpipe has no rename); a
root `votes.wal` from an older version stays in place (nothing reads it). Run
it on **exactly one device, while that device is synced** (its `riftpipe
connect` is up and caught up). It never copies a card a project already has (or deleted) — it only removes the stale
root copy — removes root tickets that have no `card.md` (a deleted card's
leftovers), and never invents a `main` project when the root `board.md` is
gone and projects exist (those tickets stay at the root, and it says so).
