import assert from "node:assert/strict";
import {
  CANVAS_H,
  CANVAS_W,
  type CanvasRec,
  CanvasWriter,
  foldCanvas,
  HEADER,
  hitStroke,
  canvasPath,
  isCanvasPath,
  maxClock,
  MAX_T,
  newWriterId,
  parseCanvas,
  serializeCanvas,
  toLogical,
  type UndoAction,
  undoMark,
  writerOf,
} from "./canvas.ts";

const ids = (recs: CanvasRec[]) => foldCanvas(recs).map((s) => s.id);

/** A seeded PRNG (mulberry32) for reproducible shuffles. */
function rng(seed: number) {
  return () => {
    seed |= 0;
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function shuffle<T>(xs: T[], r: () => number): T[] {
  const a = [...xs];
  for (let i = a.length - 1; i > 0; i--) {
    const j = Math.floor(r() * (i + 1));
    [a[i], a[j]] = [a[j], a[i]];
  }
  return a;
}

Deno.test("fold is identical for every permutation of three writers' records", () => {
  const a = new CanvasWriter("waaaaaaaa");
  const b = new CanvasWriter("wbbbbbbbb");
  const c = new CanvasWriter("wcccccccc");
  const all = () => [...a.recs, ...b.recs, ...c.recs];
  const sa = a.begin("#ff0000", 4, 10, 10, maxClock(all()));
  const sb = b.begin("#00ff00", 4, 20, 20, 0); // concurrent with A's (same t)
  const sc = c.begin("#0000ff", 4, 30, 30, maxClock(all()));
  b.mark("x", [sa.id], maxClock(all())); // B erases A's stroke
  c.mark("x", [sb.id], 1); // C hides B's stroke concurrently-ish (low clock)
  a.mark("r", [sa.id], maxClock(all())); // A restores its stroke after the erase
  const expected = ids(all());
  assert.deepEqual(expected, [sa.id, sc.id]);
  const r = rng(7);
  for (let i = 0; i < 50; i++) {
    // Per-file order is preserved within a writer's file, but files arrive in any order
    // and the fold must not care about record order at all.
    assert.deepEqual(ids(shuffle(all(), r)), expected);
  }
});

Deno.test("erase then restore across writers resolves by Lamport order", () => {
  const a = new CanvasWriter("waaaaaaaa");
  const b = new CanvasWriter("wbbbbbbbb");
  const s = a.begin("#000000", 2, 5, 5, 0); // t=1
  const erase = b.mark("x", [s.id], 1); // t=2
  assert.deepEqual(ids([...a.recs, ...b.recs]), []);
  a.mark("r", [s.id], erase.t); // t=3: after the erase, so it wins
  assert.deepEqual(ids([...a.recs, ...b.recs]), [s.id]);
  // A restore stamped BEFORE the erase (it hadn't seen it) loses.
  const c = new CanvasWriter("wcccccccc");
  c.mark("r", [s.id], 1); // t=2, writer c > b, so it sorts after B's erase…
  const d = new CanvasWriter("w00000000");
  d.mark("x", [s.id], 1); // …and d's t=2 erase sorts before both
  assert.deepEqual(ids([...a.recs.slice(0, 1), ...b.recs, ...c.recs, ...d.recs]), [s.id]);
  assert.deepEqual(ids([...a.recs.slice(0, 1), ...d.recs]), []);
});

Deno.test("undo of own stroke hides it, undo of erase restores", () => {
  const me = new CanvasWriter("w12345678");
  const other = new CanvasWriter("wabcdef01");
  const all = () => [...me.recs, ...other.recs];
  const theirs = other.begin("#00ff00", 3, 100, 100, 0);
  const mine = me.begin("#ff0000", 3, 200, 200, maxClock(all()));
  const undo: UndoAction[] = [{ kind: "stroke", id: mine.id }];
  me.mark("x", [theirs.id], maxClock(all()));
  undo.push({ kind: "erase", ids: [theirs.id] });
  assert.deepEqual(ids(all()), [mine.id]);
  let u = undoMark(undo.pop()!);
  assert.deepEqual(u, { k: "r", of: [theirs.id] });
  me.mark(u.k, u.of, maxClock(all()));
  assert.deepEqual(ids(all()), [theirs.id, mine.id]);
  u = undoMark(undo.pop()!);
  assert.deepEqual(u, { k: "x", of: [mine.id] });
  me.mark(u.k, u.of, maxClock(all()));
  assert.deepEqual(ids(all()), [theirs.id]);
});

Deno.test("serialize/parse round-trips and drops junk, foreign-writer and duplicate lines", () => {
  const w = new CanvasWriter("w0000beef");
  const s = w.begin("#1e88e5", 4, 0, 0, 0);
  w.extend(s.id, 1600, 1000);
  w.mark("x", [s.id], 5);
  const text = w.text();
  assert.ok(text.startsWith(HEADER + "\n"));
  assert.equal(text.split("\n")[1], `{"k":"s","id":"w0000beef.1","t":1,"c":"#1e88e5","w":4,"p":[0,0,1600,1000]}`);
  assert.deepEqual(parseCanvas("w0000beef", text), w.recs);
  assert.equal(serializeCanvas(parseCanvas("w0000beef", text)), text);

  const junk = [
    text.trimEnd(),
    "",
    "not json",
    "[1,2]",
    `{"k":"s","id":"wother000.1","t":1,"c":"#000000","w":1,"p":[0,0]}`, // another writer
    `{"k":"s","id":"w0000beef.1","t":9,"c":"#000000","w":1,"p":[0,0]}`, // duplicate id
    `{"k":"s","id":"w0000beef.3","t":0,"c":"#000000","w":1,"p":[0,0]}`, // t < 1
    `{"k":"s","id":"w0000beef.4","t":1,"c":"red","w":1,"p":[0,0]}`, // colour
    `{"k":"s","id":"w0000beef.5","t":1,"c":"#000000","w":65,"p":[0,0]}`, // width
    `{"k":"s","id":"w0000beef.6","t":1,"c":"#000000","w":1,"p":[0]}`, // odd points
    `{"k":"s","id":"w0000beef.7","t":1,"c":"#000000","w":1,"p":[1601,0]}`, // off canvas
    `{"k":"s","id":"w0000beef.8","t":1.5,"c":"#000000","w":1,"p":[0,0]}`, // non-integer t
    `{"k":"x","id":"w0000beef.9","t":1,"of":[1]}`, // non-string id in of
    `{"k":"q","id":"w0000beef.10","t":1,"of":[]}`, // unknown kind
    `{"k":"r","id":"w0000beef.11","t":7,"of":["w0000beef.1"]}`, // valid
  ].join("\n");
  const parsed = parseCanvas("w0000beef", junk);
  assert.deepEqual(parsed.map((r) => r.id), ["w0000beef.1", "w0000beef.2", "w0000beef.11"]);
});

Deno.test("a growing in-progress line re-parses to the same id with more points", () => {
  const w = new CanvasWriter("wfeedf00d");
  const s = w.begin("#000000", 2, 10, 10, 0);
  const early = parseCanvas(w.writer, w.text());
  assert.ok(!w.extend(s.id, 11, 10), "a point within 2 of the last is skipped");
  assert.ok(w.extend(s.id, 20, 10));
  assert.ok(w.extend(s.id, 30, 12));
  const later = parseCanvas(w.writer, w.text());
  assert.equal(early.length, 1);
  assert.equal(later.length, 1);
  assert.equal(later[0].id, early[0].id);
  assert.deepEqual((later[0] as { p: number[] }).p, [10, 10, 20, 10, 30, 12]);
  // A writer resumed from its own file continues the sequence.
  const resumed = new CanvasWriter(w.writer, later);
  assert.equal(resumed.begin("#000000", 2, 0, 0, 0).id, `${w.writer}.2`);
});

Deno.test("Lamport: a stroke begun after seeing t=9 gets t=10", () => {
  const other = new CanvasWriter("w11111111");
  other.mark("x", [], 8); // t=9
  const me = new CanvasWriter("w22222222");
  const s = me.begin("#000000", 1, 0, 0, maxClock(other.recs));
  assert.equal(s.t, 10);
});

Deno.test("hitStroke", () => {
  const line = { id: "w.1", t: 1, c: "#000000", w: 4, p: [0, 0, 100, 0] };
  assert.ok(hitStroke(line, 50, 10, 8)); // 10 <= 8 + 2
  assert.ok(!hitStroke(line, 50, 11, 8));
  assert.ok(hitStroke(line, 105, 0, 4)); // past the end, within reach
  assert.ok(!hitStroke(line, 120, 0, 4));
  const dot = { id: "w.2", t: 1, c: "#000000", w: 10, p: [500, 500] };
  assert.ok(hitStroke(dot, 510, 500, 5));
  assert.ok(!hitStroke(dot, 511, 500, 5));
});

Deno.test("paths, writer ids and logical coordinates", () => {
  assert.ok(isCanvasPath("alpha/tickets/tk_1/canvas/w0123abcd.md"));
  assert.ok(!isCanvasPath("alpha/tickets/tk_1/canvas/sub/w.md"));
  assert.ok(!isCanvasPath("alpha/tickets/tk_1/card.md"));
  assert.ok(!isCanvasPath("tickets/tk_1/canvas/w.md"));
  assert.ok(!isCanvasPath("a/b/tickets/tk_1/canvas/w.md"));
  assert.equal(canvasPath("alpha", "tk_1", "w1"), "alpha/tickets/tk_1/canvas/w1.md");
  assert.equal(writerOf("alpha/tickets/tk_1/canvas/w0123abcd.md"), "w0123abcd");
  assert.match(newWriterId(), /^w[0-9a-f]{8}$/);
  assert.deepEqual(toLogical(400, 250, 800, 500), [800, 500]);
  assert.deepEqual(toLogical(-5, 900, 800, 500), [0, CANVAS_H]);
  assert.deepEqual(toLogical(801, 0, 800, 500), [CANVAS_W, 0]);
});

Deno.test("a huge Lamport stamp can't freeze the canvas", () => {
  const evil = `{"k":"s","id":"wbad00000.1","t":${MAX_T + 1},"c":"#000000","w":1,"p":[0,0]}`;
  assert.deepEqual(parseCanvas("wbad00000", evil), [], "a stamp past the cap is dropped");
  const capped = parseCanvas("wbad00000", `{"k":"s","id":"wbad00000.1","t":${MAX_T},"c":"#000000","w":1,"p":[0,0]}`);
  assert.equal(capped.length, 1);
  const me = new CanvasWriter("w00000001");
  const s = me.begin("#000000", 1, 5, 5, maxClock(capped));
  assert.equal(s.t, MAX_T, "never stamps past the cap");
  assert.equal(parseCanvas(me.writer, me.text()).length, 1, "and still parses");
  assert.deepEqual(foldCanvas([...capped, ...me.recs]).map((x) => x.id), ["w00000001.1", "wbad00000.1"]);
});
