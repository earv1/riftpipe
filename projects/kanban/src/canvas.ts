// The sketch canvas model: per-writer, append-only stroke logs.
//
// Each page load is one writer (`w<8hex>`) and owns exactly one file per card,
// `tickets/<id>/canvas/<writer>.md` at the live board's tree root — a header line plus one JSON
// record per line.
// `.md` makes it a text CRDT on every peer, so appends travel as small deltas, and
// because only its writer ever touches a file there is no read-modify-write race
// (the `events/<device>.jsonl` "one writer per file" pattern).
//
// Records: a stroke `s`, a hide `x` (erase = tombstone) and a restore `r`. Each
// carries a Lamport `t`; every peer sorts all writers' records by
// `(t, writer, seq)` and folds them in that order, so replay is deterministic.
//
// Semantics worth knowing:
// - Anyone may erase anyone's stroke; undo only reverts this page session's own actions.
// - Undoing an erase writes a restore stamped after everything seen, so it also overrides a
//   LATER erase of the same stroke by someone else that this page had already seen (the
//   newest mark wins, as for any two marks).
// - Lamport stamps are capped at `MAX_T`: a record claiming more is dropped, and a new record
//   never stamps past the cap — so one peer writing a huge `t` can't push every later stamp
//   past `Number.MAX_SAFE_INTEGER` and freeze the canvas (at the cap, order falls back to
//   writer id and sequence).
// Pure TypeScript: no I/O, no wasm.

export const CANVAS_W = 1600;
export const CANVAS_H = 1000;
export const HEADER = "# riftpipe sketch v1";
export const MAX_POINTS = 4000;
export const MAX_MARK_IDS = 500;
/** The largest Lamport stamp a record may carry (2^50). */
export const MAX_T = 2 ** 50;

/** A stroke: colour `c`, width `w`, flat integer points `p = [x0,y0,x1,y1,…]`. */
export type StrokeRec = { k: "s"; id: string; t: number; c: string; w: number; p: number[] };
/** Hide (`x`) or restore (`r`) the strokes named in `of`. */
export type MarkRec = { k: "x" | "r"; id: string; t: number; of: string[] };
export type CanvasRec = StrokeRec | MarkRec;
export type Stroke = Omit<StrokeRec, "k">;
/** One of this page's own actions, as the undo stack holds it. */
export type UndoAction = { kind: "stroke"; id: string } | { kind: "erase"; ids: string[] };

/** A card's canvas dir, relative to its board's root. `_project` names the board (the live one:
 *  a card's drawer only opens on the live board). */
export function canvasDir(_project: string, cardId: string): string {
  return `tickets/${cardId}/canvas`;
}

export function canvasPath(project: string, cardId: string, writer: string): string {
  return `${canvasDir(project, cardId)}/${writer}.md`;
}

export function isCanvasPath(p: string): boolean {
  return /^tickets\/[^/]+\/canvas\/[^/]+\.md$/.test(p);
}

/** The writer a canvas file belongs to: its file stem. */
export function writerOf(path: string): string {
  const name = path.slice(path.lastIndexOf("/") + 1);
  return name.endsWith(".md") ? name.slice(0, -3) : name;
}

export function newWriterId(): string {
  const b = new Uint8Array(4);
  crypto.getRandomValues(b);
  return "w" + [...b].map((x) => x.toString(16).padStart(2, "0")).join("");
}

function escapeRe(s: string): string {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

const isInt = (v: unknown): v is number => typeof v === "number" && Number.isSafeInteger(v);

function validPoints(p: unknown): p is number[] {
  if (!Array.isArray(p) || p.length % 2 !== 0 || p.length > 2 * MAX_POINTS) return false;
  for (let i = 0; i < p.length; i += 2) {
    const x = p[i], y = p[i + 1];
    if (!isInt(x) || !isInt(y) || x < 0 || x > CANVAS_W || y < 0 || y > CANVAS_H) return false;
  }
  return true;
}

/** Parse `writer`'s canvas file. Skips the header, blank and non-JSON lines, records
 * that fail validation or belong to another writer, and later duplicates of an id. */
export function parseCanvas(writer: string, text: string): CanvasRec[] {
  const idRe = new RegExp(`^${escapeRe(writer)}\\.\\d+$`);
  const seen = new Set<string>();
  const out: CanvasRec[] = [];
  for (const line of text.split("\n")) {
    const l = line.trim();
    if (!l || l === HEADER) continue;
    let v: Record<string, unknown>;
    try {
      v = JSON.parse(l);
    } catch {
      continue;
    }
    if (!v || typeof v !== "object") continue;
    const { k, id, t } = v;
    if (typeof id !== "string" || !idRe.test(id) || seen.has(id)) continue;
    if (!isInt(t) || t < 1 || t > MAX_T) continue;
    if (k === "s") {
      const { c, w, p } = v;
      if (typeof c !== "string" || !/^#[0-9a-fA-F]{6}$/.test(c)) continue;
      if (!isInt(w) || w < 1 || w > 64) continue;
      if (!validPoints(p)) continue;
      out.push({ k, id, t, c, w, p: [...p] });
    } else if (k === "x" || k === "r") {
      const { of } = v;
      if (!Array.isArray(of) || of.length > MAX_MARK_IDS || !of.every((s) => typeof s === "string")) continue;
      out.push({ k, id, t, of: [...of] });
    } else {
      continue;
    }
    seen.add(id);
  }
  return out;
}

/** The file text for `recs`: the header, then one fixed-key-order JSON line per record. */
export function serializeCanvas(recs: CanvasRec[]): string {
  let s = HEADER + "\n";
  for (const r of recs) {
    const o = r.k === "s"
      ? { k: r.k, id: r.id, t: r.t, c: r.c, w: r.w, p: r.p }
      : { k: r.k, id: r.id, t: r.t, of: r.of };
    s += JSON.stringify(o) + "\n";
  }
  return s;
}

/** The per-writer sequence number of a record id (`<writer>.<seq>`). */
export function seqOf(id: string): number {
  return Number(id.slice(id.lastIndexOf(".") + 1));
}

function writerOfId(id: string): string {
  return id.slice(0, id.lastIndexOf("."));
}

/** The total replay order: Lamport `t`, then writer id, then per-writer seq. */
export function compareRecs(a: CanvasRec, b: CanvasRec): number {
  if (a.t !== b.t) return a.t - b.t;
  const wa = writerOfId(a.id), wb = writerOfId(b.id);
  if (wa !== wb) return wa < wb ? -1 : 1;
  return seqOf(a.id) - seqOf(b.id);
}

/** The highest Lamport stamp in `recs` (0 if none). */
export function maxClock(recs: CanvasRec[]): number {
  let m = 0;
  for (const r of recs) if (r.t > m) m = r.t;
  return m;
}

/** Replay every writer's records in `compareRecs` order: a stroke appears (first
 * occurrence of an id wins); a mark hides (`x`) or restores (`r`) strokes already
 * seen. Returns the visible strokes in replay order. */
export function foldCanvas(recs: CanvasRec[]): Stroke[] {
  const sorted = [...recs].sort(compareRecs);
  const strokes = new Map<string, { s: Stroke; visible: boolean }>();
  for (const r of sorted) {
    if (r.k === "s") {
      if (!strokes.has(r.id)) strokes.set(r.id, { s: { id: r.id, t: r.t, c: r.c, w: r.w, p: r.p }, visible: true });
    } else {
      for (const id of r.of) {
        const e = strokes.get(id);
        if (e) e.visible = r.k === "r";
      }
    }
  }
  return [...strokes.values()].filter((e) => e.visible).map((e) => e.s);
}

/** Append `(x, y)` to flat points `p` unless it is within `minDist` of the last point
 * or `p` already holds `MAX_POINTS`. True if appended. */
function simplifyAppend(p: number[], x: number, y: number, minDist: number): boolean {
  if (p.length >= 2 * MAX_POINTS) return false;
  if (p.length >= 2) {
    const dx = x - p[p.length - 2], dy = y - p[p.length - 1];
    if (dx * dx + dy * dy < minDist * minDist) return false;
  }
  p.push(x, y);
  return true;
}

/** The stamp for a new record after seeing `clock`: one past it, capped at `MAX_T`. */
function nextStamp(clock: number): number {
  return Math.min(clock + 1, MAX_T);
}

/** This page's own log for one card: the only writer of its file. */
export class CanvasWriter {
  readonly writer: string;
  readonly recs: CanvasRec[];
  private seq: number;

  constructor(writer: string, recs: CanvasRec[] = []) {
    this.writer = writer;
    this.recs = [...recs];
    this.seq = recs.reduce((m, r) => Math.max(m, seqOf(r.id)), 0) + 1;
  }

  private nextId(): string {
    return `${this.writer}.${this.seq++}`;
  }

  /** Start a stroke at `(x, y)`, stamped past every record seen (`clock`). */
  begin(c: string, w: number, x: number, y: number, clock: number): StrokeRec {
    const s: StrokeRec = { k: "s", id: this.nextId(), t: nextStamp(clock), c, w, p: [x, y] };
    this.recs.push(s);
    return s;
  }

  /** Grow stroke `id`; false if the point was too close to the last, or the stroke is full. */
  extend(id: string, x: number, y: number): boolean {
    const s = this.recs.find((r): r is StrokeRec => r.k === "s" && r.id === id);
    return s ? simplifyAppend(s.p, x, y, 2) : false;
  }

  /** Hide (`x`) or restore (`r`) `ids`, stamped past `clock`. */
  mark(k: "x" | "r", ids: string[], clock: number): MarkRec {
    const m: MarkRec = { k, id: this.nextId(), t: nextStamp(clock), of: ids.slice(0, MAX_MARK_IDS) };
    this.recs.push(m);
    return m;
  }

  text(): string {
    return serializeCanvas(this.recs);
  }
}

/** The mark that undoes `a`: a stroke is hidden, an erase restored. */
export function undoMark(a: UndoAction): { k: "x" | "r"; of: string[] } {
  return a.kind === "stroke" ? { k: "x", of: [a.id] } : { k: "r", of: a.ids };
}

function segDist2(px: number, py: number, ax: number, ay: number, bx: number, by: number): number {
  const dx = bx - ax, dy = by - ay;
  const len2 = dx * dx + dy * dy;
  const u = len2 === 0 ? 0 : Math.max(0, Math.min(1, ((px - ax) * dx + (py - ay) * dy) / len2));
  const cx = ax + u * dx - px, cy = ay + u * dy - py;
  return cx * cx + cy * cy;
}

/** Whether `(x, y)` with radius `r` touches stroke `s` (a single point is a dot). */
export function hitStroke(s: Stroke, x: number, y: number, r: number): boolean {
  const reach = r + s.w / 2;
  const p = s.p;
  if (p.length === 2) return segDist2(x, y, p[0], p[1], p[0], p[1]) <= reach * reach;
  for (let i = 0; i + 3 < p.length; i += 2) {
    if (segDist2(x, y, p[i], p[i + 1], p[i + 2], p[i + 3]) <= reach * reach) return true;
  }
  return false;
}

/** A pointer offset inside an element of client size `clientW × clientH`, as rounded,
 * clamped logical canvas coordinates. */
export function toLogical(offX: number, offY: number, clientW: number, clientH: number): [number, number] {
  const x = Math.round((offX / (clientW || 1)) * CANVAS_W);
  const y = Math.round((offY / (clientH || 1)) * CANVAS_H);
  return [Math.max(0, Math.min(CANVAS_W, x)), Math.max(0, Math.min(CANVAS_H, y))];
}
