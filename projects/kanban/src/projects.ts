// Multi-board ("projects") helpers — pure, no I/O (unit-tested in projects.test.ts).
// One synced tree holds PROJECT boards only, one per directory `<slug>/` (board.md, tickets/,
// votes.wal, and the project's history events/). The tree root holds no board: only the
// tree-level log `events/` (auth.* history) and, on disk, riftpipe.toml. An old single board at
// the root is moved into a project by boardCore's migrateRootBoard.

import { isValidId } from "../../../npm/src/rows.ts";
import { isValidBoardSlug } from "./boardList.ts";

/** Names a project dir may not take: the tree-level log dir, and an old root board's tickets dir. */
export const RESERVED_PROJECT_NAMES = ["events", "tickets"];
export const MAX_PROJECT_SLUG = 40;
/** The slug an old root board migrates to when its title gives none. */
export const FALLBACK_PROJECT = "main";

export function isValidProjectSlug(s: string): boolean {
  return s.length <= MAX_PROJECT_SLUG && /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(s) &&
    !RESERVED_PROJECT_NAMES.includes(s);
}

/** A display name → its dir slug (may be "" or reserved — check with isValidProjectSlug). */
export function slugifyProjectName(name: string): string {
  return name.normalize("NFKD").replace(/[\u0300-\u036f]/g, "").toLowerCase()
    .replace(/[^a-z0-9]+/g, "-").replace(/^-+/, "").slice(0, MAX_PROJECT_SLUG).replace(/-+$/, "");
}

/** The slug an old root board with title `title` (null = no board.md / no heading) migrates to. */
export function migrationSlug(title: string | null): string {
  const s = slugifyProjectName(title ?? "");
  return isValidProjectSlug(s) ? s : FALLBACK_PROJECT;
}

/** `rel` inside `project`'s board dir. Throws on an invalid slug (a bug in the caller). */
export function projectPath(project: string, rel: string): string {
  if (!isValidProjectSlug(project)) throw new Error(`invalid project “${project}”`);
  return `${project}/${rel}`;
}

/** The project a synced path belongs to: its first segment when that is a valid slug and the
 *  path goes deeper, else null (tree-level: `events/…`, `riftpipe.toml`, an old root board). */
export function projectOfPath(path: string): string | null {
  const i = path.indexOf("/");
  if (i <= 0) return null;
  const head = path.slice(0, i);
  return isValidProjectSlug(head) ? head : null;
}

type Ev = { kind: string; [field: string]: unknown };

/** The log an event was read from (`readEvents` stamps `scope`): a project slug, or "" for the
 *  tree-level log (also for an event with no string `scope`). */
export function eventProject(e: Ev): string {
  return typeof e.scope === "string" ? e.scope : "";
}

export type View = { kind: "board"; project: string } | { kind: "all" };

/** Whether `e` shows in `view`'s Activity: everything in All; in a project, its own log's events
 *  plus the tree-level auth.* events. */
export function eventInView(e: Ev, view: View): boolean {
  if (view.kind === "all") return true;
  const s = eventProject(e);
  return s === view.project || (s === "" && e.kind.startsWith("auth."));
}

/** Whether `e` may belong to a card of `project`'s history: its own log, or the tree-level log
 *  (an old root board's card events stay there after migration; card ids are random). */
export function eventInCardScope(e: Ev, project: string): boolean {
  const s = eventProject(e);
  return s === project || s === "";
}

/** The view a URL query string selects: `?b=<valid board slug>` → that board (`project` = the
 *  slug), `?view=all` → All, neither → null (the list's last board). An old `?p=` is ignored. */
export function parseView(search: string): View | null {
  const q = new URLSearchParams(search);
  const b = q.get("b");
  if (b !== null && isValidBoardSlug(b)) return { kind: "board", project: b };
  if (q.get("view") === "all") return { kind: "all" };
  return null;
}

/** `search` with the view params set for `view` (other params kept; an old `p` dropped): "?…"
 *  or "". A board is `b=<slug>`, the All view `view=all`. */
export function viewSearch(search: string, view: View): string {
  const q = new URLSearchParams(search);
  q.delete("p");
  // set() keeps a param where it was, so a `card` after `b` stays after it.
  if (view.kind === "board") {
    q.delete("view");
    q.set("b", view.project);
  } else {
    q.delete("b");
    q.set("view", "all");
  }
  const s = q.toString();
  return s ? `?${s}` : "";
}

/** Every board's columns, by exact name, in first-seen order. */
export function unionColumns(boards: { columns: string[] }[]): string[] {
  const out: string[] = [];
  for (const b of boards) for (const c of b.columns) if (!out.includes(c)) out.push(c);
  return out;
}

/** A stable chip colour per project. */
export function projectColor(project: string): string {
  let h = 0;
  for (const ch of project) h = (Math.imul(h, 31) + ch.codePointAt(0)!) >>> 0;
  return `hsl(${h % 360} 60% 42%)`;
}

/** A card's key across boards (ids are random per board, keys are unique). */
export function cardKey(project: string, id: string): string {
  return `${project}/${id}`;
}

/** A card on a board: what the card drawer shows and the URL's `card` param names. */
export type CardRef = { project: string; id: string };

/** The card a URL query string opens: `card=<id>` on the `?b=` board, or `card=<board>/<id>` (its
 *  cardKey — the All view's form, where no `?b=` names the board). Null when there is no `card`,
 *  or it is malformed, or it is a bare id with no `?b=`. */
export function parseCardParam(search: string): CardRef | null {
  const q = new URLSearchParams(search);
  const c = q.get("card");
  if (c === null) return null;
  const i = c.indexOf("/");
  const v = parseView(search);
  const project = i >= 0 ? c.slice(0, i) : v?.kind === "board" ? v.project : null;
  const id = i >= 0 ? c.slice(i + 1) : c;
  if (project === null || !isValidBoardSlug(project) || !isValidId(id)) return null;
  return { project, id };
}

/** `search` with the `card` param set for `card` (null = removed; other params kept): "?…" or "".
 *  A bare id when `?b=` names the card's board, else its cardKey `<board>/<id>`. */
export function cardSearch(search: string, card: CardRef | null): string {
  const q = new URLSearchParams(search);
  if (card === null) q.delete("card");
  else {
    const v = parseView(search);
    q.set("card", v?.kind === "board" && v.project === card.project ? card.id : cardKey(card.project, card.id));
  }
  const s = q.toString();
  return s ? `?${s}` : "";
}

/** `board.md` text with its title (first non-empty `# ` heading) replaced — or prepended when it
 *  has none. Columns and any other lines are kept byte-for-byte. */
export function retitleBoardMd(text: string, title: string): string {
  const lines = text.split("\n");
  const i = lines.findIndex((l) => {
    const t = l.replace(/\s+$/, "");
    return t.startsWith("# ") && t.slice(2).trim() !== "";
  });
  if (i < 0) return `# ${title}\n\n${text}`;
  lines[i] = `# ${title}`;
  return lines.join("\n");
}

/** Columns from a comma-separated list ("Todo, Doing,Done"): trimmed, empty dropped. Throws on a
 *  duplicate or when none is left. */
export function parseColumnList(s: string): string[] {
  const cols = s.split(",").map((c) => c.trim()).filter((c) => c !== "");
  if (cols.length === 0) throw new Error("no columns given");
  const dup = cols.find((c, i) => cols.indexOf(c) !== i);
  if (dup) throw new Error(`column “${dup}” is listed twice`);
  return cols;
}
