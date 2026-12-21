# riftpipe — architecture map

> What actually exists and how it fits together, at the crate/module level.
> The deep design rationale lives in `DESIGN.md`; status in `PROJECT.md`.
> (From the July 2026 code review; update when the layout shifts.)

## Repo layout

```
riftpipe/
  Cargo.toml            root library package (`riftpipe`) + workspace [core, cli], exclude [web]
  core/                 riftpipe-core — pure, wasm-safe, the single source of truth
    src/file_types/     text (eg-walker CRDT), binary/image, record (LWW), wal
    src/security/       crypto, epoch, identity, invite, keywrap, onboard,
                        passkey, provenance, ticket
    src/network/        reconnect, rendezvous, wake
    src/sync/           the tree sync protocol + antientropy, head, outqueue,
                        progress, recovery, share_mode
  src/                  the native `riftpipe` library crate (transport, storage, drivers):
    boards/             local board list (`boards.toml`), `riftpipe-board.toml`
                        name helper, `boards run` state + status report primitives
    security/           auth_store (restricted board's trust log + epochs),
                        secrets (device master key in the OS keychain /
                        `secret-tool` / 0600 file, `rpsealed1:` sealing),
                        secure (pairing: ticket + auth)
    net/                transport: Link + Sink/Source seams, iroh QUIC, WebRTC,
                        negotiate (caps ladder + NegotiatedSession/Link)
    file_types/         strategy.rs (the SyncStrategy trait + Kind, folder mode's
                        Strategy seam), backing.rs, and the algorithms: text/
                        (eg-walker, re-exports riftpipe_core::file_types::text),
                        binary/ (rsync, image), record/ (lww_record, rows —
                        `riftpipe query` read helpers), wal/
    sync/               every sync driver & Share 5/7 lifecycle: --pipe, mirror, folder,
                        tree, mesh, restricted_host, wake_client.rs, control.rs (`Command::Stop`),
                        share_registry.rs, share_format.rs, service.rs, share_session.rs,
                        share_control.rs
    monitor/            metrics + in-memory `process` sidecar
    server/             on-demand board server: storage.rs, bundle.rs, http.rs, wake_loop.rs
    app/                generic runnables: host (static + SSE), signal relay
  cli/                  `riftpipe-cli` — thin binary crate (`riftpipe`) over public `riftpipe`
                        and `riftpipe-core` APIs; generic verbs only:
                        share · join · shares · invite · peers · pipe · connect · serve · signal · query · boards · server
    src/                CLI entrypoint + `share.rs`, `invite.rs`, `boards.rs`, `server.rs`
    tests/              CLI-binary integration tests (`CARGO_BIN_EXE_riftpipe`, including `share_ux.rs`)
  web/                  riftpipe-web — app-generic wasm crate (workspace-excluded,
                        own lockfile): links, gossip mesh, OPFS, tree sync,
                        auth, sealed IndexedDB (`secrets.rs`), the file API
                        (`file.rs`), synced event log (`events.rs`), and board-server
                        head/wake client (`wake.rs`)
  # riftboard, the showcase app (SolidJS UI + board domain in TypeScript + kanban-wasm, a thin
  # passthrough linking riftpipe-web into one in-page bundle; no kanban Rust, no server), lives
  # in its own repo: https://github.com/earv1/riftboard
  nvim/                 Neovim bridge (session-local lua)
  tests/                native library integration tests (mock, real iroh, full stack)
  deploy/               fly.io signaling server (legacy/fallback transport)
  docs/                 this file, deploy guide, planned/ (proposals & decisions)
```

## Crate view

Everything that merges, resolves conflicts, or defines a wire format lives once,
in `riftpipe-core` (no I/O, no clock, no transport — compiles native and wasm).
The two platform crates only add transport + storage; the UIs only render.
See [`docs/core-boundary.md`](core-boundary.md) for the exact sans-I/O boundary audit and extraction roadmap.

```mermaid
flowchart LR
    ED["editors & scripts<br/>(stdio JSON)"] --> CLI
    UI["SolidJS board UI + board.ts<br/>(static bundle — no server;<br/>board domain in TypeScript)"] --> APP
    APP["kanban-wasm (wasm)<br/>riftboard's wasm/ (github.com/earv1/riftboard) — thin passthrough,<br/>links riftpipe-web into one bundle"] --> WEB
    CLI["riftpipe-cli (binary)<br/>cli/ — thin CLI verbs & formatting<br/>over public riftpipe APIs"] --> LIB
    CLI --> CORE
    LIB["riftpipe (native lib)<br/>src/ — iroh/WebRTC, folder & tree sync,<br/>boards state, server, host/signal"]
    WEB["riftpipe-web (wasm)<br/>web/ — file API, OPFS, iroh relay,<br/>gossip mesh, per-file tree sync, event log"]
    LIB <-. "iroh QUIC · WebRTC" .-> WEB
    LIB --> CORE
    WEB --> CORE
    CORE["riftpipe-core (pure)<br/>eg-walker CRDT · sync protocol ·<br/>WAL frames · crypto/identity/keywrap · wake/head"]
```

## Native layers (src/)

Strictly one-directional; each layer only sees the seam below it. The `monitor/`
sidecars (byte counters, in-memory resource report) and `security/` (pairing,
persisted auth state, secrets at rest) are omitted — they hang off these layers
without affecting the shape.

```mermaid
flowchart TB
    APP["app/ — generic runnables<br/>host (static dir + SSE change events, `serve`) · signal relay"]
    SYNC["sync/ — every sync driver<br/>pipe (--pipe) · folder (multi-algo) · tree (core protocol, `connect`) · mirror<br/>uses file_types/"]
    FT["file_types/ — strategy: SyncStrategy + Kind → text, binary (rsync, image), record, wal · backing"]
    NET["net/ — transport only<br/>Link + Sink/Source traits · iroh QUIC · WebRTC · negotiate"]
    CORE["riftpipe-core"]
    APP --> SYNC
    SYNC --> FT
    SYNC --> NET
    SYNC --> CORE
    FT --> CORE
```

Why the seams hold:

- **`net` exposes two traits and nothing leaks up.** `Link` (whole channel) and
  `Sink`/`Source` (split halves) are the only things the layers above name;
  `net::negotiate::negotiate_session_halves` performs the caps exchange +
  optional WebRTC upgrade and hands back boxed halves, so `sync` never sees a
  concrete transport type.
- **`sync` is the single home for drivers.** `pipe`/`folder` speak the native
  wire formats; `tree` speaks `riftpipe_core::sync` (the browser protocol) so
  native and browser peers interoperate on any file tree. Folder mode now
  rides the same `SyncMsg` envelope too (strategy-channel variants), so there
  is one wire protocol with two dialects.
- **`app` is generic.** `host` serves a static dir + SSE change events (the
  `serve` verb, also consumable as a library); `signal` relays SDP blobs.
  `connect` dials a link and hands the halves to `sync::tree::run`. No app
  nouns anywhere in the binary.

## The two flagship data paths

**1. Editor collaboration (`--pipe`)** — one peer's view, in three focused
diagrams: how a link comes up (and comes back), what flows over it, and the
tiny contract an editor signs. Drawn from the `pipe share` side; `pipe join` is the
mirror image (decodes the ticket and dials instead of accepting).

### 1a. Connection & reconnection (riftpipe ↔ riftpipe)

```mermaid
sequenceDiagram
    autonumber
    participant P as riftpipe (this machine)
    participant R as remote peer

    Note over P: riftpipe pipe share ./file --pipe<br/>bind iroh endpoint · write ticket = (endpoint address, 256-bit secret) to ./file.ticket
    R-->>P: QUIC connect — dials the EndpointId (an ed25519 pubkey, no MITM)<br/>relay bootstrap → hole-punched direct when possible · TLS 1.3 end-to-end
    P->>R: fresh 16-byte nonce
    R->>P: their nonce · BLAKE3(secret ‖ my nonce)
    P->>R: BLAKE3(secret ‖ their nonce) — mutual proof of the ticket secret, replay-safe
    P->>R: CAPS v1 — transport ladder [webrtc-direct > iroh-direct > iroh-relay] + tie-break
    R->>P: CAPS — both independently pick the highest shared rung · tie-break names the offerer
    alt negotiated webrtc-direct
        P->>R: SDP offer/answer (non-trickle), brokered over the iroh link
        Note over P,R: DataChannel opens → data plane = WebRTC<br/>iroh link stays alive as control/fallback + keepalive
    else caps fail or upgrade error
        Note over P,R: transparent fallback — data plane stays iroh QUIC
    end
    Note over P: link split into Sink/Source halves — the session is transport-blind<br/>optional --metrics sidecar starts (byte counters, connection kind)
    P->>R: SYNC — my version vector (on-connect reconciliation)
    R->>P: DELTA — exactly the ops I missed while apart
    Note over P,R: …live session runs (diagram 1b)…
    opt link drops (QUIC keep-alive 2 s / idle 6 s detects it fast)
        R--xP: recv fails → session returns LinkClosed (never a hard error)
        Note over P: document + stdin/stdout persist · edits typed now queue
        P->>R: re-dial with backoff (200 ms, ×2, capped 5 s) → re-auth → re-negotiate
        Note over P,R: the same on-connect SYNC heals whatever either side missed —<br/>first connect and reconnect are one code path
    end
```

### 1b. Sending data (riftpipe ↔ riftpipe)

```mermaid
sequenceDiagram
    autonumber
    participant P as riftpipe (this machine)
    participant R as remote peer

    Note over P,R: authenticated link up (diagram 1a) · every frame E2E-encrypted<br/>one select! loop over frontend · link · timers — idle = fully silent
    Note over P: a local edit arrives from the frontend (diagram 1c)<br/>Myers-diff vs doc → eg-walker ops · ENCODE_PATCH:<br/>the delta carries only the change, never the whole doc
    P->>R: DELTA — the patch
    R->>P: DELTA — their concurrent edit
    Note over P: CRDT merge — order-independent · concurrent edits<br/>interleave, never clobber · minimal ops go to the frontend
    Note over P,R: reconciliation — belt and braces over the event stream<br/>triggered 500 ms after edits settle, and every 5 s heartbeat
    P->>R: SYNC — my version vector
    R->>P: DELTA — precisely the ops I lack (nothing if caught up)
    R->>P: SYNC — their version vector
    P->>R: DELTA — precisely the ops they lack
```

### 1c. The pipe protocol (editor → riftpipe)

The editor side is deliberately trivial — riftpipe does all the thinking. Any
program that can print JSON lines is a peer: the nvim bridge, a script, a bot.

```mermaid
sequenceDiagram
    autonumber
    participant E as editor (any frontend)
    participant P as riftpipe --pipe

    Note over E,P: nvim: riftpipe.lua spawns P and bridges the buffer to P's stdio
    Note over E: the frontend is dumb on purpose (~130 lines of lua) —<br/>no diff, no versions, no network, no CRDT
    E->>P: {"op":"snapshot","text":…} — the WHOLE buffer, on every change
    Note over P: P does everything — diff · CRDT · versions ·<br/>encryption · transport · reconnection (diagrams 1a/1b)
    P->>E: {"op":"insert","pos":N,"text":…} · {"op":"delete","pos":N,"len":M}<br/>minimal ops for exactly what the remote changed
    Note over E: apply ops surgically (nvim_buf_set_text — cursor/undo survive)<br/>suppress the resulting change-event echo
    Note over E,P: that's the whole contract: dump the buffer · apply small ops · don't echo<br/>editor quits → stdin EOF → P flushes the last delta and exits
```

**2. Browser kanban (serverless)** — browser ↔ browser over the gossip mesh:
the UI calls the board domain in riftboard's [`src/board.ts`](https://github.com/earv1/riftboard/blob/HEAD/src/board.ts) (TypeScript),
which reads/writes plain files through `fs.ts` — a thin wrapper over
riftpipe-web's generic file API (`readFile`/`writeFile`/`listDir`/`deleteFile`,
over OPFS). Every `writeFile` is pushed through `core::sync::Syncer`
(`card.md` → text-CRDT event, `row.toml` → per-field record) and broadcast on the
iroh-gossip topic; receiving peers merge, land files back into OPFS, and fire a
per-path `riftpipe:file-changed` event that `fs.ts`'s `watch` turns into a
re-read. A `deleteFile` pushes a `Delete` tombstone the same way; a remote
delete removes the OPFS file (pruning emptied dirs) and fires the same
`riftpipe:file-changed` event. New neighbors are caught up with `full_state()`
(tombstones included) on `NeighborUp`. A native peer joins the same board with
the generic `riftpipe connect`, whose `sync::tree`/`sync::mesh` drivers speak
the identical protocol against a real directory (a remote delete removes the
file and prints `DELETED:<path>`) — neither the binary nor the wasm library
knows it's a kanban board.

## One bridge pattern, two dialects (vim vs wasm)

The native editor path and the browser path are the **same four layers**: a
dumb frontend, a thin glue file, the riftpipe engine owning everything hard,
and files as truth. The only real difference is the wire dialect the glue
speaks — JSON lines on stdio for the terminal world, a small file API
(read/write/list a path, watch for changes) for the web — because each is what
that world's developers already know. The frontend never sees a CRDT, a
version vector, or a socket in either column.

```mermaid
flowchart TB
    subgraph NATIVE["native — the vim path"]
        direction TB
        NV["nvim — dumb frontend<br/>(edits a buffer, nothing else)"]
        NB["riftpipe.lua — thin glue, ~130 lines<br/>(dump buffer · apply small ops · don't echo)"]
        NP["riftpipe --pipe — the engine<br/>diff · CRDT · versions · encrypt · reconnect"]
        NF[("files on disk")]
        NV --- NB
        NB -->|"JSON lines on stdio<br/>(document ops)"| NP
        NP --- NF
    end
    subgraph BROWSER["browser — the wasm path"]
        direction TB
        WU["SolidJS UI — dumb frontend<br/>(renders state, nothing else)"]
        WA["board.ts + fs.ts — thin glue<br/>(board domain ↔ plain files)"]
        WW["riftpipe-web wasm — the engine, in-page<br/>same Syncer · CRDT · gossip · persistence"]
        WF[("OPFS files")]
        WU --- WA
        WA -->|"file API<br/>(readFile · writeFile · listDir · file-changed)"| WW
        WW --- WF
    end
    NP <-->|"one wire protocol — iroh QUIC · WebRTC · gossip"| WW
    CORE["riftpipe-core — literally the same crate on both sides<br/>eg-walker CRDT · sync protocol · file format"]
    NP --> CORE
    WW --> CORE
```

Layer-by-layer, the correspondence is exact:

| concept              | vim path                          | wasm path                          |
|----------------------|-----------------------------------|------------------------------------|
| dumb frontend        | nvim buffer                       | SolidJS store/UI                   |
| thin glue            | `nvim/riftpipe.lua`               | riftboard's [`src/{board,fs}.ts`](https://github.com/earv1/riftboard) |
| glue's dialect       | JSON lines on stdio (document ops)| file API (read/write/list + watch) |
| the engine           | `riftpipe --pipe` process         | `riftpipe-web` wasm in the page    |
| where files live     | the real filesystem               | OPFS (the browser's private fs)    |
| merge/versions/wire  | `riftpipe-core`                   | `riftpipe-core` (same crate)       |

The dialects sit at slightly different altitudes: an editor's natural unit is
*document edits*, so the pipe carries ops against one text; the web glue works
in *whole files*, so the app's TypeScript maps cards and comments onto paths
(`board.md`, `tickets/<id>/{card.md,row.toml}`, `comments/*.md`) and the
engine decomposes each write into per-file CRDT/LWW/per-field-record sync underneath — the same
layout a native `riftpipe connect` working copy shows as real files.

## Mesh reconnection

A board's peers (browser tabs and `riftpipe connect` CLIs) share one
iroh-gossip topic. When one of them reloads or restarts, it comes back as the
*same* peer on the *same* board: its key and board secret persist (localStorage,
or `<dir>/.riftpipe-host.v2` for creator-bound boards / `<dir>/.riftpipe-host`
for legacy boards; a CLI joiner's key in `<dir>/.riftpipe-endpoint`), and its per-path sync history persists in the
never-synced `.riftpipe-sync/` dir and is restored before the mesh starts. A
restricted (or claimed) peer likewise restores its trust log and verified epoch announces
(`auth.state`) first, so a revoked device stays revoked. A swarm-wide `Hello` on
every `NeighborUp` makes a one-sided reconnect pull what the other side has and
we lack. A neighbor that re-dials us after a same-key restart is swapped in
silently by iroh-gossip (no NeighborDown/Up on our side); the restarted side's
`Join` is answered (iroh-gossip ≥ 0.102), so it gets its NeighborUp and sends
that `Hello`. A host nobody is connected to backs off its re-dials to 5 min (its
joiners re-dial it every ≤16 s), and the native peer book drops ids unseen for 7
days. The native book also keeps each direct neighbor's last-known address (relay
+ up to 3 IPs) and seeds the endpoint's address lookup from it on start and on
each re-dial: a restarted host binds a new port, so its joiners' memory of it is
stale, but it reaches them at their remembered addresses without n0 DNS. Policy (backoff, peer book, link state) lives in `core::reconnect`;
both drivers (`src/sync/mesh.rs`, `web/src/network/gossip/mod.rs`) apply it.

**Anti-entropy.** Between reconnects, any broadcast gossip drops is repaired
by periodic `Hello`s to direct neighbors (`core::antientropy`: jittered, 2 s
backing off to 128 s, reset by local changes and mismatched Hellos, silent
once every neighbor's Hello matches ours). A peer that is ahead replies with
exactly what the requester lacks — swarm-wide, because iroh-gossip sends
neighbors-only messages to plumtree-eager peers only and the requester may be
lazy on the replier's side. All sends go through one ordered outbound queue
(`core::outqueue`), so a chunked message's frames stay contiguous; gossip
`Lagged`, an evicted partial message or a shed queued message force a round.

```mermaid
sequenceDiagram
    autonumber
    participant J as joiner J
    participant H as host H

    Note over J,H: synced on the board's topic · each side's PeerBook notes the other
    Note over H: H reloads / restarts — J keeps editing (gap edits)
    Note over H: restore the Syncer from .riftpipe-sync records<br/>(same CRDT history + LWW versions) · same key ⇒ same EndpointId · same secret ⇒ same topic
    H->>J: subscribe with its PeerBook ⇒ dial J at its remembered address
    Note over J: gossip silently swaps in H's new connection<br/>(no NeighborDown/Up on J)
    J->>H: Neighbor (reply to H's Join) ⇒ NeighborUp on H
    H->>J: Hello, swarm-wide (version vectors + LWW inventory) + full_state
    J->>H: reply to the Hello — exactly the gap ops / newer LWW files H lacks
    alt H never reaches J (J noticed the loss first)
        Note over J: NeighborDown ⇒ status reconnecting<br/>backoff rejoin to bootstrap + PeerBook (1 s, ×2, capped 16 s)
        J->>H: re-join ⇒ NeighborUp on both sides
        J->>H: Hello + full_state (H sends its own too)
        H->>J: each side replies with what the other lacks
    end
    Note over J,H: converged · status connected on both sides
```

## Discovery

How a peer finds the board's other peers, beyond the ticket's host address and
gossip's own address exchange inside a swarm: `connect --discovery n0|dht|both`
(browser `setDiscovery`). Record format, crypto and pacing live in
`core::rendezvous`; the drivers are `src/net/rendezvous.rs` (native, + the
BitTorrent-DHT backend in `src/net/dht.rs`) and `web/src/network/rendezvous.rs`.

| Mode | Endpoint | n0 DNS | Board record |
|---|---|---|---|
| `n0` (default) | `presets::N0` | publishes our id → relay/IP; resolves ids | — |
| `dht` | `presets::Minimal` + default relays + `MemoryLookup` | nothing | pkarr relays (+ opt-in client-only BitTorrent DHT natively, `--direct-dht`) |
| `both` | `presets::N0` | as `n0` | as `dht` |

The record is one per board, keyed by `derive_key(…, board secret)` and sealed
under another derived key, so only link holders can find or read it. Every
member signs with the shared key.

The pkarr HTTP relays are the primary path. `--direct-dht` adds a best-effort
path: on lossy UDP networks too few nodes may store the record for a reader to
find it. Native peers log `stored_at` on each direct publish and retry with
backoff when fewer than three nodes acknowledge it, without requiring the
relays to wait for a successful DHT write. Keep the relays enabled for
reliable discovery.

```mermaid
sequenceDiagram
    autonumber
    participant P as peer P (dht mode)
    participant R as pkarr relay / BitTorrent DHT
    participant L as P's MemoryLookup
    participant G as P's gossip topic
    participant Q as peer Q

    Note over P: join the board — Rendezvous::spawn
    P->>R: GET board key (resolve)
    R-->>P: sealed record — Q's id, relay, IPs
    P->>L: add_endpoint_info(Q's address)
    P->>G: join_peers([Q])
    G->>Q: dial Q via the seeded address
    Note over P: first tick, then every ~5 min, on an address change, or at once on P's first relay URL
    P->>R: GET, merge self first, prune > 30 min, keep 6, seal, PUT
    P->>R: GET again after 3 s — our entry gone means clobbered, so retry with backoff
    Note over P,G: total neighbor loss (Rejoin due) ⇒ want_peers ⇒ resolve again (≥ 30 s apart)
    Note over P,R: record lists no peer with a relay URL ⇒ resolve again after 2, 5, 10 s
```

## Multi-board & key stores

Each board is its own riftpipe tree (with `riftpipe-board.toml` holding the
synced name at the root). Every device keeps a local, never-synced board list
and a key store that seals board and device secrets at rest:

- **Browser:** `riftpipe-secrets` (IndexedDB, `web/src/security/secrets.rs`) encrypts the
  board list and device/iroh/board secrets under a non-extractable WebCrypto
  AES-GCM key; OPFS holds each board under `.boards/<topic>/`. One tab runs one
  live gossip session at a time (the switcher reconnects); the All view reads
  the other boards' OPFS copies read-only.
- **Native:** `riftpipe boards` (`src/boards/`) manages
  `~/.config/riftpipe/boards.toml` (0600) and syncs every listed board in one
  `riftpipe boards run` process (one OS thread per board). Secrets in
  `boards`-managed dirs are sealed at rest (`rpsealed1:`, `src/security/secrets.rs`)
  under a device master key in the OS keychain, `secret-tool`, or
  `<config>/keys/master`.

Diagram generated from [`likec4/riftboard.likec4`](../likec4/riftboard.likec4):

![riftboard architecture](diagrams/riftboard_architecture.png)

## Known seams & wrinkles

Fixed in the July 2026 restructure + review series:

- ~~Two unrelated types named `Syncer`~~ — folder mode's trait is now
  `SyncStrategy` (`file_types/strategy.rs`); `Syncer` unambiguously means the
  `riftpipe_core::sync` protocol.
- ~~`sync` knew concrete transports~~ — the `Sink`/`Source` halves traits and
  `negotiate_session_halves` moved into `net`; drivers are transport-blind. The
  binary's duplicate negotiation orchestration is gone (`NegotiatedSession` /
  `negotiate_link`, one policy).
- ~~`net` depended on the CRDT~~ — `sync_full` moved from `net/link.rs` to `sync/`.
- ~~Kanban code in the binary~~ — the sync driver is the app-neutral
  `sync::tree` behind `riftpipe connect`; static hosting is generic
  `app::host`; verbs are all generic. The kanban servers themselves (Deno
  reference, then a brief `kanban-server` crate) were subsequently **removed
  entirely** — the app's backend runs in the page (TypeScript over the wasm
  file API, since the "filify" change deleted `kanban-wasm`'s Rust handler).
- ~~Board-sync correctness debt~~ — dotfile leak (`.site`) fixed both
  directions; guard-across-await + triple Arc/Mutex replaced by one select!
  loop with caller-owned `TreePeer`; unbounded echo map → blake3 `seen`;
  watcher failure degrades to poll; first mock-halves tests.

Since fixed in later passes: `connect` speaks all three transports (native
iroh ticket + `--accept`, a **browser share link** via the iroh-gossip mesh —
`core::sync::MeshMsg`, one wire type for `sync::mesh` and `web`'s
`GossipTreeSync`, proven by the `board-cli-mesh` e2e — and the signaling
room fallback); the sqlite orphan became `Kind::LwwRecord` (sqlite.rs
deleted); `web/Cargo.lock` is tracked.

Since then: the wire protocols were unified — folder mode's bespoke framing is
gone; it speaks postcard-encoded `core::sync::SyncMsg` via the appended
strategy-channel variants (`StratAdvert`/`StratDelta`), wire-compatible with
deployed peers (old peers skip unknown variants; guarded by `wire_compat`
tests in `core::sync`).

Since the protocol + security series (`docs/planned/roadmap.md` §Security):
the browser bundle is a generic **file library** (`web/src/storage/file.rs`:
`readFile`/`writeFile`/`listDir`, per-path `riftpipe:file-changed` events)
plus a synced per-device **event log** (`web/src/storage/events.rs`: `logEvent`/
`readEvents`, `events/<device-id>.jsonl`, `riftpipe:event`); `kanban-wasm`
carries no Rust of its own. Mesh frames are AEAD-sealed under the ticket
secret (with `t2.` creator-bound tickets deriving separate `v2` topic/AEAD/rendezvous
keys from `BoardSecret::CreatorBound`), and writes on a claimed board are signed
and checked against the replicated trust log (claim via `BoundGenesis` or
`ClaimDelegation` / request-to-join / approve via `MeshMsg::Trust` and
`MeshMsg::Request`) — see `docs/security/` and `SECURITY.md`.

Still open (tracked in `docs/planned/roadmap.md` §Architecture / hygiene):

- **Two deploy stories** — Pages ships the iroh app; `deploy/` + workflow vars
  still treat the signaling server as first-class. (The kanban servers
  themselves are gone — the app's backend runs in the page.)
