# Plan: Option (a) — Lock-Free App Text Reads When No Intent Exists (`riftpipe/tk_fac7070c`)

**Goal:** Allow app text reads (`readFile`, `readFileBytes`, `readFileIn`, `readFileBytesIn` → `recovery::read_fenced_text`) to skip the per-board cross-tab recovery lock when the recovery ledger names no intent and no direct text writer is active for `path`, while preserving #62 soundness per the PR #99 soundness addendum (`option-a-soundness-addendum-tk_37b39ae6.md`) and the OPFS writer audit (`tk_f4218ad7`).

**Base commit inspected:** `fc84512c` (`riftpipe 0.1.15`), `riftboard` `15d78ae`.

**Key invariants (do not violate):**
- Do **not** change `RECOVERY_MAGIC` (`"riftpipe-recovery-v2"`).
- Do **not** add fields to `riftpipe_core::recovery::RecoveryState` (`decode_checked` enforces canonical `state.encode() == bytes`, so older builds would fail to decode it and fall back to raw reads).
- Store the monotonic counter, bounded per-path ring, and direct-writer `in_flight` set in a **sidecar key** (`text-activity-<hex>`) inside the existing `BOARDS` object store of the `RECOVERY_MAGIC` IndexedDB database, updated atomically in the **same strict `readwrite` transaction** as `plan`/`stage` (and in strict `readwrite` transactions bracketing direct text writes).
- Reuse `recovery.rs`'s existing tab-wide long-lived IndexedDB connection (`DATABASE`, added in `100dd7df` / v0.1.13) for all read-only app-read transactions — never open a connection per read.
- **App reads only:** only [web/src/file.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/file.rs#L30-L38) (`read_bytes_in` → `recovery::read_fenced_text`) takes the lock-free fast path. The mesh lane (`web/src/gossip/text_recovery.rs`), `RecoveryLock::read_visible_text`, `opfs::read_text_path_checked`, and every write-decision read **never** take the fast path.

---

## Writer Re-Audit (Verified Against `fc84512c`)

Every production OPFS mutating call (`write_text_path_checked`, `remove_text_path_checked`, `write_path*`, `remove_path*`, `write_bytes*`, `write_text`, `remove_entry`, `create_writable`, `opfs_write`) across `web/src/` was re-checked. The 6 intent-less `.md` writers from the `tk_f4218ad7` audit are complete (no 7th production `.md` writer exists); line numbers updated to `fc84512c`:

| # | Writer | Current `file:line` | Fix |
|---|---|---|---|
| 1 | `RecoveryLock::plan_text` (`CreateUntrackedEmpty` / `RemoveUntrackedEmpty`) | [recovery.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/recovery.rs#L865-L872) | Bracket OPFS write/remove with `self.with_direct_text_write(path, ...)` |
| 2 | `file::produce_text` pair-link save/remove (`link == true`) | [file.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/file.rs#L59-L67) | Bracket OPFS write/remove with `lock.with_direct_text_write(&path, ...)` |
| 3 | `opfs::install_pair_text` (caller `TreeSync::apply_board_inbound`) | [opfs.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/opfs.rs#L924-L940), [tree_sync.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/tree_sync.rs#L1070) | Pass `lock: &RecoveryLock`; bracket OPFS write/remove with `lock.with_direct_text_write(path, ...)` after the stale-checkout check |
| 4 | `opfs::restore_quarantined` text branch | [opfs.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/opfs.rs#L1515-L1531) (`:1526-1527`) | Bracket `write_text_path_checked` + `remove_path_under` with `lock.with_direct_text_write(&path, ...)` |
| 5 | `opfs::adopt_legacy_root` → `opfs::move_entries` text branch | [opfs.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/opfs.rs#L1556-L1561) (`:1560`) | Change `is_text_path(&path)` to `addresses_text(&path)` and bracket `write_text_path_checked` with `lock.with_direct_text_write(&path, ...)` |
| 6 | `opfs::drain_writes` text branch | [opfs.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/opfs.rs#L1066-L1091) (`:1071-1088`) | Validate `valid_text_path(&text_path)`; when `w.file.is_some()`, bracket **both** `w.file` and `w.record` inside `lock.with_direct_text_write(&text_path, ...)` so a lock-free reader never observes the file before its `.rec` lands |

Two additional edge cases caught during re-audit and handled by this plan:
1. **`TextEffect::Finish` follow-up plan ([recovery.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/recovery.rs#L1175)):** `access_unmeasured` automatically diffs `old` vs `new` `RecoveryState::text_intents()` inside the same strict transaction, so `s.finish(...)` + `s.plan(*next)` in one transaction is automatically recorded in `TextActivity` alongside `plan_text` (`:842`), `record_pending_remove` (`:968`), and `TextEffect::Stage` (`:1056`).
2. **Non-canonical path aliases (`"card.md/"`, `"a//b.md"`):** `file::read_bytes_in` routes `addresses_text(&path)` to `read_fenced_text`. The fast path checks `valid_text_path(&path)` first (falling back to the locked path if invalid) and walks OPFS strictly via `text_leaf` + `checked_parent`, never skipping empty path segments.

---

## Parallelism Map

- **Sequential backbone:** Step 1 → (Steps 2, 3 in parallel) → Step 4 → Step 5 → Step 6 → Step 7 → Step 8 → Step 9 → Step 10.
- **Parallelizable pair:** **Step 2** (`web/src/recovery.rs`, `web/src/file.rs`) and **Step 3** (`web/src/opfs.rs`, `web/src/tree_sync.rs`) touch disjoint files and can run in parallel once Step 1 is committed.

---

## Steps

### Step 1 (`agy`) — Add `TextActivity` sidecar, automatic `plan`/`stage` counter+ring updates, and `with_direct_text_write`

- **Files:** [web/src/recovery.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/recovery.rs)
- **Changes:**
  1. Add constants and key helper near `record_token_key` (`:295`):
     - `const TEXT_ACTIVITY_MAGIC: &str = "riftpipe-text-activity-v1";`
     - `const TEXT_ACTIVITY_RING_CAP: usize = 128;`
     - `fn text_activity_key(topic: &[u8; 32]) -> String { format!("text-activity-{}", board_key(topic)) }`
  2. Define `TextActivity` (`#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]`):
     - Fields: `seq: u64`, `ring: Vec<(u64, String)>`, `in_flight: std::collections::BTreeSet<String>`.
     - Methods:
       - `fn encode(&self) -> Vec<u8>` using `postcard::to_allocvec(&(TEXT_ACTIVITY_MAGIC, self)).expect("encode text activity")`.
      - `fn decode(bytes: &[u8]) -> Result<Self, JsValue>`: decode with `postcard::take_from_bytes::<(&str, TextActivity)>(bytes)`; reject if `magic != TEXT_ACTIVITY_MAGIC`, `!rest.is_empty()`, `activity.ring.len() > TEXT_ACTIVITY_RING_CAP`, `(activity.seq > 0 && activity.ring.is_empty())`, `activity.ring.first().is_some_and(|(s, _)| *s == 0)`, or `ring` is non-empty and does not form strictly contiguous `seq` values ending at `activity.seq` (`ring.last().0 == activity.seq` and each `w[1].0 == w[0].0 + 1`).
       - `fn record_event(&mut self, path: &str) -> Result<(), JsValue>`: `let next = self.seq.checked_add(1).ok_or_else(|| error("text activity counter overflow"))?; self.seq = next; if self.ring.len() >= TEXT_ACTIVITY_RING_CAP { let excess = self.ring.len() + 1 - TEXT_ACTIVITY_RING_CAP; self.ring.drain(..excess); } self.ring.push((next, path.to_owned())); Ok(())`.
       - `fn unchanged_for_path(&self, since_seq: u64, path: &str) -> bool`:
         - If `self.seq < since_seq`, return `false`.
         - If `self.seq == since_seq`, return `true`.
         - Let `needed = self.seq - since_seq`; convert to `usize` (`Err` → `false`); if `self.ring.len() < needed`, return `false`.
         - Iterate `tail = &self.ring[self.ring.len() - needed..]`: check each `(s, p)` has `*s == expected` (starting at `since_seq + 1`, incrementing by 1) AND `p != path`. Return `true` only if all match.
  3. Add helper `fn intent_activity_paths(old: Option<&RecoveryState>, new: &RecoveryState) -> Vec<String>`:
     - For `(path, intent)` in `new.text_intents()`:
       - `let prev = old.and_then(|s| s.text_intents().get(path));`
       - `let planned = prev.is_none_or(|p| p.id() != intent.id());`
       - `let staged = matches!(intent.phase(), ProjectionPhase::Staged(_)) && prev.is_some_and(|p| p.phase() != intent.phase());`
       - If `planned || staged`, push `path.clone()`.
  4. Update `RecoveryLock::access_unmeasured` (`:451-534`):
     - When `write == true`: submit **two** cursor requests in the same strict `readwrite` transaction on `BOARDS` in order:
       1. `let state_req = store.open_cursor_with_range(&key)?;`
       2. `let activity_key: JsValue = text_activity_key(&topic).into();`
       3. `let activity_req = store.open_cursor_with_range(&activity_key)?;`
     - Attach `onsuccess` to `activity_req` (IndexedDB guarantees `state_req` has already completed when `activity_req.onsuccess` fires).
     - Clone `old` before passing to `change(old)`.
     - When `write` and `let Some(state) = output.0.as_ref()`:
       - Keep existing `RecoveryState` encode + round-trip decode + `store.put_with_key(..., &key)?`.
       - Compute `let changed = intent_activity_paths(old_snapshot.as_ref(), state);`.
       - If `!changed.is_empty()`: decode `activity` from `activity_req.result()` (null cursor → `TextActivity::default()`, else `Uint8Array` → `TextActivity::decode`), call `activity.record_event(&p)?` for each `p` in `changed`, and call `store.put_with_key(&Uint8Array::from(activity.encode().as_slice()), &activity_key)?` in the **same** strict transaction.
     - Keep `fail_next_write(&topic)` aborting the entire transaction (rolling back both keys atomically).
     - When `write == false`: keep the single `state_req` path unchanged (no extra cursor for locked reads).
  5. Add direct-writer bracketing methods on `RecoveryLock`:
     - `async fn mutate_text_activity(&self, mutate: impl FnOnce(&mut TextActivity) -> Result<(), JsValue> + 'static) -> Result<(), JsValue>`: opens one `strict_write_transaction` on `BOARDS`, opens cursor on `text_activity_key(&self.topic)`, decodes `TextActivity` (absent → default, corrupt → `Err` + abort), runs `mutate(&mut activity)?`, puts encoded bytes back, aborts if `fail_next_write(&self.topic)`, awaits `transaction_done(&tx)`.
     - `pub(crate) async fn with_direct_text_write<T>(&self, path: &str, op: impl Future<Output = Result<T, JsValue>>) -> Result<T, JsValue>`:
       1. Validate `if !valid_text_path(path) { return Err(error("invalid recovery text path")); }`.
       2. `begin`: `self.mutate_text_activity({ let p = path.to_owned(); move |a| { a.record_event(&p)?; a.in_flight.insert(p); Ok(()) } }).await?;`.
       3. `let outcome = op.await;`.
       4. `end`: `let ended = self.mutate_text_activity({ let p = path.to_owned(); move |a| { a.in_flight.remove(&p); a.record_event(&p)?; Ok(()) } }).await;`.
       5. Match `(outcome, ended)`: `(Ok(v), Ok(())) => Ok(v)`, `(Ok(_), Err(e)) => Err(e)`, `(Err(e), _) => Err(e)` (if `op` failed and `end` also failed, log `end` with `console::warn_1` and return `Err(e)`).
     - `pub(crate) async fn clear_stale_in_flight(&self) -> Result<(), JsValue>`:
       - Read `text_activity_key(&self.topic)` in a `readonly` tx; if absent or `in_flight.is_empty()`, return `Ok(())` without opening a write tx.
       - Otherwise open a strict write tx, drain `in_flight` (calling `record_event(&p)?` for each cleared path), and put updated `TextActivity`.
  6. Add unit tests in `web/src/recovery.rs` `mod tests`:
    - `text_activity_roundtrip_and_unchanged_for_path` (encode/decode, corrupt rejection including `(seq > 0, ring: [])` and `ring[0].0 == 0`, `unchanged_for_path` for same path, other path, ring overflow/gap, counter reset).
    - `text_activity_bumps_atomically_on_plan_and_stage_and_rolls_back_on_abort` (plan bumps seq + ring; stage bumps seq + ring; `TextEffect::Finish` + follow-up `s.plan(*next)` in one tx bumps seq + ring; aborted tx leaves both `RecoveryState` and `TextActivity` untouched; trust/cut-only `lock.update` does not bump `TextActivity`).
- **Check:** `deploy/hal-check.sh -- 'bash web/test-headless.sh text_activity'` — both new tests pass.
- **Commit message:** `web/recovery: add TextActivity counter, per-path ring, and direct-write marker`

---

### Step 2 (`agy`, parallel with Step 3) — Route intent-less text writers #1 and #2 through `with_direct_text_write`

- **Files:** [web/src/recovery.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/recovery.rs), [web/src/file.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/file.rs)
- **Changes:**
  1. **Writer #1 — `RecoveryLock::plan_text` (`web/src/recovery.rs:865-872`):**
     - Replace `TextDraft::CreateUntrackedEmpty` arm:
       ```rust
       TextDraft::CreateUntrackedEmpty => {
           self.with_direct_text_write(path, opfs::write_text_path_checked(&self.topic, path, ""))
               .await?;
           Ok(Some(no_change(scratch.durable(path), true)))
       }
       ```
     - Replace `TextDraft::RemoveUntrackedEmpty` arm:
       ```rust
       TextDraft::RemoveUntrackedEmpty => {
           let removed = self
               .with_direct_text_write(path, opfs::remove_text_path_checked(&self.topic, path))
               .await?;
           Ok(Some(no_change(scratch.durable(path), removed)))
       }
       ```
  2. **Writer #2 — `file::produce_text` pair-link branch (`web/src/file.rs:41-80`):**
     - Factor `produce_text` so the body lives in `async fn produce_text_for_mode(topic: [u8; 32], path: String, snapshot: Option<String>, link: bool) -> Result<bool, JsValue>` (called by `produce_text` with `crate::tree_sync::link_sync_up()`; gives Step 6 a clean `#[cfg(test)]` entry point for `link = true` without mutating global `SYNC`).
     - Inside `if link` (`web/src/file.rs:59-67`), wrap the write/remove in `lock.with_direct_text_write(&path, ...)`:
       ```rust
       if link {
           lock.require_unreserved_text(device, &path).await?;
           return lock
               .with_direct_text_write(&path, async {
                   match input {
                       TextInput::Save(text) => opfs::write_text_path_checked(&topic, &path, &text)
                           .await
                           .map(|()| Some(true)),
                       TextInput::Remove => opfs::remove_text_path_checked(&topic, &path)
                           .await
                           .map(Some),
                       _ => unreachable!("file API text producer"),
                   }
               })
               .await;
       }
       ```
- **Check:** `deploy/hal-check.sh -- 'bash web/test-headless.sh recovery_web'` — all existing `recovery_web*` tests pass.
- **Commit message:** `web: mark untracked-empty and pair-link text writes in TextActivity`

---

### Step 3 (`agy`, parallel with Step 2) — Route intent-less text writers #3, #4, #5, and #6 through `with_direct_text_write`

- **Files:** [web/src/opfs.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/opfs.rs), [web/src/tree_sync.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/tree_sync.rs)
- **Changes:**
  1. **Writer #3 — `opfs::install_pair_text` (`web/src/opfs.rs:924-940` and `web/src/tree_sync.rs:1070`):**
     - Change signature to:
       `pub(crate) async fn install_pair_text(lock: &crate::recovery::RecoveryLock, topic: [u8; 32], change: &riftpipe_core::sync::Change, before: &Lookup<String>) -> Result<(), JsValue>`
     - Keep the stale-checkout check (`current != before || matches!(current, Lookup::Unreadable(_))`) **before** calling `with_direct_text_write`, so stale pair merges don't bump `TextActivity`.
     - Wrap the `match change` OPFS write/remove in `lock.with_direct_text_write(path, async { ... }).await`.
     - Update caller at `web/src/tree_sync.rs:1070`: `crate::opfs::install_pair_text(&lock, board, change, &before).await?;`.
     - Update existing test at `web/src/opfs.rs:2192-2198` (`recovery_web_stale_pair_projection_preserves_new_checkout`): bind `move |lock|` and pass `&lock`.
  2. **Writer #4 — `opfs::restore_quarantined` text branch (`web/src/opfs.rs:1515-1531`):**
     - Wrap lines `1526-1527` (`write_text_path_checked` + `remove_path_under`) in:
       ```rust
       lock.with_direct_text_write(&path, async {
           write_text_path_checked(&topic, &path, &text).await?;
           remove_path_under(&q, &path).await?;
           Ok(())
       }).await?;
       ```
  3. **Writer #5 — `opfs::adopt_legacy_root` → `opfs::move_entries` text branch (`web/src/opfs.rs:1556-1561`):**
     - Change `is_text_path(&path)` to `addresses_text(&path)`.
     - Wrap `write_text_path_checked(&topic, &path, &text)` in `lock.with_direct_text_write(&path, write_text_path_checked(&topic, &path, &text)).await`.
  4. **Writer #6 — `opfs::drain_writes` text branch (`web/src/opfs.rs:1066-1091`):**
     - Inside `with_recovery_lock(topic, move |lock| async move { ... })`:
       - First validate `if !valid_text_path(&text_path) { return Err(JsValue::from_str("invalid recovery text path")); }`.
       - Call `lock.require_unreserved_text(device, &text_path).await?;`.
       - Put `w.file` then `w.record` into an `apply_ops` async block (keeping `write_path_in` / `remove_text_path_checked` and `write_record_checked` / `record_write_starts`..`record_write_ends`).
       - If `w.file.is_some()`, execute `apply_ops` inside `lock.with_direct_text_write(&text_path, apply_ops).await?` (so a lock-free reader cannot observe the file before its `.rec` lands). If `w.file.is_none()` (record-only, e.g., `queue_record_removal`), run `apply_ops.await?` directly.
- **Check:** `deploy/hal-check.sh -- 'bash web/test-headless.sh opfs::tests'` — all existing `opfs` tests pass.
- **Commit message:** `web/opfs: mark pair, quarantine, legacy-root, and drain_writes text mutations in TextActivity`

---

### Step 4 (`agy`) — Older-build gate via shared `riftpipe-v2-<topic>` lifetime lock

- **Files:** [web/src/recovery.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/recovery.rs), [web/src/gossip.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/gossip.rs), [web/src/gossip/text_recovery.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/gossip/text_recovery.rs)
- **Changes:**
  1. **Lock names & query helper (`web/src/recovery.rs`):**
     - Add:
       - `pub(crate) fn late_lock_name(topic: &[u8; 32]) -> String { format!("riftpipe-late-{}", board_key(topic)) }`
       - `pub(crate) fn v2_lock_name(topic: &[u8; 32]) -> String { format!("riftpipe-v2-{}", board_key(topic)) }`
     - Add `pub(crate) async fn older_build_present(topic: &[u8; 32]) -> bool`: calls `navigator_locks()` (returns `true` on `Err`) then `older_build_present_in(&locks, topic).await`.
     - Add `pub(crate) async fn older_build_present_in(locks: &JsValue, topic: &[u8; 32]) -> bool`:
       - Calls `locks.query()`. If `query` is missing, not a `Function`, throws, or its returned promise rejects → **fail closed (`return true`)**.
       - Reads `held` and `pending` arrays from the snapshot (if either is missing/not an array → **fail closed (`return true`)**).
       - Builds `v2_clients: HashSet<String>` of all non-empty `clientId` strings in `held` whose `name == v2_lock_name(topic)` AND `mode == "shared"`.
      - Scans every entry in `held` and `pending`: if `entry.name == late_lock_name(topic) || entry.name == lock_name(topic)`, checks `clientId` is a non-empty string present in `v2_clients`; if not → `return true`.
      - Otherwise `return false`.
  2. **Hold shared `riftpipe-v2-<topic>` around `with_recovery_lock_in` (`web/src/recovery.rs:91-120`):**
     - Acquire `v2_lock_name(&topic)` with `{ mode: "shared" }` on `locks` before requesting `lock_name(&topic)` inside its callback, holding the shared `riftpipe-v2-<topic>` lock for the entire duration of `with_recovery_lock_in` (both while pending on `riftpipe-recovery-v2-<topic>` and while holding it). Any offline, pair-link, or restoring older-build tab holding or waiting on `riftpipe-recovery-v2-<topic>` without `riftpipe-v2-<topic>` therefore counts as an older build. (Preserve error propagation when `locks.request` throws or rejects.)
  3. **Acquire `riftpipe-v2-<topic>` before `riftpipe-late-<topic>` (`web/src/gossip.rs:1340-1429`):**
     - Update `LateLease::start` (`gossip.rs:1347`):
       - Use `crate::recovery::v2_lock_name(&topic)` and `crate::recovery::late_lock_name(&topic)`.
       - Add helper `request_shared_v2_lock(name: &str, signal: &web_sys::AbortSignal) -> Option<futures_channel::oneshot::Sender<()>>` that requests `name` with `{ mode: "shared", signal }` and resolves once the shared lock callback runs, returning `v2_release_tx` (`None` if aborted/failed).
       - In `acquire`:
         1. Await `request_shared_v2_lock(&v2_name, &signal)` **first**. If `None`, return `None` without ever requesting `riftpipe-late-<topic>`.
         2. Only once `riftpipe-v2-<topic>` is held, run `request_late_lock(&late_name, true, ...)` then `request_late_lock(&late_name, false, ...)`, capturing the `late` request `Promise` so `v2_release_tx` is held until the `late` request `Promise` fully settles (`spawn_local(async move { let _ = JsFuture::from(late_promise).await; drop(v2_release_tx); })` when granted, or dropped on error/abort).
         3. Guarantees **zero window** on startup or shutdown where a new build holds/waits on `riftpipe-late-<topic>` without holding `riftpipe-v2-<topic>`.
  4. **Gate `KNOWN_RECORDS` cache on `older_build_present` (`web/src/gossip/text_recovery.rs:510-555`):**
     - In `checked_publication_locked` (`:514`) and `checked_reply_locked` (`:549`):
       ```rust
       let token = if recovery::older_build_present(&self.topic).await {
           opfs::forget_known_records(&self.topic);
           None
       } else {
           lock.record_token().await?
       };
       ```
- **Check:** `deploy/hal-check.sh -- 'bash web/test-headless.sh the_late_lock_cancels_a_departed_waiter_and_hands_over'` and `deploy/hal-check.sh -- 'bash web/test-headless.sh recovery_web_takes_over_when_lifetime_lock_holder_closes'` — both pass.
- **Commit message:** `web: gate fast paths behind shared riftpipe-v2 lifetime lock`

---

### Step 5 (`agy`) — Implement lock-free app text reader fast path (`read_fenced_text`)

- **Files:** [web/src/opfs.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/opfs.rs), [web/src/recovery.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/recovery.rs)
- **Changes:**
  1. **Strict single-attempt byte reader (`web/src/opfs.rs`):**
     - Near `read_text_path_checked` (`:348`), add:
       ```rust
       /// Strict, single-attempt byte read for an unlocked app text read (`valid_text_path` checked):
       /// walks `checked_parent` (no empty-component skipping) and calls [`read_checked_bytes`]
       /// (`getFile` + `arrayBuffer`) with no `NotReadableError` retry loop so concurrent writes
       /// fall back to `RecoveryLock` immediately.
       /// Returns `Ok(None)` only when the board/parent/file is absent (`NotFoundError`),
       /// `Ok(Some(bytes))` once `arrayBuffer` resolves, or `Err(e)` on any read error
       /// (including `NotReadableError`).
       pub(crate) async fn read_text_bytes_unlocked(
           topic: &[u8; 32],
           path: &str,
       ) -> Result<Option<Vec<u8>>, JsValue> {
           let t = crate::perf::start();
           let result = async {
               let name = text_leaf(path)?;
               if fail_recovery_io(topic, path, RecoveryIo::ReadText) {
                   return Err(web_sys::DomException::new_with_message_and_name(
                       "injected OPFS read failure",
                       "NotReadableError",
                   )
                   .map(JsValue::from)
                   .unwrap_or_else(|_| JsValue::from_str("NotReadableError")));
               }
               let Some(parent) = checked_parent(topic, path).await? else {
                   return Ok(None);
               };
               read_checked_bytes(&parent, name).await
           }
           .await;
           crate::perf::measure("opfs:read-text", t);
           result
       }
       ```
  2. **Unlocked ledger + activity + record-token snapshot reader (`web/src/recovery.rs`):**
     - Add `enum UnlockedSnapshot { Ready { state: RecoveryState, activity: TextActivity, record_token: Option<String> }, MissingLedger }`.
     - Add `async fn read_unlocked_snapshot(topic: [u8; 32], device: DeviceId) -> Result<UnlockedSnapshot, JsValue>`:
       - Uses `transaction(|db| db.transaction_with_str(BOARDS)).await?` (reuses the long-lived `DATABASE` connection; no new connection opened).
       - Submits three requests in order in that single `readonly` transaction: `open_cursor_with_range` on `board_key(&topic)`, `open_cursor_with_range` on `text_activity_key(&topic)`, and `open_cursor_with_range` on `record_token_key(&topic)`.
       - In `token_req.onsuccess` (the last request in the tx):
         - If `state_req` cursor is null → `Ok(UnlockedSnapshot::MissingLedger)`.
         - Else decode `RecoveryState::decode(&bytes, &topic, &device)?`.
         - Decode `activity_req` cursor (null → `TextActivity::default()`, else `TextActivity::decode(&bytes)?`).
         - Decode `token_req` cursor (`result().ok()` cursor value `as_string()` → `Option<String>`).
         - Return `Ok(UnlockedSnapshot::Ready { state, activity, record_token })`.
       - Await transaction completion (matching `access_unmeasured`'s oneshot pattern).
  3. **Unlocked fast path with test hooks (`web/src/recovery.rs:1319-1370`):**
     - Add `enum FastRead { Hit(Option<String>), Fallback { saw_in_flight: bool } }`.
     - Add `#[cfg(test)]` counters `UNLOCKED_READ_HITS` and `UNLOCKED_READ_FALLBACKS` (`HashMap<[u8; 32], usize>`) with getters `unlocked_read_hits(&[u8; 32])` and `unlocked_read_fallbacks(&[u8; 32])`.
     - Add `async fn try_read_unlocked_text<F1, F2>(locks: &JsValue, topic: [u8; 32], device: DeviceId, path: &str, after_first_ledger: F1, after_opfs_read: F2) -> FastRead` where `F1: Future<Output = ()>`, `F2: Future<Output = ()>`:
       1. If `!valid_text_path(path)` → `return FastRead::Fallback { saw_in_flight: false }`.
       2. If `older_build_present_in(locks, &topic).await` → `return FastRead::Fallback { saw_in_flight: false }`.
       3. **R1:** `let Ok(UnlockedSnapshot::Ready { state: s1, activity: a1, record_token: token1 }) = read_unlocked_snapshot(topic, device).await else { return FastRead::Fallback { saw_in_flight: false }; };`.
       4. If `s1.text_intents().contains_key(path)` → `return FastRead::Fallback { saw_in_flight: !a1.in_flight.is_empty() }`.
       5. If `a1.in_flight.contains(path)` → `return FastRead::Fallback { saw_in_flight: true }`.
       6. `let seq1 = a1.seq;`.
       7. `after_first_ledger.await;` (production passes `std::future::ready(())`).
       8. **R2 (OPFS read — single-attempt `getFile` + `arrayBuffer`):**
          - `let bytes = match opfs::read_text_bytes_unlocked(&topic, path).await { Ok(b) => b, Err(_) => return FastRead::Fallback { saw_in_flight: false } };`.
          - Decode candidate text **before** R3 (so `arrayBuffer` has fully resolved):
            - `None` → `let text = None;`
            - `Some(b) if b.is_empty()` → `return FastRead::Fallback { saw_in_flight: false }` (0-byte file falls back to lock).
            - `Some(b)` → `let Ok(s) = String::from_utf8(b) else { return FastRead::Fallback { saw_in_flight: false }; }; let text = Some(s);`.
       9. `after_opfs_read.await;` (production passes `std::future::ready(())`).
       10. If `older_build_present_in(locks, &topic).await` → `return FastRead::Fallback { saw_in_flight: false }`.
       11. **R3 (second read-only IDB tx, started strictly AFTER `arrayBuffer` resolved):**
           - `let Ok(UnlockedSnapshot::Ready { state: s2, activity: a2, record_token: token2 }) = read_unlocked_snapshot(topic, device).await else { return FastRead::Fallback { saw_in_flight: false }; };`.
           - If `s2.text_intents().contains_key(path)` → `return FastRead::Fallback { saw_in_flight: !a2.in_flight.is_empty() }`.
           - If `a2.in_flight.contains(path)` → `return FastRead::Fallback { saw_in_flight: true }`.
           - If `token1 != token2` → `return FastRead::Fallback { saw_in_flight: !a2.in_flight.is_empty() }` (closes the R1–R3 window for `0.1.13–0.1.15` offline/restore `plan → WriteRecord → Project → Finish` cycles).
           - If `!a2.unchanged_for_path(seq1, path)` → `return FastRead::Fallback { saw_in_flight: !a2.in_flight.is_empty() }`.
       12. Return `FastRead::Hit(text)`.
     - Update `read_fenced_text_in` to delegate to `pub(crate) async fn read_fenced_text_with_hooks(...)`:
       - When `locks` is `Ok(ref l)`: call `try_read_unlocked_text(...)`:
         - `FastRead::Hit(text)`: record `crate::perf::measure("recovery:read-unlocked-hit", t)`, increment `UNLOCKED_READ_HITS` in `#[cfg(test)]`, and **return `text`** without acquiring `RecoveryLock` or incrementing `APP_READS_WAITING`.
         - `FastRead::Fallback { saw_in_flight }`: record `crate::perf::measure("recovery:read-unlocked-fallback", t)`, increment `UNLOCKED_READ_FALLBACKS` in `#[cfg(test)]`, and proceed to the existing locked path (`WaitingAppRead::new(topic)` + `with_recovery_lock_in`). Inside the locked closure, if `saw_in_flight`, call `let _ = lock.clear_stale_in_flight().await;` before `lock.load_or_new(device)` so any crashed direct writer's stale marker self-heals on first fallback.
       - Confirm `RecoveryLock::read_visible_text` (`:1226`), `opfs::read_text_path_checked`, and `gossip/text_recovery.rs` are **not** modified to call `read_fenced_text`.
- **Check:** `deploy/hal-check.sh -- 'bash web/test-headless.sh fenced_read_stops_waiting_when_the_lock_request_fails'` and `deploy/hal-check.sh -- 'bash web/test-headless.sh read_another_board_and_link_topic'` — both pass.
- **Commit message:** `web/recovery: add lock-free app text read fast path with double-checked ledger counter and ring`

---

### Step 6 (`pi`) — Soundness, interleaving, per-writer, and older-build tests

- **Files:** [web/src/recovery.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/recovery.rs), [web/src/file.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/file.rs), [web/src/gossip/text_recovery.rs](file:///Users/earv1/Documents/git/personal/riftpipe/main/web/src/gossip/text_recovery.rs)
- **Changes:** Add the following `#[wasm_bindgen_test]` tests (using real OPFS, real IndexedDB, and real Chromium Web Locks / iframes):
  1. **Required interleaving test (`web/src/recovery.rs`):**
     - `unlocked_read_falls_back_on_interleaved_plan_project_rollback_clear`:
       - Seed `CARD = "card.md"` with `"before\n"`, its committed `DurablePath` record `before_rec`, and an initialized `RecoveryState` in IDB (empty `text_intents()`).
       - Call `read_fenced_text_with_hooks(navigator_locks(), topic, CARD.into(), after_r1, after_opfs)`:
         - `after_r1`: under `with_recovery_lock`, set `stop_after(topic, CARD, TextBarrier::Project)` and run `resume_text_locked(..., TextInput::Save("projected\n".into()), ...)` so OPFS now holds `"projected\n"` and `TextActivity` bumped (`plan` + `stage`).
         - R2 reads `"projected\n"` from OPFS.
         - `after_opfs`: under `with_recovery_lock`, roll OPFS file + record back to `"before\n"` / `before_rec` and clear `CARD`'s intent from `RecoveryState` so `RecoveryState.text_intents()` is **empty again** (matching R1).
      - Assert `r1_ran` and `opfs_ran` are both `true` (so an early fallback cannot pass vacuously), result is `Some("before\n".into())` (never `"projected\n"`), `unlocked_read_fallbacks(&topic) == 1`, `unlocked_read_hits(&topic) == 0`.
    - `unlocked_read_falls_back_on_interleaved_finish_followup_plan`:
      - Between R1 and R3 (`after_r1`), run `TextEffect::Finish` + follow-up `s.plan(*next)` in one tx (`finish_text`) and leave a clean ledger by `after_opfs` or check fallback; assert `r1_ran`, result matches settled state, and `unlocked_read_fallbacks(&topic) == 1`.
  2. **Fast-path hit, per-path ring, fallback conditions, and long-lived IDB connection (`web/src/recovery.rs`):**
     - `unlocked_read_skips_recovery_lock_when_clean_and_reuses_idb_connection`:
       - Initialize ledger + `"card.md" = "clean\n"`. Acquire and **hold** `with_recovery_lock(topic, ...)` in a sibling iframe; while held, call `read_fenced_text(topic, "card.md".into())` and assert it resolves immediately to `Some("clean\n")` with `unlocked_read_hits == 1`. Repeat 5 times and assert `DATABASE_OPENS` did not increase after the first open.
     - `unlocked_read_accepts_unrelated_path_plan_and_falls_back_on_ring_gap`:
       - (a) Between R1 and R3, plan+stage `"other.md"` → assert `read_fenced_text_with_hooks` for `"card.md"` hits fast path (`unlocked_read_hits == 1`).
       - (b) Between R1 and R3, record `TEXT_ACTIVITY_RING_CAP + 5` events for `"other.md"` (ring overflow/gap) → assert `read_fenced_text_with_hooks` for `"card.md"` falls back to lock (`unlocked_read_fallbacks == 1`).
    - `unlocked_read_falls_back_on_empty_file_not_readable_missing_ledger_corrupt_activity_and_alias`:
      - Subcases: (a) 0-byte `""` file returns `Some("")` via lock fallback; (b) `inject_recovery_io(topic, CARD, RecoveryIo::ReadText)` (`NotReadableError`) falls back to lock immediately and returns `Some("clean\n")`; (c) missing `RecoveryState` ledger falls back to lock; (d) corrupt `text-activity-<hex>` bytes in IDB fall back to lock; (e) non-canonical `"card.md/"` falls back to lock; (f) `locks.query()` throwing or returning a rejected promise fails closed (`older_build_present_in == true`) and forces fallback.
     - `unlocked_read_heals_stale_in_flight_marker_after_crash`:
       - Seed `TextActivity { seq: 1, ring: [(1, "card.md")], in_flight: {"card.md"} }` in IDB. First `read_fenced_text` falls back to lock, returns `Some("clean\n")`, and clears `in_flight`; second `read_fenced_text` hits the fast path (`unlocked_read_hits == 1`).
  3. **One test per rerouted writer (6 tests, each proving an overlapping write inside `after_r1` forces lock fallback and leaves `in_flight` empty):**
     - `writer_untracked_empty_create_and_remove_forces_lock_fallback` (`web/src/recovery.rs`)
     - `writer_pair_link_save_and_remove_forces_lock_fallback` (`web/src/file.rs`, via `produce_text_for_mode(..., true)`)
     - `writer_install_pair_text_forces_lock_fallback` (`web/src/recovery.rs`)
     - `writer_restore_quarantined_text_forces_lock_fallback` (`web/src/recovery.rs`)
     - `writer_adopt_legacy_root_text_forces_lock_fallback` (`web/src/recovery.rs`)
    - `writer_drain_writes_text_forces_lock_fallback` (`web/src/recovery.rs`, both `queue_merged_file` + `queue_record` and `queue_removed_file`; await `opfs::writes_settled(topic, Some(path)).await` inside `after_r1` so `drain_writes` finishes before R2)
  4. **Older-build tab gate tests (`web/src/recovery.rs` and `web/src/gossip/text_recovery.rs`):**
     - `older_build_tab_forces_lock_for_app_reads_and_resumes_when_closed` (`web/src/recovery.rs`): iframe holding only `riftpipe-late-<hex>` (pattern at `text_recovery.rs:1848`) makes `older_build_present == true` and forces `read_fenced_text` onto the lock; an iframe holding only `riftpipe-recovery-v2-<hex>` (without `riftpipe-v2-<hex>`) also makes `older_build_present == true` and forces fallback; an older-build iframe appearing inside `after_opfs` (after R2, before R3) also forces fallback on the second `older_build_present_in` check; closing the iframe makes `older_build_present == false` and restores fast-path hits.
     - `older_build_tab_disables_known_record_cache_while_new_build_keeps_it` (`web/src/gossip/text_recovery.rs`): new-build `Tab` holding `LateLease` (both `riftpipe-v2-<hex>` and `riftpipe-late-<hex>`) hits `KNOWN_RECORDS`; an iframe waiting on `riftpipe-late-<hex>` without `riftpipe-v2-<hex>` (`pending`) makes `older_build_present == true` and forces `checked_publication_locked` to read OPFS (`record_reads` increments); closing the iframe restores `KNOWN_RECORDS`.
- **Check:** `deploy/hal-check.sh -- 'bash web/test-headless.sh'` — entire `riftpipe-web` headless test suite passes with 0 failures.
- **Commit message:** `web/tests: add interleaving, 6-writer, and older-build gate tests for option (a)`

---

### Step 7 (`pi`) — Periodic check, full `riftpipe` gate, and security review

- **Files:** none
- **Actions:**
  1. Run `deploy/ci/periodic-status.sh` (per `agent.md`).
  2. Run full `riftpipe` gate on hal (`BUILDQ_TIER=low`):
     `HAL_SLOT=pi-option-a-read BUILDQ_TIER=low deploy/hal-check.sh -- deploy/ci/gate.sh`
  3. Run full headless browser suite on hal:
     `HAL_SLOT=pi-option-a-read BUILDQ_TIER=low deploy/hal-check.sh -- 'bash web/test-headless.sh'`
  4. Push feature branch (e.g., `pi/option-a-unlocked-text-read`), open PR, and obtain an **independent security review** (per `agent.md` rule for protocol/recovery/security changes) before merge.
- **Check:** Gate exits 0, `web/test-headless.sh` 100% green, PR CI green, security review approved.
- **Commit message:** (no commit)

---

### Step 8 (`pi`) — Interleaved burn-8 measurement on hal (`v0.1.15` vs branch)

- **Files:** none (logs in `/tmp/fac7070c-bench/`)
- **Actions:**
  1. On hal (via `riftboard` checkout + `deploy/hal-check.sh`, `BUILDQ_TIER=low`, one worker at a time, hermetic relays):
     - Run **6 interleaved rounds** alternating `v0.1.15` (pinned) vs `RIFTPIPE_SRC=<branch checkout>` (linked via `deploy/riftpipe.sh link-src`), prebuilding wasm + bundle once per arm, running `e2e/run-under-load.sh run-iroh-mesh-n.sh 1 8` (8 burners, 5 peers) per arm per round.
     - Restore `wasm/.cargo/config.toml` via `deploy/riftpipe.sh link-src` (without `RIFTPIPE_SRC`) afterwards.
  2. Parse and tabulate from `/tmp/fac7070c-bench/*.log`:
     - Pass rate & 20 s board-open timeout count;
     - Phase 1–3 elapsed time & total wall time;
     - `mesh:lock-wait` (`n`, `sum`, `max`);
     - `fs:read` (`n`, `sum`, `max`);
     - `recovery:read-unlocked-hit` vs `recovery:read-unlocked-fallback`;
     - Per-peer board-open time (`OPEN A..E`) and hal 1-min loadavg.
  3. Post the comparison table and raw log paths on `riftpipe/tk_fac7070c`.
- **Check:** 6/6 interleaved rounds collected for both `v0.1.15` and branch with all metrics tabulated on `tk_fac7070c`.
- **Commit message:** (no commit)

---

### Step 9 (`pi`) — Merge feature PR and release `riftpipe v0.1.16`

- **Files (release PR, matching `fc84512c`):** `Cargo.toml`, `core/Cargo.toml`, `web/Cargo.toml`, `Cargo.lock`, `web/Cargo.lock`, `npm/package.json`, `npm/package-lock.json`, `README.md`, `CHANGELOG.md`
- **Actions:**
  1. Squash-merge the option (a) feature PR on green gate + CI + security review, then run `deploy/hal-volumes.sh cleanup-merged --all`.
  2. Run `deploy/ci/periodic-status.sh`.
  3. On a release branch (`pi/release-0.1.16`), bump `0.1.15` → `0.1.16` across the 9 files and add the `## [0.1.16] - 2026-12-17` `CHANGELOG.md` entry (option (a), 6-writer `TextActivity` tracking, `riftpipe-v2-<topic>` older-build gate, `recovery:read-unlocked-hit`/`fallback` perf spans, "No wire or format change").
  4. Run gate (`HAL_SLOT=pi-release-0-1-16 BUILDQ_TIER=low deploy/hal-check.sh -- deploy/ci/gate.sh`), push PR, squash-merge on green CI, and run `deploy/hal-volumes.sh cleanup-merged --all`.
  5. Push annotated tag `v0.1.16` on the merged release commit; wait until `gh release view v0.1.16 --json isDraft --jq .isDraft` returns `false` (per `agent.md`, do not block on macOS).
- **Check:** `gh release view v0.1.16 --json isDraft --jq .isDraft` prints `false`.
- **Commit message:** `riftpipe 0.1.16 (tk_fac7070c)`

---

### Step 10 (`pi`) — Pin `v0.1.16` in `riftboard`, deploy, live-check, and close card

- **Files (in `riftboard` repo, matching `15d78ae` / `bd6e003`):** `wasm/Cargo.toml`, `wasm/Cargo.lock`, `vendor/riftpipe/README.md`, `CHANGELOG.md` (if present; verify `vendor/riftpipe/rows.ts` matches `riftpipe/npm/src/rows.ts`), plus `PROJECT.md` in `riftpipe` if applicable.
- **Actions:**
  1. On a branch (`pi/riftpipe-v0.1.16`) in `riftboard`, bump `wasm/Cargo.toml` tag `v0.1.15` → `v0.1.16` and `vendor/riftpipe/README.md`, re-lock `wasm/Cargo.lock`, verify `cargo metadata --manifest-path wasm/Cargo.toml --locked`, and verify `diff -u vendor/riftpipe/rows.ts <riftpipe>/npm/src/rows.ts` is empty.
  2. Run `riftboard` gate on hal:
     `HAL_SLOT=pi-riftpipe-v0-1-16-pin BUILDQ_TIER=low deploy/hal-check.sh -- deploy/ci/gate.sh`
  3. Push PR and squash-merge on green gate + CI.
  4. Confirm `pgrep -fl fastloop` is idle, deploy via `deploy/fastloop.sh`, and run headless `live-check.mjs`.
  5. Tick subtasks on `riftpipe/tk_fac7070c`, post release/pin/deploy/bench summary, and move `tk_fac7070c` to Done.
- **Check:** `riftboard` gate PASSED, `deploy/fastloop.sh` green, `live-check.mjs` prints `PASS live check on version <sha>`.
- **Commit message:** `riftpipe v0.1.16: lock-free app text reads when no intent exists (riftpipe tk_fac7070c)`

---

## Out of Scope

- Changing `RECOVERY_MAGIC` or `RecoveryState`'s postcard wire/storage schema.
- Applying lock-free reads to the mesh lane (`gossip/text_recovery.rs`), `RecoveryLock::read_visible_text`, `opfs::read_text_path_checked`, or any write-decision read.
- Optimizing the remaining ~90% of mesh contention (mesh apply, `process_batch`, retry/publish, OPFS/recovery bookkeeping).
- Non-text (`.toml`, `.png`, `.wal`, `.jsonl`) paths — they already read OPFS without the recovery lock.

---

## Risks / Open Questions

1. **Offline/pair-link-only older-build tabs:** The `riftpipe-v2-<topic>` gate detects older-build tabs holding or pending on either `riftpipe-late-<topic>` (active mesh session) or `riftpipe-recovery-v2-<topic>` (any recovery-lock operation, since `with_recovery_lock_in` holds shared `riftpipe-v2-<topic>`), and the `record_token` re-check between R1 and R3 closes the R1–R3 window for `0.1.13–0.1.15` offline/restore `plan → WriteRecord → Project → Finish` cycles. A pre-`0.1.16` WebRTC pair-link-only write (`produce_text` with `link == true`, which does not bump `record_token`) completing strictly between R1 and R3 remains an unclosed mixed-version residual risk, mitigated by the existing deploy note ("reload open tabs after deploy").
2. **Per-read IDB/locks overhead on idle boards:** Each unlocked read runs `locks.query()` + `readonly` IDB tx (R1), OPFS `getFile`+`arrayBuffer` (R2), and `locks.query()` + `readonly` IDB tx (R3). All reuse the long-lived `DATABASE` connection and take no exclusive lock, avoiding 0.8–4.3 s contention spikes under load while adding ~1–2 ms on idle reads.
3. **Ring capacity (`TEXT_ACTIVITY_RING_CAP = 128`):** Covers 64 `plan`+`stage` landings on other paths during one OPFS read (~4–6 KiB max IDB blob); bursts beyond 128 safely fall back to the lock via ring-gap detection.
4. **Buildq routing during Step 8:** Target `hal` for comparability with prior burn-8 runs; if `buildq` schedules on `nas-worker`, record the node and loadavg alongside the interleaved A/B table.
5. **Performance ceiling:** Per the `tk_f4218ad7` profile, the #62 lock fence was ~10% of measured contention on `main`, so option (a) reduces `mesh:lock-wait` and `fs:read` stalls without closing the entire pre-#62 wall-time gap on its own.