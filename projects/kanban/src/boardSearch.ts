// The board search — a pure helper (no I/O). The search box above the board narrows every
// column to the cards this matches, alongside the tag filter (`matchesTagFilter`); it filters the
// cards the board already holds and writes nothing.
import type { Card } from "./boardFormat.ts";

/** Whether `card` matches the board search `query`: every whitespace-separated term appears (any
 *  case) in its title, description or `#tags`. An empty query matches everything. */
export function matchesBoardSearch(card: Pick<Card, "title" | "description" | "tags">, query: string): boolean {
  const terms = query.toLowerCase().split(/\s+/).filter((t) => t !== "");
  if (terms.length === 0) return true;
  const hay = `${card.title}\n${card.description}\n${card.tags.map((t) => "#" + t).join(" ")}`.toLowerCase();
  return terms.every((t) => hay.includes(t));
}

/** The line under the board search: how many cards the search and the tag filter (`tagFilter`,
 *  as `matchesTagFilter` reads it) leave on the board, `shown`. With no query it speaks only when
 *  the tag filter leaves nothing; with neither it is "". */
export function boardFilterStatus(shown: number, query: string, tagFilter: string): string {
  const q = query.trim();
  const tag = tagFilter === "" ? "" : tagFilter.startsWith("!") ? `without #${tagFilter.slice(1)}` : `with #${tagFilter}`;
  if (q === "") return tag !== "" && shown === 0 ? `No cards ${tag}` : "";
  const count = shown === 0 ? "No cards match" : shown === 1 ? "1 card matches" : `${shown} cards match`;
  return `${count} “${q}”${tag === "" ? "" : ` ${tag}`}`;
}
