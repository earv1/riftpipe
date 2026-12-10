// The card archive's pure helpers (no I/O): names, the archived card types, the archive page's
// order and search, and its URL param. boardCore.ts does the moving; ArchivePage.tsx shows it.
import type { Card, CardDetail } from "./boardFormat.ts";

/** The board folder archived cards live in: `archive/<id>/`, laid out like `tickets/<id>/`. */
export const ARCHIVE_DIR = "archive";
/** The archive `row.toml` field holding when the card was archived (ISO 8601). */
export const ARCHIVED_AT = "archived-at";

/** An archived card: `archivedAt` is its row's `archived-at` (null when missing or not a string). */
export type ArchivedCard = Card & { archivedAt: string | null };
export type ArchivedCardDetail = CardDetail & { archivedAt: string | null };

/** Newest first: `archivedAt` descending (null last), then `position` descending (a later move into
 *  Done sits lower), then id ascending. A sorted copy. */
export function sortArchived<T extends ArchivedCard>(cards: T[]): T[] {
  return [...cards].sort((a, b) => {
    if (a.archivedAt !== b.archivedAt) {
      if (a.archivedAt === null) return 1;
      if (b.archivedAt === null) return -1;
      return a.archivedAt < b.archivedAt ? 1 : -1;
    }
    if (a.position !== b.position) return b.position - a.position;
    return a.id < b.id ? -1 : a.id > b.id ? 1 : 0;
  });
}

/** Whether `card` matches the archive search `query`: every whitespace-separated term appears (any
 *  case) in its title, id or `#tags`. An empty query matches everything. */
export function matchesArchiveSearch(card: Card, query: string): boolean {
  const terms = query.toLowerCase().split(/\s+/).filter((t) => t !== "");
  const hay = `${card.title} ${card.id} ${card.tags.map((t) => "#" + t).join(" ")}`.toLowerCase();
  return terms.every((t) => hay.includes(t));
}

/** What the card pop-up (and the archive page) allow on a card: `readOnly` hides every write
 *  control, for a link-holder on a Viewer board (`viewerOnly`) or an archived card; `reopen` shows
 *  Reopen, on an archived card for someone who can write (never for a viewer). */
export function cardAccess(viewerOnly: boolean, archived: boolean): { readOnly: boolean; reopen: boolean } {
  return { readOnly: viewerOnly || archived, reopen: archived && !viewerOnly };
}

/** Whether a URL query string opens the archive page (`archive` param present). */
export function parseArchiveParam(search: string): boolean {
  return new URLSearchParams(search).has("archive");
}

/** `search` with the archive page open (`archive=1`) or closed (param removed); other params kept.
 *  "?…" or "". */
export function archiveSearch(search: string, open: boolean): string {
  const q = new URLSearchParams(search);
  if (open) q.set("archive", "1");
  else q.delete("archive");
  const s = q.toString();
  return s ? `?${s}` : "";
}
