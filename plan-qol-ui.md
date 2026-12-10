# plan-qol-ui.md: three riftboard web-app QoL cards

Board `riftpipe`, branch `pi/qol-ui` (worktree `riftpipe-pi-qol-ui`, from origin's trunk at 54ee5cc).

| card | what | steps |
| --- | --- | --- |
| tk_893de78b | The tab title shows the Review count, and changed cards get a dot | 1, 2 |
| tk_a7698978 | Cards in Doing show who is on them and when they last worked | 3, 4 |
| tk_18d3ed2b | Keyboard shortcuts | 5, 6 |
| (supervisor) | Full gate, fastloop deploy, live check with screenshots | 7 |

Each card is two steps: a pure module with unit tests, then the UI wiring with one smoke e2e spec. The steps are
ordered one card at a time, so each card's commits can land on their own.

## Coordination (found while planning)

- **Search (tk_92fdb5c5) is merged** on origin (PR #15, ab42d75, not live yet). It already binds `/` to focus the
  board search box (`App.tsx`, the keydown handler commented `` `/` focuses the board search ``) and covers it in
  `e2e/board-search.mjs`. This plan leaves that handler alone, lists `/` in the `?` help, and checks once in
  `shortcuts.mjs` that `/` still focuses the box. It doesn't bind `/` a second time.
- **No open PRs** (`gh pr list` is empty). Three old local branches that aren't merged touch `App.tsx`
  (`pi/provenance`: 4 lines; `roles-capabilities` / `integrate-roles-capabilities`: the auth bar). None of them
  touch the card tile, the keydown handlers or the filter bar, so they don't overlap with this plan.

## Decisions (made here; owner can overrule, see the end)

1. **"Review" and "Doing" are matched by column name**, trimmed, any case (`review`, `doing`). A board without
   such a column shows no count or chips. The riftpipe and homeserver boards both have Todo/Doing/Review/Done.
2. **Tab title:** `(N) <board title>` when N > 0 cards sit in a Review column, else `<board title>`. N counts every
   card the view holds (in the All view, every listed board's cards), whatever the search, tag or board filters
   show. On a restricted board this device can't read, N is 0. Before a board has a title, the title stays
   `riftpipe kanban` (index.html's).
3. **"Changed since you looked" dot:**
   - A card's last change is its newest card event (the history log, `isCardEvent`) **from another device**. This
     device's own edits never set the dot.
   - "Seen" is stored per device and per board in `localStorage` under `riftboard:seen:<board topic>`, as
     `{since, cards: {<id>: ISO}}`. It isn't synced and nothing is written to the board.
   - On a device's first visit to a board, `since` is set to now, so nothing that happened before shows a dot.
   - Opening a card, and closing it again, marks it seen at `max(now, its last change)`, so a peer whose clock
     runs ahead can't bring the dot back. Each write drops entries for cards no longer on the board.
   - Only the live board's cards get the dot. The All view's cards from other boards don't (the same rule as the
     staleness badge, because the history store only holds the live board's log).
4. **Doing "who" chip:**
   - The worker is the author (the comment file name's `__<author>`) of the card's newest comment whose text
     starts with `started:` (any case, leading spaces allowed).
   - The age is the newest of that author's comments on the card and the card's history events whose `author`
     field (the CLI writes one) is that author, after `sanitizeAuthor`. Rendered with `relativeTime`
     (`just now`, `5 min ago`, `3 h ago`, `yesterday`, …).
   - Nothing new for agents to fill in: it reads the `started:` comments they already write.
   - Read in `boardCore.readTicket` for Doing cards only, as an optional `Card.worker`. That way a new comment (a
     `tickets/<id>/comments/…` change) rereads the card through the existing `patchBoard` path. The CLI's JSON and
     line output don't change, because `cardJson` / `formatCardLine` pick their fields explicitly.
5. **Shortcuts** (one window keydown handler; `/` stays the search's own handler):
   - `n`: focus the add-card box of the column named Todo (else the first column that isn't Done).
   - Arrow keys: move focus between card titles. With nothing focused, any arrow focuses the first card.
   - `[` / `]`: move the focused card one column left or right in its own board's columns, keeping focus on it.
   - `Enter`: open the focused card. This already works on a focused `.title-link`.
   - `?`: toggle a help dialog. There is also a `?` button in the top bar.
   - `Esc`: closes the help (added to the existing Escape handler).
   - The shortcuts never fire while typing (input, textarea, select, contenteditable), with Ctrl/Meta/Alt held,
     with Shift held (except `?`), or while a card, the Share/New board/Add board dialogs or the help are open.
     The help itself still toggles with `?`.
   - They also don't fire on the archive page, on a board this device can't read, or with no live board.

## Rules for every worker (read first)

- **Build and test on hal only, never on the laptop.** Every check runs in slot `qol-ui` at low priority:
  ```sh
  HAL_SLOT=qol-ui deploy/hal-check.sh -- 'nice -n 19 bash -c "<cmd>"'
  ```
  `<cmd>` runs at the repo root in the dev container. None of the commands below contains a `"`. Runs on one slot
  wait for each other on a lock, so two workers in parallel just queue. Never run `deploy/fastloop.sh`,
  `deploy/ci/gate.sh`, an image build or a deploy (that's step 7, the supervisor's).
- The check commands (`<cmd>`):
  - **UNIT `<file>`:** `cd projects/kanban && deno install -q && deno test -q src/<file>`
    Passing = exit 0 and `ok | N passed | 0 failed`.
  - **UNIT-ALL:** `cd projects/kanban && deno install -q && deno test -q src/ && deno test -q --allow-read --allow-write --allow-env cli/`
    Passing = exit 0 and two `ok | N passed | 0 failed` lines.
  - **E2E `<spec>`** (one spec through the smoke lane, as the gate runs it: docs/ci.md → The gate, Hermetic network):
    ```
    CARGO_BUILD_JOBS=2 cargo build -q --bin riftpipe && (cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg) && deploy/ci/wasm-opt-cached.sh projects/kanban/wasm/pkg/kanban_wasm_bg.wasm && (cd projects/kanban && deno install -q && deno check src/index.tsx cli/riftboard.ts && deno test -q src/ && deno task build) && SMOKE_ONLY=<spec> deploy/ci/hermetic-net.sh target/debug/riftpipe projects/kanban/e2e/run-suite.sh smoke /tmp/smoke-qol-ui
    ```
    Passing = exit 0 and the line `pass  <spec> <N>s`. `FLAKY <spec>` counts as a failure: run it once more. If it
    is flaky again, stop and report it (both runs' output). The first run on the slot compiles from cold
    (several minutes).
- A hook blocks shell commands containing the word for the default branch (m-a-i-n). Don't type it in Bash. Use
  `origin/HEAD` for git refs.
- Commit each step on `pi/qol-ui` with the message given. Never push. The supervisor merges.
- After a step's check passes and it is committed, tick its subtask with
  `RIFTBOARD_AUTHOR=<your worker name> riftboard subtask riftpipe <card> done "<subtask text>"` (given per step) and
  comment `riftboard comment riftpipe <card> "step N done: <commit sha>, <check> passed"`.
- If a check fails for a reason this plan didn't foresee, stop and report. Don't redesign.
- Copy names, strings and class names exactly. The e2e specs and the docs quote them.

## Order and parallelism

- **Card order:** 1 → 2 (tk_893de78b), 3 → 4 (tk_a7698978), 5 → 6 (tk_18d3ed2b).
- **Steps 1, 3 and 5 touch nothing in common** (new files, plus `boardFormat.ts`/`boardCore.ts` in step 3 only).
  They can go to three plan-workers at once.
- **Steps 2, 4 and 6 all edit `App.tsx`, `styles.css`, `e2e/smoke.txt` and `docs/planned.md`**, so run them one
  after another: 2 (after 1), then 4 (after 2 and 3), then 6 (after 4 and 5).
- Step 7 is the supervisor's, after all six are merged.

---

## Step 1 (`pi`): `seen.ts`, the tab title and the changed-dot helpers (tk_893de78b)

Files: new `projects/kanban/src/seen.ts`, new `projects/kanban/src/seen.test.ts`. Nothing else.

1. Create `projects/kanban/src/seen.ts` with exactly:

```ts
// What this device has seen of a board (tk_893de78b): the tab title's Review count and the
// "changed since you looked" dot on a card. Pure (no DOM): App.tsx passes in localStorage. Nothing here
// is synced or written to the board: "seen" is per device, per board, in this browser's storage only.
import { isCardEvent, type HistoryEvent } from "./history.ts";

/** The localStorage key prefix; a board's key is `riftboard:seen:<board topic>` (`seenKey`). */
export const SEEN_KEY_PREFIX = "riftboard:seen:";
export const seenKey = (topic: string): string => SEEN_KEY_PREFIX + topic;

/** `since`: when this device first opened the board (a change before it never gets a dot);
 *  `cards`: card id → when this device last opened that card. Both ISO 8601. */
export type SeenState = { since: string; cards: Record<string, string> };

type KV = Pick<Storage, "getItem" | "setItem">;

const ms = (ts: string | undefined): number => (ts === undefined ? NaN : Date.parse(ts));

/** A stored state, or null when `raw` is absent or malformed. Card entries that aren't strings are dropped. */
export function parseSeen(raw: string | null): SeenState | null {
  if (raw === null) return null;
  try {
    const v = JSON.parse(raw);
    if (typeof v !== "object" || v === null || typeof v.since !== "string" || Number.isNaN(Date.parse(v.since))) return null;
    const cards: Record<string, string> = {};
    if (typeof v.cards === "object" && v.cards !== null) {
      for (const [id, t] of Object.entries(v.cards)) if (typeof t === "string") cards[id] = t;
    }
    return { since: v.since, cards };
  } catch {
    return null;
  }
}

/** Store `s` as board `topic`'s state; a storage error (none, or full) is ignored. */
export function saveSeen(kv: KV, topic: string, s: SeenState): void {
  try {
    kv.setItem(seenKey(topic), JSON.stringify(s));
  } catch { /* no storage, or full */ }
}

/** Board `topic`'s stored state. A first visit (or a malformed entry) starts one at `nowIso`, stored. */
export function loadSeen(kv: KV, topic: string, nowIso: string): SeenState {
  let state: SeenState | null = null;
  try {
    state = parseSeen(kv.getItem(seenKey(topic)));
  } catch { /* no storage */ }
  if (state !== null) return state;
  const fresh: SeenState = { since: nowIso, cards: {} };
  saveSeen(kv, topic, fresh);
  return fresh;
}

/** Whether card `id`, last changed by another device at `lastChange`, changed after this device last
 *  opened it (else after `since`). No (or an unparsable) `lastChange`: not changed. */
export function isChanged(s: SeenState, id: string, lastChange: string | undefined): boolean {
  const t = ms(lastChange);
  if (Number.isNaN(t)) return false;
  const seenAt = ms(s.cards[id] ?? s.since);
  return Number.isNaN(seenAt) || t > seenAt;
}

/** `s` with card `id` seen: at `nowIso`, or at `lastChange` when that is later (a peer whose clock runs ahead
 *  mustn't bring the dot back). Entries for ids not in `keep` (cards gone from the board) are dropped; `id`
 *  always stays. A new object. */
export function markSeen(s: SeenState, id: string, nowIso: string, lastChange: string | undefined, keep: ReadonlySet<string>): SeenState {
  const at = lastChange !== undefined && ms(lastChange) > ms(nowIso) ? lastChange : nowIso;
  const cards: Record<string, string> = {};
  for (const [k, t] of Object.entries(s.cards)) if (keep.has(k)) cards[k] = t;
  cards[id] = at;
  return { since: s.since, cards };
}

/** When each card last changed by a device other than `me`: the `ts` of its newest card event
 *  (`isCardEvent`) whose `device` isn't `me`. This device's own edits never mark a card changed. */
export function lastChangeByOthers(evs: readonly HistoryEvent[], me: string): Map<string, string> {
  const out = new Map<string, string>();
  const newest = new Map<string, number>();
  for (const e of evs) {
    if (!isCardEvent(e) || e.device === me) continue;
    const t = Date.parse(e.ts);
    if (Number.isNaN(t)) continue;
    const id = e.id as string;
    if (t > (newest.get(id) ?? -Infinity)) {
      newest.set(id, t);
      out.set(id, e.ts);
    }
  }
  return out;
}

/** Whether `column` is a Review column: named "Review", any case. */
export const isReviewColumn = (column: string): boolean => column.trim().toLowerCase() === "review";

/** How many of `cards` sit in a Review column. */
export function reviewCount(cards: readonly { column: string }[]): number {
  return cards.filter((c) => isReviewColumn(c.column)).length;
}

/** index.html's title: the tab's title before a board has one. */
export const DEFAULT_TAB_TITLE = "riftpipe kanban";

/** The tab title: "(N) <board>" with N > 0 cards in Review, else "<board>"; `DEFAULT_TAB_TITLE` with no board title. */
export function tabTitle(boardTitle: string, review: number): string {
  const t = boardTitle.trim();
  if (t === "") return DEFAULT_TAB_TITLE;
  return review > 0 ? `(${review}) ${t}` : t;
}
```

2. Create `projects/kanban/src/seen.test.ts`, styled like `src/boardSearch.test.ts`
   (`import assert from "node:assert/strict";`, one `Deno.test` per behaviour). Use a fake storage:
   `const kv = () => { const m = new Map<string, string>(); return { m, getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => void m.set(k, v) }; };`
   The tests (names as given):
   - `"parseSeen — null for absent, junk, or a since that isn't a date; non-string card entries dropped"`:
     `parseSeen(null)`, `parseSeen("x")`, `parseSeen("{}")`, `parseSeen('{"since":"nope","cards":{}}')` are all
     `null`; `parseSeen('{"since":"2026-12-01T00:00:00.000Z","cards":{"a":"2026-12-02T00:00:00.000Z","b":5}}')`
     deep-equals `{ since: "2026-12-01T00:00:00.000Z", cards: { a: "2026-12-02T00:00:00.000Z" } }`.
   - `"loadSeen — a first visit starts at now and stores it; a second returns what is stored"`: on an empty
     `kv()`, `loadSeen(s, "topic1", T0)` deep-equals `{ since: T0, cards: {} }` and `s.m.get("riftboard:seen:topic1")`
     is its JSON; a second `loadSeen(s, "topic1", T1)` still has `since: T0`.
   - `"loadSeen — a storage that throws gives a fresh state"`: `getItem`/`setItem` that throw → `{ since: T0, cards: {} }`.
   - `"isChanged — after since / after the card's seen time; never without a last change"`, with
     `s = { since: "2026-12-01T10:00:00.000Z", cards: { a: "2026-12-01T12:00:00.000Z" } }`:
     `isChanged(s, "b", "2026-12-01T09:00:00.000Z")` false; `isChanged(s, "b", "2026-12-01T11:00:00.000Z")` true;
     `isChanged(s, "a", "2026-12-01T11:00:00.000Z")` false; `isChanged(s, "a", "2026-12-01T13:00:00.000Z")` true;
     `isChanged(s, "a", undefined)` false; `isChanged(s, "a", "junk")` false.
   - `"markSeen — now, or the last change when it is later; drops ids not kept"`: from
     `{ since: S, cards: { a: X, gone: X } }`, `markSeen(s, "b", "2026-12-01T12:00:00.000Z", "2026-12-01T11:00:00.000Z", new Set(["a"]))`
     deep-equals `{ since: S, cards: { a: X, b: "2026-12-01T12:00:00.000Z" } }`; with last change
     `"2026-12-01T13:00:00.000Z"` the `b` entry is `"2026-12-01T13:00:00.000Z"`; the input `s` is unchanged.
   - `"lastChangeByOthers — newest card event per card, skipping this device and non-card events"`: events
     `{ts:"…T10…", device:"me", kind:"card.edit", id:"a"}`, `{ts:"…T09…", device:"peer", kind:"card.create", id:"a"}`,
     `{ts:"…T11…", device:"peer", kind:"comment.add", id:"b"}`, `{ts:"…T12…", device:"peer", kind:"board.rename"}`,
     `{ts:"junk", device:"peer", kind:"card.edit", id:"c"}` → `new Map([["a", "…T09…"], ["b", "…T11…"]])`
     (use full ISO strings, e.g. `2026-12-01T10:00:00.000Z`).
   - `"reviewCount and tabTitle"`: `reviewCount([{column:"Review"},{column:" review "},{column:"Doing"}])` is 2;
     `tabTitle("riftpipe", 3)` is `"(3) riftpipe"`; `tabTitle("riftpipe", 0)` is `"riftpipe"`; `tabTitle("", 2)` is
     `"riftpipe kanban"`.

**Check:** UNIT `seen.test.ts`. Passing = `ok | 7 passed | 0 failed`.

**Commit:** `kanban: seen.ts, the tab title's Review count and the per-device "changed since you looked" state (tk_893de78b)`

---

## Step 2 (`pi`): the tab title and the changed dot in the board (tk_893de78b)

Needs step 1. Files: `projects/kanban/src/App.tsx`, `projects/kanban/src/styles.css`, new
`projects/kanban/e2e/card-seen.mjs`, new `projects/kanban/e2e/run-card-seen.sh`, `projects/kanban/e2e/smoke.txt`,
`projects/kanban/docs/planned.md`.

### App.tsx

1. Line 1: add `untrack` to the `solid-js` import:
   `import { createEffect, createMemo, createSignal, onMount, untrack, For, Show } from "solid-js";`
2. After the line `import { boardFilterStatus, matchesBoardSearch } from "./boardSearch.ts";` add:
   ```ts
   import { isChanged, lastChangeByOthers, loadSeen, markSeen, reviewCount, saveSeen, seenKey, tabTitle, type SeenState } from "./seen.ts";
   ```
3. Directly after the `staleOf` function (the block starting
   `const staleOf = (card: ProjCard) => {` and ending `};`), insert:
   ```ts
   // ── What this device has seen (`seen.ts`): per board, in localStorage; never synced ──
   const [seen, setSeen] = createSignal<SeenState | null>(null);
   createEffect(() => {
     const lv = liveBoard();
     setSeen(lv === null ? null : loadSeen(localStorage, lv.topic, new Date().toISOString()));
   });
   /** When each card last changed on another device: the changed dot's clock. */
   const othersChange = createMemo(() => lastChangeByOthers(historyEvents(), myId()));
   /** Whether `card` (the live board's) changed on another device since this device last opened it. */
   const changedSince = (card: ProjCard): boolean => {
     const s = seen();
     return s !== null && !card.readonly && isChanged(s, card.id, othersChange().get(card.id));
   };
   /** Mark live-board card `id` seen now (`markSeen`), dropping entries of cards no longer on the board. */
   const markCardSeen = (id: string) => untrack(() => {
     const lv = liveBoard();
     const s = seen();
     if (lv === null || s === null) return;
     const keep = new Set(board.cards.filter((c) => c.project === lv.slug).map((c) => c.id));
     const next = markSeen(s, id, new Date().toISOString(), othersChange().get(id), keep);
     saveSeen(localStorage, lv.topic, next);
     setSeen(next);
   });
   // Opening a card marks it seen, and so does closing it (what changed while it was open was seen too).
   let seenOpen: CardRef | null = null;
   createEffect(() => {
     const c = openCard();
     const lv = untrack(liveBoard);
     for (const r of [seenOpen, c]) if (r !== null && lv !== null && r.project === lv.slug) markCardSeen(r.id);
     seenOpen = c;
   });
   // The tab title: the board and how many of its cards wait in Review, e.g. "(3) riftpipe".
   createEffect(() => {
     if (!board.loaded || board.title === "") return;
     document.title = tabTitle(board.title, noAccess() ? 0 : reviewCount(board.cards));
   });
   ```
4. In `onMount`, in the existing `window.addEventListener("storage", (e) => { … })` handler, after the line
   `if (e.key === BOARD_LIST_KEY) setBoardList(loadList(secretKV()));` add:
   ```ts
      // Another tab opened a card of the live board: its dot goes here too.
      const lv = liveBoard();
      if (lv !== null && e.key === seenKey(lv.topic)) setSeen(loadSeen(localStorage, lv.topic, new Date().toISOString()));
   ```
5. In the card tile (`<article classList={{ card: true, … }}`), directly before the
   `<span class="title title-link"` element, insert:
   ```tsx
                      <Show when={changedSince(card)}>
                        <span class="changed-dot" role="img" aria-label="Changed since you last opened it" title="Changed since you last opened it" />
                      </Show>
   ```

### styles.css

After the `.stale.very { … }` line add:
```css
/* A card another device changed since this device last opened it (seen.ts; per device, never synced). */
.changed-dot { flex: none; width: 0.55rem; height: 0.55rem; border-radius: 50%; background: var(--accent); }
```

### e2e

1. `projects/kanban/e2e/run-card-seen.sh`: copy `run-board-search.sh`. Change its comment line to
   `# Tab title Review count and the changed-since-you-looked dot e2e (card-seen.mjs)`, `PORT=8186`, and the spec
   line to `( cd projects/kanban/e2e && PORT=$PORT node card-seen.mjs ) || fail=1`. Run `chmod +x` on it.
2. `projects/kanban/e2e/card-seen.mjs`. Copy the header and helpers of `board-search.mjs` (`launchBrowser`,
   `openBoard`, `fail`, the `try … finally browser.close()`), with `PORT || "8186"` and `TIMEOUT = 20000`. Helpers:
   ```js
   const tile = (title) => p.locator(".card", { has: p.locator(".title", { hasText: title }) });
   const dot = (title) => tile(title).locator(".changed-dot");
   const DEVICE = "feedface".repeat(8);
   const DAY = 86_400_000;
   const lines = [];
   /** Append events from another device (rewrites its whole log file, like subtasks.mjs step 9). */
   const peerEvents = (evs) => { lines.push(...evs.map((e) => JSON.stringify({ device: DEVICE, ...e }))); return p.evaluate(([d, text]) => window.riftpipe.writeFile(`events/${d}.jsonl`, text), [DEVICE, lines.join("\n") + "\n"]); };
   const card = (id, title, column) => p.evaluate(async ([id, title, column]) => {
     await window.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n`);
     await window.riftpipe.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = ${column === "Done"}\nposition = 1\n`);
   }, [id, title, column]);
   const title = (want, what) => p.waitForFunction((w) => document.title === w, want, { timeout: TIMEOUT }).catch(async () => fail(`${what}: tab title ${JSON.stringify(await p.title())}, want ${JSON.stringify(want)}`));
   const noDot = async (t, what) => { if (await dot(t).count()) fail(`${what}: “${t}” has a changed dot`); };
   ```
   Then the steps, each ending with a `console.log("✓ …")`:
   1. `p.goto(base)`, `openBoard(p)`. `await title("My Board", "a board with no Review column")`.
   2. Write `board.md` = `"# My Board\n\n- Todo\n- Doing\n- Review\n- Done\n"` via `window.riftpipe.writeFile`; then
      `card("tk_seen0001", "Review one", "Review")`, `card("tk_seen0002", "Review two", "Review")`,
      `card("tk_seen0003", "Watched card", "Todo")`, `card("tk_seen0004", "Quiet card", "Todo")`.
      `await title("(2) My Board", "two cards in Review")`.
      Then rewrite `tickets/tk_seen0002/row.toml` with `column = "Done"`, `done = true`, `position = 1`, and
      `await title("(1) My Board", "one left in Review")`. Log `✓ the tab title counts the cards in Review`.
   3. `peerEvents` a `card.create` for each of the four ids, `ts: new Date(Date.now() - 5.5 * DAY).toISOString()`
      (fields `kind: "card.create", id, column, title`). Wait for `tile("Quiet card").locator(".stale")` (the
      history store has read the log). Then `noDot` for all four titles ("changes from before the first visit").
      Log `✓ no dot for changes from before this device's first visit`.
   4. `peerEvents([{ ts: new Date().toISOString(), kind: "card.edit", id: "tk_seen0003", field: "title", value: "Watched card" }])`.
      `await dot("Watched card").waitFor({ timeout: TIMEOUT })`. Check its `aria-label` is
      `"Changed since you last opened it"`. `noDot("Quiet card", "an unchanged card")`.
      Log `✓ a card another device changed gets a dot`.
   5. Click `tile("Watched card").locator(".title")`, wait for `.drawer`. `p.keyboard.press("Escape")`, wait for
      `.drawer` detached. `await dot("Watched card").waitFor({ state: "detached", timeout: TIMEOUT })`.
      Log `✓ opening the card clears its dot`.
   6. `p.reload()`, `openBoard(p)`, wait for `tile("Quiet card").locator(".stale")` again. `noDot("Watched card", "after a reload")`.
      Check `await p.evaluate(() => Object.keys(localStorage).some((k) => k.startsWith("riftboard:seen:")))` is true.
      `await title("(1) My Board", "after a reload")`. Log `✓ seen survives a reload (this device's localStorage)`.
   7. Own change: fill `column("Todo").locator(".add-card input")` (define `column` as in board-search.mjs) with
      `"My own card"`, press Enter, wait for `tile("My own card")`. Wait 1500 ms (`p.waitForTimeout(1500)`), then
      `noDot("My own card", "this device's own new card")`. Log `✓ this device's own changes get no dot`.
   8. `peerEvents([{ ts: new Date().toISOString(), kind: "comment.add", id: "tk_seen0004", comment: "x" }])`.
      `await dot("Quiet card").waitFor({ timeout: TIMEOUT })`. Log `✓ a later change on another card still shows`.
   9. End with `console.log("\nPASS — tab title and changed dots work")`.
3. `projects/kanban/e2e/smoke.txt`: add the line `card-seen` after `board-search`.

### docs

In `projects/kanban/docs/planned.md`, directly after the **Board search** bullet (it ends
`` (`src/boardSearch.ts`, `e2e/board-search.mjs`). ``) add:
```md
- **Tab title and changed dots:** the tab title shows how many cards wait in
  a Review column, e.g. "(3) riftpipe". A card another device changed since
  this device last opened it (its newest card event from another device) gets
  a small dot until it is opened. What this device has seen is kept per board
  in localStorage (`riftboard:seen:<topic>`): never synced, and a first visit
  starts clean (`src/seen.ts`, `e2e/card-seen.mjs`).
```

**Check:** E2E `card-seen`. Passing = `pass  card-seen <N>s`, exit 0. The `deno test -q src/` and `deno check`
inside it must pass too.

**Commit:** `kanban web: the tab title counts the cards in Review; another device's change puts a dot on the card until it's opened (tk_893de78b)`

Then tick tk_893de78b subtasks `Review count in the tab title`, `"Changed since you looked" dot, cleared on open`
and `Browser test`.

---

## Step 3 (`pi`): who is on a Doing card, read from its comments (tk_a7698978)

Files: new `projects/kanban/src/worker.ts`, new `projects/kanban/src/worker.test.ts`,
`projects/kanban/src/boardFormat.ts`, `projects/kanban/src/boardCore.ts`, `projects/kanban/src/boardCore.test.ts`.

1. `src/boardFormat.ts`: in `export interface Card { … }`, after the `subtasks: SubtaskProgress;` member, add:
   ```ts
     /** Doing cards only (`worker.ts`): who picked it up (the author of its newest comment starting
      *  "started:") and when. Absent elsewhere, or when no comment says so. */
     worker?: CardWorker;
   ```
   and directly after the closing `}` of `interface Card`, add:
   ```ts
   /** Who is on a Doing card (`worker.ts`). `who` is the comment file's author (sanitized); times are ISO 8601. */
   export interface CardWorker {
     who: string;
     /** When that "started:" comment was written. */
     startedAt: string;
     /** That author's newest comment on the card (the "started:" one at the earliest). */
     lastCommentAt: string;
   }
   ```
2. Create `src/worker.ts` with exactly:

```ts
// Who is on a Doing card and when they last worked on it (tk_a7698978), read from what agents already
// write: the card's "started: …" comment names the worker, and that author's comments and history
// events (the CLI's carry `author`) say when they last wrote to it. Pure: boardCore reads the files.
import { type CardWorker, parseCommentName, sanitizeAuthor } from "./boardFormat.ts";
import { isCardEvent, isoFromFileStamp, type HistoryEvent } from "./history.ts";

/** Whether `column` is a Doing column: named "Doing", any case. */
export const isDoingColumn = (column: string): boolean => column.trim().toLowerCase() === "doing";

/** Whether a comment's text says its author picked the card up: it starts "started:" (any case). */
export const isStartedComment = (text: string): boolean => /^\s*started:/i.test(text);

/** A comment file: its name without `.md`, author, and time (ISO 8601). */
export type CommentFile = { stem: string; author: string; ts: string };

/** The comment files among directory entries `names` (`<ts>__<author>.md`), newest first. */
export function commentFiles(names: readonly string[]): CommentFile[] {
  const out: CommentFile[] = [];
  for (const n of names) {
    if (!n.endsWith(".md")) continue;
    const stem = n.slice(0, -3);
    const parsed = parseCommentName(stem);
    if (!parsed) continue;
    out.push({ stem, author: parsed[1], ts: isoFromFileStamp(parsed[0]) });
  }
  return out.sort((a, b) => b.ts.localeCompare(a.ts) || b.stem.localeCompare(a.stem));
}

/** The worker for `started` (one of `files`, newest first): its author, its time, and that author's newest comment. */
export function workerFrom(files: readonly CommentFile[], started: CommentFile): CardWorker {
  const newest = files.find((f) => f.author === started.author) ?? started;
  return { who: started.author, startedAt: started.ts, lastCommentAt: newest.ts };
}

/** When worker `w` last wrote to card `cardId`: the newest of its last comment and the card's history
 *  events whose `author` is `w.who` (after `sanitizeAuthor`, as comment file names are). */
export function lastActivity(w: CardWorker, cardId: string, evs: readonly HistoryEvent[]): string {
  let best = w.lastCommentAt;
  let bestMs = Date.parse(best);
  for (const e of evs) {
    if (!isCardEvent(e) || e.id !== cardId || typeof e.author !== "string" || sanitizeAuthor(e.author) !== w.who) continue;
    const t = Date.parse(e.ts);
    if (!Number.isNaN(t) && (Number.isNaN(bestMs) || t > bestMs)) {
      best = e.ts;
      bestMs = t;
    }
  }
  return best;
}
```

3. `src/boardCore.ts`:
   - Add `type CardWorker,` to the `import { … } from "./boardFormat.ts";` list (after `type CardDetail,`).
   - After the line `import { mapLimited } from "./mapLimited.ts";` add
     `import { commentFiles, isDoingColumn, isStartedComment, workerFrom } from "./worker.ts";`
   - Directly before `async function readTicket(`, add:
     ```ts
       /** Who is on the card whose folder is `base` (`tickets/<id>`): the author of its newest comment
        *  starting "started:" (`worker.ts`), or null. Reads comment texts newest first, up to that one. */
       async function readWorker(project: string, base: string): Promise<CardWorker | null> {
         const bfs = deps.fsOf(project);
         const files = commentFiles(await bfs.list(`${base}/comments`));
         for (const f of files) {
           if (isStartedComment((await bfs.read(`${base}/comments/${f.stem}.md`)) ?? "")) return workerFrom(files, f);
         }
         return null;
       }
     ```
   - In `readTicket`, after `const card = await readCardIfPresent(project, id, columns);` add:
     ```ts
         if (card !== null && isDoingColumn(card.column)) {
           const worker = await readWorker(project, tp(id));
           if (worker !== null) card.worker = worker;
         }
     ```
4. Create `src/worker.test.ts` (style of `boardSearch.test.ts`) with these tests:
   - `"isDoingColumn and isStartedComment"`: `isDoingColumn("Doing")`, `isDoingColumn(" doing ")` true,
     `isDoingColumn("Todo")` false; `isStartedComment("started: worker x")`, `isStartedComment("  Started: y")` true,
     `isStartedComment("not started: z")`, `isStartedComment("")` false.
   - `"commentFiles — .md comment files only, newest first, times as ISO"`:
     `commentFiles(["2026-12-01T10-00-00.000Z__a.md", "notes.txt", "bad.md", "2026-12-01T12-00-00.000Z__b.md"])`
     deep-equals `[{ stem: "2026-12-01T12-00-00.000Z__b", author: "b", ts: "2026-12-01T12:00:00.000Z" }, { stem: "2026-12-01T10-00-00.000Z__a", author: "a", ts: "2026-12-01T10:00:00.000Z" }]`.
   - `"workerFrom — the started comment's author and that author's newest comment"`: files (newest first) a@12,
     b@11, a@10; `workerFrom(files, a@10)` deep-equals `{ who: "a", startedAt: "…T10…", lastCommentAt: "…T12…" }`.
   - `"lastActivity — the author's newer card event wins; others' events, other cards and older ones don't"`:
     `w = { who: "agent-a", startedAt: T10, lastCommentAt: T11 }`. With events
     `{ts:T12, device:"d", kind:"card.edit", id:"c1", author:"Agent A"}` → T12. With only
     `{ts:T12, …, author:"agent-b"}`, or `id:"c2"`, or `kind:"board.rename"` (no id), or `ts:T09` → T11.
5. `src/boardCore.test.ts`: append a test (uses the file's existing `mk` helper):
   ```ts
   Deno.test("loadBoard/patchBoard — a Doing card's worker: the newest “started:” comment's author and their newest comment", async () => {
     const { fs, b } = mk();
     await b.initBoard("alpha", "Alpha");
     const busy = await b.addCard("alpha", "Doing", "busy");
     const todo = await b.addCard("alpha", "Todo", "waiting");
     const idle = await b.addCard("alpha", "Doing", "nobody");
     const say = (id: string, stem: string, text: string) => fs.write(`alpha/tickets/${id}/comments/${stem}.md`, text);
     await say(busy.id, "2026-12-01T10-00-00.000Z__agent-a", "started: agent-a on it");
     await say(busy.id, "2026-12-01T11-00-00.000Z__agent-b", "a note");
     await say(busy.id, "2026-12-01T12-00-00.000Z__agent-a", "progress");
     await say(todo.id, "2026-12-01T10-00-00.000Z__agent-a", "started: not in Doing");
     await say(idle.id, "2026-12-01T10-00-00.000Z__agent-a", "just a comment");
     let loaded = await b.loadBoard("alpha");
     const by = (id: string) => loaded.board.cards.find((c) => c.id === id)!;
     assert.deepEqual(by(busy.id).worker, { who: "agent-a", startedAt: "2026-12-01T10:00:00.000Z", lastCommentAt: "2026-12-01T12:00:00.000Z" });
     assert.equal(by(todo.id).worker, undefined);
     assert.equal(by(idle.id).worker, undefined);

     await say(busy.id, "2026-12-01T13-00-00.000Z__agent-b", "Started: taking over");
     loaded = await b.patchBoard("alpha", loaded, [busy.id]);
     assert.deepEqual(by(busy.id).worker, { who: "agent-b", startedAt: "2026-12-01T13:00:00.000Z", lastCommentAt: "2026-12-01T13:00:00.000Z" });

     await b.moveCard("alpha", busy.id, "Done");
     loaded = await b.patchBoard("alpha", loaded, [busy.id]);
     assert.equal(by(busy.id).worker, undefined);
   });
   ```
   If `fs.write`'s signature in `memFs` doesn't take `(path, text)`, use the form the file's other tests use
   (e.g. `await fs.write(\`alpha/tickets/${c.id}/card.md\`, "# from a peer\n")`).

**Check:** UNIT-ALL (src/ and cli/: boardCore is shared with the CLI). Passing = both `ok | N passed | 0 failed`.

**Commit:** `kanban: a Doing card's worker, from its newest "started:" comment (worker.ts, read in boardCore) (tk_a7698978)`

---

## Step 4 (`pi`): the "who" chip and its age on Doing cards (tk_a7698978)

Needs step 3, and step 2 (both edit `App.tsx`, `styles.css`, `smoke.txt`, `planned.md`). Files: `src/App.tsx`,
`src/styles.css`, new `e2e/card-worker.mjs`, new `e2e/run-card-worker.sh`, `e2e/smoke.txt`, `docs/planned.md`
(all under `projects/kanban/`).

### App.tsx

1. In the big `import { … } from "./api.ts";` list, after `absoluteTime,` add `relativeTime,`.
2. After the `./boardSearch.ts` import line (or the `./seen.ts` line if step 2 is in), add
   `import { isDoingColumn, lastActivity } from "./worker.ts";`
3. In the card tile, directly after the `<span class="title title-link" …>{card.title}</span>` element and before
   `<Show when={card.subtasks.total > 0 || staleOf(card)}>`, insert:
   ```tsx
                      <Show when={isDoingColumn(card.column) ? card.worker : undefined}>
                        {(w) => {
                          const last = () => lastActivity(w(), card.id, historyEvents());
                          return (
                            <div class="card-worker" title={`${w().who} picked this up ${absoluteTime(w().startedAt)}; last wrote to it ${absoluteTime(last())}`}>
                              <span class="worker-chip"><span class="visually-hidden">On it: </span>{w().who}</span>
                              <span class="worker-age"><span class="visually-hidden">last wrote </span>{relativeTime(last(), historyNow())}</span>
                            </div>
                          );
                        }}
                      </Show>
   ```

### styles.css

After the `.visually-hidden { … }` line add:
```css
/* Doing cards: who picked the card up (its newest "started:" comment) and when they last wrote to it (worker.ts). */
.card-worker { flex-basis: 100%; display: flex; align-items: center; gap: 0.4rem; min-width: 0; font-size: 0.75rem; color: var(--muted); }
.worker-chip { font-weight: 600; color: var(--text); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; max-width: 12rem; }
.worker-age { white-space: nowrap; font-variant-numeric: tabular-nums; }
```

### e2e

1. `run-card-worker.sh`: copy `run-board-search.sh`. Comment line
   `# Doing cards show who is on them and when they last wrote to them e2e (card-worker.mjs)`, `PORT=8187`, spec line
   `( cd projects/kanban/e2e && PORT=$PORT node card-worker.mjs ) || fail=1`. Run `chmod +x` on it.
2. `card-worker.mjs`: header and helpers as `board-search.mjs`, `PORT || "8187"`, `TIMEOUT = 20000`, plus:
   ```js
   const MIN = 60_000;
   const stamp = (msAgo) => new Date(Date.now() - msAgo).toISOString().replace(/:/g, "-");
   const tile = (title) => p.locator(".card", { has: p.locator(".title", { hasText: title }) });
   const say = (id, msAgo, author, text) => p.evaluate(([path, text]) => window.riftpipe.writeFile(path, text), [`tickets/${id}/comments/${stamp(msAgo)}__${author}.md`, text]);
   const card = (id, title, column) => /* as in card-seen.mjs */;
   /** Wait until `title`'s tile shows worker `who` and age `age` (exact .worker-chip / .worker-age text). */
   const shows = (title, who, age, what) => p.waitForFunction(([title, chip, age]) => {
     const t = [...document.querySelectorAll(".card")].find((c) => c.querySelector(".title")?.textContent?.trim() === title);
     return t?.querySelector(".worker-chip")?.textContent === chip && t?.querySelector(".worker-age")?.textContent === age;
   }, [title, `On it: ${who}`, `last wrote ${age}`], { timeout: TIMEOUT }).catch(() => fail(`${what}: “${title}” doesn't show ${who} · ${age}`));
   ```
   Steps, each ending with `console.log("✓ …")`:
   1. `goto`, `openBoard`. `card("tk_work0001", "Agent card", "Doing")`, `card("tk_work0002", "Todo card", "Todo")`,
      `card("tk_work0003", "Nobody on it", "Doing")`. Comments: `say("tk_work0001", 180 * MIN, "agent-a", "started: agent-a on it")`,
      `say("tk_work0001", 120 * MIN, "someone-else", "a note")`, `say("tk_work0002", 60 * MIN, "agent-a", "started: too early")`,
      `say("tk_work0003", 60 * MIN, "agent-a", "just a comment")`.
      `shows("Agent card", "agent-a", "3 h ago", "started 3 h ago")`. Then wait 1000 ms and check
      `tile("Todo card").locator(".card-worker")` and `tile("Nobody on it").locator(".card-worker")` have count 0.
      Check the `.card-worker` `title` attribute of "Agent card" starts with `"agent-a picked this up "`.
      Log `✓ a Doing card shows who started it; Todo cards and Doing cards with no "started:" don't`.
   2. `say("tk_work0001", 10 * MIN, "agent-a", "progress")` → `shows("Agent card", "agent-a", "10 min ago", "a newer comment by the worker")`.
      Log `✓ the worker's newer comment updates the age`.
   3. An event by the worker through the CLI's `author` field: write `events/${"feedface".repeat(8)}.jsonl` (one
      line, `JSON.stringify({ ts: new Date(Date.now() - 2 * MIN).toISOString(), device: "feedface".repeat(8), kind: "card.edit", id: "tk_work0001", field: "title", value: "Agent card", author: "agent-a" }) + "\n"`)
      → `shows("Agent card", "agent-a", "2 min ago", "a newer card event by the worker")`.
      Log `✓ the worker's history events count as activity`.
   4. `say("tk_work0001", 5 * MIN, "agent-b", "started: taking over")` → wait 1000 ms. The 2-min event is
      agent-a's, so it no longer counts: `shows("Agent card", "agent-b", "5 min ago", "a newer started: by another author")`.
      Log `✓ the newest "started:" names the worker`.
   5. Rewrite `tickets/tk_work0001/row.toml` to `column = "Done"`, `done = true`, `position = 1`. Wait until
      `tile("Agent card").locator(".card-worker")` has count 0 (poll with `p.waitForFunction` on the DOM,
      `TIMEOUT`). Log `✓ out of Doing, no chip`.
   6. `console.log("\nPASS — Doing cards show who is on them")`.
3. `smoke.txt`: add the line `card-worker` after `card-seen` (or after `board-search` if step 2 isn't in).

### docs

In `docs/planned.md`, after the bullet step 2 added (or after **Board search**), add:
```md
- **Who is on a Doing card:** a card in a Doing column shows who picked it
  up (the author of its newest comment starting `started:`) and how long
  since they last wrote to it: the newest of their comments on the card and
  the card's history events carrying their name (the CLI's `author`). Read
  from what agents already write; no new fields (`src/worker.ts`,
  `e2e/card-worker.mjs`).
```

**Check:** E2E `card-worker`. Passing = `pass  card-worker <N>s`, exit 0.

**Commit:** `kanban web: Doing cards show who is on them and when they last wrote to them (tk_a7698978)`

Then tick tk_a7698978 subtasks `"Who" chip on cards in Doing`, `Last-activity age next to it` and `Browser test`.

---

## Step 5 (`pi`): `shortcuts.ts`, the keyboard map and focus moves (tk_18d3ed2b)

Files: new `projects/kanban/src/shortcuts.ts`, new `projects/kanban/src/shortcuts.test.ts`. Nothing else.

1. Create `src/shortcuts.ts` with exactly:

```ts
// The board's keyboard shortcuts (tk_18d3ed2b): which key does what, the `?` help's list, and where the card
// focus moves. Pure: App.tsx has the one keydown handler and the DOM. `/` (the board search) is App.tsx's
// own handler, from the search card; it's listed here for the help only.
import { isDoneColumn } from "./boardFormat.ts";

export type Dir = "left" | "right" | "up" | "down";
export type ShortcutAction = "new" | "help" | "move-left" | "move-right" | Dir;

/** The `?` help's rows, in order. */
export const SHORTCUTS: { keys: string[]; what: string }[] = [
  { keys: ["n"], what: "New card in Todo" },
  { keys: ["/"], what: "Search cards" },
  { keys: ["←", "↑", "→", "↓"], what: "Move between cards" },
  { keys: ["Enter"], what: "Open the card" },
  { keys: ["["], what: "Move the card one column left" },
  { keys: ["]"], what: "Move the card one column right" },
  { keys: ["?"], what: "Show or hide this list" },
  { keys: ["Esc"], what: "Close the card or a dialog; clear the search" },
];

const ARROWS: Record<string, Dir> = { ArrowLeft: "left", ArrowRight: "right", ArrowUp: "up", ArrowDown: "down" };

/** The shortcut key event `e` asks for, or null. Never with Ctrl, Meta or Alt; with Shift only `?`. */
export function shortcutFor(e: { key: string; ctrlKey: boolean; metaKey: boolean; altKey: boolean; shiftKey: boolean }): ShortcutAction | null {
  if (e.ctrlKey || e.metaKey || e.altKey) return null;
  if (e.key === "?") return "help";
  if (e.shiftKey) return null;
  if (e.key === "n") return "new";
  if (e.key === "[") return "move-left";
  if (e.key === "]") return "move-right";
  return ARROWS[e.key] ?? null;
}

/** Whether a key event on `target` is typing: in an input, textarea or select, or editable content. */
export function isTypingTarget(target: unknown): boolean {
  const el = target as { isContentEditable?: boolean; closest?: (sel: string) => unknown } | null;
  if (el === null || typeof el !== "object") return false;
  if (el.isContentEditable === true) return true;
  return typeof el.closest === "function" && el.closest("input, textarea, select") !== null;
}

/** The column `n` adds a card to: the one named Todo (any case), else the first that isn't Done; null with none. */
export function newCardColumn(columns: readonly string[]): string | null {
  return columns.find((c) => c.trim().toLowerCase() === "todo") ?? columns.find((c) => !isDoneColumn([...columns], c)) ?? null;
}

/** The column next to `current` in `columns` (`dir` -1 left, 1 right), or null at the edge or when `current` isn't there. */
export function neighbourColumn(columns: readonly string[], current: string, dir: -1 | 1): string | null {
  const i = columns.indexOf(current);
  if (i < 0) return null;
  return columns[i + dir] ?? null;
}

export type GridPos = { col: number; row: number };

/** Where card `key` sits in `grid` (each shown column's card keys, top to bottom), or null. */
export function findPos(grid: readonly (readonly string[])[], key: string): GridPos | null {
  for (let col = 0; col < grid.length; col++) {
    const row = grid[col].indexOf(key);
    if (row >= 0) return { col, row };
  }
  return null;
}

/** Where the card focus goes from `at` (null: no card focused) by `dir`. With none focused: the first card of
 *  the first column that has one, whatever `dir`. Up/down: the card above/below, staying put at the ends.
 *  Left/right: the nearest column that way with cards, at the same row or its last card; staying put when
 *  there's none. Null only when the grid has no cards. */
export function stepFocus(grid: readonly (readonly string[])[], at: GridPos | null, dir: Dir): GridPos | null {
  if (at === null) {
    const col = grid.findIndex((c) => c.length > 0);
    return col < 0 ? null : { col, row: 0 };
  }
  if (dir === "up") return { col: at.col, row: Math.max(0, at.row - 1) };
  if (dir === "down") return { col: at.col, row: Math.min(grid[at.col].length - 1, at.row + 1) };
  const step = dir === "left" ? -1 : 1;
  for (let col = at.col + step; col >= 0 && col < grid.length; col += step) {
    if (grid[col].length > 0) return { col, row: Math.min(at.row, grid[col].length - 1) };
  }
  return at;
}
```

2. Create `src/shortcuts.test.ts` with these tests (`const k = (key: string, mods = {}) => ({ key, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false, ...mods });`):
   - `"shortcutFor — the keys, and none with modifiers"`: `n` → `"new"`, `?` with `shiftKey: true` → `"help"`,
     `[` → `"move-left"`, `]` → `"move-right"`, `ArrowUp` → `"up"` (and the other three arrows), `N`, `x`,
     `Enter`, `/` → null; `n` with `ctrlKey`, `metaKey` or `altKey` → null; `ArrowDown` with `shiftKey` → null;
     `?` with `metaKey` → null.
   - `"isTypingTarget — fields and editable content, not buttons or nothing"`: `null` and `undefined` → false;
     `{ isContentEditable: true }` → true; `{ isContentEditable: false, closest: (s) => s.includes("input") ? {} : null }` → true;
     `{ isContentEditable: false, closest: () => null }` → false; `{}` → false.
   - `"newCardColumn"`: `["Backlog","TODO","Done"]` → `"TODO"`; `["Done","Next","Later"]` → `"Next"`;
     `["Done"]` → null; `[]` → null.
   - `"neighbourColumn"`: on `["A","B","C"]`: `("B",-1)` → `"A"`, `("B",1)` → `"C"`, `("A",-1)` → null,
     `("C",1)` → null, `("Z",1)` → null.
   - `"findPos and stepFocus"`: `grid = [["a","b","c"], [], ["d"]]`: `findPos(grid,"d")` → `{col:2,row:0}`,
     `findPos(grid,"z")` → null; `stepFocus(grid, null, "left")` → `{col:0,row:0}`; from `{0,0}` down → `{0,1}`;
     from `{0,2}` down → `{0,2}`; from `{0,0}` up → `{0,0}`; from `{0,2}` right → `{2,0}`; from `{2,0}` left →
     `{0,0}`; from `{2,0}` right → `{2,0}`; `stepFocus([[],[]], null, "down")` → null.
   - `"SHORTCUTS lists every key the handler takes"`: the flattened `keys` include `"n"`, `"/"`, `"["`, `"]"`,
     `"?"`, `"Enter"`, `"Esc"`.

**Check:** UNIT `shortcuts.test.ts`. Passing = `ok | 6 passed | 0 failed`.

**Commit:** `kanban: shortcuts.ts, the board's key map, the help list and card focus moves (tk_18d3ed2b)`

---

## Step 6 (`pi`): the shortcuts and the `?` help in the board (tk_18d3ed2b)

Needs step 5, and step 4 (both edit `App.tsx`, `styles.css`, `smoke.txt`, `planned.md`). Files: `src/App.tsx`,
`src/styles.css`, new `e2e/shortcuts.mjs`, new `e2e/run-shortcuts.sh`, `e2e/smoke.txt`, `docs/planned.md`
(all under `projects/kanban/`).

### App.tsx

1. After the last of the `./boardSearch.ts` / `./seen.ts` / `./worker.ts` import lines, add:
   `import { findPos, isTypingTarget, neighbourColumn, newCardColumn, SHORTCUTS, shortcutFor, stepFocus, type ShortcutAction } from "./shortcuts.ts";`
2. After `const [showActivity, setShowActivity] = createSignal(false);` add:
   ```ts
     // The keyboard shortcuts' help (`?`, or the top bar's ? button).
     const [showHelp, setShowHelp] = createSignal(false);
   ```
3. In the existing Escape handler (`// Escape closes a dialog, else the Activity panel …`), after
   `if (e.key !== "Escape") return;` add `if (showHelp()) return void setShowHelp(false);`
4. Directly after the `/` handler (the `window.addEventListener("keydown", …)` under the comment
   `` // `/` focuses the board search — not while typing in a field, or with a dialog or a card open. ``),
   still inside `onMount`, add:
   ```ts
       // The board's shortcuts (`shortcuts.ts`; `?` lists them): never while typing in a field, nor with a card or a
       // dialog open (the help itself still toggles with `?`).
       window.addEventListener("keydown", (e) => {
         if (e.defaultPrevented || isTypingTarget(e.target)) return;
         const action = shortcutFor(e);
         if (action === null || open() || showShare() || showNewBoard() || addBoardReq()) return;
         if (action === "help") {
           e.preventDefault();
           setShowHelp((v) => !v);
           return;
         }
         if (showHelp() || liveBoard() === null || noAccess() || archiveShown()) return;
         if (runShortcut(action)) e.preventDefault();
       });
   ```
5. Directly after the `moveToColumn` function (ends `await patchCard(card.project, card.id, { column: col, position: end });` / `};`), add:
   ```ts
     /** Focus card `key`'s title (in `column`, when given), retrying while a reload paints it (up to ~3 s). */
     const focusCard = (key: string, column?: string, tries = 60) => {
       const inCol = column === undefined ? "" : `section.column[data-column="${CSS.escape(column)}"] `;
       const el = document.querySelector<HTMLElement>(`${inCol}article.card[data-card-key="${CSS.escape(key)}"] .title-link`);
       if (el) {
         el.focus();
         el.scrollIntoView({ block: "nearest", inline: "nearest" });
       } else if (tries > 0) setTimeout(() => focusCard(key, column, tries - 1), 50);
     };
     /** Run board shortcut `action` (`shortcuts.ts`); whether it did anything (then the key's default is prevented). */
     const runShortcut = (action: Exclude<ShortcutAction, "help">): boolean => {
       if (action === "new") {
         const col = readOnly() ? null : newCardColumn(board.columns);
         const input = col === null ? null : document.querySelector<HTMLInputElement>(`section.column[data-column="${CSS.escape(col)}"] .add-card input[type=text]`);
         input?.focus();
         return input != null;
       }
       const current = (document.activeElement as HTMLElement | null)?.closest<HTMLElement>("article.card[data-card-key]")?.dataset.cardKey ?? null;
       if (action === "move-left" || action === "move-right") {
         const card = current === null ? undefined : board.cards.find((c) => c.key === current);
         if (!card || card.readonly || readOnly()) return false;
         const to = neighbourColumn(board.colsOf[card.project] ?? board.columns, card.column, action === "move-left" ? -1 : 1);
         if (to === null) return false;
         void moveToColumn(card.key, to).then(() => focusCard(card.key, to));
         return true;
       }
       const grid = [...document.querySelectorAll<HTMLElement>("main.columns section.column")]
         .map((s) => [...s.querySelectorAll<HTMLElement>("article.card[data-card-key]")].map((a) => a.dataset.cardKey ?? ""));
       const next = stepFocus(grid, current === null ? null : findPos(grid, current), action);
       if (next === null) return false;
       focusCard(grid[next.col][next.row]);
       return true;
     };
   ```
6. In the columns' `<section classList={{ column: true, "drag-over": … }}`, add the attribute `data-column={col}`.
   On the card `<article classList={{ card: true, … }}`, add `data-card-key={card.key}`.
7. In the top bar, directly before `<select class="theme-select" …>`, add:
   ```tsx
             <button class="shortcuts-btn" aria-label="Keyboard shortcuts" aria-keyshortcuts="?" title="Keyboard shortcuts (?)" onClick={() => setShowHelp(true)}>?</button>
   ```
8. Directly after the `<Show when={showShare()}> … </Show>` block (the Share dialog), add:
   ```tsx
         <Show when={showHelp()}>
           <>
             <div class="shortcuts-backdrop" onClick={() => setShowHelp(false)} />
             <div class="shortcuts-dialog" role="dialog" aria-label="Keyboard shortcuts">
               <h3>Keyboard shortcuts</h3>
               <dl class="shortcuts-list">
                 <For each={SHORTCUTS}>
                   {(s) => (
                     <>
                       <dt><For each={s.keys}>{(k) => <kbd>{k}</kbd>}</For></dt>
                       <dd>{s.what}</dd>
                     </>
                   )}
                 </For>
               </dl>
               <button type="button" class="shortcuts-close" ref={(el) => queueMicrotask(() => el.focus())} onClick={() => setShowHelp(false)}>Close</button>
             </div>
           </>
         </Show>
   ```

### styles.css

1. Add `.shortcuts-backdrop` to the backdrop selector list (`.share-backdrop, .new-board-backdrop, .add-board-backdrop`),
   `.shortcuts-dialog` to the dialog selector list (`.share-dialog, .new-board-dialog, .add-board-dialog`), and
   `.shortcuts-dialog h3` to the `h3` list after it. Mind the commas.
2. After the `.dialog-actions { … }` line add:
   ```css
   /* The keyboard shortcuts' help (shortcuts.ts): keys on the left, what they do on the right. */
   .shortcuts-list { display: grid; grid-template-columns: max-content 1fr; gap: 0.35rem 1rem; margin: 0; }
   .shortcuts-list dt { display: flex; gap: 0.25rem; }
   .shortcuts-list dd { margin: 0; }
   .shortcuts-list kbd { padding: 0 0.35rem; border: 1px solid var(--border-strong); border-radius: 3px; font: 0.8rem/1.4 ui-monospace, monospace; }
   .shortcuts-close { align-self: flex-end; }
   ```

### e2e

1. `run-shortcuts.sh`: copy `run-board-search.sh`. Comment line `# Keyboard shortcuts e2e: n, arrows, [ ], Enter, ?, never while typing (shortcuts.mjs)`,
   `PORT=8188`, spec line `( cd projects/kanban/e2e && PORT=$PORT node shortcuts.mjs ) || fail=1`. Run `chmod +x` on it.
2. `shortcuts.mjs`: header and helpers as `board-search.mjs`, `PORT || "8188"`, `TIMEOUT = 20000`, plus `column`,
   `tile`, `card(id, title, column, position)` (as in card-seen.mjs, with `position` written) and:
   ```js
   const focused = () => p.evaluate(() => {
     const a = document.activeElement;
     return { title: a?.closest("article.card")?.querySelector(".title")?.textContent?.trim() ?? null, column: a?.closest("section.column")?.getAttribute("data-column") ?? null };
   });
   const expectFocus = async (title, col, what) => {
     try {
       await p.waitForFunction(([t, c]) => { const a = document.activeElement; return a?.closest("article.card")?.querySelector(".title")?.textContent?.trim() === t && a?.closest("section.column")?.getAttribute("data-column") === c; }, [title, col], { timeout: TIMEOUT });
     } catch { fail(`${what}: focus on ${JSON.stringify(await focused())}, want “${title}” in ${col}`); }
   };
   const blur = () => p.evaluate(() => document.activeElement?.blur());
   const help = p.locator(".shortcuts-dialog");
   ```
   Steps, each ending with `console.log("✓ …")`:
   1. `goto`, `openBoard`. `card("tk_keys0001", "T1", "Todo", 1)`, `card("tk_keys0002", "T2", "Todo", 2)`,
      `card("tk_keys0003", "D1", "Doing", 1)`; wait for the three tiles.
   2. `blur()`, press `?` (`p.keyboard.press("?")`). `help.waitFor()`. Its text contains `New card in Todo` and
      `Move the card one column right`. Press `Escape` → `help.waitFor({ state: "detached" })`. Click
      `.shortcuts-btn` → `help.waitFor()`. Press `?` → detached. Log `✓ ? and the ? button show the shortcuts; Esc and ? close them`.
   3. `blur()`, press `n`. The focused element is `column("Todo").locator(".add-card input")` (check with
      `evaluate((e) => e === document.activeElement)`) and its value is `""`. `p.keyboard.type("Via keyboard")`,
      press `Enter`, wait for `tile("Via keyboard")` in `column("Todo")`. Log `✓ n starts a card in Todo`.
   4. Typing guard: click `.board-search`, `p.keyboard.type("n[?")`. Its `inputValue()` is `"n[?"`, it is still
      `document.activeElement`, and `help` count is 0. `fill("")` the search; then `column("Todo")` holds `T1`,
      `T2` and `Via keyboard` (the search hid them while it held text). Log `✓ keys typed in a field stay there`.
   5. `blur()`. `ArrowDown` → `expectFocus("T1", "Todo")`. `ArrowDown` → `("T2","Todo")`. `ArrowRight` →
      `("D1","Doing")`. `ArrowLeft` → `("T1","Todo")` (row 0 of Todo). `ArrowUp` → `("T1","Todo")`.
      Log `✓ arrow keys move between cards`.
   6. With T1 focused: press `]` → `expectFocus("T1", "Doing")` and `column("Doing")` holds T1. Press `[` →
      `expectFocus("T1", "Todo")`. Press `[` again (Todo is the first column) → after 500 ms T1 is still in Todo.
      Log `✓ [ and ] move the focused card a column and keep focus on it`.
   7. Press `Enter` → `.drawer` appears and holds `T1`. Press `]` → after 500 ms T1 is still in Todo (no shortcut
      with a card open). Press `Escape` → `.drawer` detached. Log `✓ Enter opens the focused card; shortcuts are off while it's open`.
   8. `blur()`, press `/` → `.board-search` is `document.activeElement`. Press `Escape`. Log `✓ / still focuses the search`.
   9. `console.log("\nPASS — keyboard shortcuts work")`.
3. `smoke.txt`: add `shortcuts` after `card-worker` (or after the last line this plan added that's in).

### docs

In `docs/planned.md`, after the bullet(s) steps 2 and 4 added (or after **Board search**), add:
```md
- **Keyboard shortcuts:** `n` starts a card in Todo, `/` searches, the arrow
  keys move between cards, `[` / `]` move the focused card a column left or
  right, Enter opens it, `?` (or the top bar's ? button) lists them, Esc closes.
  One keydown handler; none fire while typing in a field or with a card or
  dialog open (`src/shortcuts.ts`, `e2e/shortcuts.mjs`).
```

**Check:** E2E `shortcuts`. Passing = `pass  shortcuts <N>s`, exit 0.

**Commit:** `kanban web: keyboard shortcuts (n, arrows, [ ], Enter, ?) with a help dialog; never while typing (tk_18d3ed2b)`

Then tick tk_18d3ed2b subtasks `Shortcuts work and never fire while typing`, `` `?` help pop-up `` and `Browser test`.

---

## Step 7 (supervisor only): full gate, deploy, live check

Not for plan-workers.

1. Review the six commits (diffs plus the e2e logs the workers reported). Merge `pi/qol-ui` through a PR.
2. `deploy/ci/periodic-status.sh` (agent.md: before any release). File cards for any new failure.
3. From a clean checkout of the merged trunk (detached at `origin/HEAD`), run `deploy/fastloop.sh`. That covers the
   full gate (rust, web, release, all smoke specs including `card-seen`, `card-worker` and `shortcuts`), the image
   and the deploy, and it waits until `/version.txt` matches. Any spec that `passed only on retry` goes into
   `deploy/ci/quarantine.txt` with a `#flaky` card, per agent.md. This deploy also takes tk_92fdb5c5 (search) live.
4. Live check on https://riftboard.rat-catfish.ts.net, in a browser that has the riftpipe board, desktop and phone
   widths. Save screenshots to `/tmp/qol-ui/live/`:
   - `curl -s https://riftboard.rat-catfish.ts.net/version.txt` matches the deployed commit.
   - **Tab title:** it reads `(N) riftpipe`, with N = `riftboard list riftpipe --column Review | wc -l`
     (screenshot of the tab strip).
   - **Dot:** `RIFTBOARD_AUTHOR=supervisor-check riftboard comment riftpipe <a Todo card> "dot check"`. The dot
     appears on that tile within seconds (screenshot). Open and close the card and the dot goes; reload and it
     stays gone. A second browser/profile shows no dots for older changes (first visit starts clean).
   - **Doing chips:** each Doing card shows the author of its latest `started:` comment (compare with
     `riftboard show riftpipe <id>`) and a plausible age (screenshot).
   - **Shortcuts:** `?` help (screenshot), arrows and Enter, `[`/`]` on a scratch card (move it back after), `n`,
     `/`.
5. Attach the screenshots to each card (`riftboard attach riftpipe <id> <png>`). Tick each card's `Live on the board`
   subtask, and tk_92fdb5c5's too. Move the three cards to Done with a closing comment naming the image tag and
   commit.

---

## Out of scope

- Search itself and the `/` key (tk_92fdb5c5, merged). Not rebound here.
- Syncing "seen" across devices, or any new board field. Seen stays in this browser's localStorage.
- Dots on other boards' cards in the All view, and dots in the archive. Only the live board's history is loaded.
- A Review count per board in the board switcher, browser notifications, or a favicon badge.
- Other column names for Review/Doing (e.g. "In progress", "QA"), or a setting to choose them.
- A worker chip outside Doing, or reading "finished:" comments to end it (moving the card out of Doing ends it).
- Shortcuts inside the card view (CardDetail), on the archive page, for multi-select, or to reorder within a column.
  `j`/`k` aliases, and configurable keys.
- CLI output (`riftboard list`/`show`). `Card.worker` isn't printed.

## Owner decisions (defaults taken; say if any should change)

1. **Own changes don't set the dot** (only another device's events do). Default: yes. The alternative is to dot
   every change, including your own.
2. **The first visit starts clean** (no dots for anything before it). Default: yes.
3. **Arrow keys with nothing focused focus the first card** (and stop the page scrolling). Default: yes.
4. **Review/Doing are found by column name** (`Review`, `Doing`, any case). Default: yes.
