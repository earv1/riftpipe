// What this device has seen of a board (tk_893de78b): the tab title's Review count and the
// "changed since you looked" dot on a card. Pure (no DOM): App.tsx passes in localStorage. Nothing here
// is synced or written to the board: "seen" is per device, per board, in this browser's storage only.
import { isCardEvent, type HistoryEvent } from "./history.ts";

/** The localStorage key prefix; a board's key is `riftboard:seen:<board topic>` (`seenKey`). */
export const SEEN_KEY_PREFIX = "riftboard:seen:";
export const seenKey = (topic: string): string => SEEN_KEY_PREFIX + topic;

/** `since`: when this device first opened the board (a change before it never gets a dot);
 *  `cards`: card id → when this device last opened that card. Both ISO 8601. */
export type SeenState = { since: string; cards: Record<string, string> };

type KV = Pick<Storage, "getItem" | "setItem">;

const ms = (ts: string | undefined): number => (ts === undefined ? NaN : Date.parse(ts));

/** A stored state, or null when `raw` is absent or malformed. Card entries that aren't strings are dropped. */
export function parseSeen(raw: string | null): SeenState | null {
  if (raw === null) return null;
  try {
    const v = JSON.parse(raw);
    if (typeof v !== "object" || v === null || typeof v.since !== "string" || Number.isNaN(Date.parse(v.since))) return null;
    const cards: Record<string, string> = {};
    if (typeof v.cards === "object" && v.cards !== null) {
      for (const [id, t] of Object.entries(v.cards)) if (typeof t === "string") cards[id] = t;
    }
    return { since: v.since, cards };
  } catch {
    return null;
  }
}

/** Store `s` as board `topic`'s state; a storage error (none, or full) is ignored. */
export function saveSeen(kv: KV, topic: string, s: SeenState): void {
  try {
    kv.setItem(seenKey(topic), JSON.stringify(s));
  } catch { /* no storage, or full */ }
}

/** Board `topic`'s stored state, or null: none stored, a malformed entry, or no storage. */
export function readSeen(kv: Pick<Storage, "getItem">, topic: string): SeenState | null {
  try {
    return parseSeen(kv.getItem(seenKey(topic)));
  } catch {
    return null; /* no storage */
  }
}

/** Board `topic`'s stored state. A first visit (or a malformed entry) starts one at `nowIso`, stored. */
export function loadSeen(kv: KV, topic: string, nowIso: string): SeenState {
  const state = readSeen(kv, topic);
  if (state !== null) return state;
  const fresh: SeenState = { since: nowIso, cards: {} };
  saveSeen(kv, topic, fresh);
  return fresh;
}

/** Whether card `id`, last changed by another device at `lastChange`, changed after this device last
 *  opened it (else after `since`). No (or an unparsable) `lastChange`: not changed. */
export function isChanged(s: SeenState, id: string, lastChange: string | undefined): boolean {
  const t = ms(lastChange);
  if (Number.isNaN(t)) return false;
  const seenAt = ms(s.cards[id] ?? s.since);
  return Number.isNaN(seenAt) || t > seenAt;
}

/** `s` with card `id` seen: at `nowIso`, or at `lastChange` when that is later (a peer whose clock runs ahead
 *  mustn't bring the dot back). Entries for ids not in `keep` (cards gone from the board) are dropped; `id`
 *  always stays. A new object. */
export function markSeen(s: SeenState, id: string, nowIso: string, lastChange: string | undefined, keep: ReadonlySet<string>): SeenState {
  const at = lastChange !== undefined && ms(lastChange) > ms(nowIso) ? lastChange : nowIso;
  const cards: Record<string, string> = {};
  for (const [k, t] of Object.entries(s.cards)) if (keep.has(k)) cards[k] = t;
  cards[id] = at;
  return { since: s.since, cards };
}

/** When each card last changed by a device other than `me`: the `ts` of its newest card event
 *  (`isCardEvent`) whose `device` isn't `me`. This device's own edits never mark a card changed. */
export function lastChangeByOthers(evs: readonly HistoryEvent[], me: string): Map<string, string> {
  const out = new Map<string, string>();
  const newest = new Map<string, number>();
  for (const e of evs) {
    if (!isCardEvent(e) || e.device === me) continue;
    const t = Date.parse(e.ts);
    if (Number.isNaN(t)) continue;
    const id = e.id as string;
    if (t > (newest.get(id) ?? -Infinity)) {
      newest.set(id, t);
      out.set(id, e.ts);
    }
  }
  return out;
}

/** Whether `column` is a Review column: named "Review", any case. */
export const isReviewColumn = (column: string): boolean => column.trim().toLowerCase() === "review";

/** How many of `cards` sit in a Review column. */
export function reviewCount(cards: readonly { column: string }[]): number {
  return cards.filter((c) => isReviewColumn(c.column)).length;
}

/** index.html's title: the tab's title before a board has one. */
export const DEFAULT_TAB_TITLE = "riftpipe kanban";

/** The tab title: "(N) <board>" with N > 0 cards in Review, else "<board>"; `DEFAULT_TAB_TITLE` with no board title. */
export function tabTitle(boardTitle: string, review: number): string {
  const t = boardTitle.trim();
  if (t === "") return DEFAULT_TAB_TITLE;
  return review > 0 ? `(${review}) ${t}` : t;
}
