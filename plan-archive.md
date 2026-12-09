# Plan: card archive ("Archive done cards", the archive page, `riftboard archive`)

Card: riftboard `riftpipe` / `tk_95b36fb8`. Branch `pi/archive` (worktree `riftpipe-pi-archive`, from `bc66420`).
Paths are relative to `projects/kanban/` when they start with `src/`, `cli/`, `e2e/` or `docs/`; others are
relative to the repo root. Every step is one commit on `pi/archive`. Step 8 is in the pi-kit repo.

## Design decisions (made here; workers don't revisit them)

1. **Layout.** An archived card's folder moves whole from `tickets/<id>/` to `archive/<id>/`, with the same
   files (`card.md`, `row.toml`, `comments/`, `attachments/`, `canvas/`). The archive `row.toml` keeps every
   field and gains `archived-at = "<ISO 8601>"`. Sync needs no Rust change: a file's sync class comes from its
   name (`row.toml` per-field record, `.md` text, `.png` image, else LWW: `core/src/sync.rs`
   `is_record_path`/`is_text_path`/`is_image_path`), not from its directory.
2. **When.** Only by hand: the Done column's "Archive done cards" button (every card in the Done column), or
   `riftboard archive <board>` (the same) / `riftboard archive <board> <id>` (one card, which must be in the
   Done column). Nothing archives automatically. The Done column stays.
3. **A card is archived exactly when `archive/<id>/card.md` is a file.** That check, not `tickets/`, decides:
   - the board (`getBoard`) lists `archive/` once (names plus one `isFile` each, no file contents) and skips
     those ids in `tickets/`, both as cards and as leftovers. `Board.archived` is how many there are;
   - `getCard`, `getCardDetail`, `editCard`, `setTags` treat an archived id as absent ("no card");
   - `archive/<id>/` with no `card.md` (still arriving) is not archived: the live card stays.
4. **The move**, `archiveCard`: copy every file of `tickets/<id>/` except `card.md`/`row.toml` to
   `archive/<id>/` (`.md` files as text with `read`/`write`, everything else with `readBytes`/`writeBytes`),
   then write the archive `row.toml`, then the archive `card.md` **last** (so the card counts as archived only
   once all of it is there), then delete `tickets/<id>/` with the existing `Table.delete` (card.md first,
   row.toml last), then log `card.archive {id, title}`.
   **Reopen**, `unarchiveCard`: the mirror image into `tickets/<id>/` (row first, card.md last), the card going
   to the bottom of the first column that isn't Done with `done = false` and no `archived-at`; then delete
   `archive/<id>/` (card.md first); log `card.unarchive {id, title, to}`.
5. **The design risk: another device edits the card while it is archived** (an offline peer, or a drawer open
   during the archive). riftpipe's delete rule is edit-wins: a file edited without having seen the delete
   survives and comes back as `tickets/<id>/<file>`, and a brand-new file (a late comment) is never covered by
   the delete. We **don't move** those files automatically: two online devices moving the same late edit at
   the same moment would each write it into the archive's text CRDT and duplicate it (DESIGN.md: concurrent
   inserts from different writers are both kept). Instead the archived card **reads through** its late files:
   - the board never shows them (rule 3): no half card, no "leftovers" entry, no "Remove leftovers" button
     that would delete the late edit;
   - an archived card is read with `tickets/<id>/card.md` winning over `archive/<id>/card.md` when both exist;
     its comments and attachments are the union of both folders (by file name, `tickets/` winning); its tags
     come from `tickets/<id>/row.toml` when that exists (a late tag edit), else the archive row; column,
     position and `archived-at` always come from the archive row; `done` is always `true`;
   - Reopen keeps every file already in `tickets/<id>/` (the late version) and copies only what is missing
     there, so the late edit lands in the reopened card.
   - A late **move** (a peer dragged the card out of Done) is dropped: the card stays archived; Reopen it.
   Known limit, same class as two people deleting at once: two devices pressing Archive (or Reopen) for the
   same card at the same moment can duplicate its text. Not handled.
6. **The board UI.** In the Done column of the board view (not the All view), under the column title, an
   `.archive-bar` with the button "Archive done cards" (writers only, when Done has cards; confirm first) and
   the link "Archive (N)" (when N > 0). The link opens the **archive page**: the URL gets `archive=1`
   (`?b=<slug>&archive=1`) and the page replaces the columns. It lists the archived cards newest first
   (`archived-at` descending, then Done `position` descending — later moves into Done sit lower —, then id), has
   a search box (every whitespace-separated term must appear, any case, in `title + id + #tags`) and a Reopen
   button per card (writers only). "← Board" closes it. It does not open the card drawer. A reload keeps the
   page open; switching or creating a board closes it.
7. **CLI.** `riftboard archive <board> [<id>]` (write, needs author). `list --done` adds the archived cards
   (`[Done · archived]` in the line, `"archived": true` in JSON; every JSON card row gets `archived`); `list`
   without `--done` shows live cards only. `show` falls back to the archive (first line ends
   `  archived <archived-at>`; JSON adds `archivedAt`). `reopen` of an archived card brings it back. Every
   other command on an archived card fails with `<id> is archived in <board> — riftboard reopen <board> <id>
   brings it back`. `boards` adds `, N archived` when N > 0 (JSON: `archived`).
8. **History.** `card.archive` → "archived “T”" / in the card "archived the card"; `card.unarchive` →
   "brought “T” back from the archive to <to>" / "brought back from the archive to <to>". Both are card kinds.
9. **Ids.** `unusedId` treats ids under `archive/` as taken.

## How to run checks

Build and test on hal, not the laptop (agent.md). The owner has to OK hal runs for this card before any worker
runs one. Use the slot `archive` (its first run builds from cold):

```sh
HAL_SLOT=archive deploy/hal-check.sh -- '<command>'
```

`<command>` runs at the repo root inside the dev container. The commands each step uses:

- **unit (src):** `cd projects/kanban && deno install -q && deno test -q src/`
- **unit (cli):** `cd projects/kanban && deno install -q && deno test -q --allow-read --allow-write --allow-env cli/`
- **typecheck:** `cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg && cd .. && deno install -q && deno check src/index.tsx cli/riftboard.ts`
- **bundle:** the typecheck command followed by `&& deno task build`
- **e2e:** `projects/kanban/e2e/run-archive.sh` and `projects/kanban/e2e/run-archive-sync.sh` (each builds what it needs)

Passing = exit 0 and, for deno test, `ok | N passed | 0 failed`.

## Parallelism

- Step 1 first, then step 2.
- After step 2: **steps 3 and 4 run in parallel** (step 3 touches only `cli/`, step 4 only `src/App.tsx`,
  `src/ArchivePage.tsx`, `src/styles.css`).
- After step 4: **steps 5 and 6 run in parallel** (separate new e2e files; only step 5 edits `e2e/smoke.txt`).
- **Steps 7 and 8 can run in parallel with anything** (docs only, and step 8 is in another repo), as long as they
  follow the names in this plan.

---

## Step 1 — pure archive helpers and history kinds

Files: new `src/archive.ts`, new `src/archive.test.ts`, `src/history.ts`, `src/history.test.ts`.

1. Create `src/archive.ts` (no I/O, imports only types from `./boardFormat.ts`):

   ```ts
   // The card archive's pure helpers (no I/O): names, the archived card types, the archive page's
   // order and search, and its URL param. boardCore.ts does the moving; ArchivePage.tsx shows it.
   import type { Card, CardDetail } from "./boardFormat.ts";

   /** The board folder archived cards live in: `archive/<id>/`, laid out like `tickets/<id>/`. */
   export const ARCHIVE_DIR = "archive";
   /** The archive `row.toml` field holding when the card was archived (ISO 8601). */
   export const ARCHIVED_AT = "archived-at";

   /** An archived card: `archivedAt` is its row's `archived-at` (null when missing or not a string). */
   export type ArchivedCard = Card & { archivedAt: string | null };
   export type ArchivedCardDetail = CardDetail & { archivedAt: string | null };

   /** Newest first: `archivedAt` descending (null last), then `position` descending (a later move into
    *  Done sits lower), then id ascending. A sorted copy. */
   export function sortArchived<T extends ArchivedCard>(cards: T[]): T[] {
     return [...cards].sort((a, b) => {
       if (a.archivedAt !== b.archivedAt) {
         if (a.archivedAt === null) return 1;
         if (b.archivedAt === null) return -1;
         return a.archivedAt < b.archivedAt ? 1 : -1;
       }
       if (a.position !== b.position) return b.position - a.position;
       return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
     });
   }

   /** Whether `card` matches the archive search `query`: every whitespace-separated term appears (any
    *  case) in its title, id or `#tags`. An empty query matches everything. */
   export function matchesArchiveSearch(card: Card, query: string): boolean {
     const terms = query.toLowerCase().split(/\s+/).filter((t) => t !== "");
     const hay = `${card.title} ${card.id} ${card.tags.map((t) => "#" + t).join(" ")}`.toLowerCase();
     return terms.every((t) => hay.includes(t));
   }

   /** Whether a URL query string opens the archive page (`archive` param present). */
   export function parseArchiveParam(search: string): boolean {
     return new URLSearchParams(search).has("archive");
   }

   /** `search` with the archive page open (`archive=1`) or closed (param removed); other params kept.
    *  "?…" or "". */
   export function archiveSearch(search: string, open: boolean): string {
     const q = new URLSearchParams(search);
     if (open) q.set("archive", "1");
     else q.delete("archive");
     const s = q.toString();
     return s ? `?${s}` : "";
   }
   ```

2. Create `src/archive.test.ts` (copy the `import assert from "node:assert/strict";` header style of
   `src/projects.test.ts`), with these tests:
   - `sortArchived — archived-at descending (null last), then position descending, then id`: cards (build with
     a local helper `const c = (id: string, archivedAt: string | null, position: number): ArchivedCard => ({ id, title: id, column: "Done", position, done: true, tags: [], subtasks: { done: 0, total: 0 }, archivedAt })`)
     `c("a", "2026-01-01T00:00:00.000Z", 5)`, `c("b", "2026-01-02T00:00:00.000Z", 1)`, `c("c", "2026-01-02T00:00:00.000Z", 3)`,
     `c("d", null, 9)`, `c("e", "2026-01-02T00:00:00.000Z", 3)` → ids `["c", "e", "b", "a", "d"]`; the input array is unchanged.
   - `matchesArchiveSearch — every term, any case, in title, id or #tags`: card
     `{ id: "tk_00ab12cd", title: "Fix Login bug", tags: ["p1"], … }`: `""` → true, `"login"` → true,
     `"FIX bug"` → true, `"00ab"` → true, `"#p1"` → true, `"p1 login"` → true, `"logout"` → false,
     `"login #p2"` → false.
   - `parseArchiveParam / archiveSearch`: `parseArchiveParam("?b=a&archive=1")` true, `parseArchiveParam("?b=a")`
     false; `archiveSearch("?b=a", true)` = `"?b=a&archive=1"`; `archiveSearch("?b=a&archive=1&card=tk_1", false)`
     = `"?b=a&card=tk_1"`; `archiveSearch("?archive=1", false)` = `""`; `archiveSearch("?b=a&archive=1", true)` =
     `"?b=a&archive=1"`.

3. `src/history.ts`:
   - `CARD_KINDS` (line 13): append `"card.archive", "card.unarchive"` at the end of the array.
   - `describe()`: after the `case "card.delete": {…}` block add:

     ```ts
     case "card.archive": {
       if (inCard) return "archived the card";
       return `archived ${q(typeof e.title === "string" ? e.title : titleOf(id))}`;
     }
     case "card.unarchive": {
       const to = str(e.to);
       if (inCard) return `brought back from the archive to ${to}`;
       return `brought ${q(typeof e.title === "string" ? e.title : titleOf(id))} back from the archive to ${to}`;
     }
     ```

4. `src/history.test.ts`: in `describe — board-wide (inCard=false)` add
   `describeEvent(e("card.archive", { id: "tk_1", title: "fin" }), titleOf, v, false)` = `"archived “fin”"` and
   `describeEvent(e("card.unarchive", { id: "tk_1", title: "fin", to: "Todo" }), titleOf, v, false)` =
   `"brought “fin” back from the archive to Todo"`; in `describe — in card (inCard=true)` add the same two
   events with `true` = `"archived the card"` and `"brought back from the archive to Todo"`. Also in
   `describe — in card (inCard=true)` (it defines its own `e`), assert
   `isCardEvent(e("card.archive", { id: "tk_1" }))` and `isCardEvent(e("card.unarchive", { id: "tk_1" }))` are true
   (`isCardEvent` is already imported).

Check: **unit (src)** passes.

Commit: `kanban: archive helpers (order, search, ?archive=1) and the card.archive / card.unarchive history kinds`

## Step 2 — boardCore: archive, reopen, read the archive, hide archived cards from the board

Files: `src/boardFormat.ts`, `src/boardCore.ts`, `src/board.ts`, `src/boardCore.test.ts`.

1. `src/boardFormat.ts`, `interface Board`: after `leftovers: string[];` add

   ```ts
   /** How many cards the board's archive holds (`archive/<id>/` dirs with a `card.md`). Their ids are
    *  skipped in `tickets/` (as cards and as leftovers); the cards themselves are read only by
    *  `listArchive`. */
   archived: number;
   ```
   Also add the line `//   archive/<id>/…            an archived card, laid out like tickets/<id>/ (row.toml + archived-at)`
   to the layout comment at the top of the file, after the `canvas/` line.

2. `src/boardCore.ts`:
   - Imports: add `tagsFromRow` to the `./tags.ts` import (it is exported there); add
     `import { ARCHIVE_DIR, ARCHIVED_AT, sortArchived, type ArchivedCard, type ArchivedCardDetail } from "./archive.ts";`;
     change the rows import to `import { Table, isValidId, parseRow, type FileApi } from "../../../npm/src/rows.ts";`.
   - Inside `createBoard`, next to `ticketsOf` / `tp`, add:

     ```ts
     /** `project`'s archive table (`archive/<id>/row.toml`): the tickets spec, another dir. */
     const archiveOf = (project: string): Table =>
       new Table(deps.fsOf(project), { ...TICKETS, dir: ARCHIVE_DIR });
     const ap = (id: string, rel?: string) => (rel ? `${ARCHIVE_DIR}/${id}/${rel}` : `${ARCHIVE_DIR}/${id}`);
     ```
   - `unusedId`: `const taken = new Set([...(await bfs.list("tickets")), ...(await bfs.list(ARCHIVE_DIR))]);`
     and update its doc comment ("…names a card the board has (a `tickets/<id>/` or `archive/<id>/` dir)…").
   - Add, after `readCardIfPresent`:

     ```ts
     /** Whether card `id` is archived: `archive/<id>/card.md` is a file (written last by archiveCard). */
     async function isArchived(project: string, id: string): Promise<boolean> {
       return await deps.fsOf(project).isFile(ap(id, "card.md"));
     }

     /** The ids `project`'s archive holds (an `archive/<id>/card.md` file), sorted. */
     async function archivedIds(project: string): Promise<string[]> {
       const bfs = deps.fsOf(project);
       const out: string[] = [];
       for (const id of await bfs.list(ARCHIVE_DIR)) {
         if (id.startsWith(".") || !isValidId(id)) continue;
         if (await bfs.isFile(ap(id, "card.md"))) out.push(id);
       }
       return out.sort();
     }

     /** `readCardIfPresent` for a live card: `null` for an archived one. A tickets/<id>/card.md next
      *  to an archived card is a late edit that beat the archive's delete: it belongs to the archived
      *  card (`readArchivedCard`), never to the board. */
     async function readLiveCard(project: string, id: string, columns: string[]): Promise<Card | null> {
       if (await isArchived(project, id)) return null;
       return await readCardIfPresent(project, id, columns);
     }
     ```
   - `allCards`: return type `{ cards: Card[]; leftovers: string[]; archived: number }`. First line after
     `const bfs`: `const archived = new Set(await archivedIds(project));`. In the loop:
     `if (id.startsWith(".") || archived.has(id)) continue;`. Return `{ cards, leftovers: leftovers.sort(), archived: archived.size }`.
   - `getBoard`: `const { cards, leftovers, archived } = await allCards(project, columns); return { title, columns, repo, cards, leftovers, archived };`
   - Replace `readCardIfPresent` with `readLiveCard` in `getCard`, `getCardDetail`, `editCard` (the `before`
     line) and `setTags`. Leave `patchCard`, `addComment`, `deleteCard`, `addCard` unchanged (a drawer still
     open on a card another device archived keeps writing `tickets/<id>/`: that is a late edit, rule 5). Add
     one comment line above `patchCard`: `// On an archived card (an open drawer, a peer's late edit) this writes tickets/<id>/: a late edit the archived card reads through (decision: plan-archive.md rule 5).`
   - Generalize two readers to a folder `base` (`tickets/<id>` or `archive/<id>`), keeping the old names:
     - rename `readComments(project, id)` to `readCommentsIn(project: string, base: string)`, using
       `` `${base}/comments` `` and `` `${base}/comments/${fname}` `` instead of `tp(id, …)`; add
       `const readComments = (project: string, id: string) => readCommentsIn(project, tp(id));`.
     - rename `listAttachments(project, id)` to `listAttachmentsIn(project: string, base: string)` with
       `const dir = `${base}/attachments`;`; add
       `async function listAttachments(project: string, id: string): Promise<Attachment[]> { return await listAttachmentsIn(project, tp(id)); }`
       with the old doc comment.
   - Add a copy helper after `filesUnder`:

     ```ts
     /** Copy one file of `project`: `.md` as text (its text CRDT), anything else as bytes. */
     async function copyFile(project: string, from: string, to: string): Promise<void> {
       const bfs = deps.fsOf(project);
       if (from.endsWith(".md")) {
         const text = await bfs.read(from);
         if (text !== null) await bfs.write(to, text);
       } else {
         const bytes = await bfs.readBytes(from);
         if (bytes !== null) await bfs.writeBytes(to, bytes);
       }
     }
     ```
   - Add the archive operations after `cleanLeftovers`:

     ```ts
     /** Archived card `id` (null if not archived), read through its late files: tickets/<id>/card.md
      *  wins over archive/<id>/card.md, tags come from tickets/<id>/row.toml when it exists; column,
      *  position and archived-at from the archive row; always done. */
     async function readArchivedCard(project: string, id: string, columns: string[]): Promise<ArchivedCard | null> {
       const bfs = deps.fsOf(project);
       const archivedMd = ap(id, "card.md");
       if (!(await bfs.isFile(archivedMd))) return null;
       const liveMd = tp(id, "card.md");
       const text = (await bfs.read((await bfs.isFile(liveMd)) ? liveMd : archivedMd)) ?? "";
       const rowText = (await bfs.read(archiveOf(project).rowPath(id))) ?? "";
       const card = cardFromFiles(id, text, rowText, columns);
       const lateRow = await bfs.read(ticketsOf(project).rowPath(id));
       const at = parseRow(rowText, TICKETS)[ARCHIVED_AT];
       return { ...card, done: true, tags: lateRow === null ? card.tags : tagsFromRow(lateRow), archivedAt: typeof at === "string" ? at : null };
     }

     /** Every archived card of `project`, newest first (`sortArchived`). Reads each one: only the
      *  archive page and the CLI call it, never the board. */
     async function listArchive(project: string): Promise<ArchivedCard[]> {
       const { columns } = parseBoardMd(await boardText(project));
       const out: ArchivedCard[] = [];
       for (const id of await archivedIds(project)) {
         const c = await readArchivedCard(project, id, columns);
         if (c) out.push(c);
       }
       return sortArchived(out);
     }

     /** Archived card `id` with its description, comments and attachments (each the union of
      *  archive/<id>/ and tickets/<id>/ by file name, tickets/ winning), or null if not archived. */
     async function getArchivedCardDetail(project: string, id: string): Promise<ArchivedCardDetail | null> {
       const { columns } = parseBoardMd(await boardText(project));
       const card = await readArchivedCard(project, id, columns);
       if (!card) return null;
       const bfs = deps.fsOf(project);
       const liveMd = tp(id, "card.md");
       const { description } = splitCardMd((await bfs.read((await bfs.isFile(liveMd)) ? liveMd : ap(id, "card.md"))) ?? "");
       const comments = new Map<string, Comment>();
       for (const c of [...(await readCommentsIn(project, ap(id))), ...(await readCommentsIn(project, tp(id)))]) comments.set(c.id, c);
       const attachments = new Map<string, Attachment>();
       for (const a of [...(await listAttachmentsIn(project, ap(id))), ...(await listAttachmentsIn(project, tp(id)))]) attachments.set(a.name, a);
       return {
         ...card,
         description,
         comments: [...comments.values()].sort((a, b) => a.ts.localeCompare(b.ts)),
         attachments: [...attachments.values()].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0)),
       };
     }

     /** Move card `id` (in the Done column) to archive/<id>/: every other file first, then row.toml
      *  (+ archived-at), card.md last; then tickets/<id>/ is deleted (card.md first, row.toml last) and
      *  card.archive logged. Throws, nothing written, for an archived, absent or not-done card. */
     async function archiveCard(project: string, id: string, archivedAt: string = new Date().toISOString()): Promise<ArchivedCard> {
       if (await isArchived(project, id)) throw new Error(`${id} is already archived`);
       const { columns } = parseBoardMd(await boardText(project));
       const card = await readCardIfPresent(project, id, columns);
       if (!card) throw new Error(`no card ${id}`);
       if (!isDoneColumn(columns, card.column)) {
         throw new Error(`${id} is in “${card.column}”, not the Done column “${doneColumn(columns) ?? "none"}”: only done cards are archived`);
       }
       await migrateLegacyMeta(project, id);
       const bfs = deps.fsOf(project);
       const rowPath = ticketsOf(project).rowPath(id);
       const cardPath = tp(id, "card.md");
       for (const p of await filesUnder(project, tp(id))) {
         if (p === rowPath || p === cardPath) continue;
         await copyFile(project, p, ap(id, p.slice(tp(id).length + 1)));
       }
       const row = await ticketsOf(project).get(id);
       await archiveOf(project).put(id, { ...(row?.fields ?? {}), column: card.column, done: true, [ARCHIVED_AT]: archivedAt });
       await bfs.write(ap(id, "card.md"), (await bfs.read(cardPath)) ?? "");
       await ticketsOf(project).delete(id);
       await deps.logEvent("card.archive", { id, title: card.title }, project);
       return { ...card, done: true, archivedAt };
     }

     /** Archive every card in `project`'s Done column (by position), all with one archived-at. Returns
      *  them in that order; [] when Done is empty. */
     async function archiveDone(project: string): Promise<ArchivedCard[]> {
       const b = await getBoard(project);
       const done = b.cards
         .filter((c) => isDoneColumn(b.columns, c.column))
         .sort((x, y) => x.position - y.position || (x.id < y.id ? -1 : x.id > y.id ? 1 : 0));
       const archivedAt = new Date().toISOString();
       const out: ArchivedCard[] = [];
       for (const c of done) out.push(await archiveCard(project, c.id, archivedAt));
       return out;
     }

     /** Reopen archived card `id`: to the bottom of the first column that isn't Done, open. Files a late
      *  edit left in tickets/<id>/ are kept (they are newer); only what is missing there is copied
      *  back, row.toml before card.md. Then archive/<id>/ is deleted (card.md first) and
      *  card.unarchive logged. Throws, nothing written, if it isn't archived or the board's only
      *  column is Done. */
     async function unarchiveCard(project: string, id: string): Promise<Card> {
       const b = await getBoard(project);
       const card = await readArchivedCard(project, id, b.columns);
       if (!card) throw new Error(`no archived card ${id}`);
       const target = columnForDone(b.columns, doneColumn(b.columns) ?? card.column, undefined, false);
       const position = b.cards.filter((c) => c.column === target).reduce((m, c) => Math.max(m, c.position), 0) + 1;
       const bfs = deps.fsOf(project);
       for (const p of await filesUnder(project, ap(id))) {
         const rel = p.slice(ap(id).length + 1);
         if (rel === "card.md" || rel === "row.toml" || (await bfs.isFile(tp(id, rel)))) continue;
         await copyFile(project, p, tp(id, rel));
       }
       if ((await ticketsOf(project).get(id)) !== null) {
         await ticketsOf(project).patch(id, { column: target, position, done: false, [ARCHIVED_AT]: null });
       } else {
         const fields = { ...((await archiveOf(project).get(id))?.fields ?? {}) };
         delete fields[ARCHIVED_AT];
         await ticketsOf(project).put(id, { ...fields, column: target, position, done: false });
       }
       if (!(await bfs.isFile(tp(id, "card.md")))) await bfs.write(tp(id, "card.md"), (await bfs.read(ap(id, "card.md"))) ?? "");
       await archiveOf(project).delete(id);
       await deps.logEvent("card.unarchive", { id, title: card.title, to: target }, project);
       const { archivedAt: _, ...rest } = card;
       return { ...rest, column: target, position, done: false };
     }
     ```
     (If `deno check` rejects the unused `_`, write `const rest: Card = { id: card.id, title: card.title, column: card.column, position: card.position, done: card.done, tags: card.tags, subtasks: card.subtasks };` instead.)
   - Add to the returned object (after `cleanLeftovers`): `isArchived, listArchive, getArchivedCardDetail, archiveCard, archiveDone, unarchiveCard,`.

3. `src/board.ts`: add `isArchived, listArchive, getArchivedCardDetail, archiveCard, archiveDone, unarchiveCard,`
   to the `export const { … } = api;` list (after `cleanLeftovers`).

4. `src/boardCore.test.ts`: add `import { ARCHIVED_AT } from "./archive.ts";` and these tests (use `mk()`;
   `fs.files` keys are `alpha/…`):
   - **`archiveCard — moves the whole folder to archive/<id>/ (card.md last), deletes tickets/<id>/ (card.md first, row.toml last), logs card.archive`**:
     `initBoard("alpha","Alpha")`; `c = addCard("alpha","Done","fin",{ tags: ["p1"], description: "body" })`;
     `addComment("alpha", c.id, "hi", "me")`; `addAttachment("alpha", c.id, "a.bin", new Uint8Array([1,2,3]))`.
     Record the order of writes/removes: `const ops: string[] = []; const write = fs.write.bind(fs), writeBytes = fs.writeBytes.bind(fs), remove = fs.remove.bind(fs);`
     `fs.write = async (p: string, t: string) => { ops.push("w " + p); return await write(p, t); };` (same for
     `writeBytes` → `"w "`, `remove` → `"r "`; `subdirFs` calls `fs.write` etc. at call time, so the wrappers see
     every write). Call `archiveCard("alpha", c.id, "2026-12-09T10:00:00.000Z")`. Assert:
     no `fs.files` key starts with `alpha/tickets/${c.id}/`; `alpha/archive/${c.id}/card.md` = `"# fin\n\nbody\n"`
     (the text `addCard` wrote: read it before archiving and compare); the archive comment file holds `"hi"`; the
     archive `a.bin` bytes are `[1,2,3]`; archive `row.toml` contains `column = "Done"`, `tag-p1 = true` and
     `archived-at = "2026-12-09T10:00:00.000Z"`; in `ops`, `w alpha/archive/<id>/card.md` comes after every
     other `w alpha/archive/…` entry and before every `r alpha/tickets/…`; the first `r` is
     `r alpha/tickets/<id>/card.md` and the last is `r alpha/tickets/<id>/row.toml`; the last event is
     `{ kind: "card.archive", data: { id: c.id, title: "fin" }, project: "alpha" }`; the result has
     `archivedAt: "2026-12-09T10:00:00.000Z"`, `done: true`.
   - **`archiveCard — rejects a card outside Done, an archived one and a missing one, writing nothing`**:
     a Todo card → rejects `/not the Done column/`; snapshot `[...fs.files.keys()]` before and after each
     rejected call and assert equal; archive a Done card, then again → rejects `/already archived/`;
     `archiveCard("alpha","tk_00000000")` → rejects `/no card/`.
   - **`getBoard — archived cards leave the board and are counted; an archive dir still arriving (no card.md) hides nothing`**:
     two Done cards and one Todo card; archive one Done card → `getBoard` has 2 cards (not the archived id),
     `archived === 1`, `leftovers` `[]`; then `fs.write("alpha/archive/<todo id>/row.toml", 'column = "Done"\n')`
     → the Todo card is still on the board and `archived` is still 1. `getCard` / `getCardDetail` of the
     archived id → null; `editCard(…, { title: "x" })` and `setTags(…, ["x"], [])` reject `/no card/`.
   - **`archiveDone — every Done card, one archived-at; listArchive newest first; [] when Done is empty`**:
     cards `d1`, `d2` added in Done (d2 has the higher position), `t1` in Todo; `archiveDone("alpha")` returns
     `[d1, d2]` by title, both with the same `archivedAt`; `t1` still on the board; `listArchive("alpha")` titles
     `["d2", "d1"]`; second `archiveDone` → `[]`. Then archive a third Done card `d3` with
     `archiveCard(…, "2099-01-01T00:00:00.000Z")` → `listArchive` titles `["d3", "d2", "d1"]`.
   - **`a late edit after archiving stays off the board, shows in the archived card, and Reopen keeps it`**:
     archive `c` (Done, tag `p1`, description `body`, comment `hi` by `me`, attachment `a.bin`). Simulate the
     edits that beat the delete:
     `fs.write(`alpha/tickets/${c.id}/card.md`, "# fin late\n\nbody late\n")`,
     `fs.write(`alpha/tickets/${c.id}/comments/2099-01-01T00-00-00.000Z__late.md`, "late")`,
     `fs.write(`alpha/tickets/${c.id}/row.toml`, 'column = "Done"\ndone = true\nposition = 0\ntag-late = true\ntag-p1 = true\n')`.
     Assert: `getBoard` has no card with `c.id`, `leftovers` `[]`, `archived` 1; `listArchive` → one card
     titled `"fin late"` with tags `["late","p1"]`, `done` true; `getArchivedCardDetail` → description
     `"body late"`, comment texts `["hi","late"]`, attachments `[{ name: "a.bin", path: `archive/${c.id}/attachments/a.bin` }]`.
     Then `unarchiveCard("alpha", c.id)` → returns column `"Todo"`, `done` false; `getBoard` has the card
     titled `"fin late"` in `Todo` with tags `["late","p1"]`; no key starts with `alpha/archive/${c.id}/`;
     `alpha/tickets/<id>/attachments/a.bin` exists; both comment files exist under `tickets/`; tickets
     `row.toml` doesn't contain `archived-at`; the last event is `card.unarchive` with
     `{ id: c.id, title: "fin late", to: "Todo" }`.
   - **`unarchiveCard — to the bottom of the first open column; a Done-only board or a live card throws, nothing written`**:
     board with two Todo cards (positions 0,1) and one Done card; archive the Done card; reopen → column
     `Todo`, position 2, tickets `row.toml` has `done = false` and no `archived-at`, `card.md` text equals the
     original. On a second board `const { fs, b } = mk({ "alpha/board.md": "# Solo\n\n- Done\n" })` (no `initBoard`): add a Done card, archive it, `unarchiveCard` rejects `/only column/` and
     `fs.files` keys are unchanged. `unarchiveCard` of a live id rejects `/no archived card/`.
   - **`addCard — an id in the archive is drawn again`**: copy the existing test at line 57 (`addCard — an id
     the board has … is drawn again`), but seed `alpha/archive/<id>/card.md` instead of a `tickets/` dir.
     Read that test first and follow its way of forcing the id (replace only the seeded path).

Check: **unit (src)** passes, then **typecheck** passes (the browser and CLI still compile against the new
`Board.archived`).

Commit: `kanban: archive/<id>/ — archiveCard, archiveDone, unarchiveCard, listArchive; archived cards leave the board, late edits read through`

## Step 3 — the CLI: `riftboard archive`, `list --done`, `show`, `reopen`, archived-card errors (parallel with step 4)

Files: `cli/query.ts`, `cli/query.test.ts`, `cli/riftboard.ts`, `cli/riftboard.test.ts`.

1. `cli/query.ts`:
   - `export type CardRow = Card & { project: string; updated: string | null; archived?: boolean };`
   - `formatCardLine`: the column part becomes `` `[${r.column}${r.archived ? " · archived" : ""}]` ``; update its
     doc comment with the example `alpha/tk_1234abcd  [Done · archived]  ✓  Old task` for an archived card.
   - `cardJson`: add `archived: r.archived === true` as the last key.
2. `cli/query.test.ts`: in `cardJson — the card row's JSON shape` add `archived: false` at the end of the
   expected object; add to the `formatCardLine` test:
   `assert.equal(formatCardLine({ ...rows[2], column: "Done", archived: true }), "beta/b1  [Done · archived]  ✓  Beta One  #bug");`
   and to the cardJson test `assert.equal(cardJson({ ...rows[0], archived: true }).archived, true);`.
3. `cli/riftboard.ts`:
   - `USAGE`: the list line `--open | --done   --groomed …` becomes
     `--open | --done (--done adds archived cards)   --groomed (= --no-tag ungroomed) | --ungroomed`;
     `show <board> <id>` line → `a card with its description and comments (an archived one too)`;
     the `done … reopen` line → `done <board> <id>     reopen <board> <id>   move into the Done column / from it (or from the archive) to the first other column`;
     after the `rename` line add
     `  archive <board> [<id>]                  move every card in the Done column (or just <id>, which must be done) to the board's archive`.
   - `cardUpdated(bfs, id)` → `cardUpdated(bfs: Fs, id: string, dir: "tickets" | "archive" = "tickets")`, using
     `` `${dir}/${id}/card.md` `` and `` `${dir}/${id}/row.toml` ``.
   - `loadRows(boards, includeArchived: boolean)`: after the live-card loop of each board add
     `if (includeArchived) for (const a of await board.listArchive(p)) rows.push({ ...a, project: p, archived: true, updated: await cardUpdated(fsOf(p), a.id, "archive") });`.
     In `case "list"` call `loadRows(chosen, flags.done)`.
   - `card(boardSlug, id)`: when `getCardDetail` returns null, first
     `if (await board.isArchived(boardSlug, id)) throw new Error(`${id} is archived in ${boardSlug} — riftboard reopen ${boardSlug} ${id} brings it back`);`
     then the existing `no card` error.
   - `printShow(boardSlug, id)`: replace `const detail = await card(boardSlug, id);` with
     ```ts
     const live = await board.getCardDetail(boardSlug, id);
     const archived = live === null ? await board.getArchivedCardDetail(boardSlug, id) : null;
     const detail = live ?? archived;
     if (!detail) throw new Error(`no card ${id} in ${boardSlug}`);
     const updated = await cardUpdated(fsOf(boardSlug), id, archived ? "archive" : "tickets");
     ```
     JSON: `cardJson({ ...detail, project: boardSlug, updated, archived: archived !== null })`, then
     `...(archived ? { archivedAt: archived.archivedAt } : {})`, then description/comments/attachments as now.
     Text: the first line gets `` archived ? `  archived${archived.archivedAt ? " " + archived.archivedAt : ""}` : "" `` appended.
   - `case "boards"`: text `` `${slug.padEnd(20)} ${name}  (${b.cards.length} cards, ${open} open${b.archived > 0 ? `, ${b.archived} archived` : ""})` ``;
     JSON adds `archived: b.archived` after `open`.
   - `case "move"`: add `await card(boardSlug, id);` right after `await checkBoard(boardSlug);`. Same in
     `case "tag": case "untag":` and in `case "edit":` (its `await checkBoard(boardSlug);`, ~line 579).
     (`comment`, `attach`, `subtask` and `done` already call `card()`.)
   - `case "done": case "reopen":` after `await checkBoard(boardSlug);` insert
     ```ts
     if (command === "reopen" && (await board.isArchived(boardSlug, id))) {
       await board.backfillBoardName(boardSlug);
       await printCard(boardSlug, await board.unarchiveCard(boardSlug, id));
       return 0;
     }
     ```
   - New `case "archive":` before `case "rename":`:
     ```ts
     case "archive": {
       const [boardSlug, id] = rest;
       if (!boardSlug) throw new UsageError("archive needs <board> [<id>]");
       needAuthor();
       await checkBoard(boardSlug);
       await board.backfillBoardName(boardSlug);
       const archived = id ? [await board.archiveCard(boardSlug, id)] : await board.archiveDone(boardSlug);
       if (archived.length === 0 && !flags.json) io.out(`nothing to archive: ${boardSlug}'s Done column is empty`);
       for (const c of archived) {
         io.out(flags.json ? JSON.stringify({ board: boardSlug, id: c.id, title: c.title, archivedAt: c.archivedAt }) : `archived ${boardSlug}/${c.id}  ${c.title}`);
       }
       return 0;
     }
     ```
4. `cli/riftboard.test.ts` (fixture: alpha has a1, a2 in Todo, a3 in Done; author via `--author agent-1`;
   `eventKinds` helper exists at ~line 640 — move it above the new tests if they sit before it, or add them
   at the end of the file):
   - **`riftboard archive — every Done card; list/--done, show, boards and reopen read the archive`**:
     `archive alpha --author agent-1` → code 0, out `[`archived alpha/${a3}  a3`]`;
     `alpha/archive/<a3>/card.md` exists (`Deno.stat`), `alpha/tickets/<a3>/card.md` doesn't
     (`assert.rejects(() => Deno.stat(…))`); `list alpha` → 2 lines, none containing `a3`'s id;
     `list alpha --done` → out `[`alpha/${a3}  [Done · archived]  ✓  a3`]`; `list alpha --done --json` →
     `archived` true; `show alpha <a3>` → `out[0]` matches
     `new RegExp(`^alpha/${a3}  \\[Done\\]  done  archived \\d{4}-\\d{2}-\\d{2}T`)`; `show … --json` →
     `archived` true and `archivedAt` a string; `boards` → alpha line matches `/\(2 cards, 2 open, 1 archived\)$/`;
     `reopen alpha <a3> --author agent-1` → code 0, out `[`alpha/${a3}  [Todo]  ·  a3`]`;
     `alpha/archive/<a3>/card.md` gone, `alpha/tickets/<a3>/card.md` present; `eventKinds(dir, "alpha", "agent-1")`
     equals `["card.archive", "card.unarchive"]`.
   - **`riftboard archive <id> — one card; not done, already archived, empty Done`**: `archive alpha <a1> --author agent-1`
     → code 1, err[0] matches `/not the Done column/`, `alpha/tickets/<a1>/card.md` still present;
     `archive alpha <a3> --author agent-1` → code 0; again → code 1 `/already archived/`;
     `archive alpha --author agent-1` → code 0, out `["nothing to archive: alpha's Done column is empty"]`;
     `archive alpha` with no author → code 1, err matches `/set --author/`.
   - **`riftboard on an archived card — writes say it is archived`**: archive a3; each of
     `["move", "alpha", a3, "Todo"]`, `["tag", "alpha", a3, "x"]`, `["comment", "alpha", a3, "hi"]`,
     `["edit", "alpha", a3, "--title", "X"]`, `["done", "alpha", a3]` with `--author agent-1` → code 1 and
     err[0] matches `new RegExp(`${a3} is archived in alpha — riftboard reopen alpha ${a3} brings it back`)`.

Check: **unit (cli)** passes, then **typecheck** passes.

Commit: `riftboard: archive <board> [<id>]; list --done, show and reopen read the archive`

## Step 4 — the web app: "Archive done cards", "Archive (N)", the archive page (parallel with step 3)

Files: new `src/ArchivePage.tsx`, `src/App.tsx`, `src/styles.css`.

1. Create `src/ArchivePage.tsx`:

   ```tsx
   // The archive page (?archive=1): the live board's archived cards, newest first, a search box, and
   // Reopen. Loads only while open (the board itself reads just the archive's count).
   import { createEffect, createMemo, createSignal, For, Show } from "solid-js";
   import { absoluteTime, listArchive, unarchiveCard } from "./api.ts";
   import { matchesArchiveSearch, type ArchivedCard } from "./archive.ts";

   export function ArchivePage(props: {
     project: string;
     readOnly: () => boolean;
     refreshSignal: () => number;
     withActivity: () => boolean;
     onBack: () => void;
     onChanged: () => void;
   }) {
     const [cards, setCards] = createSignal<ArchivedCard[] | null>(null);
     const [query, setQuery] = createSignal("");
     const [busy, setBusy] = createSignal(false);
     let seq = 0;
     const load = async () => {
       const n = ++seq;
       let list: ArchivedCard[] = [];
       try { list = await listArchive(props.project); } catch { /* storage unavailable: show none */ }
       if (n === seq) setCards(list);
     };
     createEffect(() => {
       props.project;
       props.refreshSignal();
       void load();
     });
     const shown = createMemo(() => (cards() ?? []).filter((c) => matchesArchiveSearch(c, query())));
     const reopen = async (c: ArchivedCard) => {
       if (props.readOnly() || busy()) return;
       setBusy(true);
       try {
         await unarchiveCard(props.project, c.id);
       } catch (e) {
         alert(e instanceof Error ? e.message : String(e));
       } finally {
         setBusy(false);
       }
       props.onChanged();
       void load();
     };
     return (
       <section classList={{ "archive-page": true, "with-activity": props.withActivity() }} aria-label="Archive">
         <header class="archive-head">
           <button type="button" class="archive-back" onClick={() => props.onBack()}>← Board</button>
           <h2 class="archive-heading">Archive <span class="archive-count">({cards()?.length ?? 0})</span></h2>
           <input
             class="archive-search"
             type="search"
             placeholder="Search the archive…"
             aria-label="Search the archive"
             value={query()}
             onInput={(e) => setQuery(e.currentTarget.value)}
           />
         </header>
         <Show when={cards() !== null} fallback={<p class="archive-loading">loading…</p>}>
           <Show
             when={(cards() ?? []).length > 0}
             fallback={<p class="archive-empty">No archived cards. “Archive done cards” in the Done column moves finished cards here.</p>}
           >
             <Show when={shown().length > 0} fallback={<p class="archive-nomatch">No archived card matches “{query()}”.</p>}>
               <ul class="archive-list">
                 <For each={shown()}>
                   {(c) => (
                     <li class="archive-item">
                       <span class="archive-title">{c.title}</span>
                       <code class="archive-id">{c.id}</code>
                       <Show when={c.tags.length > 0}>
                         <span class="archive-tags"><For each={c.tags}>{(t) => <span class="tag-chip">#{t}</span>}</For></span>
                       </Show>
                       <Show when={c.archivedAt}>
                         {(at) => <span class="archive-date" title={absoluteTime(at())}>archived {new Date(at()).toLocaleDateString()}</span>}
                       </Show>
                       <Show when={!props.readOnly()}>
                         <button type="button" class="archive-reopen" disabled={busy()} onClick={() => void reopen(c)}>Reopen</button>
                       </Show>
                     </li>
                   )}
                 </For>
               </ul>
             </Show>
           </Show>
         </Show>
       </section>
     );
   }
   ```
   (`absoluteTime` is already exported through `api.ts`; `App.tsx` imports it from there.)

2. `src/App.tsx`:
   - Imports: add `archiveDone` and `isDoneColumn` to the `./api.ts` import list; add
     `import { archiveSearch, parseArchiveParam } from "./archive.ts";` and
     `import { ArchivePage } from "./ArchivePage.tsx";`.
   - The `board` store: add `archived: number;` to the type (after `leftovers`) and `archived: 0` to the
     initial value.
   - After the `showCard` function add:
     ```ts
     // The archive page (`archive=1` in the URL): replaces the columns of the board view.
     const [archiveOpen, setArchiveOpen] = createSignal(parseArchiveParam(location.search));
     /** Bumped on every board refresh: the archive page reloads with it. */
     const [archiveTick, setArchiveTick] = createSignal(0);
     /** Open (a new history entry) or close (rewrites the entry) the archive page; closes the drawer. */
     const showArchive = (open: boolean) => {
       if (open === archiveOpen()) return;
       setOpen(null);
       pendingCard = null;
       setArchiveOpen(open);
       const url = location.pathname + archiveSearch(cardSearch(location.search, null), open) + keptHash();
       if (open) history.pushState(null, "", url);
       else history.replaceState(null, "", url);
     };
     ```
   - `refresh`: after the `setBoard("leftovers", …)` line add
     `setBoard("archived", v.kind === "board" ? (boards[0]?.archived ?? 0) : 0);` and `setArchiveTick((x) => x + 1);`.
   - `navigate`: the `history.pushState` URL becomes
     `location.pathname + archiveSearch(cardSearch(viewSearch(location.search, next), null), false) + keptHash()`,
     and add `setArchiveOpen(false);` after `setView(next);`.
   - `switchBoard`: the `history.pushState` URL becomes
     `location.pathname + archiveSearch(cardSearch(viewSearch(location.search, next), null), false)`, and add
     `setArchiveOpen(false);` after `setView(next);`.
   - `createNewBoard`: the `history.replaceState` URL becomes
     `location.pathname + archiveSearch(cardSearch(viewSearch(location.search, next), null), false)`, and add
     `setArchiveOpen(false);` after `setView(next);`.
   - `applyRoute`: as its first statement add `setArchiveOpen(parseArchiveParam(location.search));`.
   - Next to `moveToColumn`, add:
     ```ts
     const [archiving, setArchiving] = createSignal(false);
     /** "Archive done cards": every card in the Done column `col` of the live board, after a confirm. */
     const archiveDoneCards = async (col: string) => {
       const lv = liveBoard();
       if (lv === null || readOnly() || archiving()) return;
       const n = board.cards.filter((c) => c.column === col && c.project === lv.slug).length;
       if (n === 0) return;
       if (!confirm(`Archive the ${n === 1 ? "card" : `${n} cards`} in ${col}? ${n === 1 ? "It moves" : "They move"} to the board's archive on every device; Reopen there brings one back.`)) return;
       const o = open();
       if (o !== null && board.cards.some((c) => c.project === o.project && c.id === o.id && c.column === col)) showCard(null, true);
       setArchiving(true);
       try {
         await archiveDone(lv.slug);
       } catch (e) {
         alert(e instanceof Error ? e.message : String(e));
       } finally {
         setArchiving(false);
       }
       void refresh();
     };
     ```
   - In the column template, right after `<h2 class="column-title">{col}</h2>` add:
     ```tsx
     <Show when={view().kind === "board" && liveBoard() !== null && !noAccess() && isDoneColumn(board.columns, col)}>
       <div class="archive-bar">
         <Show when={!readOnly() && board.cards.some((c) => c.column === col)}>
           <button
             type="button"
             class="archive-done"
             disabled={archiving()}
             title="Move every card in this column to the board's archive (Reopen there brings one back)"
             onClick={() => void archiveDoneCards(col)}
           >
             Archive done cards
           </button>
         </Show>
         <Show when={board.archived > 0}>
           <a
             class="archive-link"
             href={location.pathname + archiveSearch(cardSearch(location.search, null), true) + keptHash()}
             onClick={(e) => { e.preventDefault(); showArchive(true); }}
           >
             Archive ({board.archived})
           </a>
         </Show>
       </div>
     </Show>
     ```
   - Wrap the whole `<main classList={{ columns: true, "with-activity": showActivity() }}> … </main>` element in
     ```tsx
     <Show
       when={archiveOpen() && view().kind === "board" && liveBoard() !== null && !noAccess()}
       fallback={/* the existing <main …>…</main>, unchanged */}
     >
       <ArchivePage
         project={liveBoard()?.slug ?? ""}
         readOnly={readOnly}
         refreshSignal={archiveTick}
         withActivity={showActivity}
         onBack={() => showArchive(false)}
         onChanged={() => void refresh()}
       />
     </Show>
     ```
     i.e. move the existing `<main>` element, unchanged, into the `fallback` prop.

3. `src/styles.css`: append at the end:
   ```css
   /* The Done column's archive bar: "Archive done cards" and the "Archive (N)" link. */
   .archive-bar { display: flex; align-items: center; flex-wrap: wrap; gap: 0.5rem; font-size: 0.8rem; }
   .archive-done { font-size: 0.75rem; padding: 0.2rem 0.5rem; background: transparent; color: var(--muted); border: 1px solid var(--border); border-radius: 4px; cursor: pointer; }
   .archive-done:hover:not(:disabled) { color: var(--link); border-color: var(--link); }
   .archive-done:disabled { opacity: 0.6; cursor: default; }
   .archive-link { margin-left: auto; color: var(--link); }
   /* The archive page (?archive=1), in place of the columns. */
   .archive-page { padding: 1.25rem; max-width: 820px; }
   .archive-page.with-activity { padding-right: 360px; }
   .archive-head { display: flex; align-items: center; flex-wrap: wrap; gap: 0.75rem; margin-bottom: 0.75rem; }
   .archive-heading { margin: 0; font-size: 1rem; }
   .archive-count { color: var(--muted); font-weight: 400; }
   .archive-search { flex: 1; min-width: 12rem; padding: 0.35rem 0.6rem; border: 1px solid var(--border); border-radius: 6px; background: var(--card); color: var(--text); }
   .archive-back { padding: 0.3rem 0.7rem; background: transparent; color: var(--muted); border: 1px solid var(--border); border-radius: 6px; cursor: pointer; }
   .archive-back:hover { color: var(--link); border-color: var(--link); }
   .archive-list { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: 0.4rem; }
   .archive-item { display: flex; align-items: center; flex-wrap: wrap; gap: 0.6rem; padding: 0.5rem 0.75rem; background: var(--card); border: 1px solid var(--border); border-radius: 6px; }
   .archive-title { font-weight: 600; }
   .archive-id, .archive-date { color: var(--muted); font-size: 0.8rem; }
   .archive-tags { display: inline-flex; flex-wrap: wrap; gap: 0.25rem; }
   .archive-reopen { margin-left: auto; font-size: 0.8rem; cursor: pointer; }
   .archive-empty, .archive-nomatch, .archive-loading { color: var(--muted); }
   ```

Check: **bundle** passes (`deno check src/index.tsx cli/riftboard.ts` and `deno task build` exit 0), and
**unit (src)** still passes. The browser behaviour is checked by step 5.

Commit: `kanban web: "Archive done cards" and "Archive (N)" in the Done column; the archive page with search and Reopen`

## Step 5 — smoke e2e: archive, search, reopen, reload (parallel with step 6)

Files: new `e2e/archive.mjs`, new `e2e/run-archive.sh`, `e2e/smoke.txt`.

1. `e2e/archive.mjs` (single browser, no relays; default port 8179; follow `e2e/crud-smoke.mjs` for setup):
   ```js
   // Archive e2e (single browser): "Archive done cards" in the Done column moves every Done card's
   // folder from tickets/<id>/ to archive/<id>/, the column shows "Archive (N)", the archive page
   // (?archive=1) lists them newest first and searches them, a reload keeps it open, and Reopen
   // brings a card back to the first column.
   import { chromium } from "playwright";
   import { openBoard } from "./boards.mjs";

   const PORT = process.env.PORT || "8179";
   const base = `http://127.0.0.1:${PORT}/`;
   const rnd = Math.random().toString(16).slice(2, 7);
   const KEEP = `keep-${rnd}`;
   const A = `alpha-${rnd}`;
   const B = `bravo-${rnd}`;
   const fail = (m) => { throw new Error(m); };
   const column = (p, name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
   const idOf = (p, title) => p.evaluate(async (t) => {
     for (const id of await window.riftpipe.listDir("tickets")) {
       const md = await window.riftpipe.readFile(`tickets/${id}/card.md`);
       if (md && md.split("\n")[0] === `# ${t}`) return id;
     }
     return null;
   }, title);
   const read = (p, path) => p.evaluate((path) => window.riftpipe.readFile(path), path);
   const archiveTitles = (p) => p.$$eval(".archive-item .archive-title", (els) => els.map((e) => e.textContent?.trim()));

   const browser = await chromium.launch({ headless: true });
   let code = 1;
   try {
     const p = await (await browser.newContext()).newPage();
     const dialogs = [];
     p.on("dialog", (d) => { dialogs.push(d.message()); void d.accept(); });
     p.on("pageerror", (e) => console.log("pageerror:", e.message));
     await p.goto(base, { waitUntil: "load" });
     await openBoard(p, { timeout: 20000 });
     for (const t of [KEEP, A, B]) {
       const input = p.locator(".add-card input").first();
       await input.fill(t);
       await input.press("Enter");
       await p.locator(".card .title", { hasText: t }).waitFor({ timeout: 10000 });
     }
     const done = column(p, "Done");
     for (const t of [A, B]) {
       await p.locator(".card", { hasText: t }).dragTo(done);
       await done.locator(".card", { hasText: t }).waitFor({ timeout: 10000 });
     }
     if (await p.locator(".archive-link").count()) fail("an empty archive shows a link");
     const idA = await idOf(p, A);
     const idB = await idOf(p, B);
     if (!idA || !idB) fail("couldn't find the Done cards' ids");
     console.log("✓ two cards in Done, no archive link yet");

     await done.locator(".archive-done").click();
     await p.locator(".archive-link", { hasText: "Archive (2)" }).waitFor({ timeout: 10000 });
     if (!dialogs.some((m) => /Archive the 2 cards in Done/.test(m))) fail(`no confirm before archiving (dialogs: ${JSON.stringify(dialogs)})`);
     for (const t of [A, B]) if (await p.locator(".card", { hasText: t }).count()) fail(`${t} is still on the board`);
     if (!(await p.locator(".card", { hasText: KEEP }).count())) fail("the Todo card left the board");
     for (const id of [idA, idB]) {
       if (!(await read(p, `archive/${id}/card.md`))?.startsWith("# ")) fail(`archive/${id}/card.md missing`);
       if ((await read(p, `tickets/${id}/card.md`)) !== null) fail(`tickets/${id}/card.md still there`);
       if (!(await read(p, `archive/${id}/row.toml`))?.includes('archived-at = "')) fail(`archive/${id}/row.toml has no archived-at`);
     }
     if (await done.locator(".archive-done").count()) fail("an empty Done column still offers to archive");
     console.log("✓ Archive done cards moved both folders to archive/ and shows Archive (2)");

     await p.locator(".archive-link").click();
     await p.locator(".archive-page").waitFor({ timeout: 10000 });
     if (!p.url().includes("archive=1")) fail(`the archive page isn't in the URL: ${p.url()}`);
     await p.locator(".archive-item").nth(1).waitFor({ timeout: 10000 });
     if (JSON.stringify(await archiveTitles(p)) !== JSON.stringify([B, A])) fail(`archive order: ${JSON.stringify(await archiveTitles(p))}`);
     console.log("✓ the archive page lists them newest first");

     await p.locator(".archive-search").fill("BRAVO");
     if (JSON.stringify(await archiveTitles(p)) !== JSON.stringify([B])) fail("search didn't narrow to bravo");
     await p.locator(".archive-search").fill("zzz-nothing");
     await p.locator(".archive-nomatch").waitFor({ timeout: 5000 });
     await p.locator(".archive-search").fill("");
     await p.locator(".archive-item").nth(1).waitFor({ timeout: 5000 });
     console.log("✓ search narrows and clears");

     await p.reload({ waitUntil: "load" });
     await p.locator(".archive-page").waitFor({ timeout: 20000 });
     await p.locator(".archive-item").nth(1).waitFor({ timeout: 20000 });
     console.log("✓ a reload keeps the archive page open");

     await p.locator(".archive-item", { hasText: A }).locator(".archive-reopen").click();
     await p.waitForFunction(() => document.querySelectorAll(".archive-item").length === 1, null, { timeout: 10000 });
     await p.waitForFunction((id) => window.riftpipe.readFile(`archive/${id}/card.md`).then((t) => t === null), idA, { timeout: 10000, polling: 200 });
     const row = await read(p, `tickets/${idA}/row.toml`);
     if (!row?.includes('column = "Todo"') || row.includes("archived-at")) fail(`reopened row.toml: ${JSON.stringify(row)}`);
     await p.locator(".archive-back").click();
     await p.locator(".add-card input").first().waitFor({ timeout: 10000 });
     if (p.url().includes("archive=")) fail(`closing left the archive in the URL: ${p.url()}`);
     await column(p, "Todo").locator(".card", { hasText: A }).waitFor({ timeout: 10000 });
     await p.locator(".archive-link", { hasText: "Archive (1)" }).waitFor({ timeout: 10000 });
     console.log("✓ Reopen brought alpha back to Todo; Archive (1)");

     console.log("PASS: archive, search, reload, reopen");
     code = 0;
   } catch (e) {
     console.log("FAIL:", e.message);
   } finally {
     await browser.close();
   }
   process.exit(code);
   ```
2. `e2e/run-archive.sh`: copy `e2e/run-subtasks.sh` exactly, changing the comment to
   `# Archive e2e: Archive done cards, the archive page (search, reload), Reopen (archive.mjs)`, `PORT=8179`,
   the log names `/tmp/rc-…` to `/tmp/ar-…`, and `node subtasks.mjs` to `node archive.mjs`. `chmod +x` it.
3. `e2e/smoke.txt`: add the line `archive` at the end.

Check: **e2e** `projects/kanban/e2e/run-archive.sh` prints every `✓` line and `PASS: archive, search, reload, reopen`,
exit 0. Optionally the whole gate: `HAL_SLOT=archive deploy/hal-check.sh -- deploy/ci/gate.sh` (the smoke lane
runs `archive`).

Commit: `kanban e2e: archive smoke (archive done cards, archive page search, reload, reopen)`

## Step 6 — periodic e2e: a late edit from the CLI peer follows the card into the archive (parallel with step 5)

Files: new `e2e/archive-sync.mjs`, new `e2e/run-archive-sync.sh`.

1. `e2e/run-archive-sync.sh`: copy `e2e/run-delete-sync.sh`, changing: the header comment to
   `# Archive vs a late edit over the real mesh: browser A hosts, the CLI joins; the CLI goes offline, edits the`
   `# Done card's card.md and adds a comment; A archives; the CLI comes back. See archive-sync.mjs.`;
   `PORT="${PORT:-8180}"`; the log names `/tmp/del-…` → `/tmp/arch-…`; the echo line to
   `== browser A hosts, the CLI joins; archive vs a late edit ==`; `node delete-sync.mjs` → `node archive-sync.mjs`.
   `chmod +x` it.
2. `e2e/archive-sync.mjs`: copy `e2e/delete-sync.mjs`'s imports, constants (`PORT` default `"8180"`, `NDIR`,
   `BIN`, `base`, `rnd`), `dialogs`/`wirePage`, `addCard`, `waitCard`, `waitGone`, `hasCard`, `waitPath`,
   `cardIdByTitle` helpers verbatim; drop B. Constants: `const LATE = `late-${rnd}`;`,
   `const EDITED = `${LATE} edited`;`, `const LINE = `late line ${rnd}`;`,
   `const COMMENT_FILE = "2026-12-09T00-00-00.000Z__cli.md";`. CLI process helpers:
   ```js
   let cli = null;
   let cliOut = "";
   function startCli(href) {
     cli = spawn(BIN, ["connect", href, NDIR], { stdio: ["ignore", "pipe", "pipe"] });
     cli.stdout.on("data", (d) => { cliOut += d; process.stdout.write("[cli] " + d); });
     cli.stderr.on("data", (d) => process.stdout.write("[cli!] " + d));
   }
   async function stopCli() {
     if (!cli) return;
     const exited = new Promise((r) => cli.on("exit", r));
     cli.kill();
     await exited;
     cli = null;
   }
   ```
   The test body (inside `try`, same `catch`/`finally` shape as delete-sync, `finally` calls `await stopCli()`):
   1. A: new context + page, `wirePage(…, "A")`, goto `base`, `openBoard(a, { timeout: 20000 })`, wait for
      `globalThis.riftpipe.boardLink()`, `href = await a.evaluate(() => globalThis.riftpipe.shareLink())`
      (exactly as delete-sync). `startCli(href)`; `await sleep(5000)`.
   2. `await addCard(a, LATE)`; drag it to Done:
      `await a.locator(".card", { hasText: LATE }).dragTo(a.locator(".column", { has: a.locator(".column-title", { hasText: "Done" }) }))`.
      `let id = null; await waitPath(() => (id = cardIdByTitle(LATE)) && readFileSync(join(NDIR, "tickets", id, "row.toml"), "utf8").includes('column = "Done"'), "the CLI never got the Done card")`
      (wrap the `readFileSync` in a `try { … } catch { return false; }` arrow). Log `✓ the CLI holds the Done card`.
   3. `await stopCli(); await sleep(1000);` Then on disk:
      `writeFileSync(join(NDIR, "tickets", id, "card.md"), `# ${EDITED}\n\n${LINE}\n`)`,
      `mkdirSync(join(NDIR, "tickets", id, "comments"), { recursive: true })`,
      `writeFileSync(join(NDIR, "tickets", id, "comments", COMMENT_FILE), `late comment ${rnd}`)`.
      Log `CLI offline; edited the card and commented`.
   4. A: click `.archive-done` in the Done column; `await waitGone(a, LATE)`;
      `await a.locator(".archive-link", { hasText: "Archive (1)" }).waitFor({ timeout: 10000 })`. Log `✓ A archived it`.
   5. `startCli(href)`; `await waitPath(() => existsSync(join(NDIR, "archive", id, "card.md")), "the archive never reached the CLI")`.
   6. A gets the late edit back (edit beats delete):
      `await a.waitForFunction(([id, s]) => globalThis.riftpipe.readFile(`tickets/${id}/card.md`).then((t) => !!t && t.includes(s)), [id, LINE], { timeout: 90000, polling: 300 })`
      and the same for `tickets/${id}/comments/${COMMENT_FILE}` being non-null. Log `✓ the late edit and comment came back to A`.
   7. `await sleep(3000)`; then fail if `await hasCard(a, LATE) || await hasCard(a, EDITED)` ("a half card came
      back on A's board") or `await a.locator(".leftover").count()` ("the late edit is listed as leftovers").
      Log `✓ the board shows no half card and no leftovers`.
   8. A: click `.archive-link`; `await a.locator(".archive-item", { hasText: EDITED }).waitFor({ timeout: 30000 })`.
      Log `✓ the archive shows the late title`.
   9. Click that item's `.archive-reopen`; `await a.locator(".archive-back").click()`;
      `await waitCard(a, EDITED)`; it must be in the Todo column
      (`a.locator(".column", { has: a.locator(".column-title", { hasText: "Todo" }) }).locator(".card", { hasText: EDITED }).waitFor({ timeout: 10000 })`).
   10. CLI disk: `await waitPath(() => !existsSync(join(NDIR, "archive", id, "card.md")) && readFileSync(join(NDIR, "tickets", id, "card.md"), "utf8").includes(LINE) && readFileSync(join(NDIR, "tickets", id, "row.toml"), "utf8").includes('column = "Todo"') && existsSync(join(NDIR, "tickets", id, "comments", COMMENT_FILE)), "the reopen never reached the CLI with the late edit")`
       (again inside `try { … } catch { return false; }`). Log `✓ reopened with the late edit, on A and the CLI`.
   11. `console.log("PASS: a late edit follows the card into the archive and back"); code = 0;`

   This script is periodic-tier only (`run-suite.sh periodic` runs every `run-*.sh`); don't add it to
   `smoke.txt` (it needs the native binary and the iroh mesh).

Check: **e2e** `projects/kanban/e2e/run-archive-sync.sh` prints every `✓` line and the PASS line, exit 0. If
step 6.6 times out, the edit-wins resurrection didn't reach A: report it on the card with the `cli stdout (tail)`
line — don't change the sync code in this plan.

Commit: `kanban e2e: archive vs a late CLI edit over the mesh (periodic)`

## Step 7 — docs (parallel with anything)

Files: `docs/data-model.md`, `docs/riftboard-cli.md`, `README.md` (the kanban one), `docs/planned.md`.

1. `docs/data-model.md`:
   - Layout block: after the `canvas/` lines (before `events/`) add
     ```
       archive/
         <ticket-id>/                  # an archived card: its tickets/<id>/ folder moved whole
           card.md, row.toml, …        # row.toml also has archived-at = "<ISO 8601>"
     ```
   - In `## Deletes`, replace the sentence `There is no archive lane or undo.` with
     `There is no undo; to get finished cards off the board, archive them (below).`
   - Add a section `## Archive` right after `## Deletes`, saying in plain sentences: the Done column's "Archive
     done cards" (and `riftboard archive <board> [<id>]`) moves each Done card's folder from `tickets/<id>/` to
     `archive/<id>/` (other files first, then `row.toml` with `archived-at`, `card.md` last; then
     `tickets/<id>/` is deleted card.md first, row.toml last); nothing is archived automatically; a card is
     archived exactly when `archive/<id>/card.md` exists, so the board lists `archive/` (names only) and skips
     those ids, and the archive page reads the cards only when it opens; Reopen moves the folder back to the
     bottom of the first column that isn't Done; the late-edit rule (decision 5 of this plan, in your own words:
     edit-wins brings a late edit back as `tickets/<id>/…`, the board hides it, the archived card reads through
     it, Reopen keeps it; it isn't moved automatically because two devices moving it at once would duplicate the
     text; a late move is dropped); the known limit (two devices archiving or reopening the same card at the same
     moment can duplicate its text).
2. `docs/riftboard-cli.md`:
   - §6 Recipes: after the "pick up a card" bullet add a bullet
     `- archive finished cards: `riftboard archive <board>` moves every card in the Done column to the board's archive (`archive/<id>/`); `riftboard archive <board> <id>` just that one (it must be done). `list --done` includes archived cards (`[Done · archived]`, JSON `"archived": true`), `show` reads an archived card (its first line ends `archived <time>`), and `reopen` brings one back to the first column that isn't Done; other writes on an archived card fail and say to reopen it`.
   - §7 What it writes: add a bullet
     `- `<board>/archive/<id>/…` — an archived card (`riftboard archive`), the same files as `tickets/<id>/`; its `row.toml` also has `archived-at`;`.
3. `README.md` (projects/kanban): in the layout block at line ~117 add the line
   `  archive/              # archived cards, same layout as tickets/ (the Done column's "Archive done cards")`
   after the `tickets/` line, and in the "Done follows the column" section add one sentence at its end:
   `"Archive done cards" in the Done column moves its cards to the board's archive ("Archive (N)" opens it; Reopen brings one back).`
4. `docs/planned.md`: in `## Status — what's built`, add a bullet after the Board bullet:
   `- **Archive:** "Archive done cards" in the Done column moves every Done card to `archive/<id>/`; "Archive (N)" opens the archive page (newest first, search, Reopen); `riftboard archive`. See [`data-model.md`](data-model.md#archive).`
   and in the `**`riftboard` CLI:**` bullet change `` `rename`) over `` to `` `rename`, `archive`) over ``.

Check: `grep -n "archive" projects/kanban/docs/data-model.md projects/kanban/docs/riftboard-cli.md projects/kanban/README.md projects/kanban/docs/planned.md`
shows the new lines, and `grep -n "no archive lane" projects/kanban/docs/data-model.md` prints nothing.

Commit: `kanban docs: the archive (layout, late edits, riftboard archive)`

## Step 8 — the riftboard skill (pi-kit repo; parallel with anything)

Repo: `/Users/earv1/Documents/git/personal/pi-kit/main` (its own branch: create `riftboard-archive` from its
current HEAD; don't commit on its default branch). File: `skills/riftboard/SKILL.md`, the `## Commands` table.

- After the `| Finish | … |` row add
  `| Archive finished cards | `riftboard archive <b>` (every card in Done; the owner usually does this from the board's "Archive done cards") · one card: `riftboard archive <b> <id>` |`
- After the `| Read a card | … |` row add
  `| An archived card | `riftboard show <b> <id>` reads it; `riftboard list <b> --done` includes archived cards (`[Done · archived]`); `riftboard reopen <b> <id>` brings one back |`
- In the paragraph under the table (`Filters combine: …`), after `` `--open`/`--done`, `` add
  `(--done also lists archived cards)`.

Check: `grep -n "archive" skills/riftboard/SKILL.md` shows the three additions.

Commit (in pi-kit): `riftboard skill: archive, and list/show/reopen on archived cards`

---

## Out of scope

- Opening an archived card's drawer (the archive page lists and reopens only); card links (`tk_…`) to an
  archived card open the drawer's "not found".
- Deleting or editing cards inside the archive; archiving from the All view; automatic archiving of any kind.
- Moving late edits into `archive/<id>/` automatically, and any de-duplication of two devices archiving or
  reopening the same card at once.
- Keeping a late move (a peer dragging the card out of Done while it was archived).
- Any Rust / riftpipe-core / wasm change (none is needed: sync classes are by file name).
- Paging or lazy-loading the archive page for very large archives.
- Shipping it live (the card's last subtask): that is the owner's `deploy/fastloop.sh` run after review.
