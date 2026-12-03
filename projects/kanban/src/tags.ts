// Card tags — pure helpers (no I/O). A tag is one field of the ticket's row:
// `tag-<name> = true` in tickets/<id>/row.toml; removing a tag deletes the field. Each tag is its
// own per-field LWW register (riftpipe rows), so concurrent edits of DIFFERENT tags all survive;
// an add and a remove of the SAME tag resolve last-writer-wins.

/** The tag agents' new cards get; grooming a card = removing it. */
export const UNGROOMED = "ungroomed";
export const TAG_FIELD_PREFIX = "tag-";
export const MAX_TAG_LEN = 32;

/** User input → a tag name ("#Needs Review" → "needs-review"); may be "" (invalid). */
export function normalizeTag(raw: string): string {
  return raw.trim().replace(/^#+/, "").toLowerCase().replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+/, "").slice(0, MAX_TAG_LEN).replace(/-+$/, "");
}

export function isValidTag(t: string): boolean {
  return t.length <= MAX_TAG_LEN && /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/.test(t);
}

/** The row field holding `tag`. */
export function tagField(tag: string): string {
  return TAG_FIELD_PREFIX + tag;
}

/** The tags in a row.toml text: every `tag-<valid> = true` line, sorted, unique. */
export function tagsFromRow(text: string): string[] {
  const out = new Set<string>();
  for (const line of text.split("\n")) {
    const i = line.indexOf("=");
    if (i < 0) continue;
    const k = line.slice(0, i).trim();
    const v = line.slice(i + 1).trim();
    if (!k.startsWith(TAG_FIELD_PREFIX) || v !== "true") continue;
    const t = k.slice(TAG_FIELD_PREFIX.length);
    if (isValidTag(t)) out.add(t);
  }
  return [...out].sort();
}

/** Normalize + validate tag inputs (throws `invalid tag “<raw>”`), unique, sorted. */
export function cleanTags(raw: string[]): string[] {
  const out = new Set<string>();
  for (const r of raw) {
    const t = normalizeTag(r);
    if (!isValidTag(t)) throw new Error(`invalid tag “${r}”`);
    out.add(t);
  }
  return [...out].sort();
}

/** Row fields for a new card's tags: `{ "tag-a": true, … }`. */
export function tagRowFields(tags: string[]): Record<string, true> {
  return Object.fromEntries(cleanTags(tags).map((t) => [tagField(t), true]));
}

/** What adding `add` and removing `remove` does to a card tagged `current`: the row patch
 *  (`true` = add, `null` = delete the field) and the tags actually added / removed (sorted).
 *  Throws if a tag is in both lists, or invalid. */
export function tagChanges(current: string[], add: string[], remove: string[]): {
  changes: Record<string, true | null>;
  added: string[];
  removed: string[];
} {
  const a = cleanTags(add);
  const r = cleanTags(remove);
  const both = a.find((t) => r.includes(t));
  if (both) throw new Error(`tag “${both}” is both added and removed`);
  const added = a.filter((t) => !current.includes(t));
  const removed = r.filter((t) => current.includes(t));
  const changes: Record<string, true | null> = {};
  for (const t of added) changes[tagField(t)] = true;
  for (const t of removed) changes[tagField(t)] = null;
  return { changes, added, removed };
}

/** A tag filter: "" = any card, "<tag>" = cards with it, "!<tag>" = cards without it. */
export function matchesTagFilter(tags: string[], filter: string): boolean {
  if (filter === "") return true;
  if (filter.startsWith("!")) return !tags.includes(filter.slice(1));
  return tags.includes(filter);
}

/** Every tag on `cards`, sorted, unique. */
export function allTags(cards: { tags: string[] }[]): string[] {
  return [...new Set(cards.flatMap((c) => c.tags))].sort();
}
