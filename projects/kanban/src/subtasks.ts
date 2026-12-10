// Subtasks: the GitHub-style task-list items (`- [ ] item` / `- [x] item`) in a card's
// description, conventionally under a `## Subtasks` heading. Every task item in the description
// counts, wherever it is. Pure (markdown-it only): the board (progress on tiles), the card view
// (checkboxes, toggling) and riftboard (`subtask`) share it, so all three see the same items.
import MarkdownIt from "markdown-it";

/** One task item: its 0-based line in the description, its state and its first line of text. */
export interface Subtask {
  line: number;
  done: boolean;
  text: string;
}

export interface SubtaskProgress {
  done: number;
  total: number;
}

/** Markdown-it's block token, as far as task detection needs it. */
interface BlockToken {
  type: string;
  map: [number, number] | null;
  content: string;
}

/** A task item's source line: optional blockquote markers and indent, a bullet or ordered
 *  marker, then `[ ]` / `[x]` / `[X]` and whitespace. Group 1 is everything before the box. */
const TASK_LINE = /^((?:[ \t]*>)*[ \t]*(?:[-*+]|\d{1,9}[.)])[ \t]+)\[([ xX])\](?=[ \t])/;
/** A task item's inline content: the box, whitespace, then some text. */
const TASK_CONTENT = /^\[([ xX])\][ \t]+(\S.*)?/;

/** One parser for block structure: task detection doesn't depend on inline options. */
const md = new MarkdownIt({ html: false });

/** A line break as markdown-it counts one: `\r\n`, a lone `\r` or `\n`. Token line numbers
 *  count these, so splitting on `\n` alone would put a CR-only text's items on the wrong line. */
export const LINE_BREAK = /\r\n?|\n/;

/** `text` as lines plus the break after each (one fewer), so an edit keeps the text's own
 *  separators: `join` puts them back. */
class Lines {
  lines: string[];
  breaks: string[];
  constructor(text: string) {
    const parts = text.split(new RegExp(`(${LINE_BREAK.source})`));
    this.lines = parts.filter((_, i) => i % 2 === 0);
    this.breaks = parts.filter((_, i) => i % 2 === 1);
  }
  /** The break new lines get: the text's first, else `\n`. */
  get eol(): string {
    return this.breaks[0] ?? "\n";
  }
  /** Insert `added` before line `at` (`lines.length` = after the last). */
  insert(at: number, ...added: string[]) {
    this.lines.splice(at, 0, ...added);
    this.breaks.splice(Math.min(at, this.breaks.length), 0, ...added.map(() => this.eol));
  }
  join(): string {
    return this.lines.map((l, i) => l + (this.breaks[i] ?? "")).join("");
  }
}

/** The task items of a parsed description: `list_item_open` tokens whose first paragraph starts
 *  with a box AND whose source line has the box right after the list marker (so a caret move in
 *  the source always lands on the same box). `tokenIndex` is the inline token's index. */
export function taskTokens(tokens: BlockToken[], lines: string[]): (Subtask & { tokenIndex: number })[] {
  const out: (Subtask & { tokenIndex: number })[] = [];
  for (let i = 0; i + 2 < tokens.length; i++) {
    const item = tokens[i];
    if (item.type !== "list_item_open" || !item.map) continue;
    if (tokens[i + 1].type !== "paragraph_open" || tokens[i + 2].type !== "inline") continue;
    const m = TASK_CONTENT.exec(tokens[i + 2].content);
    if (!m || m[2] === undefined) continue;
    const line = item.map[0];
    if (!TASK_LINE.test(lines[line] ?? "")) continue;
    out.push({ line, done: m[1] !== " ", text: m[2].split("\n")[0].trim(), tokenIndex: i + 2 });
  }
  return out;
}

/** Every task item in `description`, in order. */
export function parseSubtasks(description: string): Subtask[] {
  if (!/\[[ xX]\]/.test(description)) return []; // most cards: skip the parse
  return taskTokens(md.parse(description, {}) as BlockToken[], description.split(LINE_BREAK))
    .map(({ line, done, text }) => ({ line, done, text }));
}

/** How many of `description`'s task items are done, of how many. */
export function subtaskProgress(description: string): SubtaskProgress {
  const items = parseSubtasks(description);
  return { done: items.filter((s) => s.done).length, total: items.length };
}

/** "3 of 7 subtasks done" (the accessible name of a progress display). */
export function progressLabel(p: SubtaskProgress): string {
  return `${p.done} of ${p.total} subtask${p.total === 1 ? "" : "s"} done`;
}

/** `description` with task item `index` (0-based, among all task items) ticked or unticked:
 *  only that line's box character changes. Unchanged when there's no such item. */
export function setSubtaskDone(description: string, index: number, done: boolean): string {
  const item = parseSubtasks(description)[index];
  if (!item) return description;
  const text = new Lines(description);
  text.lines[item.line] = text.lines[item.line].replace(TASK_LINE, (_all, lead: string) => `${lead}[${done ? "x" : " "}]`);
  return text.join();
}

/** `description` with the task item ticked or unticked that was item `index` of `seen`, an
 *  older copy of it (what a reader ticked in): that item if it still has the same text, else the
 *  item with that text that comes as often before it (lines added or removed since moved it),
 *  else unchanged (it was edited away). So a tick applied to the text stored now keeps what
 *  changed meanwhile. */
export function setSubtaskDoneMatching(description: string, seen: string, index: number, done: boolean): string {
  const before = parseSubtasks(seen);
  const item = before[index];
  if (!item) return description;
  const items = parseSubtasks(description);
  if (items[index]?.text === item.text) return setSubtaskDone(description, index, done);
  const occurrence = before.slice(0, index).filter((s) => s.text === item.text).length;
  const hits = items.flatMap((s, i) => (s.text === item.text ? [i] : []));
  if (hits.length === 0) return description;
  return setSubtaskDone(description, hits[Math.min(occurrence, hits.length - 1)], done);
}

/** The `## Subtasks` heading (any level, any case) outside code: its line, the line its section
 *  ends at (the next heading of the same or a higher level, else the end), or null. */
function subtasksSection(tokens: BlockToken[], lineCount: number): { heading: number; end: number } | null {
  for (let i = 0; i + 1 < tokens.length; i++) {
    const t = tokens[i] as BlockToken & { tag?: string };
    if (t.type !== "heading_open" || !t.map) continue;
    if (tokens[i + 1].content.trim().toLowerCase() !== "subtasks") continue;
    const level = Number((t.tag ?? "h2").slice(1));
    let end = lineCount;
    for (let j = i + 2; j < tokens.length; j++) {
      const h = tokens[j] as BlockToken & { tag?: string };
      if (h.type === "heading_open" && h.map && Number((h.tag ?? "h6").slice(1)) <= level) {
        end = h.map[0];
        break;
      }
    }
    return { heading: t.map[0], end };
  }
  return null;
}

/** `description` with a new unticked task item `text` (one line) at the end of its Subtasks
 *  section: after the section's last task item (in the same list, with its marker), else after
 *  the section's last line; a new `## Subtasks` section at the end when there's none. */
export function addSubtask(description: string, text: string): string {
  const clean = text.replace(/\s+/g, " ").trim();
  if (!clean) throw new Error("a subtask needs some text");
  const tokens = md.parse(description, {}) as BlockToken[];
  const src = new Lines(description);
  const lines = src.lines;
  const section = subtasksSection(tokens, lines.length);
  if (!section) {
    const base = description.replace(/\s+$/, "");
    const eol = src.eol;
    return `${base ? base + eol + eol : ""}## Subtasks${eol}${eol}- [ ] ${clean}`;
  }
  const items = taskTokens(tokens, lines).filter((s) => s.line > section.heading && s.line < section.end);
  if (items.length > 0) {
    // After the items' blocks (continuation lines and nested items included), with the marker
    // of the section's last least-indented item; an ordered list's number counts on.
    const last = items[items.length - 1];
    let at = Math.min(Math.max(...items.map((s) => tokens[s.tokenIndex - 2].map![1])), section.end);
    while (at > last.line + 1 && lines[at - 1].trim() === "") at--;
    const leads = items.map((s) => TASK_LINE.exec(lines[s.line])![1]);
    const indent = (lead: string) => lead.length - lead.trimStart().length;
    const minIndent = Math.min(...leads.map(indent));
    const lead = leads.filter((l) => indent(l) === minIndent).pop()!;
    const ordered = /^(.*?)(\d+)([.)][ \t]+)$/.exec(lead);
    const marker = ordered ? `${ordered[1]}${Number(ordered[2]) + 1}${ordered[3]}` : lead;
    src.insert(at, `${marker}[ ] ${clean}`);
    return src.join();
  }
  let at = section.end;
  while (at > section.heading + 1 && lines[at - 1].trim() === "") at--;
  const after = at < lines.length && lines[at].trim() !== "" ? [""] : [];
  src.insert(at, "", `- [ ] ${clean}`, ...after);
  return src.join().replace(/\s+$/, "");
}

/** Which task item `ref` names: a 1-based number, else the item whose text equals `ref`
 *  (ignoring case), else the one item whose text contains it. Returns the 0-based index;
 *  throws with a reason when there's none or more than one. */
export function findSubtask(items: Subtask[], ref: string): number {
  const r = ref.trim();
  if (/^\d+$/.test(r)) {
    const n = Number(r);
    if (n < 1 || n > items.length) throw new Error(`no subtask ${n} (there ${items.length === 1 ? "is 1" : `are ${items.length}`})`);
    return n - 1;
  }
  const lower = r.toLowerCase();
  const exact = items.findIndex((s) => s.text.toLowerCase() === lower);
  if (exact >= 0) return exact;
  const hits = items.flatMap((s, i) => (s.text.toLowerCase().includes(lower) ? [i] : []));
  if (hits.length === 1) return hits[0];
  if (hits.length === 0) throw new Error(`no subtask matches “${r}”`);
  throw new Error(`“${r}” matches subtasks ${hits.map((i) => i + 1).join(", ")}: give its number`);
}
