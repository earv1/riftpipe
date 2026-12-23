# riftpipe

**Live peer-to-peer file sync that picks the fastest, safest way to sync each kind of file.**

> [!WARNING]
> **Experimental and unaudited.** riftpipe 0.1 is a one-person research project. Links are end-to-end encrypted,
> but nothing here has had a security audit. A ticket is a password: anyone who holds it can join. Peers that hold a
> ticket can still forge each other's edits, because insider signing isn't built yet ([SECURITY.md](SECURITY.md)).
> The wire protocol and the on-disk formats may change in any release before 1.0.

## Why

1. **Offline first.** Recording knowledge shouldn't depend on a server being up. Git gets this right: you commit
   wherever you are and sync later. riftpipe does the same for live work: every machine keeps a full copy, keeps
   working when it's cut off, and catches up when it reconnects.
2. **Less server.** You don't need a server at all. If you want one for availability, say so a board stays reachable
   while every laptop is closed, it only has to run while there's data to sync, not around the clock
   ([docs/server.md](docs/server.md), in progress).
3. **Real time as a reusable building block.** On Linux everything is a file, and that's powerful because a file has
   no fixed structure: you shape it into whatever you need, then grep it, pipe it and script it. riftpipe asks what
   becomes possible when you apply the same idea to live collaboration: a plain file that merges in real time, with a
   CRDT for text and other merge methods for other kinds of data (below). Any program that reads and writes files
   gets live sync without knowing riftpipe exists.

## How each kind of file syncs

Each file in a shared folder gets the sync method that suits its type, chosen by glob in `riftpipe.toml`. Changes go out as they happen, not when a file is saved and closed.

| Files | Method (`algo`) | What you get |
|---|---|---|
| Text and code (`*.md`, `*.txt`, …) | **Eg-walker** (`text-crdt`), through [diamond-types](https://github.com/josephg/diamond-types) | Two people typing in the same file both keep their edits, merged character by character. Eg-walker stores the edit history and replays only edits that happened at the same time; it doesn't keep a permanent merge structure in memory the way Yjs or Automerge do. |
| PNG images | **Tiles** (`image`) | The image is cut into 64×64 tiles and only changed tiles are sent, so others see a drawing appear as it's drawn. Two people drawing in different parts of the image both keep their strokes; within one tile the last write wins. |
| `key = value` files (`meta.toml`, `row.toml`) | **Per-key records** (`lww-record`) | Edits to different keys both survive; for the same key the last write wins. Enough to use a folder as a small database: one folder per table, one file per row. |
| Databases and other append-only logs | **Log replication** (`wal-db`) | Whole log entries are copied and put in the same order on every machine. |
| Everything else (binaries, JPEG, archives, …) | **rsync block diff** (`rsync-file`, the default) | Only the changed blocks of a file are sent. If two machines change the same file, the last write wins. |

**In-memory mode (experimental):** `--memory`, or `backing = "memory"` on a rule, keeps files in RAM instead of on disk, for example as a cache shared between machines. It may change or go away before 1.0.

## Why treat live sharing as data sync

Most live tools work around a server: every edit goes up to it, the server decides the order and pushes the result to everyone else. riftpipe treats live sharing as a data sync problem instead. Every machine holds a full copy of the data and exchanges only what changed, directly with the others, and every copy ends up the same.

What that gets you:

- **Offline is the same code path as live.** A machine that drops off just syncs the difference when it's back. There's no separate offline mode to get wrong.
- **No one holds your data for you.** No account and no vendor. If a service goes away, your files are still on your disks.
- **End-to-end encryption comes naturally.** Relays only pass encrypted bytes along. A server that merges edits has to be able to read them.
- **Any program can take part.** The shared thing is a folder, so an editor, a script, a CLI or an AI agent all work on the same files without a plugin or an API.
- **A better flow for AI agents.** An agent works on plain local files, so you can build and run it on your own machine first. When more people join, share the folder and they see the agent's work live. You don't need to rewrite it for a server or move it to a hosted platform. riftboard is built this way: agents and people edit the same board files.
- **Lower latency.** Peers connect directly when they can. Two machines on the same network never send an edit across the internet.
- **Little to run.** No server does work per edit; peers connect directly when they can, and fall back to a relay only when they can't — you can run your own instead of the public one.
- **One model for every kind of data.** Text, images, records and logs all sync the same way, each with a merge that suits it (see the table above).
- **Every copy is a full copy.** Reads are local and instant, and every machine is a backup.

What it costs:

- **No central referee.** Rules like "only one person can claim this seat" need extra design, because there's no server to decide. riftpipe adds invite-only boards, where removing a device cryptographically drops its access; a plain shared folder's link is full access until you replace it, and neither fits something like payments or stock counts.
- **Every member stores everything.** That's fine for documents and boards, but not for huge datasets.
- **Anyone with a ticket is fully trusted** today ([SECURITY.md](SECURITY.md)).

## Quick start

```sh
# 1. Install (macOS or Linux via Homebrew or POSIX curl|sh; see Install below)
brew install earv1/tap/riftpipe
# or: curl -fsSL https://raw.githubusercontent.com/earv1/riftpipe-cli/main/install.sh | sh

# 2. Machine A: share a folder or single file (prints an `inv1.` invite link; zero `.riftpipe*` files in ./project)
riftpipe share ./project --name project

# 3. Machine B: join with that invite link (or pass `--once` to sync once and exit)
riftpipe join 'inv1....' ./project
```

### Managing shares, invites, peers, and background services

```sh
# Share with auto-approval, custom TTL/uses, or machine-readable output (`text`, `md`, `json`)
riftpipe share ./notes.md --auto-approve --ttl 72h --uses 2 --format md

# Run a share or joiner as a background OS user service (macOS launchd / Linux systemd --user)
riftpipe share ./project --name project --service
riftpipe join 'inv1....' ./project --name laptop --service

# Inspect and stop active shares (by share ID, `--name`, or `--state-dir`)
riftpipe shares list [--json]
riftpipe shares status project [--json]
riftpipe shares stop project

# Mint, list, or revoke invite links on a running (or stopped) share
riftpipe invite add project --uses 1 --ttl 24h
riftpipe invite list project [--json]
riftpipe invite revoke <invite-id> project

# Inspect authorized peers and revoke a device (rotates the epoch key live or offline)
riftpipe peers list project [--json]
riftpipe peers revoke <device-id-or-prefix> project
```

> **Legacy 1-to-1 pipe & raw ticket commands:** Direct 1-to-1 ticketed sessions (`--pipe` editor bridges, `--memory` mode) live under `riftpipe pipe share <file|dir>` and `riftpipe pipe join <ticket> <file|dir>`. Low-level mesh/browser sync remains available via `riftpipe connect --accept ./project` and `riftpipe connect <ticket> ./project`.

## How it compares

For mature sync between your own devices, use Syncthing. To pair-edit from your editor, Teamtype is further along. To
send a file once, use croc. riftpipe's angle is one tool where text merges and binaries diff, with browser peers, an
in-memory mode and per-folder access control.

| | riftpipe | Syncthing | Teamtype | croc |
|---|---|---|---|---|
| What it's for | Live sync of a folder or a file between peers | Continuous folder sync between your own devices | Live co-editing of a folder from your editor | Sending files once, with a code |
| Two people edit the same text file | Merged character by character (eg-walker) | One side gets a `.sync-conflict` copy | Merged (Automerge CRDT) | — (one-way transfer) |
| Binary files | Block diff, last writer wins | Block-level sync | Not its focus | Whole-file transfer |
| Images | Tiles merge; live as someone draws | Conflict copy | — | Whole-file transfer |
| Editor integration | Neovim bridge; any program through a JSON-lines pipe | — (works on files) | Neovim, Emacs, VS Code, JetBrains | — |
| Browser peers | Yes (wasm) | — | — | — |
| Transport | iroh QUIC: direct when it can hole-punch, relayed otherwise | Own protocol, with discovery and relay servers | iroh | A relay server |
| Maturity | Experimental, unaudited | Mature, widely used | Active, funded | Mature |
| License | MIT OR Apache-2.0 | MPL-2.0 | AGPL-3.0 | MIT |

## Install

Prebuilt CLI binaries and the `ghcr.io/earv1/riftpipe-server` container image live in the standalone CLI repository: [`earv1/riftpipe-cli`](https://github.com/earv1/riftpipe-cli) ([Releases page](https://github.com/earv1/riftpipe-cli/releases)), with `riftpipe-<target>.tar.gz`, per-archive `.sha256`, and unified `SHA256SUMS.txt` checksums for `aarch64-apple-darwin`, `x86_64-apple-darwin`, static `x86_64-unknown-linux-musl`, and static `aarch64-unknown-linux-musl`. The binaries aren't signed.

Homebrew (macOS and Linux):

```sh
brew install earv1/tap/riftpipe
```

macOS / Linux installer (verifies SHA-256 against `SHA256SUMS.txt`, installs to `~/.local/bin` or `$RIFTPIPE_INSTALL_DIR`):

```sh
curl -fsSL https://raw.githubusercontent.com/earv1/riftpipe-cli/main/install.sh | sh
```

From source (a recent stable Rust):

```sh
cargo install --locked --git https://github.com/earv1/riftpipe-cli riftpipe-cli
```

As a Rust library (`default = ["mesh", "tree"]`; opt in to `events`, `dht`, `webrtc`, `http-server`, `ws`, `server`, `manifest` as needed):

```toml
[dependencies]
riftpipe = { git = "https://github.com/earv1/riftpipe", tag = "v0.2.0" }
```
---

## What it can do

riftpipe is a Unix-like terminal construct: it speaks tickets and pipes, not
logins and clouds. Under the hood it's an [eg-walker text
CRDT](https://github.com/josephg/diamond-types) and an rsync block-diff carried
over [iroh](https://www.iroh.computer/) QUIC (direct when it can hole-punch,
relayed only to bootstrap), each link authenticated and encrypted.

### 1. Collaborative editing in *your* editor (not a browser)
Edit the same document from two machines, char-by-char — concurrent edits never clobber each other (eg-walker does the merge; see [How each kind of file syncs](#how-each-kind-of-file-syncs)). A Neovim bridge ships in
`nvim/riftpipe.lua`; any editor can drive it because the boundary is a tiny
line-delimited JSON protocol on stdin/stdout (`--pipe`). Think serverless,
self-hosted, end-to-end-encrypted collaborative editing for code and prose.

### 2. Keep a project folder in sync across your own machines
`share`/`join` a **directory** and riftpipe syncs the whole tree, picking the
right algorithm per file from `riftpipe.toml` (see [How each kind of file syncs](#how-each-kind-of-file-syncs)).

A laptop↔desktop live mirror with no Dropbox, no cloud, no daemon account.

### 3. Share a scratch directory with a teammate, peer-to-peer
Hand someone a ticket and you're both editing the same folder over an encrypted
direct link. Nothing touches a third party; when you both quit, it's gone. Great
for a quick shared workspace, a pairing session, or moving a tree between boxes
behind different NATs.

### 4. Sync that never touches disk (`--memory`, experimental)
Hold resources in RAM instead of mirroring to files. The bytes live only in
process memory; a single `--process` file reports each resource's **size + hash**
(no contents) so you can watch what's flowing without persisting it. Useful for
ephemeral data, secrets you don't want written to disk, or a pure in-RAM pipe
between two machines.

### 5. Survive flaky links
A dropped connection doesn't end the session: the document persists, riftpipe
re-dials with backoff, and an on-connect reconciliation (compact version-vector /
block-signature exchange) heals whatever was missed. Edits made during the gap
queue up and apply on reconnect.

### 6. Drive it from scripts (headless)
The `--pipe` protocol is just JSON lines — `{"op":"insert","pos":N,"text":"…"}`
in, remote edits out. Any program (a test, a bot, a build tool) can be a peer.

### 7. Embed the sync engine in your own web app
`riftpipe-core` ships as a wasm package (`wasm-pack build`): `import { RiftDoc }`
and you have an eg-walker document — `editTo` / `delta` / `merge` / `content`,
plus `persist` / `load` to OPFS — the *same* CRDT the native CLI runs. Snapshot
in, deltas out; converge with any peer over the link of your choice.

### Planned
- Granular editor edits, per-resource memory/file choice, folder deletes.

---

## Build and run from source

Requires a recent Rust toolchain.

```sh
cargo test --workspace --all-features   # library test suite (run under deploy/ci/hermetic-net.sh; see CONTRIBUTING.md)
cargo build --release --lib             # lean library build (default features: mesh + tree)

# two-peer tmux demo: nvim + bridge, live char sync, metrics panes
./run-local.sh
```

### Single file (live collaborative edit)
```sh
riftpipe pipe share notes.md        # writes a ticket to notes.md.ticket (--print-ticket also prints it)
riftpipe pipe join <ticket> notes.md
# edit notes.md in your $EDITOR on either side; changes converge
```

### Neovim bridge (live, char-level)
```sh
RIFTPIPE_BIN=./target/release/riftpipe \
RIFTPIPE_ARGS="pipe share /path/file --pipe" \
  nvim -c 'luafile nvim/riftpipe.lua' /path/file
```

### Folder
```sh
riftpipe pipe share ./project                 # uses ./project/riftpipe.toml if present
riftpipe pipe join <ticket> ./project
```

`riftpipe.toml` (at the folder root, or pass `--manifest`) maps globs to
algorithms — see the example at the repo root:
```toml
default = "rsync-file"
[[rule]]
glob = "**/*.md"
algo = "text-crdt"
```

### Browser (wasm)
```sh
# the connection broker for browser peers (self-hosted, content-blind)
riftpipe signal --port 9000

# build the browser (wasm) package and verify it headlessly in real Chrome
cd web && wasm-pack build --target web && ./test-headless.sh
```

### Useful flags
| flag | meaning |
|------|---------|
| `--pipe` | speak the editor edit-stream protocol on stdin/stdout (for bridges) |
| `--memory` | hold resources in RAM, no disk mirror |
| `--process <path>` | write size+hash of all in-memory resources to a file |
| `--manifest <path>` | manifest location (default `<dir>/riftpipe.toml`) |
| `--metrics <path>` | write a one-line status (connection, bytes, rate) for tmux |

---

## How it works (short version)

- **Transport** — every link is an abstraction (`Link`), so the wire underneath is
  swappable and negotiated at connect time (a capability ladder: WebRTC-direct →
  iroh-direct → iroh-relay):
  - **native** — iroh QUIC: dialable tickets, NAT hole-punching, direct when it
    can, relay only to bootstrap; authenticated from the ticket secret, e2e
    encrypted.
  - **browser** — WebRTC data channels, brokered by a tiny content-blind signaling
    server (`riftpipe signal`) keyed on a connection id shared in a link; data
    flows direct after the handshake.
- **The seam** — each resource is synced by a pluggable `Syncer` (a *Strategy*):
  advertise what you have, answer "what are you missing", merge an opaque delta.
  Today's strategies are `text-crdt` (diamond-types eg-walker), `image` (tile
  last-writer-wins), `lww-record` (per-key last-writer-wins) and `wal-db` (log
  replication); `rsync-file` (rolling weak checksum + blake3 strong hash +
  token-stream diff, last-writer-wins so bidirectional reconcile converges) is
  the default for everything else.
- **Folders** — one link multiplexes many resources, each frame tagged with its
  path; unknown paths are discovered from the peer.

The full design, decisions, and trade-offs live in **[DESIGN.md](DESIGN.md)**;
status and resume notes in **[PROJECT.md](PROJECT.md)**.

## Security model

End-to-end encrypted; the secret rides in the ticket, so **anyone with the
ticket can join** — treat it like a password and share it over a trusted
channel. iroh's default relays are convenient for bootstrapping but see your
metadata; a direct connection removes them from the data path, and you can
self-host a relay for production. Details, and the honest list of what isn't protected yet: [SECURITY.md](SECURITY.md).

## Status

Experimental, `v0.2.0`, with no compatibility promise before 1.0: the wire protocol and the on-disk formats may change
in any release (see [CHANGELOG.md](CHANGELOG.md)). Contributions: [CONTRIBUTING.md](CONTRIBUTING.md).

Working and tested: the text CRDT, rsync block-diff, folder sync, in-memory mode, reconnection with catch-up, the
Neovim bridge, the browser stack (the wasm CRDT, OPFS persistence, WebRTC and iroh transports), browser↔native sync,
and the relay fallback for hostile NATs (relay-only, through a local TURN server). Not yet proven: direct NAT traversal
between two different public networks. Not yet built: insider signing ([SECURITY.md](SECURITY.md)).

[riftboard](https://github.com/earv1/riftboard), a P2P kanban built on riftpipe, now lives in its own repo.

## License

riftpipe is dual-licensed under either of

- [MIT license](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in riftpipe by you,
as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
