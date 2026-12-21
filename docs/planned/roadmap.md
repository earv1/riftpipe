# Roadmap — what we want to build next

Captured from the serverless-browser + iroh work. Ordered roughly by when it makes
sense to do it, not strict priority.

## Sync protocol

1. **Event/delta sync** — *done.* Version vectors exchanged on connect
   (`hello`), then only `ops_since` deltas ship — the ops the peer actually
   lacks; a fresh peer is just an empty vector, so first-connect and reconnect
   are one code path. Lives in `core::sync`; native + browser both ride it.

2. **Make delta sync bulletproof** — *done* (one refinement parked, below).
   - ✅ Un-appliable delta (missing ancestor) → `merge` returns `false` instead of
     panicking; the receiver sends `Resync`, the sender answers with full
     self-contained state. Loop-capped (`awaiting_resync`) so a run of gapped
     deltas can't cause a resync storm. Tested in `core::sync` + `core::text`.
   - ✅ Version-vector merge is per-agent-max on both send and receive
     (`advance_peer_vv`), so a stale report can't regress what we know they hold.
   - ✅ ~~A `Resync` is only wired for **text**, not LWW files~~ — LWW state now
     rides the connect handshake: `Hello` carries the LWW inventory (`(path,
     version)` per structural file) alongside the text version vectors, and
     `apply(Hello)` replies with the cached payloads the peer lacks or is stale
     on (the same bytes cache `full_state` uses — one shared `lww_updates_for`).
     A fresh point-to-point joiner gets existing `meta.toml` with no re-touch;
     a stale peer is updated; a newer local file is never regressed (the
     receiver's `apply(Lww)` version check still gates). One round, no storms —
     a Hello never provokes another Hello, and applying an `Lww` produces no
     replies. Tested in `core::sync` (`hello_transfers_existing_lww_to_a_fresh_peer`,
     `hello_updates_stale_lww_peer`, `hello_never_clobbers_newer_local_lww`).
   - *Remaining:* if a *full* resync itself keeps failing (transport corruption),
     the doc parks rather than looping — acceptable, but a bounded retry/telemetry
     hook is the next refinement.

## Networking

3. **iroh DHT / pkarr discovery** — *done (first cut).* `connect --discovery
   n0|dht|both` (CLI) and `setDiscovery(mode, relaysCsv)` (browser; kanban reads
   `?discovery=` / `?pkarr=` or `VITE_DISCOVERY` / `VITE_PKARR_RELAYS`). `n0`
   stays the default and is byte-for-byte today's behaviour.
   - **One record per board, never per endpoint:** the record key is
     `derive_key("riftpipe board rendezvous key v1", board secret)`, so only link
     holders can find it, and nothing is published under any EndpointId (in `dht`
     mode nothing at all goes to n0 DNS — `presets::Minimal` + the default relays
     + an in-memory address lookup). Content: ≤ 6 peers `{id, ≤1 relay, ≤3 IPs, seen_ms}`,
     postcard, sealed with XChaCha20-Poly1305 under a separate
     `derive_key("riftpipe board rendezvous aead v1", secret)`, base64url in
     index-prefixed `_rp` TXT strings of a pkarr `SignedPacket` (also a valid
     BEP-44 mutable item).
   - **Any link holder signs** (shared key): resolve → merge self first → prune
     > 30 min → keep 6 → PUT everywhere, re-resolve after 3 s and retry with
     backoff if a concurrent publish clobbered us; republish every 5 min ±20% or
     on an address change (≥ 30 s apart). **Resolve** at session start and on
     the mesh's total-neighbour-loss `Rejoin` (≥ 30 s apart, backing off to
     5 min while nothing new turns up); found peers go into the address lookup
     and `join_peers` — which also makes PeerBook ids dialable in `dht` mode.
     Native `MeshAddressLookup` supplies a newly learned relay URL to an existing
     IP-only dial, without waiting for its handshake to time out. The wait ends
     when rendezvous finishes its quick resolves, the task stops, or the dial
     nears its QUIC idle timeout, so a later dial can refresh other lookup services.
   - **Backends:** pkarr relays are the primary path on both platforms (HTTP,
     defaults `pkarr.pubky.app`, `relay.pkarr.org` — DHT-backed, not n0;
     `--pkarr-relay <url>|none`). `--direct-dht` adds a best-effort native
     BitTorrent-DHT client (random UDP port, public bootstrap hosts, deny-all
     request filter, started off the async workers). It logs the number of nodes
     that acknowledged each put and retries with backoff below three.
     `riftpipe pkarr-relay` is a tiny
     in-memory relay for tests and self-hosting. No wire, ticket or
     `PROTOCOL_VERSION` change: the record is out-of-band (`RECORD_VERSION` 1,
     layout pinned by a test).
   - **Tests:** `core::rendezvous` (record, crypto, schedules), `net::rendezvous`
     + `net::pkarr_relay` + `net::dht` (local in-process DHT testnet) unit tests,
     `tests/mesh.rs` `mesh_rendezvous_*` (joiner with no bootstrap; dead ticket
     host) and `cli_dht_*` / `cli_rejects_an_unknown_discovery_mode`, web
     `rendezvous::tests` + `node_binds_in_dht_mode_without_relays`, and
     `projects/kanban/e2e/run-dht-discovery.sh` (browser A + CLI B → A leaves →
     browser C finds B with no request to `dns.iroh.link`). All of these use a
     local relay on a free port. **Real network, ignored by default:**
     `tests/rendezvous_real.rs` (both default relays round-trip; both pass CORS)
     and `tests/dht_real.rs` (public BitTorrent DHT round-trip).
   - *Remaining:* flip the default to `dht` (or `both` first) after a
     real-network soak; `share`/`join` point-to-point and the legacy browser paths
     (`iroh_link.rs`, `irohNodeId`) still bind `presets::N0`; custom/self-hosted
     iroh relays (n0 relays still see who connects when); removing our entry on
     clean shutdown; npm wrapper (`TreeSession`) discovery options.

4. **Persisted host identity** — *done.* The iroh secret key is persisted in
   localStorage, so a host keeps the same EndpointId — and the same shareable
   ticket — across reloads. `irohConnect` hosts when the URL ticket is empty *or*
   its id equals ours (a reloaded host recognizes its own link), and joins
   otherwise. Proven deterministically headless (`persisted_iroh_identity_is_stable`)
   + the two-browser `run-iroh` flow still passes. Reconnecting an *already-joined*
   peer after the host reloads or restarts: see **Live reconnection — done**, below.

5. **Multi-peer (N-writer)** — *done, as a gossip mesh.* A board is an **iroh-gossip
   topic** (= the host's EndpointId); peers broadcast `SyncMsg`s epidemically and the
   swarm routes them — no fixed hub, it self-organizes and survives peers leaving.
   The N-peer-safe origin merge (already built) converges everyone. `web/src/network/gossip/mod.rs`
   (`Mesh` + `GossipTreeSync`); the app's `irohConnect` joins the mesh. A `NeighborUp`
   catches a newcomer up with our full board. **Debug:** `riftpipe.connectedPeers()`
   (direct neighbors) and `riftpipe.routingMap()` (the gossiped `{id:[neighbors]}`
   topology). Verified `run-iroh-mesh.sh`: three browsers, all see all cards.
   *Remaining:* the topology is currently a star when everyone bootstraps off the host;
   hyparview will add cross-links over time, and gossiping more bootstrap peers would
   speed mesh healing. (LWW `full_state` catch-up landed — the Syncer caches
   structural bytes so `meta.toml` reaches new neighbors too.)

- **Live reconnection — done.** A peer that reloads, restarts, switches boards in
  its tab, or drops offline rejoins its board and both sides exchange what they
  missed, with no manual re-share.
  - *Reuse the endpoint (D1):* the page binds one `gossip::Node` per key; a board
    switch drops the old `GossipTreeSync` (stop channel → topic left) and
    re-subscribes on the same `Node`, so the key is never rebound in-tab.
  - *Backoff rejoin (D2):* `core::reconnect::Rejoin` (1 s doubling to 16 s, reset on
    any neighbor or a peer-book change, `online` ⇒ retry now) re-dials the bootstrap plus a persisted
    **PeerBook** (≤16 recently seen ids per board: `<dir>/.riftpipe-peers`,
    localStorage `riftpipe:peers:<topic>`). A native host nobody is connected to
    backs off to 5 min (its joiners dial it; `maintainer/notes/ticket-peer-idle.md` step 3); the
    native book records last-seen times and drops ids unseen for
    `RIFTPIPE_PEER_MAX_AGE_DAYS` (default 7); a native joiner keeps its endpoint
    key in `<dir>/.riftpipe-endpoint`, so its id survives restarts.
  - *Host finds its joiners (D3):* a restarted host dials its PeerBook at subscribe
    time — natively at each joiner's last-known address (relay + up to 3 IPs, kept in
    the book and seeded into the address lookup), so no n0 DNS lookup is needed — and
    every `NeighborUp` also sends a `SyncMsg::Hello`, so a one-sided reconnect still
    pulls the other side's gap edits.
  - *Swapped-connection re-Join (removed):* up to iroh-gossip 0.101 a peer that
    restarted under the same key and re-dialed within the QUIC idle timeout never
    got a NeighborUp: gossip swapped the connection in silently, and a stale
    hyparview `pending_neighbor_requests` entry suppressed the reply to its
    `Join`. A `SwapRejoin` workaround re-Joined such a neighbor. iroh-gossip 0.102
    clears the stale entry on `Join` (and ignores a `Join` to a current neighbor,
    which made the workaround a no-op), so it was removed with the 0.103 upgrade.
    `tests/mesh.rs::mesh_host_crash_restart_resyncs_gap_edits` (a SIGKILLed CLI
    host), `run-reconnect.sh` and `run-cli-host-restart.sh` cover the case.
  - *Hello replies go swarm-wide (native):* iroh-gossip sends `broadcast_neighbors`
    (Scope::Neighbors) to plumtree's EAGER peers only; lazy peers get nothing, not
    even an `IHave`. In a mesh with a cycle, plumtree prunes a fresh neighbor to lazy
    within milliseconds of NeighborUp: a duplicate of any swarm frame from the
    catch-up also arrives through a third peer. A silent connection swap keeps a
    stale lazy entry too. So a neighbors-only reply to a `Hello` (the gap edits) can
    silently miss the asker; this made `run-cli-host-restart-restricted.sh` (three
    peers) fail about 1 run in 6. The native driver now sends a `Hello`'s replies
    swarm-wide, which reaches a lazy peer via `IHave` → `Graft`. The cost: each reply
    (only the asker's diff) floods the swarm once. Both drivers reply swarm-wide.
    On iroh-gossip 0.103 both ends of an edge can hold each other lazy after a
    restart, so no neighbors-only frame crosses it in either direction, and the
    NeighborUp `Hello` itself got lost (the e2e failed 4 runs in 21). Now the
    NeighborUp `Hello` goes swarm-wide too (`neighbor_up_catchup` in both
    drivers), and so does the NeighborUp auth catch-up (trust log + epoch
    announces) on a restricted board. Anti-entropy rounds stay neighbors-only
    but escalate: after `AE_ESCALATE_AFTER` (2) rounds an unconfirmed neighbor
    left unanswered, the next round goes swarm-wide (sim:
    `lazy_isolated_peer_converges`). A Hello showing the neighbor AHEAD of us
    is no answer, and until our state next changes every round goes
    swarm-wide at a backoff capped at `AE_AHEAD_MAX_MS` (8 s): that neighbor
    may hold us lazy, so only a swarm Hello reaches it (sim:
    `one_way_lazy_pair_converges`, a pair where only one direction carries
    neighbors-only frames). The NeighborUp `full_state` stays
    neighbors-only; the `Hello` repairs it. Kept as an internal note, not
    planned to file upstream (the project is local-only):
    `docs/planned/iroh-gossip-upstream.md`.
  - *Auth state has no anti-entropy (known limit):* a `Hello` digests content
    only, so a lost trust entry or epoch announce is repaired only by a later
    NeighborUp catch-up, or by an Admin's `AuthResend` (`core::epoch`): a member
    that is authorized and wrapped into the latest epoch but still re-announces
    its join request gets the trust log + the latest epoch's announces again,
    swarm-wide, at most once per device per 30 s. The full fix is a trust/epoch
    digest in the `Hello`; not planned yet.
  - *Durable sync records (D4):* `Syncer::durable/restore` + one `DurablePath` per
    path in the never-synced `.riftpipe-sync/` (OPFS per board, natively
    `<dir>/.riftpipe-sync/<hex topic>/` — also per board, so a reused dir never
    ships another board's history), restored before the mesh starts — history,
    CRDT origins and LWW versions survive a restart; files edited while down
    become local edits on top. In the browser a merged file and its record go
    through one serialized queue, file first, so a reload can't pair a new record
    with the old file (which would author a revert of the merge).
  - *CLI host identity (D5):* `connect --accept <dir>` persists its iroh key + board
    secret in `<dir>/.riftpipe-host` (restart = same board); `--new-board` mints a
    new link. A `--restricted` host also persists its trust log + epoch
    announces (`auth.state`) and resumes; a startup `--grant` skips devices the
    log already knows; e2e `run-cli-host-restart-restricted.sh`.
  - *Status (D6):* `waiting | connected | reconnecting | offline` (`idle` with no
    session) as the `riftpipe:mesh-status` event + `meshStatus()` in the browser
    (kanban renders a pill), `[mesh] status=<s> peers=<n>` lines natively.
  - *Wire (D7):* unchanged, no `PROTOCOL_VERSION` bump; the `DurablePath` disk
    format is pinned by `durable_record_layout_is_pinned`.
  - *Tests:* `core::reconnect` + `core::sync` durable/restore
    unit tests (incl. `host_restart_then_hello_pulls_a_joiners_gap_edits`),
    `sync::tree` record tests,
    `tests/mesh.rs::mesh_host_restart_resyncs_gap_edits` and
    `mesh_host_crash_restart_resyncs_gap_edits`, wasm
    `reused_node_switches_topics_without_rebinding`, and the e2e suites
    `projects/kanban/e2e/run-reconnect.sh` (host reload + long gap, in-tab board
    switch, offline) and `run-cli-host-restart.sh` (CLI host restart, browser joiner).
  - *Known limits:* a crash/reload in the few ms between a merged file landing and
    its record landing can duplicate that one merged edit on the next start (fails
    toward duplication, never loss); no app-level heartbeat or `pagehide` →
    Disconnect, so a joiner notices a vanished host only via QUIC idle (~15–30 s)
    and the pill can read "connected" that long; the legacy WebRTC/signaling
    `connectAndSync` path has no records or reconnection;
    the npm wrapper doesn't parse `[mesh] status=` lines. Pre-existing and
    separate: the fresh joiner's `ensureSeed` `board.md` origin race. (Out-of-order
    OPFS writes of rapid merges to one file are fixed: every merged write goes
    through one serialized, latest-wins-per-path queue in `web/src/storage/opfs.rs`.)
  - *Needs real-network verification:* the host re-dialling remembered peers by id
    only (n0 pkarr publish/resolve across real NATs; else recovery waits for the
    joiner's rejoin after QUIC idle — in `--discovery dht` a PeerBook id is
    dialable only if it is in the board record), detection latency on real relays, relay-home
    stability across a CLI restart (a stale `MemoryLookup` entry leaves dialling
    to pkarr), real offline (Wi-Fi off, sleep/wake, throttled background tabs —
    Playwright's `setOffline` may not cut an established relay WebSocket), and
    peers on different relay regions / browser ↔ CLI across networks.

## Data model / DB

6. **`wal-db` — append-only WAL replication** — *done through browser peers.*
   Core (`core/src/wal.rs`: frames + deterministic Kahn linearizer) plus the
   real `Kind::WalDb` adapter (`src/file_types/wal/mod.rs`): u32-LE postcard-framed
   frames on disk (torn-tail tolerant), push = frames-since-last-push,
   reconcile via watermarks, merge rematerializes the linearized log.
   **Tree dialect (`.wal`)** — the state-vs-view split: a `*.wal` path on the tree
   sync is an append-only log; its frames are the synced state, the file holds them
   in agreed order as `@writer seq deps payload` lines (a raw line appended with
   `>>` is a local append, framed by the driver), and an app's view is folded
   locally and never synced. `core::wal` gained contiguous watermarks,
   causal-complete linearization, a deterministic equivocation rule, the line
   codec and validation; `core::sync::Syncer` the `.wal` resource kind
   (`local_wal`, `wal_observe`, watermarks in `Hello.versions`, `full_state`
   catch-up; never tombstoned). Native (`src/sync/tree.rs`: tmp+rename rewrites
   that keep unreported appends) and browser (`walAppend`/`walEntries`, OPFS
   restore frames raw lines) both speak it; `examples/db.sh` has `append`/`view`.
   The WAL has no app consumer at the moment, only `examples/db.sh` (kanban's 👍
   votes, its first consumer, were removed: the Activity log covers them).
   *Wire:* APPENDED `SyncMsg::WalFrames` (index 10), `PROTOCOL_VERSION` 7.
   *Proofs:* `core::sync::wal_sync::*` (e.g. `gapped_frames_wait_and_are_repaired_by_hello`,
   `view_is_deterministic_across_arrival_orders`), `core::wal::tests::*`,
   `anti_entropy_sim::lossy_wal_appends_converge_and_go_silent`,
   `tree::tests::{wal_merge_keeps_unreported_local_appends, restricted_board_seals_wal_frames, two_peers_converge_wal}`,
   `tests/mesh.rs::mesh_wal_appends_converge_and_catch_up_a_restarted_peer`,
   `opfs::tests::restore_syncer_frames_raw_wal_lines`,
   `tree_sync::tests::offline_wal_append_writes_raw_lines_and_lists_them`, and the
   browser↔CLI e2e `projects/kanban/e2e/run-wal.sh` (a `log.wal`; the kanban app
   only hosts the board).
   Review hardening: the Hello digest carries a per-writer prefix hash (anti-entropy
   repairs equivocations), replies are capped at `WAL_REPLY_MAX_BYTES` lowest seqs
   first (catch-ups larger than the outbound queue converge), file snapshots never
   replace a held frame, 64-bit session writer ids, and browser `.wal` merges land
   read-then-observe under a per-tab lock.
   *Known limits:* no compaction (logs, per-session writer lists and the Hello entry
   grow; each order-changing message re-encodes the whole log); a native append landing
   between the driver's re-read and its rename can be lost, and temp + rename drops
   permissions/symlinks; a retried failed write can duplicate raw lines; writer ids
   aren't bound to device ids on claimed boards (a member can forge/equivocate); two
   browser tabs appending offline at once can race; a re-ordering arrival re-folds the
   whole view; the legacy WebRTC path frames appends but has no records or
   reconnection; v6 peers don't take part (bounded anti-entropy retries). See
   `wal-db.md`.

7. ~~**DB rows as documents**~~ — *done.* Each row is an id-keyed document,
   `<table>/<id>/row.toml`, merged **per field** (a `(version, value-hash)` LWW register
   per key, shared with folder mode's `lww-record` as `riftpipe_core::record`); text
   fields are sibling `.md` files on the text CRDT; one local writer, so locking is
   moot. Core routes record paths by name (`is_record_path`, inside the structural
   channel), ships full rows as `SyncMsg::Record` (APPENDED, wire index 11, folded into
   `PROTOCOL_VERSION` 7), carries a per-row digest in `Hello`, and reuses tree
   tombstones for row deletes (`DurableKind::Record`/`RecordReborn`, 5/6). Query
   helpers: `npm/src/rows.ts` (`riftpipe/rows`, a `Table` over any file API) and
   `riftpipe query <dir> <table>`; `[[table]]` hints in `riftpipe.toml` never affect
   sync. The kanban tickets are rows (legacy `meta.toml` read + migrated on patch).
   *Proofs:* `core::sync::record_sync::*` (e.g. `record_different_fields_both_survive`,
   `record_edit_beats_concurrent_delete`, `record_durable_round_trip`),
   `core::record::tests::*`, `anti_entropy_sim::lossy_row_field_edits_converge_and_go_silent`,
   `tree::tests::{rows_merge_per_field_between_tree_peers, row_restart_keeps_stamps_and_offline_edits_restamp_one_field, row_delete_propagates_between_tree_peers}`,
   `tests/query_cli.rs`, `npm/test/rows.test.mjs`, and the per-field gap check in
   `projects/kanban/e2e/run-cli-host-restart.sh`. See DESIGN.md §17.8 (incl. known
   limits).

### Done

- **Peers of one board merge their stored trees** — peers prime their stored tree
  on connect (`opfs::prime_all`) and the sync layer unions distinct files +
  resolves a same-path file by origin (`core::sync`). Converges for N peers
  (`three_independent_trees_converge`). **Browser trees are scoped per board**
  (`.boards/<hex topic>/` in OPFS): opening another board's link no longer merges
  this browser's other board into it — that primed a *claimed* board's files into
  any board opened next, as plain Sync. Verified `run-board-isolation.sh` (was
  `run-iroh-merge.sh`): a claimed board's card never reaches another board.
  *Remaining nits:* ~~primed `meta.toml` (LWW) uses wall-clock now() so a same-card
  meta conflict is racy~~ — fixed by durable sync records (a reopened board
  restores each LWW file's version instead of re-stamping it); ~~in-tab reconnect
  from a solo host races the same-key rebind (relay re-registration)~~ — fixed by
  the reused page-lifetime `gossip::Node` (a pasted share link re-subscribes a
  topic on the same endpoint; the key is never rebound). See **Live
  reconnection — done**.

## Architecture / hygiene (from the July 2026 review + restructure)

The restructure made the native binary fully generic (verbs: `share · join ·
connect · serve · signal`; the tree-sync driver is `sync::tree`, generic
static+SSE hosting is `app::host`), and the kanban servers were then removed
entirely — the app's backend runs in the page (since "filify": TypeScript
over riftpipe's wasm file API). What remains:

8. ~~Get kanban out of the riftpipe crates entirely~~ — *done, then taken
   further ("filify the API").* `riftpipe-web` is app-generic (links, gossip,
   `opfs` helpers, `tree_sync` — `BoardSync` is now `TreeSync`, browser ALPN
   `riftpipe/tree/0`) and `riftpipe-core` is CRDT + sync protocol + wal only.
   The browser bundle is now a generic **file library**: `web/src/storage/file.rs`
   exports `readFile`/`writeFile`/`listDir` over the synced OPFS tree
   (`writeFile` persists *and* pushes, channel picked by `is_text_path`), and
   a remote merge fires a per-path `riftpipe:file-changed` CustomEvent (the
   API's `watch`). The kanban board domain — parsing/serializing `board.md`,
   `row.toml` (legacy `meta.toml`), `card.md`, comments, card positions — is plain TypeScript
   (`projects/kanban/src/board.ts` over the `fs.ts` file wrapper); the old
   kanban-specific Rust (`format.rs` + `handler.rs`, the in-browser JSON
   "server") is **deleted**. `kanban-wasm` (`projects/kanban/wasm/`) is a thin
   passthrough that links `riftpipe-web` so its exports surface from the ONE
   app bundle; `api.ts`/e2e/`pages.yml` point at `projects/kanban/wasm/pkg`.
   On-disk layout is unchanged, so a board stays portable between the browser
   and a `riftpipe connect` working copy.
9. ~~One wire protocol~~ — *done.* Folder mode adopted the core protocol:
   `core::sync::SyncMsg` gained two APPENDED variants — `StratAdvert { path,
   sv, reply }` (unifying `SYNCREQ`/`SYNCREP`) and `StratDelta { path, bytes }`
   — carrying the `SyncStrategy` seam's opaque payloads, and `sync::folder` now
   speaks postcard-encoded `SyncMsg` like tree/mesh; the bespoke
   `[path_len][path][tag]` framing is deleted. Wire-safe for deployed browsers:
   variants were appended (old peers decode-fail and skip; every driver already
   does), guarded by `core::sync::wire_compat` tests that pin all variant
   indexes and prove a legacy 4-variant decoder rejects the new ones cleanly.
   The text/LWW `Syncer` ignores strategy messages and folder sessions ignore
   tree messages — one envelope, two dialects. Moving the strategy channel
   into core is also the prerequisite for item 6's "browser peers speak WAL".
   *Follow-up (not blocking):* folder-mode text resources still ride the
   strategy channel rather than `TextDelta`; deep-merging them onto the tree
   dialect would let a folder session and a browser peer share text docs.
10. ~~`riftpipe connect` transport generalization~~ — *done, all three
    transports.* `connect <ticket>` dials native↔native over iroh (auth +
    negotiation + WebRTC upgrade); `connect --accept` mints the ticket and
    accepts; **`connect <browser-share-link>` joins the board's iroh-gossip
    mesh natively** (`sync::mesh`, speaking `core::sync::MeshMsg` — the same
    wire type `web`'s GossipTreeSync uses; proven by the `board-cli-mesh`
    e2e: headless browser hosts, CLI joins the link, bidirectional sync,
    zero servers); the connection-id/signaling path remains as fallback.
    `--metrics` on the point-to-point iroh paths; byte totals on signaling.
11. ~~Track `web/Cargo.lock` in git~~ — *done.*
12. ~~Retire the signaling deploy path~~ — *done as demotion:* labeled LEGACY
    fallback in `deploy/signal.Dockerfile`, `pages.yml` vars, and the deploy
    doc appendix; iroh is the documented default with nothing to host.
    (Actually deleting `deploy/` can happen once the `?transport=ws` bridge
    has no remaining users.)
13. ~~De-flake `capability_negotiation_over_real_iroh`~~ — *done:* the whole
    connect→auth→caps sequence retries with fresh endpoints (3 attempts);
    a failure now indicates a real problem, not relay weather.

## Smaller

14. ~~"New board" UX~~ — *done:* a confirm-guarded topbar button drops the
    persisted iroh identity + board secret (new topic ⇒ fresh share ticket and
    a fresh, empty per-board OPFS tree), clears the hash, and reloads as the
    host of an empty board. The old board's files stay in its own tree.
15. ~~Consolidate `opfs_root` helpers~~ — *done* (one `web/src/storage/opfs.rs` module).
16. ~~TypeScript-first glue (npm wrapper)~~ — *done (local package; publishing is
    **not planned** — the project is local-only).* `npm/`: zero-runtime-dependency
    TypeScript package typing the language-agnostic seams — `PipeSession`
    (the `--pipe` JSON-lines editor stream, `EditOp` typed as the wire's
    serde shape), `TreeSession` (`connect`/`connect --accept`, `SYNCED:`
    breadcrumbs as events, `ticket()` from the stderr banner), `Serve`
    (spawn + readiness probe + typed SSE `/events` client). Binary resolution:
    `$RIFTPIPE_BIN` → packaged `bin/` → enclosing cargo `target/{release,debug}`
    → `$PATH` (the esbuild model — `npm/` mirrors its layout). e2e tests spawn
    the real binary through the built `dist/` exports. Building the wrapper
    ALSO surfaced and fixed a real `serve` bug: SSE frames were padded to
    1200 bytes to defeat tiny_http's 1 KiB `BufWriter`, but the binding buffer
    is `chunked_transfer`'s 8192-byte chunk (which only emits on overflow, not
    exact fill) — events reached clients ~7 stale. Frames now pad to two
    chunks so each event's data line is forced out by its own padding.

- ~~Folder-mode dead-link detection is slow~~ (observed 2026-07-18 while
  verifying the wire unification) — *done.* Both fix candidates landed:
  `folder::session` now has a 15s recv-idle timeout
  (`folder::RECV_IDLE_TIMEOUT`) that treats silence as a dead link even when
  the transport never reports a close, and every heartbeat (5s) opens with a
  `Version` frame so an idle-but-alive, empty workspace still proves it's
  there. The WebRTC transport also now surfaces death directly: a data
  channel's close (`DataChannelEvent::OnClose`) and the peer connection reaching
  Failed/Closed both latch recv to end in `None` (link EOF), and ICE
  timeouts are tightened (disconnected 3s / failed 7s / keepalive 1s, down
  from webrtc-rs's 5s/25s/2s defaults) so a vanished direct peer is detected
  faster at the transport layer too. The transport is on webrtc-rs 0.21.3
  (tk_96205e6e, up from 0.17.3, whose DTLS/SCTP setup stalled after ICE in
  ~1/3,500 connects). Its driver sends the SCTP INIT and the channel's DCEP
  open only at its next wake, which after ICE connects is the 1 s keep-alive
  tick (webrtc-rs #986, no upstream fix yet), so the channel opened ~2.2 s
  into a connect. `net::webrtc` now wakes the driver every 5 ms from ICE
  connected until the channel opens (tk_adb7834f): over 1,000 connects on hal
  the channel opens at p50 0.30 s (was 2.26 s), ~10 ms after DTLS connects.
  A connect that still has no open channel 15 s after ICE
  connected fails, naming the ICE/DTLS/SCTP states (`CHANNEL_OPEN_DEADLINE`).
- **Folder deletes sync** — *done.* `riftpipe_core::sync::SyncMsg` gained an
  APPENDED `StratDelete { path, ids, seen }` variant (wire index 7;
  `PROTOCOL_VERSION` 3 → 4 — one bump shared with the epoch-key mesh seal —
  since a pre-bump peer silently ignores deletes and keeps the files). A
  file-backed resource that was materialized at least once and then goes missing from disk (watcher/poll scan, or a startup
  index comparison after being offline) becomes a tombstone and sends
  `StratDelete`. Delete-vs-concurrent-edit is judged by content via
  `SyncStrategy::fingerprint()` (blake3 of what a replica materializes —
  canonical bytes for `lww-record`, so formatting differences don't count as
  a conflict): a receiver deletes only if its own current fingerprint is one
  the deleter had already seen (`seen`, capped at 8, oldest first); otherwise
  the concurrent edit wins (add-wins, matching Syncthing/Dropbox) and it
  answers with a self-contained delta so the deleter resurrects the file. A
  `StratAdvert` for a tombstoned path re-asserts the delete (how an
  offline-at-delete-time peer learns on reconnect); a non-self-contained
  delta re-asserts too, at most once per heartbeat (loop guard). Re-creating
  a tombstoned path locally drops the tombstone and remembers its whole
  delete/re-create chain as `superseded` (ids + local-only `prior`), so an
  old copy of any of those deletions held by a peer is rejected even for a
  byte-identical re-creation (cost: a lagging peer's deliberate delete can be
  reverted once per chain step — fails toward keeping data). Deletion ids are deterministic
  (blake3 of path + last fingerprint + superseded ids) and independent
  deletes of one path merge their ids, so concurrent deletes followed by an
  identical restore can't lose the restored file. Tombstones + last-known live files
  persist in `<root>/.riftpipe-folder-index` (postcard, atomic write), so
  deletes made or received while offline survive a restart. The
  `sync::tree`/`sync::mesh` (browser/kanban) counterpart is the next bullet.
- **tree/mesh (browser) deletes** — *done* (`PROTOCOL_VERSION` 5 → 6). The
  core `Syncer` that `sync::tree`/`sync::mesh` and the browser/kanban ride
  gained two APPENDED `SyncMsg` variants: `Delete { path, ids, seen, origin,
  vv, version }` (index 8, a tombstone: deterministic deletion ids, blake3
  fingerprints of the deleted content, the deleted text doc's origin +
  frontier, the deleted LWW version) and `Restore { path, ids }` (index 9, "I
  re-created `path` after deletions `ids`"). A v5 peer can't decode them: it
  keeps the file and shows the version-mismatch banner.
  - *Stale-safe rule:* a live holder applies a `Delete` only if it provably
    holds nothing the deleter hadn't seen — text: same origin and no ops past
    the tombstone's `vv`, or its content fingerprint ∈ `seen`; LWW: its
    version ≤ the tombstone's, or fingerprint ∈ `seen`. Otherwise the edit
    wins and it answers with its full state. A tombstoned peer that receives
    content merges it (text with the kept doc's origin) and brings the file
    back only if it carries something the delete didn't see; else it
    re-asserts the `Delete`. Re-creating a tombstoned path locally moves the
    tombstone's id chain into `superseded` (a fresh text doc under agent
    `"{agent}~{n}"`, an LWW version past the tombstone's), and an old
    `Delete` of any of those ids draws `[Restore, full state]` instead.
  - *Catch-up:* `full_state()` ends with every tombstone's `Delete`, so the
    `NeighborUp` catch-up (neighbours only) and `Resync` carry deletes; a
    `Hello` naming a tombstoned path is answered with its `Delete`, swarm-wide
    like every reply. Anti-entropy (item 21) repairs a lost delete in both
    directions: the holder's `Hello` draws the `Delete`, and the tombstoned
    peer's `Hello` lacks the path, so the holder's full copy draws a re-assert.
    `compare_hello` is tombstone-aware; `generation` moves only on a real
    tombstone change; in the outbound queue a `Delete` coalesces per
    tombstone (`del:<path>:<first id>`) and a `Restore` is never coalesced;
    both are sheddable (a shed one is repaired by anti-entropy).
  - *Durable records:* `DurableKind` gained `Deleted { tomb, ops }` (the
    deleted text history is kept), `TextReborn` and `LwwReborn`. A record whose
    file is missing at start is an offline delete; a `Deleted` record never
    brings a file back (a file there was re-created while offline). Native
    records sit in `.riftpipe-sync/<board>/` next to `auth.state`.
  - *Detecting / applying:* native peers count a file as deleted after it is
    missing on two consecutive 1 s checks (an editor's atomic save isn't a
    delete); a remote delete removes the file (an unpushed local edit wins
    instead), prunes emptied dirs, prints `DELETED:<path>` (npm
    `TreeSession.onDeleted`), and a failed remove is retried. The browser
    file API gained `deleteFile(path)` (OPFS removal, dir pruning, dot-paths
    refused); a remote delete removes the OPFS file and fires
    `riftpipe:file-changed`. Kanban deletes for real: `tickets/<id>/` with
    `card.md` first and `row.toml` (formerly `meta.toml`) last (a card without `card.md` never
    renders; files a concurrent edit kept are listed as leftovers with a
    "Remove leftovers" button — listed only when `card.md` is tombstoned, via
    the file API's new `isDeleted(path)`, so a card still arriving is never
    offered for removal), and comments can be deleted (both confirm). A text
    delete's "seen by the deleter" check is also per agent (each tip dominated
    in the tombstone's `vv`), so a late delta short of the deleter's frontier
    never revives a file.
    Repeated delete/re-create/delete rounds: a `Delete` is overruled only if
    every id is superseded, a `Restore` drops a tombstone only if it covers
    all its ids, and re-created paths remember up to 4 earlier text
    tombstones (persisted) so a copy from before an earlier round is answered
    with that round's `Delete` (DESIGN §17.7). A peer that refuses a `Delete`
    because it holds a different doc (another origin) records that deletion
    as overruled (`superseded` + `past`), as the deleter does once the doc
    reaches it, so a returning copy of the deleted doc meets that round's
    `Delete` after the peer's doc is deleted in turn. Only a peer holding a
    live copy answers an overruled `Delete` with `Restore`; one a `Restore`
    left holding nothing keeps the tombstone instead (a content-less
    `Restore` cancelled it everywhere, leaving no copy and no tombstone). A
    remote delete burst is one `mesh.delete` history event per peer.
  - *Proofs:* `core` sync tests;
    `core/tests/anti_entropy_sim.rs::lossy_deletes_converge_and_go_silent`
    (30 % loss through shedding queues: two deletes plus a delete racing an
    edit, which wins; then a lossless run goes fully silent — no Hellos, no
    messages — for the last 300 s) and `::lossy_delete_recreate_delete_ends_deleted`
    (24 seeds, a delete/re-create/delete burst under loss ends deleted; 200/200
    with the AE they-ahead rule);
    `tests/mesh.rs::mesh_deletes_reach_live_and_restarted_peers` and
    `::mesh_lost_delete_is_repaired_by_anti_entropy`;
    `e2e/run-delete-sync.sh` (browser + browser + CLI, an offline-at-delete
    late joiner with a stale OPFS copy, a CLI on-disk delete);
    `e2e/delete-claimed.mjs` (claimed board: an authorized delete lands, a
    removed device's doesn't); `run-restricted-mesh.sh` (CLI, restricted).
  - *Known limits:* no tombstone GC (tombstones, kept deleted histories and the
    `Delete`s in every `full_state` grow); a copy re-seeded without a record
    whose content differs from every deleted fingerprint comes back;
    `superseded` isn't shared with peers that never held the tombstone; the
    legacy signaling WebRTC `TreeSync` has live deletes only (no records); a
    v5 peer keeps a deleted file, and anti-entropy re-asserts the `Delete` to
    it at its backed-off cadence (≤ one exchange per 128 s per peer pair),
    bounded and harmless; moves/renames stay delete + create; a peer that never
    held an earlier round's doc recognizes only copies at exactly that round's
    frontier, and rounds beyond the last 4 are forgotten; a re-created text
    path's record re-serializes its `past` oplogs on every save (a separate
    record would avoid it); under clock skew, two concurrent LWW deletes plus a
    re-creator that knew only one of their ids can delete the LWW re-creation
    (DESIGN §17.7).

- **Brand-new empty files sync in folder mode** — *done.* An empty file has no
  strategy change to ship, so its first observation sends `EMPTY_CONTENT` and
  marks it materialized (its delete now syncs); a peer that never had it
  creates it empty and never truncates a held file; a fresh joiner or a
  dropped link is caught up by answering a fresh-replica advert with
  `EMPTY_CONTENT` once per session; a text file typed then cleared before its
  first sync also arrives. A stale catch-up can't undo a delete: a tombstoned
  peer answers its first `EMPTY_CONTENT` per session with the delete and
  resurrects only if the peer answers `EMPTY_CONTENT` again (it re-created
  the file). Tests: `sync::folder`
  (`brand_new_empty_files_sync`, `fresh_joiner_gets_an_existing_empty_file`,
  `empty_content_never_truncates_a_held_file`,
  `text_cleared_before_first_sync_reaches_a_fresh_peer`,
  `delete_right_after_an_empty_file_syncs_sticks`,
  `stale_empty_catch_up_after_reconnect_does_not_undo_a_delete`).

- ~~Mesh messages over 4 KiB are silently lost~~ — *fixed, by chunking (no
  reload needed).* Rather than raising iroh-gossip's 4 KiB frame limit (it's
  enforced on receive too, so already-open tabs would error on bigger frames
  until reloaded), every frame stays under the default: `core::sync` gained an
  APPENDED `MeshMsg::Chunk` variant plus `encode_mesh_frames` /
  `MeshAssembler` (content-hash ids so re-broadcasts are idempotent; bounded
  slots + total cap so bogus headers can't balloon memory; nested chunks
  refused), and both drivers broadcast via frames and receive via the
  assembler. A pre-chunking peer skips the unknown variant cleanly — it just
  keeps missing big files, exactly as it always did, and never errors
  (`mesh_msg_indexes_pinned_and_legacy_peers_skip_chunks` pins this). No size
  cap anymore either (~15 MiB reassembly guard). Broadcast failures are
  logged (stderr / console.warn) instead of `let _ =`-swallowed. Verified: a
  60 KB `big.md` (≈16 chunk frames) crosses a CLI mesh byte-identical; the
  browser↔CLI `board-cli-mesh` e2e passes with chunking peers on both ends.
- ~~Mesh drivers: adopt what iroh-gossip already provides~~ — *done.* Both
  drivers source neighbors from `GossipReceiver::neighbors()` (the hand-kept
  sets are gone; the web cell is a mirror for the `connectedPeers()` debug
  accessor); the `NeighborUp` full_state catch-up uses `broadcast_neighbors()`
  (direct neighbors only — the join no longer floods the whole swarm with the
  tree); and on TOTAL neighbor loss a peer `join_peers()`s its bootstrap
  again — now with backoff, plus its remembered peers (hyparview only refills
  from its passive view; the bootstrap address is still in the MemoryLookup —
  this is the swarm half of live reconnection, proven end-to-end — see Live
  reconnection, above). `joined()`/`subscribe_and_join` deliberately NOT adopted: it
  consumes the first `NeighborUp`, which our catch-up logic depends on — the
  library's own docs point to exactly our track-the-stream pattern. Kept
  app-level by design: late-joiner catch-up (gossip is ephemeral), the
  Presence routing map (the library only knows local neighbors), author
  identity (`delivered_from` is the relay, not the author).

- **Protocol version announcements** — *done (2026-07-19).*
  `core::sync::PROTOCOL_VERSION` (v1; v0 = implicit pre-versioning) rides two
  appended variants: `SyncMsg::Version` (sent with the connect handshake on
  the tree link + folder sessions) and `MeshMsg::Version` (broadcast right
  BEFORE every `Presence`). The shared `core::sync::VersionMonitor` (no I/O,
  no clock — callers pass ms) flags a peer once when: it announces a
  different version; a second bare `Presence` arrives with no announcement;
  or the 10 s grace expires (drivers tick it — a quiet 2-peer mesh sees only
  one presence from an old host). Surfacing is library-level and
  app-agnostic: native prints one stable stderr line per peer
  (`protocol-mismatch peer=<hex> theirs=<n> ours=<n>`, parsed by the npm
  wrapper's `onProtocolMismatch`); the browser fires a
  `riftpipe:protocol-mismatch` CustomEvent on `window` + exposes
  `riftpipe.protocolStatus()`. Kanban only renders the event (a banner).
  Verified live: an old (pre-versioning) binary hosting a mesh is flagged
  `theirs=0 ours=1` by a new joiner while files still sync; two new peers
  stay quiet.
- **Text-vs-LWW classification single-sourced** — *done (2026-07-19; found by
  the kanban/library parity review).* The rule (`.md` → text CRDT, else LWW)
  now lives in `core::sync::is_text_path`, used by the native driver, the
  browser's `prime_all`, and a new unified `tree_sync::push(path, bytes)` —
  the app-facing entry (now behind the `writeFile` file API); `push_text`/`push_lww` went crate-private. Fixes a
  real divergence: kanban pushed `events/<site>.jsonl` as text-CRDT while
  the CLI and `prime_all` classified it LWW — one path, two merge semantics,
  so a CLI relay could regress event lines. Now every peer classifies
  identically (events ride LWW: one writer per site file, so whole-file
  newest-wins converges). Rest of the parity review was clean: priming,
  tickets, identity, reconnect, merge all live in the library; the TS app
  only renders.

## Security / trust — see `SECURITY.md` + `docs/security/`

> Consolidated model: [`docs/security/architecture.md`](../security/architecture.md)
> + [`docs/security/user-flows.md`](../security/user-flows.md) (LikeC4-backed).
> Read/write capability split, per-client keys + epoch-key wrapping (read
> revocation), the general-access dial (Restricted / Anyone-with-link
> Viewer/Editor), and the create / open-link / request-access / link-device /
> revoke flows.


- ~~Mesh sealing (first cut): secret-derived topic + AEAD frames~~ — *done
  (2026-07-19, `PROTOCOL_VERSION` 2).* The share ticket now carries a 32-byte
  random **secret** (`hex(postcard((secret, addr)))`, native + browser
  identical). `core::crypto`: `topic = blake3::derive_key(…, secret)` (blinds
  the rendezvous — a stranger with the host's public key, or the DHT record's
  storage nodes, can't derive the topic) and every gossip frame is AEAD-sealed with a
  domain-separated `KDF(secret)` (XChaCha20-Poly1305, random 192-bit nonce, no
  cross-peer coordination). Both mesh drivers seal on send / open on receive,
  after chunking so it composes with the 4 KiB framing. The web host persists
  `riftpipe:board_secret` so the topic is stable across reloads; "New board"
  clears it (new secret ⇒ new topic ⇒ new link — the rotation-as-revocation
  shape). Verified: a wrong-secret ticket lands on a different topic and never
  syncs; a 12 KB file syncs sealed+chunked; the browser↔CLI `board-cli-mesh`
  e2e passes end-to-end sealed.
- **Write signing + trust-log enforcement** — *mechanism shipped
  (2026-07-20, `PROTOCOL_VERSION` 3).* `core::identity` (device keys + the
  signed `TrustLog`) is now wired into the mesh: `MeshMsg::Trust` replicates
  the authorized-device set and `MeshMsg::SignedSync` carries a per-message
  Ed25519-signed write. In restricted mode the native `TreePeer` rejects
  unsigned writes and signed writes from unauthorized devices; open mode (the
  default) is unchanged, so the shipped kanban flow and browser↔CLI sync keep
  working (both APPENDED variants; browsers skipped them at first — see "Browser
  into signed boards — done", below). Enforcement is
  unit-tested at `authorize_and_apply` (authorized accepted, unauthorized/
  unsigned rejected, open-mode unsigned still applies); the wire bump is
  verified by the mesh integration test + the `board-cli-mesh` e2e (open mode
  unbroken). **Usable from the CLI:** `connect --accept <dir> --restricted
  [--grant <device-id>]…` hosts a restricted board (founder = genesis Admin,
  grants authorize writers); joiners run `connect <ticket> <dir> --restricted`;
  `device-id <dir>` prints a device's id to `--grant`. Identity persists in
  `<dir>/.device` (a dot-file, never synced). **E2E-proven over the real mesh:**
  two integration tests (`restricted_mesh_accepts_an_authorized_writer`,
  `restricted_mesh_rejects_an_unauthorized_writer`) and a real-process shell e2e
  (`run-restricted-mesh.sh`) — an authorized device's write syncs; an
  unauthorized device's write is rejected while the founder's write still
  reaches it (proving connection, not a failed link).
  Sealing stops outsiders; this stops unauthorized *writers*. See `SECURITY.md`
  §"the insider gap".
- **Read revocation + onboarding + passkey — lib backends shipped (tested,
  wasm-clean).** Everything a UX needs is now a library primitive (the app just
  renders + confirms):
  - `core::keywrap` — per-client X25519 keys + epoch-key wrapping. Content
    seals under a rotatable epoch key wrapped to each authorized client; revoke
    = rotate + wrap to the remaining. `rotation_excludes_a_removed_client`
    proves read-revocation. (The "key per client".)
  - `core::onboard` — `JoinRequest` (signed; doubles for request-to-join and
    device-linking; `encode`/`safety_code` for QR/out-of-band) + `approve()`
    → a grant + a wrapped epoch key in one admin action. E2E test: approve →
    the newcomer both writes (authorized) and reads (unwraps the epoch).
  - `core::passkey` — WebAuthn assertion verifier (ES256 + EdDSA, pure-Rust,
    no `webauthn-rs`/OpenSSL) + `challenge_of` for the device-id binding.
  **Browser into signed boards — done (2026-07-20).** `web::gossip`'s
  `GossipTreeSync` now carries the same `Auth` (identity + trust log +
  require_signed) as the native `TreePeer`: signs pushes, verifies incoming
  writes, replicates the trust log, catches neighbors up. Device identity +
  the converged trust log persist in localStorage.
  **Claim + request-to-join — done (2026-07-20).** A board is open until its
  first opener **claims** it (`lockBoard()` → becomes the immutable author,
  trust-log genesis broadcast live); everyone else can't edit (on a claimed
  board that now means no access in Restricted mode, or read-only in
  Anyone-with-link Viewer mode — see "General-access dial" below). A non-member
  **asks for access** (`requestAccess()` broadcasts a signed `JoinRequest` as
  the APPENDED `MeshMsg::Request` variant, re-announced to new neighbors so a
  late-joining owner still sees it); the author's inbox (`pendingRequests()`:
  name · device · safety code) approves with one click (`grantDevice()`), and
  the landed grant prunes the request. `deviceId()`/`authState()` round out
  the wasm surface (on `window.riftpipe`); the kanban auth bar renders the
  states (Claim board / Claimed · you can edit / view only + Ask for edit
  access). **Proven in real browsers** over the sealed mesh
  (`e2e/lock-grant.mjs`: unlocked sync → claim → view-only rejection → ask →
  inbox → approve → edit access; `shot-auth.mjs` screenshots it). Native
  peers keep the same request list (see "CLI request/approve").
  (Driving the mesh seal from epoch keys and approve delivering a wrapped
  epoch key are shipped — see "Epoch-key mesh seal" below; request/approve
  on the native CLI is "CLI request/approve" below; the WebAuthn ceremony is
  "Passkey device-linking" below.)
  **A joined device claims only once caught up — done (2026-12, tk_b5b0eccc).**
  `lockBoard()` / `claimWithPasskey()` reject ("Board still syncing…") on a board
  this session joined by a link until it has caught up with the link's host,
  or (tk_6c0785de) with any member that holds the board's full auth log and says
  so with `MeshMsg::AuthComplete`. Open: a competing claim still splits the devices
  that hear it first (one genesis, first applied wins); the tie-break is an owner
  decision on tk_b5b0eccc.
- **Epoch-key mesh seal — done (`PROTOCOL_VERSION` 4, shared with folder deletes).** `core::epoch::EpochBook`
  wires the content key into the mesh for real: on a **Restricted** board,
  `Sync`/`SignedSync` is sealed a second time under the current epoch key
  (`MeshMsg::Sealed`), identified by an 8-byte key fingerprint so two admins
  rotating at once still agree everywhere on "current." Wrapped keys travel in
  an Admin-signed `MeshMsg::Epoch`: any online Admin rotates on revoke and
  auto add-wraps a newly-granted device without one. Older epochs are kept
  for the session (content sealed under them still opens; out-of-order
  content is parked and replayed once its key arrives); a revoked device
  stays a gossip member (sees control-plane metadata, never the keys).
  **Behaviour change:** a claimed/`--restricted` board now means true
  **no-access** for an ungranted device, not "view only" — see `SECURITY.md`
  §"Restricted boards: epoch-sealed content". **Proven over the real mesh:**
  native (`restricted_mesh_revoked_device_loses_read_after_rotation`,
  `run-epoch-revoke.sh`) and browser (`epoch-revoke.mjs`,
  `run-browser-auth.sh`); live via `riftpipe revoke|grant <dir> <id>` and the
  kanban owner's members-list "Remove" button.
- **CLI request/approve — done.** `connect … --restricted [--name <text>]`
  auto-broadcasts a signed `JoinRequest` (name defaults to `cli`) and
  re-announces it every 15 s while keyless, so an Admin who comes online later
  or isn't a direct neighbor still sees it. Any restricted peer keeps a request
  list (verified, one per device, max 64, cleared on grant) and writes it, with
  the member list, to `.riftpipe-auth.json` (ids, names, roles, safety codes —
  never keys; never synced; written only when it changes, stamped with
  `pid`/`updatedAt`, and removed when the peer stops). Liveness is the
  `.riftpipe-peer.lock` advisory lock the peer holds for its session: the CLI
  warns when the state file has no holder (a crashed peer's leftover), and
  `riftpipe boards alive <dir>` is the exit-code probe.
  `riftpipe requests|members <dir> [--json]` read it; `riftpipe approve <dir> <device-id|safety-code>` goes through
  `.riftpipe-control` — the running peer requires a waiting request from that
  device, then grants it (Member) and wraps it into the current epoch. No wire
  change of its own (`MeshMsg::Request` was already pinned).
  **Proven:** `tests/mesh.rs::restricted_mesh_request_then_approve_via_control_file`,
  `run-request-approve-native.sh` (CLI↔CLI), and
  `run-request-approve-browser.sh` / `request-approve.mjs` (browser owner ←
  CLI joiner and CLI owner ← browser joiner). The npm wrapper exposes
  `requests`/`approve`/`members` and `TreeSession.onAccessRequest`.
- **Revoked-device provenance, phase 1 — done (text).** Device-bound text agents; the revoker
  snapshots and compensates a revoked device's late text edits (maintainer/plans/plan-provenance.md). Phase 2
  (per-op device signatures, all content kinds, wire v8) is a follow-up card.
- **Passkey device-linking — done (`PROTOCOL_VERSION` 5).** The owner claims
  with a passkey ("🔑 Claim with passkey", or "🔑 Add passkey" after a plain
  claim): an Admin-signed `TrustEntry::Passkey` registers the WebAuthn
  credential's public key on the trust log. Another of the owner's devices
  holding the same passkey (platform-synced, a security key, a phone) clicks
  "🔑 Link with my passkey": its assertion over
  `blake3(board, founder, device, nonce)` rides a `TrustEntry::PasskeyLink`, every
  peer verifies it offline (`core::passkey` — signature, `rpIdHash`, UP,
  type, challenge), and the device joins as an Admin with no approve click;
  an online Admin then wraps it into the epoch. The ceremony is generic
  (`web/src/security/passkey.rs`: `passkeySupported` / `claimWithPasskey` /
  `linkWithPasskey`; RP ID = page hostname, IP origins unsupported). **Proven
  in real browsers** with CDP virtual authenticators (`e2e/passkey-link.mjs`
  in `run-browser-auth.sh`). Not built: passkey revocation, attestation, the
  QR link variant, a CLI ceremony — see `SECURITY.md` §"Passkey device
  linking".
- **General-access dial — done (`PROTOCOL_VERSION` 7).** A claimed board's
  mode is one Admin-signed `TrustEntry::Access` (appended, wire index 5; the
  highest `(clock, by, nonce)` wins), and both drivers compute `mode()` from
  `core::epoch::board_mode`: Restricted (default — every pre-v7 claimed board),
  Anyone-with-link **Viewer** (content unsealed inside the link-derived frame
  seal, only members' signed writes apply, a link-holder's `Hello`/`Resync`
  answered via `Syncer::receive_untrusted_read`, view-only devices send nothing
  but read requests) or **Editor**. One write gate, `AccessMode::admit`. A mode
  change re-sends every non-view-only peer's state; entering Restricted rotates
  the epoch; rotate-on-revoke/wrap-on-grant run in every claimed mode. Set from
  the kanban **Share** dialog (General access dropdown; non-members on a Viewer
  board get a read-only board + "Ask to edit"), `connect --accept --access
  <restricted|viewer|editor>`, or live with `riftpipe access <dir> [mode]`
  (control-file verb); wasm `setBoardAccess(mode)`, `authState().access/canWrite`.
  **Proven:** `core` unit tests, `tests/mesh.rs` (`viewer_mesh_*`,
  `access_dial_transitions_gain_then_lose_link_read`),
  `run-access-dial-native.sh` (CLI↔CLI) and `run-access-dial.sh` /
  `access-dial.mjs` (browsers + CLI both ways). Not built: `--access` in the npm
  wrapper; auto-claim when picking a mode on an unclaimed board.
- **Auth & identity** — designed in [`docs/planned/auth.md`](auth.md). Built so
  far (above): device keys + signed trust log, write signing, onboarding, the
  claim/request-to-join flow, the `core::passkey` verifier and passkey
  device-linking; *not* built: Biscuit capabilities. Two planes:
  centralized *issuance* (an identity vouches for you, touched once) +
  decentralized *offline* verification (peers check a Biscuit capability
  against a root public key; data stays P2P). **Cemented identity: passkeys /
  WebAuthn** — no company, no hosting, no committed secret, verified in-core with
  pure-Rust `p256`/`ed25519-dalek`; **Google (OIDC + PKCE)** optional for
  real-account gating. Planned build order was: signing → Biscuit capabilities →
  passkey front door → membership/roles → read-key rotation; all but Biscuit
  capabilities (and Google OIDC) have shipped (above).

## Iteration 2 (added 2026-07-04)

17. **Event log** — *done, now a generic library primitive.* The per-peer
    change log lost its writer when the servers were removed; it briefly lived
    in `kanban-wasm`'s handler, was dropped with it in the "filify" change, and
    is back app-agnostic in `web/src/storage/events.rs`: each device appends to its own
    `events/<device-id>.jsonl` in the synced tree (one writer per file ⇒ zero
    merge conflicts; rides LWW per `is_text_path`), keyed by the same device
    identity that signs writes. Wasm exports `logEvent(kind, dataJson)` /
    `readEvents()` (every `events/*.jsonl`, merged + ts-sorted), and each
    append fires a `riftpipe:event` CustomEvent for live tailing. The library
    records what only it sees — `mesh.merge` (guarded against `events/*` to
    avoid a merge-about-merge loop) and `auth.claim`/`auth.request`/
    `auth.grant`; the kanban app logs its semantic events from `board.ts`
    (`card.create`/`move`/`check`/`edit`, `comment.add`) via `events.ts`.
    Verified over the real mesh (`e2e/events.mjs`). It is now rendered: the
    kanban Activity panel and per-card History, in TypeScript.
    - Growth controls: the active log rotates into `<device>.NNNNNN.jsonl`
      segments at 16 KiB (appends re-push segments rotated in the last 30 s,
      ≤ once per 5 s each, so a dropped segment push can't wipe a live peer's
      lines); one writer queue per tab; pushes are batched (500 ms trailing,
      ≤ 2 s; `mesh.merge`-only changes ride along or go out after 15 s, so a
      remote merge no longer makes every peer re-broadcast its log — 9→~5
      event pushes per board write on 5 peers, far fewer under bursts);
      `mesh.merge` is logged at most once per path per 10 s; `card.edit` is coalesced app-side, per board, and flushed
      on board switch / tab hide. Malformed lines are skipped (`readEvents`
      keeps objects; the app keeps string `ts`/`device`/`kind`).
    - Event data can't overwrite `ts`/`device`/`kind`; grant/revoke log
      `target`.
    - A rotation never archives over an existing segment: it skips numbers
      taken in OPFS, the merge write queue or the Syncer's records (riftboard
      creates its segment exclusively).
    - Sealed like content on claimed boards (`e2e/history.mjs`).
    - *Remaining:* old segments are never deleted (now buildable on
      `deleteFile`);
      sibling tabs of one profile can still race; a file moved into a live
      device's own log names (`<device>.jsonl`, `<device>.NNNNNN.jsonl`) can
      still be overwritten by that device's rotation before the move reaches
      it (tk_eae61782).
18. ~~Per-resource backing in the manifest~~ — *done.* `riftpipe.toml` rules
    take an optional `backing = "memory" | "file"` per glob (first matching
    rule wins, as for `algo`); absent, a resource inherits the run's mode, so
    `--memory` stays the global default. Any memory rule turns the `process`
    sidecar on by default; under `--memory`, files created later under a
    `backing = "file"` glob are picked up as in file mode. Tests:
    `sync::manifest` / `sync::workspace` (`rule_level_backing_*`,
    `memory_mode_picks_up_new_files_under_a_file_rule`,
    `has_memory_rule_detects_any_memory_backing`).
19. **`lww-record` strategy (resolve the sqlite orphan)** — *done.* Per-key LWW
    merge for `key = value` structural files (the kanban legacy `meta.toml` case, now `row.toml` rows — item 7:
    concurrent edits to *different* fields both survive; whole-file LWW loses
    one). Shipped as `Kind::LwwRecord` / `file_types/record/lww_record.rs`: `(version,
    value-hash)` stamps per key (rsync's LWW convention), tombstoned deletes,
    canonical sorted rematerialization. The orphaned `algo/sqlite.rs` was
    **deleted** (and rusqlite dropped): its per-cell LWW *model* is absorbed by
    lww_record, but its SQLite-bound machinery didn't fit the byte-snapshot
    `SyncStrategy` seam.
20. **Bounded resync retry + telemetry** — *done.* `Syncer` re-requests a
    failing full resync up to 2 times, then parks the path — exposed via
    `parked_paths()` (core stays no-I/O); the tree driver eprintlns once per
    newly-parked path, and any later successful merge un-parks it.
21. **Mesh anti-entropy** — *done.* Gossip delivery is best-effort, and a
    dropped broadcast used to be repaired only by the next `NeighborUp`. Now
    each mesh driver (`src/sync/mesh.rs`, `web/src/network/gossip/mod.rs`) periodically
    sends its `Hello` (version vectors + LWW inventory — the digest) to direct
    neighbors, scheduled by `core::antientropy::AntiEntropy` (Trickle-style,
    seeded jitter): 2 s doubling to 128 s; a state change (the Syncer
    `generation` moved) resets it once quiet for 1.5 s (or after 10 s of
    continuous activity); nothing is sent while nothing changed and every
    neighbor's last Hello matched ours (`Syncer::compare_hello`), and a
    neighbor that just became confirmed gets one Hello back so it can confirm
    us too; a mismatched Hello resets it at most every 8 s → 128 s, and not at
    all while our own state is still changing (two editing neighbors would
    otherwise ping-pong at the 1 s floor); ≥ 1 s between Hellos. The side
    that is ahead answers with exactly what the other lacks; the side that is
    behind answers with its own Hello. Every reply goes **swarm-wide**:
    iroh-gossip sends neighbors-only messages to plumtree-eager peers only, and
    the requester may already be lazy on the replier's side (pruned right after
    NeighborUp, or a stale one-sided entry after a same-key restart).
    - One ordered outbound queue per driver (`core::outqueue`) drained by one
      task: a message's chunk frames go out back-to-back (concurrent pushes used
      to interleave frames and evict half-built messages at receivers); a
      queued LWW update — a local push or a Hello reply — is replaced by a
      newer one for the same path; over 4 MiB the oldest content message is
      shed (auth messages and the `Version` announce never). A clean native
      shutdown flushes the queue (≤ 2 s).
    - `MeshAssembler` has 64 slots and counts evictions; an eviction, a shed
      message or gossip `Lagged` forces an anti-entropy round, at most every
      8 s → 128 s while losses keep coming.
    - A merge that adds no ops persists nothing (duplicate deltas are common
      once several neighbors answer one Hello); a failed disk write is logged
      and retried on the next message instead.
    - No wire change (`PROTOCOL_VERSION` stayed 5; the later tree/mesh deletes
      bumped it to 6); v5 peers without it still
      answer Hellos. Browser diagnostics: `meshStats()`.
    - Tree/mesh deletes (v6, the "tree/mesh (browser) deletes" bullet) ride it
      unchanged: `Hello` stays wire-identical, `compare_hello` is
      tombstone-aware (a tombstoned path they still hold counts as us ahead),
      a lost `Delete` is repaired by the holder's `Hello` drawing it, a
      `Delete` coalesces per tombstone and a `Restore` never does.
    - Tests: `core/tests/anti_entropy_sim.rs` (5 peers, 30 %/50 % loss, a
      120-op burst, lazy plumtree edges incl. a one-sided stale one, shedding
      bandwidth-limited queues, Hellos during activity, idle silence; a control
      without anti-entropy never converges);
      `tests/mesh.rs::mesh_lww_burst_converges_without_a_settle_write` (the
      receiver discards the whole burst, so only anti-entropy delivers it);
      `e2e/history.mjs` (120-append burst, no settle event; converges ~2 s
      after the burst); mesh-n pass rate via `e2e/run-repeat.sh`, 10 runs
      interleaved with a baseline at load ≤ 12: **10/10 vs 4/10** on the
      pre-history-view base (63ff42e), and **10/10 vs 10/10** after merging
      the batched event-log pushes (f849fce) — batching alone removed most of
      the contention mesh-n hit, so mesh-n no longer separates the two there.
      In every passing run `meshStats` showed 0 evictions, 0 `Lagged`, 0 shed.
    - *Follow-ups:* a compact digest (`SyncMsg::Digest`, a protocol bump) if a
      real board's Hello exceeds 16 KiB (250 paths measure ~9.5 KiB);
      anti-entropy for the trust log and epoch announces (still repaired only
      on NeighborUp, though never shed); dropping the NeighborUp `full_state`
      flood; coalescing consecutive TextDeltas per path in the queue; removing
      the event log's segment re-push (now redundant); per-peer exact version
      vectors (a frontier-tip Hello still draws FULL docs for paths that
      differ); older v5 peers don't originate anti-entropy; link-mode
      `tree::run` and WebRTC `TreeSync` (reliable streams) are untouched; no
      byte cap or expiry on `MeshAssembler`; a peer whose neighbors never
      confirm it (lazy edges, v5 peers) still sends one Hello per 64–128 s.
    - *Known limit (one-way lazy edge):* a peer that never hears its
      neighbor's neighbors-only Hellos can't see that neighbor ahead, so when
      IT is the one behind only its own backed-off rounds (up to 128 s,
      escalating every third) pull the data. In
      `one_way_lazy_pair_converges` at 30 % loss that tail decides the worst
      case: 1191 ticks (~298 s, bound 1200) over seeds 1..=200 (seed 42); the
      opposite direction, before the ahead cap, took 1357 ticks (seed 155).
22. **nvim bridge Phase 2** — *done.* Opt-in pipe protocol v2
    (`RIFTPIPE_PIPE_PROTO=2`: `hello`, atomic `seq`/`lseq` batches, `ack`-anchored
    frontend edits applied at the version the frontend saw) fixes the DESIGN §16
    snapshot race; the nvim bridge sends granular `on_bytes` ops, applies batches
    cursor-preserving, and keeps the Phase 1 snapshot fallback (DESIGN §15).
    Also fixed: every `--pipe` process shared the CRDT agent name `"pipe"`.
    - *Follow-ups:* the folder / file-mirror agent-name collision
      (`Kind::build(name)`, `TextPeer::new(file)` — same root cause);
      multi-hunk local diffs (one flush sends one span replace, so `:%s` across
      many lines can resurrect a concurrent remote delete inside the span —
      split into hunks via `vim.text.diff`, emit bottom-up); undo semantics
      (remote edits enter nvim's undo history) and peer cursors
      (`{"op":"cursor"}`); performance (O(history) checkout per op, O(rows)
      bridge work); non-UTF-8 buffers; joining into a non-empty file duplicates
      content (a seeding handshake would fix it); an npm client-side v2 state
      machine; `run-local.sh`'s stale "Save (:w)" comment; multiple buffers per
      nvim.
23. **Images + sketch** — *done* (`PROTOCOL_VERSION` 7). `core::image::TileImage`:
    PNG decoded to RGBA8 and merged as 64×64 per-tile LWW registers (Lamport
    stamps, a size register, canonical re-encode, pixel fingerprint; DESIGN
    §17.4). Folder mode: `algo = "image"` (`Kind::Image`, e.g. `**/*.png`).
    Boards: every `.png` rides the existing strategy-channel variants in the
    tree/mesh dialect (`StratDelta` = tile patch, `StratAdvert` = `ImageSv`
    digest/grid; Hello-drawn digest repair; fingerprint-judged deletes;
    `DurableKind::Image` = 5), native tree + mesh drivers and the browser
    (`readFileBytes`/`writeFileBytes`, binary-safe OPFS). Kanban: card
    attachments (upload / preview / download / delete) and a collaborative
    **sketch** per card — per-writer stroke logs `tickets/<id>/canvas/<writer>.md`
    (text CRDT, Lamport-ordered fold, erase/restore tombstones, session undo,
    live in-progress strokes, PNG export, save to the card as a tile-merged
    attachment). Tests: `core::image`, `core::sync` image tests, `file_types::binary::image`,
    folder/tree image tests, `tests/folder_image.rs`, `canvas.test.ts`, the
    browser link test; e2e `run-sketch.sh`, `run-image-merge.sh`. Limits: PNG
    only (JPEG/WebP stay whole-file), no APNG, ancillary chunks dropped, size
    caps, same-tile edits pick a winner, no v6/v7 image interop, images not in
    `compare_hello` (repair within an anti-entropy interval); sketch: no redo,
    whole-stroke eraser, one canvas per card, undo only within a page session.
24. **Generic `riftpipe boards` + sealed key stores** — *done* (branch
    `named-boards`). Each board is its own riftpipe tree, with an optional
    synced `riftpipe-board.toml` (`name = "…"`) at the root (`src/boards/`).
    - **Native board list & runner (`src/boards/`):** `riftpipe boards
      host|join|list|link|remove|run|status` manages `<config>/boards.toml`
      (0600, `<config>` = `$RIFTPIPE_CONFIG_DIR` / `$XDG_CONFIG_HOME/riftpipe` /
      `~/.config/riftpipe`), mapping local slugs to board dirs (defaulting to
      `~/boards/<slug>/`). `riftpipe boards run` syncs every listed board in one
      process (one OS thread and current-thread tokio runtime per board,
      reporting status to `boards-run.json`).
    - **Native key store (`src/security/secrets.rs`):** a device master key stored in
      macOS Keychain (`/usr/bin/security`), freedesktop Secret Service
      (`secret-tool` when a session bus is present), or an owner-only file
      `<config>/keys/master` (containers / headless; overridable via
      `RIFTPIPE_KEYSTORE=file|keychain`). Boards managed by `riftpipe boards`
      carry `.riftpipe-sealed` and seal `.riftpipe-host`, `.device`, and
      `auth.state` at rest as `rpsealed1:` (XChaCha20-Poly1305); plain
      `riftpipe connect` keeps plaintext files.
    - **Browser key store (`web/src/security/secrets.rs`):** `riftpipe-secrets`
      IndexedDB holds the device signing seed, iroh endpoint key, hosted board
      secrets, and the app's board list AES-GCM encrypted under a
      non-extractable WebCrypto key (`keys/master`), with verify-before-delete
      migration from `localStorage`.
25. **Creator-bound claims** — *done* (`v0.1.17`, `PROTOCOL_VERSION` 8, `docs/creator-bound-claims.md`).
    New boards use `BoardSecret::CreatorBound { nonce, creator }` with `v2` KDFs, `t2.` tickets,
    and `.riftpipe-host.v2`; genesis claims (`TrustEntry::BoundGenesis`) require the creator or a
    `ClaimDelegation` (`d1.` / `MeshMsg::ClaimDelegation`), with `delegate-claim`, `claim --force`,
    `acceptClaimDelegation`, and `authState().canClaim`. Legacy v1 boards stay v7-compatible.
26. **On-demand board server** — *done* (`PROTOCOL_VERSION` 9, `docs/server.md`).
    Scale-to-zero sync relay (`riftpipe server`) enrolled as a revocable `Role::Member`
    (`TrustEntry::Server`, `ServerHint` in `t2.` tickets), storing `RPB1` AEAD-encrypted
    bundles (`src/server/`) and serving 161-byte two-layer epoch-keyed head objects
    (`core::sync::head`) so converged peers skip waking the pod. Includes SSRF guards
    (`validate_server_url`, `peer_addr` IP stripping, `ALLOWED_RELAYS`), persisted `429`
    cooldowns, `InboxOverflow` propagation, CLI `riftpipe server add|status|remove`,
    browser head-check/wake client (`web/src/wake.rs`), K8s/KEDA manifests, and hermetic
    E2E + cluster soak coverage (`cli/tests/server_e2e.rs`, `deploy/k8s/soak.sh`).

## Deliberately NOT doing

- **Migrating to Pear/Holepunch** — it's a JS/Bare stack with a log+linearizer data
  model; adopting it means abandoning Rust + iroh + eg-walker, and it doesn't beat
  what we have (iroh already gives browser P2P with nothing hosted). We keep
  eg-walker for text: linearizing flattens the causal DAG the text merge needs.
