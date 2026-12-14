# riftpipe

**Live peer-to-peer folder sync where text merges instead of conflicting.**

> [!WARNING]
> **Experimental and unaudited.** riftpipe 0.1 is a one-person research project. Links are end-to-end encrypted,
> but nothing here has had a security audit. A ticket is a password: anyone who holds it can join. Peers that hold a
> ticket can still forge each other's edits, because insider signing isn't built yet ([SECURITY.md](SECURITY.md)).
> The wire protocol and the on-disk formats may change in any release before 1.0.

## Quick start

```sh
# 1. Install (macOS on Apple silicon shown; other builds are on the Releases page, see Install below)
curl -fsSL https://github.com/earv1/riftpipe/releases/latest/download/riftpipe-aarch64-apple-darwin.tar.gz | tar -xz && sudo install riftpipe-aarch64-apple-darwin/riftpipe /usr/local/bin/

# 2. Machine A: host a folder. It writes a ticket to ./project.ticket (--print-ticket also prints it)
riftpipe connect --accept ./project --print-ticket

# 3. Machine B: join with that ticket. *.md files merge as you both type; other files, last writer wins
mkdir -p project && riftpipe connect <ticket> ./project
```

## How it compares

For mature sync between your own devices, use Syncthing. To pair-edit from your editor, Teamtype is further along. To
send a file once, use croc. riftpipe's angle is one tool where text merges and binaries diff, with browser peers, an
in-memory mode and per-folder access control.

| | riftpipe | Syncthing | Teamtype | croc |
|---|---|---|---|---|
| What it's for | Live sync of a folder or a file between peers | Continuous folder sync between your own devices | Live co-editing of a folder from your editor | Sending files once, with a code |
| Two people edit the same text file | Merged character by character (text CRDT) | One side gets a `.sync-conflict` copy | Merged (Automerge CRDT) | — (one-way transfer) |
| Binary files | Block diff, last writer wins | Block-level sync | Not its focus | Whole-file transfer |
| Editor integration | Neovim bridge; any program through a JSON-lines pipe | — (works on files) | Neovim, Emacs, VS Code, JetBrains | — |
| Browser peers | Yes (wasm) | — | — | — |
| Transport | iroh QUIC: direct when it can hole-punch, relayed otherwise | Own protocol, with discovery and relay servers | iroh | A relay server |
| Maturity | Experimental, unaudited | Mature, widely used | Active, funded | Mature |
| License | MIT OR Apache-2.0 | MPL-2.0 | AGPL-3.0 | MIT |

## Install

Prebuilt binaries for every release are on the [Releases page](https://github.com/earv1/riftpipe/releases), as
`riftpipe-<target>.tar.gz` with a `.sha256` next to each: `aarch64-apple-darwin` (macOS, Apple silicon),
`x86_64-apple-darwin` (macOS, Intel), `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` (Linux, glibc 2.35
or newer). The binaries aren't signed.

From source (a recent stable Rust):

```sh
cargo install --locked --git https://github.com/earv1/riftpipe --tag v0.1.0 riftpipe
```
---

## What it can do

riftpipe is a Unix-like terminal construct: it speaks tickets and pipes, not
logins and clouds. Under the hood it's an [eg-walker text
CRDT](https://github.com/josephg/diamond-types) and an rsync block-diff carried
over [iroh](https://www.iroh.computer/) QUIC (direct when it can hole-punch,
relayed only to bootstrap), each link authenticated and encrypted.

### 1. Collaborative editing in *your* editor (not a browser)
Edit the same document from two machines, char-by-char, with a real CRDT doing
the merge — concurrent edits never clobber each other. A Neovim bridge ships in
`nvim/riftpipe.lua`; any editor can drive it because the boundary is a tiny
line-delimited JSON protocol on stdin/stdout (`--pipe`). Think serverless,
self-hosted, end-to-end-encrypted collaborative editing for code and prose.

### 2. Keep a project folder in sync across your own machines
`share`/`join` a **directory** and riftpipe syncs the whole tree, picking the
right algorithm per file from `riftpipe.toml`:
- text & code (`*.md`, `*.txt`, …) merge with the **text CRDT** — edit both
  sides at once, nothing is lost;
- binaries/assets sync with **rsync** block-diff — only changed blocks go over
  the wire (last-writer-wins per file).

A laptop↔desktop live mirror with no Dropbox, no cloud, no daemon account.

### 3. Share a scratch directory with a teammate, peer-to-peer
Hand someone a ticket and you're both editing the same folder over an encrypted
direct link. Nothing touches a third party; when you both quit, it's gone. Great
for a quick shared workspace, a pairing session, or moving a tree between boxes
behind different NATs.

### 4. Sync that never touches disk (`--memory`)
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

### 7. Embed the CRDT in your own web app
`riftpipe-core` ships as a wasm package (`wasm-pack build`): `import { RiftDoc }`
and you have an eg-walker document — `editTo` / `delta` / `merge` / `content`,
plus `persist` / `load` to OPFS — the *same* CRDT the native CLI runs. Snapshot
in, deltas out; converge with any peer over the link of your choice.

### Planned
- **`wal-db`** — append-only write-ahead-log replication for databases (sync
  *state* separately from a *view*, e.g. a database's authoritative rows vs. a
  materialized read-model).
- **`image`** — codec-aware tile/region merge for editing pictures live.
- Granular editor edits, per-resource memory/file choice, folder deletes.

---

## Build and run from source

Requires a recent Rust toolchain.

```sh
cargo build --release          # binary at target/release/riftpipe
# tests run under a local relay: see CONTRIBUTING.md

# offline demo (no networking)
cargo run -- text              # eg-walker text convergence

# two-peer tmux demo: nvim + bridge, live char sync, metrics panes
./run-local.sh
```

### Single file (live collaborative edit)
```sh
riftpipe share notes.md        # writes a ticket to notes.md.ticket (--print-ticket also prints it)
riftpipe join <ticket> notes.md
# edit notes.md in your $EDITOR on either side; changes converge
```

### Neovim bridge (live, char-level)
```sh
RIFTPIPE_BIN=./target/release/riftpipe \
RIFTPIPE_ARGS="share /path/file --pipe" \
  nvim -c 'luafile nvim/riftpipe.lua' /path/file
```

### Folder
```sh
riftpipe share ./project                 # uses ./project/riftpipe.toml if present
riftpipe join <ticket> ./project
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
  Today's strategies are `text-crdt` (diamond-types eg-walker) and `rsync-file`
  (rolling weak checksum + blake3 strong hash + token-stream diff, last-writer-
  wins so bidirectional reconcile converges).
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

Experimental, `v0.1.0`, with no compatibility promise before 1.0: the wire protocol and the on-disk formats may change
in any release (see [CHANGELOG.md](CHANGELOG.md)). Contributions: [CONTRIBUTING.md](CONTRIBUTING.md).

Working and tested: the text CRDT, rsync block-diff, folder sync, in-memory mode, reconnection with catch-up, the
Neovim bridge, the browser stack (the wasm CRDT, OPFS persistence, WebRTC and iroh transports), browser↔native sync,
and the relay fallback for hostile NATs (relay-only, through a local TURN server). Not yet proven: direct NAT traversal
between two different public networks. Not yet built: insider signing ([SECURITY.md](SECURITY.md)).

`projects/kanban/` is an app built on riftpipe that lives in this repo for now. It isn't part of this release, and it
will move to its own repository.

## License

riftpipe is dual-licensed under either of

- [MIT license](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option. The exception is `projects/kanban/` (riftboard), which is licensed under the
[GNU Affero General Public License v3.0 only](projects/kanban/LICENSE) (`AGPL-3.0-only`).

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in riftpipe by you,
as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
