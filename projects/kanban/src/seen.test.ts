import assert from "node:assert/strict";
import { isChanged, lastChangeByOthers, loadSeen, markSeen, parseSeen, readSeen, reviewCount, tabTitle, type SeenState } from "./seen.ts";

const kv = () => {
  const m = new Map<string, string>();
  return { m, getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => void m.set(k, v) };
};

Deno.test("parseSeen — null for absent, junk, or a since that isn't a date; non-string card entries dropped", () => {
  assert.equal(parseSeen(null), null);
  assert.equal(parseSeen("x"), null);
  assert.equal(parseSeen("{}"), null);
  assert.equal(parseSeen('{"since":"nope","cards":{}}'), null);
  assert.deepEqual(
    parseSeen('{"since":"2026-12-01T00:00:00.000Z","cards":{"a":"2026-12-02T00:00:00.000Z","b":5}}'),
    { since: "2026-12-01T00:00:00.000Z", cards: { a: "2026-12-02T00:00:00.000Z" } },
  );
});

Deno.test("loadSeen — a first visit starts at now and stores it; a second returns what is stored", () => {
  const s = kv();
  const T0 = "2026-12-01T00:00:00.000Z";
  const T1 = "2026-12-02T00:00:00.000Z";
  const first = loadSeen(s, "topic1", T0);
  assert.deepEqual(first, { since: T0, cards: {} });
  assert.equal(s.m.get("riftboard:seen:topic1"), JSON.stringify({ since: T0, cards: {} }));
  const second = loadSeen(s, "topic1", T1);
  assert.equal(second.since, T0);
});

Deno.test("loadSeen — a storage that throws gives a fresh state", () => {
  const T0 = "2026-12-01T00:00:00.000Z";
  const throwing = {
    getItem: () => { throw new Error("no storage"); },
    setItem: () => { throw new Error("no storage"); },
  };
  assert.deepEqual(loadSeen(throwing, "topic1", T0), { since: T0, cards: {} });
});

Deno.test("readSeen — what is stored, else null without storing anything", () => {
  const s = kv();
  assert.equal(readSeen(s, "topic1"), null);
  assert.equal(s.m.size, 0);
  s.m.set("riftboard:seen:topic1", JSON.stringify({ since: "2026-12-01T00:00:00.000Z", cards: { a: "2026-12-02T00:00:00.000Z" } }));
  assert.deepEqual(readSeen(s, "topic1"), { since: "2026-12-01T00:00:00.000Z", cards: { a: "2026-12-02T00:00:00.000Z" } });
  assert.equal(readSeen({ getItem: () => { throw new Error("no storage"); } }, "topic1"), null);
});

Deno.test("isChanged — after since / after the card's seen time; never without a last change", () => {
  const s: SeenState = { since: "2026-12-01T10:00:00.000Z", cards: { a: "2026-12-01T12:00:00.000Z" } };
  assert.equal(isChanged(s, "b", "2026-12-01T09:00:00.000Z"), false);
  assert.equal(isChanged(s, "b", "2026-12-01T11:00:00.000Z"), true);
  assert.equal(isChanged(s, "a", "2026-12-01T11:00:00.000Z"), false);
  assert.equal(isChanged(s, "a", "2026-12-01T13:00:00.000Z"), true);
  assert.equal(isChanged(s, "a", undefined), false);
  assert.equal(isChanged(s, "a", "junk"), false);
});

Deno.test("markSeen — now, or the last change when it is later; drops ids not kept", () => {
  const S = "2026-12-01T09:00:00.000Z";
  const X = "2026-12-01T08:00:00.000Z";
  const s: SeenState = { since: S, cards: { a: X, gone: X } };
  const withEarlierChange = markSeen(s, "b", "2026-12-01T12:00:00.000Z", "2026-12-01T11:00:00.000Z", new Set(["a"]));
  assert.deepEqual(withEarlierChange, { since: S, cards: { a: X, b: "2026-12-01T12:00:00.000Z" } });
  const withLaterChange = markSeen(s, "b", "2026-12-01T12:00:00.000Z", "2026-12-01T13:00:00.000Z", new Set(["a"]));
  assert.equal(withLaterChange.cards.b, "2026-12-01T13:00:00.000Z");
  assert.deepEqual(s, { since: S, cards: { a: X, gone: X } });
});

Deno.test("lastChangeByOthers — newest card event per card, skipping this device and non-card events", () => {
  const evs = [
    { ts: "2026-12-01T10:00:00.000Z", device: "me", kind: "card.edit", id: "a" },
    { ts: "2026-12-01T09:00:00.000Z", device: "peer", kind: "card.create", id: "a" },
    { ts: "2026-12-01T09:00:00Z", device: "peer", kind: "card.edit", id: "a" },
    { ts: "2026-12-01T11:00:00.000Z", device: "peer", kind: "comment.add", id: "b" },
    { ts: "2026-12-01T12:00:00.000Z", device: "peer", kind: "board.rename" },
    { ts: "junk", device: "peer", kind: "card.edit", id: "c" },
  ];
  assert.deepEqual(
    lastChangeByOthers(evs, "me"),
    new Map([["a", "2026-12-01T09:00:00.000Z"], ["b", "2026-12-01T11:00:00.000Z"]]),
  );
});

Deno.test("reviewCount and tabTitle", () => {
  assert.equal(reviewCount([{ column: "Review" }, { column: " review " }, { column: "Doing" }]), 2);
  assert.equal(tabTitle("riftpipe", 3), "(3) riftpipe");
  assert.equal(tabTitle("riftpipe", 0), "riftpipe");
  assert.equal(tabTitle("", 2), "riftpipe kanban");
});
