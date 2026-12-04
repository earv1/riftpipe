/** The synced file at a board's tree root that holds its name (generic riftpipe, LWW). */
export const BOARD_NAME_FILE = "riftpipe-board.toml";
export const MAX_BOARD_NAME = 80;

/** A name as the user typed it → the stored name: trimmed, inner whitespace runs (incl. newlines)
 *  collapsed to one space. Throws Error("a board needs a name") when empty, and
 *  Error(`a board name has at most ${MAX_BOARD_NAME} characters`) when longer. */
export function cleanBoardName(raw: string): string {
  const cleaned = raw.trim().replace(/\s+/g, " ");
  if (cleaned.length === 0) throw new Error("a board needs a name");
  if (cleaned.length > MAX_BOARD_NAME) {
    throw new Error(`a board name has at most ${MAX_BOARD_NAME} characters`);
  }
  return cleaned;
}

/** The file's text for `name` (already clean): exactly `name = "<escaped>"\n`, escaping `\` as `\\`
 *  and `"` as `\"`. */
export function boardNameToml(name: string): string {
  const escaped = name.replace(/\\/g, "\\\\").replace(/"/g, '\\"');
  return `name = "${escaped}"\n`;
}

const NAME_LINE_RE = /^\s*name\s*=\s*"((?:[^"\\]|\\.)*)"\s*(#.*)?$/;

/** The name in a riftpipe-board.toml text, or null: the first line matching
 *  /^\s*name\s*=\s*"((?:[^"\\]|\\.)*)"\s*(#.*)?$/, unescaping `\\` → `\` and `\"` → `"`
 *  (any other `\x` → `x`); null when no line matches or the name is blank after trimming. */
export function parseBoardName(text: string): string | null {
  for (const line of text.split(/\r?\n/)) {
    const match = line.match(NAME_LINE_RE);
    if (!match) continue;
    const name = match[1].replace(/\\(.)/g, "$1");
    return name.trim() === "" ? null : name;
  }
  return null;
}
