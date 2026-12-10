// The kanban **domain model**, in plain TypeScript over the generic file API
// (`fs.ts`). This is the app; riftpipe knows none of it. It reads and writes the
// same on-disk layout the native CLI materializes as real files, so a board is
// portable between the browser and a `riftpipe connect` working copy:
//
//   board.md                 "# Title", then "- Column" per column (ordered)
//   tickets/<id>/card.md      "# Card Title\n\n<markdown description>"
//   tickets/<id>/row.toml     column (str), position (int), done (bool), tag-<name>, assignee (str) — per-field merge
//                             (riftpipe rows); legacy meta.toml still read
//   tickets/<id>/comments/<ts>__<author>.md
//   tickets/<id>/attachments/<name>    binary uploads (a `.png` tile-merges)
//   tickets/<id>/canvas/<writer>.md    per-writer sketch stroke logs (`canvas.ts`)
//   archive/<id>/…            an archived card, laid out like tickets/<id>/ (row.toml + archived-at)
//
// (This was previously Rust — `kanban-wasm`'s handler.rs/format.rs. It moved here
// so the wasm bundle stays a generic file-sync library with nothing kanban-
// specific baked in.)
//
// Pure format helpers — parse/serialize the on-disk text (no I/O), a faithful
// port of the old Rust `format` module. Kept exported so they're unit-testable.
// No I/O, only pure imports from other no-I/O modules (tags.ts, subtasks.ts): boardCore.ts (the ops over an
// injected file API) and board.ts (the browser wiring) both build on this.
import { tagsFromRow } from "./tags.ts";
import { ASSIGNEE_FIELD } from "./assignee.ts";
import { subtaskProgress, type SubtaskProgress } from "./subtasks.ts";

export interface Card {
  id: string;
  title: string;
  column: string;
  position: number;
  done: boolean;
  tags: string[];
  /** Who the card is assigned to (`assignee.ts`): a board name, `everyone`, a session name; null = nobody. */
  assignee: string | null;
  /** card.md below the title heading (`splitCardMd`): what the board's search matches. */
  description: string;
  /** The description's task items (`- [ ]` / `- [x]`): how many are ticked, of how many. */
  subtasks: SubtaskProgress;
  /** Doing cards only (`worker.ts`): who picked it up (the author of its newest comment starting
   *  "started:") and when. Absent elsewhere, or when no comment says so. */
  worker?: CardWorker;
}
/** Who is on a Doing card (`worker.ts`). `who` is the comment file's author (sanitized); times are ISO 8601. */
export interface CardWorker {
  who: string;
  /** When that "started:" comment was written. */
  startedAt: string;
  /** That author's newest comment on the card (the "started:" one at the earliest). */
  lastCommentAt: string;
}
export interface Comment {
  id: string;
  author: string;
  ts: string;
  text: string;
}
export interface Board {
  title: string;
  columns: string[];
  /** Whether the columns came from board.md, not the fallback for an absent file. */
  hasBoardMd: boolean;
  /** The board's GitHub repo (`owner/name`, from board.md's `repo:` line), or null. */
  repo: string | null;
  cards: Card[];
  /** Ids of `tickets/<id>/` dirs that hold files but whose `card.md` is DELETED (tombstoned): a
   *  deleted card whose other files a concurrent edit kept (edit beats delete, per file). Shown
   *  for the user to clean up, never swept automatically. A dir whose `card.md` is merely
   *  missing (not tombstoned) is a card still arriving and is not listed. */
  leftovers: string[];
  /** How many cards the board's archive holds (`archive/<id>/` dirs with a `card.md`). Their ids are
   *  skipped in `tickets/` (as cards and as leftovers); the cards themselves are read only by
   *  `listArchive`. */
  archived: number;
}
export interface ProjectInfo {
  slug: string;
  title: string;
}
export interface ProjectBoard extends Board {
  project: string;
}
export interface Attachment {
  name: string;
  path: string;
}
export interface CardDetail extends Card {
  comments: Comment[];
  attachments: Attachment[];
}

// Keep in sync with write_board_md_if_absent in src/boards/meta.rs.
export const DEFAULT_COLUMNS = ["Todo", "Doing", "Done"];

/** The board's Done column: the one named "Done" (any case), else the last; undefined when the
 *  board has no columns. A card is done exactly when it sits there (`isDoneColumn`); the stored
 *  `done` field follows each move (written so older peers and row queries agree) and is not read. */
export function doneColumn(columns: string[]): string | undefined {
  return columns.find((c) => c.toLowerCase() === "done") ?? columns[columns.length - 1];
}

/** Whether `column` is `columns`' Done column. */
export function isDoneColumn(columns: string[], column: string): boolean {
  return column === doneColumn(columns);
}

/** First markdown `# ` heading, trimmed; `null` if none. */
export function firstHeading(text: string): string | null {
  for (const raw of text.split("\n")) {
    const line = raw.replace(/\s+$/, "");
    if (line.startsWith("# ")) {
      const h = line.slice(2).trim();
      if (h) return h;
    }
  }
  return null;
}

/** A GitHub repository, `owner/name`, as GitHub allows them. */
export function isValidRepo(s: string): boolean {
  return /^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})\/[A-Za-z0-9._-]{1,100}$/.test(s) && !/\/\.{1,2}$/.test(s);
}

/** Parse `board.md` → title, ordered columns, and the board's GitHub repo: an optional
 *  `repo: owner/name` line (null when absent or not a valid repo). Robust to a missing/blank file.
 *  Every other line is ignored, so older versions skip the `repo:` line. A column listed twice, in any case (two
 *  devices moved it, or added `review` and `Review`, at once), counts once, as and where it first appears. */
export function parseBoardMd(text: string): { title: string; columns: string[]; repo: string | null } {
  const title = firstHeading(text) ?? "Board";
  const columns: string[] = [];
  let repo: string | null = null;
  for (const raw of text.split("\n")) {
    const line = raw.replace(/\s+$/, "");
    if (line.startsWith("- ")) {
      const c = line.slice(2).trim();
      if (c && !columns.some((k) => k.toLowerCase() === c.toLowerCase())) columns.push(c);
    }
    const r = /^repo:\s*(\S+)$/.exec(line);
    if (repo === null && r && isValidRepo(r[1])) repo = r[1];
  }
  return { title, columns, repo };
}

/** Serialize title + columns → `board.md` text. */
export function boardMd(title: string, columns: string[]): string {
  return `# ${title}\n\n` + columns.map((c) => `- ${c}\n`).join("");
}

/** Split `card.md` into title + description. */
export function splitCardMd(text: string): { title: string; description: string } {
  const lines = text.split("\n");
  let title = "";
  let i = 0;
  while (i < lines.length) {
    const line = lines[i].replace(/\s+$/, "");
    if (line.startsWith("# ") && line.slice(2).trim()) {
      title = line.slice(2).trim();
      i += 1;
      break;
    }
    i += 1;
  }
  const description = lines
    .slice(Math.min(i, lines.length))
    .join("\n")
    .replace(/^\n+/, "")
    .replace(/\s+$/, "");
  return { title, description };
}

/** Serialize title + description → `card.md` text. */
export function cardMd(title: string, description: string): string {
  if (!description.trim()) return `# ${title}\n`;
  return `# ${title}\n\n${description.replace(/\s+$/, "")}\n`;
}

/** `description` with a block appended after a blank line: `## <heading>\n\n<text>` when a
 *  heading is given, else `<text>`. Trailing whitespace trimmed; an empty base gives the block. */
export function appendSection(description: string, text: string, heading?: string): string {
  const block = heading && heading.trim() ? `## ${heading.trim()}\n\n${text.trim()}` : text.trim();
  const base = description.replace(/\s+$/, "");
  return base ? `${base}\n\n${block}` : block;
}

/** Parse a card's `row.toml` (or legacy `meta.toml`) — a tiny `key = value` reader, four scalar
 *  fields (an empty `assignee` reads as null). */
export function parseMeta(text: string): { column: string | null; position: number; done: boolean; assignee: string | null } {
  let column: string | null = null;
  let position = 0;
  let done = false;
  let assignee: string | null = null;
  for (const line of text.split("\n")) {
    const idx = line.indexOf("=");
    if (idx < 0) continue;
    const k = line.slice(0, idx).trim();
    const v = line.slice(idx + 1).trim();
    if (k === "column") {
      const s = unquote(v);
      column = s === "" ? null : s;
    } else if (k === "position") {
      const n = parseInt(v, 10);
      position = Number.isNaN(n) ? 0 : n;
    } else if (k === "done") {
      done = v === "true";
    } else if (k === ASSIGNEE_FIELD) {
      const s = unquote(v);
      assignee = s === "" ? null : s;
    }
  }
  return { column, position, done, assignee };
}

/** Strip surrounding quotes from a TOML basic string and unescape `\\` / `\"`. */
function unquote(v: string): string {
  let inner = v;
  if (inner.length >= 2 && inner.startsWith('"') && inner.endsWith('"')) {
    inner = inner.slice(1, -1);
  }
  let out = "";
  for (let i = 0; i < inner.length; i++) {
    if (inner[i] === "\\" && i + 1 < inner.length) {
      out += inner[i + 1];
      i += 1;
    } else {
      out += inner[i];
    }
  }
  return out;
}

/** A card from its files' text on a board with `columns` (defaults for any missing/blank piece;
 *  no column = the first). `done` comes from the column (`isDoneColumn`), not the stored flag. */
export function cardFromFiles(id: string, cardMdText: string, metaText: string, columns: string[]): Card {
  const meta = parseMeta(metaText);
  const column = meta.column ?? columns[0] ?? "Todo";
  const { description } = splitCardMd(cardMdText);
  return {
    id,
    title: firstHeading(cardMdText) ?? id,
    column,
    position: meta.position,
    done: isDoneColumn(columns, column),
    tags: tagsFromRow(metaText),
    assignee: meta.assignee,
    description,
    subtasks: subtaskProgress(description),
  };
}

/** Sanitize an author into a filename-safe slug `[a-z0-9-]+`, or `anon`. */
export function sanitizeAuthor(author: string): string {
  let out = "";
  let prevDash = false;
  for (const ch of author.toLowerCase()) {
    if (/[a-z0-9-]/.test(ch)) {
      out += ch;
      prevDash = false;
    } else if (!prevDash) {
      out += "-";
      prevDash = true;
    }
  }
  const slug = out.replace(/^-+/, "").replace(/-+$/, "");
  return slug || "anon";
}

/** Parse a comment filename stem `<ts>__<author>` → [ts, author], or null. */
export function parseCommentName(stem: string): [string, string] | null {
  const sep = stem.indexOf("__");
  if (sep < 0) return null;
  return [stem.slice(0, sep), stem.slice(sep + 2)];
}

/** ISO timestamp with `:` → `-` so it's a safe filename (matches the CLI). */
export function isoNow(): string {
  return new Date().toISOString().replace(/:/g, "-");
}

/** A user-supplied file name made safe as one path segment: characters outside
 *  `[A-Za-z0-9._-]` become `_`, leading dots are stripped (no hidden/sync-state names),
 *  at most 100 characters, `"file"` if nothing is left. */
export function sanitizeFileName(n: string): string {
  const s = n.replace(/[^A-Za-z0-9._-]/g, "_").replace(/^\.+/, "").slice(0, 100);
  return s.length ? s : "file";
}
