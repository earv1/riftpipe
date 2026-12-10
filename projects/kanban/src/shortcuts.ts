// The board's keyboard shortcuts (tk_18d3ed2b): which key does what, the `?` help's list, and where the card
// focus moves. Pure: App.tsx has the one keydown handler and the DOM. `/` (the board search) is App.tsx's
// own handler, from the search card; it's listed here for the help only.
import { isDoneColumn } from "./boardFormat.ts";

export type Dir = "left" | "right" | "up" | "down";
export type ShortcutAction = "new" | "help" | "move-left" | "move-right" | Dir;

/** The `?` help's rows, in order. */
export const SHORTCUTS: { keys: string[]; what: string }[] = [
  { keys: ["n"], what: "New card in Todo" },
  { keys: ["/"], what: "Search cards" },
  { keys: ["←", "↑", "→", "↓"], what: "Move between cards" },
  { keys: ["Enter"], what: "Open the card" },
  { keys: ["["], what: "Move the card one column left" },
  { keys: ["]"], what: "Move the card one column right" },
  { keys: ["?"], what: "Show or hide this list" },
  { keys: ["Esc"], what: "Close the card or a dialog; clear the search" },
];

/** The help's note under the list: why `[`, `]` and `?` may do nothing (`shortcutFor` skips Alt). */
export const SHORTCUTS_LAYOUT_NOTE = "On keyboard layouts that need AltGr or Option for [, ] or ?, those keys don't work as shortcuts.";

const ARROWS: Record<string, Dir> = { ArrowLeft: "left", ArrowRight: "right", ArrowUp: "up", ArrowDown: "down" };

/** Whether `a` is an arrow key's focus move. */
export const isDir = (a: ShortcutAction): a is Dir => a === "left" || a === "right" || a === "up" || a === "down";

/** The shortcut key event `e` asks for, or null. Never with Ctrl, Meta or Alt; with Shift only `?`. */
export function shortcutFor(e: { key: string; ctrlKey: boolean; metaKey: boolean; altKey: boolean; shiftKey: boolean }): ShortcutAction | null {
  if (e.ctrlKey || e.metaKey || e.altKey) return null;
  if (e.key === "?") return "help";
  if (e.shiftKey) return null;
  if (e.key === "n") return "new";
  if (e.key === "[") return "move-left";
  if (e.key === "]") return "move-right";
  return ARROWS[e.key] ?? null;
}

/** Whether a key event on `target` is typing: in an input, textarea or select, or editable content. */
export function isTypingTarget(target: unknown): boolean {
  const el = target as { isContentEditable?: boolean; closest?: (sel: string) => unknown } | null;
  if (el === null || typeof el !== "object") return false;
  if (el.isContentEditable === true) return true;
  return typeof el.closest === "function" && el.closest("input, textarea, select") !== null;
}

/** The column `n` adds a card to: of the `shown` columns (default: every one of `columns`), the one named Todo
 *  (any case), else the first that isn't `columns`' Done column (so hiding columns doesn't make another Done);
 *  null with none. */
export function newCardColumn(columns: readonly string[], shown: readonly string[] = columns): string | null {
  return shown.find((c) => c.trim().toLowerCase() === "todo") ?? shown.find((c) => !isDoneColumn([...columns], c)) ?? null;
}

/** The column next to `current` in `columns` (`dir` -1 left, 1 right), or null at the edge or when `current` isn't there. */
export function neighbourColumn(columns: readonly string[], current: string, dir: -1 | 1): string | null {
  const i = columns.indexOf(current);
  if (i < 0) return null;
  return columns[i + dir] ?? null;
}

export type GridPos = { col: number; row: number };

/** Where card `key` sits in `grid` (each shown column's card keys, top to bottom), or null. */
export function findPos(grid: readonly (readonly string[])[], key: string): GridPos | null {
  for (let col = 0; col < grid.length; col++) {
    const row = grid[col].indexOf(key);
    if (row >= 0) return { col, row };
  }
  return null;
}

/** Where the card focus goes from `at` (null: no card focused) by `dir`. With none focused: the first card of
 *  the first column that has one, whatever `dir`. Up/down: the card above/below, staying put at the ends.
 *  Left/right: the nearest column that way with cards, at the same row or its last card; staying put when
 *  there's none. Null only when the grid has no cards. */
export function stepFocus(grid: readonly (readonly string[])[], at: GridPos | null, dir: Dir): GridPos | null {
  if (at === null) {
    const col = grid.findIndex((c) => c.length > 0);
    return col < 0 ? null : { col, row: 0 };
  }
  if (dir === "up") return { col: at.col, row: Math.max(0, at.row - 1) };
  if (dir === "down") return { col: at.col, row: Math.min(grid[at.col].length - 1, at.row + 1) };
  const step = dir === "left" ? -1 : 1;
  for (let col = at.col + step; col >= 0 && col < grid.length; col += step) {
    if (grid[col].length > 0) return { col, row: Math.min(at.row, grid[col].length - 1) };
  }
  return at;
}
