// riftboard's card filters, sorting and line/JSON formatting — pure helpers over cards already
// loaded from one or more projects' boards (cli/riftboard.ts does the loading).
import type { Card } from "../src/boardFormat.ts";

export type CardRow = Card & { project: string; updated: string | null; archived?: boolean };

export interface Filter {
  projects: string[] | null;
  columns: string[];
  tags: string[];
  noTags: string[];
  done: boolean | null;
  /** Cards assigned to one of these names (exact, after `cleanAssignee`); empty = any. */
  assignees: string[];
}

export type SortBy = "board" | "position" | "updated" | "title";

/** Cards matching ALL of: in one of `projects` (null = any), in one of `columns` (exact name;
 *  empty = any), carrying every tag in `tags`, none in `noTags`, `done` (null = either), and
 *  assigned to one of `assignees` (empty = any). */
export function filterCards(rows: CardRow[], f: Filter): CardRow[] {
  return rows.filter((r) => {
    if (f.projects !== null && !f.projects.includes(r.project)) return false;
    if (f.columns.length > 0 && !f.columns.includes(r.column)) return false;
    if (!f.tags.every((t) => r.tags.includes(t))) return false;
    if (f.noTags.some((t) => r.tags.includes(t))) return false;
    if (f.done !== null && r.done !== f.done) return false;
    if (f.assignees.length > 0 && (r.assignee === null || !f.assignees.includes(r.assignee))) return false;
    return true;
  });
}

/** Sorted copy. board = project slug, then the column's index in that board (`columnOrder`,
 *  unknown columns last), then position, then id. position = position, project, id.
 *  updated = updated time, then id. title = title (localeCompare), then id. `desc` reverses
 *  the order, EXCEPT that cards with a null `updated` always come last (asc and desc). */
export function sortCards(rows: CardRow[], by: SortBy, desc: boolean, columnOrder: Record<string, string[]>): CardRow[] {
  const colIndex = (r: CardRow): number => {
    const cols = columnOrder[r.project] ?? [];
    const i = cols.indexOf(r.column);
    return i < 0 ? cols.length : i;
  };
  const cmp = (a: CardRow, b: CardRow): number => {
    switch (by) {
      case "board": {
        if (a.project !== b.project) return a.project < b.project ? -1 : 1;
        const ai = colIndex(a);
        const bi = colIndex(b);
        if (ai !== bi) return ai - bi;
        if (a.position !== b.position) return a.position - b.position;
        return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
      }
      case "position": {
        if (a.position !== b.position) return a.position - b.position;
        if (a.project !== b.project) return a.project < b.project ? -1 : 1;
        return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
      }
      case "updated": {
        if (a.updated === null && b.updated === null) return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
        if (a.updated === null) return 1;
        if (b.updated === null) return -1;
        if (a.updated !== b.updated) return a.updated < b.updated ? -1 : 1;
        return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
      }
      case "title": {
        const t = a.title.localeCompare(b.title);
        if (t !== 0) return t;
        return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
      }
    }
  };
  const out = [...rows].sort(cmp);
  if (!desc) return out;
  if (by === "updated") {
    const withUpdated = out.filter((r) => r.updated !== null).reverse();
    const nullUpdated = out.filter((r) => r.updated === null);
    return [...withUpdated, ...nullUpdated];
  }
  return out.reverse();
}

/** One line: `alpha/tk_1234abcd  [Todo]  ·  Fix login  [3/7]  @unseen  #bug  #ungroomed` (✓ for
 *  done; `[done/total]` only when the description has subtasks, `@<assignee>` only when assigned).
 *  An archived card:
 *  `alpha/tk_1234abcd  [Done · archived]  ✓  Old task`. */
export function formatCardLine(r: CardRow): string {
  const subtasks = r.subtasks.total > 0 ? `  [${r.subtasks.done}/${r.subtasks.total}]` : "";
  const assignee = r.assignee === null ? "" : `  @${r.assignee}`;
  return `${r.project}/${r.id}  [${r.column}${r.archived ? " · archived" : ""}]  ${r.done ? "✓" : "·"}  ${r.title}${subtasks}${assignee}` + r.tags.map((t) => "  #" + t).join("");
}

/** The JSON shape of a card row (`assignee` null when unassigned). */
export function cardJson(r: CardRow): Record<string, unknown> {
  return { project: r.project, id: r.id, title: r.title, column: r.column, position: r.position, done: r.done, tags: r.tags, assignee: r.assignee, subtasks: r.subtasks, updated: r.updated, archived: r.archived === true };
}
