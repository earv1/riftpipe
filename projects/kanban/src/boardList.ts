// Browser's local board list — pure model + load/save over a Storage-like KV.

/** One board on this browser's list. Local, never synced. */
export interface BoardEntry {
  slug: string;          // local label: the ?b= route, unique on this list
  topic: string;         // 64 lowercase hex: the board's OPFS dir (.boards/<topic>/), unique on this list
  link: string;          // the board's ticket (secret + an address). Secret.
  hosted: boolean;       // this browser founded it (its link's address is this browser)
  name: string | null;   // last synced name seen (display cache; the board's riftpipe-board.toml wins)
}

export interface BoardList {
  version: 1;
  boards: BoardEntry[];
  last: string | null;
}

export const BOARD_LIST_KEY = "riftboard:boards";
export const MAX_BOARD_SLUG = 40;

export interface KV {
  getItem(k: string): string | null;
  setItem(k: string, v: string): void;
}

const TOPIC_RE = /^[0-9a-f]{64}$/;
const SLUG_RE = /^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/;

/** ^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$, at most MAX_BOARD_SLUG — the native rule (src/boards/list.rs). */
export function isValidBoardSlug(s: string): boolean {
  return s.length <= MAX_BOARD_SLUG && SLUG_RE.test(s);
}

/** NFKD, strip accents, lowercase, runs of non-[a-z0-9] → "-", trim "-", cut to 40, trim "-". */
export function slugifyBoardName(name: string): string {
  return name
    .normalize("NFKD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, MAX_BOARD_SLUG)
    .replace(/-+$/, "");
}

export function emptyList(): BoardList {
  return { version: 1, boards: [], last: null };
}

/** Parse the stored JSON. Bad JSON / wrong shape → emptyList(). Entries with an invalid slug, a topic
 *  that isn't 64 hex, an empty link, or a slug/topic already seen earlier are dropped. `last` that
 *  names no entry → null. */
export function parseList(text: string | null): BoardList {
  if (text === null) return emptyList();
  let raw: unknown;
  try {
    raw = JSON.parse(text);
  } catch {
    return emptyList();
  }
  if (typeof raw !== "object" || raw === null || Array.isArray(raw)) return emptyList();
  const obj = raw as Record<string, unknown>;
  if (obj.version !== 1 || !Array.isArray(obj.boards)) return emptyList();

  const seenSlugs = new Set<string>();
  const seenTopics = new Set<string>();
  const boards: BoardEntry[] = [];

  for (const item of obj.boards) {
    if (typeof item !== "object" || item === null || Array.isArray(item)) continue;
    const rec = item as Record<string, unknown>;
    if (typeof rec.slug !== "string" || !isValidBoardSlug(rec.slug)) continue;
    if (typeof rec.topic !== "string" || !TOPIC_RE.test(rec.topic)) continue;
    if (typeof rec.link !== "string" || rec.link.length === 0) continue;
    if (seenSlugs.has(rec.slug) || seenTopics.has(rec.topic)) continue;

    seenSlugs.add(rec.slug);
    seenTopics.add(rec.topic);
    boards.push({
      slug: rec.slug,
      topic: rec.topic,
      link: rec.link,
      hosted: typeof rec.hosted === "boolean" ? rec.hosted : false,
      name: typeof rec.name === "string" ? rec.name : null,
    });
  }

  const last = typeof obj.last === "string" && seenSlugs.has(obj.last) ? obj.last : null;
  return { version: 1, boards, last };
}

export function loadList(kv: KV): BoardList {
  return parseList(kv.getItem(BOARD_LIST_KEY));
}

export function saveList<T>(kv: { setItem(k: string, v: string): T }, l: BoardList): T {
  return kv.setItem(BOARD_LIST_KEY, JSON.stringify(l));
}

/** Move `BOARD_LIST_KEY` from `from` to `to` when `to` has none and `from` has one; only removes
 *  from `from` when `to.getItem` reads back the exact written value. */
export function migrateList(from: KV & { removeItem(k: string): void }, to: KV): void {
  if (to.getItem(BOARD_LIST_KEY) !== null) return;
  const raw = from.getItem(BOARD_LIST_KEY);
  if (raw === null) return;
  to.setItem(BOARD_LIST_KEY, raw);
  if (to.getItem(BOARD_LIST_KEY) === raw) {
    from.removeItem(BOARD_LIST_KEY);
  }
}

export function bySlug(l: BoardList, slug: string): BoardEntry | null {
  return l.boards.find((b) => b.slug === slug) ?? null;
}

export function byTopic(l: BoardList, topic: string): BoardEntry | null {
  return l.boards.find((b) => b.topic === topic) ?? null;
}

/** A board's fingerprint: the first 8 hex chars of its topic. The same string riftpipe's logs name
 *  a board by (`mesh::board_fingerprint`). Not secret: 32 of the topic's 256 bits. Card links carry
 *  it (`fp=`) so a device finds the board whatever slug it gave it. */
export function boardFingerprint(topic: string): string {
  return topic.slice(0, 8);
}

/** Whether `s` is a well-formed board fingerprint (8 lowercase hex). */
export function isBoardFingerprint(s: string): boolean {
  return s.length === 8 && /^[0-9a-f]{8}$/.test(s);
}

type LinkedBoard =
  | { kind: "matched"; entry: BoardEntry }
  | { kind: "missing"; clash: boolean }
  | { kind: "ambiguous"; candidates: BoardEntry[] };

/** A card link matches by slug only without a fingerprint. Multiple fingerprint matches are
 *  ambiguous even when one candidate has the sender's slug, which is only a local label. */
export function linkedBoard(l: BoardList, slug: string | null, fp: string | null): LinkedBoard {
  if (fp === null) {
    const entry = slug === null ? null : bySlug(l, slug);
    return entry ? { kind: "matched", entry } : { kind: "missing", clash: false };
  }
  const candidates = l.boards.filter((b) => boardFingerprint(b.topic) === fp);
  if (candidates.length > 1) return { kind: "ambiguous", candidates };
  if (candidates.length === 1) return { kind: "matched", entry: candidates[0] };
  return { kind: "missing", clash: slug !== null && bySlug(l, slug) !== null };
}

/** The slug a link proposes: `?b=` of `search` when valid, else `board-<topic.slice(0, 8)>`. */
export function proposedSlug(search: string, topic: string): string {
  const b = new URLSearchParams(search).get("b");
  if (b !== null && isValidBoardSlug(b)) return b;
  return `board-${boardFingerprint(topic)}`;
}

/** `slug` when free, else the first free of `<base>-2`, `<base>-3`, … where base is `slug` cut so the
 *  result fits MAX_BOARD_SLUG (and trimmed of a trailing "-"). */
export function freeSlug(l: BoardList, slug: string): string {
  if (bySlug(l, slug) === null) return slug;
  for (let n = 2; ; n++) {
    const suffix = `-${n}`;
    const base = slug.slice(0, MAX_BOARD_SLUG - suffix.length).replace(/-+$/, "");
    const candidate = `${base}${suffix}`;
    if (bySlug(l, candidate) === null) return candidate;
  }
}

/** Returns a new list with `e` appended. Throws Error(`a board “${e.slug}” is already on this
 *  device`) on a taken slug, Error(`this board is already on this device as “${other.slug}”`) on a
 *  known topic, Error(`“${e.slug}” can't name a board`) on an invalid slug. */
export function addEntry(l: BoardList, e: BoardEntry): BoardList {
  if (!isValidBoardSlug(e.slug)) {
    throw new Error(`“${e.slug}” can't name a board`);
  }
  if (bySlug(l, e.slug) !== null) {
    throw new Error(`a board “${e.slug}” is already on this device`);
  }
  const other = byTopic(l, e.topic);
  if (other !== null) {
    throw new Error(`this board is already on this device as “${other.slug}”`);
  }
  return { ...l, boards: [...l.boards, { ...e }] };
}

/** New list with entry `slug` changed by `patch` (slug and topic can't change); unknown slug → same list. */
export function updateEntry(
  l: BoardList,
  slug: string,
  patch: Partial<Pick<BoardEntry, "link" | "name" | "hosted">>,
): BoardList {
  const idx = l.boards.findIndex((b) => b.slug === slug);
  if (idx === -1) return l;
  const cur = l.boards[idx];
  const next: BoardEntry = {
    slug: cur.slug,
    topic: cur.topic,
    link: patch.link !== undefined ? patch.link : cur.link,
    hosted: patch.hosted !== undefined ? patch.hosted : cur.hosted,
    name: patch.name !== undefined ? patch.name : cur.name,
  };
  const boards = l.boards.slice();
  boards[idx] = next;
  return { ...l, boards };
}

/** Remove `slug` from the list; also clears `last` if it was it. */
export function removeEntry(l: BoardList, slug: string): BoardList {
  const boards = l.boards.filter((b) => b.slug !== slug);
  const last = l.last === slug ? null : l.last;
  return { ...l, boards, last };
}

export function setLast(l: BoardList, slug: string): BoardList {
  return { ...l, last: slug };
}

/** Entries sorted for the switcher: by (name ?? slug), case-insensitive, then slug. */
export function sortedEntries(l: BoardList): BoardEntry[] {
  return l.boards.slice().sort((a, b) => {
    const ka = (a.name ?? a.slug).toLowerCase();
    const kb = (b.name ?? b.slug).toLowerCase();
    if (ka !== kb) return ka < kb ? -1 : 1;
    return a.slug < b.slug ? -1 : a.slug > b.slug ? 1 : 0;
  });
}
