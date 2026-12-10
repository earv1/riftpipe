# plan-qol-ui2.md: two riftboard web-app QoL cards

Board `riftpipe`, branch `pi/qol-ui2` (worktree `riftpipe-pi-qol-ui2`, from origin's trunk at cc214eb).

| card | what | steps |
| --- | --- | --- |
| tk_1a29d711 | Combined filters that live in the URL, so views can be bookmarked | 1, 2 |
| tk_d62aff84 | Add, rename, reorder and remove (empty) columns in the browser | 3, 4 |
| (supervisor) | Full gate, fastloop deploy, live check with screenshots | 5 |

Each card is two steps: a pure module with unit tests (plus, for columns, the board operations), then the UI wiring
with one smoke e2e spec. The steps go one card at a time, so each card's commits can land on their own.

## Coordination (found while planning)

- **No open PRs** (`gh pr list` is empty). Old local branches that aren't merged: `pi/provenance` (4 lines of
  `App.tsx`), `roles-capabilities` / `integrate-roles-capabilities` (the auth bar, plus other sections of `docs/planned.md`), `pi/card-links-addr` (only
  `e2e/card-links.mjs`). None touch the filter bar, the column header or the drop handler, so they don't overlap.
- **Search (tk_92fdb5c5), shortcuts, tab title, Doing chips are merged** (cc214eb). This plan keeps the search box,
  its `/` and Esc keys and `e2e/board-search.mjs`; the search text moves into the view filter (and the URL).
- **The CLI has no column commands.** It writes `board.md` in two ways only: `boardMd` (a new board: `# Title`, blank
  line, one `- Column` line per column) and `retitleBoardMd` (`rename`: one line changed, every other line kept
  byte-for-byte). Column edits here follow the second: they rewrite only the `- ` lines and keep the title,
  `repo:` and anything else.
- **The existing tag filter is one `<select class="tag-filter">`** used by `e2e/board-search.mjs`, `e2e/tags.mjs`
  and `e2e/shot-board-search.mjs`. Its option values (`<tag>`, `!<tag>`) stay, so `selectOption(".tag-filter",
  "bug")` still works (it now *adds* a filter). Only the "back to any" calls (`selectOption(".tag-filter", "")`)
  change, to clicking a chip. Step 2 updates those three specs.

## Decisions (made here; owner can overrule, see the end)

1. **Filter state** (module `src/viewFilter.ts`, type `ViewFilter`):
   - `query`: the search text, as typed.
   - `tags`: tags a card must have, **every one** (like the CLI's repeated `--tag`).
   - `noTags`: tags a card must **not** have (like `--no-tag`). A tag is never in both lists.
   - `hiddenColumns`: columns not shown, by exact name (both views; the All view's columns are a union by name).
   - `hiddenBoards`: the All view's existing board checkboxes (until now a signal; now in the filter too).
2. **URL params**, written after the app's other params, in this order: `q=<text>`, `tag=<t>` (repeated),
   `notag=<t>` (repeated), `hide=<column>` (repeated), `hideboard=<slug>` (repeated). Empty parts are not written.
   Bad values in a URL are dropped when read (not a tag after `normalizeTag`, a blank column, an invalid slug).
3. **History:** a filter change **rewrites the current entry** (`replaceState`); it never adds one. Typing in the
   search box waits 300 ms (`FILTER_URL_MS`) for a pause first, so fast typing doesn't hit the browser's
   history-rate limits; anything else is written at once. A pending write lands before the app pushes a new entry
   (opening a card, the archive). Back/Forward (and a pasted link) read the filter from the URL again.
4. **Switching boards or views starts unfiltered** (New board, the switcher, All view ↔ board, a card from
   another board in the All view). Back returns to the previous view with its filters, because that entry's URL
   still has them. Startup keeps the URL's filters (that's the bookmark).
5. **Tag UI:** the Tag `<select class="tag-filter">` becomes "add a filter": first option `add…`, then a "Cards
   with" group (`#t`, value `t`) and a "Cards without" group (`not #t`, value `!t`; `ungroomed` first, always
   offered, labelled `groomed only (no #ungroomed)` as today). Choosing one adds it and the select goes back to
   `add…`. Each active tag shows as a chip button (`#t ×` / `not #t ×`); clicking a chip drops it. A **Columns**
   `<details>` checklist hides/shows columns. A **Clear filters** button shows while any filter is on.
6. **Hidden columns** also affect `n` (new card goes to the first *visible* Todo-ish column) and `[` / `]` (move
   among visible columns only), and the status line counts only visible columns' cards.
7. **Column edits** (module `src/columnEdit.ts`, ops in `boardCore.ts`; board view only, live board, this device
   can write, not on the archive page):
   - **Add** (`+ Add column` after the last column, a `prompt()` like board rename): the new column goes **just
     before the Done column** (`doneColumn`: named Done, else the last), so the Done column stays the Done column.
   - **Rename** (column menu `⋯` → `Rename…`, a `prompt()`): board.md first, then every live card in that column
     gets the new `column` (and `done` as the new columns read it) in its `row.toml`. No `card.move` per card.
   - **Reorder:** drag a column's title onto another column (the dragged column takes that column's place), or
     the menu's `Move left` / `Move right` (keyboard and touch).
   - **Remove** (menu → `Remove`): only when no live card is in the column (archived cards don't count), never the
     last column. No confirm (nothing is lost). The button is disabled otherwise; the core op checks again.
   - Names: trimmed, inner whitespace collapsed, at most 40 characters, unique **in any case** (`todo` vs `Todo`
     is refused; a case-only rename of the same column is fine).
   - Errors (a duplicate name, a column that still holds cards) show in an `alert()`, like board rename.
   - Each logs an event the Activity panel describes: `column.add {column}`, `column.rename {from, to, cards}`,
     `column.move {column, to}`, `column.remove {column}`.
   - `parseBoardMd` now drops a column listed twice (keeps the first): two devices moving the same column at once
     can merge into two `- X` lines (board.md merges as text).

## Rules for every worker (read first)

- **Build and test on hal only, never on the laptop.** Every check runs in slot `qol-ui2` at low priority:
  ```sh
  HAL_SLOT=qol-ui2 deploy/hal-check.sh -- 'nice -n 19 bash -c "<cmd>"'
  ```
  `<cmd>` runs at the repo root in the dev container. None of the commands below contains a `"` or a `'`. Runs on
  one slot wait for each other on a lock, so two workers in parallel just queue. Never run `deploy/fastloop.sh`,
  `deploy/ci/gate.sh`, an image build or a deploy (that's step 5, the supervisor's).
- The check commands (`<cmd>`):
  - **UNIT `<file>`:** `cd projects/kanban && deno install -q && deno test -q src/<file>`
    Passing = exit 0 and `ok | N passed | 0 failed`.
  - **UNIT-ALL:** `cd projects/kanban && deno install -q && deno test -q src/ && deno test -q --allow-read --allow-write --allow-env cli/`
    Passing = exit 0 and two `ok | N passed | 0 failed` lines.
  - **E2E `<spec1> <spec2> …`** (the specs through the smoke lane, as the gate runs them: docs/ci.md → The gate,
    Hermetic network). Build once, then one `SMOKE_ONLY=<spec>` run per spec, chained with `&&`, each into its own
    output dir. For two specs `a` and `b` the command is:
    ```
    CARGO_BUILD_JOBS=2 cargo build -q --bin riftpipe && (cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg) && deploy/ci/wasm-opt-cached.sh projects/kanban/wasm/pkg/kanban_wasm_bg.wasm && (cd projects/kanban && deno install -q && deno check src/index.tsx cli/riftboard.ts && deno test -q src/ && deno task build) && SMOKE_ONLY=a deploy/ci/hermetic-net.sh target/debug/riftpipe projects/kanban/e2e/run-suite.sh smoke /tmp/smoke-qol-ui2-a && SMOKE_ONLY=b deploy/ci/hermetic-net.sh target/debug/riftpipe projects/kanban/e2e/run-suite.sh smoke /tmp/smoke-qol-ui2-b
    ```
    (Add one more `&& SMOKE_ONLY=<spec> deploy/ci/hermetic-net.sh target/debug/riftpipe projects/kanban/e2e/run-suite.sh smoke /tmp/smoke-qol-ui2-<spec>`
    per further spec.) Passing = exit 0 and one line `pass  <spec> <N>s` per spec. `FLAKY <spec>` counts as a
    failure: run that spec once more. If it is flaky again, stop and report it (both runs' output). The first run on
    the slot compiles from cold (several minutes).
- A hook blocks shell commands containing the word for the default branch (m-a-i-n). Don't type it in Bash. Use
  `origin/HEAD` for git refs.
- Commit each step on `pi/qol-ui2` with the message given. Never push. The supervisor merges.
- After a step's check passes and it is committed, tick the subtasks given for that step with
  `RIFTBOARD_AUTHOR=<your worker name> riftboard subtask riftpipe <card> done "<subtask text>"` and comment
  `riftboard comment riftpipe <card> "step N done: <commit sha>, <check> passed"` (steps without subtasks: just the
  comment).
- If a check fails for a reason this plan didn't foresee, stop and report. Don't redesign.
- Copy names, strings, class names and data attributes exactly. The e2e specs and the docs quote them.
- "Insert after X" means directly after the line or block quoted as X. Line numbers are only hints (cc214eb).

## Order and parallelism

- **Card order:** 1 → 2 (tk_1a29d711), 3 → 4 (tk_d62aff84).
- **Steps 1 and 3 touch nothing in common** (step 1: two new files; step 3: two new files plus `boardFormat.ts`,
  `boardFormat.test.ts`, `boardCore.ts`, `boardCore.test.ts`, `history.ts`, `history.test.ts`). They can go to two
  plan-workers at once.
- **Steps 2 and 4 both edit `App.tsx`, `styles.css`, `e2e/smoke.txt` and `docs/planned.md`**, so run them one after
  the other: 2 (after 1), then 4 (after 2 and 3).
- Step 5 is the supervisor's, after all four are merged.

---

## Step 1 (`pi`): `viewFilter.ts`, the filter and its URL form (tk_1a29d711)

Files: new `projects/kanban/src/viewFilter.ts`, new `projects/kanban/src/viewFilter.test.ts`. Nothing else.

1. Create `projects/kanban/src/viewFilter.ts` with exactly:

```ts
// The board's view filter (tk_1a29d711): the search text, tags a card must have and tags it must not
// have, hidden columns, and (All view) hidden boards. Pure (no DOM): App.tsx keeps one in a signal and in
// the address bar next to `b` and `card`, so a bookmark or a link opens the same view. Nothing here is
// written to the board or synced.
import { isValidBoardSlug } from "./boardList.ts";
import { isValidTag, normalizeTag } from "./tags.ts";

export interface ViewFilter {
  /** The board search, as typed (`matchesBoardSearch`); "" = every card. */
  query: string;
  /** Tags a card must have, every one. Sorted, unique. */
  tags: string[];
  /** Tags a card must not have, any of them. Sorted, unique, none of them in `tags`. */
  noTags: string[];
  /** Columns not shown, by exact name, in the order they were hidden. */
  hiddenColumns: string[];
  /** All view: boards whose cards are not shown, by slug, in the order they were hidden. */
  hiddenBoards: string[];
}

/** No filter: every card of every column (and board). */
export const NO_FILTER: ViewFilter = { query: "", tags: [], noTags: [], hiddenColumns: [], hiddenBoards: [] };

/** The URL query param each part lives in; `filterSearch` writes them in this order. */
export const FILTER_PARAMS = { query: "q", tags: "tag", noTags: "notag", hiddenColumns: "hide", hiddenBoards: "hideboard" } as const;

/** How long the URL waits for a pause in typing in the search box before it follows (ms). */
export const FILTER_URL_MS = 300;

const uniq = (xs: string[]): string[] => [...new Set(xs)];
const tagList = (raw: string[]): string[] => uniq(raw.map(normalizeTag).filter(isValidTag)).sort();

/** The filter a URL query string holds. Bad values are dropped: a tag that isn't one after `normalizeTag`,
 *  a blank column name (names are trimmed), a board slug that isn't valid; repeats are dropped too. A tag
 *  both wanted and excluded stays wanted only. */
export function parseFilterParams(search: string): ViewFilter {
  const q = new URLSearchParams(search);
  const tags = tagList(q.getAll(FILTER_PARAMS.tags));
  return {
    query: q.get(FILTER_PARAMS.query) ?? "",
    tags,
    noTags: tagList(q.getAll(FILTER_PARAMS.noTags)).filter((t) => !tags.includes(t)),
    hiddenColumns: uniq(q.getAll(FILTER_PARAMS.hiddenColumns).map((c) => c.trim()).filter((c) => c !== "")),
    hiddenBoards: uniq(q.getAll(FILTER_PARAMS.hiddenBoards).filter(isValidBoardSlug)),
  };
}

/** `search` with `f` in it: every filter param removed, the other params kept in their order, then `f`'s
 *  params appended (q, tag…, notag…, hide…, hideboard…). An empty part (a blank query too) writes nothing.
 *  "?…" or "". */
export function filterSearch(search: string, f: ViewFilter): string {
  const q = new URLSearchParams(search);
  for (const k of Object.values(FILTER_PARAMS)) q.delete(k);
  if (f.query.trim() !== "") q.append(FILTER_PARAMS.query, f.query);
  for (const t of f.tags) q.append(FILTER_PARAMS.tags, t);
  for (const t of f.noTags) q.append(FILTER_PARAMS.noTags, t);
  for (const c of f.hiddenColumns) q.append(FILTER_PARAMS.hiddenColumns, c);
  for (const b of f.hiddenBoards) q.append(FILTER_PARAMS.hiddenBoards, b);
  const s = q.toString();
  return s ? `?${s}` : "";
}

/** Whether `f` hides anything (a blank query doesn't). */
export function isFilterActive(f: ViewFilter): boolean {
  return f.query.trim() !== "" || f.tags.length > 0 || f.noTags.length > 0 || f.hiddenColumns.length > 0 ||
    f.hiddenBoards.length > 0;
}

/** Whether a card tagged `tags` passes `f`'s tag part: it has every one of `f.tags` and none of `f.noTags`. */
export function matchesTags(tags: readonly string[], f: Pick<ViewFilter, "tags" | "noTags">): boolean {
  return f.tags.every((t) => tags.includes(t)) && !f.noTags.some((t) => tags.includes(t));
}

/** `f` with `tag` wanted ("with"), excluded ("without") or neither (null). A new object. */
export function withTag(f: ViewFilter, tag: string, mode: "with" | "without" | null): ViewFilter {
  const tags = f.tags.filter((t) => t !== tag);
  const noTags = f.noTags.filter((t) => t !== tag);
  if (mode === "with") tags.push(tag);
  if (mode === "without") noTags.push(tag);
  return { ...f, tags: tags.sort(), noTags: noTags.sort() };
}

/** `f` with `column` hidden (true; it goes last) or shown (false). A new object. */
export function withColumnHidden(f: ViewFilter, column: string, hidden: boolean): ViewFilter {
  const rest = f.hiddenColumns.filter((c) => c !== column);
  return { ...f, hiddenColumns: hidden ? [...rest, column] : rest };
}

/** `f` with board `slug` hidden (true; it goes last) or shown (false) in the All view. A new object. */
export function withBoardHidden(f: ViewFilter, slug: string, hidden: boolean): ViewFilter {
  const rest = f.hiddenBoards.filter((s) => s !== slug);
  return { ...f, hiddenBoards: hidden ? [...rest, slug] : rest };
}

/** What the tag select's option `value` asks for: "<tag>" = with it, "!<tag>" = without it. Null for ""
 *  (its `add…` option) or anything that isn't a valid tag. */
export function tagChoice(value: string): { tag: string; mode: "with" | "without" } | null {
  const without = value.startsWith("!");
  const tag = without ? value.slice(1) : value;
  if (!isValidTag(tag)) return null;
  return { tag, mode: without ? "without" : "with" };
}

/** The Columns checklist's label on a board with `columns`: "Columns", or "Columns (N hidden)" counting only
 *  `columns` that `f` hides (a hidden name the board doesn't have isn't counted). */
export function columnFilterLabel(columns: readonly string[], f: Pick<ViewFilter, "hiddenColumns">): string {
  const n = columns.filter((c) => f.hiddenColumns.includes(c)).length;
  return n === 0 ? "Columns" : `Columns (${n} hidden)`;
}
```

2. Create `projects/kanban/src/viewFilter.test.ts` with exactly:

```ts
import assert from "node:assert/strict";
import {
  columnFilterLabel,
  filterSearch,
  isFilterActive,
  matchesTags,
  NO_FILTER,
  parseFilterParams,
  tagChoice,
  type ViewFilter,
  withBoardHidden,
  withColumnHidden,
  withTag,
} from "./viewFilter.ts";

const f = (over: Partial<ViewFilter> = {}): ViewFilter => ({ ...NO_FILTER, ...over });

Deno.test("parseFilterParams — no params is no filter; each param read; bad values and repeats dropped", () => {
  assert.deepEqual(parseFilterParams(""), NO_FILTER);
  assert.deepEqual(parseFilterParams("?b=riftpipe&card=tk_1"), NO_FILTER);
  assert.deepEqual(
    parseFilterParams("?b=riftpipe&q=login+bug&tag=security&tag=%23UI&notag=ungroomed&hide=Done&hide=In%20progress&hideboard=beta"),
    { query: "login bug", tags: ["security", "ui"], noTags: ["ungroomed"], hiddenColumns: ["Done", "In progress"], hiddenBoards: ["beta"] },
  );
  // Not a tag, a blank column, a bad slug, repeats: dropped. A tag both wanted and excluded stays wanted.
  assert.deepEqual(
    parseFilterParams("?tag=%21%21&tag=bug&tag=bug&notag=bug&notag=wip&hide=+&hide=Todo&hide=Todo&hideboard=Not+A+Slug"),
    { query: "", tags: ["bug"], noTags: ["wip"], hiddenColumns: ["Todo"], hiddenBoards: [] },
  );
});

Deno.test("filterSearch — the filter after the other params, empty parts left out; it reads back the same", () => {
  assert.equal(filterSearch("", NO_FILTER), "");
  assert.equal(filterSearch("?b=riftpipe", NO_FILTER), "?b=riftpipe");
  assert.equal(filterSearch("?b=x&q=old&tag=a&card=tk_1", NO_FILTER), "?b=x&card=tk_1");
  assert.equal(filterSearch("?b=x", f({ query: "   " })), "?b=x");
  const full = f({ query: "login bug", tags: ["security", "ui"], noTags: ["ungroomed"], hiddenColumns: ["In progress"], hiddenBoards: ["beta"] });
  const s = filterSearch("?b=riftpipe&card=tk_1", full);
  assert.equal(s, "?b=riftpipe&card=tk_1&q=login+bug&tag=security&tag=ui&notag=ungroomed&hide=In+progress&hideboard=beta");
  assert.deepEqual(parseFilterParams(s), full);
});

Deno.test("isFilterActive — anything but a blank query", () => {
  assert.equal(isFilterActive(NO_FILTER), false);
  assert.equal(isFilterActive(f({ query: "  " })), false);
  for (const over of [{ query: "x" }, { tags: ["a"] }, { noTags: ["a"] }, { hiddenColumns: ["Done"] }, { hiddenBoards: ["b"] }]) {
    assert.equal(isFilterActive(f(over)), true, JSON.stringify(over));
  }
});

Deno.test("matchesTags — every wanted tag, no excluded one", () => {
  assert.equal(matchesTags([], NO_FILTER), true);
  assert.equal(matchesTags(["bug", "ui"], f({ tags: ["bug", "ui"] })), true);
  assert.equal(matchesTags(["bug"], f({ tags: ["bug", "ui"] })), false);
  assert.equal(matchesTags(["bug", "ungroomed"], f({ tags: ["bug"], noTags: ["ungroomed"] })), false);
  assert.equal(matchesTags(["bug"], f({ tags: ["bug"], noTags: ["ungroomed"] })), true);
  assert.equal(matchesTags([], f({ noTags: ["ungroomed"] })), true);
});

Deno.test("withTag / withColumnHidden / withBoardHidden — new objects; a tag is wanted, excluded or neither", () => {
  const a = withTag(NO_FILTER, "ui", "with");
  assert.deepEqual(a.tags, ["ui"]);
  assert.deepEqual(NO_FILTER.tags, []);
  const b = withTag(withTag(a, "bug", "with"), "ui", "without");
  assert.deepEqual([b.tags, b.noTags], [["bug"], ["ui"]]);
  const c = withTag(b, "ui", null);
  assert.deepEqual([c.tags, c.noTags], [["bug"], []]);
  const h = withColumnHidden(withColumnHidden(NO_FILTER, "Done", true), "Todo", true);
  assert.deepEqual(h.hiddenColumns, ["Done", "Todo"]);
  assert.deepEqual(withColumnHidden(h, "Done", false).hiddenColumns, ["Todo"]);
  assert.deepEqual(withColumnHidden(h, "Done", true).hiddenColumns, ["Todo", "Done"]);
  assert.deepEqual(NO_FILTER.hiddenColumns, []);
  assert.deepEqual(withBoardHidden(NO_FILTER, "beta", true).hiddenBoards, ["beta"]);
  assert.deepEqual(withBoardHidden(withBoardHidden(NO_FILTER, "beta", true), "beta", false).hiddenBoards, []);
});

Deno.test("tagChoice — the tag select's option values", () => {
  assert.deepEqual(tagChoice("bug"), { tag: "bug", mode: "with" });
  assert.deepEqual(tagChoice("!ungroomed"), { tag: "ungroomed", mode: "without" });
  assert.equal(tagChoice(""), null);
  assert.equal(tagChoice("!"), null);
  assert.equal(tagChoice("Not a tag"), null);
});

Deno.test("columnFilterLabel — counts the hidden columns the board has", () => {
  assert.equal(columnFilterLabel(["Todo", "Done"], NO_FILTER), "Columns");
  assert.equal(columnFilterLabel(["Todo", "Done"], f({ hiddenColumns: ["Done"] })), "Columns (1 hidden)");
  assert.equal(columnFilterLabel(["Todo", "Done"], f({ hiddenColumns: ["Done", "Todo", "Gone"] })), "Columns (2 hidden)");
});
```

**Check:** UNIT `viewFilter.test.ts`. Passing = `ok | 7 passed | 0 failed`.

**Commit:** `kanban: viewFilter.ts, the board's view filter (tags with/without, hidden columns, search) and its URL form (tk_1a29d711)`

Comment on tk_1a29d711 (no subtask yet).

---

## Step 2 (`pi`): combined filters in the filter bar and the URL (tk_1a29d711)

Needs step 1. Files: `projects/kanban/src/boardSearch.ts`, `projects/kanban/src/boardSearch.test.ts`,
`projects/kanban/src/App.tsx`, `projects/kanban/src/styles.css`, new `projects/kanban/e2e/view-filters.mjs`, new
`projects/kanban/e2e/run-view-filters.sh`, `projects/kanban/e2e/smoke.txt`, `projects/kanban/e2e/board-search.mjs`,
`projects/kanban/e2e/tags.mjs`, `projects/kanban/e2e/shot-board-search.mjs`, `projects/kanban/e2e/multi-board.mjs`,
`projects/kanban/docs/planned.md`.

### boardSearch.ts

1. In the file's top comment, replace `` alongside the tag filter (`matchesTagFilter`); `` with
   `` alongside the tag filter (`viewFilter.ts`); ``.
2. Replace the whole `boardFilterStatus` function and its doc comment (from `/** The line under the board search:`
   to the function's closing `}`) with:

```ts
/** The tag part of the view filter in words: "with #a #b", "without #c", both ("with #a without #c"), or "". */
export function tagFilterPhrase(f: { tags: readonly string[]; noTags: readonly string[] }): string {
  const parts: string[] = [];
  if (f.tags.length > 0) parts.push(`with ${f.tags.map((t) => "#" + t).join(" ")}`);
  if (f.noTags.length > 0) parts.push(`without ${f.noTags.map((t) => "#" + t).join(" ")}`);
  return parts.join(" ");
}

/** The line under the board search: how many cards the search and the tag filter (`tags`: wanted and
 *  excluded tags, `viewFilter.ts`) leave on the board, `shown`. With no query it speaks only when the tag
 *  filter leaves nothing; with neither it is "". */
export function boardFilterStatus(shown: number, query: string, tags: { tags: readonly string[]; noTags: readonly string[] }): string {
  const q = query.trim();
  const tag = tagFilterPhrase(tags);
  if (q === "") return tag !== "" && shown === 0 ? `No cards ${tag}` : "";
  const count = shown === 0 ? "No cards match" : shown === 1 ? "1 card matches" : `${shown} cards match`;
  return `${count} “${q}”${tag === "" ? "" : ` ${tag}`}`;
}
```

### boardSearch.test.ts

Replace the whole `Deno.test("boardFilterStatus — …", () => { … });` block with:

```ts
const NONE = { tags: [], noTags: [] };

Deno.test("boardFilterStatus — counts with a query, speaks for the tag filter only when it empties the board", () => {
  assert.equal(boardFilterStatus(5, "", NONE), "");
  assert.equal(boardFilterStatus(2, "", { tags: ["bug"], noTags: [] }), "");
  assert.equal(boardFilterStatus(0, "", { tags: ["bug"], noTags: [] }), "No cards with #bug");
  assert.equal(boardFilterStatus(0, "", { tags: [], noTags: ["ungroomed"] }), "No cards without #ungroomed");
  assert.equal(boardFilterStatus(0, " zzz ", NONE), "No cards match “zzz”");
  assert.equal(boardFilterStatus(1, "login", NONE), "1 card matches “login”");
  assert.equal(boardFilterStatus(3, "login", { tags: ["bug"], noTags: [] }), "3 cards match “login” with #bug");
  assert.equal(boardFilterStatus(0, "login", { tags: [], noTags: ["ungroomed"] }), "No cards match “login” without #ungroomed");
  assert.equal(boardFilterStatus(2, "login", { tags: ["a", "b"], noTags: ["c"] }), "2 cards match “login” with #a #b without #c");
  assert.equal(boardFilterStatus(0, "", { tags: [], noTags: ["c", "d"] }), "No cards without #c #d");
});
```

### App.tsx

1. In the big `from "./api.ts"` import, delete the line `  matchesTagFilter,` (it is no longer used).
2. After the line `import { boardFilterStatus, matchesBoardSearch } from "./boardSearch.ts";` add:
   ```ts
   import {
     columnFilterLabel,
     filterSearch,
     FILTER_URL_MS,
     isFilterActive,
     matchesTags,
     NO_FILTER,
     parseFilterParams,
     tagChoice,
     type ViewFilter,
     withBoardHidden,
     withColumnHidden,
     withTag,
   } from "./viewFilter.ts";
   ```
3. Insert after `  const keptHash = () => (wsMode ? location.hash : "");` (≈ line 121):
   ```ts
     // The view filter (`viewFilter.ts`): the search text, wanted and excluded tags, hidden columns and (All view)
     // hidden boards. It lives in the URL next to `b` and `card` (q, tag, notag, hide, hideboard), so a bookmark or
     // a link opens the same view. A change rewrites the current history entry; typing in the search box waits
     // for a pause first.
     const [viewFilter, setViewFilter] = createSignal<ViewFilter>(parseFilterParams(location.search));
     let filterUrlTimer: ReturnType<typeof setTimeout> | undefined;
     /** Write the filter into the URL now, rewriting the current history entry. */
     const writeFilterUrl = () => {
       clearTimeout(filterUrlTimer);
       filterUrlTimer = undefined;
       const search = filterSearch(location.search, viewFilter());
       if (search !== location.search) history.replaceState(null, "", location.pathname + search + keptHash());
     };
     /** A write still waiting for a pause in typing lands now, before a new history entry copies the URL. */
     const flushFilterUrl = () => {
       if (filterUrlTimer !== undefined) writeFilterUrl();
     };
     /** Show filter `next` and put it in the URL; `typing` (the search box) waits FILTER_URL_MS for a pause. */
     const updateFilter = (next: ViewFilter, typing = false) => {
       setViewFilter(next);
       clearTimeout(filterUrlTimer);
       filterUrlTimer = undefined;
       if (typing) filterUrlTimer = setTimeout(writeFilterUrl, FILTER_URL_MS);
       else writeFilterUrl();
     };
     /** Show the filter the URL holds (startup, Back/Forward, a switch); a write still waiting is dropped. */
     const filterFromUrl = () => {
       clearTimeout(filterUrlTimer);
       filterUrlTimer = undefined;
       setViewFilter(parseFilterParams(location.search));
     };
     /** The board search's text (`matchesBoardSearch`). */
     const boardQuery = () => viewFilter().query;
   ```
4. In `showCard`, make `flushFilterUrl();` the first statement of the body (before `pendingCard = null;`).
5. In `showArchive`, directly after `if (open === archiveOpen()) return;` add `flushFilterUrl();`.
6. Delete these lines (≈ 342–347), keeping `let boardSearchInput: HTMLInputElement | undefined;`:
   ```ts
     // All view only: which boards' cards are hidden (checkbox filter).
     const [hiddenProjects, setHiddenProjects] = createSignal<string[]>([]);
     // The tag filter (both views): "" = any, "<tag>" = has it, "!<tag>" = doesn't.
     const [tagFilter, setTagFilter] = createSignal("");
     // The board search (both views, `boardSearch.ts`): "" = every card. `/` focuses its box, Esc clears it.
     const [boardQuery, setBoardQuery] = createSignal("");
   ```
   and put this comment line directly above `let boardSearchInput`:
   `  // The board search's box (both views; its text is the view filter's query). `/` focuses it, Esc clears it.`
7. In `navigate`, replace
   ```ts
       history.pushState(null, "", location.pathname + archiveSearch(cardSearch(viewSearch(location.search, next), null), false) + keptHash());
       setView(next);
   ```
   with
   ```ts
       flushFilterUrl();
       history.pushState(null, "", location.pathname + filterSearch(archiveSearch(cardSearch(viewSearch(location.search, next), null), false), NO_FILTER) + keptHash());
       filterFromUrl(); // another view starts unfiltered; Back brings this one's filter back
       setView(next);
   ```
8. In `switchBoard`, replace
   ```ts
       history.pushState(null, "", location.pathname + archiveSearch(cardSearch(viewSearch(location.search, next), null), false));
       setView(next);
   ```
   with
   ```ts
       flushFilterUrl();
       history.pushState(null, "", location.pathname + filterSearch(archiveSearch(cardSearch(viewSearch(location.search, next), null), false), NO_FILTER));
       filterFromUrl();
       setView(next);
   ```
9. In `createNewBoard`, replace
   ```ts
       history.replaceState(null, "", location.pathname + archiveSearch(cardSearch(viewSearch(location.search, next), null), false));
       setView(next);
   ```
   with
   ```ts
       history.replaceState(null, "", location.pathname + filterSearch(archiveSearch(cardSearch(viewSearch(location.search, next), null), false), NO_FILTER));
       filterFromUrl();
       setView(next);
   ```
10. Replace `  const onRoute = () => void inBoardOrder(applyRoute).catch(() => {});` with:
    ```ts
      const onRoute = () => {
        filterFromUrl(); // Back/Forward or a pasted link: the filter that entry's URL holds
        void inBoardOrder(applyRoute).catch(() => {});
      };
    ```
11. Replace the `cardsIn` function and the `shownCount` line after it (from `  const cardsIn = (col: string): ProjCard[] =>`
    through `  const shownCount = createMemo(…);`, keeping the `/** The cards the filters leave…` comment) with:
    ```ts
      const cardsIn = (col: string): ProjCard[] => {
        const f = viewFilter();
        return board.cards
          .filter((c) =>
            c.column === col && !(view().kind === "all" && f.hiddenBoards.includes(c.project)) &&
            matchesTags(c.tags, f) && matchesBoardSearch(c, f.query)
          )
          .sort((a, b) => a.position - b.position || a.project.localeCompare(b.project));
      };
      /** The columns the view filter leaves on the board, in board order. */
      const visibleColumns = createMemo(() => board.columns.filter((c) => !viewFilter().hiddenColumns.includes(c)));
      /** The cards the filters leave on the board, every shown column: what the board search's status counts. */
      const shownCount = createMemo(() => visibleColumns().reduce((n, col) => n + cardsIn(col).length, 0));
      /** Whether the view filter wants or excludes any tag. */
      const tagFiltered = () => viewFilter().tags.length > 0 || viewFilter().noTags.length > 0;
      /** The tags the Tag select offers: every tag on the shown cards that isn't in the filter yet. */
      const tagChoices = createMemo(() =>
        allTags(board.cards).filter((t) => !viewFilter().tags.includes(t) && !viewFilter().noTags.includes(t))
      );
      /** Its "Cards without" choices: `ungroomed` first and always (groomed only), then the rest. */
      const withoutChoices = createMemo(() =>
        [UNGROOMED, ...tagChoices().filter((t) => t !== UNGROOMED)]
          .filter((t) => !viewFilter().tags.includes(t) && !viewFilter().noTags.includes(t))
      );
    ```
12. In `runShortcut`:
    - replace `const col = readOnly() ? null : newCardColumn(board.columns);` with
      `const col = readOnly() ? null : newCardColumn(visibleColumns());`
    - replace `const to = neighbourColumn(board.colsOf[card.project] ?? board.columns, card.column, action === "move-left" ? -1 : 1);` with
      ```ts
            const cols = (board.colsOf[card.project] ?? board.columns).filter((c) => !viewFilter().hiddenColumns.includes(c));
            const to = neighbourColumn(cols, card.column, action === "move-left" ? -1 : 1);
      ```
13. In the All view's board checkboxes (`<label class="project-filter-item">`), replace the two attributes
    ```tsx
                      checked={!hiddenProjects().includes(pr.slug)}
                      onChange={(e) => setHiddenProjects(e.currentTarget.checked ? hiddenProjects().filter((s) => s !== pr.slug) : [...hiddenProjects(), pr.slug])}
    ```
    with
    ```tsx
                      checked={!viewFilter().hiddenBoards.includes(pr.slug)}
                      onChange={(e) => updateFilter(withBoardHidden(viewFilter(), pr.slug, !e.currentTarget.checked))}
    ```
14. Replace the whole filter bar block — from
    `      <Show when={boardSearchShown() || (liveBoard() !== null && (allTags(board.cards).length > 0 || tagFilter() !== ""))}>`
    through its closing `      </Show>` (the one right before `      <Show` / `        when={archiveShown()}`) — with:
    ```tsx
          <Show when={boardSearchShown() || (liveBoard() !== null && (allTags(board.cards).length > 0 || tagFiltered()))}>
            <div class="filter-bar">
              <Show when={boardSearchShown()}>
                <div class="board-search-box" role="search">
                  <input
                    ref={boardSearchInput}
                    class="board-search"
                    type="search"
                    placeholder="Search cards"
                    aria-label="Search cards by title, description or tag"
                    aria-keyshortcuts="/"
                    title="Search cards by title, description or tag (press / to focus, Esc to clear)"
                    value={boardQuery()}
                    onInput={(e) => updateFilter({ ...viewFilter(), query: e.currentTarget.value }, true)}
                    onKeyDown={(e) => {
                      if (e.key !== "Escape") return;
                      if (boardQuery() === "") return void e.currentTarget.blur();
                      e.preventDefault();
                      e.stopPropagation();
                      updateFilter({ ...viewFilter(), query: "" });
                    }}
                  />
                  <kbd class="board-search-key" aria-hidden="true">/</kbd>
                </div>
              </Show>
              <Show when={allTags(board.cards).length > 0 || tagFiltered()}>
                <label>Tag{" "}
                  <select
                    class="tag-filter"
                    aria-label="Add a tag filter"
                    value=""
                    onChange={(e) => {
                      const choice = tagChoice(e.currentTarget.value);
                      e.currentTarget.value = "";
                      if (choice !== null) updateFilter(withTag(viewFilter(), choice.tag, choice.mode));
                    }}
                  >
                    <option value="">add…</option>
                    <optgroup label="Cards with">
                      <For each={tagChoices()}>{(t) => <option value={t}>#{t}</option>}</For>
                    </optgroup>
                    <optgroup label="Cards without">
                      <For each={withoutChoices()}>
                        {(t) => <option value={`!${t}`}>{t === UNGROOMED ? `groomed only (no #${UNGROOMED})` : `not #${t}`}</option>}
                      </For>
                    </optgroup>
                  </select>
                </label>
                <For each={viewFilter().tags}>
                  {(t) => (
                    <button
                      type="button"
                      class="filter-chip"
                      data-filter={`tag:${t}`}
                      aria-label={`Drop the filter: with #${t}`}
                      title={`Showing cards with #${t}: click to drop this filter`}
                      onClick={() => updateFilter(withTag(viewFilter(), t, null))}
                    >
                      #{t} <span aria-hidden="true">×</span>
                    </button>
                  )}
                </For>
                <For each={viewFilter().noTags}>
                  {(t) => (
                    <button
                      type="button"
                      class="filter-chip without"
                      data-filter={`notag:${t}`}
                      aria-label={`Drop the filter: without #${t}`}
                      title={`Showing cards without #${t}: click to drop this filter`}
                      onClick={() => updateFilter(withTag(viewFilter(), t, null))}
                    >
                      not #{t} <span aria-hidden="true">×</span>
                    </button>
                  )}
                </For>
              </Show>
              <Show when={boardSearchShown() && board.columns.length > 0}>
                <details class="column-filter">
                  <summary>{columnFilterLabel(board.columns, viewFilter())}</summary>
                  <div class="column-filter-list">
                    <For each={board.columns}>
                      {(c) => (
                        <label class="column-filter-item">
                          <input
                            type="checkbox"
                            data-column={c}
                            checked={!viewFilter().hiddenColumns.includes(c)}
                            onChange={(e) => updateFilter(withColumnHidden(viewFilter(), c, !e.currentTarget.checked))}
                          />
                          {c}
                        </label>
                      )}
                    </For>
                  </div>
                </details>
              </Show>
              <span classList={{ "board-search-status": true, nomatch: shownCount() === 0 }} role="status">
                {boardSearchShown() ? boardFilterStatus(shownCount(), boardQuery(), viewFilter()) : ""}
              </span>
              <Show when={boardSearchShown() && shownCount() === 0 && boardQuery().trim() !== ""}>
                <button
                  type="button"
                  class="board-search-clear"
                  onClick={() => { updateFilter({ ...viewFilter(), query: "" }); boardSearchInput?.focus(); }}
                >
                  Clear search
                </button>
              </Show>
              <Show when={isFilterActive(viewFilter())}>
                <button type="button" class="clear-filters" onClick={() => updateFilter(NO_FILTER)}>
                  Clear filters
                </button>
              </Show>
            </div>
          </Show>
    ```
15. In the board, replace `        <For each={board.columns}>` (the one directly inside
    `<main classList={{ columns: true, "with-activity": showActivity() }}>`) with `        <For each={visibleColumns()}>`.
16. Search the file: `hiddenProjects`, `tagFilter`, `setTagFilter`, `setBoardQuery` and `matchesTagFilter` must no
    longer appear in `App.tsx`.

### styles.css

After the line `.board-search-clear:hover { border-color: var(--link); color: var(--link); }` add:
```css
/* The view filter (viewFilter.ts): a chip per wanted or excluded tag (a click drops it), the Columns checklist, Clear filters. */
.filter-chip { font: inherit; display: inline-flex; align-items: center; gap: 0.25rem; padding: 0.1rem 0.5rem; border: 1px solid var(--border-strong); border-radius: 10px; background: var(--card); color: var(--text); cursor: pointer; }
.filter-chip.without { border-style: dashed; }
.filter-chip:hover { border-color: var(--link); color: var(--link); }
.column-filter { position: relative; }
.column-filter > summary { cursor: pointer; color: var(--text); }
.column-filter-list { position: absolute; z-index: 20; top: calc(100% + 0.25rem); left: 0; display: flex; flex-direction: column; gap: 0.25rem; min-width: 10rem; padding: 0.5rem 0.75rem; background: var(--card); border: 1px solid var(--border-strong); border-radius: 6px; box-shadow: 0 4px 12px rgb(0 0 0 / 0.15); }
.column-filter-item { display: flex; align-items: center; gap: 0.4rem; color: var(--text); cursor: pointer; white-space: nowrap; }
.clear-filters { font: inherit; padding: 0.2rem 0.6rem; border: 1px solid var(--border-strong); border-radius: 6px; background: var(--card); color: var(--text); cursor: pointer; }
.clear-filters:hover { border-color: var(--link); color: var(--link); }
```

### e2e: the existing specs

1. `e2e/board-search.mjs`: replace the line `  await p.selectOption(".tag-filter", "");` (after the “login” with #bug check)
   with `  await p.locator('.filter-chip[data-filter="tag:bug"]').click();`. Nothing else changes.
2. `e2e/tags.mjs`: replace these five lines (≈ 84–88)
   ```js
     await p.selectOption(".tag-filter", "bug");
     if (JSON.stringify(await titles()) !== JSON.stringify(["tag me"])) fail(`#bug filter = ${JSON.stringify(await titles())}`);
     await p.selectOption(".tag-filter", "!ungroomed");
     { const ts = await titles(); if (!ts.includes("tag me") || ts.includes("agent card")) fail(`groomed-only filter = ${JSON.stringify(ts)}`); }
     await p.selectOption(".tag-filter", "");
   ```
   with
   ```js
     await p.selectOption(".tag-filter", "bug");
     if (JSON.stringify(await titles()) !== JSON.stringify(["tag me"])) fail(`#bug filter = ${JSON.stringify(await titles())}`);
     await p.locator('.filter-chip[data-filter="tag:bug"]').click();
     await p.selectOption(".tag-filter", "!ungroomed");
     { const ts = await titles(); if (!ts.includes("tag me") || ts.includes("agent card")) fail(`groomed-only filter = ${JSON.stringify(ts)}`); }
     await p.locator('.filter-chip[data-filter="notag:ungroomed"]').click();
   ```
   (the `cleared filter` line after it stays). The All-view `selectOption(".tag-filter", "bug")` further down stays.
3. `e2e/shot-board-search.mjs` (a screenshot script, not in the gate): replace `        await p.selectOption(".tag-filter", "");`
   with `        await p.locator(".filter-chip").first().click();`.
4. `e2e/multi-board.mjs`: directly after the line that unchecks Beta
   (`await p.locator(".project-filter-item", { hasText: "Beta" }).locator("input").uncheck();`) add
   ```js
     if (!new URL(p.url()).searchParams.getAll("hideboard").includes("beta")) fail(`hiding Beta should put hideboard=beta in the URL: ${p.url()}`);
   ```
   and directly after the line that checks it again (`… .locator("input").check();`) add
   ```js
     if (new URL(p.url()).searchParams.has("hideboard")) fail(`showing Beta again should drop hideboard from the URL: ${p.url()}`);
   ```

### e2e: the new spec

1. `projects/kanban/e2e/run-view-filters.sh`: copy `run-board-search.sh`. Change its comment line to
   `# View filters e2e: several tags, tag exclusion, hidden columns and the search, kept in the URL (view-filters.mjs)`,
   `PORT=8189`, and the spec line to `( cd projects/kanban/e2e && PORT=$PORT node view-filters.mjs ) || fail=1`.
   Run `chmod +x` on it.
2. `projects/kanban/e2e/view-filters.mjs`. Header comment:
   ```js
   // View filters e2e (viewFilter.ts): several tags at once and tag exclusion, hidden columns and the search
   // combine; they live in the URL (q, tag, notag, hide), so a reload, a link and Back keep the view; Clear filters.
   ```
   Then copy from `board-search.mjs`: the import line, `base`, `fail`, `launchBrowser`, the `try { … } finally { await browser.close(); }`
   frame, `p` (with `p.on("dialog", (d) => d.accept());`), `titles`, `shows` and `write`, with
   `const PORT = process.env.PORT || "8189";` and `const TIMEOUT = 20000;`. Add these helpers:
   ```js
   const params = (k) => new URL(p.url()).searchParams.getAll(k);
   const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
   const colNames = () => p.$$eval("main.columns .column-title", (els) => els.map((e) => e.textContent?.trim()));
   /** Wait until the board shows exactly the columns `want`, in order. */
   const waitColumns = async (want, what) => {
     const w = JSON.stringify(want);
     await p.waitForFunction((w) => JSON.stringify([...document.querySelectorAll("main.columns .column-title")].map((e) => e.textContent?.trim())) === w, w, { timeout: TIMEOUT })
       .catch(async () => fail(`${what}: columns ${JSON.stringify(await colNames())}, want ${w}`));
   };
   const search = p.locator(".board-search");
   const chip = (f) => p.locator(`.filter-chip[data-filter="${f}"]`);
   ```
   Then the steps, each ending with a `console.log("✓ …")`:
   1. `await p.goto(base, { waitUntil: "load" }); await openBoard(p);` then `const slug = new URL(p.url()).searchParams.get("b");`.
      Write `board.md` = `"# My Board\n\n- Todo\n- Doing\n- Review\n- Done\n"` with
      `p.evaluate((t) => window.riftpipe.writeFile("board.md", t), …)`, then `write([...])` these cards
      (`[id, title, column, tags, description]`):
      ```js
      ["tk_filter01", "Patch the auth bug", "Review", ["bug", "security"], ""],
      ["tk_filter02", "Rotate keys", "Todo", ["security"], ""],
      ["tk_filter03", "Fix layout", "Review", ["bug", "ui"], ""],
      ["tk_filter04", "Write docs", "Done", ["docs"], ""],
      ["tk_filter05", "Audit deps", "Doing", ["security", "ungroomed"], ""],
      ["tk_filter06", "Harden login", "Doing", ["security"], ""],
      ```
      `const ALL = ["Patch the auth bug", "Rotate keys", "Fix layout", "Write docs", "Audit deps", "Harden login"];`
      `await shows(ALL, "start"); await waitColumns(["Todo", "Doing", "Review", "Done"], "start");`
      No log line for this setup step.
   2. `await p.selectOption(".tag-filter", "security");` →
      `shows(["Patch the auth bug", "Rotate keys", "Audit deps", "Harden login"], "#security")`.
      `await p.selectOption(".tag-filter", "bug");` → `shows(["Patch the auth bug"], "#security and #bug")`.
      Fail unless `same(params("tag"), ["bug", "security"])`. Log `✓ several tags at once: a card needs every one`.
   3. `await chip("tag:bug").click();` → `shows(["Patch the auth bug", "Rotate keys", "Audit deps", "Harden login"], "#bug dropped")`.
      `await p.selectOption(".tag-filter", "!ungroomed");` →
      `shows(["Patch the auth bug", "Rotate keys", "Harden login"], "#security without #ungroomed")`.
      Fail unless `same(params("tag"), ["security"]) && same(params("notag"), ["ungroomed"])`.
      Log `✓ tag exclusion: without #ungroomed`.
   4. `await p.locator(".column-filter summary").click();`
      `await p.locator('.column-filter input[data-column="Todo"]').uncheck();` →
      `shows(["Patch the auth bug", "Harden login"], "Todo hidden")`, `waitColumns(["Doing", "Review", "Done"], "Todo hidden")`.
      Fail unless `(await p.locator(".column-filter summary").textContent())?.trim() === "Columns (1 hidden)"` and
      `same(params("hide"), ["Todo"])`. Then `await p.locator(".column-filter summary").click();` (closes it).
      Log `✓ a hidden column leaves the board`.
   5. `await search.fill("login");` → `shows(["Harden login"], "“login”")`. Then
      `await p.waitForFunction(() => new URLSearchParams(location.search).get("q") === "login", null, { timeout: TIMEOUT }).catch(() => fail(`the search should reach the URL: ${p.url()}`));`.
      Fail unless `(await p.locator(".board-search-status").textContent()) === "1 card matches “login” with #security without #ungroomed"`.
      Log `✓ the search combines with tags and hidden columns, and goes into the URL`.
   6. `await p.reload({ waitUntil: "load" }); await openBoard(p);` →
      `shows(["Harden login"], "after a reload")`, `waitColumns(["Doing", "Review", "Done"], "after a reload")`.
      Fail unless `(await search.inputValue()) === "login"`, `(await chip("tag:security").count()) === 1` and
      `(await chip("notag:ungroomed").count()) === 1`. Log `✓ a reload keeps the view`.
   7. `await p.goto(`${base}?b=${slug}&tag=docs`, { waitUntil: "load" }); await openBoard(p);` →
      `shows(["Write docs"], "a link with tag=docs")`, `waitColumns(["Todo", "Doing", "Review", "Done"], "a link with tag=docs")`.
      Fail unless `(await search.inputValue()) === ""`. Log `✓ a link opens the view it names`.
   8. `await p.locator(".card .title", { hasText: "Write docs" }).click(); await p.waitForSelector(".drawer", { timeout: TIMEOUT });`
      `await p.goBack({ waitUntil: "commit" }); await p.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });`
      → `shows(["Write docs"], "Back from the card")`; fail unless `same(params("tag"), ["docs"])`.
      `await p.goBack({ waitUntil: "commit" }); await openBoard(p);` → fail unless
     `params("q")[0] === "login" && same(params("tag"), ["security"]) && same(params("notag"), ["ungroomed"]) && same(params("hide"), ["Todo"])`;
      `shows(["Harden login"], "Back to the earlier view")`; fail unless `(await search.inputValue()) === "login"`.
      Log `✓ Back keeps each entry's filters`.
   9. `await p.locator(".clear-filters").click();` → `shows(ALL, "after Clear filters")`,
      `waitColumns(["Todo", "Doing", "Review", "Done"], "after Clear filters")`; fail if
      `["q", "tag", "notag", "hide"].some((k) => params(k).length > 0)`. Fail unless `(await p.locator(".clear-filters").count()) === 0`.
      Log `✓ Clear filters shows everything and empties the URL's filter`.
   10. End with `console.log("\nPASS — view filters work");`.
3. `projects/kanban/e2e/smoke.txt`: add the line `view-filters` after `shortcuts`.

### docs

In `projects/kanban/docs/planned.md`, directly after the **Keyboard shortcuts** bullet (it ends `  help says so.`) add:
```md
- **View filters in the URL:** the filter bar combines the search, several
  tags (a card needs every wanted tag and none of the excluded ones; the Tag
  select adds one, its chip drops it), hidden columns (the Columns
  checklist) and, in the All view, hidden boards. They live in the address
  bar next to `b` and `card` (`q`, `tag`, `notag`, `hide`, `hideboard`), so a
  bookmark or a link opens the same view, and reload and Back keep it. A
  filter change rewrites the current history entry; switching boards starts
  unfiltered; Clear filters drops them all (`src/viewFilter.ts`,
  `e2e/view-filters.mjs`).
```

**Check:** E2E `view-filters board-search tags multi-board`. Passing = exit 0 and `pass  view-filters <N>s`,
`pass  board-search <N>s`, `pass  tags <N>s`, `pass  multi-board <N>s`. The `deno check` and `deno test -q src/`
inside it must pass too (boardSearch.test.ts: 5 tests).

**Commit:** `kanban web: filters combine (several tags, tag exclusion, hidden columns, search) and live in the URL, so a view can be bookmarked (tk_1a29d711)`

Then tick tk_1a29d711 subtasks `Several tags at once, and tag exclusion`, `Show/hide columns`,
`Filters in the URL; reload and back keep them` and `Browser test`.

---

## Step 3 (`pi`): column edits in board.md, and the board operations (tk_d62aff84)

Files: new `projects/kanban/src/columnEdit.ts`, new `projects/kanban/src/columnEdit.test.ts`,
`projects/kanban/src/boardFormat.ts`, `projects/kanban/src/boardFormat.test.ts`, `projects/kanban/src/boardCore.ts`,
`projects/kanban/src/boardCore.test.ts`, `projects/kanban/src/history.ts`, `projects/kanban/src/history.test.ts`.
Not `board.ts` (step 4 exports the ops there).

1. Create `projects/kanban/src/columnEdit.ts` with exactly:

```ts
// Column edits (tk_d62aff84): add, rename, reorder and remove a board's columns. Pure (no I/O): boardCore.ts
// reads board.md, applies one of these to its columns and writes the text back with `replaceBoardColumns`,
// which rewrites only the `- ` lines and keeps every other line (the title, `repo:`) as it was, the way
// `retitleBoardMd` (the CLI's rename) keeps the columns.
import { doneColumn } from "./boardFormat.ts";

/** The longest column name the app writes. */
export const MAX_COLUMN_NAME = 40;

/** A column name as typed → the stored name: trimmed, inner whitespace runs (newlines too) collapsed to one
 *  space. Throws Error("a column needs a name") when empty, and
 *  Error(`a column name has at most ${MAX_COLUMN_NAME} characters`) when longer. */
export function cleanColumnName(raw: string): string {
  const name = raw.trim().replace(/\s+/g, " ");
  if (name === "") throw new Error("a column needs a name");
  if (name.length > MAX_COLUMN_NAME) throw new Error(`a column name has at most ${MAX_COLUMN_NAME} characters`);
  return name;
}

const sameName = (a: string, b: string): boolean => a.toLowerCase() === b.toLowerCase();

/** Throws Error(`there is already a column “<it>”`) when one of `columns` is `name` in any case. */
function checkFree(columns: readonly string[], name: string): void {
  const taken = columns.find((c) => sameName(c, name));
  if (taken !== undefined) throw new Error(`there is already a column “${taken}”`);
}

/** Throws Error(`no column “<column>”`) unless `column` is one of `columns`; else its index. */
function indexOf(columns: readonly string[], column: string): number {
  const i = columns.indexOf(column);
  if (i < 0) throw new Error(`no column “${column}”`);
  return i;
}

/** `columns` with `name` (clean) added just before the Done column (`doneColumn`: the one named Done, else
 *  the last), so the Done column stays the Done column; the only column on a board with none. Throws when a
 *  column has that name in any case. A new array. */
export function addColumnTo(columns: readonly string[], name: string): string[] {
  checkFree(columns, name);
  const done = doneColumn([...columns]);
  const at = done === undefined ? columns.length : columns.indexOf(done);
  return [...columns.slice(0, at), name, ...columns.slice(at)];
}

/** `columns` with `from` renamed to `name` (clean), in place. Throws when `from` isn't a column, or when
 *  another column has `name` in any case (changing the case of `from` itself is fine). A new array. */
export function renameColumnIn(columns: readonly string[], from: string, name: string): string[] {
  const i = indexOf(columns, from);
  checkFree(columns.filter((_, j) => j !== i), name);
  return columns.map((c, j) => (j === i ? name : c));
}

/** `columns` with `column` moved to index `to` of the result, clamped to the ends. Throws when `column`
 *  isn't a column. A new array. */
export function moveColumnIn(columns: readonly string[], column: string, to: number): string[] {
  const i = indexOf(columns, column);
  const rest = columns.filter((_, j) => j !== i);
  const at = Math.max(0, Math.min(rest.length, to));
  return [...rest.slice(0, at), column, ...rest.slice(at)];
}

/** `columns` without `column`. Throws when it isn't a column, and Error("a board needs at least one column")
 *  for the last one. A new array. (Whether it is empty is the caller's check: it needs the cards.) */
export function removeColumnFrom(columns: readonly string[], column: string): string[] {
  const i = indexOf(columns, column);
  if (columns.length === 1) throw new Error("a board needs at least one column");
  return columns.filter((_, j) => j !== i);
}

/** `board.md` text with its column lines (`- <name>`, as `parseBoardMd` reads them) replaced by `columns`, one
 *  `- <name>` line each, where the first column line was; every other line is kept byte-for-byte. With no
 *  column lines, they are appended after a blank line. */
export function replaceBoardColumns(text: string, columns: readonly string[]): string {
  const isColumn = (line: string): boolean => {
    const t = line.replace(/\s+$/, "");
    return t.startsWith("- ") && t.slice(2).trim() !== "";
  };
  const block = columns.map((c) => `- ${c}`);
  const lines = text.split("\n");
  const first = lines.findIndex(isColumn);
  if (first < 0) {
    const base = text.replace(/\s+$/, "");
    return (base === "" ? "" : `${base}\n\n`) + block.map((l) => `${l}\n`).join("");
  }
  const out: string[] = [];
  lines.forEach((line, i) => {
    if (i === first) out.push(...block);
    if (!isColumn(line)) out.push(line);
  });
  return out.join("\n");
}
```

2. Create `projects/kanban/src/columnEdit.test.ts` with exactly:

```ts
import assert from "node:assert/strict";
import { parseBoardMd } from "./boardFormat.ts";
import {
  addColumnTo,
  cleanColumnName,
  MAX_COLUMN_NAME,
  moveColumnIn,
  removeColumnFrom,
  renameColumnIn,
  replaceBoardColumns,
} from "./columnEdit.ts";

Deno.test("cleanColumnName — trimmed, inner whitespace collapsed; empty or too long throws", () => {
  assert.equal(cleanColumnName("  In \n progress "), "In progress");
  assert.throws(() => cleanColumnName("   "), /a column needs a name/);
  assert.equal(cleanColumnName("x".repeat(MAX_COLUMN_NAME)).length, MAX_COLUMN_NAME);
  assert.throws(() => cleanColumnName("x".repeat(MAX_COLUMN_NAME + 1)), /at most 40 characters/);
});

Deno.test("addColumnTo — before the Done column, so it stays Done; a name taken in any case throws", () => {
  assert.deepEqual(addColumnTo(["Todo", "Doing", "Done"], "Review"), ["Todo", "Doing", "Review", "Done"]);
  // No column named Done: the last one is the Done column, and the new one goes before it.
  assert.deepEqual(addColumnTo(["Backlog", "Shipped"], "Now"), ["Backlog", "Now", "Shipped"]);
  assert.deepEqual(addColumnTo(["Todo", "Done", "Later"], "Doing"), ["Todo", "Doing", "Done", "Later"]);
  assert.deepEqual(addColumnTo([], "Todo"), ["Todo"]);
  assert.throws(() => addColumnTo(["Todo", "Done"], "todo"), /there is already a column “Todo”/);
});

Deno.test("renameColumnIn — in place; a case change is fine; an unknown column or a taken name throws", () => {
  assert.deepEqual(renameColumnIn(["Todo", "Doing", "Done"], "Doing", "In progress"), ["Todo", "In progress", "Done"]);
  assert.deepEqual(renameColumnIn(["todo", "Done"], "todo", "Todo"), ["Todo", "Done"]);
  assert.throws(() => renameColumnIn(["Todo", "Done"], "Nope", "X"), /no column “Nope”/);
  assert.throws(() => renameColumnIn(["Todo", "Doing", "Done"], "Doing", "DONE"), /there is already a column “Done”/);
});

Deno.test("moveColumnIn — to an index of the result, clamped; an unknown column throws", () => {
  const cols = ["A", "B", "C", "D"];
  assert.deepEqual(moveColumnIn(cols, "A", 2), ["B", "C", "A", "D"]);
  assert.deepEqual(moveColumnIn(cols, "D", 1), ["A", "D", "B", "C"]);
  assert.deepEqual(moveColumnIn(cols, "B", -5), ["B", "A", "C", "D"]);
  assert.deepEqual(moveColumnIn(cols, "B", 99), ["A", "C", "D", "B"]);
  assert.deepEqual(cols, ["A", "B", "C", "D"]);
  assert.throws(() => moveColumnIn(cols, "E", 0), /no column “E”/);
});

Deno.test("removeColumnFrom — drops it; an unknown column or the last one throws", () => {
  assert.deepEqual(removeColumnFrom(["Todo", "Review", "Done"], "Review"), ["Todo", "Done"]);
  assert.throws(() => removeColumnFrom(["Todo", "Done"], "Nope"), /no column “Nope”/);
  assert.throws(() => removeColumnFrom(["Todo"], "Todo"), /a board needs at least one column/);
});

Deno.test("replaceBoardColumns — the column lines replaced where they were; every other line kept", () => {
  const md = "# riftpipe\n\nrepo: earv1/riftpipe\n\n- Todo\n- Doing\n- Done\n\nnotes stay\n";
  assert.equal(
    replaceBoardColumns(md, ["Todo", "Review", "Done"]),
    "# riftpipe\n\nrepo: earv1/riftpipe\n\n- Todo\n- Review\n- Done\n\nnotes stay\n",
  );
  // Column lines split by other lines come together where the first one was.
  assert.equal(replaceBoardColumns("# B\n- A\nrepo: o/r\n- C\n", ["C", "A"]), "# B\n- C\n- A\nrepo: o/r\n");
  // No column lines: appended after a blank line.
  assert.equal(replaceBoardColumns("# B\n", ["Todo"]), "# B\n\n- Todo\n");
  assert.equal(replaceBoardColumns("", ["Todo"]), "- Todo\n");
  // What it writes reads back as those columns.
  assert.deepEqual(parseBoardMd(replaceBoardColumns(md, ["X", "Y"])).columns, ["X", "Y"]);
});
```

3. `boardFormat.ts`, in `parseBoardMd`: replace `      if (c) columns.push(c);` with
   `      if (c && !columns.includes(c)) columns.push(c);`, and add this sentence at the end of the function's doc
   comment (before `*/`): `A column listed twice (two devices moved it at once) counts once, where it first appears.`
4. `boardFormat.test.ts`: append
   ```ts

   Deno.test("parseBoardMd — a column listed twice counts once, where it first appears", () => {
     assert.deepEqual(parseBoardMd("# B\n- Todo\n- Review\n- Done\n- Review\n").columns, ["Todo", "Review", "Done"]);
   });
   ```
5. `boardCore.ts`:
   - After the line `import { commentFiles, isDoingColumn, isStartedComment, workerFrom } from "./worker.ts";` add
     `import { addColumnTo, cleanColumnName, moveColumnIn, removeColumnFrom, renameColumnIn, replaceBoardColumns } from "./columnEdit.ts";`
   - In `createBoard`, directly after the `initBoard` function (it ends `    return name;` / `  };`) and before
     `  return {`, insert:
     ```ts

       // ── Columns (`columnEdit.ts`): only board.md's `- ` lines change; the title, `repo:` and the rest stay ──

       /** `project`'s board.md text (or the default board's) and its columns. */
       const columnsOf = async (project: string): Promise<{ text: string; columns: string[] }> => {
         const text = await boardText(project);
         return { text, columns: parseBoardMd(text).columns };
       };
       /** Write `project`'s board.md: `text` with its columns set to `columns`. */
       const writeColumns = async (project: string, text: string, columns: string[]): Promise<void> => {
         await deps.fsOf(project).write("board.md", replaceBoardColumns(text, columns));
       };

       /** Add column `raw` (`cleanColumnName`) to `project`, before its Done column; logs column.add. Returns the
        *  new columns. Throws, writing nothing, on a bad or taken name. */
       const addColumn = async (project: string, raw: string): Promise<string[]> => {
         const name = cleanColumnName(raw);
         const { text, columns } = await columnsOf(project);
         const next = addColumnTo(columns, name);
         await writeColumns(project, text, next);
         await deps.logEvent("column.add", { column: name }, project);
         return next;
       };

       /** Rename `project`'s column `from` to `raw` (cleaned): board.md, then each live card in it (its row's
        *  `column`, and `done` as the new columns read it; no card.move each). Logs column.rename with how many
        *  cards moved. Returns the new columns; the same name writes nothing. */
       const renameColumn = async (project: string, from: string, raw: string): Promise<string[]> => {
         const name = cleanColumnName(raw);
         const { text, columns } = await columnsOf(project);
         const next = renameColumnIn(columns, from, name);
         if (name === from) return next;
         const moving = (await allCards(project, columns)).cards.filter((c) => c.column === from);
         await writeColumns(project, text, next);
         const done = isDoneColumn(next, name);
         for (const c of moving) {
           await migrateLegacyMeta(project, c.id);
           await ticketsOf(project).patch(c.id, structuralChanges({ column: name, done }));
         }
         await deps.logEvent("column.rename", { from, to: name, cards: moving.length }, project);
         return next;
       };

       /** Move `project`'s column `column` to index `to` (`moveColumnIn`: clamped); logs column.move with the
        *  index it landed at. Returns the new columns; the same order writes nothing. */
       const moveColumn = async (project: string, column: string, to: number): Promise<string[]> => {
         const { text, columns } = await columnsOf(project);
         const next = moveColumnIn(columns, column, to);
         if (next.every((c, i) => c === columns[i])) return next;
         await writeColumns(project, text, next);
         await deps.logEvent("column.move", { column, to: next.indexOf(column) }, project);
         return next;
       };

       /** Remove `project`'s column `column`: only an empty one (no live card in it; archived cards don't count)
        *  and never the last. Logs column.remove. Returns the new columns. */
       const removeColumn = async (project: string, column: string): Promise<string[]> => {
         const { text, columns } = await columnsOf(project);
         const next = removeColumnFrom(columns, column);
         const n = (await allCards(project, columns)).cards.filter((c) => c.column === column).length;
         if (n > 0) {
           throw new Error(`“${column}” still holds ${n === 1 ? "a card: move or archive it first" : `${n} cards: move or archive them first`}`);
         }
         await writeColumns(project, text, next);
         await deps.logEvent("column.remove", { column }, project);
         return next;
       };
     ```
   - In the returned object, after `    initBoard,` add four lines: `    addColumn,`, `    renameColumn,`, `    moveColumn,`,
     `    removeColumn,`.
6. `boardCore.test.ts`: append
   ```ts

   Deno.test("addColumn — before Done in board.md, other lines kept; logs column.add; a taken name writes nothing", async () => {
     const md = "# Alpha\n\nrepo: earv1/riftpipe\n\n- Todo\n- Doing\n- Done\n";
     const { fs, events, b } = mk({ "alpha/board.md": md });
     assert.deepEqual(await b.addColumn("alpha", "  Review "), ["Todo", "Doing", "Review", "Done"]);
     const after = "# Alpha\n\nrepo: earv1/riftpipe\n\n- Todo\n- Doing\n- Review\n- Done\n";
     assert.equal(fs.files.get("alpha/board.md"), after);
     assert.deepEqual(events, [{ kind: "column.add", data: { column: "Review" }, project: "alpha" }]);
     events.length = 0;
     await assert.rejects(() => b.addColumn("alpha", "review"), /there is already a column “Review”/);
     assert.equal(fs.files.get("alpha/board.md"), after);
     assert.deepEqual(events, []);
   });

   Deno.test("renameColumn — board.md and every card in it, no card.move; logs column.rename", async () => {
     const { fs, events, b } = mk();
     await b.initBoard("alpha", "Alpha");
     const one = await b.addCard("alpha", "Doing", "one");
     const two = await b.addCard("alpha", "Doing", "two");
     const other = await b.addCard("alpha", "Todo", "other");
     events.length = 0;
     assert.deepEqual(await b.renameColumn("alpha", "Doing", "In progress"), ["Todo", "In progress", "Done"]);
     assert.equal(fs.files.get("alpha/board.md"), "# Alpha\n\n- Todo\n- In progress\n- Done\n");
     const board = await b.getBoard("alpha");
     assert.deepEqual(board.cards.filter((c) => c.column === "In progress").map((c) => c.id).sort(), [one.id, two.id].sort());
     assert.equal(board.cards.find((c) => c.id === other.id)?.column, "Todo");
     assert.ok((fs.files.get(`alpha/tickets/${one.id}/row.toml`) as string).includes('column = "In progress"'));
     assert.deepEqual(events, [{ kind: "column.rename", data: { from: "Doing", to: "In progress", cards: 2 }, project: "alpha" }]);
     await assert.rejects(() => b.renameColumn("alpha", "Nope", "X"), /no column “Nope”/);
   });

   Deno.test("moveColumn — reorders board.md, logs column.move; removeColumn — only an empty column", async () => {
     const { fs, events, b } = mk();
     await b.initBoard("alpha", "Alpha");
     await b.addCard("alpha", "Doing", "busy");
     events.length = 0;
     assert.deepEqual(await b.moveColumn("alpha", "Done", 0), ["Done", "Todo", "Doing"]);
     assert.equal(fs.files.get("alpha/board.md"), "# Alpha\n\n- Done\n- Todo\n- Doing\n");
     assert.deepEqual(events, [{ kind: "column.move", data: { column: "Done", to: 0 }, project: "alpha" }]);
     events.length = 0;
     await assert.rejects(() => b.removeColumn("alpha", "Doing"), /“Doing” still holds a card: move or archive it first/);
     assert.deepEqual(await b.removeColumn("alpha", "Todo"), ["Done", "Doing"]);
     assert.equal(fs.files.get("alpha/board.md"), "# Alpha\n\n- Done\n- Doing\n");
     assert.deepEqual(events, [{ kind: "column.remove", data: { column: "Todo" }, project: "alpha" }]);
   });
   ```
7. `history.ts`, in `describe`, directly before `    case "project.create":` insert:
   ```ts
       case "column.add":
         return `added the column ${q(str(e.column))}`;
       case "column.rename":
         return `renamed the column ${q(str(e.from))} to ${q(str(e.to))}`;
       case "column.move":
         return `moved the column ${q(str(e.column))}`;
       case "column.remove":
         return `removed the column ${q(str(e.column))}`;
   ```
8. `history.test.ts`: directly after the assert whose expected text is `"moved the old single board “My Board” here",`
   (its closing `);`), in the same test, add:
   ```ts
     assert.equal(describeEvent(e("column.add", { column: "Review" }), titleOf, v, false), "added the column “Review”");
     assert.equal(
       describeEvent(e("column.rename", { from: "Doing", to: "In progress", cards: 2 }), titleOf, v, false),
       "renamed the column “Doing” to “In progress”",
     );
     assert.equal(describeEvent(e("column.move", { column: "Review", to: 1 }), titleOf, v, false), "moved the column “Review”");
     assert.equal(describeEvent(e("column.remove", { column: "Review" }), titleOf, v, false), "removed the column “Review”");
   ```

**Check:** UNIT-ALL (src/ and cli/: `boardFormat.ts` and `boardCore.ts` are shared with the CLI). Passing = both
`ok | N passed | 0 failed`.

**Commit:** `kanban: column edits (add before Done, rename with its cards, move, remove when empty) as board.md's - lines, in boardCore (tk_d62aff84)`

Comment on tk_d62aff84 (no subtask yet).

---

## Step 4 (`pi`): edit columns in the browser (tk_d62aff84)

Needs steps 2 and 3. Files: `projects/kanban/src/board.ts`, `projects/kanban/src/App.tsx`,
`projects/kanban/src/styles.css`, new `projects/kanban/e2e/column-edit.mjs`, new `projects/kanban/e2e/run-column-edit.sh`,
`projects/kanban/e2e/smoke.txt`, `projects/kanban/docs/planned.md`, `projects/kanban/docs/data-model.md`.

### board.ts

In the `export const { … } = api;` list, change the last line `  getAllBoards, boardName, backfillBoardName, renameBoard, initBoard,`
to `  getAllBoards, boardName, backfillBoardName, renameBoard, initBoard, addColumn, renameColumn, moveColumn, removeColumn,`.
(`api.ts` re-exports `board.ts`, so App.tsx gets them from `./api.ts`.)

### App.tsx

1. In the `from "./api.ts"` import, after `  initBoard,` add the lines `  addColumn,`, `  renameColumn,`, `  moveColumn,`,
   `  removeColumn,`.
2. After the line `type AddBoardRequest = { link: string; slug: string; resolve?: (slug: string | null) => void };`
   (before `export function App() {`) add:
   ```ts

   /** The drag data type of a column's title (column reorder), apart from a card's `text/plain` key. */
   const COLUMN_DRAG_TYPE = "application/x-riftboard-column";

   /** Close the `<details>` menu the clicked element sits in. */
   function closeDetails(e: Event): void {
     (e.currentTarget as HTMLElement | null)?.closest("details")?.removeAttribute("open");
   }
   ```
3. After the line `  const [dragOverCol, setDragOverCol] = createSignal<string | null>(null);` add:
   ```ts
     // Column reorder: which column's title is being dragged (board view, `columnEdit.ts`).
     const [draggedCol, setDraggedCol] = createSignal<string | null>(null);
   ```
4. Directly after the `archiveDoneCards` function (it ends `    void refresh();` / `  };`, before
   `  /** Another board's card (All view): open that board, then the card. */`) insert:
   ```ts

     // ── Column edits (`columnEdit.ts`, written to board.md like the CLI writes it) ──
     /** Columns can be edited: the board view of a live board this device may write, not the archive page. */
     const canEditColumns = () => view().kind === "board" && liveBoard() !== null && !readOnly() && !noAccess() && !archiveShown();
     /** Run column edit `op` on the live board; its error (a taken name, a column that still holds cards) is shown. */
     const editColumns = async (op: (slug: string) => Promise<unknown>) => {
       const lv = liveBoard();
       if (lv === null || !canEditColumns()) return;
       try {
         await op(lv.slug);
       } catch (e) {
         alert(e instanceof Error ? e.message : String(e));
       }
       void refresh();
     };
     /** "+ Add column": ask for a name; the column goes before Done. */
     const addColumnPrompt = () => {
       const name = prompt("New column name:");
       if (name === null || !name.trim()) return;
       void editColumns((slug) => addColumn(slug, name));
     };
     /** The column menu's "Rename…": ask for the new name; the column's cards follow. */
     const renameColumnPrompt = (col: string) => {
       const name = prompt(`Rename the column “${col}”:`, col);
       if (name === null || !name.trim() || name.trim() === col) return;
       void editColumns((slug) => renameColumn(slug, col, name));
     };
     /** Move column `col` to index `to` of the live board's columns. */
     const moveColumnTo = (col: string, to: number) => void editColumns((slug) => moveColumn(slug, col, to));
     /** Whether live-board column `col` holds no card (then its Remove is offered). */
     const columnEmpty = (col: string) => {
       const lv = liveBoard();
       return lv !== null && !board.cards.some((c) => c.project === lv.slug && c.column === col);
     };
   ```
5. In the column `<section … data-column={col} …>`, replace the start of its `onDrop` handler
   ```tsx
                 onDrop={(e) => {
                   e.preventDefault();
                   if (readOnly()) return;
   ```
   with
   ```tsx
                 onDrop={(e) => {
                   e.preventDefault();
                   const movedCol = draggedCol();
                   if (movedCol !== null) {
                     // A column's title dropped here: it takes this column's place.
                     setDraggedCol(null);
                     setDragOverCol(null);
                     if (movedCol !== col) moveColumnTo(movedCol, board.columns.indexOf(col));
                     return;
                   }
                   if (readOnly()) return;
   ```
   (the rest of the handler stays).
6. Replace `              <h2 class="column-title">{col}</h2>` with:
   ```tsx
                 <div class="column-head">
                   <h2
                     class="column-title"
                     draggable={canEditColumns()}
                     title={canEditColumns() ? "Drag onto another column to move this one there" : undefined}
                     onDragStart={(e) => {
                       if (!canEditColumns()) return;
                       e.stopPropagation();
                       setDraggedCol(col);
                       e.dataTransfer?.setData(COLUMN_DRAG_TYPE, col);
                       if (e.dataTransfer) e.dataTransfer.effectAllowed = "move";
                     }}
                     onDragEnd={() => {
                       setDraggedCol(null);
                       setDragOverCol(null);
                     }}
                   >
                     {col}
                   </h2>
                   <Show when={canEditColumns()}>
                     <details class="column-menu">
                       <summary class="column-menu-btn" aria-label={`Column “${col}”: rename, move or remove`} title="Column actions">⋯</summary>
                       <div class="column-menu-list">
                         <button type="button" class="column-rename" onClick={(e) => { closeDetails(e); renameColumnPrompt(col); }}>
                           Rename…
                         </button>
                         <button
                           type="button"
                           class="column-left"
                           disabled={board.columns.indexOf(col) <= 0}
                           onClick={(e) => { closeDetails(e); moveColumnTo(col, board.columns.indexOf(col) - 1); }}
                         >
                           Move left
                         </button>
                         <button
                           type="button"
                           class="column-right"
                           disabled={board.columns.indexOf(col) >= board.columns.length - 1}
                           onClick={(e) => { closeDetails(e); moveColumnTo(col, board.columns.indexOf(col) + 1); }}
                         >
                           Move right
                         </button>
                         <button
                           type="button"
                           class="column-remove"
                           disabled={!columnEmpty(col) || board.columns.length <= 1}
                           title={columnEmpty(col) ? undefined : "Only an empty column can be removed: move or archive its cards first"}
                           onClick={(e) => { closeDetails(e); void editColumns((slug) => removeColumn(slug, col)); }}
                         >
                           Remove
                         </button>
                       </div>
                     </details>
                   </Show>
                 </div>
   ```
7. After the columns' `        </For>` and before `      </main>` (the `For` over `visibleColumns()`), insert:
   ```tsx
           <Show when={canEditColumns()}>
             <div class="add-column">
               <button type="button" class="add-column-btn" onClick={() => addColumnPrompt()}>
                 + Add column
               </button>
             </div>
           </Show>
   ```

### styles.css

After the `.column.drag-over { … }` block (≈ lines 759–763) add:
```css
/* Column edits (columnEdit.ts): the header row with its ⋯ menu, a draggable title, + Add column after the last column. */
.column-head { display: flex; align-items: center; gap: 0.25rem; }
.column-head .column-title { flex: 1; min-width: 0; overflow-wrap: anywhere; }
.column-title[draggable="true"] { cursor: grab; }
.column-menu { position: relative; }
.column-menu-btn { list-style: none; cursor: pointer; padding: 0 0.4rem; border-radius: 4px; color: var(--muted); line-height: 1.4; }
.column-menu-btn::-webkit-details-marker { display: none; }
.column-menu-btn:hover, .column-menu[open] .column-menu-btn { background: var(--card); color: var(--text); }
.column-menu-list { position: absolute; z-index: 20; top: calc(100% + 0.25rem); right: 0; display: flex; flex-direction: column; gap: 0.1rem; min-width: 9rem; padding: 0.3rem; background: var(--card); border: 1px solid var(--border-strong); border-radius: 6px; box-shadow: 0 4px 12px rgb(0 0 0 / 0.15); }
.column-menu-list button { font: inherit; font-size: 0.8rem; text-align: left; padding: 0.3rem 0.5rem; border: none; border-radius: 4px; background: none; color: var(--text); cursor: pointer; }
.column-menu-list button:hover:not(:disabled) { background: var(--panel); }
.column-menu-list button:disabled { color: var(--muted); cursor: default; }
.add-column { flex: none; }
.add-column-btn { font: inherit; font-size: 0.8rem; padding: 0.6rem 1rem; border: 1px dashed var(--border-strong); border-radius: 8px; background: none; color: var(--muted); cursor: pointer; }
.add-column-btn:hover { border-color: var(--link); color: var(--link); }
```

### e2e

1. `projects/kanban/e2e/run-column-edit.sh`: copy `run-board-search.sh`. Change its comment line to
   `# Column edits e2e: add, rename, reorder (drag and menu) and remove an empty column, written to board.md (column-edit.mjs)`,
   `PORT=8190`, and the spec line to `( cd projects/kanban/e2e && PORT=$PORT node column-edit.mjs ) || fail=1`.
   Run `chmod +x` on it.
2. `projects/kanban/e2e/column-edit.mjs`. Header comment:
   ```js
   // Column edits e2e (columnEdit.ts): + Add column puts the new one before Done; a taken name is refused;
   // Rename moves the column's cards along; dragging a title and the menu's Move right reorder; Remove only
   // when empty. Each rewrites board.md's - lines and shows in Activity; the All view offers none of it.
   ```
   Copy the import line, `base`, `fail`, `launchBrowser` and the `try { … } finally { await browser.close(); }` frame from
   `board-search.mjs`, with `const PORT = process.env.PORT || "8190";` and `const TIMEOUT = 20000;`. Instead of
   `p.on("dialog", (d) => d.accept())`, use (prompt answers queued, alerts recorded):
   ```js
   const answers = [];
   const alerts = [];
   p.on("dialog", (d) => {
     if (d.type() === "prompt") return d.accept(answers.shift() ?? "");
     if (d.type() === "alert") alerts.push(d.message());
     return d.accept();
   });
   ```
   Helpers:
   ```js
   const column = (name) => p.locator(`section.column[data-column="${name}"]`);
   const colNames = () => p.$$eval("main.columns .column-title", (els) => els.map((e) => e.textContent?.trim()));
   const waitColumns = async (want, what) => {
     const w = JSON.stringify(want);
     await p.waitForFunction((w) => JSON.stringify([...document.querySelectorAll("main.columns .column-title")].map((e) => e.textContent?.trim())) === w, w, { timeout: TIMEOUT })
       .catch(async () => fail(`${what}: columns ${JSON.stringify(await colNames())}, want ${w}`));
   };
   const boardMd = () => p.evaluate(() => window.riftpipe.readFile("board.md"));
   const mdIs = async (want, what) => { const md = await boardMd(); if (md !== want) fail(`${what}: board.md = ${JSON.stringify(md)}, want ${JSON.stringify(want)}`); };
   const menu = async (col, action) => { await column(col).locator(".column-menu summary").click(); await column(col).locator(`.${action}`).click(); };
   const waitAlert = async (re, what) => {
     for (let i = 0; i < 80; i++) { if (alerts.some((m) => re.test(m))) return; await p.waitForTimeout(100); }
     fail(`${what}: no alert matching ${re}; alerts ${JSON.stringify(alerts)}`);
   };
   ```
   Then the steps, each ending with a `console.log("✓ …")`:
   1. `await p.goto(base, { waitUntil: "load" }); await openBoard(p); const slug = new URL(p.url()).searchParams.get("b");`
      `await waitColumns(["Todo", "Doing", "Done"], "a new board");` (no log line).
   2. `answers.push("Review"); await p.locator(".add-column-btn").click();` →
      `waitColumns(["Todo", "Doing", "Review", "Done"], "after + Add column")`,
      `mdIs("# My Board\n\n- Todo\n- Doing\n- Review\n- Done\n", "after + Add column")`.
      Log `✓ + Add column puts the new column before Done, in board.md`.
   3. `answers.push("review"); await p.locator(".add-column-btn").click(); await waitAlert(/there is already a column “Review”/, "a taken name");`
      then fail unless `JSON.stringify(await colNames()) === JSON.stringify(["Todo", "Doing", "Review", "Done"])`.
      Log `✓ a name already taken (any case) is refused`.
   4. Add a card: `const add = column("Doing").locator(".add-card input"); await add.fill("Busy card"); await add.press("Enter");`
      `await column("Doing").locator(".card", { hasText: "Busy card" }).waitFor({ timeout: TIMEOUT });`
      `const [id] = await p.evaluate(() => window.riftpipe.listDir("tickets"));`
      Rename: `answers.push("In progress"); await menu("Doing", "column-rename");` →
      `waitColumns(["Todo", "In progress", "Review", "Done"], "after Rename")`,
      `await column("In progress").locator(".card", { hasText: "Busy card" }).waitFor({ timeout: TIMEOUT });`
      fail unless `(await p.evaluate((id) => window.riftpipe.readFile(`tickets/${id}/row.toml`), id))?.includes('column = "In progress"')`,
      `mdIs("# My Board\n\n- Todo\n- In progress\n- Review\n- Done\n", "after Rename")`.
      Log `✓ Rename renames the column and moves its cards along`.
   5. `await column("Review").locator(".column-title").dragTo(column("Todo"));` →
      `waitColumns(["Review", "Todo", "In progress", "Done"], "after dragging Review onto Todo")`,
      `mdIs("# My Board\n\n- Review\n- Todo\n- In progress\n- Done\n", "after the drag")`.
      `await menu("Review", "column-right");` → `waitColumns(["Todo", "Review", "In progress", "Done"], "after Move right")`.
      Log `✓ dragging a column's title and Move right reorder the columns`.
   6. `await column("In progress").locator(".column-menu summary").click();` fail unless
      `await column("In progress").locator(".column-remove").isDisabled()` ("a column with a card can't be removed");
      `await column("In progress").locator(".column-menu summary").click();` (closes it).
      `await menu("Review", "column-remove");` → `waitColumns(["Todo", "In progress", "Done"], "after Remove")`,
      `mdIs("# My Board\n\n- Todo\n- In progress\n- Done\n", "after Remove")`.
      Log `✓ Remove only for an empty column`.
   7. `await p.locator(".activity-toggle").click(); await p.waitForSelector(".activity .event-what", { timeout: TIMEOUT });`
      For each of `"added the column “Review”"`, `"renamed the column “Doing” to “In progress”"`,
      `"removed the column “Review”"`: `await p.waitForFunction((t) => [...document.querySelectorAll(".activity .event-what")].some((e) => e.textContent?.includes(t)), t, { timeout: TIMEOUT }).catch(() => fail(`Activity misses “${t}”`));`.
      Then `await p.locator(".activity-toggle").click();`. Log `✓ the column edits show in Activity`.
   8. `await p.goto(base + "?view=all", { waitUntil: "load" });` then
      `await p.locator("main.columns .column-title", { hasText: "In progress" }).waitFor({ timeout: TIMEOUT });`
      fail if `(await p.locator(".add-column-btn, .column-menu").count()) > 0` ("the All view offers no column edits").
      `await p.goto(`${base}?b=${slug}`, { waitUntil: "load" }); await openBoard(p);` →
      `waitColumns(["Todo", "In progress", "Done"], "after a reload")`.
      Log `✓ none in the All view; the board keeps its columns`.
   9. End with `console.log("\nPASS — column edits work");`.
3. `projects/kanban/e2e/smoke.txt`: add the line `column-edit` after `view-filters`.

### docs

1. In `projects/kanban/docs/planned.md`, directly after the **View filters in the URL** bullet (step 2) add:
   ```md
   - **Columns in the browser:** in the board view a column's ⋯ menu renames
     it (its cards follow), moves it left or right, and removes it when no
     card is in it; dragging a column's title onto another column moves it
     there; + Add column adds one before the Done column. Each rewrites only
     `board.md`'s `- ` lines (the title, `repo:` and the rest are kept), so
     every device and the CLI read the change, and logs `column.add`,
     `column.rename`, `column.move` or `column.remove` (`src/columnEdit.ts`,
     `e2e/column-edit.mjs`).
   ```
2. In `projects/kanban/docs/data-model.md`, after the paragraph of **Card membership lives on the card, not the
   board** (it ends `small file and keeps `board.md` quiet (low-conflict).`) add a blank line and:
   ```md
   The web app edits columns by rewriting only the `- ` lines (`src/columnEdit.ts`): a new column goes
   before the Done column, a renamed column's cards get the new `column` in their `row.toml`, and only an
   empty column can be removed. Two devices editing columns at once merge as text; a column listed twice
   counts once.
   ```

**Check:** E2E `column-edit multi-board crud-smoke shortcuts view-filters`. Passing = exit 0 and
`pass  column-edit <N>s`, `pass  multi-board <N>s`, `pass  crud-smoke <N>s`, `pass  shortcuts <N>s`,
`pass  view-filters <N>s`.

**Commit:** `kanban web: add, rename, reorder (drag or menu) and remove empty columns in the browser, written to board.md (tk_d62aff84)`

Then tick tk_d62aff84 subtasks `Add and rename a column`, `Reorder columns by drag`, `Remove only when empty` and
`Browser test`.

---

## Step 5 (supervisor only): full gate, deploy, live check

Not for plan-workers.

1. Review the four commits (diffs plus the e2e logs the workers reported). Merge `pi/qol-ui2` through a PR.
2. `deploy/ci/periodic-status.sh` (agent.md: before any release). File cards for any new failure.
3. From a clean checkout of the merged trunk (detached at `origin/HEAD`), run `deploy/fastloop.sh`. That covers the
   full gate (rust, web, release, all smoke specs including `view-filters` and `column-edit`), the image and the
   deploy, and it waits until `/version.txt` matches. Any spec that `passed only on retry` goes into
   `deploy/ci/quarantine.txt` with a `#flaky` card, per agent.md.
4. Live check on https://riftboard.rat-catfish.ts.net, desktop and phone widths. Save screenshots to
   `/tmp/qol-ui2/live/`:
   - `curl -s https://riftboard.rat-catfish.ts.net/version.txt` matches the deployed commit.
   - **Filters** (riftpipe board): Tag `#qol`, then `not #ungroomed`, hide Done, search `column`. The address bar
     holds `tag=qol&notag=ungroomed&hide=Done&q=column` (screenshot). Reload: same view. Paste the URL into a new
     tab: same view. Open a card, Back: the drawer closes, the filters stay. Clear filters (screenshot).
   - **Columns** (a scratch board, *not* riftpipe: New board `qol-ui2 check`, shared to a second browser profile via
     Share): + Add column `Review` (before Done), rename it, drag it, Move right, add a card to a column and see
     Remove disabled there, Remove an empty one. The second profile shows each change within seconds (screenshots
     of both). Activity lists the edits.
5. Attach the screenshots to each card (`riftboard attach riftpipe <id> <png>`). Tick each card's `Live on the board`
   subtask. Move both cards to Done with a closing comment naming the image tag and commit.

---

## Out of scope

- **CLI column commands** (`riftboard column add|rename|move|remove`). The boardCore ops make them a small
  follow-up; the CLI keeps reading whatever board.md holds.
- Column edits in the All view (its columns are a union of boards), WIP limits, column colours, per-column Done
  flags, or choosing which column is Done (it stays: named Done, else the last).
- Fixing two devices renaming the same column at the same moment (cards could end up split between the two names;
  the second rename's cards are moved only by the device that saw them). The duplicate-line case is handled.
- Touch drag for columns (HTML5 drag doesn't fire on touch; the menu's Move left/right covers phones).
- Saved/named views, a per-device default filter, filters on the archive page (it has its own search), filtering
  by assignee or by done in the web app, and filters in the Share dialog's invite or a card's share link (those keep
  only `discovery`/`pkarr` and the card).
- Drag-to-reorder cards within a column (its own TODO in planned.md).
- Removing `matchesTagFilter` from `tags.ts` (unused by the app after step 2; its tests still cover it).

## Owner decisions (defaults taken; say if any should change)

1. **Filter changes rewrite the current history entry** (Back goes to the previous view or closes a card, not to
   the previous filter). Default: yes. The alternative is one history entry per filter change.
2. **Switching boards or views starts unfiltered** (Back brings the old view's filters back). Default: yes.
3. **Several wanted tags mean "has every one"** (like the CLI's repeated `--tag`), not "has any". Default: yes.
4. **URL param names** `q`, `tag`, `notag`, `hide`, `hideboard`. Default: yes.
5. **A new column goes just before Done**, not at the end. Default: yes (at the end it would become the Done
   column on boards whose Done column isn't named Done).
6. **Renaming a column moves its cards along** and logs one `column.rename`, not a `card.move` per card. Default: yes.
7. **Remove has no confirm** (only empty columns can go, nothing is lost). Default: yes.
8. **Add and rename use the browser's `prompt()`**, like board rename, not inline editing. Default: yes.
9. **Column names are unique in any case** (`todo` vs `Todo` refused), at most 40 characters. Default: yes.
