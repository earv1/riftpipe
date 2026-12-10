// The board's view filter (tk_1a29d711): the search text, tags a card must have and tags it must not
// have, hidden columns, and (All view) hidden boards. Pure (no DOM): App.tsx keeps one in a signal and in
// the address bar next to `b` and `card`, so a bookmark or a link opens the same view. Nothing here is
// written to the board or synced.
import { isValidBoardSlug } from "./boardList.ts";
import { isValidTag, normalizeTag } from "./tags.ts";

export interface ViewFilter {
  /** The board search, as typed (`matchesBoardSearch`); "" = every card. */
  query: string;
  /** Tags a card must have, every one. Sorted, unique. */
  tags: string[];
  /** Tags a card must not have, any of them. Sorted, unique, none of them in `tags`. */
  noTags: string[];
  /** Columns not shown, by exact name, in the order they were hidden. */
  hiddenColumns: string[];
  /** All view: boards whose cards are not shown, by slug, in the order they were hidden. */
  hiddenBoards: string[];
}

/** No filter: every card of every column (and board). */
export const NO_FILTER: ViewFilter = { query: "", tags: [], noTags: [], hiddenColumns: [], hiddenBoards: [] };

/** The URL query param each part lives in; `filterSearch` writes them in this order. */
export const FILTER_PARAMS = { query: "q", tags: "tag", noTags: "notag", hiddenColumns: "hide", hiddenBoards: "hideboard" } as const;

/** How long the URL waits for a pause in typing in the search box before it follows (ms). */
export const FILTER_URL_MS = 300;

const uniq = (xs: string[]): string[] => [...new Set(xs)];
const tagList = (raw: string[]): string[] => uniq(raw.map(normalizeTag).filter(isValidTag)).sort();

/** The filter a URL query string holds. Bad values are dropped: a tag that isn't one after `normalizeTag`,
 *  a blank column name (names are trimmed), a board slug that isn't valid; repeats are dropped too. A tag
 *  both wanted and excluded stays wanted only. */
export function parseFilterParams(search: string): ViewFilter {
  const q = new URLSearchParams(search);
  const tags = tagList(q.getAll(FILTER_PARAMS.tags));
  return {
    query: q.get(FILTER_PARAMS.query) ?? "",
    tags,
    noTags: tagList(q.getAll(FILTER_PARAMS.noTags)).filter((t) => !tags.includes(t)),
    hiddenColumns: uniq(q.getAll(FILTER_PARAMS.hiddenColumns).map((c) => c.trim()).filter((c) => c !== "")),
    hiddenBoards: uniq(q.getAll(FILTER_PARAMS.hiddenBoards).filter(isValidBoardSlug)),
  };
}

/** `search` with `f` in it: every filter param removed, the other params kept in their order, then `f`'s
 *  params appended (q, tag…, notag…, hide…, hideboard…). An empty part (a blank query too) writes nothing.
 *  "?…" or "". */
export function filterSearch(search: string, f: ViewFilter): string {
  const q = new URLSearchParams(search);
  for (const k of Object.values(FILTER_PARAMS)) q.delete(k);
  if (f.query.trim() !== "") q.append(FILTER_PARAMS.query, f.query);
  for (const t of f.tags) q.append(FILTER_PARAMS.tags, t);
  for (const t of f.noTags) q.append(FILTER_PARAMS.noTags, t);
  for (const c of f.hiddenColumns) q.append(FILTER_PARAMS.hiddenColumns, c);
  for (const b of f.hiddenBoards) q.append(FILTER_PARAMS.hiddenBoards, b);
  const s = q.toString();
  return s ? `?${s}` : "";
}

/** Whether `f` hides anything (a blank query doesn't). */
export function isFilterActive(f: ViewFilter): boolean {
  return f.query.trim() !== "" || f.tags.length > 0 || f.noTags.length > 0 || f.hiddenColumns.length > 0 ||
    f.hiddenBoards.length > 0;
}

/** Whether a card tagged `tags` passes `f`'s tag part: it has every one of `f.tags` and none of `f.noTags`. */
export function matchesTags(tags: readonly string[], f: Pick<ViewFilter, "tags" | "noTags">): boolean {
  return f.tags.every((t) => tags.includes(t)) && !f.noTags.some((t) => tags.includes(t));
}

/** `f` with `tag` wanted ("with"), excluded ("without") or neither (null). A new object. */
export function withTag(f: ViewFilter, tag: string, mode: "with" | "without" | null): ViewFilter {
  const tags = f.tags.filter((t) => t !== tag);
  const noTags = f.noTags.filter((t) => t !== tag);
  if (mode === "with") tags.push(tag);
  if (mode === "without") noTags.push(tag);
  return { ...f, tags: tags.sort(), noTags: noTags.sort() };
}

/** `f` with `column` hidden (true; it goes last) or shown (false). A new object. */
export function withColumnHidden(f: ViewFilter, column: string, hidden: boolean): ViewFilter {
  const rest = f.hiddenColumns.filter((c) => c !== column);
  return { ...f, hiddenColumns: hidden ? [...rest, column] : rest };
}

/** `f` with board `slug` hidden (true; it goes last) or shown (false) in the All view. A new object. */
export function withBoardHidden(f: ViewFilter, slug: string, hidden: boolean): ViewFilter {
  const rest = f.hiddenBoards.filter((s) => s !== slug);
  return { ...f, hiddenBoards: hidden ? [...rest, slug] : rest };
}

/** What the tag select's option `value` asks for: "<tag>" = with it, "!<tag>" = without it. Null for ""
 *  (its `add…` option) or anything that isn't a valid tag. */
export function tagChoice(value: string): { tag: string; mode: "with" | "without" } | null {
  const without = value.startsWith("!");
  const tag = without ? value.slice(1) : value;
  if (!isValidTag(tag)) return null;
  return { tag, mode: without ? "without" : "with" };
}

/** The Columns checklist's label on a board with `columns`: "Columns", or "Columns (N hidden)" counting only
 *  `columns` that `f` hides (a hidden name the board doesn't have isn't counted). */
export function columnFilterLabel(columns: readonly string[], f: Pick<ViewFilter, "hiddenColumns">): string {
  const n = columns.filter((c) => f.hiddenColumns.includes(c)).length;
  return n === 0 ? "Columns" : `Columns (${n} hidden)`;
}
