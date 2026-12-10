# plan-link-fingerprint.md: card links find the board by its fingerprint (tk_3d6aad83)

Board `riftpipe`, card `tk_3d6aad83` ("Card links find the board by its fingerprint, not its local name", #security #ui).
Branch `pi/link-fingerprint` in the worktree
`/Users/earv1/Documents/git/personal/riftpipe/riftpipe-pi-link-fingerprint`, from origin's trunk at aedc9ee. Every
path below is relative to that worktree root unless it says otherwise. Line numbers are hints (aedc9ee); the quoted
code is what counts.

| step | what | needs | card subtask it ticks |
| --- | --- | --- | --- |
| 1 | Pure helpers: the fingerprint, matching a link to a listed board, `fp=` in card links | none | (none) |
| 2 | CLI: `riftboard link` adds `fp=` | 1 | "Fingerprint in the web and CLI card links" (with 3) |
| 3 | Web app: Copy link adds `fp=`, opening a link matches by it, the "different board" message | 1 | "Opening a link matches by fingerprint, falling back to the name" (+ the first one, with 2) |
| 4 | e2e spec `link-fingerprint` (smoke) | 3 | "Tests: same name on two boards, different names on two devices" |
| 5 | Docs | none | (none) |
| 6 | Supervisor only: gate, deploy, live check | all | "Live on the board" |

## Notes: how things work today (facts from the code, aedc9ee)

- **A card link** is `cardShareLink(app, project, id)` (`projects/kanban/src/projects.ts` ~145):
  `<app>?b=<slug>&card=<id>`, keeping only `discovery`/`pkarr` from the app URL. The web app makes it for the card
  pop-up's Copy link (`src/App.tsx` ~1880, `shareLink={wsMode ? undefined : cardShareLink(location.href, c.project, c.id)}`);
  the CLI prints it in `riftboard link` (`cli/riftboard.ts` ~511). `<slug>` is the *sender's* local label.
- **Opening it**: `resolveStart()` in `src/App.tsx` (~708). With no link in the hash it does
  `bySlug(fresh, v.project)` on `?b=`. No entry → `setMissingBoard(v.project)` shows "You don't have board <slug>
  on this device. Ask its owner for an invite." and the last board opens without the URL's card. So a device that
  saved the board under another slug says it doesn't have it, and a device with a *different* board under that slug
  (two boards both called "my-board") opens the wrong board without a word.
- **The browser's board list** (`src/boardList.ts`): each `BoardEntry` has `slug` (local label, unique on the
  list) and `topic` (64 lowercase hex, `H(secret)`, unique on the list, the same on every device that holds the
  board). `proposedSlug` already uses `topic.slice(0, 8)` for `board-<…>`.
- **The project already has a "board fingerprint"**: `SECURITY.md` ("Logs never carry it") and
  `src/sync/mesh.rs` `board_fingerprint` = the first 8 hex of the topic. riftpipe's logs name boards by it
  (`[mesh] joined board e7c05b0d …`). It is treated as non-secret.
- **The CLI never sees the link** (boards.toml holds it sealed, `rpsealed1:…`). But riftpipe's mesh session keeps
  its durable records under `<board dir>/.riftpipe-sync/<hex topic>/` (`src/sync/tree.rs` `records_dir`, the hex is
  the same `topic_from_secret` the browser's `linkTopic` returns). On the laptop each of `~/boards/{riftpipe,unseen,
  homeserver,agents}` has exactly one such dir; `~/boards/riftpipe/.riftpipe-sync/e7c05b0d7a90…` gives fingerprint
  `e7c05b0d`. A board that sits inside a tree synced as one (`riftpipe connect <link> ~/boards`) has its records in
  the tree's dir (the parent), under the tree's topic, which several boards share.
- **Parallel work:** worker-riftpipe is on `pi/card-links-7b` (card tk_1dbb35e6), editing
  `projects/kanban/e2e/card-links.mjs` step 14 (and possibly other steps that compare a host's live link: 1, 7, 7b).
  `gh pr list` shows no open PR yet. This plan touches card-links.mjs in two places only: the header comment line 4
  and one assertion in step 6 (Copy link). It adds its new e2e in a separate file. See "Merging".

## Design decisions (made here; workers don't revisit them)

1. **The fingerprint is the existing one: the first 8 hex chars of the board's topic** (`boardFingerprint(topic) =
   topic.slice(0, 8)`), the same string riftpipe's logs show. No new hash, no WebCrypto, synchronous. It's 32 of
   the topic's 256 bits, so it can't be used to find, join or read the board.
2. **URL param `fp`.** Card links become `<app>?b=<slug>&fp=<8 hex>&card=<id>` (in that order). `fp` is only added
   when known and well-formed (`/^[0-9a-f]{8}$/`); otherwise the link is the old `?b=&card=`.
3. **Matching** (`linkedBoard(list, slug, fp)` in `src/boardList.ts`):
   - `fp` absent: the entry whose slug is `slug` (legacy behaviour), else none.
   - `fp` present but empty, not exactly 8 lowercase hex characters, or repeated (even with equal values): invalid
     link, no slug fallback and no board or card opened.
   - `fp` given and exactly one entry has it: that entry, even without a slug the browser accepts (`MyBoard`, for
     example, is accepted by the CLI). Normalize the route to the matched local slug before opening the card.
   - `fp` given and several entries have it: **ambiguous**. Never pick an entry, even if its slug matches.
   - `fp` given and no entry has it: **none, even if an entry is named `slug`**: that entry is a different board.
     `clash: true` reports that case so the message can say so. A link with a fingerprint never falls back to the
     name. If the sender's slug is absent or invalid, an unmatched fingerprint shows a generic missing-board
     notice and doesn't open the last board. Invites in the hash use the invite path only when `fp` is absent.
4. **The address bar never keeps `fp`.** Once a link is resolved, the URL names the board by *this* device's slug
   (`?b=<local slug>&card=<id>`), as today. `viewSearch` always deletes `fp` (so it can't follow a board switch),
   and the missing-board branch drops it with the card. A reload or Back then resolves by slug, locally.
5. **Messages** (class `missing-board`):
   - several boards match the fingerprint: say the link is ambiguous, name the candidates using their local display
     names and slugs, and repeat those labels in the board list, so it distinguishes same-named candidates.
     Don't select a board or open the card.
   - invalid or duplicate `fp`: say the card link has an invalid board fingerprint and ask for a new card link.
   - no board with that fingerprint or name: unchanged, "You don't have board <b>slug</b> on this device. Ask its
     owner for an invite."
   - no board with that fingerprint, but one named `slug`: "You don't have this link's board on this device: your
     board <b>slug</b> is a different one. Ask its owner for an invite."
6. **The CLI gets the topic from the board dir's records dir**: `<board dir>/.riftpipe-sync/` must hold exactly one
   subdir whose name is 64 lowercase hex. None or several (the dir once held another board) → no `fp` (the link
   falls back to the slug). Only the board dir itself is looked at, never its parent (a tree's topic isn't the
   board's). No riftpipe (Rust) change; no network.
7. **`riftboard link --json` keeps its shape** `{board, id, url}`; the fingerprint is only inside `url`.
8. **A debug hook** `globalThis.riftpipe.boardFingerprint()` returns the live board's fingerprint (null in ws mode or
   before a board is live), next to the existing `boardLink()`. The e2e specs use it.
9. Board invites (`boardInviteLink`, `?b=<slug>#<link>`) don't get `fp`: the link in the hash already names the
   board exactly.

## Review amendments

The acceptance rules in Design decisions above supersede the original implementation recipes below where they differ.
In particular, the `linkedBoard` recipe and original collision assertions in step 1 are historical: the final result is
`matched`, `missing`, or `ambiguous`, and the tests require ambiguity even when one candidate has the sender's slug.
The smoke spec also seeds a collision in the local list and checks the candidate names and that nothing opens.
`linkFingerprint` now distinguishes absent, valid, and invalid values. The source tests and smoke spec reject
empty, malformed, and duplicate `fp` rather than relying on the old fallback in the recipes for steps 1, 3 and 4.
Startup no longer requires `parseView` to recognize the sender's board view before looking up a valid `fp` (step 3).
The smoke spec uses `MyBoard` and puts the same card ID on the last-opened board to exercise both outcomes.
Before opening A’s copied link, B switches back to its own `alpha` and shows `y1`: the test must not pass
by reopening `alpha-2` as the last board.
Both card-link smoke specs check the board secret, full topic and ticket independently in the clipboard, address
bar, app history writes, and browser console output (including startup). History capture survives navigations,
deliberate invite fixtures aren't counted as app writes, and a synthetic failure checks that clipboard and console
leaks yield redacted diagnostics rather than printing the captured value.
The redaction changes to `card-links.mjs` supersede the earlier edit restriction for that spec. The first two
review rounds ran UNIT-SRC, UNIT-CLI, and `link-fingerprint`, `card-links`, and `board-list` smoke on NAS.
The third round merges the default branch, adds `view-filters` smoke, and runs those checks with
`HAL_TARGET=auto` before pushing and opening the PR.

An invite route checks that it is still current after each asynchronous step, including returning from Add Board.
Back during that dialog, followed by Cancel, leaves the newer route in charge of validating and opening a card.
Fingerprint validation also happens before opening cards in native bridge (WebSocket) mode. Bridge rooms have
no board fingerprint, so those links must omit `fp`; fingerprint-free bridge links and the room hash are unchanged.
A filter-only URL rewrite does not change the route identity. The card-links smoke spec changes the search
while a fingerprint link is waiting for sync and checks that the drawer opens when the card arrives.

## Rules for every worker (read first)

- **Build and test on hal only, never on the laptop.** Every check runs in slot `link-fingerprint` at low priority:
  ```sh
  HAL_SLOT=link-fingerprint deploy/hal-check.sh -- 'nice -n 19 bash -c "<cmd>"'
  ```
  `<cmd>` runs at the repo root in the dev container. None of the commands below contains a `"` or a `'`. Runs on
  one slot wait for each other on a lock, so two workers in parallel just queue. Never run `deploy/fastloop.sh`,
  `deploy/ci/gate.sh`, an image build or a deploy (that's step 6, the supervisor's).
- The check commands (`<cmd>`):
  - **UNIT-SRC:** `(cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg) && cd projects/kanban && deno install -q && deno test -q src/ && deno check src/index.tsx cli/riftboard.ts`
    Passing = exit 0, one `ok | N passed | 0 failed` line, no type errors.
  - **UNIT-CLI:** `cd projects/kanban && deno install -q && deno test -q --allow-read --allow-write --allow-env cli/ && deno check cli/riftboard.ts`
    Passing = exit 0, `ok | N passed | 0 failed`, no type errors.
  - **E2E `<spec1> <spec2>`** (the specs through the smoke lane, as the gate runs them: docs/ci.md → Hermetic
    network). Build once, then one `SMOKE_ONLY=<spec>` run per spec, chained with `&&`, each into its own output dir.
    For specs `a` and `b`:
    ```
    CARGO_BUILD_JOBS=2 cargo build -q --bin riftpipe && (cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg) && deploy/ci/wasm-opt-cached.sh projects/kanban/wasm/pkg/kanban_wasm_bg.wasm && (cd projects/kanban && deno install -q && deno check src/index.tsx cli/riftboard.ts && deno test -q src/ && deno task build) && SMOKE_ONLY=a deploy/ci/hermetic-net.sh target/debug/riftpipe projects/kanban/e2e/run-suite.sh smoke /tmp/smoke-lf-a && SMOKE_ONLY=b deploy/ci/hermetic-net.sh target/debug/riftpipe projects/kanban/e2e/run-suite.sh smoke /tmp/smoke-lf-b
    ```
    Passing = exit 0 and one line `pass  <spec> <N>s` per spec. `FLAKY <spec>` counts as a failure: run that spec
    once more. If it is flaky again, stop and report it (both runs' output). The first run on the slot compiles from
    cold (several minutes).
- A hook blocks shell commands containing the word for the default branch (m-a-i-n). Don't type it in Bash; use
  `origin/HEAD` for git refs.
- Commit each step on `pi/link-fingerprint` with the message given. Never push. The supervisor merges.
- After a step's check passes and it is committed, tick the subtasks named for that step with
  `RIFTBOARD_AUTHOR=<your worker name> riftboard subtask riftpipe tk_3d6aad83 done "<subtask text>"` and comment
  `riftboard comment riftpipe tk_3d6aad83 "step N done: <commit sha>, <check> passed"` (steps without subtasks:
  just the comment).
- Copy names, strings and class names exactly. Tests and docs quote them.
- **Don't touch `projects/kanban/e2e/card-links.mjs` beyond what step 3 says** (another branch is editing it).
- If a check fails for a reason this plan didn't foresee, stop and report. Don't redesign.

## Order and parallelism

- Step **1** first.
- Steps **2** and **3** touch nothing in common (2: `cli/` only; 3: `src/App.tsx` and `e2e/card-links.mjs`). After
  step 1 they can go to two workers at once.
- Step **4** needs step 3.
- Step **5** (docs only) touches nothing the others touch and can run any time, in parallel with anything.
- Step **6** is the supervisor's, after everything is merged.

---

## Step 1: the fingerprint, matching, and `fp=` in card links (pure helpers + unit tests)

Files: `projects/kanban/src/boardList.ts`, `projects/kanban/src/boardList.test.ts`, `projects/kanban/src/projects.ts`,
`projects/kanban/src/projects.test.ts`, and this plan file (commit it with this step).

### 1a. `src/boardList.ts`

Insert after the `byTopic` function (ends ~line 119, `return l.boards.find((b) => b.topic === topic) ?? null;\n}`):

```ts
/** A board's fingerprint: the first 8 hex chars of its topic. The same string riftpipe's logs name
 *  a board by (`mesh::board_fingerprint`). Not secret: 32 of the topic's 256 bits. Card links carry
 *  it (`fp=`) so a device finds the board whatever slug it gave it. */
export function boardFingerprint(topic: string): string {
  return topic.slice(0, 8);
}

/** Whether `s` is a well-formed board fingerprint (8 lowercase hex). */
export function isBoardFingerprint(s: string): boolean {
  return /^[0-9a-f]{8}$/.test(s);
}

/** The listed board a card link names by `?b=<slug>` and maybe `fp=<fingerprint>`.
 *  - `fp` null: the entry named `slug`, or none.
 *  - `fp` given: among the entries with that fingerprint, the one named `slug`, else the first in list order.
 *    None has it → no entry, even when one is named `slug`: that's a different board (`clash` true). */
export function linkedBoard(l: BoardList, slug: string, fp: string | null): { entry: BoardEntry | null; clash: boolean } {
  if (fp === null) return { entry: bySlug(l, slug), clash: false };
  const matches = l.boards.filter((b) => boardFingerprint(b.topic) === fp);
  if (matches.length > 0) return { entry: matches.find((b) => b.slug === slug) ?? matches[0], clash: false };
  return { entry: null, clash: bySlug(l, slug) !== null };
}
```

In `proposedSlug` (~line 121) change `return \`board-${topic.slice(0, 8)}\`;` to
`return \`board-${boardFingerprint(topic)}\`;` (same value).

### 1b. `src/projects.ts`

1. Change the import line `import { isValidBoardSlug } from "./boardList.ts";` to
   `import { isBoardFingerprint, isValidBoardSlug } from "./boardList.ts";`.
2. In `viewSearch` (~line 55), directly after `q.delete("p");` add the line `q.delete(BOARD_FP_PARAM);` and change
   the doc comment's first line from `/** \`search\` with the view params set for \`view\` (other params kept; an old \`p\` dropped): "?…"`
   to `/** \`search\` with the view params set for \`view\` (other params kept; an old \`p\` and a card link's \`fp\` dropped): "?…"`.
3. Insert directly before the `/** The query params a shared link keeps from the app's URL:` comment (~line 120):

```ts
/** The URL param a card link names its board's fingerprint in (`boardFingerprint`). */
export const BOARD_FP_PARAM = "fp";

/** The board fingerprint a URL query string carries (`fp=`), or null when absent or malformed. */
export function linkFingerprint(search: string): string | null {
  const fp = new URLSearchParams(search).get(BOARD_FP_PARAM);
  return fp !== null && isBoardFingerprint(fp) ? fp : null;
}

/** `search` without `fp=` (other params kept): "?…" or "". */
export function withoutFingerprint(search: string): string {
  const q = new URLSearchParams(search);
  q.delete(BOARD_FP_PARAM);
  const s = q.toString();
  return s ? `?${s}` : "";
}
```

4. Replace `cardShareLink` and its doc comment (~lines 141–151) with:

```ts
/** Card `id`'s share link on board `project`: `<app>?b=<board>&fp=<fingerprint>&card=<id>` on the app's
 *  URL `app` (its SHARED_URL_PARAMS kept, everything else and the fragment dropped). It names the board
 *  by its slug and, when `fp` is a well-formed fingerprint, by its fingerprint (else no `fp=`), and never
 *  carries the board's link (its secret): it opens the card on a device that already has the board. */
export function cardShareLink(app: string, project: string, id: string, fp: string | null = null): string {
  const u = sharedAppUrl(app);
  u.searchParams.set("b", project);
  if (fp !== null && isBoardFingerprint(fp)) u.searchParams.set(BOARD_FP_PARAM, fp);
  u.searchParams.set("card", id);
  return u.href;
}
```

### 1c. `src/boardList.test.ts`

Add `boardFingerprint`, `isBoardFingerprint` and `linkedBoard` to the import list from `./boardList.ts` (keep it
alphabetical: after `addEntry, BOARD_LIST_KEY, type BoardEntry,` add `boardFingerprint,`; after `freeSlug,` add
`isBoardFingerprint,`; after `isValidBoardSlug, type KV,` add `linkedBoard,`). Append at the end of the file:

```ts
Deno.test("boardFingerprint / isBoardFingerprint — the topic's first 8 hex", () => {
  assert.equal(boardFingerprint("0123456789abcdef".repeat(4)), "01234567");
  assert.equal(boardFingerprint(T2), "11111111");
  assert.equal(isBoardFingerprint("01234567"), true);
  for (const bad of ["", "0123456", "012345678", "0123456g", "0123456A", "e7c05b0d "]) {
    assert.equal(isBoardFingerprint(bad), false, bad);
  }
});

Deno.test("linkedBoard — the fingerprint wins over the slug; no fingerprint, the slug", () => {
  const l = {
    ...emptyList(),
    boards: [entry({ slug: "alpha", topic: T1 }), entry({ slug: "beta", topic: T2 }), entry({ slug: "my-board", topic: T3 })],
  };
  // No fp (an older link): by slug.
  assert.equal(linkedBoard(l, "alpha", null).entry?.slug, "alpha");
  assert.deepEqual(linkedBoard(l, "nope", null), { entry: null, clash: false });
  // Another device's slug for beta.
  assert.equal(linkedBoard(l, "elsewhere", "11111111").entry?.slug, "beta");
  // Our "alpha" is another board than the link's: the fingerprint wins.
  assert.equal(linkedBoard(l, "alpha", "11111111").entry?.slug, "beta");
  // No board has the fingerprint: none, and a clash when one is named like the link's.
  assert.deepEqual(linkedBoard(l, "alpha", "33333333"), { entry: null, clash: true });
  assert.deepEqual(linkedBoard(l, "nope", "33333333"), { entry: null, clash: false });
  // Two boards sharing a fingerprint: the slug breaks the tie, else the first in list order.
  const twins = {
    ...emptyList(),
    boards: [entry({ slug: "x-one", topic: "abcdef01" + "0".repeat(56) }), entry({ slug: "x-two", topic: "abcdef01" + "1".repeat(56) })],
  };
  assert.equal(linkedBoard(twins, "x-two", "abcdef01").entry?.slug, "x-two");
  assert.equal(linkedBoard(twins, "other", "abcdef01").entry?.slug, "x-one");
});
```

(`T1`/`T2`/`T3` are the file's existing `"0"/"1"/"2".repeat(64)` constants; `entry()` and `emptyList()` exist.)

### 1d. `src/projects.test.ts`

Add `BOARD_FP_PARAM`, `linkFingerprint` and `withoutFingerprint` to the import list from `./projects.ts`. Append at
the end of the file:

```ts
Deno.test("cardShareLink — fp=<fingerprint> between b= and card= when given and well-formed", () => {
  assert.equal(
    cardShareLink("https://riftboard.rat-catfish.ts.net", "riftpipe", "tk_1b2c3d4e", "e7c05b0d"),
    "https://riftboard.rat-catfish.ts.net/?b=riftpipe&fp=e7c05b0d&card=tk_1b2c3d4e",
  );
  assert.equal(cardShareLink("https://x.example/", "a", "tk_00000001", null), "https://x.example/?b=a&card=tk_00000001");
  assert.equal(cardShareLink("https://x.example/", "a", "tk_00000001", "NOTHEX12"), "https://x.example/?b=a&card=tk_00000001");
  // It reads back: the card, and the fingerprint.
  const link = new URL(cardShareLink("https://x.example/?fp=00000000", "riftpipe", "tk_1b2c3d4e", "e7c05b0d"));
  assert.deepEqual(parseCardParam(link.search), { project: "riftpipe", id: "tk_1b2c3d4e" });
  assert.equal(linkFingerprint(link.search), "e7c05b0d");
  assert.equal(link.searchParams.getAll(BOARD_FP_PARAM).length, 1);
});

Deno.test("linkFingerprint / withoutFingerprint / viewSearch — fp= is read once, then dropped", () => {
  assert.equal(linkFingerprint("?b=a&fp=e7c05b0d&card=tk_1"), "e7c05b0d");
  assert.equal(linkFingerprint("?b=a&fp=E7C05B0D&card=tk_1"), null);
  assert.equal(linkFingerprint("?b=a&fp=e7c05b0"), null);
  assert.equal(linkFingerprint("?b=a"), null);
  assert.equal(withoutFingerprint("?b=a&fp=e7c05b0d&card=tk_1"), "?b=a&card=tk_1");
  assert.equal(withoutFingerprint("?fp=e7c05b0d"), "");
  assert.equal(viewSearch("?b=a&fp=e7c05b0d&card=tk_1", { kind: "board", project: "b" }), "?b=b&card=tk_1");
  assert.equal(viewSearch("?b=a&fp=e7c05b0d", { kind: "all" }), "?view=all");
  assert.deepEqual(parseCardParam("?b=alpha&fp=e7c05b0d&card=tk_0a1b2c3d"), { project: "alpha", id: "tk_0a1b2c3d" });
});
```

**Check:** UNIT-SRC. Passing = exit 0, `ok | N passed | 0 failed`, no type errors (the existing `cardShareLink`
tests still pass unchanged: `fp` defaults to null).

**Commit:** `kanban: board fingerprint (first 8 hex of the topic) and fp= in card links; linkedBoard matches a link by fingerprint before the slug`
(`git add` the four files and `plan-link-fingerprint.md`).

---

## Step 2: `riftboard link` adds `fp=` (CLI; after step 1, parallel with step 3)

Files: new `projects/kanban/cli/boardTopic.ts`, new `projects/kanban/cli/boardTopic.test.ts`,
`projects/kanban/cli/riftboard.ts`, `projects/kanban/cli/riftboard.test.ts`.

### 2a. New file `cli/boardTopic.ts`

```ts
// The board's gossip topic as riftpipe keeps it on this device: what `riftboard link` takes the
// board's fingerprint from (card links, tk_3d6aad83). Reads files only.

/** riftpipe's never-synced records dir in a mesh board's dir (`sync::tree::SYNC_DIR`): a mesh
 *  session keeps its board's records under `<64 lowercase hex topic>/` in it. */
export const RECORDS_DIR = ".riftpipe-sync";

const TOPIC_RE = /^[0-9a-f]{64}$/;

/** The topic (64 lowercase hex) of the board riftpipe syncs at `boardDir`: the one
 *  `<boardDir>/.riftpipe-sync/<topic>/` dir. Null when there is none (not synced here yet, or the
 *  board sits inside a tree synced as one, whose records are in the tree's dir), more than one (the
 *  dir held another board once: which is current is unknown), or the dir can't be read. */
export async function boardTopic(boardDir: string): Promise<string | null> {
  const dir = `${boardDir.replace(/\/+$/, "")}/${RECORDS_DIR}`;
  const found: string[] = [];
  try {
    for await (const e of Deno.readDir(dir)) {
      if (e.isDirectory && TOPIC_RE.test(e.name)) found.push(e.name);
    }
  } catch {
    return null;
  }
  return found.length === 1 ? found[0] : null;
}
```

### 2b. New file `cli/boardTopic.test.ts`

```ts
import assert from "node:assert/strict";
import { boardTopic } from "./boardTopic.ts";

const T1 = "0123456789abcdef".repeat(4);

Deno.test("boardTopic — the one 64-hex dir under .riftpipe-sync; null when none, several, or unreadable", async () => {
  const dir = await Deno.makeTempDir();
  try {
    assert.equal(await boardTopic(dir), null);
    assert.equal(await boardTopic(`${dir}/nope`), null);
    await Deno.mkdir(`${dir}/.riftpipe-sync/${T1}`, { recursive: true });
    await Deno.writeTextFile(`${dir}/.riftpipe-sync/x.rec`, "r"); // link-sync records sit directly inside: ignored
    await Deno.writeTextFile(`${dir}/.riftpipe-sync/${"d".repeat(64)}`, ""); // a file, not a dir: ignored
    await Deno.mkdir(`${dir}/.riftpipe-sync/abc`); // not a topic: ignored
    assert.equal(await boardTopic(dir), T1);
    assert.equal(await boardTopic(`${dir}/`), T1);
    await Deno.mkdir(`${dir}/.riftpipe-sync/${"e".repeat(64)}`);
    assert.equal(await boardTopic(dir), null);
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
});
```

### 2c. `cli/riftboard.ts`

1. After the line `import { cardShareLink } from "../src/projects.ts";` add:
   ```ts
   import { boardFingerprint } from "../src/boardList.ts";
   import { boardTopic } from "./boardTopic.ts";
   ```
2. USAGE line 41: replace
   `  link <board> <id>                       the card's link in the web app (opens on devices that have the board; holds no secret)`
   with
   `  link <board> <id>                       the card's link in the web app (names the board by slug and fingerprint; opens on devices that have the board; holds no secret)`
3. In `case "link":` (~line 511), directly after the line
   `if (!(await board.isArchived(boardSlug, id))) await card(boardSlug, id);` insert:
   ```ts
             const topic = await boardTopic(dirOf(boardSlug));
             const fp = topic === null ? null : boardFingerprint(topic);
   ```
   and change `url = cardShareLink(resolved.webUrl, boardSlug, id);` to
   `url = cardShareLink(resolved.webUrl, boardSlug, id, fp);`. Nothing else in the case changes.

### 2d. `cli/riftboard.test.ts`

Insert after the test `"riftboard link — a missing card or board, a bad app URL, or missing args fail"` (ends ~line 794):

```ts
Deno.test("riftboard link — fp=<the first 8 hex of the topic> when riftpipe keeps exactly one topic in the board dir", async () => {
  await withFixture(async ({ dir, ids }) => {
    const topic = "0123456789abcdef".repeat(4);
    await Deno.mkdir(`${dir}/alpha/.riftpipe-sync/${topic}`, { recursive: true });
    const one = await runCli(dir, ["link", "alpha", ids.a1]);
    assert.equal(one.code, 0, one.err.join("\n"));
    assert.deepEqual(one.out, [`https://riftboard.rat-catfish.ts.net/?b=alpha&fp=01234567&card=${ids.a1}`]);
    const json = await runCli(dir, ["--json", "link", "alpha", ids.a1]);
    assert.deepEqual(JSON.parse(json.out[0]), {
      board: "alpha",
      id: ids.a1,
      url: `https://riftboard.rat-catfish.ts.net/?b=alpha&fp=01234567&card=${ids.a1}`,
    });
    // beta has no records dir: no fp.
    assert.deepEqual((await runCli(dir, ["link", "beta", ids.b1])).out, [`https://riftboard.rat-catfish.ts.net/?b=beta&card=${ids.b1}`]);
    // Two topics (the dir held another board once): which is current is unknown, so no fp.
    await Deno.mkdir(`${dir}/alpha/.riftpipe-sync/${"f".repeat(64)}`);
    assert.deepEqual((await runCli(dir, ["link", "alpha", ids.a1])).out, [`https://riftboard.rat-catfish.ts.net/?b=alpha&card=${ids.a1}`]);
  });
});
```

**Check:** UNIT-CLI. Passing = exit 0, `ok | N passed | 0 failed` (the existing link tests pass unchanged: the
fixture's boards have no `.riftpipe-sync`).

**Commit:** `riftboard link: the card link names the board's fingerprint too (fp=, from the board dir's riftpipe records)`

Subtask: none on its own. Comment `step 2 done: …`. (Whoever finishes the later of steps 2 and 3 ticks
"Fingerprint in the web and CLI card links".)

---

## Step 3: the web app: Copy link adds `fp=`, opening matches by it (after step 1, parallel with step 2)

Files: `projects/kanban/src/App.tsx`, `projects/kanban/e2e/card-links.mjs` (two small edits only).

### 3a. `src/App.tsx` imports

1. In the big `import { … } from "./api.ts";` (lines 3–71), after `cardShareLink,` (~line 51) add three lines:
   `linkFingerprint,`, `withoutFingerprint,`, `BOARD_FP_PARAM,`.
2. In `import { … } from "./boardList.ts";` (~lines 99–115), after `addEntry,` add `boardFingerprint,`, and after
   `freeSlug,` add `linkedBoard,`.

### 3b. The missing-board signal (~line 415)

Replace
```ts
  /** The URL named a board (`?b=`, e.g. a card link) this device doesn't have: its slug. */
  const [missingBoard, setMissingBoard] = createSignal<string | null>(null);
```
with
```ts
  /** The URL named a board (`?b=`, e.g. a card link) this device doesn't have: its slug, and whether a
   *  board of ours has that slug (the link's fingerprint said it's another board). */
  const [missingBoard, setMissingBoard] = createSignal<{ slug: string; clash: boolean } | null>(null);
```
Every `setMissingBoard(null)` call stays as it is.

### 3c. A fingerprint lookup (~line 427)

Directly after the line
`const projectTitle = (slug: string) => projects().find((p) => p.slug === slug)?.title ?? slug;` insert:
```ts
  /** Listed board `slug`'s fingerprint (what its card links carry as `fp=`), or null when it isn't listed. */
  const fingerprintOf = (slug: string): string | null => {
    const e = bySlug(boardList(), slug);
    return e ? boardFingerprint(e.topic) : null;
  };
```

### 3d. `resolveStart` (~lines 740–750)

Replace this block:
```ts
    const v = parseView(location.search);
    const fresh = loadList(kv);
    const named = v?.kind === "board" ? bySlug(fresh, v.project) : null;
    if (v?.kind === "board" && named === null) {
      setMissingBoard(v.project);
      // The last board opens instead, without the URL's card or view filter: they were the missing board's.
      if (new URLSearchParams(location.search).has("card") || isFilterActive(parseFilterParams(location.search))) {
        history.replaceState(null, "", location.pathname + filterSearch(cardSearch(location.search, null), NO_FILTER));
        filterFromUrl();
      }
    }
```
with:
```ts
    const v = parseView(location.search);
    const fresh = loadList(kv);
    // A card link names its board by slug and by fingerprint (`fp=`): the fingerprint wins, so another
    // device's slug for the board, or a board of ours under the same slug, can't mislead (tk_3d6aad83).
    const fromUrl = v?.kind === "board" ? linkedBoard(fresh, v.project, linkFingerprint(location.search)) : null;
    const named = fromUrl?.entry ?? null;
    if (v?.kind === "board" && named === null) {
      setMissingBoard({ slug: v.project, clash: fromUrl?.clash ?? false });
      // The last board opens instead, without the URL's card, fingerprint or view filter: they were the missing board's.
      const q = new URLSearchParams(location.search);
      if (q.has("card") || q.has(BOARD_FP_PARAM) || isFilterActive(parseFilterParams(location.search))) {
        history.replaceState(null, "", location.pathname + filterSearch(withoutFingerprint(cardSearch(location.search, null)), NO_FILTER));
        filterFromUrl();
      }
    }
```
The lines after it (`const target = named ?? …`, `replaceRoute(target.slug)`) stay. `replaceRoute` goes through
`viewSearch`, which now rewrites `b=` to the local slug and drops `fp=`, so `awaitUrlCard(start.slug)` in
`applyRoute` then reads the card under the local slug. Also update the doc comment above `resolveStart` (~line 703):
change its last sentence `A \`?b=\` this list lacks shows a\n   *  message, and the last board opens instead (without the URL's card).` to
`A \`?b=\` (and \`fp=\`, which wins) this\n   *  list lacks shows a message, and the last board opens instead (without the URL's card).` (wrap as you like).

### 3e. The debug hook (~line 828, in `onMount`)

After the two lines
```ts
    // The live board's link, which the address bar no longer shows (console / e2e use).
    (globalThis as any).riftpipe.boardLink = () => liveLink();
```
insert:
```ts
    // The live board's fingerprint: the `fp=` its card links carry (console / e2e use).
    (globalThis as any).riftpipe.boardFingerprint = () => {
      const lv = liveBoard();
      return lv === null || wsMode ? null : boardFingerprint(lv.topic);
    };
```

### 3f. The message (~lines 1462–1470)

Replace
```tsx
      <Show when={missingBoard()}>
        {(slug) => (
          <div class="missing-board" role="status">
            <span>
              You don't have board <b class="missing-board-slug">{slug()}</b> on this device. Ask its owner for an invite.
            </span>
```
with
```tsx
      <Show when={missingBoard()}>
        {(m) => (
          <div class="missing-board" role="status">
            <span>
              <Show
                when={m().clash}
                fallback={<>You don't have board <b class="missing-board-slug">{m().slug}</b> on this device. Ask its owner for an invite.</>}
              >
                You don't have this link's board on this device: your board <b class="missing-board-slug">{m().slug}</b> is a different one. Ask its owner for an invite.
              </Show>
            </span>
```
The dismiss button and the closing tags after it stay as they are.

### 3g. Copy link (~line 1880)

Change
`shareLink={wsMode ? undefined : cardShareLink(location.href, c.project, c.id)}`
to
`shareLink={wsMode ? undefined : cardShareLink(location.href, c.project, c.id, fingerprintOf(c.project))}`.

### 3h. `e2e/card-links.mjs` (only these two edits; another branch edits other steps of this file)

1. Line 4, in the header comment: change `` "Copy link" copies `?b=<board>&card=<id>`, which opens the `` to
   `` "Copy link" copies `?b=<board>&fp=<fingerprint>&card=<id>`, which opens the ``.
2. In step 6 (`"6 Copy link copies the card's share link, with a short confirmation"`), replace the one line
   ```js
    if (copied !== `${base}?b=alpha&card=${cardId}`) throw new Error(`copied ${JSON.stringify(copied)}`);
   ```
   with
   ```js
    const fp = await a.evaluate(() => globalThis.riftpipe.boardFingerprint());
    if (!/^[0-9a-f]{8}$/.test(fp ?? "")) throw new Error(`no fingerprint for alpha: ${fp}`);
    if (copied !== `${base}?b=alpha&fp=${fp}&card=${cardId}`) throw new Error(`copied ${JSON.stringify(copied)}`);
   ```
   (Steps 8 and 9 then open that link: B has alpha with the same topic, so it opens; C has no board, so the message
   is the unchanged "You don't have board alpha …" and `card=` is dropped.)

**Check:** E2E `card-links board-list` (with `/tmp/smoke-lf-card-links` and `/tmp/smoke-lf-board-list`). Passing =
exit 0, `pass  card-links …s` and `pass  board-list …s`. The command also runs `deno check` and `deno test src/`.

**Commit:** `riftboard web: Copy link names the board's fingerprint (fp=); a card link opens the board with that fingerprint whatever its slug here, and says when our board of that name is another one`

Subtask: "Opening a link matches by fingerprint, falling back to the name". If step 2 is already committed, also
"Fingerprint in the web and CLI card links".

---

## Step 4: e2e `link-fingerprint` (after step 3)

Files: new `projects/kanban/e2e/link-fingerprint.mjs`, new `projects/kanban/e2e/run-link-fingerprint.sh`
(executable: `chmod +x`), `projects/kanban/e2e/smoke.txt`.

### 4a. New file `e2e/link-fingerprint.mjs`

```js
// Card links find their board by its fingerprint (`fp=`, the first 8 hex of the board's topic), not only by
// the sender's slug (tk_3d6aad83). Browsers A and B each start a board named "Alpha" (slug alpha); B then joins
// A's Alpha, which it has to list as alpha-2. A card link from either one opens the right board on the other,
// whatever slug each gave it; a link to B's own Alpha says, on A, that A's alpha is a different board; a link
// without fp= (an older one) still finds the board by slug.
import { launchBrowser } from "./boards.mjs";

const PORT = process.env.PORT || "8191";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;

const step = async (name, fn) => {
  try {
    await fn();
  } catch (err) {
    console.error(`FAIL ${name}: ${err instanceof Error ? err.message : String(err)}`);
    process.exitCode = 1;
    throw err;
  }
};

const browser = await launchBrowser({ headless: true });
try {
  const ctxA = await browser.newContext({ permissions: ["clipboard-read", "clipboard-write"] });
  const ctxB = await browser.newContext({ permissions: ["clipboard-read", "clipboard-write"] });
  const a = await ctxA.newPage();
  const b = await ctxB.newPage();
  const dialogs = [];
  const errors = [];
  for (const p of [a, b]) {
    p.on("dialog", (d) => { dialogs.push(`${d.type()}: ${d.message()}`); void d.dismiss(); });
    p.on("pageerror", (e) => errors.push(e.message));
  }

  const column = (page, name) =>
    page.locator(".column", { has: page.locator(".column-title", { hasText: name }) });
  const hasTitle = (page, title) =>
    page.waitForFunction(
      (t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t),
      title,
      { timeout: TIMEOUT },
    );
  const addIn = async (page, col, title) => {
    const input = column(page, col).locator(".add-card input");
    await input.fill(title);
    await input.press("Enter");
    await hasTitle(page, title);
  };
  const drawerShows = (page, title) =>
    page.waitForFunction((t) => document.querySelector(".drawer .detail-title")?.value === t, title, { timeout: TIMEOUT });
  const drawerClosed = (page) => page.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  const closeDrawer = async (page) => {
    await page.locator(".drawer-close").click();
    await drawerClosed(page);
  };
  const params = (page) => new URL(page.url()).searchParams;
  const boardFp = (page) => page.evaluate(() => globalThis.riftpipe?.boardFingerprint?.() ?? null);
  const firstBoard = async (page, name) => {
    await page.goto(base, { waitUntil: "load" });
    await page.waitForSelector(".first-board input[name=board-name]", { timeout: TIMEOUT });
    await page.locator(".first-board input[name=board-name]").fill(name);
    await page.locator(".first-board button[type=submit]").click();
    await page.waitForSelector(".add-card input", { timeout: TIMEOUT });
  };
  /** Open card `title`, press Copy link, return what it copied; the drawer is closed again. */
  const copyLink = async (page, title) => {
    await page.locator(".card .title-link", { hasText: title }).click();
    await drawerShows(page, title);
    await page.locator(".drawer .copy-card-link").click();
    await page.waitForFunction(() => document.querySelector(".drawer .copy-card-link")?.textContent?.includes("Copied"), null, { timeout: TIMEOUT });
    const link = await page.evaluate(() => navigator.clipboard.readText());
    await closeDrawer(page);
    return link;
  };
  /** The address bar names the board by this device's slug and holds no fp=. */
  const onBoard = async (page, slug) => {
    await page.waitForURL(new RegExp(`[?&]b=${slug}(&|$)`), { timeout: TIMEOUT });
    if (params(page).has("fp")) throw new Error(`fp= left in the URL: ${page.url()}`);
  };

  let ticketA = "";
  let fpA = "";
  let fpB = "";
  let idX = "";
  let linkX = "";

  await step("1 A and B each start a board named Alpha (slug alpha); the fingerprints differ", async () => {
    await firstBoard(a, "Alpha");
    await addIn(a, "Todo", "x1");
    // A's link gains its relay address after the board opens (`riftpipe:host-ticket`); B joins on that one.
    await a.waitForFunction(() => parseInt(globalThis.riftpipe?.boardLink?.()?.slice(128, 130) ?? "0", 16) > 0, null, {
      timeout: 40000,
    });
    ticketA = (await a.evaluate(() => globalThis.riftpipe.boardLink())) ?? "";
    fpA = (await boardFp(a)) ?? "";
    if (!/^[0-9a-f]{8}$/.test(fpA)) throw new Error(`A's fingerprint: ${JSON.stringify(fpA)}`);
    await firstBoard(b, "Alpha");
    await addIn(b, "Todo", "y1");
    fpB = (await boardFp(b)) ?? "";
    if (!/^[0-9a-f]{8}$/.test(fpB)) throw new Error(`B's fingerprint: ${JSON.stringify(fpB)}`);
    if (fpA === fpB) throw new Error("two boards share a fingerprint");
    if (params(a).get("b") !== "alpha" || params(b).get("b") !== "alpha") throw new Error(`slugs: ${a.url()} ${b.url()}`);
  });

  await step("2 B joins A's Alpha: alpha is taken there, so B lists it as alpha-2", async () => {
    await b.goto(`${base}?b=alpha#${ticketA}`, { waitUntil: "load" });
    await b.waitForSelector(".add-board-dialog", { timeout: TIMEOUT });
    await b.waitForFunction(
      () => document.querySelector(".add-board-dialog input[name=board-slug]")?.value === "alpha-2",
      null,
      { timeout: TIMEOUT },
    );
    await b.locator(".add-board-dialog button[type=submit]").click();
    await onBoard(b, "alpha-2");
    await hasTitle(b, "x1");
    if ((await boardFp(b)) !== fpA) throw new Error(`alpha-2's fingerprint on B isn't A's: ${await boardFp(b)}`);
  });

  await step("3 A's Copy link names alpha and A's fingerprint", async () => {
    linkX = await copyLink(a, "x1");
    idX = new URL(linkX).searchParams.get("card") ?? "";
    if (!/^tk_[0-9a-f]{8}$/.test(idX)) throw new Error(`card id: ${linkX}`);
    if (linkX !== `${base}?b=alpha&fp=${fpA}&card=${idX}`) throw new Error(`copied ${JSON.stringify(linkX)}`);
  });

  await step("4 on B, A's link opens A's board (alpha-2 there), not B's own alpha", async () => {
    await b.goto(linkX, { waitUntil: "load" });
    await drawerShows(b, "x1");
    await onBoard(b, "alpha-2");
    if (params(b).get("card") !== idX) throw new Error(`card lost: ${b.url()}`);
    if (await b.locator(".missing-board").count()) throw new Error("B says it doesn't have the board");
    await closeDrawer(b);
  });

  await step("5 B's Copy link for that card names alpha-2 and the same fingerprint; on A it opens A's alpha", async () => {
    const linkB = await copyLink(b, "x1");
    if (linkB !== `${base}?b=alpha-2&fp=${fpA}&card=${idX}`) throw new Error(`copied ${JSON.stringify(linkB)}`);
    await a.goto(linkB, { waitUntil: "load" });
    await drawerShows(a, "x1");
    await onBoard(a, "alpha");
    if (await a.locator(".missing-board").count()) throw new Error("A says it doesn't have the board");
    await closeDrawer(a);
  });

  await step("6 a link to B's own Alpha: A, whose alpha is another board, says it doesn't have it", async () => {
    await b.selectOption(".board-select", "b:alpha");
    await onBoard(b, "alpha");
    await hasTitle(b, "y1");
    if ((await boardFp(b)) !== fpB) throw new Error(`B's alpha fingerprint: ${await boardFp(b)}`);
    const linkY = await copyLink(b, "y1");
    if (!linkY.startsWith(`${base}?b=alpha&fp=${fpB}&card=tk_`)) throw new Error(`copied ${JSON.stringify(linkY)}`);
    await a.goto(linkY, { waitUntil: "load" });
    await a.waitForSelector(".missing-board", { timeout: TIMEOUT });
    const msg = (await a.locator(".missing-board span").textContent())?.replace(/\s+/g, " ").trim();
    const want = "You don't have this link's board on this device: your board alpha is a different one. Ask its owner for an invite.";
    if (msg !== want) throw new Error(`message: ${JSON.stringify(msg)}`);
    await hasTitle(a, "x1"); // A's own alpha shows instead
    await a.waitForTimeout(1000);
    if (await a.locator(".drawer").count()) throw new Error("a drawer opened for another board's card");
    if (params(a).has("card") || params(a).has("fp")) throw new Error(`card= or fp= kept: ${a.url()}`);
    await a.locator(".missing-board-dismiss").click();
    await a.waitForSelector(".missing-board", { state: "detached", timeout: TIMEOUT });
  });

  await step("7 without fp= (an older link) the slug decides; a malformed fp= is ignored", async () => {
    await a.goto(`${base}?b=alpha&card=${idX}`, { waitUntil: "load" });
    await drawerShows(a, "x1");
    await closeDrawer(a);
    await a.goto(`${base}?b=alpha&fp=NOTHEX12&card=${idX}`, { waitUntil: "load" });
    await drawerShows(a, "x1");
    await onBoard(a, "alpha");
    await closeDrawer(a);
    // On B, slug alpha is B's own board, which hasn't that card: the board shows, no drawer.
    await b.goto(`${base}?b=alpha&card=${idX}`, { waitUntil: "load" });
    await hasTitle(b, "y1");
    await b.waitForTimeout(500);
    if (await b.locator(".drawer").count()) throw new Error("a drawer opened on B's own alpha");
  });

  if (dialogs.length) throw new Error(`unexpected dialogs: ${dialogs.join(" | ")}`);
  if (errors.length) throw new Error(`page errors: ${errors.join(" | ")}`);
  console.log("OK link-fingerprint");
} finally {
  await browser.close();
}
```

### 4b. New file `e2e/run-link-fingerprint.sh`

Copy `e2e/run-card-links.sh` exactly, then change: line 2 to
`# Card links e2e: a link finds its board by fingerprint (fp=), whatever slug each device gave it (link-fingerprint.mjs)`;
`PORT=8167` to `PORT=8191` (no other script uses 8191); the log names `/tmp/rc-wasm.log`, `/tmp/rc-build.log`,
`/tmp/rc-npm.log`, `/tmp/rc-preview.log` to `/tmp/lf-wasm.log`, `/tmp/lf-build.log`, `/tmp/lf-npm.log`,
`/tmp/lf-preview.log` (each everywhere it appears); and `node card-links.mjs` to `node link-fingerprint.mjs`.
`chmod +x` it.

### 4c. `e2e/smoke.txt`

Append one line `link-fingerprint` after the last line (`board-isolation`).

**Check:** E2E `link-fingerprint card-links` (dirs `/tmp/smoke-lf-link-fingerprint`, `/tmp/smoke-lf-card-links`).
Passing = exit 0, `pass  link-fingerprint …s`, `pass  card-links …s`. Also `bash -n projects/kanban/e2e/run-link-fingerprint.sh`
(exit 0) and `test -x projects/kanban/e2e/run-link-fingerprint.sh`.

**Commit:** `kanban e2e: link-fingerprint — two boards named alpha, two devices' slugs; a card link opens the right board or says it's another one`

Subtask: "Tests: same name on two boards, different names on two devices".

---

## Step 5: docs (parallel with anything)

Files: `projects/kanban/README.md`, `projects/kanban/docs/riftboard-cli.md`, `projects/kanban/docs/planned.md`,
`SECURITY.md`. No code.

1. **`projects/kanban/README.md`**, the **Card links** paragraph (~lines 152–166). Replace the text from
   `copies that link; \`riftboard link <board> <id>\` prints it. It holds no secret:` up to and including
   `owner for an invite." — creating nothing.` with (rewrap to the file's ~80 columns):

   > copies that link with the board's fingerprint added — `?b=<slug>&fp=<fingerprint>&card=<card id>`, the
   > fingerprint being the first 8 hex of the board's topic, which riftpipe's logs name it by — and `riftboard link
   > <board> <id>` prints the same (without `fp=` until riftpipe has synced the board on that device). It holds no
   > secret: it opens the card on a device that already has the board, under whatever slug that device gave it, and
   > the address bar then names the board by that slug. On a device without the board it says "You don't have board
   > <slug> on this device. Ask its owner for an invite." — creating nothing — or, when that device has another
   > board under the link's slug, "You don't have this link's board on this device: your board <slug> is a
   > different one. Ask its owner for an invite." A link without `fp=` (an older one) finds the board by slug.

   Keep the sentence before it (`… e.g. \`?b=riftpipe&card=tk_3f9a01c2\`. The card pop-up's **Copy link**`) and
   the one after (`In the All view, which names no board, …`).

2. **`projects/kanban/docs/riftboard-cli.md`** (~lines 233–236). Replace the bullet
   ```
   - a card's link for the web app: `riftboard link <board> <id>` →
     `https://riftboard.rat-catfish.ts.net/?b=<board>&card=<id>` (`--json`:
     `{"board", "id", "url"}`). It holds no secret: it opens the card on a device
     that has the board under that slug, and says so on one that doesn't
   ```
   with
   ```
   - a card's link for the web app: `riftboard link <board> <id>` →
     `https://riftboard.rat-catfish.ts.net/?b=<board>&fp=<fingerprint>&card=<id>`
     (`--json`: `{"board", "id", "url"}`). It holds no secret. `fp` is the board's
     fingerprint, the first 8 hex of its topic (what riftpipe's logs name it by),
     read from the board dir's `.riftpipe-sync/<topic>/`; it's left out until
     riftpipe has synced the board on this device. The link opens the card on a
     device that has the board, whatever slug that device gave it, and says so on
     one that doesn't
   ```

3. **`projects/kanban/docs/planned.md`** (~lines 115–117), in the **Card links** bullet, replace
   ```
     **Copy link** in the card pop-up and `riftboard link` give the secret-free
     card link, which says so on a device without the board
     (`e2e/run-card-links.sh`).
   ```
   with
   ```
     **Copy link** in the card pop-up and `riftboard link` give the secret-free
     card link, which also names the board by its fingerprint (`fp=`, the first 8
     hex of its topic): it opens the right board whatever slug each device gave
     it, and says so on a device without the board, also when that device has
     another board under the link's slug (`e2e/run-card-links.sh`,
     `e2e/run-link-fingerprint.sh`).
   ```

4. **`SECURITY.md`**: insert after the paragraph that starts `**Nor should argv.**` (it ends
   `` argument: `ps` shows it for as long as they run. ``), with one blank line before and after:

   ```
   **Card links carry the fingerprint, not the secret.** A card's shared link (the web app's
   Copy link, `riftboard link`) is `?b=<slug>&fp=<fingerprint>&card=<id>`: it names the board by
   the sender's slug and by the same fingerprint the logs use, so the receiving device opens the
   board with that fingerprint whatever slug it gave it. The fingerprint is 32 of the topic's 256
   bits: it doesn't let anyone find, join or read the board, but two card links show whether they
   are for the same board. A link whose fingerprint matches none of a device's boards opens none,
   even when a board there has the link's slug; the device says the link's board isn't there.
   ```

**Check:** `grep -c "fp=" projects/kanban/README.md projects/kanban/docs/riftboard-cli.md projects/kanban/docs/planned.md SECURITY.md`
prints a count ≥ 1 for each of the four files, and `git diff --stat` lists exactly those four files. No hal run.

**Commit:** `docs: card links name the board's fingerprint (fp=); what it shows and what it doesn't`

---

## Step 6 (supervisor only): gate, deploy, live check

Not for plan-workers.

1. Review the commits (diffs plus the e2e logs the workers reported). Merge `pi/link-fingerprint` through a PR
   (see "Merging").
2. `deploy/ci/periodic-status.sh` (agent.md: before any release). File cards for any new failure.
3. From a clean checkout of the merged trunk (detached at `origin/HEAD`), run `deploy/fastloop.sh` (full gate
   including the new `link-fingerprint` smoke spec, the image, the deploy; it waits for `/version.txt`). A spec that
   `passed only on retry` goes into `deploy/ci/quarantine.txt` with a `#flaky` card (agent.md).
4. The laptop's CLI, from the merged trunk (the one allowed laptop build; it compiles a Deno binary, no tests):
   ```sh
   cd projects/kanban && deno install && deno task riftboard:compile && install -m 755 dist-cli/riftboard ~/.local/bin/riftboard
   riftboard link riftpipe tk_3d6aad83     # https://riftboard.rat-catfish.ts.net/?b=riftpipe&fp=e7c05b0d&card=tk_3d6aad83
   ```
   (`e7c05b0d` = the first 8 hex of `~/boards/riftpipe/.riftpipe-sync/e7c05b0d7a90…`.)
5. Live check on https://riftboard.rat-catfish.ts.net (screenshots to `/tmp/link-fingerprint/live/`):
   - `curl -s https://riftboard.rat-catfish.ts.net/version.txt` matches the deployed commit.
   - Open the link from 4: the card opens on the riftpipe board; the address bar reads `?b=<your slug>&card=…`, no `fp=`.
   - Card pop-up → Copy link: the copied link has `fp=e7c05b0d`.
   - Edit the link's `b=` to `?b=renamed&fp=e7c05b0d&card=tk_3d6aad83`: it still opens the card (by fingerprint).
   - Change `fp=` to `fp=00000000` keeping `b=riftpipe`: "You don't have this link's board on this device: your
     board riftpipe is a different one. …", the riftpipe board shows, no card.
6. Attach the screenshots (`riftboard attach riftpipe tk_3d6aad83 <png>`), tick "Live on the board", move the card
   to Done with a closing comment naming the image tag and commit.

---

## Merging

- `pi/card-links-7b` (tk_1dbb35e6) edits `projects/kanban/e2e/card-links.mjs` (step 14, maybe the other host-link
  comparisons in steps 1, 7, 7b). This branch changes only line 4 (header comment) and one assertion line in step 6
  of that file, so a textual conflict is not expected. If one comes up, keep both sides: their waits and this
  branch's `fp=` assertion. Either branch can merge first.
- If `pi/card-links-7b` changes `resolveStart` in `src/App.tsx` (the hash branch, ~lines 712–735), the hunks are
  next to this branch's (~740–750): keep both. This branch's block starts at `const v = parseView(location.search);`.
- Card links made before this lands have no `fp=` and keep working by slug.

## Out of scope

- A riftpipe (Rust) change: no new field in `.riftpipe-sync.json`, no `boards status` fingerprint column. The CLI
  reads the records dir name.
- `fp=` for a board inside a tree synced as one (`riftpipe connect <link> ~/boards`): its topic is the tree's, so
  `riftboard link` leaves `fp=` out and the link works by slug.
- Fingerprints in board invites (`?b=<slug>#<link>`), in the address bar, in the All view's `card=<slug>/<id>`
  form, or in card-to-card links inside card markdown (those stay on the same device).
- Offering to add the board, or picking among several same-named boards in a dialog, when a link's board is
  missing. The message only says so.
- A longer fingerprint, or one hashed separately from the topic. The project's existing 8-hex fingerprint is used.
- The riftboard skill in pi-kit (it doesn't spell out the link's query string).

## Owner decisions (defaults taken; say if any should change)

1. **The fingerprint is riftpipe's existing one** (first 8 hex of the topic, as in the logs), not a new hash.
2. **The param is `fp`.**
3. **A link with a fingerprint never falls back to the slug**: if no board has that fingerprint, it says the board
   isn't here even when a board with that slug is. Only links without `fp=` (older ones, or a CLI that can't read the
   topic) match by slug.
4. **The address bar drops `fp=`** once the board is found, and names the board by this device's slug, as today.
