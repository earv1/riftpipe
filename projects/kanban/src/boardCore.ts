// The board **operations** — the kanban API, over an injected file API and
// event logger. Platform-neutral: the browser (`board.ts`) wires this to the
// synced OPFS tree (`fs.ts`) and the wasm event log; the `riftboard` CLI runs
// the same ops over a local directory. Each mutation writes the relevant
// file(s); the injected `fs` decides what persisting/syncing means.
import {
  type Attachment,
  type Board,
  type Card,
  type CardDetail,
  type CardWorker,
  type Comment,
  type ProjectBoard,
  type ProjectInfo,
  boardMd,
  cardFromFiles,
  cardMd,
  DEFAULT_COLUMNS,
  doneColumn,
  isDoneColumn,
  firstHeading,
  isoNow,
  parseBoardMd,
  parseCommentName,
  parseMeta,
  sanitizeAuthor,
  sanitizeFileName,
  splitCardMd,
} from "./boardFormat.ts";
import { attachmentTooLarge } from "./attachments.ts";
import { Table, isValidId, parseRow, type FileApi } from "../../../npm/src/rows.ts";
import { TICKETS, structuralChanges } from "./ticketRow.ts";
import { createEditSettler, EDIT_SETTLE_MS } from "./editSettle.ts";
import { retitleBoardMd } from "./projects.ts";
import { ARCHIVE_DIR, ARCHIVED_AT, sortArchived, type ArchivedCard, type ArchivedCardDetail } from "./archive.ts";
import { cleanTags, tagChanges, tagRowFields, tagsFromRow } from "./tags.ts";
import { subtaskProgress } from "./subtasks.ts";
import { BOARD_NAME_FILE, boardNameToml, cleanBoardName, parseBoardName } from "./boardName.ts";
import { ASSIGNEE_FIELD, cleanAssignee } from "./assignee.ts";
import { measured } from "./perfTrace.ts";
import { mapLimited } from "./mapLimited.ts";
import { commentFiles, isDoingColumn, isStartedComment, workerFrom } from "./worker.ts";
import { addColumnTo, checkDoneKept, cleanColumnName, moveColumnIn, removeColumnFrom, renameColumnIn, replaceBoardColumns } from "./columnEdit.ts";

/** How many cards a board reload reads at once (`mapLimited`). */
const READS_AT_ONCE = 16;

/** A board as `loadBoard` read it, kept so a later change can be patched in (`patchBoard`): with
 *  the archived ids, not just their count. */
export interface LoadedBoard {
  board: Board;
  archivedIds: Set<string>;
}

/** The cards whose files changed `paths` (paths of one board) name: `tickets/<id>/…` and
 *  `archive/<id>/…`. Null when a path can change more than one card (board.md: the columns and
 *  title; the board's name file; anything else), so the board needs a full reload. */
export function changedCardIds(paths: Iterable<string>): Set<string> | null {
  const ids = new Set<string>();
  for (const p of paths) {
    const m = /^(?:tickets|archive)\/([^/]+)\/./.exec(p);
    if (m === null || m[1].startsWith(".")) return null;
    ids.add(m[1]);
  }
  return ids;
}

/** The cards `patchBoard` should reread for changed `paths` of the board `loaded` holds, or null
 *  when a full reload is due: a path outside one card's files (`changedCardIds`), or more cards
 *  than a full reload's cost (all of them, about as many reads per card) makes worth reading one
 *  by one — a resync landing a batch of a peer's changes. */
export function cardsToReread(loaded: LoadedBoard, paths: Iterable<string>): Set<string> | null {
  const ids = changedCardIds(paths);
  if (ids === null || ids.size > Math.max(READS_AT_ONCE, loaded.board.cards.length / 2)) return null;
  return ids;
}

export type LoadedColumns = { topic: string; hasBoardMd: boolean; caughtUp: boolean };

/** A joiner may use fallback columns only after catch-up and a reload of that topic's files. */
export function boardColumnsReady(loaded: LoadedColumns | null, topic: string, useLocalDefaults: boolean): boolean {
  return loaded?.topic === topic && (loaded.hasBoardMd || useLocalDefaults || loaded.caughtUp);
}

export interface BoardFs extends FileApi {
  readBytes(p: string): Promise<Uint8Array | null>;
  writeBytes(p: string, data: Uint8Array): Promise<boolean>;
  isDeleted(p: string): Promise<boolean>;
  isFile(p: string): Promise<boolean>;
}
export interface BoardDeps {
  /** The file API of board `project`, paths relative to that board's root. */
  fsOf(project: string): BoardFs;
  /** Append an event to `project`'s log (`""` = the tree-level log). */
  logEvent(kind: string, data: Record<string, unknown>, project: string): Promise<void>;
  /** The board (synced tree) writes land on; a pending card.edit typed on another is dropped. */
  boardId(): string;
}

/** `editCard`'s changes; an absent field is left as it is. */
export interface CardEdit {
  title?: string;
  /** The new description, or a function of the current one. */
  description?: string | ((current: string) => string);
  column?: string;
  /** Move the card into the Done column (true) or, from it, to the first column (false). Done
   *  follows the column; a `column` that contradicts it is an error. */
  done?: boolean;
  addTags?: string[];
  removeTags?: string[];
  /** The new assignee (`cleanAssignee`: trimmed; "" or null = unassign). */
  assignee?: string | null;
}

/** Where an edit puts a card now in `current`: `column` if given, else the Done column for
 *  `done: true`, the first column that isn't Done for `done: false` from the Done column, else
 *  where it is. Throws when `column` and `done` disagree, or when an open card has no column to
 *  go to (the board's only column is Done). */
export function columnForDone(columns: string[], current: string, column?: string, done?: boolean): string {
  if (column !== undefined && done !== undefined && isDoneColumn(columns, column) !== done) {
    throw new Error(`a card in “${column}” is ${done ? "open" : "done"}: the Done column is “${doneColumn(columns) ?? "none"}”`);
  }
  if (column !== undefined) return column;
  if (done === true) return doneColumn(columns) ?? current;
  if (done === false && isDoneColumn(columns, current)) {
    const open = columns.find((c) => !isDoneColumn(columns, c));
    if (open === undefined) throw new Error(`the board's only column is its Done column “${current}”: there's no column to reopen the card in`);
    return open;
  }
  return current;
}

export function createBoard(deps: BoardDeps) {
  /** `project`'s tickets table (`tickets/<id>/row.toml` under `deps.fsOf(project)`). */
  const ticketsOf = (project: string): Table =>
    new Table(deps.fsOf(project), { ...TICKETS, dir: "tickets" });
  const tp = (id: string, rel?: string) => (rel ? `tickets/${id}/${rel}` : `tickets/${id}`);

  /** `project`'s archive table (`archive/<id>/row.toml`): the tickets spec, another dir. */
  const archiveOf = (project: string): Table =>
    new Table(deps.fsOf(project), { ...TICKETS, dir: ARCHIVE_DIR });
  const ap = (id: string, rel?: string) => (rel ? `${ARCHIVE_DIR}/${id}/${rel}` : `${ARCHIVE_DIR}/${id}`);

  /** A card's structural fields text: its `row.toml`, else a legacy `meta.toml`, else empty. */
  async function metaText(project: string, id: string): Promise<string> {
    const bfs = deps.fsOf(project);
    return (await bfs.read(ticketsOf(project).rowPath(id))) ?? (await bfs.read(tp(id, "meta.toml"))) ?? "";
  }

  /** Move a legacy `meta.toml` to `row.toml` (unless a row already exists — it wins), then drop it. */
  async function migrateLegacyMeta(project: string, id: string): Promise<void> {
    const bfs = deps.fsOf(project);
    const legacy = tp(id, "meta.toml");
    const old = await bfs.read(legacy);
    if (old === null) return;
    if ((await bfs.read(ticketsOf(project).rowPath(id))) === null) await ticketsOf(project).put(id, parseRow(old, TICKETS));
    await bfs.remove(legacy);
  }

  function newId(): string {
    return "tk_" + Math.floor(Math.random() * 4_294_967_296).toString(16).padStart(8, "0");
  }

  /** A fresh card id for `project`: `newId()`, drawn again while it names a card the board has (a
   *  `tickets/<id>/` or `archive/<id>/` dir) or, where the file API keeps tombstones (the web app;
   *  the CLI's `isDeleted` is always false), had (a deleted card's tombstoned `card.md`). */
  async function unusedId(project: string): Promise<string> {
    const bfs = deps.fsOf(project);
    const taken = new Set([...(await bfs.list("tickets")), ...(await bfs.list(ARCHIVE_DIR))]);
    for (;;) {
      const id = newId();
      if (!taken.has(id) && !(await bfs.isDeleted(tp(id, "card.md")))) return id;
    }
  }

  /** `project`'s board.md text, or (absent — not created, or still syncing) the default board
   *  titled by its slug. Never writes: only initBoard writes a board.md. */
  const boardText = async (project: string): Promise<string> =>
    (await deps.fsOf(project).read("board.md")) ?? boardMd(project, DEFAULT_COLUMNS);

  async function readCard(project: string, id: string, columns: string[]): Promise<Card> {
    const cardMdText = (await deps.fsOf(project).read(tp(id, "card.md"))) ?? "";
    return cardFromFiles(id, cardMdText, await metaText(project, id), columns);
  }

  /** `readCard`, or `null` when `card.md` is absent — being deleted (card.md goes first) — or
   *  not a card. */
  async function readCardIfPresent(project: string, id: string, columns: string[]): Promise<Card | null> {
    const [cardMdText, meta] = await Promise.all([deps.fsOf(project).read(tp(id, "card.md")), metaText(project, id)]);
    if (cardMdText === null) return null;
    return cardFromFiles(id, cardMdText, meta, columns);
  }

  /** Whether card `id` is archived: `archive/<id>/card.md` is a file (written last by archiveCard). */
  async function isArchived(project: string, id: string): Promise<boolean> {
    return await deps.fsOf(project).isFile(ap(id, "card.md"));
  }

  /** The ids `project`'s archive holds (an `archive/<id>/card.md` file), sorted. */
  async function archivedIds(project: string): Promise<string[]> {
    const bfs = deps.fsOf(project);
    const ids = (await bfs.list(ARCHIVE_DIR)).filter((id) => !id.startsWith(".") && isValidId(id));
    const archived = await mapLimited(ids, READS_AT_ONCE, (id) => bfs.isFile(ap(id, "card.md")));
    return ids.filter((_, i) => archived[i]).sort();
  }


  /** Who is on the card whose folder is `base` (`tickets/<id>`): the author of its newest comment
   *  starting "started:" (`worker.ts`), or null. Reads the comment texts overlapped (`mapLimited`): agents
   *  write "started:" first, so on a busy card it is usually the oldest of many. */
  async function readWorker(project: string, base: string): Promise<CardWorker | null> {
    const bfs = deps.fsOf(project);
    const files = commentFiles(await bfs.list(`${base}/comments`));
    const texts = await mapLimited(files, READS_AT_ONCE, (f) => bfs.read(`${base}/comments/${f.stem}.md`));
    const i = texts.findIndex((t) => isStartedComment(t ?? ""));
    return i < 0 ? null : workerFrom(files, files[i]);
  }

  /** What `tickets/<id>/` shows on the board, for a card that isn't archived: the card, else
   *  whether it is a leftover (`Board.leftovers`). */
  async function readTicket(project: string, id: string, columns: string[]): Promise<{ card: Card | null; leftover: boolean }> {
    const card = await readCardIfPresent(project, id, columns);
    if (card !== null && isDoingColumn(card.column)) {
      const worker = await readWorker(project, tp(id));
      if (worker !== null) card.worker = worker;
    }
    const leftover = !card && (await deps.fsOf(project).isDeleted(tp(id, "card.md"))) && (await filesUnder(project, tp(id))).length > 0;
    return { card, leftover };
  }

  /** `readCardIfPresent` for a live card: `null` for an archived one. A tickets/<id>/card.md next
   *  to an archived card is a late edit that beat the archive's delete: it belongs to the archived
   *  card (`readArchivedCard`), never to the board. */
  async function readLiveCard(project: string, id: string, columns: string[]): Promise<Card | null> {
    if (await isArchived(project, id)) return null;
    return await readCardIfPresent(project, id, columns);
  }

  async function allCards(project: string, columns: string[]): Promise<{ cards: Card[]; leftovers: string[]; archivedIds: Set<string> }> {
    const archived = new Set(await archivedIds(project));
    const bfs = deps.fsOf(project);
    const ids = (await bfs.list("tickets")).filter((id) => !id.startsWith(".") && !archived.has(id));
    const cards: Card[] = [];
    const leftovers: string[] = [];
    const read = await mapLimited(ids, READS_AT_ONCE, (id) => readTicket(project, id, columns));
    read.forEach(({ card, leftover }, i) => {
      if (card) cards.push(card);
      else if (leftover) leftovers.push(ids[i]);
    });
    return { cards, leftovers: leftovers.sort(), archivedIds: archived };
  }

  /** `project`'s board, read whole, with what `patchBoard` needs to patch it later. */
  async function loadBoard(project: string): Promise<LoadedBoard> {
    const text = await deps.fsOf(project).read("board.md");
    const { title, columns, repo } = parseBoardMd(text ?? boardMd(project, DEFAULT_COLUMNS));
    const { cards, leftovers, archivedIds } = await allCards(project, columns);
    return { board: { title, columns, hasBoardMd: text !== null, repo, cards, leftovers, archived: archivedIds.size }, archivedIds };
  }

  async function getBoard(project: string): Promise<Board> {
    return (await loadBoard(project)).board;
  }

  /** `loaded` (`project` as `loadBoard` read it) with cards `ids` read again: each one's card,
   *  leftover and archived state as `loadBoard` would read them now; every other card, the title
   *  and the columns as they were (board.md isn't read: a change to it needs `loadBoard`). A new
   *  card goes after the others. `loaded` itself is left as it was. */
  async function patchBoard(project: string, loaded: LoadedBoard, ids: Iterable<string>): Promise<LoadedBoard> {
    const { columns } = loaded.board;
    const bfs = deps.fsOf(project);
    const list = [...ids];
    const read = await mapLimited(list, READS_AT_ONCE, async (id) => {
      // As `archivedIds` and `allCards` decide it: an archived card is neither a card nor a leftover.
      // Both read at once: under load each OPFS round trip can take 100+ ms.
      const [archived, ticket] = await Promise.all([isValidId(id) && bfs.isFile(ap(id, "card.md")), readTicket(project, id, columns)]);
      return archived ? { archived, card: null, leftover: false } : { archived, ...ticket };
    });
    const now = new Map(list.map((id, i) => [id, read[i]]));
    const archivedIds = new Set(loaded.archivedIds);
    for (const [id, { archived }] of now) archived ? archivedIds.add(id) : archivedIds.delete(id);
    const cards: Card[] = [];
    for (const c of loaded.board.cards) {
      const n = now.get(c.id);
      if (n === undefined) cards.push(c);
      else if (n.card) cards.push(n.card);
    }
    const had = new Set(loaded.board.cards.map((c) => c.id));
    for (const [id, { card }] of now) if (card && !had.has(id)) cards.push(card);
    const leftovers = loaded.board.leftovers.filter((id) => !now.has(id));
    for (const [id, { leftover }] of now) if (leftover) leftovers.push(id);
    return { board: { ...loaded.board, cards, leftovers: leftovers.sort(), archived: archivedIds.size }, archivedIds };
  }

  async function getCard(project: string, id: string): Promise<Card | null> {
    const { columns } = parseBoardMd(await boardText(project));
    return readLiveCard(project, id, columns);
  }

  async function getCardDetail(project: string, id: string): Promise<CardDetail | null> {
    const { columns } = parseBoardMd(await boardText(project));
    const card = await readLiveCard(project, id, columns);
    if (!card) return null;
    const comments = await readComments(project, id);
    const attachments = await listAttachments(project, id);
    return { ...card, comments, attachments };
  }

  async function readCommentsIn(project: string, base: string): Promise<Comment[]> {
    const bfs = deps.fsOf(project);
    const out: Comment[] = [];
    for (const fname of await bfs.list(`${base}/comments`)) {
      if (!fname.endsWith(".md")) continue;
      const stem = fname.slice(0, -3);
      const parsed = parseCommentName(stem);
      if (!parsed) continue;
      const [ts, author] = parsed;
      const text = ((await bfs.read(`${base}/comments/${fname}`)) ?? "").replace(/\s+$/, "");
      out.push({ id: stem, author, ts, text });
    }
    out.sort((a, b) => a.ts.localeCompare(b.ts));
    return out;
  }
  const readComments = (project: string, id: string): Promise<Comment[]> => readCommentsIn(project, tp(id));

  async function addCard(
    project: string,
    column: string,
    title: string,
    opts: { tags?: string[]; description?: string; assignee?: string } = {},
  ): Promise<Card> {
    const { columns } = parseBoardMd(await measured("add:boardText", () => boardText(project)));
    const col = column && column.length ? column : (columns[0] ?? "Todo");
    // A card in a column its board lacks would be on no column: invisible.
    if (!columns.includes(col)) throw new Error(`no column “${col}” on ${project} (columns: ${columns.join(", ")})`);
    const id = await measured("add:unusedId", () => unusedId(project));
    const existing = (await measured("add:allCards", () => allCards(project, columns))).cards;
    const maxPos = existing
      .filter((c) => c.column === col)
      .reduce((m, c) => Math.max(m, c.position), -1);
    const finalTitle = title && title.length ? title : id;
    const tags = cleanTags(opts.tags ?? []);
    const assignee = cleanAssignee(opts.assignee ?? "");
    await measured("add:writeCard", () => deps.fsOf(project).write(tp(id, "card.md"), cardMd(finalTitle, opts.description ?? "")));
    const done = isDoneColumn(columns, col);
    await measured("add:writeRow", () => ticketsOf(project).put(id, { column: col, position: maxPos + 1, done, ...tagRowFields(tags), ...(assignee === null ? {} : { [ASSIGNEE_FIELD]: assignee }) }));
    await measured("add:logEvent", () => deps.logEvent("card.create", { id, column: col, title: finalTitle, ...(tags.length > 0 ? { tags } : {}), ...(assignee === null ? {} : { assignee }) }, project));
    const description = opts.description ?? "";
    return { id, title: finalTitle, column: col, position: maxPos + 1, done, tags, assignee, description, subtasks: subtaskProgress(description) };
  }

  /** Edit settlers, one per project: live saves fire per keystroke; history records ONE
   *  card.edit per field once typing settles (`editSettle.ts`) — on the board it was typed on,
   *  or not at all. */
  const settlers = new Map<string, ReturnType<typeof createEditSettler>>();
  const settlerOf = (project: string) => {
    let s = settlers.get(project);
    if (!s) {
      s = createEditSettler({ settleMs: EDIT_SETTLE_MS, board: deps.boardId, log: (data) => deps.logEvent("card.edit", data, project) });
      settlers.set(project, s);
    }
    return s;
  };

  /** Write pending (unsettled) card.edit events now, before the page switches
   *  boards or goes away. */
  const flushPendingEdits = async (): Promise<void> => {
    for (const s of settlers.values()) await s.flush();
  };

  // On an archived card (an open drawer, a peer's late edit) this writes tickets/<id>/: a late edit the archived card reads through (decision: plan-archive.md rule 5).
  // A title or description edit needs tickets/<id>/card.md: without it (the card was archived or
  // deleted under an open pop-up) it would write a card.md holding only that field, so it throws.
  async function patchCard(
    project: string,
    id: string,
    patch: Partial<Pick<Card, "title" | "column" | "position">> & { description?: string },
  ): Promise<Card> {
    const bfs = deps.fsOf(project);
    const touchedText = patch.title !== undefined || patch.description !== undefined;
    const oldCardMd = await bfs.read(tp(id, "card.md"));
    if (touchedText && oldCardMd === null) throw new Error(`no card ${id}`);
    await migrateLegacyMeta(project, id);
    const { columns } = parseBoardMd(await boardText(project));
    const card = await readCard(project, id, columns);
    const before = { ...card };
    let { description } = splitCardMd(oldCardMd ?? "");
    const oldDescription = description;

    if (patch.column !== undefined) card.column = patch.column;
    if (patch.position !== undefined) card.position = patch.position;
    // Done follows the column: a move writes the flag too (older peers and row queries read it).
    const moved = card.column !== before.column;
    if (moved) card.done = isDoneColumn(columns, card.column);
    if (patch.title !== undefined) card.title = patch.title === "" ? id : patch.title;
    if (patch.description !== undefined) {
      description = patch.description;
      card.description = description;
      card.subtasks = subtaskProgress(description);
    }

    // Write only the structural fields this patch names (one read + one write of row.toml; other
    // fields — a peer's concurrent edit, extra fields a CLI user added — are left untouched); only
    // re-serialize card.md when title or description changed (avoids prose drift).
    const rowChanges = structuralChanges({ column: patch.column, position: patch.position, done: moved ? card.done : undefined });
    if (Object.keys(rowChanges).length) await ticketsOf(project).patch(id, rowChanges);
    if (touchedText) await bfs.write(tp(id, "card.md"), cardMd(card.title, description));

    // Record semantic history — the same events the old server logged. A move into or out of
    // the Done column is just the move (no separate card.check).
    if (moved) await deps.logEvent("card.move", { id, from: before.column, to: card.column }, project);
    if (card.title !== before.title) settlerOf(project).queue(id, "title", before.title, card.title);
    if (patch.description !== undefined && description !== oldDescription) {
      settlerOf(project).queue(id, "description", oldDescription, description);
    }
    return card;
  }

  /** Move card `id` to the bottom of `column` (must be one of its board's columns). Moving into
   *  the Done column marks it done, out of it open. */
  const moveCard = async (project: string, id: string, column: string): Promise<Card> => {
    const b = await getBoard(project);
    if (!b.columns.includes(column)) throw new Error(`no column “${column}” (columns: ${b.columns.join(", ")})`);
    const card = b.cards.find((c) => c.id === id);
    if (!card) throw new Error(`no card ${id}`);
    if (card.column === column) return card;
    const end = b.cards.filter((c) => c.column === column).reduce((m, c) => Math.max(m, c.position), 0) + 1;
    return await patchCard(project, id, { column, position: end });
  };

  /** Several changes to card `id` at once (the CLI's `edit`), checked before anything is written,
   *  then one row.toml patch (column, position, done, tags and assignee together) and at most one
   *  card.md write. The card is read when the edit runs, so `description` as a function is applied
   *  to the description current then (e.g. append a section without reverting a concurrent edit).
   *  A new column puts the card at its bottom. Throws on an absent card, an unknown column, a bad
   *  tag or a bad assignee, with nothing written. Logs what changed, like `patchCard` and `setTags`
   *  (an assignee change as card.assign, `assignee` null when unassigned). */
  const editCard = async (project: string, id: string, edit: CardEdit): Promise<Card> => {
    const b = await getBoard(project);
    if (edit.column !== undefined && !b.columns.includes(edit.column)) {
      throw new Error(`no column “${edit.column}” (columns: ${b.columns.join(", ")})`);
    }
    const before = await readLiveCard(project, id, b.columns);
    if (!before) throw new Error(`no card ${id}`);
    const target = columnForDone(b.columns, before.column, edit.column, edit.done);
    const tags = tagChanges(before.tags, edit.addTags ?? [], edit.removeTags ?? []);
    const title = edit.title === undefined ? undefined : edit.title === "" ? id : edit.title;
    const assignee = edit.assignee === undefined ? before.assignee : cleanAssignee(edit.assignee ?? "");
    const reassigned = assignee !== before.assignee;

    await migrateLegacyMeta(project, id);
    const bfs = deps.fsOf(project);
    const oldDescription = splitCardMd((await bfs.read(tp(id, "card.md"))) ?? "").description;
    const description = typeof edit.description === "function" ? edit.description(oldDescription) : edit.description;
    const moved = target !== before.column;
    const position = moved
      ? b.cards.filter((c) => c.column === target && c.id !== id).reduce((m, c) => Math.max(m, c.position), 0) + 1
      : undefined;
    const done = moved ? isDoneColumn(b.columns, target) : undefined;
    const rowChanges = {
      ...structuralChanges({ column: moved ? target : undefined, position, done }),
      ...tags.changes,
      ...(reassigned ? { [ASSIGNEE_FIELD]: assignee } : {}),
    };
    if (Object.keys(rowChanges).length) await ticketsOf(project).patch(id, rowChanges);
    const newTitle = title ?? before.title;
    const newDescription = description ?? oldDescription;
    if (newTitle !== before.title || newDescription !== oldDescription) {
      await bfs.write(tp(id, "card.md"), cardMd(newTitle, newDescription));
    }

    if (moved) await deps.logEvent("card.move", { id, from: before.column, to: target }, project);
    if (tags.added.length || tags.removed.length) await deps.logEvent("card.tag", { id, added: tags.added, removed: tags.removed }, project);
    if (reassigned) await deps.logEvent("card.assign", { id, assignee }, project);
    if (newTitle !== before.title) settlerOf(project).queue(id, "title", before.title, newTitle);
    if (newDescription !== oldDescription) settlerOf(project).queue(id, "description", oldDescription, newDescription);
    return {
      ...before,
      title: newTitle,
      column: target,
      position: position ?? before.position,
      done: done ?? before.done,
      tags: [...before.tags.filter((t) => !tags.removed.includes(t)), ...tags.added].sort(),
      assignee,
      description: newDescription,
      subtasks: subtaskProgress(newDescription),
    };
  };

  /** Add / remove tags on card `id` (one row patch: add = field set, remove = field deleted) and
   *  log ONE card.tag event of what actually changed. Throws if the card is absent. */
  const setTags = async (project: string, id: string, add: string[], remove: string[]): Promise<Card> => {
    await migrateLegacyMeta(project, id);
    const { columns } = parseBoardMd(await boardText(project));
    const card = await readLiveCard(project, id, columns);
    if (!card) throw new Error(`no card ${id}`);
    const { changes, added, removed } = tagChanges(card.tags, add, remove);
    if (added.length || removed.length) {
      await ticketsOf(project).patch(id, changes);
      await deps.logEvent("card.tag", { id, added, removed }, project);
    }
    return { ...card, tags: [...card.tags.filter((t) => !removed.includes(t)), ...added].sort() };
  };

  async function addComment(project: string, id: string, text: string, author?: string): Promise<Comment> {
    const clean = text.trim();
    const auth = sanitizeAuthor(author ?? "anon");
    const ts = isoNow();
    const name = `${ts}__${auth}`;
    await deps.fsOf(project).write(tp(id, `comments/${name}.md`), clean);
    await deps.logEvent("comment.add", { id, comment: name }, project);
    return { id: name, author: auth, ts, text: clean };
  }

  /** Every file under `dir` (recursively) in `project`, skipping dot-entries. */
  async function filesUnder(project: string, dir: string): Promise<string[]> {
    const bfs = deps.fsOf(project);
    const out: string[] = [];
    for (const name of await bfs.list(dir)) {
      if (name.startsWith(".")) continue;
      const p = `${dir}/${name}`;
      // A file check, not a read: a binary attachment reads as `null` text but is still a file,
      // and reading every byte just to tell files from directories is wasteful.
      if (await bfs.isFile(p)) out.push(p);
      else out.push(...(await filesUnder(project, p)));
    }
    return out;
  }

  /** Copy one file of `project`: `.md` as text (its text CRDT), anything else as bytes. Returns what
   *  it copied, or null when `from` is gone. */
  async function copyFile(project: string, from: string, to: string): Promise<string | Uint8Array | null> {
    const bfs = deps.fsOf(project);
    if (from.endsWith(".md")) {
      const text = await bfs.read(from);
      if (text !== null) await bfs.write(to, text);
      return text;
    }
    const bytes = await bfs.readBytes(from);
    if (bytes !== null) await bfs.writeBytes(to, bytes);
    return bytes;
  }

  /** Whether file `path` of `project` still holds `copied` (what `copyFile` copied from it). */
  async function stillHolds(project: string, path: string, copied: string | Uint8Array): Promise<boolean> {
    const bfs = deps.fsOf(project);
    if (typeof copied === "string") return (await bfs.read(path)) === copied;
    const now = await bfs.readBytes(path);
    return now !== null && now.length === copied.length && now.every((b, i) => b === copied[i]);
  }

  /** Throws for an archived card: a delete there (a pop-up that hasn't seen the archive yet) would
   *  remove a late file and log the delete on the archived id. */
  async function refuseArchived(project: string, id: string): Promise<void> {
    if (await isArchived(project, id)) throw new Error(`${id} is archived: reopen it first`);
  }

  /** Delete a card: card.md FIRST (so no peer renders a half-deleted card), then every other file
   *  under tickets/<id>/ (a legacy meta.toml included), row.toml last. Throws for an archived card. */
  async function deleteCard(project: string, id: string): Promise<void> {
    await refuseArchived(project, id);
    const { columns } = parseBoardMd(await boardText(project));
    const title = (await readCardIfPresent(project, id, columns))?.title ?? id;
    await ticketsOf(project).delete(id);
    await deps.logEvent("card.delete", { id, title }, project);
  }

  /** Remove the leftover files of a deleted card (`Board.leftovers`): everything under
   *  tickets/<id>/, row.toml last. A no-op unless its card.md is (still) deleted — a card that came
   *  back, or one still arriving, is never touched. */
  async function cleanLeftovers(project: string, id: string): Promise<void> {
    const bfs = deps.fsOf(project);
    const dir = tp(id);
    if ((await bfs.read(`${dir}/card.md`)) !== null || !(await bfs.isDeleted(`${dir}/card.md`))) return;
    await ticketsOf(project).delete(id);
  }

  /** Archived card `id` (null if not archived), read through its late files: tickets/<id>/card.md
   *  wins over archive/<id>/card.md, tags and assignee come from tickets/<id>/row.toml when it
   *  exists; column, position and archived-at from the archive row; always done. */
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
    return {
      ...card,
      done: true,
      tags: lateRow === null ? card.tags : tagsFromRow(lateRow),
      assignee: lateRow === null ? card.assignee : parseMeta(lateRow).assignee,
      archivedAt: typeof at === "string" ? at : null,
    };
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
   *  archive/<id>/ and tickets/<id>/ by file name, tickets/ winning), or null if not archived.
   *  What the read-only card pop-up (CardDetail) and `riftboard show` read. */
  async function getArchivedCardDetail(project: string, id: string): Promise<ArchivedCardDetail | null> {
    const { columns } = parseBoardMd(await boardText(project));
    const card = await readArchivedCard(project, id, columns);
    if (!card) return null;
    const comments = new Map<string, Comment>();
    for (const c of [...(await readCommentsIn(project, ap(id))), ...(await readCommentsIn(project, tp(id)))]) comments.set(c.id, c);
    const attachments = new Map<string, Attachment>();
    for (const a of [...(await listAttachmentsIn(project, ap(id))), ...(await listAttachmentsIn(project, tp(id)))]) attachments.set(a.name, a);
    return {
      ...card,
      comments: [...comments.values()].sort((a, b) => a.ts.localeCompare(b.ts)),
      attachments: [...attachments.values()].sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0)),
    };
  }

  /** Move card `id` (in the Done column) to archive/<id>/: every other file first, then row.toml
   *  (+ archived-at), card.md last; then what was copied is deleted from tickets/<id>/ (card.md
   *  first, row.toml last) and card.archive logged. A file that arrives or changes in tickets/<id>/
   *  during the move (a peer's comment, sketch stroke or tag) isn't deleted: it stays as a late
   *  file, which the archived card reads through and Reopen keeps. archive/<id>/ files the card no
   *  longer has (left by an interrupted reopen) are removed first. Throws, nothing written, for an
   *  archived, absent or not-done card. */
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
    const sources = await filesUnder(project, tp(id));
    // An interrupted reopen leaves archive/<id>/ files behind (its card.md, deleted first, is gone):
    // remove those the card no longer has, so archiving it again doesn't bring them back.
    const rels = new Set(sources.map((p) => p.slice(tp(id).length + 1)));
    for (const p of await filesUnder(project, ap(id))) if (!rels.has(p.slice(ap(id).length + 1))) await bfs.remove(p);
    /** Each tickets/<id>/ file the move copied, with the content it copied. */
    const copied = new Map<string, string | Uint8Array>();
    for (const p of sources) {
      if (p === rowPath || p === cardPath) continue;
      const content = await copyFile(project, p, ap(id, p.slice(tp(id).length + 1)));
      if (content !== null) copied.set(p, content);
    }
    const rowText = await bfs.read(rowPath);
    const fields = rowText === null ? {} : parseRow(rowText, TICKETS);
    await archiveOf(project).put(id, { ...fields, column: card.column, done: true, [ARCHIVED_AT]: archivedAt });
    const cardText = (await bfs.read(cardPath)) ?? "";
    await bfs.write(ap(id, "card.md"), cardText);

    if (await stillHolds(project, cardPath, cardText)) await bfs.remove(cardPath);
    for (const [p, content] of [...copied].sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))) {
      // `.wal` logs are append-only and stay (as Table.delete keeps them).
      if (!p.endsWith(".wal") && (await stillHolds(project, p, content))) await bfs.remove(p);
    }
    if (rowText !== null && (await stillHolds(project, rowPath, rowText))) await bfs.remove(rowPath);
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

  /** Reopen archived card `id`: to the bottom of the first column that isn't Done. Files a late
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

  async function listAttachmentsIn(project: string, base: string): Promise<Attachment[]> {
    const dir = `${base}/attachments`;
    return (await deps.fsOf(project).list(dir))
      .filter((name) => !name.startsWith("."))
      .sort()
      .map((name) => ({ name, path: `${dir}/${name}` }));
  }
  /** Card `id`'s attachments, sorted by name. */
  async function listAttachments(project: string, id: string): Promise<Attachment[]> {
    return await listAttachmentsIn(project, tp(id));
  }

  /** Attach `bytes` to card `id` as `name` (sanitized; an existing attachment of that name is
   *  replaced). Throws (nothing stored) if it's too large to sync (`attachmentTooLarge`), or if
   *  storage fails (e.g. quota). `synced: false`: stored here, but it won't sync (a `.png` that
   *  isn't a decodable PNG). */
  async function addAttachment(project: string, id: string, name: string, bytes: Uint8Array): Promise<{ name: string; synced: boolean }> {
    const clean = sanitizeFileName(name);
    const tooLarge = attachmentTooLarge(clean, bytes.length);
    if (tooLarge) throw new Error(tooLarge);
    const synced = await deps.fsOf(project).writeBytes(tp(id, `attachments/${clean}`), bytes);
    await deps.logEvent("attachment.add", { id, name: clean }, project);
    return { name: clean, synced };
  }

  /** An attachment's bytes, or `null` if it is gone. */
  async function readAttachment(project: string, path: string): Promise<Uint8Array | null> {
    return await deps.fsOf(project).readBytes(path);
  }

  /** Delete attachment `name` of card `id`. Throws for an archived card. */
  async function deleteAttachment(project: string, id: string, name: string): Promise<void> {
    await refuseArchived(project, id);
    await deps.fsOf(project).remove(tp(id, `attachments/${name}`));
    await deps.logEvent("attachment.delete", { id, name }, project);
  }

  /** Delete one comment of card `id`. Throws for an archived card. */
  async function deleteComment(project: string, id: string, commentId: string): Promise<void> {
    await refuseArchived(project, id);
    await deps.fsOf(project).remove(tp(id, `comments/${commentId}.md`));
    await deps.logEvent("comment.delete", { id, comment: commentId }, project);
  }

  /** Every board in `projects`, loaded. */
  const getAllBoards = async (projects: ProjectInfo[]): Promise<ProjectBoard[]> => {
    const out: ProjectBoard[] = [];
    for (const p of projects) out.push({ project: p.slug, ...(await getBoard(p.slug)) });
    return out;
  };

  /** A board's display name: `riftpipe-board.toml`, else `board.md`'s heading, else null. */
  const boardName = async (project: string): Promise<string | null> => {
    const bfs = deps.fsOf(project);
    const toml = await bfs.read(BOARD_NAME_FILE);
    if (toml !== null) {
      const parsed = parseBoardName(toml);
      if (parsed !== null) return parsed;
    }
    const md = await bfs.read("board.md");
    return md === null ? null : firstHeading(md);
  };

  /** Write `riftpipe-board.toml` from `board.md`'s title when the toml is absent and not deleted. */
  const backfillBoardName = async (project: string): Promise<boolean> => {
    const bfs = deps.fsOf(project);
    if ((await bfs.isFile(BOARD_NAME_FILE)) || (await bfs.isDeleted(BOARD_NAME_FILE))) return false;
    const md = await bfs.read("board.md");
    const title = md === null ? null : firstHeading(md);
    if (title === null) return false;
    await bfs.write(BOARD_NAME_FILE, boardNameToml(cleanBoardName(title)));
    return true;
  };

  /** Rename a board: update `riftpipe-board.toml`, retitle `board.md` if present, log `board.rename`. */
  const renameBoard = async (project: string, raw: string): Promise<string> => {
    const name = cleanBoardName(raw);
    const bfs = deps.fsOf(project);
    await bfs.write(BOARD_NAME_FILE, boardNameToml(name));
    const md = await bfs.read("board.md");
    if (md !== null) await bfs.write("board.md", retitleBoardMd(md, name));
    await deps.logEvent("board.rename", { name }, project);
    return name;
  };

  /** Initialize a new board: write `riftpipe-board.toml`, `board.md` if absent, log `board.create`. */
  const initBoard = async (project: string, raw: string, columns: string[] = DEFAULT_COLUMNS): Promise<string> => {
    const name = cleanBoardName(raw);
    const bfs = deps.fsOf(project);
    await bfs.write(BOARD_NAME_FILE, boardNameToml(name));
    if ((await bfs.read("board.md")) === null) {
      await bfs.write("board.md", boardMd(name, columns));
    }
    await deps.logEvent("board.create", { name, columns }, project);
    return name;
  };

  // ── Columns (`columnEdit.ts`): only board.md's `- ` lines change; the title, `repo:` and the rest stay ──

  /** `project`'s board.md text and its columns. Throws Error("the board is still syncing: try again in a moment")
   *  when board.md isn't here yet: an edit of the default columns would write a second board.md, and the sync
   *  could keep it over the real one (its title, `repo:` and columns). */
  const columnsOf = async (project: string): Promise<{ text: string; columns: string[] }> => {
    const text = await deps.fsOf(project).read("board.md");
    if (text === null) throw new Error("the board is still syncing: try again in a moment");
    return { text, columns: parseBoardMd(text).columns };
  };
  /** Write `project`'s board.md: `text` with its columns set to `columns`. */
  const writeColumns = async (project: string, text: string, columns: string[]): Promise<void> => {
    await deps.fsOf(project).write("board.md", replaceBoardColumns(text, columns));
  };

  /** Add column `raw` (`cleanColumnName`) to `project`, before its Done column; logs column.add. Returns the
   *  new columns. Throws, writing nothing, on a bad or taken name, or a name that would take over as the Done
   *  column (`checkDoneKept`: a column named Done on a board whose Done column is the last). */
  const addColumn = async (project: string, raw: string): Promise<string[]> => {
    const name = cleanColumnName(raw);
    const { text, columns } = await columnsOf(project);
    const next = addColumnTo(columns, name);
    checkDoneKept(columns, next);
    await writeColumns(project, text, next);
    await deps.logEvent("column.add", { column: name }, project);
    return next;
  };

  /** Rename `project`'s column `from` to `raw` (cleaned): board.md, then each live card in it (its row's
   *  `column`, and `done` as the new columns read it; no card.move each). Logs column.rename with how many
   *  cards moved. Returns the new columns; the same name writes nothing. Throws, writing nothing, when the
   *  rename would change which column is Done (`checkDoneKept`). */
  const renameColumn = async (project: string, from: string, raw: string): Promise<string[]> => {
    const name = cleanColumnName(raw);
    const { text, columns } = await columnsOf(project);
    const next = renameColumnIn(columns, from, name);
    if (name === from) return next;
    checkDoneKept(columns, next, { from, to: name });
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
   *  index it landed at. Returns the new columns; the same order writes nothing. Throws, writing nothing, when
   *  the move would change which column is Done (`checkDoneKept`: the last, on a board with no column named Done). */
  const moveColumn = async (project: string, column: string, to: number): Promise<string[]> => {
    const { text, columns } = await columnsOf(project);
    const next = moveColumnIn(columns, column, to);
    if (next.every((c, i) => c === columns[i])) return next;
    checkDoneKept(columns, next);
    await writeColumns(project, text, next);
    await deps.logEvent("column.move", { column, to: next.indexOf(column) }, project);
    return next;
  };

  /** Remove `project`'s column `column`: only an empty one (no live card in it; archived cards don't count)
   *  and never the last or the Done column (`checkDoneKept`). Logs column.remove. Returns the new columns. */
  const removeColumn = async (project: string, column: string): Promise<string[]> => {
    const { text, columns } = await columnsOf(project);
    const next = removeColumnFrom(columns, column);
    checkDoneKept(columns, next);
    const n = (await allCards(project, columns)).cards.filter((c) => c.column === column).length;
    if (n > 0) {
      throw new Error(`“${column}” still holds ${n === 1 ? "a card: move or archive it first" : `${n} cards: move or archive them first`}`);
    }
    await writeColumns(project, text, next);
    await deps.logEvent("column.remove", { column }, project);
    return next;
  };

  return {
    getBoard,
    loadBoard,
    patchBoard,
    getCard,
    getCardDetail,
    addCard,
    patchCard,
    moveCard,
    setTags,
    editCard,
    flushPendingEdits,
    addComment,
    deleteCard,
    cleanLeftovers,
    isArchived,
    listArchive,
    getArchivedCardDetail,
    archiveCard,
    archiveDone,
    unarchiveCard,
    listAttachments,
    addAttachment,
    readAttachment,
    deleteAttachment,
    deleteComment,
    getAllBoards,
    boardName,
    backfillBoardName,
    renameBoard,
    initBoard,
    addColumn,
    renameColumn,
    moveColumn,
    removeColumn,
  };
}
export type BoardApi = ReturnType<typeof createBoard>;
