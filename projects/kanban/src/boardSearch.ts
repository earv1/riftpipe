// The board search — a pure helper (no I/O). The search box above the board narrows every
// column to the cards this matches, alongside the tag filter (`viewFilter.ts`); it filters the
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

/** The tag part of the view filter in words: "with #a #b", "without #c", both ("with #a without #c"), or "". */
export function tagFilterPhrase(f: { tags: readonly string[]; noTags: readonly string[] }): string {
  const parts: string[] = [];
  if (f.tags.length > 0) parts.push(`with ${f.tags.map((t) => "#" + t).join(" ")}`);
  if (f.noTags.length > 0) parts.push(`without ${f.noTags.map((t) => "#" + t).join(" ")}`);
  return parts.join(" ");
}

/** The line under the board search: how many cards the search and the tag filter (`tags`: wanted and
 *  excluded tags, `viewFilter.ts`) leave on the board, `shown`. With no query it speaks only when the tag
 *  filter leaves nothing; with neither it is "". */
export function boardFilterStatus(shown: number, query: string, tags: { tags: readonly string[]; noTags: readonly string[] }): string {
  const q = query.trim();
  const tag = tagFilterPhrase(tags);
  if (q === "") return tag !== "" && shown === 0 ? `No cards ${tag}` : "";
  const count = shown === 0 ? "No cards match" : shown === 1 ? "1 card matches" : `${shown} cards match`;
  return `${count} “${q}”${tag === "" ? "" : ` ${tag}`}`;
}
