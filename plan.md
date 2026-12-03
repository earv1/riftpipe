# Plan: multi-board kanban, tags, and the `riftboard` agent CLI

Branch `kanban-multi-board`. All paths are relative to the repo root unless they start with
`src/`, `cli/`, `e2e/` or `docs/`; those are relative to `projects/kanban/`.

## Design decisions (made here; workers don't revisit them)

1. **One synced tree holds every board, and every board is a project.** The tree root (`boards/`
   on disk with `riftpipe connect <link> ./boards`, `.boards/<topic>/` in OPFS) holds only:
   - **project boards** `<slug>/`: `<slug>/board.md`, `<slug>/tickets/…`, `<slug>/votes.wal`, and
     the project's own history `<slug>/events/<device>.jsonl`. Each is a full board in the
     existing format. A directory is a project iff it holds `board.md`.
   - the **tree-level log** `events/<device>.jsonl`: tree-wide events only (`auth.*`,
     `auth.passkey.*`, and `mesh.*` events for paths outside any project). It is not a board.
   - `riftpipe.toml` (native folder mode only) and the legacy, never-synced `.legacy-root/`.

   There is **no top-level board**: no root `board.md`/`tickets/`, no "main board", no
   `ROOT_PROJECT`, no no-param board route. Nothing seeds a board on first load: a board's
   `board.md` is written only by `createProject` (the web UI's "New project" / first-project form,
   or `riftboard project create`).
2. **Migration of an old single board.** If the tree root holds `board.md` or a `tickets/` dir
   (an old single board, or files a peer on an old version wrote), `migrateRootBoard()`
   (in `boardCore.ts`) moves it into a project, idempotently:
   - slug = `slugifyProjectName(firstHeading(root board.md))`, falling back to `main` when there is
     no root board.md, no heading, or the slug is invalid ("My Board" → `my-board`);
   - `<slug>/board.md`: written only if absent — the root text verbatim when it lists ≥ 1 column,
     else `boardMd(title, DEFAULT_COLUMNS)`; an existing target board.md is kept;
   - every file under `tickets/<id>/` is copied byte-for-byte (`readBytes`/`writeBytes`; the path
     suffix decides the sync class, exactly as for the original) to `<slug>/tickets/<id>/…`
     unless that target file already exists, then the root ticket is removed with
     `new Table(fs, TICKETS).delete(id)` (card.md first, row.toml last);
   - the root `board.md` is removed **last**, so an interrupted run re-runs on the next load;
   - the web app also carries the votes over (decision 3); `riftboard migrate` leaves the root
     `votes.wal` in place (its votes are not carried over — documented);
   - logs `project.migrate {title, cards}` into the project's log.

   The web app runs it on load and 1 s after the last change to a root `board.md`/`tickets/`
   file or a board switch (so files that arrive one by one — a quarantine restore, an old-version
   peer's sync — migrate together), only when the board is writable; the CLI runs it as
   `riftboard migrate`. **A move syncs as delete-then-create today**
   (riftpipe has no rename): peers see the root files deleted and the project files created. Two
   peers migrating at once write identical content to identical paths, so the same-path text docs
   converge to one origin (`core/src/sync.rs`: the higher agent id wins, never interleaved) and
   rows merge per field. A peer still on the old app version would see its board emptied, so all
   peers must upgrade together (stated in the README).
3. **Votes on migration (web only).** `votes.wal` is append-only and can't be deleted. The browser
   migration replays the root log's payloads into `<slug>/votes.wal` with `walAppend`, but only if
   `<slug>/votes.wal` has no entries yet (so a re-run never doubles votes). Two browsers migrating
   at the same instant could each replay (votes doubled) — accepted and noted in the README.
4. **Project slug** = the dir name: `[a-z0-9-]`, 1–40 chars, must start and end alphanumeric.
   Reserved: `events` (the tree-level log dir) and `tickets` (an old root board's dir, which the
   migration must be able to tell apart from a project). Nothing else is reserved: routes use
   `?view=`/`?p=`, and the CLI has no word that collides. The web UI derives the slug from the
   display name (`"My App"` → `my-app`); `riftboard project create <slug>` takes it explicitly. The
   slug **never changes**; "Rename" only changes the `# Title` line of `<slug>/board.md`.
5. **Route lives in the query string, not the hash.** The hash carries the iroh ticket (`api.ts`
   `connectPeer`; the CLI takes the text after the last `#`). Routes: `?p=<slug>` for a project;
   anything else (no param, `?view=all`, an invalid slug) is the **All view**. When the tree has
   no project yet, the All view shows a **first-project form** (title prefilled "My Board") in
   place of the columns, with the note "Projects shared with you appear here once they sync."
   Routes use `history.pushState`/`popstate`, so switching view never reconnects. Share links
   carry the view (`…/?p=alpha#<ticket>`).
6. **All view = the same columns, cards from every board.** Columns are the **union by exact name**
   in board order (projects by slug). Each card gets a coloured project chip, and a checkbox bar
   filters projects. Dropping a card on a column its own board lacks is refused with an `alert`
   (board.md is never edited implicitly). The add-card form in All view has a required project
   `<select>` listing only projects that have that column; when exactly one project has it, it is
   preselected. Leftover cards (delete-sync) are listed per project in every view.
7. **History is per project.** `<slug>/events/<device>.jsonl`, with the same rotation (16 KiB
   segments `<slug>/events/<device>.NNNNNN.jsonl`) and the same sealing as any synced file. This
   is a generic change to riftpipe's web lib, `web/src/events.rs` — a log *dir* parameter, no
   kanban logic:
   - `""` = the tree-level `events/`, `"<dir>"` = `<dir>/events/`; a dir is one path segment,
     not dot-leading, not `events`;
   - `logEvent(kind, data, dir?)` appends to that dir's log; `readEvents(dir?)` reads one dir's
     log, or with no dir merges the tree-level log and every top-level dir's log. Every returned
     event carries `scope` (the dir it was read from; `""` = tree-level); `scope` is a reserved
     field, dropped from `data` on write;
   - `log_merge`/`log_delete` route by path prefix: a path's first segment `D` gets the event in
     `D/events/` when that dir already exists here, else the tree-level log (a merge that lands
     before the project's first event did stays tree-level — shown in the All view);
   - `should_log_merge` and delete logging skip any path with an `events/` segment at any depth;
   - `push_unsynced` scans the tree-level and every top-level dir's `events/`;
   - `auth.*` stays tree-level (`events::log` keeps its signature for `tree_sync.rs`/`passkey.rs`).

   Events no longer carry a `project` field. Views: All shows every event; a project view shows
   `scope === slug` plus tree-level `auth.*`; a card's drawer shows `scope === slug` plus
   tree-level events for that id (an old board's card history stays in the tree-level log after
   migration; card ids are random, so only the migrated card matches).
8. **Tags = one row field per tag**: `tag-<name> = true` in `row.toml`. Removing a tag deletes the
   field, which becomes a per-field tombstone in `core/src/record.rs`. Merge rule: every tag is its
   own LWW register, so concurrent adds/removes of *different* tags all survive. An add and a remove
   of the *same* tag resolve last-writer-wins. A `labels = [...]` array (the old spec) would be ONE
   register, and a concurrent add would drop a tag. Tag names are `[a-z0-9-]`, 1–32 chars.
9. **`ungroomed`**: a reserved tag (`UNGROOMED`). `riftboard create` adds it unless `--groomed` is
   passed. Cards created in the web UI get no tags. Grooming = removing `ungroomed`, via the
   drawer's "Mark groomed" button or `riftboard edit … --groomed`.
10. **The board domain becomes platform-neutral.** `src/board.ts` splits into:
    - `src/boardFormat.ts`: pure format helpers;
    - `src/boardCore.ts`: `createBoard(deps)`, all ops over an injected file API plus an event
      logger;
    - `src/board.ts`: browser wiring, which keeps its export surface.

    The CLI runs the *same* `boardCore.ts` over the local disk, so it writes byte-identical formats
    through the same paths (`card.md` whole-file write → text CRDT on sync, `Table.patch` →
    per-field row merge). Every board op takes `project` (a valid slug) first.
11. **`riftboard` = Deno**, in `projects/kanban/cli/`. It is kanban-specific, so it lives in the
    app, not in the `riftpipe` binary.
    - It reuses `boardCore.ts`, `tags.ts`, `projects.ts`, `eventLog.ts` and `npm/src/rows.ts`;
      there is no second implementation of the formats.
    - It only reads and writes a local dir; there is no HTTP. A local `riftpipe connect … ~/boards`
      process syncs that dir.
    - Its events go to `<slug>/events/<device>.jsonl` of the project it touched, where `<device>` =
      sha256(`"riftboard\0" + author + "\0" + install id`) as hex (the install id: a random id in
      `~/.config/riftboard/install-id`, so two machines sharing an author name don't share a
      file; appends to one file take a `.<device>.lock`), and every line carries `author`. The rotation rules
      are ported from `web/src/events.rs`.
    - Agents may create a project (`riftboard project create`, e.g. a board for a new repo) and
      retitle it, but work only inside their own project.
    - Comments are `tickets/<id>/comments/<ts>__<author>.md`. The code uses a **double
      underscore**; the docs that say `-` are wrong and get fixed in step 24.
12. **The CLI writes only via `boardCore`**, so a CLI edit is the same operation as a browser edit:
    `card.md` is rewritten only if the title or description changed; only changed row fields are
    patched; title/description changes log `card.edit` (flushed before exit).
13. **CLI events on a claimed or sealed board — checked, valid, no fix needed.** Nothing in
    riftpipe ties a file path to its writer: the write gate (`core/src/epoch.rs` admission and the
    signed-message check in the mesh) is per *signing device*, never per path, and no check compares
    `events/<id>.jsonl`'s file name with the signer. The CLI only writes plain files; the local
    `riftpipe connect` process picks them up and pushes them signed (and, on a sealed board,
    sealed) with **its own** `.device` key, exactly like any other file in that dir. So CLI event
    lines are accepted wherever that connect device may write: on an open board always; on a
    claimed board once that device is approved (`--restricted --name …`, then Approve in the
    browser). On a view-only grant the connect process drops all local edits, cards as much as
    events — a general rule, not an events problem. The sha256-derived id is only a file name and
    the line's `device` field (one writer per file); the UI shows the line's `author`. The
    riftboard doc states the approval requirement.

## Commands every step uses

- Unit tests: `cd projects/kanban && deno test src/`. Before step 1 this passes with 45 tests.
- CLI tests (from step 17): `cd projects/kanban && deno test --allow-read --allow-write --allow-env cli/`
- Type-check: `cd projects/kanban && deno check src/index.tsx`. This needs the wasm pkg; build it
  with `cd projects/kanban && ./run.sh build` (~1 min, gitignored). **Rebuild it after step 5**
  (the wasm exports change). From step 17 also run `deno check cli/riftboard.ts`.
- Rust wasm tests (step 5): `bash web/test-headless.sh events::` from the repo root (headless
  Chrome; both suites must report `test result: ok`). `agent.md` says wasm tests run through this
  script, never plain `cargo test`.
- E2E regression set (run from `projects/kanban`, ~15–60 s each):
  `for t in crud-smoke history quarantine wal-votes sketch delete-sync; do bash e2e/run-$t.sh 2>&1 | tail -2; done`
  Each must end `== exit: 0 ==`. All pass on `main` today. Step 8 says which of them it skips.
- New e2e: `bash e2e/run-multi-board.sh` (from step 12), `bash e2e/run-tags.sh` (from step 15).

## Parallelism

- **Group A (all independent of each other):** steps 1, 2, 3, 4, 5, 6, 7.
- Then **8 → 9 → 10** in order (all edit `boardCore.ts`). Step 8 needs 1, 3, 5 and 7; step 10
  needs 2.
- Then three independent chains:
  - **UI chain:** 11 → 12 → 13 → 14 → 15 (App.tsx, CardDetail.tsx, ActivityPanel.tsx, CSS,
    `e2e/multi-board.mjs`, `e2e/tags.mjs`, and the regression-set e2e files).
  - **E2E conversion:** step 16 needs step 12 (the first-project form; the `e2e/boards.mjs`
    helper is from step 11). It touches only e2e files outside the regression set, so it runs in
    parallel with 13–15 and the CLI chain.
  - **CLI chain:** 17 → 18 → 19 → 20 → 21 → 22 → 23. These only add files under `cli/`, except
    steps 20 and 21, which add one small function each to `boardCore.ts`/`boardFormat.ts`.
    Nothing in the UI chain touches those files after step 10. Step 17 needs 6 and 10.
- **Step 24 (docs)** goes last.

---

## Step 1: `src/projects.ts`, pure project and route helpers

**Files:** new `src/projects.ts`, new `src/projects.test.ts`.

`src/projects.ts` has no imports. Content:

```ts
// Multi-board ("projects") helpers — pure, no I/O (unit-tested in projects.test.ts).
// One synced tree holds PROJECT boards only, one per directory `<slug>/` (board.md, tickets/,
// votes.wal, and the project's history events/). The tree root holds no board: only the
// tree-level log `events/` (auth.* history) and, on disk, riftpipe.toml. An old single board at
// the root is moved into a project by boardCore's migrateRootBoard.

/** Names a project dir may not take: the tree-level log dir, and an old root board's tickets dir. */
export const RESERVED_PROJECT_NAMES = ["events", "tickets"];
export const MAX_PROJECT_SLUG = 40;
/** The slug an old root board migrates to when its title gives none. */
export const FALLBACK_PROJECT = "main";

export function isValidProjectSlug(s: string): boolean {
  return s.length <= MAX_PROJECT_SLUG && /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(s) &&
    !RESERVED_PROJECT_NAMES.includes(s);
}

/** A display name → its dir slug (may be "" or reserved — check with isValidProjectSlug). */
export function slugifyProjectName(name: string): string {
  return name.normalize("NFKD").replace(/[\u0300-\u036f]/g, "").toLowerCase()
    .replace(/[^a-z0-9]+/g, "-").replace(/^-+/, "").slice(0, MAX_PROJECT_SLUG).replace(/-+$/, "");
}

/** The slug an old root board with title `title` (null = no board.md / no heading) migrates to. */
export function migrationSlug(title: string | null): string {
  const s = slugifyProjectName(title ?? "");
  return isValidProjectSlug(s) ? s : FALLBACK_PROJECT;
}

/** `rel` inside `project`'s board dir. Throws on an invalid slug (a bug in the caller). */
export function projectPath(project: string, rel: string): string {
  if (!isValidProjectSlug(project)) throw new Error(`invalid project “${project}”`);
  return `${project}/${rel}`;
}

/** The project a synced path belongs to: its first segment when that is a valid slug and the
 *  path goes deeper, else null (tree-level: `events/…`, `riftpipe.toml`, an old root board). */
export function projectOfPath(path: string): string | null {
  const i = path.indexOf("/");
  if (i <= 0) return null;
  const head = path.slice(0, i);
  return isValidProjectSlug(head) ? head : null;
}

type Ev = { kind: string; [field: string]: unknown };

/** The log an event was read from (`readEvents` stamps `scope`): a project slug, or "" for the
 *  tree-level log (also for an event with no string `scope`). */
export function eventProject(e: Ev): string {
  return typeof e.scope === "string" ? e.scope : "";
}

export type View = { kind: "board"; project: string } | { kind: "all" };

/** Whether `e` shows in `view`'s Activity: everything in All; in a project, its own log's events
 *  plus the tree-level auth.* events. */
export function eventInView(e: Ev, view: View): boolean {
  if (view.kind === "all") return true;
  const s = eventProject(e);
  return s === view.project || (s === "" && e.kind.startsWith("auth."));
}

/** Whether `e` may belong to a card of `project`'s history: its own log, or the tree-level log
 *  (an old root board's card events stay there after migration; card ids are random). */
export function eventInCardScope(e: Ev, project: string): boolean {
  const s = eventProject(e);
  return s === project || s === "";
}

/** The view a URL query string selects: `?p=<valid slug>` → that project, anything else → All. */
export function parseView(search: string): View {
  const p = new URLSearchParams(search).get("p");
  if (p !== null && isValidProjectSlug(p)) return { kind: "board", project: p };
  return { kind: "all" };
}

/** `search` with the view params set for `view` (other params kept): "?…" or "". The All view
 *  has no param. */
export function viewSearch(search: string, view: View): string {
  const q = new URLSearchParams(search);
  q.delete("p");
  q.delete("view");
  if (view.kind === "board") q.set("p", view.project);
  const s = q.toString();
  return s ? `?${s}` : "";
}

/** Every board's columns, by exact name, in first-seen order. */
export function unionColumns(boards: { columns: string[] }[]): string[] {
  const out: string[] = [];
  for (const b of boards) for (const c of b.columns) if (!out.includes(c)) out.push(c);
  return out;
}

/** A stable chip colour per project. */
export function projectColor(project: string): string {
  let h = 0;
  for (const ch of project) h = (Math.imul(h, 31) + ch.codePointAt(0)!) >>> 0;
  return `hsl(${h % 360} 60% 42%)`;
}

/** A card's key across boards (ids are random per board, keys are unique). */
export function cardKey(project: string, id: string): string {
  return `${project}/${id}`;
}

/** `board.md` text with its title (first non-empty `# ` heading) replaced — or prepended when it
 *  has none. Columns and any other lines are kept byte-for-byte. */
export function retitleBoardMd(text: string, title: string): string {
  const lines = text.split("\n");
  const i = lines.findIndex((l) => {
    const t = l.replace(/\s+$/, "");
    return t.startsWith("# ") && t.slice(2).trim() !== "";
  });
  if (i < 0) return `# ${title}\n\n${text}`;
  lines[i] = `# ${title}`;
  return lines.join("\n");
}

/** Columns from a comma-separated list ("Todo, Doing,Done"): trimmed, empty dropped. Throws on a
 *  duplicate or when none is left. */
export function parseColumnList(s: string): string[] {
  const cols = s.split(",").map((c) => c.trim()).filter((c) => c !== "");
  if (cols.length === 0) throw new Error("no columns given");
  const dup = cols.find((c, i) => cols.indexOf(c) !== i);
  if (dup) throw new Error(`column “${dup}” is listed twice`);
  return cols;
}
```

`src/projects.test.ts`: copy the style of `src/ticketRow.test.ts` (`import assert from
"node:assert/strict"`, `Deno.test`). Assert at least:
- **slugify:** `"Alpha Project"`→`"alpha-project"`, `"  Riftpipe!! "`→`"riftpipe"`,
  `"Café Ünïcode"`→`"cafe-unicode"`, `"***"`→`""`, `"riftpipe/kanban"`→`"riftpipe-kanban"`,
  `"x".repeat(60)` → 40 `x`.
- **isValidProjectSlug:** true for `"alpha"`, `"a"`, `"my-app2"`, `"main"`, `"all"`; false for
  `""`, `"-a"`, `"a-"`, `"A"`, `"tickets"`, `"events"`, `"a/b"`, `".x"`, 41 chars.
- **migrationSlug:** `"My Board"`→`"my-board"`, `null`→`"main"`, `"***"`→`"main"`,
  `"Tickets"`→`"main"`, `"riftpipe kanban"`→`"riftpipe-kanban"`.
- **projectPath:** `("alpha","tickets/t/card.md")`→`"alpha/tickets/t/card.md"`;
  `projectPath("", "board.md")` and `projectPath("tickets", "x")` throw.
- **projectOfPath:** `"alpha/tickets/t/card.md"`→`"alpha"`, `"tickets/t/card.md"`→`null`,
  `"board.md"`→`null`, `"events/x.jsonl"`→`null`, `"Bad/x"`→`null`, `"alpha"`→`null`.
- **eventProject:** `{kind:"card.create",scope:"a"}`→`"a"`, `{kind:"auth.claim",scope:""}`→`""`,
  `{kind:"card.create"}`→`""`, `{kind:"x",scope:7}`→`""`.
- **eventInView:**
  - all → true for `{kind:"card.move",scope:"b"}` and `{kind:"mesh.merge",scope:""}`;
  - `{kind:"auth.grant",scope:""}` in `{kind:"board",project:"a"}` → true;
  - `{kind:"card.move",scope:"b"}` in project a → false;
  - `{kind:"card.move",scope:"a"}` in project a → true;
  - `{kind:"mesh.merge",scope:""}` in project a → false.
- **eventInCardScope:** `({kind:"card.edit",scope:""}, "a")` true, `({kind:"card.edit",scope:"a"}, "a")`
  true, `({kind:"card.edit",scope:"b"}, "a")` false.
- **parseView:**
  - `""`→all; `"?view=all"`→all; `"?p=alpha"`→project alpha; `"?p=tickets"`→all;
    `"?p=Bad"`→all; `"?signal=ws%3A%2F%2Fx&p=b"`→project b.
- **viewSearch:**
  - `("?signal=ws%3A%2F%2Fx", {kind:"board",project:"a"})` → `"?signal=ws%3A%2F%2Fx&p=a"`;
  - `("?p=a", {kind:"all"})` → `""`;
  - `("?view=all&p=a&x=1", {kind:"board",project:"b"})` → `"?x=1&p=b"`.
- **unionColumns:** `[{columns:["Todo","Doing"]},{columns:["Todo","Review","Doing"]}]` → `["Todo","Doing","Review"]`.
- **projectColor:** `"alpha"`→`"hsl(38 60% 42%)"`, `"beta"`→`"hsl(232 60% 42%)"`.
- **cardKey:** `("a","tk_1")`→`"a/tk_1"`.
- **retitleBoardMd:**
  - `"# Old\n\n- Todo\n"`→`"# New\n\n- Todo\n"`;
  - `"- Todo\n"`→`"# New\n\n- Todo\n"`;
  - `"intro\n# Old  \n- A\n"`→`"intro\n# New\n- A\n"`.
- **parseColumnList:** `"Todo, Doing,Done"`→`["Todo","Doing","Done"]`, `" A ,, B "`→`["A","B"]`;
  `""` and `"A,A"` throw.

**Check:** `deno test src/` passes, with the new tests included.
**Commit:** `kanban: projects.ts — pure multi-board helpers (slugs, paths, routes, event scopes, column union)`

## Step 2: `src/tags.ts`, pure tag helpers

**Files:** new `src/tags.ts`, new `src/tags.test.ts`.

```ts
// Card tags — pure helpers (no I/O). A tag is one field of the ticket's row:
// `tag-<name> = true` in tickets/<id>/row.toml; removing a tag deletes the field. Each tag is its
// own per-field LWW register (riftpipe rows), so concurrent edits of DIFFERENT tags all survive;
// an add and a remove of the SAME tag resolve last-writer-wins.

/** The tag agents' new cards get; grooming a card = removing it. */
export const UNGROOMED = "ungroomed";
export const TAG_FIELD_PREFIX = "tag-";
export const MAX_TAG_LEN = 32;

/** User input → a tag name ("#Needs Review" → "needs-review"); may be "" (invalid). */
export function normalizeTag(raw: string): string {
  return raw.trim().replace(/^#+/, "").toLowerCase().replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+/, "").slice(0, MAX_TAG_LEN).replace(/-+$/, "");
}

export function isValidTag(t: string): boolean {
  return t.length <= MAX_TAG_LEN && /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(t);
}

/** The row field holding `tag`. */
export function tagField(tag: string): string {
  return TAG_FIELD_PREFIX + tag;
}

/** The tags in a row.toml text: every `tag-<valid> = true` line, sorted, unique. */
export function tagsFromRow(text: string): string[] {
  const out = new Set<string>();
  for (const line of text.split("\n")) {
    const i = line.indexOf("=");
    if (i < 0) continue;
    const k = line.slice(0, i).trim();
    const v = line.slice(i + 1).trim();
    if (!k.startsWith(TAG_FIELD_PREFIX) || v !== "true") continue;
    const t = k.slice(TAG_FIELD_PREFIX.length);
    if (isValidTag(t)) out.add(t);
  }
  return [...out].sort();
}

/** Normalize + validate tag inputs (throws `invalid tag “<raw>”`), unique, sorted. */
export function cleanTags(raw: string[]): string[] {
  const out = new Set<string>();
  for (const r of raw) {
    const t = normalizeTag(r);
    if (!isValidTag(t)) throw new Error(`invalid tag “${r}”`);
    out.add(t);
  }
  return [...out].sort();
}

/** Row fields for a new card's tags: `{ "tag-a": true, … }`. */
export function tagRowFields(tags: string[]): Record<string, true> {
  return Object.fromEntries(cleanTags(tags).map((t) => [tagField(t), true]));
}

/** What adding `add` and removing `remove` does to a card tagged `current`: the row patch
 *  (`true` = add, `null` = delete the field) and the tags actually added / removed (sorted).
 *  Throws if a tag is in both lists, or invalid. */
export function tagChanges(current: string[], add: string[], remove: string[]): {
  changes: Record<string, true | null>;
  added: string[];
  removed: string[];
} {
  const a = cleanTags(add);
  const r = cleanTags(remove);
  const both = a.find((t) => r.includes(t));
  if (both) throw new Error(`tag “${both}” is both added and removed`);
  const added = a.filter((t) => !current.includes(t));
  const removed = r.filter((t) => current.includes(t));
  const changes: Record<string, true | null> = {};
  for (const t of added) changes[tagField(t)] = true;
  for (const t of removed) changes[tagField(t)] = null;
  return { changes, added, removed };
}

/** A tag filter: "" = any card, "<tag>" = cards with it, "!<tag>" = cards without it. */
export function matchesTagFilter(tags: string[], filter: string): boolean {
  if (filter === "") return true;
  if (filter.startsWith("!")) return !tags.includes(filter.slice(1));
  return tags.includes(filter);
}

/** Every tag on `cards`, sorted, unique. */
export function allTags(cards: { tags: string[] }[]): string[] {
  return [...new Set(cards.flatMap((c) => c.tags))].sort();
}
```

**Tests** (`tags.test.ts`, same style):
- **normalizeTag:** `"#Needs Review"`→`"needs-review"`, `"  BUG "`→`"bug"`, `"!!!"`→`""`.
- **isValidTag:** `"p1"` true, `""`/`"-x"`/`"a_b"` false.
- **tagsFromRow:**
  `"column = \"Todo\"\ntag-bug = true\ntag-ungroomed = true\ntag-off = false\ntag-Bad = true\n"`
  → `["bug","ungroomed"]`.
- **cleanTags:** `(["Bug","bug","#p1"])` → `["bug","p1"]`; `cleanTags(["!!"])` throws.
- **tagRowFields:** `(["b","a"])` deepEqual `{"tag-a":true,"tag-b":true}`.
- **tagChanges:**
  - `(["ungroomed","bug"], ["p1","bug"], ["ungroomed","nope"])` → changes
    `{"tag-p1":true,"tag-ungroomed":null}`, added `["p1"]`, removed `["ungroomed"]`;
  - `tagChanges([], ["x"], ["x"])` throws.
- **matchesTagFilter:** `(["a"],"")` true, `(["a"],"a")` true, `(["a"],"b")` false,
  `(["a"],"!a")` false, `([],"!ungroomed")` true.
- **allTags:** `([{tags:["b"]},{tags:["a","b"]}])` → `["a","b"]`.

**Check:** `deno test src/` passes.
**Commit:** `kanban: tags.ts — tags as per-field row entries (tag-<name> = true), pure helpers`

## Step 3: history describes project/tag events, shows agent authors, knows nested event logs

**Files:** `src/history.ts`, `src/history.test.ts`, `src/ActivityPanel.tsx` (one line).

1. In `history.ts`, change `CARD_KINDS` by appending `"card.tag"` to the array.
2. Add after `deviceLabel`:
   ```ts
   /** Who an event is by: a CLI/agent event's `author` (≤40 chars), else the device's label. */
   export function eventWho(e: HistoryEvent, v: Viewer): string {
     const a = typeof e.author === "string" ? e.author.trim() : "";
     return a ? a.slice(0, 40) : deviceLabel(e.device, v);
   }
   ```
3. In `describe`, add these cases before `case "auth.claim":`:
   ```ts
   case "card.tag": {
     const list = (x: unknown): string[] => (Array.isArray(x) ? x.filter((s): s is string => typeof s === "string") : []);
     const added = list(e.added);
     const removed = list(e.removed);
     let s: string;
     if (added.length === 0 && removed.length === 1 && removed[0] === "ungroomed") s = "groomed";
     else {
       const parts: string[] = [];
       if (added.length) parts.push(`tagged ${added.map((t) => "#" + t).join(" ")}`);
       if (removed.length) parts.push(`untagged ${removed.map((t) => "#" + t).join(" ")}`);
       s = parts.join(", ") || "changed tags";
     }
     return inCard ? s : s === "groomed" ? `groomed ${T}` : `${s} on ${T}`;
   }
   case "project.create":
     return `created this board, ${q(str(e.title))}`;
   case "project.rename":
     return `renamed the board to ${q(str(e.title))}`;
   case "project.migrate":
     return `moved the old single board ${q(str(e.title))} here`;
   ```
4. Replace `affectsEventLog` with these two functions (same doc style):
   ```ts
   /** Whether `path` is an event-log file: under a tree-level `events/` or any `<dir>/events/`. */
   export function isEventLogPath(path: string): boolean {
     return path.startsWith("events/") || path.includes("/events/");
   }

   /** Whether a `riftpipe:file-changed` path can change the merged history: an event-log file, or
    *  `""` (an in-tab board switch). */
   export function affectsEventLog(path: unknown): boolean {
     return typeof path === "string" && (path === "" || isEventLogPath(path));
   }
   ```
5. In `ActivityPanel.tsx` `EventRow`, change
   `{deviceLabel(e.device, props.viewer)}` to `{eventWho(e, props.viewer)}`. Add `eventWho` to the
   import list from `"./api.ts"`; `api.ts` already does `export * from "./history.ts"`. Keep the
   `deviceLabel` import only if something still uses it, otherwise drop it.
6. Tests in `history.test.ts`:
   - Extend the existing `affectsEventLog — …` test with
     `assert.equal(affectsEventLog("alpha/events/abc.jsonl"), true);` and
     `assert.equal(affectsEventLog("alpha/tickets/tk_1/card.md"), false);`, and add
     `Deno.test("isEventLogPath", …)`: true for `"events/a.jsonl"`, `"alpha/events/a.000001.jsonl"`;
     false for `"alpha/eventsx/a.jsonl"`, `"board.md"`, `"myevents/a.jsonl"`.
   - Add a `Deno.test("describe — tags and projects", …)` using the existing `e()`/`titleOf`/`v`
     pattern from the `describe — board-wide` test:
     - `card.tag {id:"tk_1", added:["bug"], removed:[]}` → board-wide `tagged #bug on “alpha”`,
       inCard `tagged #bug`;
     - `{added:[], removed:["ungroomed"]}` → `groomed “alpha”` / `groomed`;
     - `{added:["a"], removed:["b"]}` inCard → `tagged #a, untagged #b`;
     - `project.create {title:"X"}` → `created this board, “X”`;
     - `project.rename {title:"Y"}` → `renamed the board to “Y”`;
     - `project.migrate {title:"My Board", cards: 3}` → `moved the old single board “My Board” here`;
     - `eventWho({ts:"t",device:"me",kind:"k",author:"agent-1"}, v)` → `"agent-1"`;
       without author → `"You"`;
     - `isCardEvent` true for a `card.tag` with string `id`.

**Check:** `deno test src/` passes; after `./run.sh build`, `deno check src/index.tsx` passes.
**Commit:** `kanban: history — card.tag / project.* events, an agent's author, nested events/ paths`

## Step 4: the sample board becomes a project; manifest globs for nested boards

**Files:** `projects/kanban/board/` (move files), `projects/kanban/board/riftpipe.toml`,
`docs/data-model.md` (manifest snippet only), `projects/kanban/README.md` (two command lines only).

The sample tree `projects/kanban/board/` currently has a root board (`board.md` titled
"# riftpipe kanban", `tickets/`). With no top-level board, it becomes the project
`riftpipe-kanban` (`migrationSlug("riftpipe kanban")`):
1. `cd projects/kanban/board && mkdir riftpipe-kanban && git mv board.md tickets riftpipe-kanban/`.
   `riftpipe.toml` stays at `board/` (it is tree-wide).
2. In `board/riftpipe.toml`:
   - `glob = "board.md"` → `glob = "**/board.md"`;
   - `glob = "events/*.jsonl"` → `glob = "**/events/*.jsonl"`, and its comment becomes
     `# Per-peer append-only change logs (events/<site>.jsonl, and <project>/events/<site>.jsonl).`;
   - in the `[[table]]` block add `dir = "riftpipe-kanban/tickets"` after `name = "tickets"`;
   - in the header comment, `(tickets/<id>/row.toml)` → `(<project>/tickets/<id>/row.toml)`.

   `**/` matches zero segments (`src/sync/manifest.rs` test `glob_double_star_crosses_segments`),
   so root files still match.
3. `docs/data-model.md`: in the manifest snippet make the same two glob changes.
4. `README.md` lines with `riftpipe query board tickets`: they keep working (the `[[table]]` `dir`
   points at the project). Leave them; step 24 rewrites the README sections.

**Check:** `ls projects/kanban/board` prints `riftpipe-kanban  riftpipe.toml`;
`grep -n 'glob = "\*\*/board.md"' projects/kanban/board/riftpipe.toml` prints one line;
`cargo test -q --lib manifest` (repo root) passes; and
`cargo run -q -- query projects/kanban/board tickets | head -2` prints JSON rows (the sample
tickets).
**Commit:** `kanban: sample board is a project (board/riftpipe-kanban/); manifest globs match nested boards`

## Step 5: per-dir event logs in riftpipe's web lib (`web/src/events.rs`) and the TS wrapper

Generic riftpipe change (decision 7): the event log gets a **log dir** parameter. No kanban
names, no "project" in Rust — a dir is just a top-level directory of the synced tree.

**Files:** `web/src/events.rs` (≈150 lines changed + ≈110 lines of tests), `projects/kanban/src/events.ts`,
`projects/kanban/src/api.ts` (the `window.riftpipe` object only). Nothing in `web/src/tree_sync.rs`
or `web/src/passkey.rs` changes: their `crate::events::log(...)` calls stay tree-level, and
`log_merge(&p)` / `log_delete(&p)` keep their signatures.

1. **Path helpers** (replace `log_path`, `segment_path`; add the rest next to them):
   ```rust
   /// The event-log directory of log dir `dir`: the tree-level `events` for `""`, else `<dir>/events`.
   pub(crate) fn events_dir(dir: &str) -> String {
       if dir.is_empty() { "events".into() } else { format!("{dir}/events") }
   }

   /// Whether `dir` can name a log dir: `""` (tree-level) or one path segment that isn't
   /// dot-leading (never synced) and isn't `events` (the tree-level log itself).
   pub(crate) fn valid_log_dir(dir: &str) -> bool {
       dir.is_empty() || (!dir.starts_with('.') && dir != "events" && !dir.contains('/') && !dir.contains('\\'))
   }

   /// A device's active event-log path in log dir `dir`, `[<dir>/]events/<device-id>.jsonl`.
   fn log_path(dir: &str, device: &str) -> String {
       format!("{}/{device}.jsonl", events_dir(dir))
   }

   /// Path of `device`'s immutable segment number `seq` in log dir `dir`, `[<dir>/]events/<device>.NNNNNN.jsonl`.
   pub(crate) fn segment_path(dir: &str, device: &str, seq: u32) -> String {
       format!("{}/{device}.{seq:06}.jsonl", events_dir(dir))
   }

   /// Whether `path` is an event-log file: under the tree-level `events/` or any `<dir>/events/`.
   pub(crate) fn is_event_log_path(path: &str) -> bool {
       path.starts_with("events/") || path.contains("/events/")
   }

   /// The log dir a synced `path` would be logged under: its first segment, when the path goes
   /// deeper and that segment is a non-empty [`valid_log_dir`]; else `None` (tree-level).
   pub(crate) fn path_log_dir(path: &str) -> Option<&str> {
       let (head, _) = path.split_once('/')?;
       (!head.is_empty() && valid_log_dir(head)).then_some(head)
   }
   ```
   `next_segment_seq(names, device)` keeps its signature: it is pure over the names of one
   `events` dir, and its one caller now lists `events_dir(dir)` (step 3 below). Update its doc
   comment: "`names` (entries of one log dir's `events/`)".
   Update the module doc's "Layout per device" paragraph: logs live in `events/` (tree-level) or
   `<dir>/events/` (one per top-level dir that logs), with the same segment rules in each; add a
   paragraph "**Log dirs.** `logEvent(kind, data, dir)` appends to `<dir>/events/`; the lib's own
   merge/delete events go to the owning top-level dir's log when it has one, else the tree-level
   log; auth events are tree-level. `readEvents(dir)` reads one dir's log; with no dir it merges
   all of them. Each returned event carries `scope`, the dir it was read from."
2. **Reserved field.** `const RESERVED: [&str; 4] = ["ts", "device", "kind", "scope"];` and in
   `event_line`'s doc: "Data fields named like a reserved field are dropped — an event's
   author/time/kind/scope can't be spoofed."
3. **Writer jobs.** Add
   ```rust
   /// Which log an append goes to.
   enum LogDir {
       /// This log dir (`""` = tree-level); an invalid one drops the event.
       At(String),
       /// The log of the top-level dir owning this synced path, if that dir already has an
       /// `events/` here; else the tree-level log.
       ForPath(String),
   }
   ```
   - `JobOp::Append { dir: LogDir, kind: String, data: serde_json::Value }`; the writer loop calls
     `write_one(dir, &kind, data).await`.
   - Add
     ```rust
     /// The log dir `d` resolves to now, or `None` to drop the event (an invalid dir).
     async fn resolve_log_dir(d: LogDir) -> Option<String> {
         match d {
             LogDir::At(s) => valid_log_dir(&s).then_some(s),
             LogDir::ForPath(p) => Some(match path_log_dir(&p) {
                 Some(head) if !crate::opfs::list_path(&events_dir(head)).await.is_empty() => head.to_string(),
                 _ => String::new(),
             }),
         }
     }
     ```
   - `write_one(dir: LogDir, kind: &str, data: serde_json::Value)`: first
     `let Some(dir) = resolve_log_dir(dir).await else { return };`, then
     `let path = log_path(&dir, &device);`, `next_segment_seq(&crate::opfs::list_path(&events_dir(dir.as_str())).await, &device)`,
     `segment_path(&dir, &device, seq)`. Everything else is unchanged except the ACTIVE update
     (4 below).
   - Public entry points (replace `append` / `log`, keep their names and signatures):
     ```rust
     /// Append one event to this device's tree-level log via the tab's writer queue; resolves
     /// once it has been written.
     pub async fn append(kind: &str, data: serde_json::Value) { append_in("", kind, data).await }

     /// Append one event to this device's log in log dir `dir` (`""` = tree-level); resolves once
     /// written (or dropped, for an invalid dir).
     pub async fn append_in(dir: &str, kind: &str, data: serde_json::Value) {
         let (tx, rx) = futures_channel::oneshot::channel();
         enqueue(Job { op: JobOp::Append { dir: LogDir::At(dir.into()), kind: kind.into(), data }, done: Some(tx) });
         let _ = rx.await;
     }

     /// Fire-and-forget tree-level append usable from sync contexts (queues the write).
     pub fn log(kind: &str, data: serde_json::Value) { log_in("", kind, data) }

     /// Fire-and-forget append to log dir `dir`.
     pub fn log_in(dir: &str, kind: &str, data: serde_json::Value) {
         enqueue(Job { op: JobOp::Append { dir: LogDir::At(dir.into()), kind: kind.into(), data }, done: None });
     }

     /// Fire-and-forget append to the log owning synced `path` ([`LogDir::ForPath`]).
     fn log_for_path(path: &str, kind: &str, data: serde_json::Value) {
         enqueue(Job { op: JobOp::Append { dir: LogDir::ForPath(path.into()), kind: kind.into(), data }, done: None });
     }
     ```
   - `log_merge`: `log_for_path(path, "mesh.merge", serde_json::json!({ "path": path }))`.
   - `log_delete`'s batch task: `let data = delete_log_data(&batch); let first = data["path"].as_str().unwrap_or_default().to_string(); log_for_path(&first, "mesh.delete", data);`
     (a batch is logged under its first path's dir).
   - `should_log_merge`: replace `if path.starts_with("events/")` with
     `if is_event_log_path(path)`, and its doc "never for event-log paths (`events/` at any depth —
     logging a merged log would recurse)". `log_delete`'s doc: "never for event-log paths".
4. **More than one active log.** Appends to two dirs before a flush must both be pushed.
   - `static ACTIVE: RefCell<Vec<ActiveLog>> = const { RefCell::new(Vec::new()) };`
   - In `write_one`, after the active file is written:
     ```rust
     ACTIVE.with(|a| {
         let mut a = a.borrow_mut();
         a.retain(|l| l.board == board && l.path != path);
         a.push(ActiveLog { board, path, content: planned.active, dirty: true });
     });
     ```
     (`dispatch_event(&line)` and `schedule_flush(now, kind)` stay; compute them before `path` is
     moved, or clone `path`.)
   - In `push_pending`, replace the `let active = ACTIVE.with(…)` block and its push with:
     ```rust
     let due: Vec<(String, String)> = ACTIVE.with(|a| {
         let mut a = a.borrow_mut();
         a.retain(|l| l.board == board);
         a.iter_mut()
             .filter(|l| l.dirty || force)
             .map(|l| {
                 l.dirty = false;
                 (l.path.clone(), l.content.clone())
             })
             .collect()
     });
     for (path, content) in due {
         crate::tree_sync::push(&path, content.as_bytes());
     }
     ```
     Its doc: "then every active log that changed since its last push".
5. **`push_unsynced_files(topic)`**: loop over log dirs. Replace the body after `let prefix = …;`:
   ```rust
   let Ok(root) = crate::opfs::board_root(&topic).await else { return };
   let mut dirs = vec![String::new()];
   dirs.extend(crate::opfs::list(&root).await.into_iter().filter(|n| !n.is_empty() && valid_log_dir(n)));
   for d in dirs {
       let Ok(base) = (if d.is_empty() { Ok(root.clone()) } else { crate::opfs::subdir(&root, &d, false).await }) else { continue };
       let Ok(dir) = crate::opfs::subdir(&base, "events", false).await else { continue };
       for name in crate::opfs::list(&dir).await {
           if !(name.starts_with(&prefix) && name.ends_with(".jsonl")) {
               continue;
           }
           let path = format!("{}/{name}", events_dir(&d));
           // … the existing body from `writes_settled` to the `match` (unchanged; `return` on None stays)
       }
   }
   ```
   If `subdir` or `list` take/return different types than used here (check `web/src/opfs.rs`),
   adapt the calls, not the logic; `root.clone()` works because the OPFS handle is a JS object
   (`Clone`). Update the doc: "Push this device's event files — in every log dir — on board …".
6. **wasm exports**:
   ```rust
   /// App-facing: append a semantic event to log dir `dir` (`undefined`/`""` = the tree-level
   /// log; an invalid dir drops the event). `data_json` is a JSON object string (e.g.
   /// `{"id":"tk_1","to":"Done"}`); its fields join ts/device/kind on the line.
   #[wasm_bindgen(js_name = logEvent)]
   pub async fn log_event(kind: String, data_json: String, dir: Option<String>) {
       let data = serde_json::from_str(&data_json).unwrap_or(serde_json::Value::Null);
       append_in(&dir.unwrap_or_default(), &kind, data).await;
   }
   ```
   and `read_events`:
   ```rust
   /// The log dirs present here: `""` (tree-level) plus every top-level dir with an `events/`.
   async fn log_dirs() -> Vec<String> {
       let mut out = vec![String::new()];
       for name in crate::opfs::list_path("").await {
           if !name.is_empty() && valid_log_dir(&name) && !crate::opfs::list_path(&events_dir(&name)).await.is_empty() {
               out.push(name);
           }
       }
       out
   }

   /// The time-sorted history as a JSON array string, oldest first: log dir `dir`'s
   /// `events/*.jsonl` (`""` = tree-level; an invalid dir gives `[]`), or with no dir, every log
   /// dir's merged. Each event gets `scope` = the dir it was read from.
   #[wasm_bindgen(js_name = readEvents)]
   pub async fn read_events(dir: Option<String>) -> String {
       let dirs = match dir {
           Some(d) if valid_log_dir(&d) => vec![d],
           Some(_) => Vec::new(),
           None => log_dirs().await,
       };
       let mut events: Vec<serde_json::Value> = Vec::new();
       for d in dirs {
           let base = events_dir(&d);
           for fname in crate::opfs::list_path(&base).await {
               if !fname.ends_with(".jsonl") {
                   continue;
               }
               let text = crate::opfs::read_path(&format!("{base}/{fname}")).await.unwrap_or_default();
               for mut v in parse_event_lines(&text) {
                   if let Some(m) = v.as_object_mut() {
                       m.insert("scope".into(), serde_json::json!(d));
                   }
                   events.push(v);
               }
           }
       }
       // the existing sort_by on "ts" and the to_string, unchanged
   }
   ```
   Check `projects/kanban/wasm/src/lib.rs` re-exports riftpipe-web's wasm functions (it does by
   linking the crate; no change needed). If it wraps `log_event`/`read_events` by name, pass the
   new argument through.
7. **Tests** (in the existing `mod tests`, `#[wasm_bindgen_test]` style):
   - `next_segment_seq_picks_max_plus_one`: change the last assert to
     `assert_eq!(segment_path("", "dev", 4), "events/dev.000004.jsonl");` and add
     `assert_eq!(segment_path("alpha", "dev", 4), "alpha/events/dev.000004.jsonl");`.
   - `fn log_dirs_and_paths()`: `events_dir("")=="events"`, `events_dir("alpha")=="alpha/events"`,
     `log_path("", "d")=="events/d.jsonl"`, `log_path("alpha","d")=="alpha/events/d.jsonl"`;
     `valid_log_dir` true for `""`, `"alpha"`; false for `".x"`, `"events"`, `"a/b"`;
     `path_log_dir("alpha/tickets/t/card.md")==Some("alpha")`, `path_log_dir("board.md")==None`,
     `path_log_dir("events/x.jsonl")==None`, `path_log_dir(".legacy-root/x")==None`;
     `is_event_log_path` true for `"events/a.jsonl"`, `"alpha/events/a.jsonl"`, false for
     `"alpha/tickets/a.md"`.
   - `should_log_merge_coalesces`: add `assert!(!should_log_merge(&mut last, "alpha/events/a.jsonl", 0.0, 10_000.0));`.
   - `event_line_keeps_reserved_fields`: add `"scope":"evil"` to the data and
     `assert!(v.get("scope").is_none());`.
   - `async fn append_in_writes_the_dirs_log_and_read_events_stamps_scope()`:
     ```rust
     let topic = riftpipe_core::crypto::generate_secret();
     crate::opfs::set_active_board(topic);
     append("auth.test", serde_json::json!({})).await;
     append_in("alpha", "card.create", serde_json::json!({ "id": "tk_a" })).await;
     append_in("../x", "card.create", serde_json::json!({ "id": "tk_bad" })).await; // dropped
     let dev = device_hex();
     assert!(crate::opfs::read_path(&log_path("alpha", &dev)).await.unwrap().contains("tk_a"));
     let alpha: Vec<serde_json::Value> = serde_json::from_str(&read_events(Some("alpha".into())).await).unwrap();
     assert_eq!(alpha.len(), 1);
     assert_eq!(alpha[0]["scope"], "alpha");
     let all: Vec<serde_json::Value> = serde_json::from_str(&read_events(None).await).unwrap();
     assert!(all.iter().any(|e| e["kind"] == "auth.test" && e["scope"] == ""));
     assert!(all.iter().any(|e| e["id"] == "tk_a" && e["scope"] == "alpha"));
     assert!(!all.iter().any(|e| e["id"] == "tk_bad"));
     assert_eq!(read_events(Some("../x".into())).await, "[]");
     ```
   - `async fn merge_logs_go_to_the_owning_dirs_log()`: fresh topic as above;
     `append_in("alpha", "x", json!({})).await;` (creates `alpha/events/`);
     `log_merge("alpha/tickets/t/card.md"); log_merge("beta/tickets/t/card.md");`
     then `append("flush", json!({})).await;` (the queue is FIFO, so both merges are written);
     assert `read_events(Some("alpha"))` has a `mesh.merge` with `path == "alpha/tickets/t/card.md"`
     and `read_events(Some(""))` has a `mesh.merge` with `path == "beta/tickets/t/card.md"` (beta
     has no log yet).
   - `async fn two_dirty_logs_both_push()`: fresh topic; `append("a", json!({})).await;
     append_in("alpha", "b", json!({})).await;` then assert
     `ACTIVE.with(|a| a.borrow().iter().filter(|l| l.dirty).count()) == 2`, then
     `push_pending(false).await;` and assert no entry is dirty.
   - `flush_timer_woken_before_due_still_pushes`: replace the `ACTIVE.with(… = Some(ActiveLog {…}))`
     line with `ACTIVE.with(|a| *a.borrow_mut() = vec![ActiveLog { board: topic, path, content: "x\n".into(), dirty: true }]);`
     and the last assert with
     `assert_eq!(ACTIVE.with(|a| a.borrow().iter().map(|l| l.dirty).collect::<Vec<_>>()), vec![false], "the active log was pushed");`.
   - `push_unsynced_pushes_event_lines_the_session_lacks`: also
     `append_in("alpha", "card.create", serde_json::json!({ "id": "tk_unsynced_a" })).await;`
     right after the first append; read `let apath = log_path("alpha", &device_hex());` and its
     text the same way; after `push_unsynced(topic).await`, also assert
     `try_held_disk(topic, &apath) == Some(Some(blake3 hash of its text))` (before `clear_active()`).
8. **`projects/kanban/src/events.ts`**:
   ```ts
   /** Append a semantic event to this device's synced log — in `project`'s log
    *  (`<project>/events/`), or the tree-level log when `project` is omitted. */
   export async function logEvent(kind: string, data: Record<string, unknown> = {}, project?: string): Promise<void> {
     await ready();
     await wasmLogEvent(kind, JSON.stringify(data), project);
   }

   /** The merged, time-sorted history across all peers: `project`'s log (`""` = tree-level), or
    *  every log when omitted. Each event carries `scope` (the log it came from). */
   export async function readEvents(project?: string): Promise<RiftEvent[]> {
     await ready();
     return JSON.parse(await wasmReadEvents(project));
   }
   ```
   If the regenerated `wasm/pkg/kanban_wasm.d.ts` types the new parameter as `string | null`
   rather than optional, pass `project ?? null`.
9. **`api.ts`** `window.riftpipe` object: `readEvents: (project?: string) => readEvents(project),`
   and `logEvent: (kind: string, data: Record<string, unknown> = {}, project?: string) => logEvent(kind, data, project),`.
   Update the comment line `//   riftpipe.logEvent(kind, data)` to
   `//   riftpipe.logEvent(kind, data, project?) → append an event to a project's (or the tree-level) log`.

**Check:**
- `bash web/test-headless.sh events::` (repo root) passes, including the new tests;
- `cd projects/kanban && ./run.sh build && deno check src/index.tsx` passes;
- `deno test src/` passes;
- `bash e2e/run-history.sh` (from `projects/kanban`) ends `== exit: 0 ==` (no caller passes a dir
  yet, so behaviour is unchanged).

**Commit:** `web: event logs per dir — logEvent/readEvents take a log dir, merges/deletes go to the owning dir's log, scope on read`

## Step 6: `src/eventLog.ts`, a TS port of the event-log append rules (for the CLI)

**Files:** new `src/eventLog.ts`, new `src/eventLog.test.ts`.

Port from `web/src/events.rs` (`plan_append`, `next_segment_seq`, `segment_path`, `log_path`,
`events_dir`, `event_line`, `SEGMENT_MAX_BYTES`) — the per-dir version step 5 describes; this step
does not depend on step 5 being merged. No imports.

```ts
// The riftpipe event-log file rules, ported from web/src/events.rs so a non-browser writer (the
// riftboard CLI) appends lines the browser's readEvents merges: one writer per file
// `[<dir>/]events/<device>.jsonl`; past 16 KiB the active file is frozen into
// `[<dir>/]events/<device>.NNNNNN.jsonl`. dir "" = the tree-level log, else a project's.
export const SEGMENT_MAX_BYTES = 16 * 1024;
const RESERVED = ["ts", "device", "kind", "scope"];

export function eventsDir(dir: string): string { return dir === "" ? "events" : `${dir}/events`; }
export function logPath(dir: string, device: string): string { return `${eventsDir(dir)}/${device}.jsonl`; }
export function segmentPath(dir: string, device: string, seq: number): string {
  return `${eventsDir(dir)}/${device}.${String(seq).padStart(6, "0")}.jsonl`;
}
/** One past the highest `<device>.<n>.jsonl` among `names` (entries of one events/ dir), or 1. */
export function nextSegmentSeq(names: string[], device: string): number {
  let max = 0;
  for (const n of names) {
    if (!n.startsWith(device + ".") || !n.endsWith(".jsonl")) continue;
    const mid = n.slice(device.length + 1, -".jsonl".length);
    if (/^\d+$/.test(mid)) max = Math.max(max, parseInt(mid, 10));
  }
  return max + 1;
}
/** Appending `line` to `active` under a `max`-byte cap (byte length, UTF-8): see plan_append. */
export function planAppend(active: string, line: string, max = SEGMENT_MAX_BYTES): { archive: string | null; active: string } {
  let cur = active;
  if (cur !== "" && !cur.endsWith("\n")) cur += "\n";
  const bytes = (s: string) => new TextEncoder().encode(s).length;
  if (cur !== "" && bytes(cur) + bytes(line) + 1 > max) return { archive: cur, active: `${line}\n` };
  return { archive: null, active: `${cur}${line}\n` };
}
/** One event line `{ts, device, kind, …data}`; data fields named ts/device/kind/scope are dropped. */
export function eventLine(ts: string, device: string, kind: string, data: Record<string, unknown>): string {
  const obj: Record<string, unknown> = { ts, device, kind };
  for (const [k, v] of Object.entries(data)) if (!RESERVED.includes(k)) obj[k] = v;
  return JSON.stringify(obj);
}
```

**Tests:**
- `planAppend("", "a", 10)` → `{archive:null, active:"a\n"}`;
- `planAppend("x", "a", 10)` → active `"x\na\n"`;
- `planAppend("12345678\n", "abc", 10)` → archive `"12345678\n"`, active `"abc\n"`;
- an empty active never rotates: `planAppend("", "x".repeat(20), 10).archive === null`;
- `nextSegmentSeq(["d.jsonl","d.000002.jsonl","d.000010.jsonl","e.000099.jsonl","d.x.jsonl"],"d")`
  === 11, and `nextSegmentSeq([], "d")` === 1;
- `segmentPath("", "d", 3)` === `"events/d.000003.jsonl"`, `segmentPath("alpha", "d", 3)` ===
  `"alpha/events/d.000003.jsonl"`, `logPath("alpha", "d")` === `"alpha/events/d.jsonl"`;
- `eventLine("t","d","k",{id:"x",ts:"evil",kind:"evil",scope:"evil"})` parses to
  `{ts:"t",device:"d",kind:"k",id:"x"}`.

**Check:** `deno test src/` passes.
**Commit:** `kanban: eventLog.ts — the per-dir event-log file rules in TS (for non-browser writers)`

## Step 7: split `board.ts` into boardFormat / boardCore / browser wiring (no behaviour change)

**Files:** new `src/boardFormat.ts`, new `src/boardCore.ts`, new `src/memFs.ts`, new
`src/boardCore.test.ts`; rewrite `src/board.ts`.

1. **`src/boardFormat.ts`** (no imports). Move out of `board.ts`, unchanged and exported:
   - interfaces `Card`, `Comment`, `Board`, `Attachment`, `CardDetail`;
   - `DEFAULT_COLUMNS` (now `export const`);
   - `firstHeading`, `parseBoardMd`, `boardMd`, `splitCardMd`, `cardMd`, `parseMeta`, the private
     `unquote`, `cardFromFiles`, `sanitizeAuthor`, `parseCommentName`, `isoNow`, `sanitizeFileName`.

   Keep their doc comments. The header comment is the layout comment from the top of `board.ts`.
2. **`src/boardCore.ts`**, the ops over injected deps. Imports:
   - from `./boardFormat.ts`: everything needed;
   - `attachmentTooLarge` from `./attachments.ts` (check that file has no wasm import; it doesn't);
   - `Table`, `parseRow`, `type FileApi` from `../../../npm/src/rows.ts`;
   - `TICKETS`, `structuralChanges` from `./ticketRow.ts`;
   - `createEditSettler`, `EDIT_SETTLE_MS` from `./editSettle.ts`.

   Define:
   ```ts
   export interface BoardFs extends FileApi {
     readBytes(p: string): Promise<Uint8Array | null>;
     writeBytes(p: string, data: Uint8Array): Promise<boolean>;
     isDeleted(p: string): Promise<boolean>;
     isFile(p: string): Promise<boolean>;
   }
   export interface BoardDeps {
     fs: BoardFs;
     logEvent(kind: string, data: Record<string, unknown>): Promise<void>;
     /** The board (synced tree) writes land on; a pending card.edit typed on another is dropped. */
     boardId(): string;
   }
   export function createBoard(deps: BoardDeps) { … return { getBoard, getCard, getCardDetail, addCard, patchCard, flushPendingEdits, addComment, deleteCard, cleanLeftovers, listAttachments, addAttachment, readAttachment, deleteAttachment, deleteComment }; }
   export type BoardApi = ReturnType<typeof createBoard>;
   ```
   Inside `createBoard`, paste the bodies of every op and private helper from `board.ts`:
   `metaText`, `migrateLegacyMeta`, `newId`, `ensureSeed`, `readCard`, `readCardIfPresent`,
   `allCards`, `getBoard`, `getCard`, `getCardDetail`, `readComments`, `addCard`, `editSettler`,
   `flushPendingEdits`, `patchCard`, `addComment`, `filesUnder`, `deleteCard`, `cleanLeftovers`,
   `listAttachments`, `addAttachment`, `readAttachment`, `deleteAttachment`, `deleteComment`.
   Replace every bare `read`/`write`/`list`/`remove`/`isDeleted`/`isFile`/`readBytes`/`writeBytes`
   call with `fs.read` etc., where `const fs = deps.fs`. Replace `logEvent(` with
   `deps.logEvent(`. Build the table as `new Table(fs, TICKETS)`. Use `board: deps.boardId` in the
   settler. `ensureSeed` keeps today's behaviour (step 8 replaces it). Do **not** register
   `pagehide` listeners here.
3. **`src/board.ts`** becomes:
   ```ts
   // The kanban domain model, wired to the browser: boardCore.ts's ops over the synced OPFS tree
   // (fs.ts) and the lib's event log (events.ts). Pure format helpers live in boardFormat.ts;
   // the riftboard CLI runs the same boardCore over a local dir.
   import { read, readBytes, write, writeBytes, list, remove, isDeleted, isFile, boardId } from "./fs.ts";
   import { logEvent } from "./events.ts";
   import { createBoard } from "./boardCore.ts";
   export * from "./boardFormat.ts";
   export { TICKETS } from "./ticketRow.ts";
   export { EDIT_SETTLE_MS } from "./editSettle.ts";
   export type { BoardApi, BoardDeps, BoardFs } from "./boardCore.ts";

   const api = createBoard({
     fs: { read, write, remove, list, isDeleted, isFile, readBytes, writeBytes },
     logEvent,
     boardId,
   });
   export const {
     getBoard, getCard, getCardDetail, addCard, patchCard, flushPendingEdits, addComment, deleteCard,
     cleanLeftovers, listAttachments, addAttachment, readAttachment, deleteAttachment, deleteComment,
   } = api;

   if (typeof window !== "undefined") {
     window.addEventListener("pagehide", () => void flushPendingEdits());
     document.addEventListener("visibilitychange", () => {
       if (document.visibilityState === "hidden") void flushPendingEdits();
     });
   }
   ```
   Callers keep importing from `./board.ts` / `./api.ts`, so nothing else changes. `Sketch.tsx`
   imports `addAttachment, isoNow` from `./board.ts`; both are still exported.
4. **`src/memFs.ts`**, an in-memory `BoardFs` for tests:
   ```ts
   import type { BoardFs } from "./boardCore.ts";
   /** An in-memory BoardFs (tests): files by path; `deleted` = paths removed (tombstones). */
   export function memFs(initial: Record<string, string> = {}): BoardFs & { files: Map<string, string | Uint8Array>; deleted: Set<string> } {
     const files = new Map<string, string | Uint8Array>(Object.entries(initial));
     const deleted = new Set<string>();
     return {
       files, deleted,
       read: async (p) => { const v = files.get(p); return typeof v === "string" ? v : null; },
       write: async (p, c) => { files.set(p, c); deleted.delete(p); },
       readBytes: async (p) => { const v = files.get(p); return v === undefined ? null : typeof v === "string" ? new TextEncoder().encode(v) : v; },
       writeBytes: async (p, d) => { files.set(p, d); deleted.delete(p); return true; },
       remove: async (p) => { const had = files.delete(p); if (had) deleted.add(p); return had; },
       isDeleted: async (p) => deleted.has(p),
       isFile: async (p) => files.has(p),
       list: async (dir) => {
         const pre = dir === "" ? "" : dir + "/";
         const names = new Set<string>();
         for (const k of files.keys()) if (k.startsWith(pre)) names.add(k.slice(pre.length).split("/")[0]);
         return [...names].sort();
       },
     };
   }
   ```
5. **`src/boardCore.test.ts`**. A helper:
   `const mk = (init = {}) => { const fs = memFs(init); const events: {kind:string;data:Record<string,unknown>}[] = []; const b = createBoard({ fs, boardId: () => "b1", logEvent: async (kind, data) => { events.push({ kind, data }); } }); return { fs, events, b }; }`.
   Tests:
   - `getBoard()` → `fs.files.get("board.md") === "# My Board\n\n- Todo\n- Doing\n- Done\n"`,
     columns `["Todo","Doing","Done"]`.
   - `addCard("Todo","x")` → `tickets/<id>/card.md` === `"# x\n"`, and `row.toml` ===
     `'column = "Todo"\ndone = false\nposition = 0\n'`. A second add in Todo gets position 1.
     Events: `card.create` with `{id, column:"Todo", title:"x"}`.
   - `patchCard(id, {column:"Doing"})` → row.toml has `column = "Doing"`, the other lines are
     unchanged, card.md is untouched, and a `card.move` event `{id, from:"Todo", to:"Doing"}` is
     logged.
   - `patchCard(id, {title:"y"})` then `await b.flushPendingEdits()` → card.md `"# y\n"`, one
     `card.edit` event `{id, field:"title", value:"y"}`.
   - `addComment(id, " hi ", "Agent 7")` writes `tickets/<id>/comments/<ts>__agent-7.md` with
     content `"hi"`.
   - `deleteCard(id)` removes card.md and row.toml (`fs.files` has no key under `tickets/<id>/`).

**Check:** `deno test src/` passes. `deno check src/index.tsx` passes. The E2E regression set
passes (crud-smoke, history, quarantine, wal-votes, sketch, delete-sync).
**Commit:** `kanban: split board.ts — pure boardFormat, platform-neutral boardCore(createBoard), browser wiring`

## Step 8: every board op takes a project; project ops; no root board (transitional "my-board" boot)

Depends on steps 1, 3, 5 and 7. After this step no code reads or writes a root board. The web app
opens one project, `my-board`, and creates it when it's missing and the board is writable. That
boot is temporary and step 12 replaces it with the routes and first-project form. Old root boards
aren't migrated until step 9, so until then this branch doesn't show them.

**Files:** `src/boardCore.ts`, `src/boardFormat.ts`, `src/board.ts`, `src/boardCore.test.ts`,
`src/canvas.ts`, `src/canvas.test.ts`, `src/votes.ts`, `src/votes.test.ts`, `src/api.ts`,
`src/events.ts`, `src/App.tsx`, `src/CardDetail.tsx`, `src/Sketch.tsx`.

1. **`boardFormat.ts`**: add
   ```ts
   export interface ProjectInfo { slug: string; title: string }
   export interface ProjectBoard extends Board { project: string }
   ```
2. **`boardCore.ts` deps.** Import `isValidProjectSlug`, `projectPath`, `retitleBoardMd`,
   `RESERVED_PROJECT_NAMES` from `./projects.ts`.
   ```ts
   export interface BoardDeps {
     fs: BoardFs;
     /** Append an event to `project`'s log (`""` = the tree-level log). */
     logEvent(kind: string, data: Record<string, unknown>, project: string): Promise<void>;
     /** The board (synced tree) writes land on; a pending card.edit typed on another is dropped. */
     boardId(): string;
   }
   ```
3. **`boardCore.ts` ops take a project.**
   - Replace the single table with:
     ```ts
     const tables = new Map<string, Table>();
     /** `project`'s tickets table (`<project>/tickets/<id>/row.toml`). */
     const ticketsOf = (project: string): Table => {
       let t = tables.get(project);
       if (!t) {
         t = new Table(fs, { ...TICKETS, dir: projectPath(project, "tickets") });
         tables.set(project, t);
       }
       return t;
     };
     const tp = (project: string, id: string, rel?: string) => projectPath(project, rel ? `tickets/${id}/${rel}` : `tickets/${id}`);
     ```
   - Rename `ensureSeed()` to `boardText(project)`:
     ```ts
     /** `project`'s board.md text, or (absent — not created, or still syncing) the default board
      *  titled by its slug. Never writes: only createProject writes a board.md. */
     const boardText = async (project: string): Promise<string> =>
       (await fs.read(projectPath(project, "board.md"))) ?? boardMd(project, DEFAULT_COLUMNS);
     ```
   - Give every op and helper a first parameter `project: string`:
     - `metaText(project,id)`, `migrateLegacyMeta(project,id)`;
     - `readCard(project,id,defaultCol)`, `readCardIfPresent(project,id,defaultCol)`, `allCards(project,columns)`;
     - `getBoard(project)`, `getCard(project,id)`, `getCardDetail(project,id)`, `readComments(project,id)`;
     - `addCard(project,column,title)`, `patchCard(project,id,patch)`, `addComment(project,id,text,author?)`;
     - `deleteCard(project,id)`, `cleanLeftovers(project,id)`, `listAttachments(project,id)`;
     - `addAttachment(project,id,name,bytes)`, `deleteAttachment(project,id,name)`, `deleteComment(project,id,commentId)`.

     `readAttachment(path)` and `filesUnder(dir)` keep their signatures because they take full
     paths. Every literal path changes like this:
     - `` `tickets/${id}/card.md` `` → `tp(project,id,"card.md")`;
     - `` `tickets/${id}/meta.toml` `` → `tp(project,id,"meta.toml")`;
     - `"tickets"` in `allCards` → `projectPath(project,"tickets")`;
     - `` `tickets/${id}/comments…` `` / `attachments` → via `tp`;
     - `ensureSeed()` → `boardText(project)`;
     - `tickets.` → `ticketsOf(project).`.
   - Every `deps.logEvent(kind, data)` becomes `deps.logEvent(kind, data, project)`. No event
     data gets a `project` field (the log it lands in says which project).
   - Edit settlers become one per project:
     ```ts
     const settlers = new Map<string, ReturnType<typeof createEditSettler>>();
     const settlerOf = (project: string) => {
       let s = settlers.get(project);
       if (!s) {
         s = createEditSettler({ settleMs: EDIT_SETTLE_MS, board: deps.boardId, log: (data) => deps.logEvent("card.edit", data, project) });
         settlers.set(project, s);
       }
       return s;
     };
     const flushPendingEdits = async (): Promise<void> => { for (const s of settlers.values()) await s.flush(); };
     ```
     `patchCard` uses `settlerOf(project).queue(...)`.
4. **`boardCore.ts` project ops** (add, and include in the returned object):
   ```ts
   /** The projects in this tree: every `<slug>/` holding a board.md, by slug. */
   const listProjects = async (): Promise<ProjectInfo[]> => {
     const out: ProjectInfo[] = [];
     for (const slug of (await fs.list("")).filter(isValidProjectSlug).sort()) {
       const text = await fs.read(projectPath(slug, "board.md"));
       if (text !== null) out.push({ slug, title: parseBoardMd(text).title });
     }
     return out;
   };
   /** Create project `slug` (`<slug>/board.md`, titled `title` — the slug when blank — with
    *  `columns`). Throws on an invalid slug, a bad column list, or an existing project. */
   const createProject = async (slug: string, title: string, columns: string[] = DEFAULT_COLUMNS): Promise<string> => {
     if (!isValidProjectSlug(slug)) {
       throw new Error(`“${slug}” can't be a project name — use a-z, 0-9 and inner dashes, at most 40 (not ${RESERVED_PROJECT_NAMES.join(" or ")})`);
     }
     const cols = columns.map((c) => c.trim());
     if (cols.length === 0 || cols.some((c) => c === "" || c.includes("\n"))) throw new Error("a project needs at least one non-empty column");
     if (new Set(cols).size !== cols.length) throw new Error("a column is listed twice");
     const path = projectPath(slug, "board.md");
     if ((await fs.read(path)) !== null) throw new Error(`a project “${slug}” already exists`);
     const t = title.trim() || slug;
     await fs.write(path, boardMd(t, cols));
     await deps.logEvent("project.create", { title: t, columns: cols }, slug);
     return slug;
   };
   /** Change a project's display title (its board.md `# ` line); the slug never changes. */
   const renameProject = async (project: string, title: string): Promise<void> => {
     const clean = title.trim();
     if (!clean) return;
     const path = projectPath(project, "board.md");
     const text = await fs.read(path);
     if (text === null) throw new Error(`no project “${project}” here`);
     await fs.write(path, retitleBoardMd(text, clean));
     await deps.logEvent("project.rename", { title: clean }, project);
   };
   /** Every board in `projects`, loaded. */
   const getAllBoards = async (projects: ProjectInfo[]): Promise<ProjectBoard[]> => {
     const out: ProjectBoard[] = [];
     for (const p of projects) out.push({ project: p.slug, ...(await getBoard(p.slug)) });
     return out;
   };
   ```
5. **`board.ts`**: pass `logEvent: (kind, data, project) => logEvent(kind, data, project || undefined)`
   to `createBoard` (`events.ts`' `logEvent` takes `(kind, data, project?)` since step 5;
   `""` → `undefined` = the tree-level log). Add
   `listProjects, createProject, renameProject, getAllBoards` to the destructured exports.
6. **`canvas.ts`**: import `projectPath` from `./projects.ts`.
   - `canvasDir(project: string, cardId: string)` returns `projectPath(project, `tickets/${cardId}/canvas`)`.
   - `canvasPath(project: string, cardId: string, writer: string)`.
   - `isCanvasPath` regex becomes `/^[a-z0-9-]+\/tickets\/[^/]+\/canvas\/[^/]+\.md$/`.
   - Update the header comment's path to `<project>/tickets/<id>/canvas/<writer>.md`.
   - `canvas.test.ts`: change the three existing `isCanvasPath("tickets/…")` asserts to use
     `"alpha/tickets/…"` (same expectations), add `assert.ok(!isCanvasPath("tickets/tk_1/canvas/w.md"))`,
     `assert.ok(!isCanvasPath("a/b/tickets/tk_1/canvas/w.md"))`, and
     `assert.equal(canvasPath("alpha","tk_1","w1"), "alpha/tickets/tk_1/canvas/w1.md")` (import
     `canvasPath`). Update any other test in the file that calls `canvasDir`/`canvasPath` with the
     new first argument `"alpha"`.
7. **`votes.ts`**: `import { projectPath } from "./projects.ts";` and add
   `export function votesPath(project: string): string { return projectPath(project, VOTES_PATH); }`.
   Change `VOTES_PATH`'s doc to "A board's vote log, relative to its project dir." Test:
   `votesPath("a")==="a/votes.wal"`.
8. **`api.ts`**:
   - Add `export * from "./projects.ts";` and `export * from "./tags.ts";` after
     `export * from "./board.ts";` (no name clashes).
   - Import `votesPath` and add it to the `export { VOTES_PATH, … }` list.
   - `readVotes(project: string)` uses `walEntries(votesPath(project))`.
   - `vote(project: string, cardId: string)` uses `walAppend(votesPath(project), …)`.
9. **`events.ts`**: in `install()`, the `watchSiblings` filter becomes
   `if (typeof path === "string" && isEventLogPath(path)) notifyAll();` (import `isEventLogPath`
   from `./history.ts`).
10. **`Sketch.tsx`**:
    - `type OwnLog` gains `project: string`.
    - `ownLog(project: string, card: string)`, keyed by `cardKey(project, card)` (import `cardKey`
      from `./projects.ts`), creating `{ project, card, … }`.
    - `pumpWrites` writes `canvasPath(log.project, log.card, PAGE_WRITER)`.
    - `Sketch(props: { project: string; cardId: string })`: `ownLog(props.project, props.cardId)`
      in both places.
    - `reread(path, card)` → `reread(path, key)`, where the caller passes
      `cardKey(props.project, props.cardId)`, and the stale check becomes
      `cardKey(props.project, props.cardId) !== key`.
    - In the load effect read `const project = props.project;`; use `canvasDir(project, id)` /
      `canvasPath(project, id, PAGE_WRITER)`; the stale check becomes
      `props.cardId !== id || props.project !== project`.
    - The watch handler uses `canvasDir(props.project, card)` / `canvasPath(props.project, card, PAGE_WRITER)`.
    - `addAttachment(props.project, props.cardId, …)`.
11. **`CardDetail.tsx`**:
    - Add a prop `project: string` to `CardDetail` and to `AttachmentView`.
    - Pass `props.project` as the first arg to: getCardDetail, patchCard (3 calls), deleteCard,
      addComment, addAttachment, deleteAttachment, deleteComment.
    - `<AttachmentView project={props.project} …>`, `<Sketch project={props.project} cardId={props.id} />`.
12. **`App.tsx`** (transitional boot):
    - Import `listProjects`, `createProject`, `isEventLogPath` from `./api.ts`.
    - At module level above `App`:
      `// Until step 12 (routes + first-project form): the one project this page shows.`
      `const BOOT_PROJECT = "my-board";`
    - Inside `App`, after `readOnly` is defined:
      ```ts
      /** Create BOOT_PROJECT when it's missing and this board is writable (replaced in step 12). */
      const bootProject = async () => {
        if (readOnly()) return;
        if ((await listProjects()).some((p) => p.slug === BOOT_PROJECT)) return;
        try { await createProject(BOOT_PROJECT, "My Board"); } catch { /* another tab created it */ }
      };
      ```
      and make `await bootProject();` the first statement inside `refresh`'s `try`.
    - Pass `BOOT_PROJECT` as the project in: `getBoard()`, `readVotes()`, `patchCard` in
      `toggleDone`/`moveToColumn`, `cleanLeftovers(id)`, `vote(card.id)`, `addCard(props.col, title)`
      in `AddCard`, and `<CardDetail project={BOOT_PROJECT} …>`.
    - The board `watch` filter: `if (path.startsWith("events/") || isCanvasPath(path)) return;`
      becomes `if (isEventLogPath(path) || isCanvasPath(path)) return;`.
13. **`boardCore.test.ts`**: rewrite the `mk` helper as
    `const mk = (init = {}) => { const fs = memFs(init); const events: {kind:string;data:Record<string,unknown>;project:string}[] = []; const b = createBoard({ fs, boardId: () => "b1", logEvent: async (kind, data, project) => { events.push({ kind, data, project }); } }); return { fs, events, b }; }`.
    Every existing test first runs `await b.createProject("alpha", "Alpha")` and uses project
    `"alpha"` (paths `alpha/tickets/…`); expectations are otherwise unchanged. Replace the `getBoard()` seed test
    with:
    - `getBoard("alpha")` on an empty fs → title `"alpha"`, columns `["Todo","Doing","Done"]`, and
      `fs.files.size === 0` (nothing written);
    - `createProject("alpha", "Alpha App")` → `"alpha"`, `alpha/board.md` ===
      `"# Alpha App\n\n- Todo\n- Doing\n- Done\n"`, one event
      `{kind:"project.create", data:{title:"Alpha App", columns:["Todo","Doing","Done"]}, project:"alpha"}`;
    - `createProject("beta", "", ["Backlog", " Now "])` → `beta/board.md` === `"# beta\n\n- Backlog\n- Now\n"`;
    - a second `createProject("alpha", "x")` rejects with /already exists/; `createProject("Tickets","x")`,
      `createProject("tickets","x")`, `createProject("a","x",[])`, `createProject("a","x",["A","A"])` reject;
    - `listProjects()` → `[{slug:"alpha",title:"Alpha App"},{slug:"beta",title:"beta"}]`; a dir
      `zed/` with only `zed/tickets/x/card.md` and a root `board.md` are not listed;
    - `renameProject("alpha","Renamed")` → board.md `"# Renamed\n\n- Todo\n- Doing\n- Done\n"`,
      event `{kind:"project.rename", data:{title:"Renamed"}, project:"alpha"}`; `renameProject("nope","x")` rejects;
    - `getAllBoards(await listProjects())` returns two boards with `project` set;
    - `addCard("alpha","Todo","a")` writes `alpha/tickets/<id>/card.md`; its `card.create` event
      has `project:"alpha"` (the logger argument) and its `data` has no `project` key.

**Check:** `deno test src/` and `deno check src/index.tsx` pass; `bash e2e/run-crud-smoke.sh` and
`bash e2e/run-sketch.sh` end `== exit: 0 ==`. The other four regression e2es read root paths and
are fixed in step 9 (don't run them here).
**Commit:** `kanban: every board is a project — ops take <slug>, list/create/rename projects, no root board`

## Step 9: migrate an old root board into a project; the regression e2es use project paths

Depends on step 8. **Files:** `src/boardCore.ts`, `src/board.ts`, `src/boardCore.test.ts`,
`src/App.tsx`, `e2e/quarantine.mjs`, `e2e/delete-sync.mjs`, `e2e/wal-votes.mjs`.

1. **`boardCore.ts`**:
   - `BoardDeps` gains an optional member:
     ```ts
     /** Carry an old root board's votes (`from`, a .wal log) over to `to` — only when `to` has no
      *  entries yet. The browser implements it; the CLI leaves it out (root votes stay put). */
     migrateVotes?(from: string, to: string): Promise<void>;
     ```
   - Import `migrationSlug` from `./projects.ts`, `isValidId` from `../../../npm/src/rows.ts`, and
     `VOTES_PATH` from `./votes.ts` (pure; it imports only `./projects.ts`).
   - Add and return:
     ```ts
     /** Move an old single board at the tree root (board.md and/or tickets/) into a project
      *  (decision 2): idempotent, never overwrites a project file, root board.md removed last.
      *  Resolves to the project and the number of tickets moved, or null with nothing to move. */
     const migrateRootBoard = async (): Promise<{ slug: string; cards: number } | null> => {
       const rootText = await fs.read("board.md");
       const ids = (await fs.list("tickets")).filter((n) => !n.startsWith(".") && isValidId(n));
       if (rootText === null && ids.length === 0) return null;
       const title = rootText === null ? null : firstHeading(rootText);
       const slug = migrationSlug(title);
       const target = projectPath(slug, "board.md");
       if ((await fs.read(target)) === null) {
         const keep = rootText !== null && parseBoardMd(rootText).columns.length > 0;
         await fs.write(target, keep ? rootText! : boardMd(title ?? "Main", DEFAULT_COLUMNS));
       }
       const rootTickets = new Table(fs, TICKETS);
       // row.toml first and card.md last, so no peer renders a moved card before its row.
       const rank = (p: string) => (p.endsWith("/row.toml") ? 0 : p.endsWith("/card.md") ? 2 : 1);
       for (const id of ids) {
         const files = (await filesUnder(`tickets/${id}`)).sort((a, b) => rank(a) - rank(b) || a.localeCompare(b));
         for (const src of files) {
           const dst = projectPath(slug, src);
           if (await fs.isFile(dst)) continue;
           const bytes = await fs.readBytes(src);
           if (bytes !== null) await fs.writeBytes(dst, bytes);
         }
         await rootTickets.delete(id); // card.md first, row.toml last (like deleteCard)
       }
       tables.delete(slug); // its row cache predates the moved rows
       if (deps.migrateVotes) await deps.migrateVotes(VOTES_PATH, projectPath(slug, VOTES_PATH));
       if (rootText !== null) await fs.remove("board.md");
       await deps.logEvent("project.migrate", { title: title ?? slug, cards: ids.length }, slug);
       return { slug, cards: ids.length };
     };
     ```
     If `isValidId` isn't exported from `rows.ts`, export it there (one word; it is a plain
     function at line ~53).
2. **`board.ts`**: import `walAppend`, `walEntries` from `./fs.ts`; pass to `createBoard`:
   ```ts
   migrateVotes: async (from, to) => {
     if ((await walEntries(to)).length > 0) return; // already carried over (or voted on since)
     for (const e of await walEntries(from)) await walAppend(to, e.payload);
   },
   ```
   and add `migrateRootBoard` to the destructured exports.
3. **`App.tsx`**:
   - Import `migrateRootBoard` from `./api.ts`.
   - Above `refresh`:
     ```ts
     // An old single board at the tree root moves into a project (one run at a time per tab; it
     // is idempotent, so a run triggered by its own writes is a no-op).
     let migrating: Promise<unknown> | null = null;
     const migrate = () =>
       (migrating ??= migrateRootBoard().catch(() => null).finally(() => { migrating = null; }));
     // Root files can arrive one by one (a quarantine restore, an old-version peer syncing), and
     // a run that sees tickets/ before board.md would pick the fallback slug: migrate 1 s after
     // the last root-board change instead.
     let migrateTimer: ReturnType<typeof setTimeout> | null = null;
     const scheduleMigrate = () => {
       if (migrateTimer) clearTimeout(migrateTimer);
       migrateTimer = setTimeout(() => {
         migrateTimer = null;
         if (!readOnly()) void migrate().then(() => refresh());
       }, 1000);
     };
     ```
   - In `onMount`'s load IIFE, before its first `await refresh();`: `if (!readOnly()) await migrate();`.
   - In the `watch` callback, before `void refresh();`:
     `if (path === "board.md" || path.startsWith("tickets/")) { scheduleMigrate(); return; }`
     (a root-board file is never shown, so it needs no refresh), and
     `if (path === "") scheduleMigrate();` (an in-tab board switch: the new tree may hold an old
     root board; no `return`, the refresh still runs).
   - The quarantine intro paragraph (`<p class="quarantine-intro">`) becomes: "These files are
     from an older version of this app, kept aside on this device only. They may belong to another
     board — restoring puts them back in the shared tree (it leaves this list), where an old board
     becomes its own project, and syncs them to everyone here."
4. **`boardCore.test.ts`** — `Deno.test("migrateRootBoard", …)` cases (each on a fresh `mk`):
   - **titled board:** init `{"board.md":"# My Board\n\n- Todo\n- Done\n", "tickets/tk_a1/card.md":"# A\n", "tickets/tk_a1/row.toml":'column = "Done"\ndone = true\nposition = 0\n', "tickets/tk_a1/comments/2024-01-01T00-00-00Z__ann.md":"hi"}`
     → resolves `{slug:"my-board", cards:1}`; `my-board/board.md` is the root text verbatim; the
     three files exist under `my-board/tickets/tk_a1/` with identical content; `fs.files` has no
     key starting `tickets/` and no `board.md`; `getBoard("my-board")` has card `tk_a1` in Done;
     one `project.migrate` event `{title:"My Board", cards:1}` with project `my-board`.
   - **idempotent:** a second `migrateRootBoard()` resolves `null` and logs nothing.
   - **no columns:** root `"# Old board\n\n## Todo\n"` → `old-board/board.md` ===
     `"# Old board\n\n- Todo\n- Doing\n- Done\n"`.
   - **tickets only:** no root board.md, one ticket → slug `main`, `main/board.md` ===
     `"# Main\n\n- Todo\n- Doing\n- Done\n"`.
   - **existing target kept:** after `createProject("my-board","Mine",["X"])`, migrating a root
     `"# My Board\n\n- Todo\n"` with ticket `tk_b1` keeps `my-board/board.md` === `"# Mine\n\n- X\n"`
     and moves `tk_b1`; a root ticket whose `card.md` already exists in the target keeps the
     target's content.
   - **votes:** with `migrateVotes` in the deps (a spy recording `(from, to)`), it is called once
     with `("votes.wal", "my-board/votes.wal")`.
   - **untitled/invalid title:** root `"# ***\n- Todo\n"` → slug `main`.
5. **e2e path fixes** (the app now keeps the board in `my-board/`):
   - **`e2e/wal-votes.mjs`:** `const VOTES = join(NDIR, "my-board", "votes.wal");`, the ticket
     scan uses `join(NDIR, "my-board", "tickets")` and `join(NDIR, "my-board", "tickets", t, "card.md")`,
     and `riftpipe.walEntries("votes.wal")` → `riftpipe.walEntries("my-board/votes.wal")`.
   - **`e2e/delete-sync.mjs`:** add `const BOARD = join(NDIR, "my-board");` after `NDIR` is
     read, then replace every `join(NDIR, "tickets", …)` with `join(BOARD, "tickets", …)`, and
     `` `tickets/${ARRIVING}/row.toml` `` with `` `my-board/tickets/${ARRIVING}/row.toml` `` (both
     `synced(...)` calls). Update the header comment's `tickets/<id>/` to `my-board/tickets/<id>/`.
   - **`e2e/quarantine.mjs`:** the seeded `.legacy-root/` stays exactly as it is (it is what an
     old version left). Replace everything from `// Restore all: …` up to (not including)
     `console.log("\nPASS — …")` with:
     ```js
     // Restore all: the files go back to the tree root, which makes them an old root board —
     // and the app moves that into its own project, "old-board" (from "# Old board").
     await p.locator(".quarantine-restore-all").click();
     await p.waitForSelector(".quarantine-msg", { timeout: 8000 });
     const msg = await p.locator(".quarantine-msg").textContent();
     if (!msg?.includes("Restored 3 files")) fail(`restore message should say 3 files, got ${msg}`);
     const moved = () => p.evaluate(() => riftpipe.readFile("old-board/tickets/tk_quar0001/card.md"));
     for (let i = 0; i < 40 && (await moved()) === null; i++) await p.waitForTimeout(250);
     if ((await moved()) !== "# Quarantined card\n") fail(`the card was not moved into old-board/, got ${JSON.stringify(await moved())}`);
     const oldBoard = await p.evaluate(() => riftpipe.readFile("old-board/board.md"));
     if (oldBoard !== "# Old board\n\n- Todo\n- Doing\n- Done\n") fail(`old-board/board.md = ${JSON.stringify(oldBoard)}`);
     if ((await p.evaluate(() => riftpipe.readFile("board.md"))) !== null) fail("the root board.md should be gone after the migration");
     if ((await p.evaluate(() => riftpipe.listDir("tickets"))).length) fail("root tickets/ should be empty after the migration");
     const mine = await p.evaluate(() => riftpipe.readFile("my-board/board.md"));
     if (!mine?.startsWith("# My Board\n")) fail(`this board's board.md must be untouched, got ${JSON.stringify(mine)}`);
     if (await p.locator(".quarantine-toggle").count()) fail("the Recovered files toggle should be gone (nothing left)");
     console.log("✓ Restore all → root files → migrated into project old-board/; this board untouched");

     // Reload: the moved card persisted and nothing is quarantined any more.
     await p.reload({ waitUntil: "load" });
     await p.waitForSelector(".add-card input", { timeout: 20000 });
     if ((await moved()) !== "# Quarantined card\n") fail("the moved card was lost after reload");
     if (JSON.stringify(await p.evaluate(() => riftpipe.listQuarantine())) !== "[]") fail("listQuarantine should be empty");
     console.log("✓ the migrated card and an empty quarantine persist across reload");
     ```
     Change the PASS line to `"\nPASS — quarantine list, restore and migration work end to end"`.
     If `.quarantine-toggle` turns out to be rendered with a count of 0 rather than hidden, check
     its text includes `(0)` instead of `count()`; read the `<Show>` around it in `App.tsx` first.
   - **`e2e/history.mjs`:** no change — its own `test.*` events and the files it reads stay in the
     tree-level `events/`.

**Check:** `deno test src/` and `deno check src/index.tsx` pass, and the full E2E regression set
passes.
**Commit:** `kanban: migrate an old root board into a project (on load and as root files settle; idempotent, votes carried over)`

## Step 10: tags in the domain

Depends on steps 2 and 9. **Files:** `src/boardFormat.ts`, `src/boardCore.ts`, `src/board.ts`,
`src/boardCore.test.ts`.

1. In `boardFormat.ts`:
   - `Card` gains `tags: string[]`;
   - import `tagsFromRow` from `./tags.ts` (pure);
   - `cardFromFiles` sets `tags: tagsFromRow(metaText)`.
2. In `boardCore.ts`:
   - `addCard(project, column, title, opts: { tags?: string[]; description?: string } = {})`:
     - `const tags = cleanTags(opts.tags ?? [])`;
     - write card.md as `cardMd(finalTitle, opts.description ?? "")`;
     - `put(id, { column: col, position, done: false, ...tagRowFields(tags) })`;
     - the `card.create` event data adds `tags` only when `tags.length > 0`;
     - return `tags` in the Card.
   - Add `setTags`, and return it:
     ```ts
     /** Add / remove tags on card `id` (one row patch: add = field set, remove = field deleted) and
      *  log ONE card.tag event of what actually changed. Throws if the card is absent. */
     const setTags = async (project: string, id: string, add: string[], remove: string[]): Promise<Card> => {
       await migrateLegacyMeta(project, id);
       const { columns } = parseBoardMd(await boardText(project));
       const card = await readCardIfPresent(project, id, columns[0] ?? "Todo");
       if (!card) throw new Error(`no card ${id}`);
       const { changes, added, removed } = tagChanges(card.tags, add, remove);
       if (added.length || removed.length) {
         await ticketsOf(project).patch(id, changes);
         await deps.logEvent("card.tag", { id, added, removed }, project);
       }
       return { ...card, tags: [...card.tags.filter((t) => !removed.includes(t)), ...added].sort() };
     };
     ```
     Import `cleanTags`, `tagRowFields`, `tagChanges` from `./tags.ts`.
   - Note: `patchCard`'s `structuralChanges` never touches `tag-*` fields, so tag fields survive
     moves.
3. In `board.ts`, add `setTags` to the destructured exports.
4. **Tests** (each after `await b.createProject("alpha", "Alpha")`; row paths are `alpha/tickets/<id>/row.toml`):
   - `addCard("alpha", "Todo", "t", { tags: ["Bug", "ungroomed"] })` → row.toml ===
     `'column = "Todo"\ndone = false\nposition = 0\ntag-bug = true\ntag-ungroomed = true\n'`,
     and `getBoard("alpha")` card tags `["bug","ungroomed"]`;
   - `setTags("alpha", id, ["p1"], ["ungroomed"])` → row.toml has `tag-p1 = true`, no
     `tag-ungroomed` line, and still `column = "Todo"`, with one `card.tag` event
     `{id, added:["p1"], removed:["ungroomed"]}` logged with project `"alpha"`;
   - `setTags` with nothing to change logs no event;
   - `patchCard("alpha", id, {column:"Doing"})` keeps `tag-p1 = true`;
   - `setTags("alpha", "tk_missing", ["a"], [])` rejects.

**Check:** `deno test src/` and `deno check src/index.tsx` pass, and the E2E regression set passes.
**Commit:** `kanban: card tags in the domain — tag-<name> row fields, setTags, tags on addCard`

## Step 11: e2e helper `openBoard` and the regression set uses it (no app change)

Depends on step 9. Prepares the e2es for step 12, after which a fresh tree shows the
first-project form instead of a board. The helper works before and after step 12, so this step
passes on its own (until step 12 the app still boots `my-board` itself).

**Files:** new `e2e/boards.mjs`; `e2e/crud-smoke.mjs`, `e2e/history.mjs`, `e2e/events.mjs`,
`e2e/quarantine.mjs`, `e2e/wal-votes.mjs`, `e2e/sketch-two-browser.mjs`, `e2e/delete-sync.mjs`.

1. **`e2e/boards.mjs`**:
   ```js
   // Shared e2e helpers for multi-board: a tree has no board until a project is created, so a
   // test opens (or creates) the project "my-board" before it touches cards.
   /** The project every single-board e2e works in (dir `my-board/`, title "My Board"). */
   export const BOARD = "my-board";

   /** Wait until `page` shows a board's columns. On a tree with no project yet (the
    *  first-project form, `.first-project`), create "My Board" first — if a peer's copy syncs in
    *  meanwhile, the form opens that one, so this is safe on every peer. */
   export async function openBoard(page, { timeout = 20000 } = {}) {
     await page.waitForSelector(".add-card input, .first-project", { timeout });
     if (!(await page.locator(".add-card input").count()) && (await page.locator(".first-project").count())) {
       await page.locator(".first-project button[type=submit]").click();
     }
     await page.waitForSelector(".add-card input", { timeout });
   }
   ```
2. In each of the seven listed `.mjs` files:
   - add `import { openBoard } from "./boards.mjs";` after the `playwright` import;
   - replace every `await X.waitForSelector(".add-card input", { timeout: N });` (any page
     variable `X`, any `N`) with `await openBoard(X, { timeout: N });`;
   - leave every other use of `.add-card input` (locators, `.count()`, `.fill`) as it is.

   If a file waits with a different call shape on `.add-card input` (e.g.
   `waitForSelector(".add-card input")` without options), use `await openBoard(X);`.

**Check:** the E2E regression set passes (`run-history.sh` runs both `events.mjs` and
`history.mjs`).
**Commit:** `kanban e2e: openBoard helper — tests open or create the my-board project`

## Step 12: App: routes, project view, All view, switcher, new/rename project, first-project form

Depends on step 11. Removes the transitional `BOOT_PROJECT` boot from step 8.

**Files:** `src/App.tsx`, `src/api.ts`, `src/styles.css`, new `e2e/multi-board.mjs`, new
`e2e/run-multi-board.sh`.

1. **Imports.**
   - Extend the `./api.ts` import in App.tsx with `listProjects, createProject, renameProject,
     getAllBoards, parseView, viewSearch, cardKey, unionColumns, slugifyProjectName,
     isValidProjectSlug, type View, type ProjectInfo`.
   - Delete `BOOT_PROJECT`, `bootProject` and the `await bootProject();` line.
2. **Types and state.**
   - At module level above `App`: `type ProjCard = Card & { project: string; key: string };`.
   - The store gets `cards: ProjCard[]` and a new `colsOf: Record<string, string[]>` (initial `{}`).
   - Replace `const [openId, setOpenId] = createSignal<string | null>(null);` with
     `const [open, setOpen] = createSignal<{ project: string; id: string } | null>(null);`.
     Update every use:
     - `openId()` truthiness checks become `open()`;
     - `setOpenId(card.id)` becomes `setOpen({ project: card.project, id: card.id })`;
     - `setOpenId(null)` becomes `setOpen(null)`;
     - ActivityPanel `onOpenCard={(id) => { const p = view().kind === "board" ? project() : board.cards.find((c) => c.id === id)?.project; if (p) setOpen({ project: p, id }); }}`
       (step 14 replaces it with the event's own project);
     - CardDetail `project={open()!.project} id={open()!.id}`.
   - Add after the store:
     ```ts
     const [view, setView] = createSignal<View>(parseView(location.search));
     const [projects, setProjects] = createSignal<ProjectInfo[]>([]);
     /** The project the project view shows ("" in the All view). */
     const project = (): string => { const v = view(); return v.kind === "board" ? v.project : ""; };
     const projectExists = () => view().kind === "all" || projects().some((p) => p.slug === project());
     const projectTitle = (slug: string) => projects().find((p) => p.slug === slug)?.title ?? slug;
     /** All view of a tree with no project yet: the first-project form replaces the columns. */
     const noProjects = () => view().kind === "all" && board.loaded && projects().length === 0;
     ```
3. **`refresh`**: replace its body with a sequence-guarded version. Keep `refreshCount++`. The
   migration calls from step 9 (load IIFE, `scheduleMigrate`) stay where they are.
   ```ts
   let refreshSeq = 0;
   const refresh = async () => {
     const n = ++refreshSeq;
     try {
       refreshCount++;
       const list = await listProjects();
       const v = view();
       const boards = v.kind === "all"
         ? await getAllBoards(list)
         : list.some((p) => p.slug === v.project) ? [{ project: v.project, ...(await getBoard(v.project)) }] : [];
       const tallies = await Promise.all(boards.map((b) => readVotes(b.project)));
       if (n !== refreshSeq) return; // a newer refresh (or a view switch) superseded this one
       setProjects(list);
       setBoard("title", v.kind === "all" ? "All projects" : boards[0]?.title ?? v.project);
       setBoard("columns", reconcile(unionColumns(boards)));
       setBoard("colsOf", reconcile(Object.fromEntries(boards.map((b) => [b.project, b.columns]))));
       setBoard("cards", reconcile(boards.flatMap((b) => b.cards.map((c) => ({ ...c, project: b.project, key: cardKey(b.project, c.id) }))), { key: "key" }));
       setBoard("leftovers", reconcile(boards.flatMap((b) => b.leftovers.map((id) => ({ project: b.project, id })))));
       const vt: Record<string, number> = {};
       boards.forEach((b, i) => { for (const [id, k] of Object.entries(tallies[i])) vt[cardKey(b.project, id)] = k; });
       setVotes(vt);
       setBoard("loaded", true);
       if (open()) setDetailTick((x) => x + 1);
     } catch (_e) {
       // the existing fallback block, with its default board replaced by "no board":
       if (!board.loaded) {
         setBoard("title", "");
         setBoard("columns", reconcile([]));
         setBoard("colsOf", {});
         setBoard("cards", reconcile([], { key: "key" }));
         setBoard("loaded", true);
         setStorageBroken(true);
       }
     }
   };
   ```
   The store's `leftovers` type becomes `{ project: string; id: string }[]`.
4. **Navigation.** Add after `refresh`:
   ```ts
   const navigate = (next: View) => {
     void flushPendingEdits();
     history.pushState(null, "", location.pathname + viewSearch(location.search, next) + location.hash);
     setView(next);
     setOpen(null);
     void refresh();
   };
   ```
   In `onMount`, after the `hashchange` listener, add:
   `window.addEventListener("popstate", () => { setView(parseView(location.search)); setOpen(null); void refresh(); });`
5. **Cards use their own project and key.**
   - `cardsIn(col)` returns `ProjCard[]`:
     `board.cards.filter((c) => c.column === col).sort((a, b) => a.position - b.position || a.project.localeCompare(b.project))`.
   - `toggleDone(card: ProjCard)` calls `patchCard(card.project, card.id, …)`.
   - `moveToColumn(key: string, col: string)`:
     - `const card = board.cards.find((c) => c.key === key)`; keep the `!card || card.column === col` guard;
     - then refuse a column the card's own board lacks:
       ```ts
       if (!(board.colsOf[card.project] ?? []).includes(col)) {
         alert(`“${projectTitle(card.project)}” has no “${col}” column — the card stays in “${card.column}”.`);
         return;
       }
       ```
     - `end` counts only `c.project === card.project && c.column === col`;
     - `patchCard(card.project, card.id, { column: col, position: end })`.
   - `draggedId` holds `card.key`: `setDraggedId(card.key)`, `setData("text/plain", card.key)`,
     `draggedId() === card.key`.
   - `vote(card.project, card.id)`, and the count is `votes()[card.key] ?? 0`.
   - Leftovers: `<For each={board.leftovers}>{(l) => …}`, showing
     `Deleted card <code>{l.id}</code>` plus, in the All view, ` in {projectTitle(l.project)}`;
     the confirm text uses `l.id`, and the button calls `cleanLeftovers(l.project, l.id)`.
   - `titleOf` is unchanged.
6. **AddCard.** Render
   `<AddCard col={col} project={view().kind === "all" ? null : project()} choices={() => projects().filter((pr) => (board.colsOf[pr.slug] ?? []).includes(col))} />`
   and rewrite `AddCard`:
   ```tsx
   function AddCard(props: { col: string; project: string | null; choices: () => ProjectInfo[] }) {
     const [text, setText] = createSignal("");
     const [pick, setPick] = createSignal(""); // "" = not chosen yet; else "p:<slug>"
     /** The chosen project: the view's, the picked one, or the only one that has this column. */
     const target = (): string | null => {
       if (props.project !== null) return props.project;
       if (pick()) return pick().slice(2);
       const c = props.choices();
       return c.length === 1 ? c[0].slug : null;
     };
     const submit = async (e: Event) => {
       e.preventDefault();
       const title = text().trim();
       const t = target();
       if (!title || t === null) return; // All view: the required <select> blocks this anyway
       await addCard(t, props.col, title);
       setText("");
     };
     return (
       <form class="add-card" onSubmit={submit}>
         <Show when={props.project === null}>
           <select class="add-card-project" required value={target() ? `p:${target()}` : ""} onChange={(e) => setPick(e.currentTarget.value)}>
             <option value="" disabled>Project…</option>
             <For each={props.choices()}>{(pr) => <option value={`p:${pr.slug}`}>{pr.title}</option>}</For>
           </select>
         </Show>
         <input type="text" placeholder="Add a card…" value={text()} onInput={(e) => setText(e.currentTarget.value)} />
         <button type="submit">+</button>
       </form>
     );
   }
   ```
7. **Header.** Keep `<h1>{board.title}</h1>`. Right after it add the switcher:
   ```tsx
   <Show when={projects().length > 0 || view().kind === "board"}>
     <select
       class="project-select"
       title="Board"
       onChange={(e) => {
         const val = e.currentTarget.value;
         navigate(val === "all" ? { kind: "all" } : { kind: "board", project: val.slice(2) });
       }}
     >
       <option value="all" selected={view().kind === "all"}>All projects</option>
       <For each={projects()}>
         {(pr) => <option value={`p:${pr.slug}`} selected={view().kind === "board" && project() === pr.slug}>{pr.title}</option>}
       </For>
       <Show when={!projectExists()}>
         <option value={`p:${project()}`} selected>{project()} (not found)</option>
       </Show>
     </select>
   </Show>
   ```
   In `.topbar-actions`, before the Share button, add:
   ```tsx
   <Show when={!readOnly() && !noProjects()}>
     <button class="new-project" title="Create a new project board in this tree" onClick={() => void newProject()}>New project</button>
   </Show>
   <Show when={view().kind === "board" && projectExists() && !readOnly()}>
     <button class="rename-project" title="Rename this board (its folder name stays)" onClick={() => void renameCurrent()}>Rename</button>
   </Show>
   ```
   with handlers above the `return`:
   ```ts
   /** Create project `name` (its slug derived from it), or open it when it already exists and
    *  `openExisting` is set. Navigates to it; alerts on an error. */
   const createAndOpen = async (name: string, openExisting: boolean) => {
     const title = name.trim();
     const slug = slugifyProjectName(title);
     if (!isValidProjectSlug(slug)) {
       alert(`“${title}” can't name a project folder — use letters or digits (not “events” or “tickets”).`);
       return;
     }
     try {
       if (!(openExisting && (await listProjects()).some((p) => p.slug === slug))) await createProject(slug, title);
       navigate({ kind: "board", project: slug });
     } catch (e) {
       if (openExisting && (await listProjects()).some((p) => p.slug === slug)) navigate({ kind: "board", project: slug });
       else alert(e instanceof Error ? e.message : String(e));
     }
   };
   const newProject = async () => {
     if (readOnly()) return;
     const name = prompt("New project name (its folder is derived from it, e.g. “My App” → my-app):");
     if (!name || !name.trim()) return;
     await createAndOpen(name, false);
   };
   const renameCurrent = async () => {
     if (readOnly() || view().kind !== "board") return;
     const name = prompt("Rename this board:", board.title);
     if (!name || !name.trim()) return;
     try { await renameProject(project(), name); } catch (e) { alert(e instanceof Error ? e.message : String(e)); }
     void refresh();
   };
   ```
8. **First-project form and missing project.** Just before `<main …>` add:
   ```tsx
   <Show when={noProjects() && !noAccess()}>
     <Show
       when={!readOnly()}
       fallback={<p class="first-project-note">No projects here yet. Projects shared with you appear here once they sync.</p>}
     >
       <form
         class="first-project"
         onSubmit={(e) => {
           e.preventDefault();
           const input = e.currentTarget.querySelector("input") as HTMLInputElement;
           void createAndOpen(input.value || "My Board", true);
         }}
       >
         <h2>Create your first board</h2>
         <p>Every board is a project in this tree. Projects shared with you appear here once they sync.</p>
         <input name="title" type="text" value="My Board" aria-label="Board name" />
         <button type="submit">Create board</button>
       </form>
     </Show>
   </Show>
   <Show when={!projectExists()}>
     <p class="project-missing">
       No project “{project()}” in this board tree (yet — it may still be syncing).{" "}
       <button type="button" class="show-all" onClick={() => navigate({ kind: "all" })}>Show all projects</button>
     </p>
   </Show>
   ```
   `<For each={board.columns}>` stays (the columns are `[]` with no project, so nothing renders).
9. **`api.ts` `newBoard()`**: before `location.hash = "";`, add
   `history.replaceState(null, "", location.pathname + viewSearch(location.search, { kind: "all" }));`
   (import `viewSearch` from `./projects.ts`) so a fresh tree opens on the first-project form.
10. **CSS** (`styles.css`, append):
    ```css
    .topbar .project-select { font: inherit; font-size: 0.85rem; padding: 0.2rem 0.4rem; border: 1px solid var(--border); border-radius: 6px; background: var(--card); max-width: 16rem; }
    .topbar .new-project, .topbar .rename-project { padding: 0.3rem 0.7rem; font-size: 0.85rem; background: transparent; color: var(--muted); border: 1px solid var(--border); border-radius: 6px; cursor: pointer; }
    .topbar .new-project:hover, .topbar .rename-project:hover { color: var(--accent); border-color: var(--accent); }
    .project-missing, .first-project-note { padding: 1rem 1.25rem; color: var(--muted); }
    .first-project { max-width: 28rem; margin: 3rem auto; padding: 1.25rem; background: var(--card); border: 1px solid var(--border); border-radius: 8px; display: flex; flex-wrap: wrap; gap: 0.5rem; }
    .first-project h2 { flex-basis: 100%; margin: 0; font-size: 1.1rem; }
    .first-project p { flex-basis: 100%; margin: 0 0 0.5rem; color: var(--muted); font-size: 0.85rem; }
    .first-project input { flex: 1; font: inherit; padding: 0.3rem 0.5rem; border: 1px solid var(--border); border-radius: 4px; }
    .add-card { flex-wrap: wrap; }
    .add-card-project { flex-basis: 100%; font: inherit; font-size: 0.8rem; border: 1px solid var(--border); border-radius: 4px; padding: 0.2rem; }
    ```
11. **`e2e/run-multi-board.sh`**: copy `e2e/run-crud-smoke.sh` verbatim. Change the comment to
    "Multi-board e2e: projects, routes, All view, scoped activity (multi-board.mjs)", set
    `PORT=8164`, and replace `crud-smoke.mjs` with `multi-board.mjs`. Then `chmod +x` it.
12. **`e2e/multi-board.mjs`**:
    ```js
    // Multi-board e2e: every board is a project in a <slug>/ dir of one tree; with no project the
    // app offers to create one; ?p=<slug> picks a board, no param is the All view (linkable,
    // back/forward); an old root board is moved into a project.
    import { chromium } from "playwright";
    const PORT = process.env.PORT || "8164";
    const base = `http://127.0.0.1:${PORT}/`;
    const wait = (ms) => new Promise((r) => setTimeout(r, ms));
    const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
    const answers = []; // queued prompt() answers
    let lastDialog = "";
    const browser = await chromium.launch({ headless: true });
    try {
      const p = await (await browser.newContext()).newPage();
      p.on("dialog", (d) => { lastDialog = d.message(); return d.type() === "prompt" ? d.accept(answers.shift() ?? "") : d.accept(); });
      const titles = () => p.$$eval(".card .title", (els) => els.map((e) => e.textContent?.trim()));
      const h1 = async () => (await p.locator("h1").textContent())?.trim();
      const column = (name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
      const hasTitle = (t) => p.waitForFunction((t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t), t, { timeout: 8000 });
      const addIn = async (col, title) => { const i = column(col).locator(".add-card input"); await i.fill(title); await i.press("Enter"); await hasTitle(title); };
      const fsList = (path) => p.evaluate((path) => window.riftpipe.listDir(path), path);
      const fsRead = (path) => p.evaluate((path) => window.riftpipe.readFile(path), path);

      await p.goto(base, { waitUntil: "load" });
      await p.waitForSelector(".first-project", { timeout: 20000 });
      if (await p.locator(".add-card input").count()) fail("an empty tree must show no columns");
      if ((await fsList("")).some((n) => n === "board.md" || n === "tickets")) fail("nothing may be written at the root");
      await p.locator(".first-project input").fill("Alpha");
      await p.locator(".first-project button[type=submit]").click();
      await p.waitForURL(/[?&]p=alpha/, { timeout: 8000 });
      await p.waitForSelector(".add-card input", { timeout: 8000 });
      if ((await h1()) !== "Alpha") fail(`h1 = ${await h1()}`);
      await addIn("Todo", "alpha card");
      if ((await fsList("alpha/tickets")).length !== 1) fail("alpha card should be under alpha/tickets/");
      if (!(await fsRead("alpha/board.md"))?.startsWith("# Alpha\n")) fail("alpha/board.md not written");
      if ((await fsRead("board.md")) !== null) fail("no root board.md");
      console.log("✓ first-project form → alpha/board.md, ?p=alpha, its own cards");

      answers.push("Beta");
      await p.locator(".new-project").click();
      await p.waitForURL(/[?&]p=beta/, { timeout: 8000 });
      await addIn("Doing", "beta card");
      if (JSON.stringify(await titles()) !== '["beta card"]') fail(`beta shows ${JSON.stringify(await titles())}`);
      console.log("✓ New project → a separate board");

      answers.push("alpha");
      await p.locator(".new-project").click();
      await wait(500);
      if (!lastDialog.includes("already exists")) fail(`duplicate project should alert, got ${lastDialog}`);
      if (!/[?&]p=beta/.test(p.url())) fail("a failed create must not navigate");
      answers.push("Events");
      await p.locator(".new-project").click();
      await wait(500);
      if (!lastDialog.includes("can't name a project")) fail(`reserved name should alert, got ${lastDialog}`);
      console.log("✓ duplicate and reserved names refused");

      await p.selectOption(".project-select", "p:alpha");
      await p.waitForURL(/[?&]p=alpha/, { timeout: 8000 });
      await hasTitle("alpha card");
      await p.goBack();
      await p.waitForURL(/[?&]p=beta/, { timeout: 8000 });
      await hasTitle("beta card");
      console.log("✓ switcher + back/forward (popstate)");

      await p.goto(base + "?p=alpha", { waitUntil: "load" });
      await hasTitle("alpha card");
      answers.push("Alpha Renamed");
      await p.locator(".rename-project").click();
      await p.waitForFunction(() => document.querySelector("h1")?.textContent?.trim() === "Alpha Renamed", null, { timeout: 8000 });
      const bmd = await fsRead("alpha/board.md");
      if (!bmd?.startsWith("# Alpha Renamed\n") || !bmd.includes("- Todo")) fail(`rename wrote ${JSON.stringify(bmd)}`);
      if (!/[?&]p=alpha/.test(p.url())) fail("rename must keep the slug");
      console.log("✓ deep link ?p=alpha + rename keeps the folder");

      await p.goto(base + "?p=nope", { waitUntil: "load" });
      await p.waitForSelector(".project-missing", { timeout: 20000 });
      if (await p.locator(".add-card input").count()) fail("a missing project shows no columns");
      if ((await fsList("")).includes("nope")) fail("opening ?p=nope must not create it");
      console.log("✓ unknown project → notice, nothing created");

      await p.goto(base, { waitUntil: "load" });
      await hasTitle("beta card");
      if ((await h1()) !== "All projects") fail(`All h1 = ${await h1()}`);
      for (const t of ["alpha card", "beta card"]) if (!(await titles()).includes(t)) fail(`All view misses ${t}`);
      console.log("✓ no param = All view: every board's cards");

      const [aid] = await fsList("alpha/tickets");
      await p.locator(".card", { hasText: "alpha card" }).dragTo(column("Doing"));
      await p.waitForFunction(async (aid) => (await window.riftpipe.readFile(`alpha/tickets/${aid}/row.toml`))?.includes('column = "Doing"'), aid, { timeout: 8000 });
      console.log("✓ drag in All view writes the card's own board");

      const todo = column("Todo");
      await todo.locator(".add-card-project").selectOption("p:beta");
      await todo.locator(".add-card input").fill("beta from all");
      await todo.locator(".add-card input").press("Enter");
      await hasTitle("beta from all");
      if ((await fsList("beta/tickets")).length !== 2) fail("All-view add should land in beta/tickets/");
      console.log("✓ All-view add asks which project");

      // An old single board at the root (as an old-version peer would write it) moves into a project.
      await p.evaluate(async () => {
        await window.riftpipe.writeFile("tickets/tk_old00001/row.toml", 'column = "Todo"\ndone = false\nposition = 0\n');
        await window.riftpipe.writeFile("tickets/tk_old00001/card.md", "# old card\n");
        await window.riftpipe.writeFile("board.md", "# Legacy Board\n\n- Todo\n- Done\n");
      });
      await p.waitForFunction(() => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === "old card"), null, { timeout: 15000 });
      if ((await fsRead("legacy-board/tickets/tk_old00001/card.md")) !== "# old card\n") fail("old card not moved to legacy-board/");
      if ((await fsRead("board.md")) !== null || (await fsList("tickets")).length) fail("root board left behind");
      if ((await fsRead("legacy-board/board.md")) !== "# Legacy Board\n\n- Todo\n- Done\n") fail("legacy board.md not kept verbatim");
      console.log("✓ an old root board written at the root migrates into its own project");

      // @@CHIPS@@ (step 13 inserts here)
      // @@ACTIVITY@@ (step 14 inserts here)

      console.log("\nPASS — multi-board works");
    } finally {
      await browser.close();
    }
    ```
    If `window.riftpipe.writeFile` doesn't create parent dirs, check `api.ts`; it wraps the fs
    `write`, which creates them (the history e2e writes `events/zz-malformed.jsonl` the same way).

**Check:** `deno check src/index.tsx` and `deno test src/` pass, `bash e2e/run-multi-board.sh`
ends `== exit: 0 ==`, and the E2E regression set passes.
**Commit:** `kanban: boards are projects in the UI — ?p=<slug> / All view routes, switcher, new/rename, first-project form`

## Step 13: All view: project chips and the project filter

Depends on step 12. **Files:** `src/App.tsx`, `src/styles.css`, `e2e/multi-board.mjs`.

1. Import `projectColor` from `./api.ts` in App.tsx.
2. **Project filter.**
   - Add `const [hiddenProjects, setHiddenProjects] = createSignal<string[]>([]);`.
   - `cardsIn(col)`'s filter becomes
     `(c) => c.column === col && !(view().kind === "all" && hiddenProjects().includes(c.project))`.
   - Before `<main>` (after the project-missing notice):
     ```tsx
     <Show when={view().kind === "all" && projects().length > 1}>
       <div class="project-filter">
         <For each={projects()}>
           {(pr) => (
             <label class="project-filter-item">
               <input
                 type="checkbox"
                 checked={!hiddenProjects().includes(pr.slug)}
                 onChange={(e) => setHiddenProjects(e.currentTarget.checked ? hiddenProjects().filter((s) => s !== pr.slug) : [...hiddenProjects(), pr.slug])}
               />
               <span class="project-tag" style={{ background: projectColor(pr.slug) }}>{pr.title}</span>
             </label>
           )}
         </For>
       </div>
     </Show>
     ```
3. **Project chip on cards.** Inside the card `<article>`, before the title span:
   ```tsx
   <Show when={view().kind === "all"}>
     <span class="project-tag" style={{ background: projectColor(card.project) }} title={card.project}>{projectTitle(card.project)}</span>
   </Show>
   ```
4. **CSS** (append):
   ```css
   .project-filter { display: flex; flex-wrap: wrap; gap: 0.5rem; padding: 0.5rem 1.25rem; border-bottom: 1px solid var(--border); background: var(--card); }
   .project-filter-item { display: flex; align-items: center; gap: 0.25rem; font-size: 0.8rem; cursor: pointer; }
   .project-tag { display: inline-block; color: #fff; font-size: 0.7rem; font-weight: 600; padding: 0.05rem 0.4rem; border-radius: 4px; white-space: nowrap; max-width: 9rem; overflow: hidden; text-overflow: ellipsis; }
   ```
5. **e2e.** Replace the `// @@CHIPS@@ …` line in `e2e/multi-board.mjs` with:
   ```js
   const tag = (await p.locator(".card", { hasText: "alpha card" }).locator(".project-tag").textContent())?.trim();
   if (tag !== "Alpha Renamed") fail(`alpha card's project chip = ${tag}`);
   await p.locator(".project-filter-item", { hasText: "Beta" }).locator("input").uncheck();
   await wait(300);
   if ((await titles()).includes("beta card")) fail("unchecking Beta should hide its cards");
   await p.locator(".project-filter-item", { hasText: "Beta" }).locator("input").check();
   await hasTitle("beta card");
   console.log("✓ project chips + filter");

   await p.locator(".card .title-link", { hasText: "beta card" }).click();
   await p.waitForSelector(".drawer .detail-title", { timeout: 8000 });
   if ((await p.locator(".drawer .detail-title").inputValue()) !== "beta card") fail("drawer opened the wrong card");
   await p.locator(".drawer .add-comment textarea").fill("from all");
   await p.locator(".drawer .add-comment button").click();
   await p.waitForSelector(".drawer .comment-text", { timeout: 8000 });
   await p.locator(".drawer-close").click();
   console.log("✓ card drawer works on a project card from All view");
   ```

**Check:** `deno check src/index.tsx` passes and `bash e2e/run-multi-board.sh` ends `== exit: 0 ==`.
**Commit:** `kanban: All view — project chips on cards and a project filter`

## Step 14: Activity and card history scoped per project, merged in All view

Depends on step 13 (and step 3). **Files:** `src/ActivityPanel.tsx`, `src/CardDetail.tsx`,
`src/historyStore.ts` (comment only), `src/App.tsx`, `src/styles.css`, `e2e/multi-board.mjs`,
`e2e/history.mjs`.

The history store keeps reading the merged log of every dir (`readEvents()` with no argument,
step 5); each event's `scope` says which log it came from, and the views filter on it.

1. **`ActivityPanel.tsx`**:
   - Import `eventProject`, `eventInView`, `projectColor`, `type View` from `./api.ts`.
   - `EventRow` props:
     - `onOpenCard?: (project: string, id: string) => void`;
     - add `projectTitle?: (slug: string) => string` (shown when set);
     - `const open = props.onOpenCard && isCardEvent(e) && eventProject(e) !== "" ? props.onOpenCard : undefined;`
       (a tree-level card event belongs to an old root board; it can't be opened), and the click
       becomes `open(eventProject(e), e.id as string)`.
   - Inside `body()`, after the `event-who` span, add:
     ```tsx
     <Show when={props.projectTitle && eventProject(e) !== ""}>
       <span class="event-project" style={{ color: projectColor(eventProject(e)) }}>{props.projectTitle!(eventProject(e))}</span>
     </Show>
     ```
   - `ActivityPanel` props add `view: () => View` and `projectTitle: (slug: string) => string`,
     and change to `onOpenCard: (project: string, id: string) => void`.
   - The memo becomes
     `boardActivity(historyEvents().filter((e) => eventInView(e, props.view())), { showSync: showSync(), limit: ACTIVITY_LIMIT })`.
   - Pass `projectTitle={props.view().kind === "all" ? props.projectTitle : undefined}` to
     `EventRow`.
2. **`CardDetail.tsx`**: change the history `each` to
   `cardHistory(historyEvents().filter((e) => eventInCardScope(e, props.project)), props.id)`,
   importing `eventInCardScope` from `./api.ts`.
3. **`historyStore.ts`**: the header comment's "`events/*` changes" becomes "event-log changes
   (`events/` and every `<project>/events/`)", and in `reload` the comment "(any peer can write
   events/* on an open board)" becomes "(any peer can write an event log on an open board)".
4. **`App.tsx`**: `<ActivityPanel viewer={viewer} titleOf={titleOf} view={view} projectTitle={projectTitle} onOpenCard={(p, id) => setOpen({ project: p, id })} onClose={closeActivity} />`
   (this replaces the step-12 `onOpenCard`). Change the Activity toggle's `title` to
   `{view().kind === "all" ? "History of every board" : "Board history"}`.
5. **CSS**: `.event-project { font-size: 0.75rem; font-weight: 600; margin-right: 0.35rem; }`
6. **e2e.** Replace `// @@ACTIVITY@@ …` with:
   ```js
   const activity = async () => {
     await p.locator(".activity-toggle").click();
     await p.waitForSelector(".activity .event-row", { timeout: 8000 });
     await wait(500);
     return p.$$eval(".activity .event-what", (els) => els.map((e) => e.textContent ?? ""));
   };
   if (!(await fsList("alpha/events")).length) fail("alpha's events should be in alpha/events/");
   let lines = await activity();
   if (!lines.some((l) => l.includes("alpha card")) || !lines.some((l) => l.includes("beta card"))) fail(`All activity misses a project: ${JSON.stringify(lines)}`);
   if (!(await p.locator(".activity .event-project").count())) fail("All activity shows no project labels");
   await p.locator('.activity .event-row[data-kind="card.create"] .event-open', { hasText: "beta card" }).first().click();
   await p.waitForSelector(".drawer .detail-title", { timeout: 8000 });
   if ((await p.locator(".drawer .detail-title").inputValue()) !== "beta card") fail("activity row opened the wrong card");
   const hist = await p.$$eval(".drawer .card-history .event-what", (els) => els.map((e) => e.textContent ?? ""));
   if (!hist.some((l) => l.includes("created"))) fail(`beta card history empty: ${JSON.stringify(hist)}`);
   console.log("✓ All activity merges every board's log; rows open the right card");

   await p.goto(base + "?p=beta", { waitUntil: "load" });
   await hasTitle("beta card");
   lines = await activity();
   if (!lines.some((l) => l.includes("beta card"))) fail("beta activity misses its own card");
   if (lines.some((l) => l.includes("alpha card") || l.includes("old card"))) fail(`beta activity leaks: ${JSON.stringify(lines)}`);
   console.log("✓ project activity is scoped to its own log");
   ```

7. **`e2e/history.mjs`**: a project view no longer shows tree-level non-auth events, and its
   peer B may be on `?p=my-board`. So the two test events B's Activity must show go to the
   project's log: `window.riftpipe.logEvent("test.ping", { n: 1 })` →
   `window.riftpipe.logEvent("test.ping", { n: 1 }, "my-board")`, and
   `window.riftpipe.logEvent("test.after-malformed", {})` →
   `window.riftpipe.logEvent("test.after-malformed", {}, "my-board")`. The `test.bulk` rotation
   section and its `listDir("events")` checks stay tree-level (unchanged); `events/zz-malformed.jsonl`
   stays too.

**Check:** `deno check src/index.tsx` passes, `bash e2e/run-multi-board.sh` ends `== exit: 0 ==`,
and the E2E regression set (history especially) passes.
**Commit:** `kanban: Activity + card history scoped to the project's log, merged (with project labels) in All view`

## Step 15: tags in the UI (chips, drawer editing, groom, tag filter in both views)

Depends on steps 10 and 14. **Files:** `src/App.tsx`, `src/CardDetail.tsx`, `src/styles.css`, new
`e2e/tags.mjs`, new `e2e/run-tags.sh`.

1. **App: chips on cards.** Inside the card `<article>`, after the title span:
   ```tsx
   <For each={card.tags}>{(t) => <span classList={{ "tag-chip": true, ungroomed: t === UNGROOMED }}>#{t}</span>}</For>
   ```
   Import `UNGROOMED`, `allTags`, `matchesTagFilter` from `./api.ts`.
2. **App: tag filter (both views).**
   - Add `const [tagFilter, setTagFilter] = createSignal("");`.
   - `cardsIn(col)`'s filter adds `&& matchesTagFilter(c.tags, tagFilter())`.
   - Render a bar before `<main>` (after the project filter) whenever
     `projectExists() && (allTags(board.cards).length > 0 || tagFilter() !== "")`:
     ```tsx
     <div class="tag-filter-bar">
       <label>Tag{" "}
         <select class="tag-filter" value={tagFilter()} onChange={(e) => setTagFilter(e.currentTarget.value)}>
           <option value="">any</option>
           <option value={`!${UNGROOMED}`}>groomed only (no #{UNGROOMED})</option>
           <For each={allTags(board.cards)}>{(t) => <option value={t}>#{t}</option>}</For>
         </select>
       </label>
     </div>
     ```
3. **CardDetail: tags section.** Insert it after the `detail-meta` div and before the Description
   label. Import `setTags`, `normalizeTag`, `isValidTag`, `UNGROOMED` from `./api.ts`.
   ```tsx
   <h3 class="detail-label">Tags</h3>
   <div class="detail-tags">
     <For each={detail()?.tags ?? []}>
       {(t) => (
         <span classList={{ "tag-chip": true, ungroomed: t === UNGROOMED }}>
           #{t}
           <Show when={!ro()}>
             <button type="button" class="tag-remove" title={`Remove #${t}`} onClick={() => void changeTags([], [t])}>×</button>
           </Show>
         </span>
       )}
     </For>
     <Show when={!ro() && (detail()?.tags ?? []).includes(UNGROOMED)}>
       <button type="button" class="groom-btn" onClick={() => void changeTags([], [UNGROOMED])}>Mark groomed</button>
     </Show>
     <Show when={!ro()}>
       <input
         class="tag-input"
         type="text"
         placeholder="add tag…"
         onKeyDown={(e) => {
           if (e.key !== "Enter") return;
           e.preventDefault();
           const t = normalizeTag(e.currentTarget.value);
           if (!isValidTag(t)) return;
           e.currentTarget.value = "";
           void changeTags([t], []);
         }}
       />
     </Show>
   </div>
   ```
   with, next to `toggleDone`:
   ```ts
   const changeTags = async (add: string[], remove: string[]) => {
     if (ro()) return;
     try { await setTags(props.project, props.id, add, remove); } catch (e) { alert(e instanceof Error ? e.message : String(e)); }
     void load();
   };
   ```
4. **CSS** (append):
   ```css
   .tag-chip { display: inline-flex; align-items: center; gap: 0.15rem; font-size: 0.7rem; padding: 0.05rem 0.35rem; border-radius: 10px; background: #e4ebf9; color: #253858; white-space: nowrap; }
   .tag-chip.ungroomed { background: #fff4e5; color: #7a4d00; }
   .tag-chip .tag-remove { border: none; background: transparent; cursor: pointer; padding: 0; font-size: 0.8rem; color: inherit; }
   .detail-tags { display: flex; flex-wrap: wrap; gap: 0.35rem; align-items: center; margin-bottom: 0.75rem; }
   .tag-input { font: inherit; font-size: 0.8rem; border: 1px solid var(--border); border-radius: 4px; padding: 0.15rem 0.35rem; width: 8rem; }
   .groom-btn { font-size: 0.75rem; border: 1px solid #f0d9b5; background: #fff4e5; color: #7a4d00; border-radius: 4px; cursor: pointer; }
   .tag-filter-bar { padding: 0.4rem 1.25rem; font-size: 0.8rem; color: var(--muted); }
   .card { flex-wrap: wrap; }
   ```
5. **`e2e/run-tags.sh`**: copy `run-crud-smoke.sh`, with `PORT=8165`, `tags.mjs`, and the comment
   "Tags e2e: chips, drawer add/remove, groom, tag filter (tags.mjs)".
6. **`e2e/tags.mjs`**. Use the same preamble as multi-board.mjs: `answers`, `titles`, `column`,
   `hasTitle`, `addIn`, `fsList`, `fsRead`; PORT default `"8165"`. Then:
   1. Go to `base` and `await openBoard(p)` (import it from `./boards.mjs`; it creates my-board and
      lands on `?p=my-board`). `addIn("Todo","tag me")`, then open it with
      `.card .title-link` hasText "tag me".
   2. `.drawer .tag-input` fill `"Bug"`, press Enter. Wait for a `.drawer .tag-chip` with text
      containing `#bug`.
   3. `id = (await fsList("my-board/tickets")).find(…)`: list `my-board/tickets` and pick the dir
      whose `my-board/tickets/<id>/card.md` starts with `"# tag me"`. Assert its `row.toml` includes `tag-bug = true`.
   4. Click `.drawer .tag-chip .tag-remove` and wait until row.toml lacks `tag-bug` (poll with
      `waitForFunction` over `readFile`). Then add `bug` again. Close the drawer.
   5. Simulate an agent's card with `p.evaluate` → `window.riftpipe.writeFile`:
      - `my-board/tickets/tk_agent001/row.toml` (write it first) =
        `'column = "Todo"\ndone = false\nposition = 9\ntag-ungroomed = true\n'`;
      - `my-board/tickets/tk_agent001/card.md` = `"# agent card\n"`.

      `hasTitle("agent card")`. Assert that `.card` hasText "agent card" contains a
      `.tag-chip.ungroomed`.
   6. `selectOption(".tag-filter", "bug")` → titles === `["tag me"]`.
      `selectOption(".tag-filter", "!ungroomed")` → titles include "tag me", not "agent card".
      `selectOption(".tag-filter", "")` → both.
   7. Open "agent card", click `.groom-btn`, and wait until its row.toml lacks `tag-ungroomed`.
      Assert `column = "Todo"` is still there. Close.
   8. All view: `answers.push("Gamma")`, click `.new-project`, `waitForURL(/p=gamma/)`,
      `addIn("Todo","gamma card")`. Open it, add tag `bug`, close. Then
      `goto(base)` (no param = All view), `selectOption(".tag-filter","bug")` → titles sorted ===
      `["gamma card","tag me"]`.
   9. Print `PASS — tags work`.

**Check:** `deno check src/index.tsx` passes, `bash e2e/run-tags.sh` and
`bash e2e/run-multi-board.sh` exit 0, and the E2E regression set passes.
**Commit:** `kanban: tags in the UI — card chips, drawer add/remove + Mark groomed, tag filter in project and All views`


## Step 16: the other e2es open a project and use project paths

Depends on step 12 (and step 11's `e2e/boards.mjs`). Touches only e2e files outside the
regression set, so it can run in parallel with steps 13–15 and the CLI chain.

**Files** (all in `e2e/`): `access-dial.mjs`, `board-bridge.mjs`, `board-cli-mesh.mjs`,
`board-isolation.mjs`, `bridge.mjs`, `cli-host-restart.mjs`, `delete-claimed.mjs`,
`dht-discovery.mjs`, `epoch-revoke.mjs`, `hash-switch.mjs`, `host-reload.mjs`, `image-merge.mjs`,
`iroh-mesh-n.mjs`, `iroh-mesh.mjs`, `iroh-two-browser.mjs`, `lock-grant.mjs`, `offline.mjs`,
`open-tabs.mjs`, `passkey-link.mjs`, `request-approve.mjs`, `shot-auth.mjs`, `two-browser.mjs`,
`two-browser-manual.mjs`, `webkit-fresh.mjs`.

Apply these mechanical rules to each file (nothing else changes):
1. Add `import { openBoard, BOARD } from "./boards.mjs";` after the `playwright` import (drop
   `BOARD` from the import if the file ends up not using it).
2. Replace every `await X.waitForSelector(".add-card input", { timeout: N });` (any page `X`,
   any `N`; or without options) with `await openBoard(X, { timeout: N });` (or `openBoard(X)`).
   Other uses of `.add-card input` stay.
3. **Browser-side paths** (string literals inside `page.evaluate`/`window.riftpipe.*` calls, and
   helper args such as `writeFileOn(page, "tickets/…")`): prefix every path that starts with
   `tickets/` or is `"tickets"`, `"board.md"` or `"votes.wal"` with `my-board/` (as a literal:
   code inside `evaluate` can't see `BOARD`). For example
   `window.riftpipe.listDir("tickets")` → `window.riftpipe.listDir("my-board/tickets")` and
   `` `tickets/${id}/card.md` `` → `` `my-board/tickets/${id}/card.md` ``.
4. **Disk-side paths** (`join(DIR, "tickets", …)`, `join(DIR, "board.md")`, `join(DIR, "votes.wal")`
   for any dir variable `DIR` that a `riftpipe` share/join/connect process syncs): insert
   `BOARD` after the dir: `join(DIR, BOARD, "tickets", …)`. This includes the dirs tests seed
   before starting a CLI peer (e.g. `cli-host-restart.mjs` writes `board.md` and `tickets/tk_seed0001/`
   into `NDIR`: they go to `join(NDIR, BOARD, …)`, so the browser finds the project instead of
   migrating a root board). Comments that name such paths get the same prefix.
5. Never prefix `.legacy-root/…`, `riftpipe.toml`, or OPFS internals (`.boards/…`). Event-log
   paths move only where the test reads card events the app logged: `host-reload.mjs` line ~84,
   `const evPath = "events/" + …` → `const evPath = "my-board/events/" + …` (it waits for a
   `card.create` of `gap1-…`, which now lands in the project's log). No other e2e in this list
   reads `events/`.

If a test's own logic (not just a path) assumed one board at the root — e.g. it compares a whole
`listDir("")` result — make the smallest change that keeps its intent and say so in the commit
body.

**Check:** each of these ends `== exit: 0 ==` (run from `projects/kanban`):
`run-access-dial.sh run-board-bridge.sh run-board-cli-mesh.sh run-board-isolation.sh run-bridge.sh
run-browser-auth.sh run-cli-host-restart.sh run-image-merge.sh run-iroh.sh run-iroh-mesh.sh
run-iroh-mesh-n.sh run-reconnect.sh run-request-approve-browser.sh`, as
`for t in access-dial board-bridge …; do bash e2e/run-$t.sh 2>&1 | tail -2; done`. A script that
also fails on `main` (check in a scratch worktree: `git worktree add /tmp/kmb-main main`, then run
the same script there; e.g. one that needs network) is listed in the commit body instead. `run-dht-discovery.sh` needs the public DHT:
run it once; if it fails, check it the same way. Finally, `grep -n 'tickets' e2e/*.mjs | grep -v 'my-board\|BOARD'` prints only comment lines and
lines of `quarantine.mjs` and `multi-board.mjs` (their root paths are deliberate: an old root
board).
**Commit:** `kanban e2e: every test opens the my-board project and uses project paths`

## Step 17: riftboard plumbing (disk FileApi, event writer, config resolution)

Depends on steps 6 and 10. Runs in parallel with the UI chain (steps 11–16).

**Files:** new `cli/denoFs.ts`, `cli/cliEvents.ts`, `cli/config.ts`, `cli/plumbing.test.ts`.

1. **`cli/denoFs.ts`**:
   ```ts
   // The riftboard CLI's file API over a local board-tree dir (the one `riftpipe connect` syncs).
   // Same contract as the browser's fs.ts, so boardCore runs unchanged. Writes go to a dot-temp
   // file + rename (riftpipe's tree sync skips dot paths), so sync never reads a half-written file.
   import type { BoardFs } from "../src/boardCore.ts";
   export function denoFs(root: string): BoardFs & { mtime(p: string): Promise<number | null> } { … }
   ```
   Behaviour:
   - **Path check:** `abs(p)` rejects (throws `Error("unsafe path …")`) absolute paths and any
     `..` or empty segment (`""` itself means root). Join with `${root}/${p}`.
   - **`read`:** `Deno.readFile`, decode with `new TextDecoder("utf-8", { fatal: true })`;
     `null` on `Deno.errors.NotFound`, on a directory, or on a decode error.
   - **`readBytes`:** the bytes, or null.
   - **`write` / `writeBytes`:** `Deno.mkdir(dir, { recursive: true })`, write
     `${dir}/.${name}.riftboard-tmp`, then `Deno.rename` to the target. `writeBytes` returns
     `true`.
   - **`remove`:** `Deno.remove` (false on NotFound), then prune empty parent dirs up to (not
     including) root.
   - **`list`:** `Deno.readDir` names sorted; `[]` on NotFound.
   - **`isFile`:** `(await Deno.stat(abs)).isFile`; false on error.
   - **`isDeleted`:** false (a local dir keeps no tombstones).
   - **`mtime`:** `stat.mtime?.getTime() ?? null`; null on error.
2. **`cli/cliEvents.ts`**:
   ```ts
   import { eventLine, eventsDir, logPath, nextSegmentSeq, planAppend, segmentPath } from "../src/eventLog.ts";
   import type { BoardFs } from "../src/boardCore.ts";
   /** The CLI's device id for `author`: sha256("riftboard\0" + author), hex — one log file per
    *  agent. A file name only: the local `riftpipe connect` signs what it pushes (decision 13). */
   export async function deviceIdFor(author: string): Promise<string> {
     const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(`riftboard\0${author}`));
     return [...new Uint8Array(d)].map((b) => b.toString(16).padStart(2, "0")).join("");
   }
   /** A boardCore `logEvent` appending to `<project>/events/<device>.jsonl` (`events/` for
    *  project ""), rotating at 16 KiB like the browser, every line carrying `author`. */
   export function cliEventLogger(fs: BoardFs, device: string, author: string, now = () => new Date().toISOString()) {
     return async (kind: string, data: Record<string, unknown>, project: string): Promise<void> => {
       const line = eventLine(now(), device, kind, { ...data, author });
       const path = logPath(project, device);
       const planned = planAppend((await fs.read(path)) ?? "", line);
       if (planned.archive !== null) {
         await fs.write(segmentPath(project, device, nextSegmentSeq(await fs.list(eventsDir(project)), device)), planned.archive);
       }
       await fs.write(path, planned.active);
     };
   }
   ```
3. **`cli/config.ts`**: pure, with env and file reader injected.
   ```ts
   export interface Resolved { dir: string; author: string | null; configPath: string }
   /** Where riftboard works and as whom: --dir / --author flags, then RIFTBOARD_DIR /
    *  RIFTBOARD_AUTHOR, then the config file (`dir = "…"`, `author = "…"`), then dir = ~/boards. */
   export function resolveConfig(flags: { dir?: string; author?: string }, env: Record<string, string | undefined>, readConfig: (path: string) => string | null): Resolved
   ```
   - Config path: `env.RIFTBOARD_CONFIG` ?? `${env.XDG_CONFIG_HOME ?? `${env.HOME}/.config`}/riftboard/config.toml`.
   - Parse with `parseRawRow` from `../../../npm/src/rows.ts`, then unquote: strip one pair of
     surrounding `"` and unescape `\\`, `\"`.
   - Expand a leading `~/` with `env.HOME`.
   - `author` is trimmed; empty means null.
4. **`cli/plumbing.test.ts`** (`Deno.makeTempDir`, cleaned up with `Deno.remove(dir, {recursive:true})`):
   - denoFs: write `a/b/c.md`, read it back, `list("a")` → `["b"]`, `isFile`, then remove →
     `list("")` → `[]` (pruned). No `.riftboard-tmp` file is left behind. `read("../x")` throws.
   - cliEventLogger: two appends with project `"alpha"` → `alpha/events/<dev>.jsonl` has 2 JSON
     lines with `author:"agent-1"`, the `kind`s, and no `project` field; nothing is written under
     `events/`. Then write a 16 KiB `alpha/events/<dev>.jsonl` and append → `alpha/events/<dev>.000001.jsonl`
     exists and the active file holds 1 line. One append with project `""` lands in `events/<dev>.jsonl`.
   - `deviceIdFor("a")` is 64 hex chars, stable, and `!== deviceIdFor("b")`.
   - resolveConfig:
     - flags beat env, which beats config;
     - defaults are `${HOME}/boards` and `null`;
     - `~/x` expands;
     - a config text `dir = "~/b"\nauthor = "bot"\n` is honoured.

**Check:** `deno test --allow-read --allow-write --allow-env cli/` passes, and `deno test src/`
still passes.
**Commit:** `riftboard: disk file API, agent event log writer, dir/author config resolution`

## Step 18: riftboard query helpers (filter, sort, format)

Depends on step 10 (the Card type with tags). **Files:** new `cli/query.ts`, `cli/query.test.ts`.

```ts
import type { Card } from "../src/boardFormat.ts";
export type CardRow = Card & { project: string; updated: string | null };
export interface Filter { projects: string[] | null; columns: string[]; tags: string[]; noTags: string[]; done: boolean | null }
export type SortBy = "board" | "position" | "updated" | "title";
/** Cards matching ALL of: in one of `projects` (null = any), in one of `columns` (exact name;
 *  empty = any), carrying every tag in `tags`, none in `noTags`, and `done` (null = either). */
export function filterCards(rows: CardRow[], f: Filter): CardRow[]
/** Sorted copy. board = project slug, then the column's index in that board (`columnOrder`,
 *  unknown columns last), then position, then id. position = position, project, id.
 *  updated = updated time, then id. title = title (localeCompare), then id. `desc` reverses
 *  the order, EXCEPT that cards with a null `updated` always come last (asc and desc). */
export function sortCards(rows: CardRow[], by: SortBy, desc: boolean, columnOrder: Record<string, string[]>): CardRow[]
/** One line: `alpha/tk_1234abcd  [Todo]  ·  Fix login  #bug  #ungroomed` (✓ for done). */
export function formatCardLine(r: CardRow): string
/** The JSON shape of a card row. */
export function cardJson(r: CardRow): Record<string, unknown> // {project, id, title, column, position, done, tags, updated}
```
`formatCardLine` = `` `${r.project}/${r.id}  [${r.column}]  ${r.done ? "✓" : "·"}  ${r.title}` `` + `r.tags.map((t) => "  #" + t).join("")`.
Each tag is preceded by two spaces, exactly as in that expression.

**Tests:** build 5 rows across `alpha`, `beta`, `gamma`, with mixed columns, done flags, tags and
updated values. Assert:
- `{projects:["alpha"], columns:["Todo"], tags:[], noTags:["ungroomed"], done:false}` returns
  exactly the expected ids (this is "not done, groomed, Todo, project alpha");
- `tags:["bug","p1"]` requires both tags;
- `projects:null` spans all boards;
- `sortCards` board order uses `columnOrder`;
- `sortCards(rows, "updated", true, …)` puts the newest first and the null-`updated` rows last;
  ascending puts the oldest first and null rows also last;
- `formatCardLine` exact string for one row (e.g. `alpha/tk_1234abcd  [Todo]  ·  Fix login  #bug  #ungroomed`).

**Check:** `deno test --allow-read --allow-write --allow-env cli/` passes.
**Commit:** `riftboard: combinable card filters, sorting, line/JSON formatting`

## Step 19: riftboard CLI read commands (`projects`, `list`, `show`) and the entry point

Depends on steps 17 and 18. **Files:** new `cli/riftboard.ts`, new `cli/riftboard.test.ts`,
`projects/kanban/deno.json`.

1. **`cli/riftboard.ts`**:
   ```ts
   // riftboard — the kanban CLI for coding agents. Reads and writes a LOCAL board-tree dir (the one
   // a local `riftpipe connect <link> <dir>` keeps in sync); never talks to a server. Same domain
   // code as the web app (src/boardCore.ts), so it writes the exact files the browser writes.
   export interface Io {
     env: Record<string, string | undefined>;
     out(s: string): void;          // one line, no trailing newline needed
     err(s: string): void;
     readStdin(): Promise<string>;
     readFile(path: string): Promise<string>;
     readConfig(path: string): string | null;
   }
   export async function run(argv: string[], io: Io): Promise<number>
   if (import.meta.main) {
     const code = await run(Deno.args, {
       env: Deno.env.toObject(),
       out: (s) => console.log(s),
       err: (s) => console.error(s),
       readStdin: () => new Response(Deno.stdin.readable).text(),
       readFile: (p) => Deno.readTextFile(p),
       readConfig: (p) => { try { return Deno.readTextFileSync(p); } catch { return null; } },
     });
     Deno.exit(code);
   }
   ```
   **Argument parsing** is a hand-written loop with no dependency.
   - **Value flags:** `--dir --author --column --columns --tag --no-tag --sort --limit --title
     --description --description-file --append --append-file --section --add-tag --remove-tag --file`.
   - **Repeatable** (collected into arrays): `--column --tag --no-tag --add-tag --remove-tag`.
   - **Booleans:** `--json --all --done --open --groomed --ungroomed --desc --description-stdin
     --append-stdin --stdin --help`.
   - Anything else starting with `--` → usage error.
   - Everything else is positional: `[command, ...rest]`.

   Unknown command or `--help`/no command: print `USAGE` (below) and return 2, or 0 for `--help`.

   **Setup:**
   1. `resolveConfig({dir, author}, io.env, io.readConfig)`.
   2. If `dir` doesn't exist (`Deno.stat` fails), err
      `riftboard: <dir> doesn't exist — start the local sync copy first (riftpipe connect '<share-link>' <dir>; see docs/riftboard-cli.md)`
      and return 1.
   3. Build `fs = denoFs(dir)`.
   4. Build `board = createBoard({ fs, boardId: () => "riftboard", logEvent })` (no
      `migrateVotes`: the CLI leaves root votes in place, decision 2).
      `logEvent` is `cliEventLogger(fs, await deviceIdFor(author), author)` when an author is set,
      else a function that throws `Error("set --author, RIFTBOARD_AUTHOR or author in the config — writes are attributed")`.
   5. Wrap every command in try/catch: an `Error` → `riftboard: <message>`, return 1.
   6. After any command, `await board.flushPendingEdits()`.

   **Helpers:**
   - **`project(name)`:** check `name` is in `listProjects()` slugs, else throw
     `no project “<name>” in <dir> (riftboard projects lists them)`.
   - **`loadRows(projects: string[])`:** for each project, `getBoard(p)`. Rows are
     `{ ...card, project: p, updated }` with
     `updated = max(mtime(card.md), mtime(row.toml))` as ISO, or null. Also return `columnOrder[p] = board.columns`.
   - **`card(projectName, id)`:** `getCardDetail(p, id)` or throw `no card <id> in <projectName>`.

   **Commands:**
   - **`projects`:** per project, a line `` `${slug.padEnd(20)} ${title}  (${n} cards, ${open} open)` ``.
     No project → no lines, code 0.
     With `--json`, one JSON line each: `{project, title, columns, cards, open}`.
   - **`list [<project>...] [--all]`:** no projects or `--all` means every project.
     - Filter: `{ projects: chosen, columns: flags.column, tags: [...flags.tag, ...(flags.ungroomed ? [UNGROOMED] : [])], noTags: [...flags["no-tag"], ...(flags.groomed ? [UNGROOMED] : [])], done: flags.done ? true : flags.open ? false : null }`.
       Both `--done` and `--open` → usage error 2. Tags pass through `normalizeTag`.
     - Then `sortCards(rows, flags.sort ?? "board", flags.desc, columnOrder)`; an invalid `--sort`
       → usage 2. Then `--limit n`.
     - Output `formatCardLine` per row, or `JSON.stringify(cardJson(r))` per line with `--json`.
       An empty result prints nothing and returns 0.
   - **`show <project> <id>`:** human output:
     ```
     <proj>/<id>  [<column>]  open|done
     # <title>
     tags: #a #b            (or "tags: (none)")
     updated: <iso|unknown>

     <description, or "(no description)">

     comments (<n>):
     - <ts> <author>: <first line of text>  (subsequent lines indented 2 spaces)
     attachments: <names comma-separated>   (omit the line if none)
     ```
     With `--json`: `{...cardJson(row), description, comments: [{id, author, ts, text}], attachments: [names]}`.

   **`USAGE` text** (exact):
   ```
   riftboard — kanban CLI for coding agents (works on a local, riftpipe-synced board dir)

   usage: riftboard [--dir <boards>] [--author <name>] [--json] <command> …

   read:
     projects                                list the boards (one per project dir)
     list [<project>…|--all] [filters] [--sort board|position|updated|title] [--desc] [--limit N]
          filters (all combine): --column C (repeat = any of)  --tag T / --no-tag T (repeat = all of)
                                 --open | --done   --groomed (= --no-tag ungroomed) | --ungroomed
     show <project> <id>                     a card with its description and comments
   write (need --author / RIFTBOARD_AUTHOR):
     create <project> --title T [--column C] [--description D | --description-file F | --description-stdin]
            [--add-tag T]… [--groomed]       new card; tagged #ungroomed unless --groomed
     edit <project> <id> [--title T] [--description D | --description-file F | --description-stdin]
            [--append TEXT | --append-file F | --append-stdin] [--section HEADING]
            [--add-tag T]… [--remove-tag T]… [--groomed | --ungroomed] [--column C] [--done | --open]
     move <project> <id> <column>
     done <project> <id>     reopen <project> <id>
     tag <project> <id> <tag>…     untag <project> <id> <tag>…
     comment <project> <id> (<text> | --file F | --stdin)
   projects (need --author too):
     project create <slug> [--title T] [--columns Todo,Doing,Done]   a new board (e.g. for a new repo)
     project rename <slug> --title T         change a board's title (its slug never changes)
     migrate                                 move an old single board at the tree root into a project

   dir:    --dir, else $RIFTBOARD_DIR, else `dir` in ~/.config/riftboard/config.toml, else ~/boards
   author: --author, else $RIFTBOARD_AUTHOR, else `author` in the config file
   ```
   Write commands not implemented yet (steps 20–22) return 2 with `riftboard: <cmd> not implemented yet`.
2. **`deno.json`** `tasks`: add
   `"riftboard": "deno run --allow-read --allow-write --allow-env cli/riftboard.ts"` and
   `"riftboard:compile": "deno compile --allow-read --allow-write --allow-env -o dist-cli/riftboard cli/riftboard.ts"`.
   Add `dist-cli/` to `projects/kanban/.gitignore`.
3. **`cli/riftboard.test.ts`**: a fixture helper.
   - It makes a temp dir and builds a `createBoard` over `denoFs(dir)` (a no-op logger) to write
     `alpha` and `beta` (via `createProject`) with cards:
     - `alpha`: Todo "a1" tags `[ungroomed]`, Todo "a2" no tags, Doing "a3" done;
     - `beta`: Todo "b1".
   - `runCli(args)` calls `run(["--dir", dir, ...args], io)` with `io` collecting `out`/`err`
     lines, `env: { HOME: dir }`, and `readConfig: () => null`. It returns `{ code, out, err }`.
   - Tests:
     - `projects` lists `alpha` and `beta`;
     - `list alpha --column Todo --groomed --open --json` → exactly a2;
     - `list --all --ungroomed` → a1 only;
     - `list --tag nope` → empty, code 0;
     - `list --done --open` → code 2;
     - `show alpha <a1id> --json` has `tags:["ungroomed"]` and `comments:[]`;
     - `show nope x` → code 1 with "no project";
     - `--dir /nonexistent list` → code 1 with "doesn't exist".

**Check:** `deno test --allow-read --allow-write --allow-env cli/` passes,
`deno check cli/riftboard.ts` passes, and
`deno task riftboard --help` prints the usage and exits 0.
**Commit:** `riftboard: CLI entry, projects / list (combinable filters, sort) / show`


## Step 20: riftboard simple writes (`create`, `move`, `done`, `reopen`, `tag`, `untag`, `comment`)

Depends on step 19. **Files:** `src/boardCore.ts` (adds `moveCard`), `src/board.ts`,
`src/boardCore.test.ts`, `cli/riftboard.ts`, `cli/riftboard.test.ts`.

1. **`boardCore.ts`**: add and return `moveCard`. Do not touch App.tsx, which keeps its own
   moveToColumn.
   ```ts
   /** Move card `id` to the bottom of `column` (must be one of its board's columns). */
   const moveCard = async (project: string, id: string, column: string): Promise<Card> => {
     const b = await getBoard(project);
     if (!b.columns.includes(column)) throw new Error(`no column “${column}” (columns: ${b.columns.join(", ")})`);
     const card = b.cards.find((c) => c.id === id);
     if (!card) throw new Error(`no card ${id}`);
     if (card.column === column) return card;
     const end = b.cards.filter((c) => c.column === column).reduce((m, c) => Math.max(m, c.position), 0) + 1;
     return await patchCard(project, id, { column, position: end });
   };
   ```
   Export it from `board.ts`'s destructuring. Test: a move to `"Nope"` rejects, and a move to
   Doing sets `column = "Doing"` and a position past the column's max.
2. **`riftboard.ts` commands.** All require an author: call a `needAuthor()` guard before any
   write. After each, print the resulting card (as `formatCardLine`, or `cardJson` with `--json`).
   - **`create <project> --title T`:**
     - `--title` is required (usage error 2 otherwise);
     - `--column` must be in the board's columns, else throw a "no column" error; it defaults to
       the first column;
     - description = `--description` | contents of `--description-file` (`io.readFile`) |
       `--description-stdin` (`io.readStdin()`), using at most one (usage 2 if several);
     - tags = `--add-tag`s plus `UNGROOMED` unless `--groomed`;
     - call `board.addCard(p, column, title, { tags, description })`.
   - **`move <project> <id> <column>`:** `board.moveCard`.
   - **`done` / `reopen <project> <id>`:** `board.patchCard(p, id, { done: true|false })`, after
     checking the card exists.
   - **`tag` / `untag <project> <id> <tag>…`:** `board.setTags(p, id, tags, [])` /
     `(p, id, [], tags)`.
   - **`comment <project> <id> (text | --file F | --stdin)`:** check the card exists, take the text
     from exactly one source (empty → usage 2), and call `board.addComment(p, id, text, author)`.
     Print `commented on <proj>/<id>`.
3. **Tests** (with `--author agent-1`):
   - `create alpha --title "new" --add-tag bug` writes
     `alpha/tickets/<id>/row.toml` containing `tag-bug = true` and `tag-ungroomed = true`;
     `card.md` === `"# new\n"`;
   - `alpha/events/<deviceIdFor("agent-1")>.jsonl` has a `card.create` line with
     `author:"agent-1"` and no `project` field, and the tree-level `events/` dir doesn't exist;
   - `create alpha --title g --groomed` has no `tag-ungroomed`;
   - `create alpha --title x --column Nope` → code 1;
   - `create alpha --title x` without an author → code 1 with "set --author";
   - `move alpha <id> Doing` → row.toml `column = "Doing"`;
   - `done` → `done = true`;
   - `comment alpha <id> "looks good"` → a file under `comments/` named `<ts>__agent-1.md`
     with content `looks good`;
   - `tag`/`untag` round-trip.

**Check:** both test commands pass, and `deno check cli/riftboard.ts` and
`deno check src/index.tsx` pass.
**Commit:** `riftboard: create (ungroomed by default) / move / done / reopen / tag / untag / comment`


## Step 21: `riftboard edit`, the one-command grooming path

Depends on step 20. **Files:** `src/boardFormat.ts`, `src/boardFormat.test.ts` (new),
`cli/riftboard.ts`, `cli/riftboard.test.ts`.

1. **`boardFormat.ts`**: add
   ```ts
   /** `description` with a block appended after a blank line: `## <heading>\n\n<text>` when a
    *  heading is given, else `<text>`. Trailing whitespace trimmed; an empty base gives the block. */
   export function appendSection(description: string, text: string, heading?: string): string {
     const block = heading && heading.trim() ? `## ${heading.trim()}\n\n${text.trim()}` : text.trim();
     const base = description.replace(/\s+$/, "");
     return base ? `${base}\n\n${block}` : block;
   }
   ```
   Tests (new `src/boardFormat.test.ts`):
   - `appendSection("", "x")==="x"`;
   - `appendSection("a\n\n", "b")==="a\n\nb"`;
   - `appendSection("a", " notes ", "Grooming")==="a\n\n## Grooming\n\nnotes"`.
2. **`riftboard.ts` `edit <project> <id> …`.** Usage error 2 if no change flag is given, or if
   more than one description source or more than one append source is given.
   1. `needAuthor()`; `const cur = await card(projectName, id)`, the current detail.
   2. `let title = flags.title !== undefined ? flags.title.trim() : cur.title`. An empty
      `--title` → usage 2.
   3. `let description = cur.description`. If a description source is given, replace it with
      that source's text, trimmed at the end (`--description` | `readFile(--description-file)` |
      `readStdin()`).
   4. If an append source is given (`--append` | `readFile(--append-file)` | `readStdin()` for
      `--append-stdin`), set `description = appendSection(description, text, flags.section)`.
      `--section` without an append source → usage 2. `--description-stdin` and
      `--append-stdin` together → usage 2.
   5. If `--column` is given, call `board.moveCard(p, id, column)` first. It validates and throws
      on an unknown column, before any other write.
   6. Build `patch: Partial<Card> & { description?: string } = {}`:
      - `title` only if `title !== cur.title`;
      - `description` only if `description !== cur.description`;
      - `done: true/false` for `--done`/`--open` (both → usage 2), only if it differs.

      If the patch has keys, call `board.patchCard(p, id, patch)`. This is the same path as the
      web drawer: card.md is rewritten only when the text changed, and only the named row fields
      are patched.
   7. Tags:
      - `add = [...flags["add-tag"], ...(flags.ungroomed ? [UNGROOMED] : [])]`;
      - `remove = [...flags["remove-tag"], ...(flags.groomed ? [UNGROOMED] : [])]`;
      - `--groomed` with `--ungroomed` → usage 2;
      - if either is non-empty, `board.setTags(p, id, add, remove)`.
   8. `await board.flushPendingEdits()`. This logs `card.edit` (`field: "title"` with `value`;
      `field: "description"`) now, instead of after the 1.5 s settle.
   9. Print the card like `show`, or JSON with `--json`.
3. **Tests** (`riftboard.test.ts`, author `agent-1`, card a1 in alpha with tags `[ungroomed]` and
   description `""`):
   1. **Full groom in one command:**
      `edit alpha <a1> --title "A1 groomed" --description "Do X." --append "Check Y." --section "Acceptance" --add-tag p1 --groomed`.
      Expect:
      - code 0;
      - `card.md` === `"# A1 groomed\n\nDo X.\n\n## Acceptance\n\nCheck Y.\n"`;
      - row.toml has `tag-p1 = true`, no `tag-ungroomed`, and unchanged `column`/`position`/`done`
        lines;
      - `alpha/events/<dev>.jsonl` has `card.edit` field title (value `"A1 groomed"`), `card.edit`
        field description, and a `card.tag` `{added:["p1"],removed:["ungroomed"]}`, all with
        `author:"agent-1"`;
      - `list alpha --groomed --column Todo --json` now includes a1.
   2. `--description-file` (a temp file) replaces the description.
   3. `--description-stdin` uses `io.readStdin` (the test io returns a fixed string).
   4. A tag-only edit (`--add-tag bug`) leaves `card.md` bytes and mtime untouched: compare the
      content, and check no `card.edit` event was appended.
   5. A concurrent row edit survives. Write `x-reviewer = "ann"` into row.toml by hand (a field
      "a peer" set), then `edit … --groomed`. That line is still there byte-for-byte (Table.patch
      only touches named keys).
   6. `edit alpha <a1>` with no flags → 2; `--groomed --ungroomed` → 2;
      `--column Nope` → 1, and nothing else was written (card.md unchanged).

**Check:** `deno test src/` and `deno test --allow-read --allow-write --allow-env cli/` pass, and
`deno check cli/riftboard.ts` passes.
**Commit:** `riftboard: edit — title/description (set, file, stdin, append section), tags, --groomed, column, done in one command`


## Step 22: `riftboard project create|rename` and `riftboard migrate`

Depends on step 21. **Files:** `cli/riftboard.ts`, `cli/riftboard.test.ts`.

Agents may create a board (e.g. for a new repo) and retitle it (decision 11). All three commands
are writes: call `needAuthor()` first; their events go to the project's own log with `author`.

1. **`project create <slug> [--title T] [--columns A,B,C]`**:
   - `<slug>` is required (usage 2 without it) and taken as given: no slugify (an agent passes
     the exact dir name). Invalid or reserved slugs, an existing project and a bad column list are
     `Error`s from `createProject` → code 1 with its message.
   - columns = `parseColumnList(flags.columns)` when `--columns` is given (its `Error` → code 1),
     else `DEFAULT_COLUMNS` (import it from `../src/boardFormat.ts`; `parseColumnList` from
     `../src/projects.ts`).
   - `await board.createProject(slug, flags.title ?? "", columns)`.
   - Prints `` `created ${slug}  “${title}”  columns: ${columns.join(", ")}` `` (title = the
     `--title` trimmed, or the slug when blank), or with `--json`
     `{"project": slug, "title": title, "columns": columns}`.
2. **`project rename <slug> --title T`**: `project(slug)` (the existence check), `--title`
   required and non-blank (usage 2), then `board.renameProject(slug, title)`. Prints
   `` `renamed ${slug} → “${title.trim()}”` `` or `{"project","title"}` JSON.
3. **`project`** with no sub-command or another word → usage 2.
4. **`migrate`**: `const r = await board.migrateRootBoard();`. Prints
   `` `migrated the root board into ${r.slug} (${r.cards} card${r.cards === 1 ? "" : "s"})` ``, or
   `nothing to migrate` when `r` is null; code 0 either way. With `--json`: `{"project": r.slug, "cards": r.cards}`
   or `{"project": null, "cards": 0}`. When the tree root has a `votes.wal`, add a second line
   `root votes.wal left in place (its votes aren't carried over by the CLI — open the board in the web app to carry them)`
   (only in the non-JSON output).
5. **A root-board hint.** In `projects` and `list` (step 19), when the tree root has a `board.md`
   or a non-empty `tickets/`, also `io.err` once:
   `riftboard: an old single board is at the tree root — run "riftboard migrate" (or open the web app) to move it into a project`.
   The command's output and exit code are unchanged.
6. Remove the "not implemented yet" stubs for these commands.
7. **Tests** (`riftboard.test.ts`, `--author agent-1` unless noted):
   - `project create gamma --title "Gamma App" --columns "Backlog, Now"` → code 0; `gamma/board.md`
     === `"# Gamma App\n\n- Backlog\n- Now\n"`; `gamma/events/<deviceIdFor("agent-1")>.jsonl`
     has one `project.create` line `{title:"Gamma App", columns:["Backlog","Now"], author:"agent-1"}`;
     then `projects` lists gamma and `create gamma --title x --column Now` works.
   - `project create delta` → `delta/board.md` === `"# delta\n\n- Todo\n- Doing\n- Done\n"`.
   - `project create alpha` → 1 with "already exists"; `project create Bad` → 1;
     `project create events` → 1; `project create x --columns "A,A"` → 1; `project create` → 2;
     `project create zeta` without an author → 1 with "set --author".
   - `project rename alpha --title "Alpha 2"` → `alpha/board.md` starts `"# Alpha 2\n"` and keeps
     its `- Todo` line; a `project.rename` line in `alpha/events/…`; `project rename alpha` → 2;
     `project rename nope --title x` → 1 with "no project".
   - `project` → 2; `project delete alpha` → 2.
   - **migrate:** in a fresh fixture dir, write root `board.md` = `"# Old Thing\n\n- Todo\n"`,
     `tickets/tk_old00001/card.md` = `"# old\n"`, `tickets/tk_old00001/row.toml` =
     `'column = "Todo"\ndone = false\nposition = 0\n'` and `votes.wal` = `"x\n"`. Then:
     - `list --all` → code 0, err contains `riftboard migrate`;
     - `migrate` → code 0, out[0] === `migrated the root board into old-thing (1 card)`, out[1]
       starts `root votes.wal left in place`;
     - `old-thing/board.md` === `"# Old Thing\n\n- Todo\n"`, `old-thing/tickets/tk_old00001/card.md`
       === `"# old\n"`; the root `board.md` and `tickets/tk_old00001/` are gone; root `votes.wal`
       is still there;
     - `old-thing/events/<dev>.jsonl` has a `project.migrate` line `{title:"Old Thing", cards:1}`;
     - a second `migrate` prints `nothing to migrate`, code 0; `list --all` has no err line.

**Check:** `deno test --allow-read --allow-write --allow-env cli/` passes and `deno check cli/riftboard.ts`
passes.
**Commit:** `riftboard: project create / rename (agents may make a board for a new repo), migrate an old root board`

## Step 23: riftboard docs, install, and the local sync service

Depends on step 22. **Files:** new `docs/riftboard-cli.md`.

Write the agent-facing doc with these sections, each with exact commands:
1. **What it is.** `riftboard` reads and writes the local `boards/` dir; a local
   `riftpipe connect` process syncs it; it never talks to hal or any server.
2. **Install.**
   - Option A (binary on PATH, recommended): from the repo,
     `cd projects/kanban && deno task riftboard:compile && install -m 755 dist-cli/riftboard ~/.local/bin/riftboard`
     (make sure `~/.local/bin` is on `PATH`).
   - Option B (tracks the repo checkout):
     `deno install -g -f -n riftboard --allow-read --allow-write --allow-env projects/kanban/cli/riftboard.ts`
     (installs into `~/.deno/bin`).
   - Install `riftpipe` itself with `cargo install --path .` from the repo root.
3. **Where the boards dir is.** The precedence: `--dir` > `RIFTBOARD_DIR` > the config file
   `~/.config/riftboard/config.toml` (`dir = "~/boards"`, `author = "claude-myapp"`) >
   `~/boards`. Include an example config.
4. **Keep a local synced copy running.**
   - One-off: `riftpipe connect '<share-link>' ~/boards`. Quote it: the link holds `#`; the
     `?p=…` part doesn't matter.
   - For a claimed restricted board add `--restricted --name "<machine>"` and approve the device in
     the browser. **The approval is what lets riftboard's writes through**: riftboard only writes
     files; this `riftpipe connect` process pushes them signed (and, on a sealed board, sealed)
     with its own device key. Until it is approved — or on a view-only grant — its peers drop every
     local edit, cards and events alike. riftboard's `events/<id>.jsonl` file name (sha256 of
     `riftboard\0<author>`) is not a key; nothing checks it against the signer (decision 13).
   - **macOS launchd:** a full `~/Library/LaunchAgents/dev.riftpipe.boards.plist`:
     - `Label` = `dev.riftpipe.boards`;
     - `ProgramArguments` = [`/Users/<you>/.cargo/bin/riftpipe`, `connect`, `<share-link>`,
       `/Users/<you>/boards`];
     - `RunAtLoad` true, `KeepAlive` true;
     - `StandardErrorPath` `/tmp/riftpipe-boards.log`.

     Load it with `launchctl load ~/Library/LaunchAgents/dev.riftpipe.boards.plist`.
   - **Linux systemd (user):** `~/.config/systemd/user/riftpipe-boards.service` with
     - `[Unit] Description=riftpipe boards sync`;
     - `[Service] ExecStart=%h/.cargo/bin/riftpipe connect '<share-link>' %h/boards`,
       `Restart=always`, `RestartSec=5`;
     - `[Install] WantedBy=default.target`.

     Enable it with `systemctl --user enable --now riftpipe-boards` (and `loginctl enable-linger $USER`
     on a headless box).
5. **Rules for agents** (bold, at the top of the section):
   - work only in your own project: always pass `<project>` and never use `--all` for writes;
     you may create a board for a new repo (`riftboard project create <repo-slug> --title "…"`)
     and then work only in it;
   - always set `--author` (or `RIFTBOARD_AUTHOR`) to a name unique to you; one events log per
     author;
   - don't touch other projects' dirs, the tree-level `events/`, or `riftpipe.toml`;
   - if riftboard says an old single board is at the tree root, run `riftboard migrate` once (or
     ask the owner).
6. **Recipes.**
   - "groomed, open Todo cards in my project":
     `riftboard list myapp --column Todo --groomed --open --sort position`;
   - "what needs grooming": `riftboard list myapp --ungroomed`;
   - the one-command groom:
     `riftboard edit myapp tk_1234abcd --title "…" --description-file plan.md --append "…" --section "Notes" --add-tag p1 --groomed`;
   - a board for a new repo: `riftboard project create myapp --title "My App" --columns "Todo,Doing,Review,Done"`;
   - create: `riftboard create myapp --title "…" --description-stdin < notes.md`;
   - pick up a card: `riftboard move myapp <id> Doing`, then `riftboard comment … "started"`,
     then `riftboard done …`;
   - JSON for scripts: `--json`, one object per line;
   - the raw alternative: `riftpipe query ~/boards/myapp tickets --where tag-ungroomed=true`.
7. **What it writes.** It uses the same files and formats as the web app:
   - `<project>/tickets/<id>/card.md`;
   - `row.toml` (per-field merge; tags = `tag-<name> = true`);
   - `comments/<ts>__<author>.md`;
   - `<project>/board.md` (`project create` / `project rename`);
   - `<project>/events/<device>.jsonl` (the project's history), which carries `author`.

   Edits go through the same text-merge and per-field row path, so a concurrent browser edit
   isn't clobbered; the CLI only writes what changed. `riftboard migrate` moves an old root board
   into a project, which peers see as the root files deleted and the project's created (riftpipe
   has no rename); it leaves a root `votes.wal` in place.

**Check:** `grep -c "riftboard" projects/kanban/docs/riftboard-cli.md` ≥ 10. Every command in the
"Recipes" section runs against a fixture. Create one with
`cd projects/kanban && deno eval` (or reuse the test fixture); at minimum,
`deno task riftboard -- --dir /tmp/rb-check list` on an empty dir created with
`mkdir -p /tmp/rb-check` exits 0, and
`deno task riftboard -- --dir /tmp/rb-check --author check project create demo` creates
`/tmp/rb-check/demo/board.md`.
**Commit:** `docs: riftboard CLI for agents — install, boards dir, local sync service, rules, recipes`


## Step 24: kanban docs: multi-board, migration, per-project history, tags, riftboard

Depends on everything above. **Files:** `projects/kanban/README.md`, `docs/planned.md`,
`docs/data-model.md`, `docs/app-and-frontends.md`.

1. **README.md**:
   - Add a section "## Projects (every board is a project)" after "The board is just files". It
     shows the layout:
     ```
     boards/                 # one synced tree (riftpipe connect <link> ./boards)
       <project>/            # one dir per board: board.md, tickets/, votes.wal,
         events/             #   and the board's own history (<device>.jsonl)
       events/               # tree-level history: sign-in / access (auth.*) events only
     ```
     It also covers:
     - there is no board at the root; a new tree opens on "Create your first board", and
       "New project" adds more;
     - the routes `?p=<slug>` (one board) and no param (the All view);
     - the All view (union columns, chips, filter, add asks for the project);
     - the slug never changes, and Rename only changes the title;
     - **upgrading an old single board:** the app (on load) or `riftboard migrate` moves a root
       `board.md` + `tickets/` into `<slug>/` (slug from its title, else `main`). The move syncs
       as a delete plus a create, so peers still on an older version see their board emptied:
       upgrade every peer together. The web app carries the root votes over (two browsers
       migrating at the same moment could double them); the CLI leaves the root `votes.wal`;
     - history is per project; the All view merges every log;
     - an agent for project X works only in `boards/X/` and uses
       `riftpipe query boards/X tickets --where column=Todo` or `riftboard`; it may create a
       board for a new repo with `riftboard project create`;
     - a link to `docs/riftboard-cli.md`.
   - Replace `riftpipe query board tickets` examples with `riftpipe query board/riftpipe-kanban tickets`
     only where the text is about a single board; keep `riftpipe query board tickets` where it
     relies on the `[[table]]` hint in `board/riftpipe.toml` (it points at `riftpipe-kanban/tickets`).
   - Tags: one paragraph, with `tag-<name> = true` and `ungroomed`.
   - Fix the comment file pattern to `comments/<ts>__<author>.md` everywhere in the README.
2. **planned.md**:
   - Delete the "**Multi-board** — falls out of …" bullet under "Later / optional".
   - Add Status bullets: **Multi-board / projects** (every board a project, migration),
     **Per-project history** (`<project>/events/`, generic log dirs in `web/src/events.rs`),
     **Tags + grooming**, **riftboard CLI** (each one or two lines, pointing at the README /
     riftboard doc).
   - Add a TODO bullet: "Project delete / slug rename; move a card between projects; a rename
     primitive in riftpipe so a migration isn't delete + create".
3. **data-model.md**:
   - In "Layout", show the `<project>/` level, `<project>/events/` and the tree-level `events/`.
   - In the event-log section, say: logs live in `events/` (tree-level: auth) and
     `<project>/events/` (everything about that board, incl. `mesh.merge`/`mesh.delete` for its
     paths); `readEvents` stamps `scope`; events carry no `project` field.
   - Replace `labels = ["bug", "p1"]` in the row.toml example with `tag-bug = true` /
     `tag-p1 = true` lines, plus a short "Tags" subsection explaining the merge rule (decision 8)
     and why not an array.
   - Comments are `<ts>__<author>.md`.
4. **app-and-frontends.md**: add a short "## riftboard (agent CLI)" section that links to
   `riftboard-cli.md` and says the generic `riftpipe` binary stays kanban-free (the per-dir event
   log is a generic web-lib feature, not kanban code).

**Check:**
- `grep -n "Multi-board" projects/kanban/docs/planned.md` shows only the Status entry;
- `grep -rn "labels = \[" projects/kanban/docs` prints nothing;
- `grep -rn "<ts>-<author>" projects/kanban` prints nothing;
- `grep -rni "main board\|ROOT_PROJECT" projects/kanban/README.md projects/kanban/docs projects/kanban/src projects/kanban/cli`
  prints nothing;
- `deno test src/` passes, and `bash e2e/run-multi-board.sh` and `bash e2e/run-tags.sh` pass.

**Commit:** `docs: kanban projects (no root board, migration), per-project history, tags, riftboard`

---

## Out of scope

- Deploying on `hal` (`riftpipe serve` + a host `riftpipe connect --accept ./boards`). Nothing
  here blocks it: one tree, one link, plain dirs.
- Deleting projects, renaming a project's slug or dir, and moving a card between projects.
- A rename primitive in riftpipe sync (a migration syncs as delete + create).
- Carrying root votes over in `riftboard migrate` (the web app does it).
- A tag/column filter in the URL. Filters are per-tab state.
- Any change to the `riftpipe` binary or core crates. The only riftpipe change is the generic
  per-dir event log in the web lib (`web/src/events.rs`, step 5).
- Two-browser / CLI-mesh e2e for projects. Sync is path-generic and already covered by the
  existing mesh e2es, which now run inside `my-board/` (step 16).

## Open questions (for the owner; nothing above waits on them)

1. **Per-project sharing on `hal`.** One tree means one share link and one member list for every
   project. If an agent machine should see only its own project, that needs one tree per project
   (one `riftpipe connect` per project dir), and the switcher would have to span several trees.
   This plan doesn't block it (each project already has its own dir and its own history), but
   doesn't build it either.

(The old question 1, per-project `events/` dirs, is decided: history is per project, steps 5
and 14.)
