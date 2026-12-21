# riftpipe — Design Doc

**Status:** Core working — eg-walker text (diamond-types) + iroh transport, with
mock + real integration tests passing
**Last updated:** 2026-06-26

A Unix-like terminal construct for live, peer-to-peer collaborative sharing of
text — "pipe a document to other computers and converge." Think `tee`/`tail -f`,
but the buffer is a shared, multi-writer document that merges edits from every
machine with no central server. Beyond text, the same substrate is a
**programmable convergent state machine**: a shared task tracker, a permissioned
column store, etc., are all just different *rule-sets* plugged into one engine.

---

## 1. Vision

```sh
# machine A — mirror a shared doc into a local file, live
riftpipe pipe join <ticket> > notes.txt

# machine B — edit the same doc; both sides converge
riftpipe pipe share notes.txt        # watches + syncs on save
```

Two terminals on two machines hold the same document. Edits made anywhere merge
everywhere. No server in the path. The tool feels like plumbing, not an app.

---

## 2. Locked decisions

| Area | Decision | Why |
|---|---|---|
| **Language** | **Rust** | Best CRDT/eg-walker libraries, single static binary, pairs with iroh. |
| **Document type** | **Text sequence** (v0) | The shape we're chasing; log/KV shapes plug into the same seam later. |
| **Merge engine** | **Eg-walker** (Event Graph Walker) | OT-like memory efficiency *with* CRDT-like decentralization. Build on / draw from **diamond-types**. Ref: Gentle & Kleppmann 2024. |
| **Topology** | **No server / p2p** (held) | This constraint is what *forces* eg-walker. We deliberately keep it. |
| **Transport** | **iroh** (QUIC) | NAT hole-punching + relay fallback + roaming + tickets, in-language. |
| **Input model** | **Diff-to-ops** (snapshot reconciliation) | Recover edits by diffing snapshots against a per-producer **base**. No editor plugin needed. |
| **Output model** | **Snapshot stream**, behavior by destination | TTY → repaint; file → seek/truncate/rewrite; pipe → snapshots + `--patch`. |
| **Rules** | **Pluggable deterministic guard** above the engine | Lets us express turn-based games, edit permissions, etc. (§6). |
| **Rule compat** | **Separate fingerprint, checked in handshake** + **mandatory simulation** | Catch incompatible/heterogeneous clients before syncing (§7–8). |

---

## 3. Input: diff-to-ops against a moving base

We do **not** require explicit `insert/delete` events. A producer emits full-text
snapshots; we recover edits:

```
ops = diff(base, new_snapshot)     # base = the version the producer last saw
apply ops onto CURRENT doc state    # which already merged remote edits
base = new_snapshot
```

**Critical rule — diff against the base, not the live state.** A remote peer may
have edited since the producer's last snapshot; diffing against current state
would "delete" the remote's text and break convergence. Keep a per-producer base
and reconcile 3-way (same reason Git needs a merge base). **First thing to
prototype.** Cost is a non-issue (Myers `O(ND)`); the hazard is correctness.

---

## 4. Output: resolve the pipe/document tension by destination

Detect destination via `isatty`:

- **TTY** → repaint the materialized document (we own the screen). North star:
  Mosh-style predictive local echo (post-v0).
- **Regular file** → `seek(0)` + truncate + rewrite on each change. `join > file`
  gives a live-mirrored file. **Likely the killer demo.**
- **True pipe** (`| grep`) → successive full snapshots; `--patch` emits a diff
  stream consumable by `riftpipe apply`.

---

## 5. Architecture seam (from Mosh's SSP)

A *generic* state-sync transport parameterized over a document object that knows
how to `diff`/`apply`/`materialize`; plus a deterministic **guard** layer:

```
+-------------------+      +-------------------+      +----------------------+
| transport (iroh)  | <--> | engine            | <--> | document object      |
| - QUIC, no HOL    |      | - event graph     |      | - eg-walker text v0  |
| - NAT/relay/roam  |      | - deterministic   |      | - apply(op)          |
| - tickets         |      |   total-order     |      | - materialize()      |
| - opaque sync msg |      |   replay          |      | - diff(base,new)     |
+-------------------+      | - guard hook ↓    |      +----------------------+
                           +---------+---------+
                                     v
                           +-------------------+
                           | rule / guard      |
                           | validate(op,state)|
                           +-------------------+
```

Transport doesn't know it carries text. Engine replays the event-graph DAG in a
deterministic total order (Lamport + agent-ID tie-break), runs the guard per op,
and materializes the document.

### What goes over the wire
Operations / event-graph entries, not full state. New peers backfill via a
**state-vector handshake** ("I have agent A up to seq 100, send the rest").

### Lessons carried from Mosh
- **Coalesce your own local run** before broadcasting — but **never drop a peer's
  concurrent ops** (Mosh can discard intermediate states only because it's
  single-writer; we are multi-writer).
- State-diff sync is proven in the single-writer regime; our novel surface is
  making it work when the base is edited from both ends — that's what eg-walker
  buys.

---

## 6. Programmable rules (the guard layer)

A rule-set is a **pure deterministic guard** `validate(op, state_before) ->
Accept | Reject`, run **during deterministic total-order replay**. Because the
order is deterministic and the predicate is pure, every honest peer reaches the
identical accept/reject verdict → convergence holds even though some ops are now
rejected. This turns riftpipe into a programmable convergent state machine;
text is just the rule-set "always accept."

Examples: turn-based game (a single **turn token** in shared state; valid iff
`author == turn_holder`), columnar edit permissions (valid iff
`author ∈ writers[column]`).

### Honest-peer model
Both peers run the same rules and govern themselves. A deterministic guard means
honest peers **auto-reject** a cheater's illegal ops and stay consistent with
each other; the cheater only diverges itself. Out of scope: equivocation/forking
(needs signed, hash-chained events — Byzantine territory).

### Coordination — PARKED (out of scope)
General invariant enforcement runs into **invariant-confluence**: rules that
bound a scarce resource (uniqueness, balance ≥ 0, "at most N", "exactly one
winner") cannot be enforced coordination-free; they'd require escrow/tokens or
detect-and-compensate. **We deliberately don't build non-confluent rules.** The
rules we care about (turn token, static permissions) *are* I-confluent → stable,
never-revoked, self-governing. Revisit only if a scarcity rule is ever added.

### What rules do NOT give us
Convergence ≠ intention preservation. Everyone agrees on the same state; that
state may not match what anyone *meant*. We accept syntactic convergence only.

---

## 7. Identity & pairing

"Client id" is really **three** distinct identities; keeping them separate
prevents three distinct failure modes:

| ID | Answers | Prevents | Lifetime |
|---|---|---|---|
| **Agent ID** | who authored this op? | two writers colliding → corrupts `(agent, seq)` tie-break | per replica, persisted |
| **Doc ID** | which shared object? | syncing the wrong document together | per document |
| **Rule fingerprint** | what semantics govern it? | same doc, incompatible rule-sets → guard diverges | per rule-set version |

Scheme:
- **Agent ID** = **ed25519 keypair** generated on first run, persisted. (UUID
  would do for honest-peer v0, but a keypair is nearly free and is the one thing
  you can't retrofit — enables signed ops / equivocation detection later.)
- **Doc ID** = 256-bit secret minted by the creator. Being secret, it doubles as
  the **access capability** (wormhole model). Carried in an **iroh ticket**:
  `{ doc_id, rule_fingerprint, creator NodeId / relay hint }`.
- **Rule fingerprint** = hash of the **conformance spec / suite** (NOT the
  binary), so it tracks *semantics*: cross-language impls that pass the same
  suite legitimately share an identity.

---

## 8. Rule compatibility & handshake

**Decision: separate fingerprint, checked in handshake, AND a simulation is
always run as part of every handshake** (not just a fallback).

Handshake phases:
1. **Hello** — exchange `{ doc_id, agent_id, rule_fingerprint }`.
   - Doc mismatch → refuse (`DocMismatch`).
2. **Simulation (mandatory)** — both sides run the shared **conformance suite**
   (golden vectors: `ordered ops → expected final-state hash + accept/reject
   trace`) and exchange the transcript hash.
   - Agree → **Compatible**, proceed to sync.
   - Diverge → refuse and **name the diverging vector** (`SimDiverged{vector}`) —
     a real diagnostic, not a silent "no peers."
   - Run even when fingerprints match (defense in depth: catches
     nondeterminism/platform bugs between "identical" builds).

Why simulation, not just the hash: a binary hash only catches byte-identical
rule-sets — too strict (rejects compatible cross-language impls) and too weak
(says nothing about behavior). The suite is a **complete behavioral spec**
because the guard is a pure function of the ordered event graph: two impls are
interoperable iff they agree on every vector.

**Caveat:** finite vectors give *confidence, not proof* — untested inputs could
still diverge. Compatibility spectrum, weakest → strongest:

| Approach | Guarantee |
|---|---|
| Byte-identical same-lang build, hash only | exact (trivially), no cross-impl |
| Different native impls + conformance suite | high confidence, **not proof** |
| **One portable artifact both run (WASM)** | **guaranteed identical behavior** |

Long-term mechanism: distribute rule-sets as **WASM** so every client runs *the
same code*; `rule_fingerprint = H(wasm)` collapses to an exact check, and
pluggable rules become portable, sandboxed blobs shipped in the ticket. Keep the
conformance suite regardless — it's the spec/regression harness.

---

## 9. Simulation engine (one engine, three modes) — REMOVED

> **Removed from this repo** (commit `10c385e`, July 2026): the game/simulation
> engine belonged in a separate project. Kept here as the decision record; no
> `simulation` module exists in `src/` anymore.

Simulation is not new machinery — it's the deterministic replay engine run with
no commit and no network. Three uses of one loop:

1. **Live** — materialize the doc from the event graph (+ transport).
2. **Conformance** — replay golden vectors, compare state hashes (the handshake
   gate, §8).

---

## 9b. Programmatic peers / headless clients (locked requirement)

A peer must not require a human at a TTY. A **program** must be able to drive a
peer over a pipe — reading converged state from stdout, writing actions to stdin.
The control logic of a client is itself a pipe-connected process. This is the
original Unix-pipe vision applied to *control*, and it reuses the Mosh-SSP
action-in/state-out seam (§5).

- **Swappable frontend:** human TUI and external logic program are
  interchangeable on either side of the client core. Same machine protocol.
- **Protocol:** newline-delimited JSON. Inbound `{"action":...}`, outbound
  `{"state":...}` / `{"event":...}`.
- **Unlocks:** AI/bot players; *system logic as a peer* (e.g. the TD enemy/wave
  controller is its own headless peer); scripted automation and deterministic
  testing.
- **Still governed:** a programmatic peer is just another agent id, subject to
  the same deterministic guard (§6) — it cannot cheat. It connects through the
  same iroh/`Link` layer (§5), so it can live on another machine.
- **Build implication:** the demo's player-client is built behind the
  action-in/state-out seam from the start, so a piped bot is "attach to the pipe,"
  not a rewrite.

## 10. Open questions (still unlocked)

1. **Local-edit entry point** — (a) re-pipe a file / (b) `tail -f` append stream
   / (c) **watch a file on disk**. *Leaning (c)* — pairs with file-mirror output
   for "two machines edit the same file in `$EDITOR`, converge live."
2. **Multi-writer topology** — full mesh vs hub-and-spoke through the creator.
   *Leaning spoke for v0*, mesh later. (Transport already supports pairwise +
   broadcast; mock bus proves N-client convergence.)
3. **`--patch` stream format** — custom `@@`-style vs reuse an existing format.
4. ~~Adopt diamond-types directly vs roll our own eg-walker core.~~ **RESOLVED:**
   adopted **diamond-types** (`src/text.rs`).

## Progress (implemented)

- **`src/text.rs`** — real eg-walker text doc (diamond-types): snapshot
  diff-to-ops input (§3), encode/merge sync, proven concurrent convergence.
- **`src/net/`** — transport-agnostic `Link` seam + in-memory mock transports
  (`mock_pair`, `MockNet` broadcast bus). The shared `sync::sync_full` driver
  runs over mock and real links alike — this is what makes integration tests
  cheap.
- **`src/transport.rs`** — real **iroh 1.0** `Link` (QUIC bi-stream, length
  framing, graceful `done()` teardown — note: must `finish()` the stream or the
  last message is reset on drop).
- **`src/textpipe.rs`** — live collaborative text pipe (the eg-walker hero
  demo): file-as-view, diff-before-merge rounds (§3). `share`/`join` run it over
  iroh; verified end-to-end with two real processes editing & converging a file.
- **`src/security/secure.rs`** — "connect anywhere securely". **Encryption is free** from
  iroh (QUIC/TLS 1.3, endpoints authenticated by ed25519 key = no MITM); relays +
  discovery give NAT-traversing reach by identity. This module adds
  **authorization**: a 256-bit secret capability in a compact base32 ticket +
  BLAKE3 challenge-response (`authenticate`) so only secret-holders may join.
- **Tests:** `tests/mock_sync.rs` (2- and 3-client convergence, no sockets) and
  `tests/iroh_real.rs` (two real iroh endpoints over loopback).
- **Two-path architecture note (refines §5):** plain text rides diamond-types'
  *own* event-graph replay (no guard); the generic guard engine (`engine.rs`) is
  for *ruled* documents (turn-based / permissions). Both are deterministic
  event-graph replay — one specialized, one generic.

---

## 11. Stack summary

- **Merge:** eg-walker text core (diamond-types lineage)
- **Transport:** iroh (QUIC) + iroh-gossip
- **Diffing:** Myers (`similar` crate) for snapshot → ops
- **Identity/crypto:** ed25519 (agent keypair), blake3 (fingerprints/state hashes)
- **Rules:** deterministic guard; WASM-distributed long-term
- **Glue:** base bookkeeping (§3), output-mode dispatch (§4), handshake (§8)

---

## 12. References

- Gentle & Kleppmann, *Collaborative Text Editing with Eg-walker* (2024)
- diamond-types (Seph Gentle)
- Winstein & Balakrishnan, *Mosh* (USENIX ATC 2012) — SSP state-diff sync
- Bailis et al., *Coordination Avoidance in Database Systems* (VLDB 2015) —
  invariant confluence (parked, §6)
- Fraser, *Differential Synchronization* (2009) — considered, set aside
- iroh — https://iroh.computer

---

## 15. Editor bridges & the sync protocol (Unix decomposition — IMPLEMENTED)

**Status:** the `--pipe` core is event-driven (no lockstep, idle = silent). The
neovim bridge (`nvim/riftpipe.lua`) implements **Phase 2**: local→core edits are
granular (row windows from `on_bytes`, diffed into minimal char-offset
insert/delete), and core→local edits arrive as atomic batches applied with
cursor-preserving `nvim_buf_set_text` (pipe protocol v2, below). Phase 1
(whole-buffer snapshots) is kept as a fallback: `RIFTPIPE_MODE=snapshot`, or
automatically for a core that doesn't send `hello`. Tests: `nvim/test/unit.lua`
(bridge, in-memory core), `nvim/test/e2e.lua` (two headless nvims over a real
share/join) and `tests/nvim_bridge.rs` (cargo wrapper; the e2e is `#[ignore]`d).


**Direction:** keep the sync core **editor-agnostic** and expose a **local
edit-stream protocol**; editors connect via small, *separate* **bridge tools**.
This is §9b (programmatic peers) applied to editing — the editor integration is
its own composable Unix tool, not baked into the core.

```
nvim  <--msgpack-RPC-->  riftpipe-nvim (bridge)  <--edit-stream-->  riftpipe sync  <--iroh-->  peer
```

### Boundary protocol (the key artifact)
Bidirectional, line-delimited edits between bridge and core (stdio or a unix
socket). Char-offset coordinates into the whole document (one agreed system; the
bridge converts editor line/col ↔ char offset):
- `{"op":"snapshot","text":"..."}` — full state (initial / resync)
- `{"op":"insert","pos":N,"text":"..."}`
- `{"op":"delete","pos":N,"len":M}`
- *(later)* `{"op":"cursor","pos":N}` — peer cursors

**Coordinates.** Every `pos`/`len` in the pipe protocol is a count of **Unicode
scalar values**: Rust `char`, JS `[...s]`, nvim `strchars()`/`byteidxcomp()`/
`strcharpart()` with composing characters counted separately. They index the
document text = buffer lines joined by `"\n"`, with **no trailing newline**
(nvim's implicit final EOL is not part of the doc). They are never UTF-8 bytes,
UTF-16 units or graphemes. A combining accent (U+0301) is its own position. This
matches diamond-types (char indices), the existing `diff_to_ops`, and npm
`applyEditOp` (`[...text]`).

### Pipe protocol v2 (opt-in, `RIFTPIPE_PIPE_PROTO=2`)
Local stdio only; a frontend opts in by spawning the core with
`RIFTPIPE_PIPE_PROTO=2` (absent = v1, unchanged).
- **core → frontend:** the first stdout line is `{"op":"hello","proto":2}`. Each
  remote change is one atomic `{"op":"batch","seq":S,"lseq":L,"ops":[insert|delete…]}`;
  `seq` = 1,2,3… per batch, `lseq` = how many frontend messages the core had
  applied when it computed the batch.
- **frontend → core:** the v1 `snapshot`/`insert`/`delete`, plus `"ack":K` = the
  `seq` of the last batch the frontend applied (0 = none).
- **Frontend rule:** apply a batch only if `batch.lseq` equals the number of
  messages it has sent; otherwise drop it — it was computed before its latest
  edit and the core will send a corrected batch. Flush any pending local edit
  before checking. A batch that fails to apply (a desync) is rolled back and the
  frontend resyncs with a snapshot acked at the last batch it fully applied; the
  core re-sends everything since as one correction. (Acking the failed batch
  would revert its unapplied part for every peer.)
- **Core rule:** apply each frontend edit **at the CRDT version the frontend's
  buffer was at** (from `ack`), via diamond-types `add_insert_at`/`add_delete_at`
  with explicit parents; snapshots are diffed against that base, not the live
  tip. Then, if the frontend is missing anything, emit a correcting batch =
  diff(content at the frontend's version → tip). Every stdin line counts toward
  `lseq`, including one the core can't parse (anchored at its `ack` if readable,
  logged on stderr, not applied) — the frontend counted it as sent.
- **Late hello:** if the bridge fell back to snapshot mode on the hello timeout
  and a `hello` then arrives as the core's first line, it upgrades to v2. Until
  then its fallback snapshots are counted and carry `ack` 0 (no batch can
  precede `hello`), so the core anchors them at the bridge's last edit.
- **Initial state:** the frontend's first snapshot (ack 0) is applied at ROOT
  (empty doc), i.e. concurrent with whatever the peer already has: nothing of
  theirs is deleted, but joining with a non-empty file duplicates text.

The peer wire (`TAG_DELTA`/`TAG_SYNC`, diamond-types encoding) is unchanged — no
`PROTOCOL_VERSION` bump.

### Core "pipe mode"
`riftpipe sync --pipe`: read local edits from stdin → apply to the eg-walker
CRDT → sync to peer; write remote edits to stdout → bridge applies them. Makes the
core a CRDT-sync daemon any frontend can drive (the file-mirror and TUI become
just two built-in frontends; bridges are external ones).

### The nvim bridge (`riftpipe-nvim`)
Connect to a running nvim (`$NVIM` / `--listen` socket); `nvim_buf_attach` →
local edits → core; core's remote edits → `nvim_buf_set_text`. Separate binary;
other editors (vscode, emacs, helix) get their own bridge without touching core.

### Phasing
- **Phase 1 — snapshot bridge (implemented; kept as the fallback):** on each
  buffer change send the whole buffer as a `snapshot`; core diffs (existing
  `edit_to`) + syncs; remote merged snapshot → set buffer. Simplest, reuses what
  we have; coarse cursor/undo.
- **Phase 2 — granular ops (implemented, pipe protocol v2):** map nvim
  line-change events to char-offset insert/delete, apply remote ops via
  `set_text` — preserves cursor/undo, char-level live sync.

### Known challenges
- **Coordinate mapping (resolved):** `on_bytes` only bounds the changed rows; the
  bridge diffs its shadow copy against the buffer over that row window at flush
  time (on_bytes' in-callback buffer state is not per-event during undo/`J`),
  counts chars with `strchars`, and converts remote char offsets back to
  (row, byte col) via per-row char counts + `byteidxcomp`.
- **Echo suppression (resolved):** an `applying` flag — `on_bytes` ignores the
  changes the bridge makes while applying a remote batch.
- **Cursor preservation (resolved):** before a batch, an extmark (right gravity)
  at each window's cursor rides the `set_text` edits; the cursor is moved back
  to it afterwards, so it stays on its character.

---

## 14. Connection strategy, observability & layered state (planned — under discussion)

### 14.1 Prefer direct, warn on relay
- **Goal: reliability + independence from n0.** Attempt a **direct** connection
  first using the ticket's direct addresses (bypassing the relay); use it when it
  works. Fall back to the relay only if direct fails.
- **Surface the mode.** Show a **warning when the connection is relayed** (n0 sees
  metadata + your IP, possible rate limits — §security). Proceed quietly when
  direct; ideally print "relay → upgraded to direct" when holepunch succeeds.
- **Honest limit:** two peers both behind symmetric NAT / CGNAT *must* use the
  relay to coordinate (NAT theorem) — bypass works for LAN / friendly-NAT /
  public peers, not the worst-case pair. The warning is exactly for that case.
- *Open:* confirm the intended meaning of "warning" — warn on relay fallback, or
  warn whenever bypassing? (Leaning: warn on relay.)
- **Generalization → transport negotiation & multi-peer.** §14.1's direct/relay
  choice is the bottom of a transport *ladder* (`webrtc-direct → iroh-direct →
  iroh-relay`). The connect handshake (§8) now carries a **capability exchange**
  that picks the highest mutually-supported rung, with the iroh `Link` as the
  always-reachable floor — the seam the browser (iroh-signals/WebRTC-data) build
  and the N-peer fan-out plug into. Design + multi-peer thinking:
  [`docs/planned/transport-negotiation.md`](docs/planned/transport-negotiation.md).
  *Status:*
  - Capability negotiation (`net::negotiate`, `CAPS` over the link) — **implemented
    and wired into every handshake** (`--pipe`, folder, file-mirror).
  - WebRTC data-plane `Link` + iroh-brokered non-trickle signaling
    (`net::webrtc`, `webrtc-rs`) — **implemented**.
  - **Session runs over the negotiated `Link`** (`net::{Sink, Source}` halves for
    both iroh and WebRTC; `net::negotiate::negotiate_session_halves`), and
    `Caps::native` advertises `WebrtcDirect` — so **native↔native now upgrades to a
    WebRTC data channel end-to-end**, with the iroh link kept alive as
    control/fallback and a transparent fall-back to iroh on upgrade failure.
  - STUN/TURN are **env-configurable** (`RIFTPIPE_STUN` / `RIFTPIPE_TURN[_USER|_PASS]`);
    default is host candidates only (LAN/loopback/public-IP).
  - n0's infrastructure is **replaceable per process**: `RIFTPIPE_IROH_RELAY=<url>` makes every endpoint use
    that iroh relay only, and `RIFTPIPE_IROH_PKARR=<url>` publishes and resolves endpoint addresses at that
    pkarr relay instead of n0's DNS (`net::transport::IrohNet`; browsers: `setIrohNet`). The gate sets both to
    local servers (docs/ci.md → Hermetic network).
  - **Native tests:** `net::negotiate` + `net::webrtc` unit tests, and an
    end-to-end integration test (`tests/networking.rs`) over a real loopback iroh
    connection: auth → caps → WebRTC upgrade → data over the negotiated transport.
  - **Browser `web-sys` `Link`** (`web/` crate) — the wasm counterpart of
    `net::webrtc`, **implemented and verified headlessly**: `web/test-headless.sh`
    runs the establishment test in real (headless) Chrome via `wasm-bindgen-test`
    (it auto-fetches a chromedriver matching the local Chrome build, since
    `wasm-pack` otherwise force-uses a mismatched latest driver). The `web/` crate
    is `[workspace] exclude`d from the native build.
  - *Remaining:* wire the browser `Link` to an iroh-over-WebSocket signaling link
    in the wasm app (the kanban integration); multi-peer fan-out stays design-only.

### 14.2 Observability — metrics via tmux (REVISED: no in-app TUI)
**Pivot:** an in-app crossterm TUI compositor (drawing the doc + an overlay) was
built then **removed** — once the editor (nvim via `--pipe`, §15) is the document
UI, riftpipe drawing the document is cruft. Instead: **riftpipe renders
nothing; tmux is the compositor.** A decoupled side-car task (`src/metrics.rs`)
writes a one-line status to a file every ~0.5s — connection `direct`/`⚠RELAY`
(§14.1), bytes up/down, sync rate — and tmux shows it in a **thin pane per peer**
(`run-local.sh`). Instrumentation kept: `CountingLink` (byte counters),
`connection_kind` (live path). Removed: `compositor.rs`, `tui.rs`, `--tui`,
crossterm dep. This is the first concrete piece of *local, not shared* state and
stays fully outside the synced plane (§14.3).

### 14.3 Layered state: shared vs local (the "exclude things" worry)
**Concern:** we've conflated "the document" with "what's synced" and "what's
displayed." Separate three planes:
1. **Shared plane** — CRDT-replicated content synced to peers (possibly
   region-owned, §6/§13).
2. **Local plane** — per-client ephemeral state, **never synced**: stats HUD,
   status/help messages, local cursor/selection, private UI.
3. **Composite/render plane** — what the user sees = shared composited with local
   overlays.

"Exclude certain things" splits into two distinct mechanisms (disambiguate
before building):
- (a) **Local-only overlays** — never shared (stats, messages, cursors).
  Composited at render time. Easy; the stats HUD is exactly this.
- (b) **Selective sharing** — excluding/redacting parts of the *shared* doc from
  sync, or showing different peers different views (partial replication /
  per-peer filtering). Harder; touches the CRDT + permissions (§6).

**DECISION: (a) local-only layers. (b) selective sharing is deferred** — it's a
can of worms: it breaks convergence (per-peer filtered replicas = partial
replication), read-hiding needs per-region *encryption keys* (not just the guard;
write-perms are doable, read-redaction is not without crypto or a trusted
redacting server), and it tangles causality (ops referencing redacted data).

**Principle that makes (a) safe — exclusion by construction, not by policy:**
local state has **no route to the wire**. Model shared vs local as a *structural
distinction* (two containers/types), where only the **shared plane** has a
serialization path to the `Link`; the **local plane** has *no encode path at
all*. The sync loop can only see the shared plane, so local state cannot leak —
far safer than a per-item `synced: bool` flag. `render = composite(shared,
local_overlays)`.

**Accepted limitation:** everything shared is visible to all peers — **no hidden
shared state** (no fog-of-war, secret hands, per-peer secrets). Those need (b).
Anything with only public shared state is unaffected: all peers see everything;
ownership controls who may *write* each region (the guard), not who may *see* it.

**Output implication:** a flat file can't carry an overlay, so:
- **file-mirror mode** stays as-is (no overlays, scriptable, pipe-friendly).
- **TUI mode** adds a compositor: shared doc + local overlays (stats HUD,
  messages) drawn together, overlays never synced.

---

## 16. Desync handling — reconciliation (IMPLEMENTED, partial)

**Where desync comes from:**
- *In-stream loss/reorder:* impossible — QUIC streams are reliable + ordered, so
  while connected the CRDT always converges.
- *Reconnection:* a dropped+re-established connection misses the deltas sent while
  down.
- *Bridge snapshot race:* the nvim bridge sends whole-buffer snapshots; if you
  type in the window after riftpipe merged a remote op but before the bridge
  applied it, the snapshot diff can delete the remote edit → lasting divergence.
  **Fixed in pipe protocol v2** (§15): the core applies each frontend edit at the
  CRDT version the frontend saw (its `ack`) and corrects it with a batch when the
  frontend is behind; the frontend drops batches computed before its latest edit
  (`lseq` ≠ its sent count). v1 (`RIFTPIPE_MODE=snapshot`, or any client without
  `RIFTPIPE_PIPE_PROTO=2`) still has the race; the bridge's hello-timeout fallback
  upgrades to v2 when a slow v2 core's `hello` arrives late.

**Mechanism (version-vector reconciliation):** peers exchange a compact **version
vector** — the diamond-types frontier as portable `(agent, seq)` pairs
(`version_vector()`), usually one or two entries. The receiver computes exactly
the ops the sender is missing (`ops_since()` → map their frontier into our frame
best-effort, `iter_range_since` to test for any ops, `encode_from(ENCODE_PATCH)`
to encode them) — `None` when caught up (sends nothing), the full history for a
fresh peer. `decode_and_add` is idempotent, so a resync is always safe.

**Wire framing:** link messages are tagged — `DELTA` (ops → merge) vs `SYNC`
(version vector → reply with the missing ops).

**Triggers (the user chose both):**
- **on connect** — recovers state after a reconnect / seeds a late joiner,
- **after edits settle** — debounced ~500ms (activity-triggered),
- **heartbeat** — every 5s (periodic). The vector is tiny, so idle traffic is a
  few bytes every 5s (near-silent, not absolutely silent — the trade for
  continuous detection).

A `SYNC` exchange both *detects* and *heals* in one step: if the peer is missing
ops they arrive; if not, nothing is sent.

**Reconnection (IMPLEMENTED):** `--pipe` now survives a dropped link. The
document + stdin/stdout pipe persist for the process lifetime (`PipePeer` +
`stdin_ops()` channel); a `session` runs over one link and returns `LinkClosed`
on drop (never a hard error). `run_pipe_reconnecting` loops: (re)dial/accept →
auth → run session → on drop, back-off and reconnect — and the **on-connect
SYNC reconciles** whatever was missed. Edits typed during the gap queue in the
stdin channel and apply on resume. Fast drop detection comes from a short QUIC
liveness config (keep-alive 2s, idle timeout 6s — vs the ~30s default).

Verified end-to-end: a peer is killed and restarted; the survivor stays alive,
detects the drop, and re-syncs the returning peer.

---

## 17. Folders & pluggable sync algorithms (IMPLEMENTED — text-crdt, rsync, wal-db, lww-record, image)

riftpipe began as one document with one CRDT. The next step is a **folder**: a
tree of heterogeneous resources where *different files want different sync
algorithms* — prose merges char-by-char, a binary blob wants efficient
replication, a database wants append-only log shipping, an image wants tiles.
Syncing a folder also cleanly solves the game problem: keep **state** (a
db/log resource) separate from a **view** (a text resource), each on the
algorithm that fits.

### 17.1 The seam — Strategy, not "the adapter pattern"

The organizing pattern is **Strategy**: a family of interchangeable algorithms
behind one interface, selected at runtime. *Adapter* is the inner role each
strategy plays when it wraps an existing library (the text strategy adapts
diamond-types). The `Kind` enum + factory is a small **Abstract Factory**.

The trait (`file_types::strategy::SyncStrategy`) is kept to the **minimal, reconcile-centric**
contract the network layer truly needs — *advertise what you have*
(`state_vector`), *answer "what are you missing"* (`delta_since`), *merge an
opaque delta* (`merge`), plus an eager push path (`observe`/`push_delta`) for
algorithms that can. It deliberately avoids a snapshot-in/out shape, which would
distort non-snapshot algorithms (a WAL tails records; rsync negotiates via block
checksums). All payloads are opaque bytes, so a new algorithm is one `impl
SyncStrategy`, nothing else. It is object-safe so heterogeneous resources can
share one link in a `HashMap<ResourceId, Box<dyn SyncStrategy>>`.

`Kind`: `text-crdt` (done) · `rsync-file` (done) · `wal-db` (done) ·
`lww-record` (done) · `image` (done, PNG tile merge — §17.4). A kind that
isn't implemented is skipped with a warning (`Kind::is_implemented`), so a
misconfigured manifest fails loudly, never silently corrupts.

### 17.2 rsync (IMPLEMENTED)

Classic rsync over opaque byte buffers (`file_types::binary::rsync`):
- **signatures** — split content into fixed blocks (`BLOCK = 1024`); per full
  block a rolling **weak** checksum (adler-style, advances one byte at a time)
  + a strong **blake3** hash. Advertised as the `state_vector`.
- **diff** — the other side rolls a window over *its* content; on a weak (then
  strong) match it emits `Copy(block)`, gaps become `Literal(bytes)`. This is
  `delta_since`.
- **reconstruct** — rebuild from the advertiser's blocks + literals (`merge`).

Wire format is **postcard**, not JSON — JSON balloons `Vec<u8>` literals into
number-arrays (a one-block change serialized larger than the file). The
block-reuse test asserts the delta stays a fraction of the file.

**rsync is replication, not merge.** It makes one buffer equal another; run
bidirectionally on divergent content it would swap forever. So each replica
carries a `(version, content-hash)` stamp and we apply **last-writer-wins**: a
local change bumps `version`; ties break on the larger hash → a deterministic LWW
register that converges. **v1 caveat:** a `Copy` references the *advertiser's*
blocks, so if its content changed between advertising and applying, the rebuilt
hash won't match `patch.hash` — `merge` rejects it and the next heartbeat SYNC
retries. (Correct, occasionally one round slower.)

### 17.5 Backings — file vs. in-memory (coexist)

A `SyncStrategy` only sees `&[u8]`; *where those bytes live* is a separate seam
(`file_types::backing::Backing`): `FileBacking` (mirror a path, today's behavior) or
`MemoryBacking` (hold bytes in RAM, never touch disk). The two coexist — chosen
per run (`--memory`) and per glob by a manifest rule's `backing = "memory" |
"file"` (the first matching rule wins, as for `algo`; absent, the run's mode).
In-memory resources register with a `MemoryRegistry` so they can be observed
together.

### 17.6 The `process` file

A single sidecar reporting **all** in-memory resources at once — one line each:
`name⇥size⇥blake3-16`. **Size + hash only** (no payload bytes), and **decoupled**
from the sync loop (a ~1s side-car task, like the metrics file): `cat` it
whenever. Modeled on §14.2's "tmux is the compositor" — riftpipe writes a file,
something else reads it.

### 17.3 wal-db (IMPLEMENTED — roadmap item 6)

- **wal-db** — append-only log: `state_vector` = per-writer *contiguous* watermarks
  (highest seq with every earlier seq held, so a lost frame is re-sent); `delta_since`
  = missing frames; `merge` = append in writer order.
  Convergence is "union of frames," no rewrite. Compaction layered on top.
  Tree dialect: a `*.wal` path on the tree/mesh sync is the same log as UTF-8 lines
  (`SyncMsg::WalFrames`, v7; state synced, views never) — see `docs/planned/wal-db.md`.

### 17.4 image (IMPLEMENTED)

Codec-aware tile merge for **PNG** (`core::file_types::binary::image`, used by folder mode's
`algo = "image"` and by the tree/mesh dialect for every `.png`). Text CRDT ops
are the wrong granularity for pixels, and whole-file LWW loses one side of two
concurrent edits to different parts of a picture.

- **Codec** — the pure-Rust `png` crate (wasm-clean). Every PNG is decoded to
  RGBA8 (palettes expanded, low bit depths scaled up, 16-bit stripped, alpha
  added) and re-encoded canonically (RGBA8, `Compression::Balanced`,
  `Filter::Adaptive`), so every peer writes byte-identical merged files.
- **Tile model** (`TileImage`) — 64×64 tiles, each a last-writer-wins
  register stamped `(version, blake3-16(tile pixels))`: higher version wins,
  ties go to the larger hash (the `rsync.rs` / `lww_record.rs` convention).
  Versions come from one Lamport clock per image (a local edit stamps
  clock+1; merges raise the clock to the highest version seen). The size
  `(w, h)` is its own LWW register; tiles outside the current size are kept
  but hidden. `observe` bumps only tiles whose visible pixels changed, so
  re-observing the canonical write-back is a no-op.
- **Wire** — a delta is a postcard `Patch { clock, dims?, tiles: [(tx, ty,
  version, 64×64 tile PNG)] }`: only the changed tiles, each a tiny PNG. The
  state advertisement is `ImageSv` (append-only enum, pinned): `Digest`
  (16 bytes over every stamp — cheap "are we equal?") or `Grid` (every
  tile's stamp — the peer diffs it and sends exactly the tiles it is ahead on).
- **Fingerprint** — `blake3("riftpipe/image/v1\0" ‖ w ‖ h ‖ RGBA)`: a hash of
  the pixels, independent of the encoder (what delete judgement compares).
- **Complete grid** — `observe` stamps every cell of the grid (even a fully
  transparent one), so an observed image is *complete*; a merged partial patch
  (a live push carries only the changed tiles) may not be. Files are written
  only from a complete image, so a picture with holes never lands on disk.
- **Chunking** — catch-ups (`full_patches`), pulls (`deltas_since`) and big
  local pushes (`take_pushes`) split into patches of about 1 MiB of tile bytes,
  each carrying the size, so a 16 MP photo travels as many messages under the
  mesh's ~15 MiB per-message reassembly cap rather than one that is dropped.
- **Stale re-saves** — a re-upload (the browser's only way to edit) or re-save
  of a copy taken before a peer's edit merged would otherwise re-stamp every
  tile it differs in and revert that edit. Each tile (and the size) remembers
  up to 8 **superseded** values — ones a peer's higher-stamped merge replaced
  (persisted in the durable state). `observe` doesn't take a tile equal to one
  as an edit, reports the snapshot `stale`, and the drivers write the merged
  image back over the file (native tree driver, browser; folder mode writes it
  on the next merge). Trade-off: deliberately setting a tile back to a value a
  peer's merge replaced is ignored — until you edit that tile to something else
  first: an accepted local edit of a tile clears its superseded values (and
  reverting your *own* earlier edit always works). A stale snapshot at an old
  size (after a peer's grow) speaks only for the cells it covers: cells still
  missing while a chunked grow arrives are never stamped as holes, and a
  write-back happens only once the image is complete.
- **Hostile input** — each wire tile is checked to be exactly 64×64 from its
  header before any pixel buffer exists (1 MiB decoder cap); versions above
  2^62 are rejected, an entry raises the clock only after it validates, the
  patch's own clock isn't trusted, and the clock saturates — so a junk stamp
  can't overflow the clock. It can still pin it: a member that writes a valid
  2^62 stamp makes every later edit of that image stamp 2^62 too, and from then
  on same-tile conflicts are decided by hash order alone (a later edit can
  lose to an earlier one). A remote `Delete`'s version is capped the same way.
- **Limits** — PNG only: JPEG/WebP/GIF stay whole-file (rsync-file in folder
  mode, LWW in boards; re-encoding JPEG would lose quality on every merge);
  APNG is rejected (re-encoding would drop the animation); ancillary chunks
  (tEXt, iCCP, gAMA, pHYs) are dropped when a merge rewrites the file; size
  caps ≤ 16384 px a side, ≤ 16,777,216 px, decoder memory ≤ 96 MiB; an
  undecodable file is not synced, and while one sits where a synced PNG was,
  merges are **not written over it** (a warning on every transition; the
  browser's `writeFileBytes` resolves `false` and the kanban UI says so); per-tile
  LWW means two concurrent edits inside **one** tile pick a winner (no
  per-pixel merge), and a resize concurrent with an edit of a boundary tile can
  leave a transparent strip there (the edit's tile was cut at the old size);
  folder globs are case-sensitive (`**/*.png` and `**/*.PNG` are listed; a
  mixed-case `.Png` falls to the default) while boards classify any case;
  folder mode doesn't persist strategy state across restarts (shared with
  rsync: a restarted peer's stamps start over).

### 17.7 Folder mode — wired (CLI)

`share <dir>` / `join <ticket> <dir>` now sync a whole folder:
- **Manifest** (`sync::manifest`) — `riftpipe.toml` at the dir root (or
  `--manifest`), glob → `Kind`. First match wins, else `default` (rsync).
- **Workspace** (`sync::workspace`) — scans the tree (skips dotfiles, the
  manifest, `.ticket`s), binds each file to a `SyncStrategy` + a backing; unimplemented
  kinds are skipped (a stub never panics a live session).
- **Multiplexed session** (`sync::folder`) — one link, many resources. Speaks
  the shared wire protocol (postcard-encoded `core::sync::SyncMsg`) via its
  **strategy channel**: `StratDelta` (opaque patch → merge) and `StratAdvert`
  (opaque state advertisement, with a reply-expected flag). Local changes are
  found by **watching** the tree (slow poll as fallback); an unknown path in an
  inbound message **auto-creates** the resource (peer-driven discovery). Same
  reconnect loop as `--pipe`.
- **Request/reply advertising** — a local change sends a reply-expecting
  advert; the peer answers with *its* signatures (`reply: false`) so a
  pull-only algorithm (rsync) can then push its delta. A reply is never replied
  to, so it can't ping-pong; the heartbeat re-advertises every 5s.
- **`--memory`** holds resources in RAM (seeded once from disk) instead of
  mirroring to disk; **`--process <path>`** writes the §17.6 size+hash file.
- **Deletes** — a file-backed resource that was materialized at least once
  (non-empty `seen` fingerprint history) and is now missing from disk is a
  local delete: the watcher/poll scan turns it into a tombstone and sends
  `SyncMsg::StratDelete { path, ids, seen }` (APPENDED wire variant, index 7;
  `PROTOCOL_VERSION` 3 → 4, the same bump as the epoch-key mesh seal).
  Delete-vs-concurrent-edit is judged by content, not clocks: `seen` holds the deleter's recent **fingerprints**
  (`SyncStrategy::fingerprint()`, blake3 of what the replica materializes —
  canonical bytes for `lww-record`, so a hand-formatted file and a peer's
  canonical rewrite compare equal); a receiver applies the delete only if its
  own current fingerprint is one the deleter had already seen, otherwise the
  concurrent edit wins (edit-wins/add-wins, like Syncthing/Dropbox) and it
  replies with a self-contained delta so the deleter resurrects the file. A
  `StratAdvert` for a tombstoned path re-asserts the delete (how a peer that
  was offline at delete time learns of it on reconnect); an incremental delta
  that can't stand alone also re-asserts, at most once per heartbeat. Locally
  re-creating a tombstoned path drops the tombstone and remembers its whole
  delete/re-create chain as `superseded` (the tombstone's `ids` plus its
  local-only `prior` — the ids the deleted resource had itself superseded —
  capped at 64), so a stale copy of any deletion from any earlier step held
  by a peer is rejected (the receiver keeps the file if any incoming id is
  superseded) even for a byte-identical re-creation; an empty re-created
  file answers with a zero-length `StratDelta` (no strategy emits one), on
  which the deleter resurrects the file empty, so the two converge. Deletion ids are
  **deterministic** — blake3(path, last fingerprint, superseded ids) — so two
  peers that delete the same content independently (even if the deletes
  never meet, or one is re-detected at startup after a crash) mint the same
  id; a peer's delete for a path already deleted here is merged into the
  tombstone (ids + fingerprints) rather than ignored. Tombstones and
  last-known live files persist in `<root>/.riftpipe-folder-index` (postcard,
  atomic write), so a delete made while a peer was offline, or offline itself,
  is still detected at startup. Known limit: edit-wins compares strategy
  fingerprints, so bytes an algorithm never syncs don't count as an edit —
  for `lww-record`, comments/layout/lines without `=` (already dropped by
  any remote merge's canonical rewrite) are dropped by a remote delete too,
  and a comment-only file counts as empty; a raw-bytes check was rejected
  because it would make every hand-formatted file undeletable from a peer.
  Known limit (fails toward keeping data): `superseded` chains are local, so
  a peer whose state equals an old tombstone's mints that tombstone's id; a
  deliberate delete by it is rejected as stale and reverted once per chain
  step it lags (it resurrects, adopts the step, and its next delete applies).
- **Tree/mesh deletes** (`sync::tree`/`sync::mesh` and the browser — the core
  `Syncer`, `PROTOCOL_VERSION` 6) — the same tombstone idea, adapted to a
  CRDT/LWW store instead of opaque strategies. `SyncMsg::Delete { path, ids,
  seen, origin, vv, version }` (index 8) and `SyncMsg::Restore { path, ids }`
  (index 9) are appended. Where folder mode compares fingerprints only, a
  text delete is judged **causally** first: a holder deletes when its doc has
  the tombstone's origin and no ops past the tombstone's frontier `vv` — either
  `ops_since(vv)` is empty, or every tip `(agent, seq)` of the doc has some
  `(agent, s ≥ seq)` in `vv` (an agent's ops form a causal chain; this half
  judges a copy that is *behind* tips it doesn't know, which `ops_since` drops)
  — with `seen` fingerprints as the fallback; an LWW delete is a **version check**
  (`my version ≤ tombstone version`, or fingerprint ∈ `seen`). Otherwise the
  edit wins and the holder answers with its full state. A tombstoned peer
  keeps the deleted text doc, merges incoming copies into it, and brings the
  file back only if new ops arrived; else it re-asserts the `Delete` (with the
  sender's tips added to `vv`, so a lagging sender proves itself stale next
  round). Where folder mode answers a stale delete with a resurrecting delta,
  a re-created path answers an old `Delete` with `Restore` plus its full
  state, and the deleter drops the tombstone. A `Delete` for a path never held
  is recorded as a tombstone (folder mode only tombstones what it
  materialized), so a late copy can't bring it back. Re-creating text starts a
  **fresh doc under a fresh agent** (`"{agent}~{n}"`) so op ids can't collide
  with the deleted history; LWW re-creation starts past the tombstone's
  version. Tombstones live in the per-path **durable records**
  (`DurableKind::Deleted` / `TextReborn` / `LwwReborn`, native
  `.riftpipe-sync/<board>/` and OPFS) instead of an index file: a record whose
  file is missing at start is an offline delete, and a `Deleted` record never
  brings a file back. Catch-up rides `full_state()` (which ends with every
  tombstone's `Delete`) on `NeighborUp` (to neighbours) and `Resync`, plus
  anti-entropy: a `Hello` naming a tombstoned path draws its `Delete`
  (replies go swarm-wide; the catch-up goes to neighbours). Native peers
  detect a delete after two consecutive 1 s checks (an editor's atomic save
  isn't a delete) and print `DELETED:<path>`. A check stats only the paths the
  watcher named since the last one (a directory covers what was under it), so
  an idle board costs no I/O; a full rescan (every file's content and
  existence) runs at start, after lost watcher events (inotify overflow, a
  watch error) and every 120 s as a safety net (`RIFTPIPE_SAFETY_SCAN_SECS`).
  Without a watcher every check is full. The browser file API has
  `deleteFile`. A delete is ordinary content: signed, sealed and trust-gated
  like a write.

  Native startup journals text whose history has not yet been committed. This
  first import does durable writes per text path before serving the checkout.
  On nas-worker, a `TreePeer::seed` test with 1,000 tickets (2,000 short Markdown
  files and 1,000 rows) took 51.6 s with no records and 2.7 s with records
  written by the pre-recovery build (`0555b972`). These are single-run startup
  measurements, excluding fixture creation, compilation and networking. An
  unchanged checkout with committed records does not need a first import or
  any checkout rewrites. The startup scan uses one checked recovery journal
  snapshot under the namespace lock unless an error requires a fresh read.
  Repeated rounds (delete → re-create → delete) are guarded three ways. A
  `Delete` is overruled only if **every** id is one this peer's re-creation
  superseded, a `Restore` drops a tombstone only if it covers **all** its ids,
  and an id from a tombstone's own `prior` chain is never merged into it — so
  a stale peer from round 1 can't let a round-2 delete be cancelled. And a
  re-created path remembers its earlier **text** tombstones (`past`, up to 4,
  with the deleted doc's oplog when this peer held it; persisted in the
  `Deleted`/`TextReborn` records): a copy that the latest tombstone (a
  different doc) can't judge — a peer away since before round 1 — is answered
  with that round's own `Delete` (its `vv` plus the holder's tips), which the
  holder's stale check accepts. Matching is causal only (same origin, no ops
  past that round), so a revived or re-created copy is never covered and this
  can't ping-pong with a `Restore`. A merged delta that brings a tombstone's
  kept doc no further than the delete's frontier (a delta overtaken by its
  small `Delete`) keeps the path deleted. Known limits: a peer that never held
  a round's doc recognizes only copies at exactly that round's frontier, and
  rounds beyond the last 4 are forgotten; every save of a re-created text path
  re-serializes its `past` oplogs (up to 4 deleted histories) along with the
  live doc's, so a long-history file that was deleted and re-created costs
  more per keystroke; and under clock skew the every-id rule can delete an LWW
  re-creation — two concurrent LWW deletes mint different ids, a re-creator
  that knew only one of them is not overruling the merged tombstone, and if
  the other deleter's clock ran ahead of the re-creator's, the re-creation's
  version is `≤` the tombstone's (text is unaffected: a re-created doc has a
  new origin). The file API's `isDeleted(path)` tells a tombstoned path from a
  merely absent one (the kanban leftovers list uses it).
- **Tree/mesh images (v7)** — boards carry `.png` (`core::sync::is_image_path`,
  the third part of the single classification rule: text `.md`, image `.png`,
  else LWW) as `TileImage`s on the **existing** strategy-channel variants —
  `StratDelta` = a tile patch, `StratAdvert` = an `ImageSv` — which the tree
  `Syncer` now handles for image paths only (no new wire variants; folder and
  tree sessions never share a link). A local write ships its changed tiles; a
  merge writes the canonical PNG back only when the pixels changed and the
  image is complete. Catch-up is `full_state()` (~1 MiB patches per image).
  Images are not part of `compare_hello`: repair is **Hello-drawn** — every
  Hello is answered with a `DigestFrom` per held image (naming the sender's
  agent); a peer that differs answers ONE such digest per Hello round with a
  `GridTo` addressed to that holder, and only the addressee replies with the
  tiles it is ahead on (plus its own `GridTo` back for what it lacks) — so a
  swarm-wide Hello costs one tiny digest per holder, not one multi-megabyte
  answer per holder. A dropped tile delta heals within one anti-entropy
  interval (the sender's `generation` bump marks anti-entropy changed).
  Deletes are judged by **fingerprint** (`seen`), not the tile clock. A
  tombstoned peer keeps the deleted image and accumulates incoming patches
  until they prove stale — no version past the delete's (the delete is later in
  Lamport order, as for LWW), dominated by the kept image, or a complete
  picture (alone or merged with the kept image) whose pixels the deleter had
  seen — or form a *complete* image with something new, which revives as the
  union **re-stamped** past the tombstone's version as a fresh write (so every
  peer accepts it). A stale complete copy's fingerprint joins `seen` and the
  `Delete` is re-asserted, which the holder then accepts (one extra round);
  pieces that never complete are dropped after 3 Hello rounds. A restart with
  an incomplete image that was never written (its tiles were still arriving)
  keeps waiting — it is not an offline delete. A holder answers a re-asserted
  `Delete` (every tombstoned peer sends one) with its state once per round.
  Re-creating a tombstoned image starts a fresh image whose clock is past the
  deleted one's. Durable records gain `DurableKind::Image { state,
  superseded }` (APPENDED, index 5); a v6 `Lww` record for a `.png` is
  dropped (the file is treated as new). The native tree driver observes an
  unscanned edit before applying an arriving tile patch (like before a
  `Delete`), so the merge's write-back can't overwrite it. `PROTOCOL_VERSION`
  6 → 7: a v6 peer ignores the strategy messages and still sends `Lww` for its
  `.png` writes, which v7 ignores, so images don't sync across v6/v7 — the
  bump surfaces that.
- **Liveness** — a 15s recv-idle timeout (`folder::RECV_IDLE_TIMEOUT`) treats
  a peer that sends nothing for that long as dead and reconnects, even if the
  transport never reports a close; every heartbeat (5s) now starts with a
  `Version` frame so an otherwise-silent, empty workspace still proves it's
  alive.

Verified end-to-end over loopback: a text file (text-crdt) and a binary blob
(rsync) sync into a nested subdir A→B with discovery; a live edit on one side
converges to the other; memory mode surfaces resources in the `process` file.

**Still to come:** implement `wal-db`; per-resource backing choice in
the manifest (memory vs file per glob); Phase 2 granular nvim edits (§15/§16).

### 17.8 Rows as documents — the record channel (IMPLEMENTED)

DB rows sync as files, one id-keyed document per row, with **per-field** conflict
resolution — the kanban file-per-entity pattern generalized (roadmap item 7).

- **Layout.** A table is a directory and a row is a sub-directory named by its id:
  `<table>/<id>/row.toml` holds the row's scalar fields, one `key = value` line each
  (flat TOML scalars on single lines; comments, blank and malformed lines are
  ignored). Ids match `^[A-Za-z0-9_-]{1,64}$`; the helpers write field names matching
  `^[A-Za-z0-9_-]+$`. A text field that needs a character-level merge is a sibling
  `<table>/<id>/<field>.md` on the ordinary text-CRDT channel; any other files
  (attachments, comments) may live under `<id>/` too.
- **Classification is by path, in core.** `riftpipe_core::sync::is_record_path(p)` is
  true for `row.toml` and `…/row.toml` (exact case — `Row.TOML` stays whole-file LWW).
  It is checked *inside* the structural channel — `Syncer::local_lww` dispatches a
  record path to the record model — so drivers (native `TreePeer`, browser
  `tree_sync::push`, `opfs::prime_all`) need no branch and every peer agrees by
  construction, like `is_text_path` / `is_wal_path`.
- **The model** is `riftpipe_core::file_types::record`, shared with folder mode's `lww-record`
  strategy (one parser, one canonical form): each field is a `(version, value-hash)`
  register — higher version wins, a tie breaks on the larger blake3-16 value hash; a
  deleted field is a tombstone field (`value: None`). On merge the file is rewritten
  canonically (sorted `key = value` lines). The tree channel stamps a changed field
  `now.max(cur + 1)` ms (the tree LWW clock); folder mode keeps its `cur + 1` counter.
  Entries that wouldn't materialize and re-parse to themselves (a key with `=`/`#`, a
  value with a newline or lone `\r`, untrimmed text) are skipped on observe and merge.
- **Wire.** One APPENDED variant, `SyncMsg::Record { path, fields }` (index 11,
  folded into `PROTOCOL_VERSION` 7 with the other unshipped v7 additions). It always
  carries the row's **full** field state (rows are small), so a newer one supersedes
  a queued older one (outqueue key `rec:<path>`) and every reply is self-contained.
  The receiver joins it per field; a changed stamp re-saves the durable record even
  when the bytes are unchanged. A rows peer ignores `Lww` for record paths.
- **Hello digest.** `Hello` is unchanged in shape: a record path's `lww_versions`
  entry is `record::digest(fields)` (blake3 over every field's key, version and value
  hash) instead of a version. A mismatch sets both `we_ahead` and `they_ahead`; both
  sides ship their full record, and since merge is a join one exchange each way
  equalizes the digests, so a converged mesh goes silent.
- **Durable records.** Two APPENDED `DurableKind` variants: `Record { fields }` (5)
  and `RecordReborn { fields, superseded }` (6). A restart restores every field's
  stamp; a file whose values match is clean whatever its formatting, and an offline
  edit re-stamps only the fields that changed. A missing file is an offline delete
  with the id a live delete would have minted.
- **Deletes** reuse the tree tombstones: a row's `Delete` has `origin: None`,
  `vv: []` and `version` = its max field version. A holder deletes only if its max
  field version ≤ the tombstone's or its canonical fingerprint is in `seen`; otherwise
  its edit wins and it answers with its full `Record`, which revives the row on the
  deleter. Re-creating a deleted row stamps every field above the tombstone's version
  (the re-creation floor), so the old `Delete` is overruled (`Restore` + `Record`).
  Deleting a whole row (the helpers, kanban): text files first, then other files,
  `row.toml` last — no peer renders a half-deleted row.
- **Hints never affect sync.** `[[table]]` entries in `riftpipe.toml` (`name`, `dir`,
  `fields` types `string|int|float|bool`, `text`, `index`) only type values for the
  query helpers; a value that misfits its hint is still returned (untyped), and a
  hint can't break convergence. They parse leniently: a malformed `[[table]]` is
  dropped and an unknown field type reads as untyped, so a bad hint never stops a
  sync session from starting.
- **Query helpers.** TS: `npm/src/rows.ts` (`riftpipe/rows`) — zero imports, runs over
  any injected file API (browser wasm exports or Node): the value codec, canonical
  `serializeRow`, a `Table` with `get/put/patch/delete/leftovers/readText/writeText`
  and `query` (an in-memory cache + equality indexes, kept coherent by `refresh` from
  the app's change watcher). `patch` encodes only the keys it changes; every other key
  keeps its raw value text, so core sees no edit there and never re-stamps a field a
  peer may be changing. Native: `riftpipe query <dir> <table> [--where f=v]...
  [--sort f] [--desc] [--limit n]` — read-only, JSON lines, the same decode and sort
  order; it refuses a table or `[[table]] dir` outside `<dir>` (absolute, `..`,
  dot-leading). A native peer receiving a `Record` for a `row.toml` edited on disk
  but not yet reported records that edit first, so the merge keeps it. The kanban demo stores tickets as rows (legacy `meta.toml` is still read and
  migrated on the first patch).

**Known limits.** One local writer, so no locking — but read-modify-write remains:
a merge landing between an app's read and its write is reverted for that field (the
TS helper's `patch` keeps the window to one read followed by one write, and touches
only the fields it changes; kanban's `patchCard` names only the structural fields
the user changed). Wall-clock
skew decides a same-field conflict (and a delete against a field edited at an
earlier timestamp), like tree LWW. Field tombstones are never garbage-collected. A
peer without the record channel (v6, or a pre-rows v7 dev build) doesn't exchange
rows — it skips `Record` and reads a row's digest as an LWW version, so anti-entropy
re-offers to it at a backed-off cadence. Values are single-line scalars only (no
multi-line or table-valued TOML). Rows are small by design: the full state rides in
every message.

---

## 18. Share UX, External Registry & Service Mode (Share 5/7 — IMPLEMENTED)

The primary user-facing CLI (`riftpipe share`, `riftpipe join`, `riftpipe shares`,
`riftpipe invite add|list|revoke`, `riftpipe peers list|revoke`) wraps the restricted
mesh and invite stack in a zero-pollution, invite-first UX without changing the wire
protocol (`PROTOCOL_VERSION = 10` remains untouched). The legacy 1-to-1 direct-link
commands (`--pipe`, `--memory`) were moved under `riftpipe pipe share` / `riftpipe pipe join`.

- **Share modes (`core/src/sync/share_mode.rs`).** `ShareMode` (`rw`, `ro`, `drop`)
  lives in `riftpipe-core` so native and wasm share the same canonical mode enum and
  parser. `rw` is active; `ro` and `drop` fail closed with an actionable message until
  role-enforced read-only/dropbox support lands in Share 3/7.
- **External share registry (`src/sync/share_registry.rs`).** Every share keeps its
  machine-local state (`.riftpipe-host`, `.riftpipe-device`, `.riftpipe-auth`,
  `.riftpipe-control`, `share.toml`) in an external state directory outside the shared
  file or folder so zero `.riftpipe*` dotfiles appear in user content directories.
  A per-user index at `$RIFTPIPE_CONFIG_DIR/shares.toml` tracks registered shares
  (id, optional `--name`, role `host|joiner`, target path/kind, state dir, service
  metadata) and supports unambiguous lookup by share ID, prefix, name, `--state-dir`,
  or current working directory. Joiner tickets are persisted sealed via
  `riftpipe::security::secrets` (`rpsealed1:`) in `share.toml` for `--resume`.
- **High-level session & control APIs (`src/sync/share_session.rs`,
  `src/sync/share_control.rs`, `src/sync/share_format.rs`).** `ShareHostSession` and
  `ShareJoinSession` encapsulate `MeshNode` + `RestrictedHost` / `InviteJoiner`
  bootstrap, invite minting, `--once` convergence (`wait_converged`), and progress
  reporting. `share_control` implements `list_shares`, `share_status`, `stop_share`,
  `add_share_invite`, `revoke_share_invite`, `list_share_peers`, and `revoke_share_peer`
  (both live over the control IPC and offline directly against `AuthStore`).
  `share_format` provides pure `text`, `md`, and `json` renderers.
- **Graceful stop IPC (`Command::Stop` in `src/sync/control.rs`).** A `Command::Stop`
  variant on the per-share control socket lets `riftpipe shares stop` shut down a
  running host or joiner cleanly (flushing state and releasing locks) with exit code `0`.
- **OS user service integration (`src/sync/service.rs`).** Passing `--service` to
  `riftpipe share` or `riftpipe join` installs and starts a per-user background service
  using `launchd` (`~/Library/LaunchAgents/dev.riftpipe.share.<id>.plist`) on macOS or
  `systemd --user` (`~/.config/systemd/user/riftpipe-share-<id>.service`) on Linux,
  invoking the binary with `--resume --state-dir <dir>` and preserving `RIFTPIPE_*`
  environment variables. `riftpipe shares stop` unloads and removes the service unit
  unless `--keep-service` is passed.

