# Plan: original-author provenance for text writes (card tk_1050ce7c, Phase 1)

Branch `pi/provenance`. All paths are relative to the repo root.

Card: *"Track who originally wrote content, so a revoked device's propagation-window writes can be
dropped after the fact."* Today a member that accepted a revoked device's write before it saw the
revoke re-sends that write under its own signature, so the write survives everywhere (SECURITY.md,
"What a revoked device sees"). Phase 1 (this plan) fixes that for **text docs** (`*.md`: `card.md`,
comments). The supervisor approved this scope. Phase 2 is a separate follow-up card (see "Out of scope").

---

## 1. Threat model (read this first)

**Phase 1 stops an honest-but-revoked device.** Examples:

- a removed member whose app keeps running and editing;
- a lost or forgotten device (a laptop in a drawer, an old phone) that keeps editing offline through
  the normal app and syncs later;
- any device that has not yet received its own `Revoke`.

The edits such a device makes after the revoke can reach a member that has not seen the revoke yet.
That member accepts them and later re-sends them, signed by itself. Phase 1 makes sure those
edits are removed everywhere in the end.

**Phase 1 does NOT stop a malicious holder of the revoked key.** Provenance travels as the CRDT
agent name inside each text op. Nothing signs that name per op. Someone who holds the revoked key
and writes protocol messages by hand can label their ops with another device's agent name, during
the propagation window (while some member still accepts the revoked key). Those ops then look
legitimate and survive. This is the same window that exists today. Closing it needs per-op device
signatures, which is Phase 2.

This also limits rebirth ordering: a stored op's agent name is not evidence that the local
writer allocated its generation. A writer's in-memory counter advances only on its own
rebirth allocations and is never inferred from received ops or tombstones.

Also not covered in Phase 1:
- a revoked device running a build older than this change (its ops have random agent names);
- LWW files, records (`row.toml`), `.wal` logs, images, and `Delete` tombstones (Phase 2).

What we trust: an **authorized member is trusted to relay honestly**. A member can already write
anything, so trusting it to keep other devices' agent names unchanged gives it no new power. If a
member relabels a revoked device's ops as its own, that is the same as the member writing them,
which it is allowed to do.

## 2. Design (decisions; workers do not revisit them)

### 2.1 Who signs what, and how provenance travels

- **Every text op names its author device.** The `Syncer` agent (the diamond-types agent name,
  which is also the `.wal` writer id) becomes **device-bound**:
  `d<16 lowercase hex = first 8 bytes of the device id>.<16 lowercase hex = random u64 session>`,
  for example `d0123456789abcdef.00000000deadbeef` (34 chars). The `d<16hex>` part is the
  **device tag**. Each session gets a new random suffix, so two tabs or two runs of one device never
  share an op id (a shared id would corrupt the CRDT).
- A diamond-types op id is `(agent name, seq)`. It is global and permanent. Every delta, full state
  and `Hello` answer re-encodes the ops with their original agent names. So provenance travels
  through any relay without a wire change.
- Signatures do not change. Each `SignedSync` is still signed by its **direct** sender (C for its
  own edits, B when B relays). B's signature means "an authorized member passed these ops on"; the
  agent tag says who wrote them.
- **Backward compatible.** Agent names that don't match `d<16hex>.` (`n…` native, `g…`/`p…`
  browser, test names, rebirth `…~N`) are never attributed to anyone and are never compensated.
  Old peers merge the new ops normally (they are plain diamond-types ops), and they receive
  compensations as ordinary edits. `PROTOCOL_VERSION` stays 7.
- Native peers without an identity (open mode, no `--restricted`) keep the random `n…` agent.
  Browsers always have a device key, so they always use device agents.

### 2.2 When a revoke takes effect: the revoker's view

When an Admin device R signs and applies a `Revoke` of device C, R takes a **snapshot**. For every
text doc R holds (live docs and the docs kept in text tombstones), and for every agent whose tag is
C's tag, it records the seq end (exclusive) of C's ops that R already holds. This is a
`LateMark { device: C, held: path → (agent → seq end) }`.

- An op of C is **late** if, in some doc, its seq is ≥ the snapshot's seq end for its agent in that
  path. A missing path or agent counts as seq end 0.
- Late ops are exactly C's ops that R did not hold when it revoked C. This rule is deterministic and
  does not depend on clocks. It also drops C's pre-revoke ops that R hadn't received yet. That is
  intended: the revoker's view is the authority.

### 2.3 Only the revoker compensates

- Only the device that signed the revoke (and holds the `LateMark`) compensates. Within that device,
  only the session holding the **compensator lock** compensates:
  - native: an OS `flock` on `<records dir>/late.lock`, held for the life of the process;
  - browser: a Web Lock named `riftpipe-late-<hex topic>`, held until the tab closes.

  So two tabs, or two processes on one directory, never both compensate.
- **Trigger.** On the compensator, every received `TextDelta` that changes a doc is followed by a
  compensation pass for that path. There is also one pass over all docs at startup (native `seed`,
  browser lock acquisition).
- **Compensation is an ordinary edit** by the compensator's own agent, signed and sealed like any
  write. It reaches every member, old peers included. It does two things:
  - it deletes the visible characters that late ops inserted;
  - it re-inserts characters that late ops deleted.

  The target text is computed by replaying the doc's transformed op history
  (`iter_xf_operations`), treating late inserts as absent and late deletes as not having happened.
  Then the doc is moved to that text with `edit_to(target)`.
- **Idempotent and convergent:**
  - After a pass, the mark's `held[path]` advances to C's current seq ends. The same late ops are
    never compensated twice, and later late ops (a second wave) are compensated in a later pass.
  - Deleting the same character twice, from any peers, merges into one delete. Re-inserts come from
    one device only (the lock), and each late delete is restored at most once (`held` advances).
  - **Crash safety.**
    - When a pass changes the doc, it records `PendingComp { path, prev held, compensator agent,
      first seq }` in the mark.
    - Drivers persist the marks immediately after `receive` returns, before writing the file or
      record and before sending anything.
    - At startup `settle_late` checks each pending entry: does the restored doc contain the op
      `(agent, first seq)`?
      - Yes: the compensation is durable; drop the pending entry.
      - No: the record was not saved before the crash. Roll `held[path]` back to `prev` and
        compensate again.

    Durable records save the whole doc at once (tmp + rename), so a compensation is either all on
    disk or not at all. No duplicate restorations either way.
  - **Two tabs or sessions of the revoker device:** the lock picks one. A non-compensator tab that
    performs a revoke still writes the mark to the shared store; the compensator reloads marks
    before every receive.
  - **Late ops reaching other peers while the revoker is offline:** they stay visible there until
    the revoker next syncs. Anti-entropy (`Hello`) or the catch-up then brings the late ops to the
    revoker, and its compensation spreads. This delay is documented.
- **Re-grant clears the mark.** When the trust log authorizes C again, every mark for C is dropped
  (`retain_late(|d| trust.is_authorized(d))`). C's new writes are then untouched, and so are any
  not-yet-compensated late ones.
- **Revoker gone for good.** Another Admin re-revokes C from a CLI admin device:
  `riftpipe revoke <dir> <C's id>`. A second `Revoke` entry is valid; `TreePeer::revoke_device`
  does not refuse an already-revoked id. That device then takes a snapshot from its *own* current
  view and becomes C's compensator. Late ops it already held before the re-revoke are not
  compensated. Do this only when the original revoker is gone: if both are alive, a late delete can
  be restored twice (duplicated text). This is documented in SECURITY.md (step 7). The browser UI
  cannot re-revoke, because a revoked device is no longer listed.

### 2.4 Where the code goes

- `core/src/provenance.rs` (new): agent naming, tag parsing, and the persisted `LateMarks` types.
- `core/src/text.rs`: attribution helpers on `EgWalkerText` (which ops are late; the text without
  them).
- `core/src/sync.rs`: `Syncer` keeps the marks, snapshots on revoke, compensates inside `receive`,
  and runs the startup settle and full pass. Core does no I/O; drivers persist the marks.
- `src/sync/tree.rs` (native driver): device agent, `late.bin` plus `late.lock`, and the hooks.
- `web/src/gossip.rs`, `web/src/tree_sync.rs` (browser driver): device agent, localStorage key
  `riftpipe:late:v1:<hex topic>`, the Web Lock, and the hooks.

---

## 3. Steps

> **Running checks: never build or test on the laptop.** Every `cargo …` / `web/test-headless.sh`
> command below runs on hal through `deploy/hal-check.sh <worktree> -- '<cmd>'`. Run it from the
> worktree root as `deploy/hal-check.sh . -- '<cmd>'`, e.g.
> `deploy/hal-check.sh . -- 'cargo test -p riftpipe-core provenance'`. The pass criteria stay the
> same. The only local commands allowed are `git` and `grep` (step 7's checks).

Order: 1 → 2 → 3 → 4, then **5, 6 and 7 in parallel** (5 touches only `src/`, 6 only `web/`,
7 only docs). Step 7 can also start any time after step 1.

### Step 1: `core::provenance`: device agents, tags, `LateMarks`

**Files:**
- `core/src/provenance.rs` (new);
- `core/src/lib.rs`: add `pub mod provenance;` between `pub mod passkey;` and `pub mod reconnect;`.

**Contents of `core/src/provenance.rs`:**

```rust
//! Original-author provenance for text writes (plan-provenance.md, card tk_1050ce7c phase 1).
//!
//! A text op's diamond-types agent name is device-bound — `d<16 hex>.<16 hex>` (the first 8 bytes
//! of the author's device id, then a random per-session u64) — so who wrote an op survives any
//! relay. When an Admin revokes device C it snapshots, per text doc, the seq end of C's ops it
//! holds ([`LateMark`]); C's ops past that snapshot are "late" and the revoker compensates them
//! (`Syncer::receive`). Honest-relay model: agent names aren't signed per op (SECURITY.md).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::identity::DeviceId;

/// Magic prefix of an encoded [`LateMarks`].
pub const LATE_MARKS_MAGIC: &str = "riftpipe-late-v1";

/// `d` + 16 lowercase hex digits of `device[..8]` (17 chars): the agent-name prefix naming `device`.
pub fn device_tag(device: &DeviceId) -> String {
    let hex: String = device[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("d{hex}")
}

/// A device-bound agent name: `<device_tag>.<session as 16 lowercase hex>` (34 chars, a valid
/// `.wal` writer id). `session` must be random per Syncer (two sessions of one device must never
/// share an agent).
pub fn device_agent(device: &DeviceId, session: u64) -> String {
    format!("{}.{session:016x}", device_tag(device))
}

/// The device tag an agent name carries: `Some(&agent[..17])` iff `agent` is at least 18 bytes,
/// starts with `d`, bytes 1..17 are lowercase hex (`0-9a-f`), and byte 17 is `.`. Anything else
/// (legacy `n…`/`g…`/`p…` agents, test names) is `None`: never attributed, never compensated.
pub fn agent_tag(agent: &str) -> Option<&str> {
    let b = agent.as_bytes();
    if b.len() < 18 || b[0] != b'd' || b[17] != b'.' {
        return None;
    }
    if !b[1..17].iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    Some(&agent[..17])
}

/// A compensation made but maybe not yet durable (see `Syncer::settle_late`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PendingComp {
    pub path: String,
    /// `held[path]` before the compensation.
    pub prev: BTreeMap<String, u64>,
    /// The compensating doc's agent and the seq of its first compensating op.
    pub agent: String,
    pub seq: u64,
}

/// The revoker's view of one revoked device.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct LateMark {
    pub device: DeviceId,
    /// Per text path: per agent of `device`, the seq END (exclusive) already accounted for.
    /// A missing path/agent means 0 (every op of that agent there is late).
    pub held: BTreeMap<String, BTreeMap<String, u64>>,
    /// Oldest first.
    pub pending: Vec<PendingComp>,
}

/// Every [`LateMark`] this device holds for a board (persisted by the driver).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct LateMarks {
    pub marks: Vec<LateMark>,
}

impl LateMarks {
    /// `postcard((LATE_MARKS_MAGIC, self))`.
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(&(LATE_MARKS_MAGIC, self)).expect("encode")
    }
    /// Inverse of [`encode`](Self::encode); `None` on bad bytes or a different magic.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (magic, marks): (String, LateMarks) = postcard::from_bytes(bytes).ok()?;
        (magic == LATE_MARKS_MAGIC).then_some(marks)
    }
    /// Drop every mark whose device `authorized` says is authorized again (re-granted).
    /// `true` if any was dropped.
    pub fn retain_revoked(&mut self, authorized: impl Fn(&DeviceId) -> bool) -> bool {
        let before = self.marks.len();
        self.marks.retain(|m| !authorized(&m.device));
        self.marks.len() != before
    }
}
```

**Tests** (`#[cfg(test)] mod tests` at the bottom of the same file). Use `DeviceKey::from_seed(&[3; 32]).id()`
(`crate::identity::DeviceKey`) for a device id.
- `device_agent_shape`: `device_agent(&id, 0xdead_beef)` has length 34, starts with
  `device_tag(&id)`, ends with `.00000000deadbeef`, and `crate::wal::valid_writer(&agent)` is true.
- `agent_tag_parses_device_agents_only`:
  - `agent_tag(&device_agent(&id, 7)) == Some(device_tag(&id).as_str())`;
  - the same holds for `format!("{}~3", device_agent(&id, 7))` (rebirth suffix);
  - it is `None` for `"n0123456789abcdef"`, `"g0123456789abcdef"`, `"p0123456789abcdef"`, `"t1"`,
    `"dXYZ"`, `"d0123456789ABCDEF.0"` (uppercase), and `"d0123456789abcdef"` (no dot).
- `late_marks_round_trip`: a `LateMarks` with one mark (non-empty `held`, one `PendingComp`)
  satisfies `LateMarks::decode(&m.encode()) == Some(m.clone())`. Also check
  `LateMarks::decode(&postcard::to_allocvec(&("other", &m)).unwrap()) == None` and
  `LateMarks::decode(b"junk") == None`.
- `retain_revoked_drops_regranted_devices`: two marks (devices 3 and 4). After
  `retain_revoked(|d| *d == id3)` it returns `true` and only device 4's mark is left. Calling it
  again returns `false`.

**Check:** `cargo test -p riftpipe-core provenance` passes. Run `cargo build` too: it must succeed
with no new warnings.

**Commit:** `core: provenance module — device-bound agent names and the revoker's late marks`

---

### Step 2: `EgWalkerText` attribution helpers

**File:** `core/src/text.rs`. Add these methods to `impl EgWalkerText`, right after `merge`:

```rust
/// Number of ops in the history (local versions `0..op_count()`).
pub fn op_count(&self) -> usize {
    self.oplog.len()
}

/// The agent this doc authors local edits under.
pub fn agent_name(&self) -> String {
    self.oplog.get_agent_name(self.agent).to_string()
}

/// Next seq `agent` would use here: the largest seq end over its ops, 0 if it has none.
pub fn next_seq(&self, agent: &str) -> u64 {
    self.oplog
        .iter_mappings()
        .filter(|s| self.oplog.get_agent_name(s.agent) == agent)
        .map(|s| s.seq_range.end as u64)
        .max()
        .unwrap_or(0)
}

/// Per agent whose [`crate::provenance::agent_tag`] is `tag`: the seq end of its ops here.
pub fn agent_seq_ends(&self, tag: &str) -> std::collections::BTreeMap<String, u64> {
    let mut out = std::collections::BTreeMap::new();
    for s in self.oplog.iter_mappings() {
        let name = self.oplog.get_agent_name(s.agent);
        if crate::provenance::agent_tag(name) == Some(tag) {
            let e = out.entry(name.to_string()).or_insert(0u64);
            *e = (*e).max(s.seq_range.end as u64);
        }
    }
    out
}

/// Flag in `late` (indexed by local version, `late.len() == op_count()`) every op of an agent
/// tagged `tag` whose seq is ≥ `held[agent]` (missing = 0). `true` if any op was flagged.
pub fn flag_late(
    &self,
    tag: &str,
    held: Option<&std::collections::BTreeMap<String, u64>>,
    late: &mut [bool],
) -> bool {
    let mut lv = 0usize;
    let mut any = false;
    for s in self.oplog.iter_mappings() {
        let len = s.seq_range.end - s.seq_range.start;
        let name = self.oplog.get_agent_name(s.agent);
        if crate::provenance::agent_tag(name) == Some(tag) {
            let from = held.and_then(|h| h.get(name)).copied().unwrap_or(0) as usize;
            for k in 0..len {
                if s.seq_range.start + k >= from {
                    if let Some(slot) = late.get_mut(lv + k) {
                        *slot = true;
                        any = true;
                    }
                }
            }
        }
        lv += len;
    }
    any
}

/// The text as if every op flagged in `late` never happened: late inserts are absent, chars
/// that late ops deleted are present. Replays the transformed history (`iter_xf_operations`)
/// over cells tracking "visible in the real doc" and "visible in the target". `None` if the
/// replay doesn't reproduce `content()` (never expected; callers then skip). A char that a
/// late op deleted and a non-late op deleted afterwards (a no-op delete in the history) comes back.
pub fn content_without(&self, late: &[bool]) -> Option<String> {
    use diamond_types::list::operation::OpKind;
    struct Cell {
        ch: char,
        real: bool,
        keep: bool,
    }
    // Index of the `n`-th cell visible in the real doc; `cells.len()` past the end.
    fn nth_real(cells: &[Cell], n: usize) -> usize {
        let mut seen = 0;
        for (i, c) in cells.iter().enumerate() {
            if c.real {
                if seen == n {
                    return i;
                }
                seen += 1;
            }
        }
        cells.len()
    }
    let is_late = |lv: usize| late.get(lv).copied().unwrap_or(false);
    let mut cells: Vec<Cell> = Vec::new();
    for (lvs, op) in self.oplog.iter_xf_operations() {
        let Some(op) = op else { continue };
        let (start, end) = (op.loc.span.start, op.loc.span.end);
        match op.kind {
            OpKind::Ins => {
                let text = op.content.as_deref()?;
                let at = nth_real(&cells, start);
                for (i, ch) in text.chars().enumerate() {
                    cells.insert(at + i, Cell { ch, real: true, keep: !is_late(lvs.start + i) });
                }
            }
            OpKind::Del => {
                let len = end - start;
                let mut idx = Vec::with_capacity(len);
                let mut i = nth_real(&cells, start);
                while idx.len() < len && i < cells.len() {
                    if cells[i].real {
                        idx.push(i);
                    }
                    i += 1;
                }
                if idx.len() != len {
                    return None;
                }
                for k in 0..len {
                    let cell = if op.loc.fwd { idx[k] } else { idx[len - 1 - k] };
                    cells[cell].real = false;
                    if !is_late(lvs.start + k) {
                        cells[cell].keep = false;
                    }
                }
            }
        }
    }
    let real: String = cells.iter().filter(|c| c.real).map(|c| c.ch).collect();
    if real != self.content() {
        return None;
    }
    Some(cells.iter().filter(|c| c.keep).map(|c| c.ch).collect())
}
```

If `op.content.as_deref()` doesn't compile (the type is `Option<SmartString>`), use
`op.content.as_ref().map(|s| s.as_str())?` instead. Nothing else may change.

**Tests** (`mod tests` in `text.rs`). Use `crate::provenance::{device_agent, device_tag}` and
`crate::identity::DeviceKey`; `c = DeviceKey::from_seed(&[3; 32]).id()`; `ca = device_agent(&c, 1)`.
- `flag_late_matches_each_ops_remote_id`:
  1. `a = EgWalkerText::new("n00000000000000aa")` and `a.edit_to("one\n")`.
  2. `cd = EgWalkerText::new(&ca)` merges `a.encode_full()`, then `cd.edit_to("one\ntwo\n")`.
  3. `a` merges `cd.encode_full()`, then `a.edit_to("zero\none\ntwo\n")`.
  4. `cd` merges `a`'s full state and runs `cd.edit_to("zero\none\ntwo\nthree\n")`; then `a`
     merges `cd`'s full state.
  5. `held = {ca: 2}`, `late = vec![false; a.op_count()]`. Assert
     `a.flag_late(&device_tag(&c), Some(&held), &mut late)`.
  6. For every `lv` in `0..a.op_count()`: let `r = a.oplog.local_to_remote_time(lv)` and assert
     `late[lv] == (r.agent.as_str() == ca && r.seq >= 2)`.
  7. If this test fails because the running local-version counter is wrong, change `flag_late` to
     loop `for lv in 0..self.op_count()` using `self.oplog.local_to_remote_time(lv)` (agent name +
     seq) instead of `iter_mappings`, and keep the test.
- `content_without_removes_late_inserts`: base doc `"hello world\n"` by agent `"n1"`, merged
  into `cd` (agent `ca`). `cd.edit_to("hello evil world\n")`. The base doc merges `cd`'s full
  state. Flag with `held = None`. Assert `content_without(&late) == Some("hello world\n".into())`.
- `content_without_restores_late_deletes`: same setup, but `cd.edit_to("world\n")`. The result is
  `"hello world\n"`.
- `content_without_keeps_edits_made_on_top_of_late_text`: after the late insert has merged into the
  base doc, the base doc runs `edit_to("hello evil world\nmine\n")`. Expected:
  `"hello world\nmine\n"`.
- `content_without_is_identity_without_late_ops`: `late` all false, so it returns
  `Some(doc.content())`.
- `agent_seq_ends_and_next_seq`: after step 4 of the first test, `a.agent_seq_ends(&device_tag(&c))`
  has exactly one key `ca`, whose value is `cd.next_seq(&ca)`. Also `a.next_seq("nope") == 0`.

**Check:** `cargo test -p riftpipe-core text::` passes, and so does `cargo build`.

**Commit:** `core: EgWalkerText attribution — flag a device's ops past a snapshot, text without them`

---

### Step 3: `Syncer` late-mark state: agent, compensator flag, snapshot, re-grant, settle

**File:** `core/src/sync.rs`.

1. Add these fields to `pub struct Syncer`, after `records`, and initialise them in `Syncer::new`
   as `LateMarks::default()`, `false`, `false`:
   ```rust
   /// Revoked devices whose late text ops this device compensates (plan-provenance.md).
   late: crate::provenance::LateMarks,
   /// Holds the board's compensator lock (set by the driver): only then does it compensate.
   compensator: bool,
   /// `late` changed since the driver last persisted it ([`take_late_dirty`](Self::take_late_dirty)).
   late_dirty: bool,
   ```
2. Add these methods to `impl Syncer`, right after `pub fn generation`:
   ```rust
   /// Author future docs under `agent` (drivers: `provenance::device_agent`). Call before any doc
   /// exists (before seeding/restoring); docs already held keep authoring under their own agent.
   pub fn set_agent(&mut self, agent: impl Into<String>) { self.agent = agent.into(); }
   pub fn agent(&self) -> &str { &self.agent }
   pub fn set_compensator(&mut self, on: bool) { self.compensator = on; }
   pub fn is_compensator(&self) -> bool { self.compensator }
   /// Replace the marks (a driver loading its store). Doesn't count as a change.
   pub fn set_late_marks(&mut self, marks: crate::provenance::LateMarks) { self.late = marks; }
   pub fn late_marks(&self) -> &crate::provenance::LateMarks { &self.late }
   /// Whether the marks changed since the last call — the driver persists them when `true`,
   /// BEFORE writing any file/record or sending anything.
   pub fn take_late_dirty(&mut self) -> bool { std::mem::take(&mut self.late_dirty) }
   ```
3. `pub fn mark_revoked(&mut self, device: crate::identity::DeviceId) -> bool`. Doc comment: "We
   signed a revoke of `device`: snapshot, per text doc (live and tombstoned), the seq end of its
   ops we hold. `false` (no change) if a mark for it already exists." Body:
   ```rust
   if self.late.marks.iter().any(|m| m.device == device) {
       return false;
   }
   let tag = crate::provenance::device_tag(&device);
   let mut held = BTreeMap::new();
   let tomb_docs = self.tombs.iter().filter_map(|(p, t)| t.doc.as_ref().map(|d| (p, d)));
   for (path, doc) in self.docs.iter().chain(tomb_docs) {
       let ends = doc.agent_seq_ends(&tag);
       if !ends.is_empty() {
           held.insert(path.clone(), ends);
       }
   }
   self.late.marks.push(crate::provenance::LateMark { device, held, pending: Vec::new() });
   self.late_dirty = true;
   true
   ```
4. `pub fn retain_late(&mut self, authorized: impl Fn(&crate::identity::DeviceId) -> bool)`. Doc:
   "Drop marks of devices authorized again (re-granted)." Body:
   `if self.late.retain_revoked(authorized) { self.late_dirty = true; }`.
5. `pub fn settle_late(&mut self)`. Doc: "Startup, after every doc is restored and before any
   network message: resolve pending compensations. A compensation whose first op the restored doc
   holds is durable; otherwise its record never landed, so `held[path]` rolls back to before it
   (and later pending entries for that path are dropped) and the next pass compensates again."
   Body:
   ```rust
   let docs = &self.docs;
   let mut changed = false;
   for mark in &mut self.late.marks {
       let mut rolled: HashSet<String> = HashSet::new();
       for p in std::mem::take(&mut mark.pending) {
           changed = true;
           if rolled.contains(&p.path) {
               continue;
           }
           let durable = docs.get(&p.path).is_some_and(|d| d.knows(&p.agent, p.seq as usize));
           if !durable {
               mark.held.insert(p.path.clone(), p.prev);
               rolled.insert(p.path);
           }
       }
   }
   if changed {
       self.late_dirty = true;
   }
   ```

**Tests:** add a new module at the very end of `core/src/sync.rs`:
`#[cfg(test)] mod provenance_tests { use super::*; use crate::identity::DeviceKey; use crate::provenance::device_agent; … }`.
Helpers, used again in step 4:
```rust
const P: &str = "card.md";
fn dev(n: u8) -> [u8; 32] { DeviceKey::from_seed(&[n; 32]).id() }
fn peer(n: u8, session: u64) -> Syncer { Syncer::new(device_agent(&dev(n), session)) }
fn text(s: &Syncer) -> String { s.docs.get(P).map(|d| d.content()).unwrap_or_default() }
/// `s`'s full state of `P` (what a relaying member re-sends).
fn full(s: &Syncer) -> Vec<SyncMsg> {
    s.full_state().into_iter().filter(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == P)).collect()
}
/// Deliver every message to `to`; returns all replies.
fn give(to: &mut Syncer, msgs: Vec<SyncMsg>) -> Vec<SyncMsg> {
    msgs.into_iter().flat_map(|m| to.receive(m).replies).collect()
}
/// R (seed 1, the compensator), B (seed 2), C (seed 3), all holding P = "hello world\n".
fn board() -> (Syncer, Syncer, Syncer) {
    let (mut r, mut b, mut c) = (peer(1, 1), peer(2, 2), peer(3, 3));
    r.set_compensator(true);
    let seed = r.local_text(P, "hello world\n").unwrap();
    give(&mut b, vec![seed.clone()]);
    give(&mut c, vec![seed]);
    (r, b, c)
}
```
Tests for this step:
- `mark_revoked_snapshots_held_ops`:
  1. `(mut r, _, mut c) = board()`. Give r C's edit `c.local_text(P, "hello there world\n")`.
  2. `assert!(r.mark_revoked(dev(3)))`, then `assert!(!r.mark_revoked(dev(3)))`.
  3. The mark's `held[P]` has exactly one entry, keyed `c.agent()`, with value
     `c.docs[P].next_seq(c.agent())`.
  4. `take_late_dirty()` returns `true`, then `false`.
- `retain_late_drops_regranted`: mark dev(3), then `r.retain_late(|d| *d == dev(3))`. The marks are
  empty and `take_late_dirty()` is true.
- `settle_late_keeps_durable_and_rolls_back_lost` builds a `LateMarks` by hand:
  - first pending entry: `path: P`, `prev: {}`, `agent: r.docs[P].agent_name()`, `seq: 0` (r's
    first op exists, so this entry is durable);
  - second pending entry: same agent, `seq: 999`, `prev: {"x": 1}` (lost);
  - the mark's `held[P]` is `{"y": 5}`.

  Call `set_late_marks`, then `settle_late()`. Assert `pending` is empty and `held[P] == {"x": 1}`.

**Check:** `cargo test -p riftpipe-core provenance` passes, and so does `cargo test -p riftpipe-core`
(the whole core suite stays green).

**Commit:** `core: Syncer keeps late marks — snapshot on revoke, drop on re-grant, settle after a crash`

---

### Step 4: `Syncer` compensation inside `receive`, plus the startup pass

**File:** `core/src/sync.rs`.

1. Rename the existing `pub fn receive(&mut self, msg: SyncMsg) -> Applied` to
   `fn receive_inner(&mut self, msg: SyncMsg) -> Applied` and leave its body unchanged. Move its
   doc comment to the new `receive` below and add one sentence: "On the compensator, a text merge
   that brings a revoked device's late ops is followed by a compensating edit (its delta is in
   `replies`, `change` carries the compensated text)."
2. Add a new `pub fn receive` in the same place:
   ```rust
   pub fn receive(&mut self, msg: SyncMsg) -> Applied {
       let text_path = match &msg {
           SyncMsg::TextDelta { path, .. } => Some(path.clone()),
           _ => None,
       };
       let mut applied = self.receive_inner(msg);
       if let Some(path) = text_path {
           let wrote = matches!(&applied.change, Some(Change::Write { path: p, .. }) if *p == path);
           if wrote {
               if let Some(delta) = self.compensate(&path) {
                   let bytes = self.docs.get(&path).map(|d| d.content().into_bytes()).unwrap_or_default();
                   applied.change = Some(Change::Write { path: path.clone(), bytes });
                   applied.save = Some(path);
                   applied.replies.push(delta);
               }
           }
       }
       applied
   }
   ```
3. Add `fn compensate(&mut self, path: &str) -> Option<SyncMsg>`, with the doc comment "One
   compensation pass over `path` (plan-provenance.md §2.3). `Some(delta)` when the doc changed."
   Body:
   ```rust
   if !self.compensator || self.late.marks.is_empty() {
       return None;
   }
   let doc = self.docs.get(path)?;
   let mut late = vec![false; doc.op_count()];
   let mut hit: Vec<(usize, BTreeMap<String, u64>)> = Vec::new();
   for (i, mark) in self.late.marks.iter().enumerate() {
       let tag = crate::provenance::device_tag(&mark.device);
       if doc.flag_late(&tag, mark.held.get(path), &mut late) {
           hit.push((i, doc.agent_seq_ends(&tag)));
       }
   }
   if hit.is_empty() {
       return None;
   }
   let target = doc.content_without(&late)?;
   let doc = self.docs.get_mut(path)?;
   let agent = doc.agent_name();
   let first = doc.next_seq(&agent);
   let before = doc.version();
   doc.edit_to(&target);
   let changed = doc.version() != before;
   for (i, ends) in hit {
       let mark = &mut self.late.marks[i];
       let prev = mark.held.get(path).cloned().unwrap_or_default();
       if changed {
           mark.pending.push(crate::provenance::PendingComp {
               path: path.to_string(),
               prev,
               agent: agent.clone(),
               seq: first,
           });
       }
       mark.held.insert(path.to_string(), ends);
   }
   self.late_dirty = true;
   if !changed {
       return None;
   }
   self.generation += 1;
   let doc = self.docs.get(path)?;
   let peer = self.peer_vv.get(path).cloned().unwrap_or_default();
   let ops = doc.ops_since(&peer)?;
   let vv = doc.version_vector();
   let origin = doc.origin();
   self.advance_peer_vv(path, &vv);
   Some(SyncMsg::TextDelta { path: path.to_string(), ops, vv, origin })
   ```
4. Add `pub fn compensate_all(&mut self) -> Vec<(String, Vec<u8>)>`, with the doc comment "Startup
   pass (after [`settle_late`](Self::settle_late)): compensate every doc. Returns `(path, new
   text)` for the driver to write and save. No messages: peers fetch the new ops through
   anti-entropy." Body:
   ```rust
   if !self.compensator || self.late.marks.is_empty() {
       return Vec::new();
   }
   let mut paths: Vec<String> = self.docs.keys().cloned().collect();
   paths.sort();
   let mut out = Vec::new();
   for p in paths {
       if self.compensate(&p).is_some() {
           let bytes = self.docs[&p].content().into_bytes();
           out.push((p, bytes));
       }
   }
   out
   ```

**Tests** (in `provenance_tests`, using the step 3 helpers):
- `late_insert_relayed_by_a_member_is_compensated_everywhere`:
  1. `(r, b, c) = board()`, plus `d = peer(4, 4)` holding the seed (give d `full(&r)`).
  2. `late = c.local_text(P, "hello evil world\n").unwrap()`. Give it to b, and give d `full(&b)`
     (d got it too, before any compensation).
  3. `r.mark_revoked(dev(3))`.
  4. `comp = give(&mut r, full(&b))`. Assert `text(&r) == "hello world\n"` and
     `comp.iter().any(|m| matches!(m, SyncMsg::TextDelta { .. }))`.
  5. Give b and d `comp.clone()`. Both texts are `"hello world\n"`.
  6. `r.take_late_dirty()` is true, and the mark has exactly one pending entry.
- `late_delete_is_restored_exactly_once`: c runs `local_text(P, "world\n")`, then relay through b
  to r. `text(&r) == "hello world\n"`. Deliver `full(&b)` to r a second time: the replies hold no
  `TextDelta`, and the text is unchanged with `text(&r).matches("hello").count() == 1`. Give b the
  compensation; b's text is `"hello world\n"`.
- `ops_the_revoker_held_are_kept`: c's edit `"hello kept world\n"` goes to r **before**
  `mark_revoked`, and to b. Relaying `full(&b)` to r changes nothing; `text(&r)` is
  `"hello kept world\n"`.
- `a_second_wave_of_late_ops_is_compensated_too`:
  1. Run the first test's steps 1–5.
  2. c runs `local_text(P, "hello evil world again\n")` (c never saw the compensation); relay
     through b to r. `text(&r) == "hello world\n"`.
  3. Give b the new compensation. b converges to `"hello world\n"`, and `text(&r)` contains neither
     `"evil"` nor `"again"`.
- `the_revoker_offline_compensates_when_it_next_syncs`:
  1. b and d exchange c's late op while r gets nothing.
  2. `r.mark_revoked(dev(3))` (r marked before receiving anything late).
  3. Sync by `Hello`: `rep = give(&mut b, vec![r.hello()])`, then `comp = give(&mut r, rep)`.
  4. Flood `comp` to b and d. All three texts are `"hello world\n"`.
- `a_non_compensator_never_compensates`: like the first test, but call `r.set_compensator(false)`
  before step 4. The texts keep `"evil"`, and no mark has a pending entry.
- `two_sessions_of_the_revoker_restore_once`:
  - r1 = `peer(1, 10)` (compensator) and r2 = `peer(1, 11)` (not compensator) both hold the seed.
  - Both get `set_late_marks` with the same mark for dev(3) (create it via `r1.mark_revoked`, then
    `r2.set_late_marks(r1.late_marks().clone())`).
  - c's late delete `"world\n"`, relayed via b, goes to both. Flood every reply among r1, r2 and b.
  - All three texts are `"hello world\n"` (`"hello"` appears once).
- `a_regranted_devices_new_writes_are_untouched`: `r.mark_revoked(dev(3))`, then
  `r.retain_late(|d| *d == dev(3))`. c writes `"hello new world\n"`; relay via b to r. `text(&r)`
  is `"hello new world\n"`.
- `legacy_agents_are_never_compensated`: same as the first test, but c is `Syncer::new("n00000000000000cc")`.
  r marks dev(3). c's insert survives at r. This also shows mixed legacy and device agents merge
  and converge (b, r and c end with the same text after flooding).
- `a_crash_before_the_record_landed_recompensates_without_duplicates`:
  1. `(r, b, c) = board()`, `r.set_compensator(false)`, `r.mark_revoked(dev(3))`.
  2. c's late delete `"world\n"` relayed via b to r. r now holds the late op, uncompensated.
  3. Save `rec_before = r.durable(P).unwrap()` and `bytes_before = text(&r).into_bytes()`.
  4. `r.set_compensator(true)`, then `writes = r.compensate_all()`. `writes.len() == 1`;
     `marks_after = r.late_marks().clone()` has one pending entry.
  5. **Record lost:** `r2 = peer(1, 20)`; `r2.restore(rec_before, Some(&bytes_before), 0)`;
     `r2.set_late_marks(marks_after.clone())`; `r2.set_compensator(true)`; `r2.settle_late()`;
     `r2.compensate_all().len() == 1`. Then `text(&r2) == "hello world\n"`.
  6. **Record landed:** `r3 = peer(1, 30)`;
     `r3.restore(r.durable(P).unwrap(), Some(text(&r).as_bytes()), 0)`; same marks;
     `settle_late()`; `compensate_all()` is empty; `text(&r3) == "hello world\n"`. Also r3's marks
     have no pending entry and `held[P]` equals `marks_after`'s `held[P]`.

**Check:** `cargo test -p riftpipe-core` passes (all core tests, including the existing tree
delete/restore suites, because `receive` is now a wrapper).

**Commit:** `core: the revoker compensates a revoked device's late text edits inside receive`

---

### Step 5 (parallel with 6 and 7): native driver wiring, `src/sync/tree.rs`

**File:** `src/sync/tree.rs` only.

1. Constants near the other file-name constants at the top of the file:
   `const LATE_FILE: &str = "late.bin";` and `const LATE_LOCK_FILE: &str = "late.lock";`.
2. `TreePeer` fields, initialised in `TreePeer::new` to `None` and `false`:
   ```rust
   /// The board's compensator lock (`<records>/late.lock`, flock), held for the process's life.
   late_lock: Option<std::fs::File>,
   /// `ensure_late` already ran.
   late_loaded: bool,
   ```
3. `set_identity`: before `self.identity = Some(key);` add
   `self.syncer.set_agent(riftpipe_core::provenance::device_agent(&key.id(), rand::random::<u64>()));`.
4. Add these private methods in `impl TreePeer`, near `records_dir`:
   - `fn ensure_late(&mut self, dir: &Path) -> bool`. Doc: "Take the compensator lock and load
     `late.bin`, once per process. `true` iff this peer compensates." Body, in order:
     1. If `self.late_loaded`, return `self.late_lock.is_some()`.
     2. If `self.identity.is_none()`, return `false`.
     3. Set `self.late_loaded = true`.
     4. `records = self.records_dir(dir)`, then `create_dir_all(&records)`. On error:
        `eprintln!("[provenance] {}: {e} — not compensating late edits", records.display())`
        and return false.
     5. Open `records.join(LATE_LOCK_FILE)` with `OpenOptions::new().read(true).write(true).create(true).truncate(false)`.
        On error, print the same kind of message and return false.
     6. `file.try_lock()`:
        - `Err(std::fs::TryLockError::WouldBlock)`:
          `eprintln!("[provenance] another riftpipe process holds {} — this one won't compensate a revoked device's late edits", lock_path.display())`
          and return false;
        - `Err(std::fs::TryLockError::Error(e))`: print it and return false. (`src/boards/cmd.rs`
          `BoardListLock::acquire_with_timeout` has the same match.)
     7. `self.late_lock = Some(file)` and `self.syncer.set_compensator(true)`.
     8. Read `records.join(LATE_FILE)`:
        - `Ok(bytes)` and `LateMarks::decode` gives `Some(m)`: `self.syncer.set_late_marks(m)`;
        - `Some` was `None`:
          `eprintln!("[provenance] {}: unreadable — starting with no late marks", path.display())`;
        - `NotFound`: do nothing;
        - any other error: print it.
     9. Return `true`.
   - `fn save_late(&mut self, dir: &Path)`: write `self.syncer.late_marks().encode()` to
     `records_dir(dir).join("late.bin.tmp")`, then `rename` it to `late.bin`. On error:
     `eprintln!("[provenance] saving {}: {e}", path.display())`.
   - `fn settle_and_compensate(&mut self, dir: &Path)`:
     ```rust
     if self.late_lock.is_none() {
         return;
     }
     let trust = &self.trust;
     self.syncer.retain_late(|d| trust.is_authorized(d));
     self.syncer.settle_late();
     let writes = self.syncer.compensate_all();
     if self.syncer.take_late_dirty() {
         self.save_late(dir);
     }
     for (path, bytes) in writes {
         eprintln!("[provenance] {path}: removed a revoked device's late edits");
         self.write_merged(dir, path, bytes);
     }
     ```
5. `seed`: the first statement is `self.ensure_late(dir);`, and the last statement (after the `rest`
   loop) is `self.settle_and_compensate(dir);`.
6. `apply_and_persist`: right after
   `let Applied { change, replies: merged, save } = self.syncer.receive(msg);` add
   `if self.syncer.take_late_dirty() { self.save_late(dir); }`. This must come before the
   `match change` that writes files.
7. `revoke_device`: right after `self.add_trust(entry.clone());` (before the `eprintln!("[auth] revoked device …")`) add:
   ```rust
   if self.ensure_late(dir) {
       self.syncer.mark_revoked(id);
       if self.syncer.take_late_dirty() {
           self.save_late(dir);
       }
   } else {
       eprintln!("[provenance] this process isn't the compensator — {}'s late text edits won't be removed by it", hex32(&id));
   }
   ```
8. `after_trust_change`: insert at the top:
   ```rust
   let trust = &self.trust;
   self.syncer.retain_late(|d| trust.is_authorized(d));
   if self.syncer.take_late_dirty() {
       self.save_late(dir);
   }
   ```
9. Import `riftpipe_core::provenance::LateMarks` where it is used, or write the full path.

**Tests** (`mod tests` in `tree.rs`; use the existing `restricted_board`, `restricted_peer` and `dir`
helpers; `copy(m)` = `postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()`, written
inline as the existing tests do):
- `identity_makes_the_syncer_agent_device_bound`: `p = restricted_peer(5)`, then
  `p.syncer.local_wal("x.wal", &["a"])`. Its writer starts with
  `riftpipe_core::provenance::device_tag(&DeviceKey::from_seed(&[5; 32]).id())` and is 34 chars
  long. The existing `session_writer_ids_are_64_bit` (no identity, so an `n…` writer) stays
  unchanged and green.
- `a_revoked_devices_late_text_is_compensated_by_the_revoker`:
  1. `restricted_board("prov")`; `c_id` = seed 3's id.
  2. The founder seeds the card: `s = founder.sign_mesh(founder.syncer.local_text("card.md", "hello world\n").unwrap()).unwrap()`.
     Apply a copy to the member and to the revokee.
  3. Revokee's late edit:
     `lm = revokee.sign_mesh(revokee.syncer.local_text("card.md", "hello evil world\n").unwrap()).unwrap()`.
     `member.authorize_and_apply(lm, &dm)`. Assert dm/card.md == `"hello evil world\n"`.
  4. `for m in founder.revoke_device(c_id, &df) { member.authorize_and_apply(m, &dm); }`.
  5. `hello = founder.sign_mesh(founder.syncer.hello()).unwrap()`. For each `m` in
     `member.authorize_and_apply(hello, &dm).swarm`: for each `back` in
     `founder.authorize_and_apply(m, &df).swarm`, run `member.authorize_and_apply(back, &dm)`.
  6. Assert:
     - `std::fs::read_to_string(df.join("card.md")) == "hello world\n"` and the same for `dm`;
     - `df.join(".riftpipe-sync/late.bin")` exists and decodes to one mark for `c_id`;
     - `founder.late_lock.is_some()`.

     The board isn't bound by `set_board`, so `records_dir` is `<dir>/.riftpipe-sync`.
  7. Clean up the dirs like the other tests do.
- `regranting_clears_the_mark_and_new_writes_are_untouched`:
  1. Run steps 1–5 of the previous test.
  2. `for m in founder.grant_device(c_id, &df) { member.authorize_and_apply(m, &dm); }`.
  3. `late.bin` now decodes to zero marks.
  4. The revokee (it still holds epoch 1 and never saw the revoke) writes
     `revokee.syncer.local_text("card.md", "hello evil world\nmore\n")`, signed and sealed with
     `sign_mesh`.
  5. The member applies it. Repeat the step-5 Hello relay to the founder.
  6. The founder's card.md is `"hello world\nmore\n"`: no `"evil"` (compensated before the
     re-grant), and the re-granted device's new line kept.
- `only_one_process_per_dir_compensates`: on one dir, `a = restricted_peer(1)` and
  `b = restricted_peer(1)`. `a.ensure_late(&d)` is true; `b.ensure_late(&d)` is false and
  `!b.syncer.is_compensator()`. Drop `a`; a fresh `c = restricted_peer(1)` gets true (the kernel
  released the lock).
- `late_marks_survive_a_restart`: after the compensation test's revoke, build `f2 = restricted_peer(1)`
  and `f2.seed(&df)`. `f2.syncer.late_marks().marks.len() == 1` and `f2.syncer.is_compensator()`.
  Drop the original founder first so the lock is free.

**Check:**
- `cargo test --lib sync::tree` passes;
- `cargo test --test mesh restricted` passes (the existing revoke integration tests);
- `cargo build` shows no warnings.

**Commit:** `native: device-bound text agents; the revoking device persists late marks and compensates`

---

### Step 6 (parallel with 5 and 7): browser driver wiring, `web/src/gossip.rs`, `web/src/tree_sync.rs`

**Files:** `web/src/gossip.rs`, `web/src/tree_sync.rs`.

1. `gossip.rs`, next to `gossip_agent()`:
   ```rust
   /// A device-bound per-session agent (plan-provenance.md): `d<tag>.<random 64-bit session>`.
   pub(crate) fn device_gossip_agent(device: &riftpipe_core::identity::DeviceKey) -> String {
       riftpipe_core::provenance::device_agent(&device.id(), crate::tree_sync::random_u64())
   }
   ```
2. `tree_sync.rs` around line 165: change
   `crate::opfs::restore_syncer(topic, crate::gossip::gossip_agent())` to
   `crate::opfs::restore_syncer(topic, crate::gossip::device_gossip_agent(&load_or_create_device()))`.
   Leave the other `gossip_agent()` call sites (tests and helpers) as they are.
3. `gossip.rs`, next to `TRUST_STORE_PREFIX`/`trust_store_key`:
   - `const LATE_STORE_PREFIX: &str = "riftpipe:late:v1:";`
   - `fn late_store_key(topic: &[u8; 32]) -> String { format!("{LATE_STORE_PREFIX}{}", hex32(topic)) }`
   - `pub(crate) fn load_late(topic: &[u8; 32]) -> LateMarks`: read the item. Decode the hex the
     same way `decode_hex_postcard` does (`(0..hex.len() / 2)` + `u8::from_str_radix`), then
     `LateMarks::decode`. Return `LateMarks::default()` if the item is absent or undecodable.
   - `pub(crate) fn store_late(topic: &[u8; 32], marks: &LateMarks)`: `set_item(key, hex(marks.encode()))`.
4. `gossip.rs`, the compensator lock:
   ```rust
   thread_local! {
       /// Per board: `false` = this tab asked for the compensator Web Lock, `true` = holds it.
       static LATE_LOCKS: std::cell::RefCell<std::collections::HashMap<[u8; 32], bool>> = Default::default();
   }
   /// Wait until this tab is board `topic`'s compensator: the Web Lock `riftpipe-late-<hex topic>`,
   /// held until the tab closes, so only one tab per device ever compensates. `false` if the
   /// browser has no Web Locks API (this tab then never compensates).
   pub(crate) async fn acquire_late_lock(topic: [u8; 32]) -> bool
   ```
   Body:
   1. Loop on `LATE_LOCKS`: `Some(true)` returns true; `Some(false)` waits
      `gloo_timers::future::TimeoutFuture::new(50).await` and loops again; `None` inserts `false`
      and breaks out.
   2. Get `locks = js_sys::Reflect::get(&window.navigator(), &"locks".into())`. If it fails or is
      undefined/null, remove the entry and return false.
   3. Get `request = Reflect::get(&locks, &"request".into())` and `dyn_into::<js_sys::Function>()`.
      If that fails, remove the entry and return false.
   4. Create a `futures_channel::oneshot` pair `(tx, rx)`.
   5. Create
      `granted = wasm_bindgen::closure::Closure::once_into_js(move |_lock: JsValue| -> js_sys::Promise { let _ = tx.send(()); js_sys::Promise::new(&mut |_, _| {}) })`.
      The promise never settles, so the lock stays held.
   6. Call `request.call2(&locks, &JsValue::from_str(&format!("riftpipe-late-{}", hex32(&topic))), &granted)`.
      If it returns `Err`, remove the entry and return false.
   7. If `rx.await` is `Err`, remove the entry and return false. Otherwise set the entry to `true`
      and return true.
5. `gossip.rs`, two helpers next to `land`:
   ```rust
   /// `receive`, with the compensator's marks fresh from the store before and persisted after
   /// (before the change lands or anything is sent).
   fn receive_tracked(topic: [u8; 32], sy: &std::cell::RefCell<riftpipe_core::sync::Syncer>, msg: SyncMsg) -> Applied {
       if sy.borrow().is_compensator() {
           sy.borrow_mut().set_late_marks(load_late(&topic));
       }
       let a = sy.borrow_mut().receive(msg);
       if sy.borrow_mut().take_late_dirty() {
           store_late(&topic, sy.borrow().late_marks());
       }
       a
   }
   /// A trust change may have re-granted a revoked device: drop its marks (store + compensator).
   fn retain_late_marks(topic: [u8; 32], sy: &std::cell::RefCell<riftpipe_core::sync::Syncer>, au: &std::cell::RefCell<Auth>) {
       let mut marks = load_late(&topic);
       let dropped = { let a = au.borrow(); marks.retain_revoked(|d| a.trust.is_authorized(d)) };
       if dropped {
           store_late(&topic, &marks);
       }
       if sy.borrow().is_compensator() {
           sy.borrow_mut().set_late_marks(marks);
       }
   }
   ```
   Replace both `sy.borrow_mut().receive(msg)` calls with `receive_tracked(topic, &sy, msg)`:
   - in `apply_and_broadcast`, around line 1198 (there `sy` is already a reference, so pass `sy`);
   - in the receive loop, around line 1621.
6. `apply_and_broadcast`: the first statement is `retain_late_marks(topic, sy, au);`. In the receive
   loop's `other => { … }` arm: before `let acc = au.borrow_mut().accept(other);` compute
   `let was_trust = matches!(other, MeshMsg::Trust(_));`. After the `mark_claimed_if_due` line add
   `if was_trust { retain_late_marks(topic, &sy, &au); }`.
7. `GossipTreeSync::revoke_device`: inside `Some(acc) =>`, before `self.dispatch(acc);` add:
   ```rust
   {
       let mut s = self.syncer.borrow_mut();
       s.set_late_marks(load_late(&self.topic));
       s.mark_revoked(device);
       if s.take_late_dirty() {
           store_late(&self.topic, s.late_marks());
       }
   }
   ```
8. `GossipTreeSync::new`: right after `let auth = Rc::new(RefCell::new(auth));`, spawn the
   compensator task. Capture clones of `syncer` (the `Rc<RefCell<Syncer>>`), `on_merged` and
   `topic`:
   ```rust
   {
       let (sy, on_merged, topic) = (syncer.clone(), on_merged.clone(), topic);
       wasm_bindgen_futures::spawn_local(async move {
           if !acquire_late_lock(topic).await {
               return;
           }
           let writes = {
               let mut s = sy.borrow_mut();
               s.set_compensator(true);
               s.set_late_marks(load_late(&topic));
               s.settle_late();
               s.compensate_all()
           };
           if sy.borrow_mut().take_late_dirty() {
               store_late(&topic, sy.borrow().late_marks());
           }
           for (path, bytes) in writes {
               let _ = land(topic, &sy, &*on_merged, Applied { change: Some(Change::Write { path: path.clone(), bytes }), replies: Vec::new(), save: Some(path) });
           }
       });
   }
   ```
   If `on_merged` has already been moved by that point, take the clone before the move, the same
   way `on_merged_storage` is taken.

**Tests** (wasm, in `gossip.rs`'s test module, with `#[wasm_bindgen_test]`):
- `late_marks_round_trip_through_local_storage`: for a random topic, `load_late` is the default.
  Store a mark for `[3; 32]`; `load_late` returns it. Remove the key at the end.
- `the_late_lock_is_reentrant_within_a_tab`: for a random topic,
  `acquire_late_lock(topic).await` is true. A second call returns true within 1 s; race it against
  `gloo_timers::future::TimeoutFuture::new(1000)` with `futures::future::select` and fail on
  timeout.
- `tree_sync.rs` `session_agents_are_64_bit`: add a check that
  `crate::gossip::device_gossip_agent(&load_or_create_device())` has length 34 and
  `riftpipe_core::provenance::agent_tag` gives `Some(device_tag(...))` for it.

**Check:** `web/test-headless.sh` passes. It is the only valid check for `web/`, per agent.md.

**Commit:** `web: device-bound text agents; the revoking tab's compensator lock, late-mark store and hooks`

---

### Step 7 (parallel with 5 and 6): docs

**Files:** `SECURITY.md`, `docs/security/architecture.md`, `docs/planned/roadmap.md`, `PROJECT.md`.

1. `SECURITY.md`, the bullet **"What a revoked device sees."** Replace the sentence starting
   "A write it made before a peer saw the revoke can survive: …" and ending "… peers that had
   already revoked it." with:

   > A **text** edit it made after the revoke, but that reached a member before the member saw the
   > revoke, is accepted there and re-sent under the member's signature. Each text op still names
   > its author device: the CRDT agent is `d<device tag>.<session>`. The Admin device that signed
   > the revoke took a snapshot of the revoked device's ops it already held, so it removes every
   > later op from that device when it receives it, using an ordinary edit (late insertions
   > deleted, late deletions restored). That edit then reaches everyone. Until the revoker next
   > syncs, those edits stay visible on the peers that took them in. Not covered yet: LWW files,
   > `row.toml` records, `.wal` logs, images and file deletes, which a member can still re-send
   > without the author.

2. Add a subsection right after that bullet list (before `## General access (protocol v7)`):
   `### Late edits from a revoked device (provenance, phase 1)`. Its content:
   - **Stops:** an honest-but-revoked device, meaning a removed member or a lost device that keeps
     editing offline through the normal app.
   - **Does not stop:** a malicious holder of the revoked key. Agent names aren't signed per op, so
     during the propagation window it can label ops with another device's agent name, and those
     survive. A revoked device running a build older than this change uses random agent names and
     isn't covered.
   - **Who compensates:** only the device that signed the revoke, and within it one session: an
     flock on `.riftpipe-sync/<board>/late.lock` natively, a Web Lock per board in the browser.
     Its snapshot lives in `.riftpipe-sync/<board>/late.bin` natively and in localStorage
     `riftpipe:late:v1:<topic>` in the browser. Re-granting the device drops the snapshot.
   - **If that device is gone for good:** another Admin re-revokes from a CLI device,
     `riftpipe revoke <dir> <device id>`. That device takes over from its own current view: late
     edits it already holds stay. Don't re-revoke while the original revoker is still in use,
     because both would then restore late deletions (duplicated text).
3. `docs/security/architecture.md`, the **"Revoked member:"** bullet: after "Its own writes are
   rejected everywhere immediately (once the revoke propagates);" insert "its late **text** edits
   that a member accepted and re-sent are removed by the revoking device (SECURITY.md §"Late
   edits from a revoked device");".
4. `docs/planned/roadmap.md`: after the "**CLI request/approve — done.**" bullet, add a bullet:
   "**Revoked-device provenance, phase 1 — done (text).** Device-bound text agents; the revoker
   snapshots and compensates a revoked device's late text edits (plan-provenance.md). Phase 2
   (per-op device signatures, all content kinds, wire v8) is a follow-up card."
5. `PROJECT.md`: in its TODO list, add "Provenance phase 2: per-op device signatures for
   LWW/records/WAL/images/Delete (wire v8), see plan-provenance.md § Out of scope."

**Check:**
- `git diff --stat` shows only these four files;
- `grep -n "Late edits from a revoked device" SECURITY.md docs/security/architecture.md` finds
  both mentions;
- no mermaid was touched, so `mmdc` is not needed.

**Commit:** `docs: revoked-device provenance phase 1 — what it stops, what it doesn't, who compensates`

---

## 4. Out of scope (Phase 2: one follow-up card)

**Phase 2: per-op device signatures on wire v8.** The author signs every content unit itself, and
relays forward C's **original signed envelopes** verbatim instead of re-encoding them under their
own signature. C can then no longer claim another agent's name or forge its seq at the revoke. The
same envelopes carry authorship for the kinds Phase 1 leaves out:
- LWW files (`Lww`);
- records (`Record` fields);
- `.wal` frames;
- image tile patches (`StratDelta`);
- tree `Delete`/`Restore` tombstones.

Each needs an appended wire-v8 variant, a durable-record format bump, a runner-up value per
path/field (so dropping a late LWW or record value can fall back to the previous one), and a
removal rule per kind.

Rough size: **about 14 steps**:
1. envelope type and signing;
2. per-unit envelope store;
3. text TextDelta envelopes;
4. LWW;
5. records with runner-up;
6. WAL;
7. images;
8. Delete/Restore;
9. durable-record v2 and migration;
10. `PROTOCOL_VERSION` 8 and compat tests;
11. the native driver;
12. the browser driver;
13. the e2e mesh test;
14. docs.

Also out of scope here:
- an end-to-end `tests/mesh.rs` scenario over a real mesh. Making a member accept the revokee's
  write before the revoke can't be done deterministically over live gossip; steps 4 and 5 cover it
  at the Syncer and TreePeer level;
- a browser UI to re-revoke a device that was already revoked;
- deleting a file that consists only of late text: compensation leaves it empty rather than issuing
  a `Delete`.
