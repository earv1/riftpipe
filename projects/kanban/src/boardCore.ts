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
  sanitizeAuthor,
  sanitizeFileName,
  splitCardMd,
} from "./boardFormat.ts";
import { attachmentTooLarge } from "./attachments.ts";
import { Table, parseRow, type FileApi } from "../../../npm/src/rows.ts";
import { TICKETS, structuralChanges } from "./ticketRow.ts";
import { createEditSettler, EDIT_SETTLE_MS } from "./editSettle.ts";
import { retitleBoardMd } from "./projects.ts";
import { cleanTags, tagChanges, tagRowFields } from "./tags.ts";
import { subtaskProgress } from "./subtasks.ts";
import { BOARD_NAME_FILE, boardNameToml, cleanBoardName, parseBoardName } from "./boardName.ts";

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
   *  `tickets/<id>/` dir) or, where the file API keeps tombstones (the web app; the CLI's
   *  `isDeleted` is always false), had (a deleted card's tombstoned `card.md`). */
  async function unusedId(project: string): Promise<string> {
    const bfs = deps.fsOf(project);
    const taken = new Set(await bfs.list("tickets"));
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
    const cardMdText = await deps.fsOf(project).read(tp(id, "card.md"));
    if (cardMdText === null) return null;
    return cardFromFiles(id, cardMdText, await metaText(project, id), columns);
  }

  async function allCards(project: string, columns: string[]): Promise<{ cards: Card[]; leftovers: string[] }> {
    const bfs = deps.fsOf(project);
    const ids = await bfs.list("tickets");
    const cards: Card[] = [];
    const leftovers: string[] = [];
    for (const id of ids) {
      if (id.startsWith(".")) continue;
      const card = await readCardIfPresent(project, id, columns);
      if (card) cards.push(card);
      else if ((await bfs.isDeleted(tp(id, "card.md"))) && (await filesUnder(project, tp(id))).length > 0) {
        leftovers.push(id);
      }
    }
    return { cards, leftovers: leftovers.sort() };
  }

  async function getBoard(project: string): Promise<Board> {
    const { title, columns, repo } = parseBoardMd(await boardText(project));
    const { cards, leftovers } = await allCards(project, columns);
    return { title, columns, repo, cards, leftovers };
  }

  async function getCard(project: string, id: string): Promise<Card | null> {
    const { columns } = parseBoardMd(await boardText(project));
    return readCardIfPresent(project, id, columns);
  }

  async function getCardDetail(project: string, id: string): Promise<CardDetail | null> {
    const { columns } = parseBoardMd(await boardText(project));
    const card = await readCardIfPresent(project, id, columns);
    if (!card) return null;
    const { description } = splitCardMd((await deps.fsOf(project).read(tp(id, "card.md"))) ?? "");
    const comments = await readComments(project, id);
    const attachments = await listAttachments(project, id);
    return { ...card, description, comments, attachments };
  }

  async function readComments(project: string, id: string): Promise<Comment[]> {
    const bfs = deps.fsOf(project);
    const out: Comment[] = [];
    for (const fname of await bfs.list(tp(id, "comments"))) {
      if (!fname.endsWith(".md")) continue;
      const stem = fname.slice(0, -3);
      const parsed = parseCommentName(stem);
      if (!parsed) continue;
      const [ts, author] = parsed;
      const text = ((await bfs.read(tp(id, `comments/${fname}`))) ?? "").replace(/\s+$/, "");
      out.push({ id: stem, author, ts, text });
    }
    out.sort((a, b) => a.ts.localeCompare(b.ts));
    return out;
  }

  async function addCard(
    project: string,
    column: string,
    title: string,
    opts: { tags?: string[]; description?: string } = {},
  ): Promise<Card> {
    const { columns } = parseBoardMd(await boardText(project));
    const col = column && column.length ? column : (columns[0] ?? "Todo");
    // A card in a column its board lacks would be on no column: invisible.
    if (!columns.includes(col)) throw new Error(`no column “${col}” on ${project} (columns: ${columns.join(", ")})`);
    const id = await unusedId(project);
    const existing = (await allCards(project, columns)).cards;
    const maxPos = existing
      .filter((c) => c.column === col)
      .reduce((m, c) => Math.max(m, c.position), -1);
    const finalTitle = title && title.length ? title : id;
    const tags = cleanTags(opts.tags ?? []);
    await deps.fsOf(project).write(tp(id, "card.md"), cardMd(finalTitle, opts.description ?? ""));
    const done = isDoneColumn(columns, col);
    await ticketsOf(project).put(id, { column: col, position: maxPos + 1, done, ...tagRowFields(tags) });
    await deps.logEvent("card.create", { id, column: col, title: finalTitle, ...(tags.length > 0 ? { tags } : {}) }, project);
    return { id, title: finalTitle, column: col, position: maxPos + 1, done, tags, subtasks: subtaskProgress(opts.description ?? "") };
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

  async function patchCard(
    project: string,
    id: string,
    patch: Partial<Pick<Card, "title" | "column" | "position">> & { description?: string },
  ): Promise<Card> {
    await migrateLegacyMeta(project, id);
    const { columns } = parseBoardMd(await boardText(project));
    const card = await readCard(project, id, columns);
    const bfs = deps.fsOf(project);
    const before = { ...card };
    const oldCardMd = (await bfs.read(tp(id, "card.md"))) ?? "";
    let { description } = splitCardMd(oldCardMd);
    const oldDescription = description;

    if (patch.column !== undefined) card.column = patch.column;
    if (patch.position !== undefined) card.position = patch.position;
    // Done follows the column: a move writes the flag too (older peers and row queries read it).
    const moved = card.column !== before.column;
    if (moved) card.done = isDoneColumn(columns, card.column);
    if (patch.title !== undefined) card.title = patch.title === "" ? id : patch.title;
    const touchedText = patch.title !== undefined || patch.description !== undefined;
    if (patch.description !== undefined) {
      description = patch.description;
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
   *  then one row.toml patch (column, position, done and tags together) and at most one card.md
   *  write. The card is read when the edit runs, so `description` as a function is applied to
   *  the description current then (e.g. append a section without reverting a concurrent edit).
   *  A new column puts the card at its bottom. Throws on an absent card, an unknown column or a
   *  bad tag, with nothing written. Logs what changed, like `patchCard` and `setTags`. */
  const editCard = async (project: string, id: string, edit: CardEdit): Promise<Card> => {
    const b = await getBoard(project);
    if (edit.column !== undefined && !b.columns.includes(edit.column)) {
      throw new Error(`no column “${edit.column}” (columns: ${b.columns.join(", ")})`);
    }
    const before = await readCardIfPresent(project, id, b.columns);
    if (!before) throw new Error(`no card ${id}`);
    const target = columnForDone(b.columns, before.column, edit.column, edit.done);
    const tags = tagChanges(before.tags, edit.addTags ?? [], edit.removeTags ?? []);
    const title = edit.title === undefined ? undefined : edit.title === "" ? id : edit.title;

    await migrateLegacyMeta(project, id);
    const bfs = deps.fsOf(project);
    const oldDescription = splitCardMd((await bfs.read(tp(id, "card.md"))) ?? "").description;
    const description = typeof edit.description === "function" ? edit.description(oldDescription) : edit.description;
    const moved = target !== before.column;
    const position = moved
      ? b.cards.filter((c) => c.column === target && c.id !== id).reduce((m, c) => Math.max(m, c.position), 0) + 1
      : undefined;
    const done = moved ? isDoneColumn(b.columns, target) : undefined;
    const rowChanges = { ...structuralChanges({ column: moved ? target : undefined, position, done }), ...tags.changes };
    if (Object.keys(rowChanges).length) await ticketsOf(project).patch(id, rowChanges);
    const newTitle = title ?? before.title;
    const newDescription = description ?? oldDescription;
    if (newTitle !== before.title || newDescription !== oldDescription) {
      await bfs.write(tp(id, "card.md"), cardMd(newTitle, newDescription));
    }

    if (moved) await deps.logEvent("card.move", { id, from: before.column, to: target }, project);
    if (tags.added.length || tags.removed.length) await deps.logEvent("card.tag", { id, added: tags.added, removed: tags.removed }, project);
    if (newTitle !== before.title) settlerOf(project).queue(id, "title", before.title, newTitle);
    if (newDescription !== oldDescription) settlerOf(project).queue(id, "description", oldDescription, newDescription);
    return {
      ...before,
      title: newTitle,
      column: target,
      position: position ?? before.position,
      done: done ?? before.done,
      tags: [...before.tags.filter((t) => !tags.removed.includes(t)), ...tags.added].sort(),
      subtasks: subtaskProgress(newDescription),
    };
  };

  /** Add / remove tags on card `id` (one row patch: add = field set, remove = field deleted) and
   *  log ONE card.tag event of what actually changed. Throws if the card is absent. */
  const setTags = async (project: string, id: string, add: string[], remove: string[]): Promise<Card> => {
    await migrateLegacyMeta(project, id);
    const { columns } = parseBoardMd(await boardText(project));
    const card = await readCardIfPresent(project, id, columns);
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

  /** Delete a card: card.md FIRST (so no peer renders a half-deleted card), then every other file
   *  under tickets/<id>/ (a legacy meta.toml included), row.toml last. */
  async function deleteCard(project: string, id: string): Promise<void> {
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

  /** Card `id`'s attachments, sorted by name. */
  async function listAttachments(project: string, id: string): Promise<Attachment[]> {
    const dir = tp(id, "attachments");
    return (await deps.fsOf(project).list(dir))
      .filter((name) => !name.startsWith("."))
      .sort()
      .map((name) => ({ name, path: `${dir}/${name}` }));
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

  /** Delete attachment `name` of card `id`. */
  async function deleteAttachment(project: string, id: string, name: string): Promise<void> {
    await deps.fsOf(project).remove(tp(id, `attachments/${name}`));
    await deps.logEvent("attachment.delete", { id, name }, project);
  }

  /** Delete one comment of card `id`. */
  async function deleteComment(project: string, id: string, commentId: string): Promise<void> {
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

  return {
    getBoard,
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
  };
}
export type BoardApi = ReturnType<typeof createBoard>;
