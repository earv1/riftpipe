# Draft upstream issue: iroh-gossip — a peer that restarts under the same key

Originally written against `iroh-gossip` 0.101.0 (`src/net.rs`,
`src/proto/hyparview.rs`, `src/proto/plumtree.rs`). Rechecked against 0.103.0
(see [Status in 0.103.0](#status-in-01030)). The workaround for problem 1
(`core::reconnect::SwapRejoin`) was removed after the upgrade; the one for
problem 2 lives in the mesh drivers' scopes (`src/sync/tree.rs` `Outbound`,
`neighbor_up_catchup` in `src/sync/mesh.rs` and `web/src/network/gossip/mod.rs`,
`core::antientropy::AE_ESCALATE_AFTER`).

## Status in 0.103.0

| Problem | 0.103.0 | Our workaround |
|---|---|---|
| 1. stale `pending_neighbor_requests` silences the reply to a restarted peer's `Join` | **fixed** (since 0.102.0) | `SwapRejoin` — was a no-op, removed |
| 2. `Scope::Neighbors` skips lazy peers; fresh neighbors are pruned to lazy | **not fixed** | `Hello` replies, the NeighborUp `Hello` and escalated anti-entropy rounds go swarm-wide |
| the connection swap itself is silent (no `NeighborDown`/`NeighborUp`) | unchanged | — |

### Problem 1: fixed

- `hyparview::State::on_join` now drops any pending neighbor request to the
  joining peer before it answers, with a comment that names our case: the peer
  "is joining, usually after a restart, so it has no memory of a request we sent
  it before". Unit test `join_from_a_held_neighbor_is_answered`. Every `Neighbor`
  sent also arms its timeout now (`neighbor_request_schedules_a_timeout`), so no
  entry stays forever. The same code is in 0.102.0.
- The restarted peer's `Join` therefore gets its `Neighbor` reply, and the
  restarted peer emits `NeighborUp` and runs its catch-up. The peer that kept it
  still emits no event (it never left that peer's active view).
- `SwapRejoin` no longer does anything: `handle_join` now returns early for a peer
  that is already in the active view ("join: already a neighbor", from
  "Retry a lost Join once, and skip a Join to a neighbor", #217). Our re-Join of
  the restarted neighbor is dropped there, so it sends nothing. It is harmless,
  but the `[mesh] neighbor … re-dialed us (restarted) — re-joining it` line no
  longer describes what happens.
- The swap is still silent. `net::peers::PeerState::handle_connection` lets an
  accepted connection take over as the writer ("An accepted one always takes
  over"). When the old connection ends, `connection_finished` sees that it is no
  longer the writer and reports `Finished::Quiet`, so the topic gets no
  `PeerDisconnected`, and no `NeighborDown`/`NeighborUp` follows.

### Problem 2: not fixed

- `plumtree::State::broadcast` still calls only `eager_push` for
  `Scope::Neighbors`: lazy peers get nothing, not even an `IHave`.
- `on_gossip` still moves the sender of a duplicate to lazy and sends it a
  `Prune` (now only for a sender that is a current peer, `from_peer`). So a fresh
  neighbor still turns lazy within milliseconds in a mesh with a cycle. The
  changes in 0.102/0.103 (grafted peers kept more stable, re-announcing dropped
  pushes) only touch swarm-scoped messages.
- A silently swapped peer still keeps its old eager/lazy state, because
  `on_neighbor_up` (`add_eager`) runs only on `NeighborUp`.
- The public API still has no direct send to one neighbor.

### E2e evidence on 0.103.0

Each workaround was turned off in a scratch build (an env guard on the native
driver, a compile-time guard in the web driver) and the repro was run against
the same build with it on. Every run started at a 1-minute load of 12 or less.
The repro is `projects/kanban/e2e/run-cli-host-restart-restricted.sh`.

| Build | Hello replies | Passed |
|---|---|---|
| 0.103.0 | neighbors-only (workaround off) | 11/14 |
| 0.103.0 | swarm-wide (workaround on) | 22/27 |
| 0.101.0 (`main`) | swarm-wide (workaround on) | 20/20 |
| 0.103.0 + swarm-wide NeighborUp `Hello` / auth catch-up, AE escalation | swarm-wide | 20/20 |

Every failure was the same: the restarted host never pulled the member's gap
edit.

- With the workaround off, the member received the restarted host's `Hello`
  (five times, `Neighbors` scope) and produced its reply each time. The host
  received nothing from the member. This is problem 2 as described below.
- With the workaround on, traces of each delivery show a new case. After the
  restart the host and the member each hold the other as **lazy**: the host
  gets `NeighborUp` for the member, then prunes it on the first duplicate that
  arrives through the third peer, and the member never re-adds the host (the
  swap is silent, so its stale lazy entry stays). From then on no
  `Neighbors`-scoped frame crosses that edge in either direction. The host's
  catch-up `Hello` never reaches the member, so there is no reply to send
  swarm-wide, and the periodic anti-entropy `Hello`s are lost the same way.
  Swarm frames still cross, through the third peer or `IHave` → `Graft`.
- The member logged `join: already a neighbor` (iroh-gossip debug) for its
  `SwapRejoin` re-Join, which confirms that the re-Join is dropped.

Why 0.101 passed: on 0.101 the restarted host got `NeighborUp` for the member
only from the member's `SwapRejoin` Join, half a second later. That is our
guess, not a traced cause. The lazy-lazy edge can form on 0.101 too.

### What to do with the workarounds

- `SwapRejoin`: removed (core, `src/sync/mesh.rs`, `web/src/network/gossip/mod.rs`, and the
  `GossipAccept` wrappers that only fed it). Problem 1 is fixed upstream, and
  the workaround could not fire any more. With it disabled, `run-reconnect.sh`
  (host reload) and `run-cli-host-restart.sh` passed 9/10 and 5/5 (the one failure, a host-reload event log that did not converge in 60 s, is unrelated: the re-Join it would have sent is dropped as "already a neighbor"; with `SwapRejoin` still in, run-reconnect.sh passed 5/5).
- Swarm-wide replies to a `Hello`: keep them until upstream fixes problem 2.
- Done: the catch-up `Hello` sent on `NeighborUp` goes swarm-wide as well (on
  a lazy-lazy edge a neighbors-only request is lost, and with it the reply), and
  so does the NeighborUp auth catch-up on a restricted board. Anti-entropy rounds
  go swarm-wide after two that an unconfirmed neighbor left unanswered
  (`core::antientropy::AE_ESCALATE_AFTER`).

The rest of this document is the original report against 0.101.0. The problem 2
section and its suggested fixes still apply to 0.103.0.

## Setup

Peers A and B are active neighbors on a topic. A restarts under the same
`SecretKey` before B's QUIC connection to the old A times out, and re-dials B.
`net::PeerState::accept_conn` swaps the new connection in as B's active send
connection. B's topic state keeps A as an active neighbor, so B emits neither
`NeighborDown` nor `NeighborUp` for A. The restarted A starts with empty
protocol state.

## Problem 1: the restarted peer never becomes a neighbor (hyparview)

The peer that sent the last `Neighbor` of the original handshake (usually the
joiner, B) keeps a stale `pending_neighbor_requests` entry for A. When A sends
`Join`, B's `send_neighbor` reply is suppressed by that entry. A never gets
`NeighborUp`, and both sides report connected/waiting with nothing flowing.

Workaround: B notices an accepted connection from a peer that is already an
active neighbor and calls `join_peers([A])` about 0.5 s later. A then adds B, and
B's `Neighbor` reply clears the stale entry.

## Problem 2: `Scope::Neighbors` never reaches a lazy peer, and fresh neighbors turn lazy right away

`plumtree::broadcast` with `Scope::Neighbors` calls only `eager_push`: lazy
peers get nothing, not even an `IHave`. In a topology with a cycle (for example
a triangle A–B–C), plumtree prunes edges to lazy whenever a duplicate `Gossip`
arrives (`on_gossip` → `add_lazy` + `Prune`). That happens within milliseconds of
a `NeighborUp`: the per-neighbor catch-up's swarm-scoped frames reach the new
neighbor directly and through the third peer. The silent swap above keeps a stale
lazy entry for the restarted peer as well (no `NeighborUp`, so no `add_eager`).

Result: an app that answers a neighbor's request with a neighbors-scoped reply
(for example a catch-up "Hello" → gap edits) silently fails to deliver it
whenever the requester is lazy on the replier's side. Swarm-scoped messages
still arrive, via the third peer or via `IHave` → `Graft`. Traces from our e2e:
the member received the restarted host's `Hello` and produced its reply, and the
host received nothing directly from the member for the rest of the run.

Workaround: our native driver sends request replies swarm-wide. That costs one
swarm flood per reply, where one message to one peer would do.

## Suggested fixes

- When `accept_conn` replaces the active connection of a peer that is an active
  neighbor, treat it as a reconnect: reset that peer's protocol state (drop
  `pending_neighbor_requests` for it, and `add_eager` in plumtree). Or emit
  `NeighborDown` + `NeighborUp` so applications can redo their per-neighbor
  catch-up. (0.102 fixed the hyparview half; the plumtree half and the missing
  events remain.)
- Make `Scope::Neighbors` deliver to all active-view peers, eager or lazy. The
  scope is documented as "direct neighbors", and lazy peers are direct neighbors
  too. Or add a direct send to one neighbor (`send_to(peer)`), which is what a
  request/reply needs.

## Reproduction

`projects/kanban/e2e/run-cli-host-restart-restricted.sh` in this repo (three
native peers, the host restarts) failed about 1 run in 6 before the workaround.
