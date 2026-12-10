// Column edits (tk_d62aff84): add, rename, reorder and remove a board's columns. Pure (no I/O): boardCore.ts
// reads board.md, applies one of these to its columns and writes the text back with `replaceBoardColumns`,
// which rewrites only the `- ` lines and keeps every other line (the title, `repo:`) as it was, the way
// `retitleBoardMd` (the CLI's rename) keeps the columns.
import { doneColumn } from "./boardFormat.ts";

/** The longest column name the app writes. */
export const MAX_COLUMN_NAME = 40;

/** A column name as typed → the stored name: trimmed, inner whitespace runs (newlines too) collapsed to one
 *  space. Throws Error("a column needs a name") when empty, and
 *  Error(`a column name has at most ${MAX_COLUMN_NAME} characters`) when longer. */
export function cleanColumnName(raw: string): string {
  const name = raw.trim().replace(/\s+/g, " ");
  if (name === "") throw new Error("a column needs a name");
  if (name.length > MAX_COLUMN_NAME) throw new Error(`a column name has at most ${MAX_COLUMN_NAME} characters`);
  return name;
}

const sameName = (a: string, b: string): boolean => a.toLowerCase() === b.toLowerCase();

/** Throws Error(`there is already a column “<it>”`) when one of `columns` is `name` in any case. */
function checkFree(columns: readonly string[], name: string): void {
  const taken = columns.find((c) => sameName(c, name));
  if (taken !== undefined) throw new Error(`there is already a column “${taken}”`);
}

/** Throws Error(`no column “<column>”`) unless `column` is one of `columns`; else its index. */
function indexOf(columns: readonly string[], column: string): number {
  const i = columns.indexOf(column);
  if (i < 0) throw new Error(`no column “${column}”`);
  return i;
}

/** `columns` with `name` (clean) added just before the Done column (`doneColumn`: the one named Done, else
 *  the last), so the Done column stays the Done column; the only column on a board with none. Throws when a
 *  column has that name in any case. A new array. */
export function addColumnTo(columns: readonly string[], name: string): string[] {
  checkFree(columns, name);
  const done = doneColumn([...columns]);
  const at = done === undefined ? columns.length : columns.indexOf(done);
  return [...columns.slice(0, at), name, ...columns.slice(at)];
}

/** `columns` with `from` renamed to `name` (clean), in place. Throws when `from` isn't a column, or when
 *  another column has `name` in any case (changing the case of `from` itself is fine). A new array. */
export function renameColumnIn(columns: readonly string[], from: string, name: string): string[] {
  const i = indexOf(columns, from);
  checkFree(columns.filter((_, j) => j !== i), name);
  return columns.map((c, j) => (j === i ? name : c));
}

/** `columns` with `column` moved to index `to` of the result, clamped to the ends. Throws when `column`
 *  isn't a column. A new array. */
export function moveColumnIn(columns: readonly string[], column: string, to: number): string[] {
  const i = indexOf(columns, column);
  const rest = columns.filter((_, j) => j !== i);
  const at = Math.max(0, Math.min(rest.length, to));
  return [...rest.slice(0, at), column, ...rest.slice(at)];
}

/** `columns` without `column`. Throws when it isn't a column, and Error("a board needs at least one column")
 *  for the last one. A new array. (Whether it is empty is the caller's check: it needs the cards.) */
export function removeColumnFrom(columns: readonly string[], column: string): string[] {
  const i = indexOf(columns, column);
  if (columns.length === 1) throw new Error("a board needs at least one column");
  return columns.filter((_, j) => j !== i);
}

/** Throws unless `next`, an edit of `columns`, keeps the same Done column (`doneColumn`: the one named Done,
 *  else the last), the column `renamed` counting as the one it was:
 *  Error(`that would make “<it>” the Done column instead of “<Done>” …`). A column edit never changes which
 *  cards are done; that takes editing board.md by hand. */
export function checkDoneKept(columns: readonly string[], next: readonly string[], renamed?: { from: string; to: string }): void {
  const before = doneColumn([...columns]);
  const after = doneColumn([...next]);
  const want = renamed !== undefined && before === renamed.from ? renamed.to : before;
  if (after === want || before === undefined) return;
  throw new Error(
    `that would make “${after}” the Done column instead of “${before}” (the Done column is the one named Done, else the last); to change which column is Done, edit board.md`,
  );
}

/** `board.md` text with its column lines (`- <name>`, as `parseBoardMd` reads them) replaced by `columns`, one
 *  `- <name>` line each, where the first column line was; every other line is kept byte-for-byte. With no
 *  column lines, they are appended after a blank line. A file with CRLF line ends gets CRLF on the new lines. */
export function replaceBoardColumns(text: string, columns: readonly string[]): string {
  const isColumn = (line: string): boolean => {
    const t = line.replace(/\s+$/, "");
    return t.startsWith("- ") && t.slice(2).trim() !== "";
  };
  const cr = text.includes("\r\n") ? "\r" : "";
  const block = columns.map((c) => `- ${c}`);
  const lines = text.split("\n");
  const first = lines.findIndex(isColumn);
  if (first < 0) {
    const base = text.replace(/\s+$/, "");
    return (base === "" ? "" : `${base}${cr}\n${cr}\n`) + block.map((l) => `${l}${cr}\n`).join("");
  }
  const out: string[] = [];
  lines.forEach((line, i) => {
    if (i === first) out.push(...block.map((l) => `${l}${cr}`));
    if (!isColumn(line)) out.push(line);
  });
  // The block as the file's last line (no line end after it, as before): no stray \r either.
  const last = out.length - 1;
  if (cr !== "" && block.length > 0 && out[last] === `${block[block.length - 1]}${cr}`) out[last] = block[block.length - 1];
  return out.join("\n");
}

/** `cards` as the web app shows them on a board with `columns`: a card whose column isn't one of them (another
 *  device added or moved it into a column a rename or remove then took away, or a rename stopped partway) sits
 *  in the first column, with `lostColumn` naming the column its row still holds, so it shows (with a marker)
 *  and can be moved. Every other card, and every card on a board with no columns, is as it was. The row is
 *  not changed: the CLI and the core ops read the column it holds. */
export function placeLostCards<C extends { column: string }>(cards: readonly C[], columns: readonly string[]): (C & { lostColumn?: string })[] {
  const first = columns[0];
  return cards.map((c) => (first === undefined || columns.includes(c.column) ? c : { ...c, column: first, lostColumn: c.column }));
}
