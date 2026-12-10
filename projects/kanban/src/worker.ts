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
