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
  boardMd,
  cardFromFiles,
  cardMd,
  DEFAULT_COLUMNS,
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

export function createBoard(deps: BoardDeps) {
  const fs = deps.fs;
  const logEvent = deps.logEvent;
  const tickets = new Table(fs, TICKETS);

  /** A card's structural fields text: its `row.toml`, else a legacy `meta.toml`, else empty. */
  async function metaText(id: string): Promise<string> {
    return (await fs.read(tickets.rowPath(id))) ?? (await fs.read(`tickets/${id}/meta.toml`)) ?? "";
  }

  /** Move a legacy `meta.toml` to `row.toml` (unless a row already exists — it wins), then drop it. */
  async function migrateLegacyMeta(id: string): Promise<void> {
    const legacy = `tickets/${id}/meta.toml`;
    const old = await fs.read(legacy);
    if (old === null) return;
    if ((await fs.read(tickets.rowPath(id))) === null) await tickets.put(id, parseRow(old, TICKETS));
    await fs.remove(legacy);
  }

  function newId(): string {
    return "tk_" + Math.floor(Math.random() * 4_294_967_296).toString(16).padStart(8, "0");
  }

  /** Read `board.md`, seeding default columns on first use so a fresh board isn't
   *  columnless. The seed is written before we connect, so its push is a no-op —
   *  a real host board arriving over sync overwrites it. */
  async function ensureSeed(): Promise<string> {
    const existing = await fs.read("board.md");
    if (existing != null) return existing;
    const seed = boardMd("My Board", DEFAULT_COLUMNS);
    await fs.write("board.md", seed);
    return seed;
  }

  async function readCard(id: string, defaultCol: string): Promise<Card> {
    const cardMdText = (await fs.read(`tickets/${id}/card.md`)) ?? "";
    return cardFromFiles(id, cardMdText, await metaText(id), defaultCol);
  }

  /** `readCard`, or `null` when `card.md` is absent — being deleted (card.md goes first) — or
   *  not a card. */
  async function readCardIfPresent(id: string, defaultCol: string): Promise<Card | null> {
    const cardMdText = await fs.read(`tickets/${id}/card.md`);
    if (cardMdText === null) return null;
    return cardFromFiles(id, cardMdText, await metaText(id), defaultCol);
  }

  async function allCards(columns: string[]): Promise<{ cards: Card[]; leftovers: string[] }> {
    const defaultCol = columns[0] ?? "Todo";
    const ids = await fs.list("tickets");
    const cards: Card[] = [];
    const leftovers: string[] = [];
    for (const id of ids) {
      if (id.startsWith(".")) continue;
      const card = await readCardIfPresent(id, defaultCol);
      if (card) cards.push(card);
      else if ((await fs.isDeleted(`tickets/${id}/card.md`)) && (await filesUnder(`tickets/${id}`)).length > 0) {
        leftovers.push(id);
      }
    }
    return { cards, leftovers: leftovers.sort() };
  }

  async function getBoard(): Promise<Board> {
    const { title, columns } = parseBoardMd(await ensureSeed());
    const { cards, leftovers } = await allCards(columns);
    return { title, columns, cards, leftovers };
  }

  async function getCard(id: string): Promise<Card | null> {
    const { columns } = parseBoardMd(await ensureSeed());
    return readCardIfPresent(id, columns[0] ?? "Todo");
  }

  async function getCardDetail(id: string): Promise<CardDetail | null> {
    const { columns } = parseBoardMd(await ensureSeed());
    const card = await readCardIfPresent(id, columns[0] ?? "Todo");
    if (!card) return null;
    const { description } = splitCardMd((await fs.read(`tickets/${id}/card.md`)) ?? "");
    const comments = await readComments(id);
    const attachments = await listAttachments(id);
    return { ...card, description, comments, attachments };
  }

  async function readComments(id: string): Promise<Comment[]> {
    const out: Comment[] = [];
    for (const fname of await fs.list(`tickets/${id}/comments`)) {
      if (!fname.endsWith(".md")) continue;
      const stem = fname.slice(0, -3);
      const parsed = parseCommentName(stem);
      if (!parsed) continue;
      const [ts, author] = parsed;
      const text = ((await fs.read(`tickets/${id}/comments/${fname}`)) ?? "").replace(/\s+$/, "");
      out.push({ id: stem, author, ts, text });
    }
    out.sort((a, b) => a.ts.localeCompare(b.ts));
    return out;
  }

  async function addCard(column: string, title: string): Promise<Card> {
    const { columns } = parseBoardMd(await ensureSeed());
    const col = column && column.length ? column : (columns[0] ?? "Todo");
    const id = newId();
    const existing = (await allCards(columns)).cards;
    const maxPos = existing
      .filter((c) => c.column === col)
      .reduce((m, c) => Math.max(m, c.position), -1);
    const finalTitle = title && title.length ? title : id;
    await fs.write(`tickets/${id}/card.md`, cardMd(finalTitle, ""));
    await tickets.put(id, { column: col, position: maxPos + 1, done: false });
    await logEvent("card.create", { id, column: col, title: finalTitle });
    return { id, title: finalTitle, column: col, position: maxPos + 1, done: false };
  }

  /** Live saves fire per keystroke; history records ONE card.edit per field once
   *  typing settles (`editSettle.ts`) — on the board it was typed on, or not at all. */
  const editSettler = createEditSettler({
    settleMs: EDIT_SETTLE_MS,
    board: deps.boardId,
    log: (data) => logEvent("card.edit", data),
  });

  /** Write pending (unsettled) card.edit events now, before the page switches
   *  boards or goes away. */
  function flushPendingEdits(): Promise<void> {
    return editSettler.flush();
  }

  async function patchCard(
    id: string,
    patch: Partial<Card> & { description?: string },
  ): Promise<Card> {
    await migrateLegacyMeta(id);
    const { columns } = parseBoardMd(await ensureSeed());
    const card = await readCard(id, columns[0] ?? "Todo");
    const before = { ...card };
    const oldCardMd = (await fs.read(`tickets/${id}/card.md`)) ?? "";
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
    if (Object.keys(rowChanges).length) await tickets.patch(id, rowChanges);
    if (touchedText) await fs.write(`tickets/${id}/card.md`, cardMd(card.title, description));

    // Record semantic history — the same events the old server logged.
    if (card.column !== before.column) await logEvent("card.move", { id, from: before.column, to: card.column });
    if (card.done !== before.done) await logEvent("card.check", { id, done: card.done });
    if (card.title !== before.title) editSettler.queue(id, "title", before.title, card.title);
    if (patch.description !== undefined && description !== oldDescription) {
      editSettler.queue(id, "description", oldDescription, description);
    }
    return card;
  }

  async function addComment(id: string, text: string, author?: string): Promise<Comment> {
    const clean = text.trim();
    const auth = sanitizeAuthor(author ?? "anon");
    const ts = isoNow();
    const name = `${ts}__${auth}`;
    await fs.write(`tickets/${id}/comments/${name}.md`, clean);
    await logEvent("comment.add", { id, comment: name });
    return { id: name, author: auth, ts, text: clean };
  }

  /** Every file under `dir` (recursively), skipping dot-entries. */
  async function filesUnder(dir: string): Promise<string[]> {
    const out: string[] = [];
    for (const name of await fs.list(dir)) {
      if (name.startsWith(".")) continue;
      const p = `${dir}/${name}`;
      // A file check, not a read: a binary attachment reads as `null` text but is still a file,
      // and reading every byte just to tell files from directories is wasteful.
      if (await fs.isFile(p)) out.push(p);
      else out.push(...(await filesUnder(p)));
    }
    return out;
  }

  /** Delete a card: card.md FIRST (so no peer renders a half-deleted card), then every other file
   *  under tickets/<id>/ (a legacy meta.toml included), row.toml last. */
  async function deleteCard(id: string): Promise<void> {
    const { columns } = parseBoardMd(await ensureSeed());
    const title = (await readCardIfPresent(id, columns[0] ?? "Todo"))?.title ?? id;
    await tickets.delete(id);
    await logEvent("card.delete", { id, title });
  }

  /** Remove the leftover files of a deleted card (`Board.leftovers`): everything under
   *  tickets/<id>/, row.toml last. A no-op unless its card.md is (still) deleted — a card that came
   *  back, or one still arriving, is never touched. */
  async function cleanLeftovers(id: string): Promise<void> {
    const dir = `tickets/${id}`;
    if ((await fs.read(`${dir}/card.md`)) !== null || !(await fs.isDeleted(`${dir}/card.md`))) return;
    await tickets.delete(id);
  }

  /** Card `id`'s attachments, sorted by name. */
  async function listAttachments(id: string): Promise<Attachment[]> {
    const dir = `tickets/${id}/attachments`;
    return (await fs.list(dir))
      .filter((name) => !name.startsWith("."))
      .sort()
      .map((name) => ({ name, path: `${dir}/${name}` }));
  }

  /** Attach `bytes` to card `id` as `name` (sanitized; an existing attachment of that name is
   *  replaced). Throws (nothing stored) if it's too large to sync (`attachmentTooLarge`), or if
   *  storage fails (e.g. quota). `synced: false`: stored here, but it won't sync (a `.png` that
   *  isn't a decodable PNG). */
  async function addAttachment(id: string, name: string, bytes: Uint8Array): Promise<{ name: string; synced: boolean }> {
    const clean = sanitizeFileName(name);
    const tooLarge = attachmentTooLarge(clean, bytes.length);
    if (tooLarge) throw new Error(tooLarge);
    const synced = await fs.writeBytes(`tickets/${id}/attachments/${clean}`, bytes);
    await logEvent("attachment.add", { id, name: clean });
    return { name: clean, synced };
  }

  /** An attachment's bytes, or `null` if it is gone. */
  async function readAttachment(path: string): Promise<Uint8Array | null> {
    return await fs.readBytes(path);
  }

  /** Delete attachment `name` of card `id`. */
  async function deleteAttachment(id: string, name: string): Promise<void> {
    await fs.remove(`tickets/${id}/attachments/${name}`);
    await logEvent("attachment.delete", { id, name });
  }

  /** Delete one comment of card `id`. */
  async function deleteComment(id: string, commentId: string): Promise<void> {
    await fs.remove(`tickets/${id}/comments/${commentId}.md`);
    await logEvent("comment.delete", { id, comment: commentId });
  }

  return {
    getBoard,
    getCard,
    getCardDetail,
    addCard,
    patchCard,
    flushPendingEdits,
    addComment,
    deleteCard,
    cleanLeftovers,
    listAttachments,
    addAttachment,
    readAttachment,
    deleteAttachment,
    deleteComment,
  };
}
export type BoardApi = ReturnType<typeof createBoard>;
