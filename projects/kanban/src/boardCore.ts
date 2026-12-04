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
  firstHeading,
  isoNow,
  parseBoardMd,
  parseCommentName,
  sanitizeAuthor,
  sanitizeFileName,
  splitCardMd,
} from "./boardFormat.ts";
import { attachmentTooLarge } from "./attachments.ts";
import { isValidId, Table, parseRow, type FileApi } from "../../../npm/src/rows.ts";
import { TICKETS, structuralChanges } from "./ticketRow.ts";
import { createEditSettler, EDIT_SETTLE_MS } from "./editSettle.ts";
import { isValidProjectSlug, migrationSlug, projectPath, retitleBoardMd, RESERVED_PROJECT_NAMES } from "./projects.ts";
import { VOTES_PATH } from "./votes.ts";
import { cleanTags, tagChanges, tagRowFields } from "./tags.ts";
import { BOARD_NAME_FILE, boardNameToml, cleanBoardName, parseBoardName } from "./boardName.ts";

export interface BoardFs extends FileApi {
  readBytes(p: string): Promise<Uint8Array | null>;
  writeBytes(p: string, data: Uint8Array): Promise<boolean>;
  isDeleted(p: string): Promise<boolean>;
  isFile(p: string): Promise<boolean>;
}
export interface BoardDeps {
  fs: BoardFs;
  /** The file API of board `project`, paths relative to that board's root. */
  fsOf(project: string): BoardFs;
  /** Append an event to `project`'s log (`""` = the tree-level log). */
  logEvent(kind: string, data: Record<string, unknown>, project: string): Promise<void>;
  /** The board (synced tree) writes land on; a pending card.edit typed on another is dropped. */
  boardId(): string;
  /** Carry an old root board's votes (`from`, a .wal log) over to `to` — only when `to` has no
   *  entries yet. Called by `migrateRootBoard` at most once per project (`MIGRATED_MARKER`).
   *  The browser implements it; the CLI leaves it out (root votes stay put). */
  migrateVotes?(from: string, to: string): Promise<void>;
}

/** `editCard`'s changes; an absent field is left as it is. */
export interface CardEdit {
  title?: string;
  /** The new description, or a function of the current one. */
  description?: string | ((current: string) => string);
  column?: string;
  done?: boolean;
  addTags?: string[];
  removeTags?: string[];
}

/** In a project dir: written when an old root board's votes were carried into it, so no
 *  device (or re-run) ever replays them again. */
export const MIGRATED_MARKER = "migrated-from-root.toml";

/** What `migrateRootBoard` did. */
export interface RootMigration {
  /** The project the old board moved into; null when it could name none (no root board.md, and
   *  the tree already has projects). */
  slug: string | null;
  /** Root tickets copied into the project. */
  cards: number;
  /** Root tickets a project already has (or deleted): only their root copy was removed. */
  alreadyMoved: number;
  /** Root tickets with no card.md (a deleted card's leftovers): removed, not copied. */
  orphans: number;
  /** Root tickets left in place (no project to move them into). */
  left: string[];
}

const cardsN = (n: number) => `${n} card${n === 1 ? "" : "s"}`;

/** A one-paragraph report of a `migrateRootBoard` run, for the user who asked for it. */
export function migrationMessage(r: RootMigration | null): string {
  if (r === null) return "Nothing to move — the old board is gone (another device may have moved it already).";
  const parts: string[] = [];
  if (r.slug !== null) parts.push(`Moved ${cardsN(r.cards)} into project “${r.slug}”.`);
  if (r.alreadyMoved > 0) parts.push(`${cardsN(r.alreadyMoved)} already in a project: only the old copy was removed.`);
  if (r.orphans > 0) parts.push(`Removed the leftover files of ${cardsN(r.orphans)} deleted before.`);
  if (r.left.length > 0) {
    parts.push(`${cardsN(r.left.length)} left at the tree root (${r.left.join(", ")}): no old board.md names a project for them.`);
  }
  return parts.join(" ");
}

export function createBoard(deps: BoardDeps) {
  const fs = deps.fs;
  const tables = new Map<string, Table>();
  /** `project`'s tickets table (`tickets/<id>/row.toml` under `deps.fsOf(project)`). */
  const ticketsOf = (project: string): Table => {
    let t = tables.get(project);
    if (!t) {
      t = new Table(deps.fsOf(project), { ...TICKETS, dir: "tickets" });
      tables.set(project, t);
    }
    return t;
  };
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

  /** `project`'s board.md text, or (absent — not created, or still syncing) the default board
   *  titled by its slug. Never writes: only createProject writes a board.md. */
  const boardText = async (project: string): Promise<string> =>
    (await deps.fsOf(project).read("board.md")) ?? boardMd(project, DEFAULT_COLUMNS);

  async function readCard(project: string, id: string, defaultCol: string): Promise<Card> {
    const cardMdText = (await deps.fsOf(project).read(tp(id, "card.md"))) ?? "";
    return cardFromFiles(id, cardMdText, await metaText(project, id), defaultCol);
  }

  /** `readCard`, or `null` when `card.md` is absent — being deleted (card.md goes first) — or
   *  not a card. */
  async function readCardIfPresent(project: string, id: string, defaultCol: string): Promise<Card | null> {
    const cardMdText = await deps.fsOf(project).read(tp(id, "card.md"));
    if (cardMdText === null) return null;
    return cardFromFiles(id, cardMdText, await metaText(project, id), defaultCol);
  }

  async function allCards(project: string, columns: string[]): Promise<{ cards: Card[]; leftovers: string[] }> {
    const defaultCol = columns[0] ?? "Todo";
    const bfs = deps.fsOf(project);
    const ids = await bfs.list("tickets");
    const cards: Card[] = [];
    const leftovers: string[] = [];
    for (const id of ids) {
      if (id.startsWith(".")) continue;
      const card = await readCardIfPresent(project, id, defaultCol);
      if (card) cards.push(card);
      else if ((await bfs.isDeleted(tp(id, "card.md"))) && (await filesUnder(project, tp(id))).length > 0) {
        leftovers.push(id);
      }
    }
    return { cards, leftovers: leftovers.sort() };
  }

  async function getBoard(project: string): Promise<Board> {
    const { title, columns } = parseBoardMd(await boardText(project));
    const { cards, leftovers } = await allCards(project, columns);
    return { title, columns, cards, leftovers };
  }

  async function getCard(project: string, id: string): Promise<Card | null> {
    const { columns } = parseBoardMd(await boardText(project));
    return readCardIfPresent(project, id, columns[0] ?? "Todo");
  }

  async function getCardDetail(project: string, id: string): Promise<CardDetail | null> {
    const { columns } = parseBoardMd(await boardText(project));
    const card = await readCardIfPresent(project, id, columns[0] ?? "Todo");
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
    const id = newId();
    const existing = (await allCards(project, columns)).cards;
    const maxPos = existing
      .filter((c) => c.column === col)
      .reduce((m, c) => Math.max(m, c.position), -1);
    const finalTitle = title && title.length ? title : id;
    const tags = cleanTags(opts.tags ?? []);
    await deps.fsOf(project).write(tp(id, "card.md"), cardMd(finalTitle, opts.description ?? ""));
    await ticketsOf(project).put(id, { column: col, position: maxPos + 1, done: false, ...tagRowFields(tags) });
    await deps.logEvent("card.create", { id, column: col, title: finalTitle, ...(tags.length > 0 ? { tags } : {}) }, project);
    return { id, title: finalTitle, column: col, position: maxPos + 1, done: false, tags };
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
    patch: Partial<Card> & { description?: string },
  ): Promise<Card> {
    await migrateLegacyMeta(project, id);
    const { columns } = parseBoardMd(await boardText(project));
    const card = await readCard(project, id, columns[0] ?? "Todo");
    const bfs = deps.fsOf(project);
    const before = { ...card };
    const oldCardMd = (await bfs.read(tp(id, "card.md"))) ?? "";
    let { description } = splitCardMd(oldCardMd);
    const oldDescription = description;

    if (patch.column !== undefined) card.column = patch.column;
    if (patch.position !== undefined) card.position = patch.position;
    if (patch.done !== undefined) card.done = patch.done;
    if (patch.title !== undefined) card.title = patch.title === "" ? id : patch.title;
    const touchedText = patch.title !== undefined || patch.description !== undefined;
    if (patch.description !== undefined) description = patch.description;

    // Write only the structural fields this patch names (one read + one write of row.toml; other
    // fields — a peer's concurrent edit, extra fields a CLI user added — are left untouched); only
    // re-serialize card.md when title or description changed (avoids prose drift).
    const rowChanges = structuralChanges(patch);
    if (Object.keys(rowChanges).length) await ticketsOf(project).patch(id, rowChanges);
    if (touchedText) await bfs.write(tp(id, "card.md"), cardMd(card.title, description));

    // Record semantic history — the same events the old server logged.
    if (card.column !== before.column) await deps.logEvent("card.move", { id, from: before.column, to: card.column }, project);
    if (card.done !== before.done) await deps.logEvent("card.check", { id, done: card.done }, project);
    if (card.title !== before.title) settlerOf(project).queue(id, "title", before.title, card.title);
    if (patch.description !== undefined && description !== oldDescription) {
      settlerOf(project).queue(id, "description", oldDescription, description);
    }
    return card;
  }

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
    const before = await readCardIfPresent(project, id, b.columns[0] ?? "Todo");
    if (!before) throw new Error(`no card ${id}`);
    const tags = tagChanges(before.tags, edit.addTags ?? [], edit.removeTags ?? []);
    const title = edit.title === undefined ? undefined : edit.title === "" ? id : edit.title;

    await migrateLegacyMeta(project, id);
    const bfs = deps.fsOf(project);
    const oldDescription = splitCardMd((await bfs.read(tp(id, "card.md"))) ?? "").description;
    const description = typeof edit.description === "function" ? edit.description(oldDescription) : edit.description;
    const moved = edit.column !== undefined && edit.column !== before.column;
    const position = moved
      ? b.cards.filter((c) => c.column === edit.column && c.id !== id).reduce((m, c) => Math.max(m, c.position), 0) + 1
      : undefined;
    const done = edit.done !== undefined && edit.done !== before.done ? edit.done : undefined;
    const rowChanges = { ...structuralChanges({ column: moved ? edit.column : undefined, position, done }), ...tags.changes };
    if (Object.keys(rowChanges).length) await ticketsOf(project).patch(id, rowChanges);
    const newTitle = title ?? before.title;
    const newDescription = description ?? oldDescription;
    if (newTitle !== before.title || newDescription !== oldDescription) {
      await bfs.write(tp(id, "card.md"), cardMd(newTitle, newDescription));
    }

    if (moved) await deps.logEvent("card.move", { id, from: before.column, to: edit.column }, project);
    if (done !== undefined) await deps.logEvent("card.check", { id, done }, project);
    if (tags.added.length || tags.removed.length) await deps.logEvent("card.tag", { id, added: tags.added, removed: tags.removed }, project);
    if (newTitle !== before.title) settlerOf(project).queue(id, "title", before.title, newTitle);
    if (newDescription !== oldDescription) settlerOf(project).queue(id, "description", oldDescription, newDescription);
    return {
      ...before,
      title: newTitle,
      column: moved ? edit.column! : before.column,
      position: position ?? before.position,
      done: done ?? before.done,
      tags: [...before.tags.filter((t) => !tags.removed.includes(t)), ...tags.added].sort(),
    };
  };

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

  async function addComment(project: string, id: string, text: string, author?: string): Promise<Comment> {
    const clean = text.trim();
    const auth = sanitizeAuthor(author ?? "anon");
    const ts = isoNow();
    const name = `${ts}__${auth}`;
    await deps.fsOf(project).write(tp(id, `comments/${name}.md`), clean);
    await deps.logEvent("comment.add", { id, comment: name }, project);
    return { id: name, author: auth, ts, text: clean };
  }

  /** Every file under `dir` (recursively) in `targetFs`, skipping dot-entries. */
  async function filesUnderFs(targetFs: BoardFs, dir: string): Promise<string[]> {
    const out: string[] = [];
    for (const name of await targetFs.list(dir)) {
      if (name.startsWith(".")) continue;
      const p = `${dir}/${name}`;
      // A file check, not a read: a binary attachment reads as `null` text but is still a file,
      // and reading every byte just to tell files from directories is wasteful.
      if (await targetFs.isFile(p)) out.push(p);
      else out.push(...(await filesUnderFs(targetFs, p)));
    }
    return out;
  }

  /** Every file under `dir` (recursively) in `project`, skipping dot-entries. */
  function filesUnder(project: string, dir: string): Promise<string[]> {
    return filesUnderFs(deps.fsOf(project), dir);
  }

  /** Delete a card: card.md FIRST (so no peer renders a half-deleted card), then every other file
   *  under tickets/<id>/ (a legacy meta.toml included), row.toml last. */
  async function deleteCard(project: string, id: string): Promise<void> {
    const { columns } = parseBoardMd(await boardText(project));
    const title = (await readCardIfPresent(project, id, columns[0] ?? "Todo"))?.title ?? id;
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

  /** Root ticket ids of an old single board (`tickets/<id>/`). */
  const rootTicketIds = async (): Promise<string[]> =>
    (await fs.list("tickets")).filter((n) => !n.startsWith(".") && isValidId(n));

  /** Whether the tree root holds an old single board (a `board.md` or `tickets/`) that
   *  `migrateRootBoard` would move. */
  const hasRootBoard = async (): Promise<boolean> =>
    (await fs.read("board.md")) !== null || (await rootTicketIds()).length > 0;

  /** Move an old single board at the tree root (board.md and/or tickets/) into a project
   *  (decision 2). Run on request only (the web app's banner, `riftboard migrate`), on a synced
   *  device: a stale copy must never overwrite what another device already moved, so
   *  - a ticket id that exists in any project (or was deleted there) is never copied — only its
   *    root copy is removed (another device, or an earlier run, moved it);
   *  - a root ticket with no card.md (a deleted card's leftovers) is removed, not copied;
   *  - a target file that exists or was deleted is never written;
   *  - with no root board.md to name the project, the `main` fallback is only used when the tree
   *    has no project yet; otherwise the tickets no project has are left in place (`left`).
   *  The root votes (`deps.migrateVotes`) are carried over once per project: the
   *  `MIGRATED_MARKER` file records it. The root board.md is removed last. Resolves to what it
   *  did, or null with nothing to move. */
  const migrateRootBoard = async (): Promise<RootMigration | null> => {
    const rootText = await fs.read("board.md");
    const ids = await rootTicketIds();
    if (rootText === null && ids.length === 0) return null;
    // Every project dir (with or without a board.md yet) that might already hold a root ticket.
    const projectDirs = (await fs.list("")).filter(isValidProjectSlug);
    const inSomeProject = async (id: string, dirs: string[]): Promise<boolean> => {
      for (const p of dirs) {
        if ((await fs.list(projectPath(p, tp(id)))).length > 0) return true;
        if ((await fs.isDeleted(projectPath(p, tp(id, "card.md")))) || (await fs.isDeleted(projectPath(p, tp(id, "row.toml"))))) return true;
      }
      return false;
    };
    const hasProjects = (await listProjects()).length > 0;
    const title = rootText === null ? null : firstHeading(rootText);
    // No root board.md to name the project and projects exist already (a peer's migration whose
    // board.md delete arrived first, say): never invent a `main` project.
    const slug = rootText === null && hasProjects ? null : migrationSlug(title);
    const dirs = slug !== null && !projectDirs.includes(slug) ? [...projectDirs, slug] : projectDirs;

    let createdBoard = false;
    if (slug !== null) {
      const target = projectPath(slug, "board.md");
      if ((await fs.read(target)) === null && !(await fs.isDeleted(target))) {
        const keep = rootText !== null && parseBoardMd(rootText).columns.length > 0;
        await fs.write(target, keep ? rootText! : boardMd(title ?? "Main", DEFAULT_COLUMNS));
        createdBoard = true;
      }
    }
    const rootTickets = new Table(fs, TICKETS);
    // row.toml first and card.md last, so no peer renders a moved card before its row.
    const rank = (p: string) => (p.endsWith("/row.toml") ? 0 : p.endsWith("/card.md") ? 2 : 1);
    let cards = 0, alreadyMoved = 0, orphans = 0;
    const left: string[] = [];
    for (const id of ids) {
      if ((await fs.read(`tickets/${id}/card.md`)) === null) {
        orphans++;
      } else if (await inSomeProject(id, dirs)) {
        alreadyMoved++;
      } else if (slug === null) {
        left.push(id);
        continue;
      } else {
        const files = (await filesUnderFs(fs, `tickets/${id}`)).sort((a, b) => rank(a) - rank(b) || a.localeCompare(b));
        for (const src of files) {
          const dst = projectPath(slug, src);
          if ((await fs.isFile(dst)) || (await fs.isDeleted(dst))) continue;
          const bytes = await fs.readBytes(src);
          if (bytes !== null) await fs.writeBytes(dst, bytes);
        }
        cards++;
      }
      await rootTickets.delete(id); // card.md first, row.toml last (like deleteCard)
    }
    if (slug !== null) {
      tables.delete(slug); // its row cache predates the moved rows
      const marker = projectPath(slug, MIGRATED_MARKER);
      if (deps.migrateVotes && (await fs.read(marker)) === null && !(await fs.isDeleted(marker))) {
        // The marker first: an interrupted replay loses votes rather than doubling them later.
        await fs.write(marker, `votes = "${isoNow()}"\n`);
        await deps.migrateVotes(VOTES_PATH, projectPath(slug, VOTES_PATH));
      }
    }
    if (rootText !== null) await fs.remove("board.md");
    if (slug !== null && (createdBoard || cards > 0)) {
      await deps.logEvent("project.migrate", { title: title ?? slug, cards }, slug);
    }
    return { slug, cards, alreadyMoved, orphans, left };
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
    listProjects,
    createProject,
    renameProject,
    getAllBoards,
    boardName,
    backfillBoardName,
    renameBoard,
    initBoard,
    hasRootBoard,
    migrateRootBoard,
  };
}
export type BoardApi = ReturnType<typeof createBoard>;
