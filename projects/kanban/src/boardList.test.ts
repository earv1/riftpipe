import assert from "node:assert/strict";
import {
  addEntry,
  BOARD_LIST_KEY,
  type BoardEntry,
  boardFingerprint,
  bySlug,
  byTopic,
  emptyList,
  freeSlug,
  isBoardFingerprint,
  isValidBoardSlug,
  type KV,
  linkedBoard,
  loadList,
  MAX_BOARD_SLUG,
  migrateList,
  parseList,
  proposedSlug,
  removeEntry,
  saveList,
  setLast,
  slugifyBoardName,
  sortedEntries,
  updateEntry,
} from "./boardList.ts";

const T1 = "0".repeat(64);
const T2 = "1".repeat(64);
const T3 = "2".repeat(64);

function entry(overrides: Partial<BoardEntry> = {}): BoardEntry {
  return {
    slug: "alpha",
    topic: T1,
    link: "ticket://alpha",
    hosted: true,
    name: "Alpha",
    ...overrides,
  };
}

function mapKV(): KV & { removeItem(k: string): void } {
  const m = new Map<string, string>();
  return {
    getItem: (k) => m.get(k) ?? null,
    setItem: (k, v) => {
      m.set(k, v);
    },
    removeItem: (k) => {
      m.delete(k);
    },
  };
}

Deno.test("isValidBoardSlug", () => {
  assert.equal(isValidBoardSlug("a"), true);
  assert.equal(isValidBoardSlug("0"), true);
  assert.equal(isValidBoardSlug("client-x"), true);
  assert.equal(isValidBoardSlug("my-app2"), true);
  assert.equal(isValidBoardSlug("main"), true);
  assert.equal(isValidBoardSlug("all"), true);
  assert.equal(isValidBoardSlug("a".repeat(MAX_BOARD_SLUG)), true);

  assert.equal(isValidBoardSlug(""), false);
  assert.equal(isValidBoardSlug("-a"), false);
  assert.equal(isValidBoardSlug("a-"), false);
  assert.equal(isValidBoardSlug("Bad_"), false);
  assert.equal(isValidBoardSlug("A"), false);
  assert.equal(isValidBoardSlug("a/b"), false);
  assert.equal(isValidBoardSlug(".x"), false);
  assert.equal(isValidBoardSlug("a".repeat(MAX_BOARD_SLUG + 1)), false);
});

Deno.test("slugifyBoardName", () => {
  assert.equal(slugifyBoardName("Café & Tea!"), "cafe-tea");
  assert.equal(slugifyBoardName("  ---Hello World---  "), "hello-world");
  assert.equal(slugifyBoardName("riftpipe/kanban"), "riftpipe-kanban");
  assert.equal(slugifyBoardName("!!!"), "");
  assert.equal(slugifyBoardName("a".repeat(39) + "-b"), "a".repeat(39));
  assert.equal(slugifyBoardName("a".repeat(50)), "a".repeat(MAX_BOARD_SLUG));
});

Deno.test("emptyList", () => {
  assert.deepEqual(emptyList(), { version: 1, boards: [], last: null });
});

Deno.test("parseList", () => {
  assert.deepEqual(parseList(null), emptyList());
  assert.deepEqual(parseList("x"), emptyList());
  assert.deepEqual(parseList("[]"), emptyList());
  assert.deepEqual(parseList(JSON.stringify({ version: 2, boards: [], last: null })), emptyList());

  const valid = entry({ slug: "ok", topic: T1, link: "lnk" });
  const dupSlug = entry({ slug: "ok", topic: T2, link: "lnk2" });
  const dupTopic = entry({ slug: "other", topic: T1, link: "lnk3" });
  const badSlug = entry({ slug: "Bad_", topic: T2, link: "lnk" });
  const badTopic = entry({ slug: "bad-topic", topic: "abc", link: "lnk" });
  const emptyLink = entry({ slug: "no-link", topic: T2, link: "" });
  const second = entry({ slug: "second", topic: T3, link: "lnk4", hosted: false, name: null });

  const parsed = parseList(JSON.stringify({
    version: 1,
    boards: [valid, dupSlug, dupTopic, badSlug, badTopic, emptyLink, second],
    last: "gone",
  }));
  assert.deepEqual(parsed, { version: 1, boards: [valid, second], last: null });

  const withLast = parseList(JSON.stringify({
    version: 1,
    boards: [valid],
    last: "ok",
  }));
  assert.equal(withLast.last, "ok");
});

Deno.test("loadList", () => {
  const kv = mapKV();
  assert.deepEqual(loadList(kv), emptyList());
  kv.setItem(BOARD_LIST_KEY, "not-json");
  assert.deepEqual(loadList(kv), emptyList());
});

Deno.test("saveList", () => {
  const kv = mapKV();
  const list = setLast(addEntry(emptyList(), entry()), "alpha");
  saveList(kv, list);
  assert.deepEqual(loadList(kv), list);
});

Deno.test("bySlug", () => {
  const a = entry({ slug: "alpha", topic: T1 });
  const list = addEntry(emptyList(), a);
  assert.deepEqual(bySlug(list, "alpha"), a);
  assert.equal(bySlug(list, "missing"), null);
});

Deno.test("byTopic", () => {
  const a = entry({ slug: "alpha", topic: T1 });
  const list = addEntry(emptyList(), a);
  assert.deepEqual(byTopic(list, T1), a);
  assert.equal(byTopic(list, T2), null);
});

Deno.test("proposedSlug", () => {
  assert.equal(proposedSlug("?b=client-x", "abcdef123456"), "client-x");
  assert.equal(proposedSlug("?b=Bad_", "abcdef123456"), "board-abcdef12");
  assert.equal(proposedSlug("", "abcdef123456"), "board-abcdef12");
});

Deno.test("freeSlug", () => {
  let list = emptyList();
  assert.equal(freeSlug(list, "a"), "a");

  list = addEntry(list, entry({ slug: "a", topic: T1 }));
  list = addEntry(list, entry({ slug: "a-2", topic: T2 }));
  assert.equal(freeSlug(list, "a"), "a-3");

  const long40 = "x".repeat(40);
  const longList = addEntry(emptyList(), entry({ slug: long40, topic: T1 }));
  assert.equal(freeSlug(longList, long40), "x".repeat(38) + "-2");

  const trailingDashAfterCut = "y".repeat(37) + "-zz";
  const cutList = addEntry(emptyList(), entry({ slug: trailingDashAfterCut, topic: T1 }));
  assert.equal(freeSlug(cutList, trailingDashAfterCut), "y".repeat(37) + "-2");
});

Deno.test("addEntry", () => {
  const e1 = entry({ slug: "alpha", topic: T1 });
  const l0 = emptyList();
  const l1 = addEntry(l0, e1);
  assert.equal(l0.boards.length, 0);
  assert.deepEqual(l1.boards, [e1]);

  assert.throws(
    () => addEntry(l1, entry({ slug: "Bad_", topic: T2 })),
    (err: unknown) => err instanceof Error && err.message === "“Bad_” can't name a board",
  );
  assert.throws(
    () => addEntry(l1, entry({ slug: "alpha", topic: T2 })),
    (err: unknown) => err instanceof Error && err.message === "a board “alpha” is already on this device",
  );
  assert.throws(
    () => addEntry(l1, entry({ slug: "beta", topic: T1 })),
    (err: unknown) => err instanceof Error && err.message === "this board is already on this device as “alpha”",
  );
});

Deno.test("updateEntry", () => {
  const l1 = addEntry(emptyList(), entry({ slug: "alpha", topic: T1, name: "Alpha", hosted: true }));
  const l2 = updateEntry(l1, "alpha", { name: "Renamed", link: "new-link", hosted: false });
  assert.equal(l1.boards[0].name, "Alpha");
  assert.deepEqual(l2.boards[0], {
    slug: "alpha",
    topic: T1,
    link: "new-link",
    hosted: false,
    name: "Renamed",
  });
  assert.equal(updateEntry(l1, "unknown", { name: "X" }), l1);
});

Deno.test("removeEntry", () => {
  let list = addEntry(emptyList(), entry({ slug: "alpha", topic: T1 }));
  list = addEntry(list, entry({ slug: "beta", topic: T2 }));
  list = setLast(list, "alpha");

  const afterBeta = removeEntry(list, "beta");
  assert.equal(list.boards.length, 2);
  assert.equal(afterBeta.boards.length, 1);
  assert.equal(afterBeta.last, "alpha");

  const afterAlpha = removeEntry(afterBeta, "alpha");
  assert.equal(afterAlpha.boards.length, 0);
  assert.equal(afterAlpha.last, null);
});

Deno.test("setLast", () => {
  const l0 = emptyList();
  const l1 = setLast(l0, "alpha");
  assert.equal(l0.last, null);
  assert.equal(l1.last, "alpha");
});

Deno.test("sortedEntries", () => {
  let list = emptyList();
  list = addEntry(list, entry({ slug: "z-slug", topic: T1, name: "beta" }));
  list = addEntry(list, entry({ slug: "a-slug", topic: T2, name: "Beta" }));
  list = addEntry(list, entry({ slug: "aardvark", topic: T3, name: null }));

  const sorted = sortedEntries(list);
  assert.deepEqual(sorted.map((b) => b.slug), ["aardvark", "a-slug", "z-slug"]);
  assert.deepEqual(list.boards.map((b) => b.slug), ["z-slug", "a-slug", "aardvark"]);
});

Deno.test("migrateList", () => {
  const from = mapKV();
  const to = mapKV();
  const raw = JSON.stringify(setLast(addEntry(emptyList(), entry()), "alpha"));
  from.setItem(BOARD_LIST_KEY, raw);

  migrateList(from, to);
  assert.equal(to.getItem(BOARD_LIST_KEY), raw);
  assert.equal(from.getItem(BOARD_LIST_KEY), null);

  // Second call is a no-op even if `from` has another value.
  from.setItem(BOARD_LIST_KEY, "other");
  migrateList(from, to);
  assert.equal(to.getItem(BOARD_LIST_KEY), raw);
  assert.equal(from.getItem(BOARD_LIST_KEY), "other");

  // Mismatching read-back leaves `from` intact.
  const dropFrom = mapKV();
  dropFrom.setItem(BOARD_LIST_KEY, raw);
  const dropTo: KV = { getItem: () => null, setItem: () => {} };
  migrateList(dropFrom, dropTo);
  assert.equal(dropFrom.getItem(BOARD_LIST_KEY), raw);
});

Deno.test("boardFingerprint / isBoardFingerprint — the topic's first 8 hex", () => {
  assert.equal(boardFingerprint("0123456789abcdef".repeat(4)), "01234567");
  assert.equal(boardFingerprint(T2), "11111111");
  assert.equal(isBoardFingerprint("01234567"), true);
  for (const bad of ["", "0123456", "012345678", "0123456g", "0123456A", "e7c05b0d "]) {
    assert.equal(isBoardFingerprint(bad), false, bad);
  }
});

Deno.test("linkedBoard — the fingerprint wins over the slug; no fingerprint, the slug", () => {
  const l = {
    ...emptyList(),
    boards: [entry({ slug: "alpha", topic: T1 }), entry({ slug: "beta", topic: T2 }), entry({ slug: "my-board", topic: T3 })],
  };
  // No fp (an older link): by slug.
  assert.deepEqual(linkedBoard(l, "alpha", null), { kind: "matched", entry: l.boards[0] });
  assert.deepEqual(linkedBoard(l, "nope", null), { kind: "missing", clash: false });
  // Another device's slug for beta, or our slug for a different board: the fingerprint wins.
  for (const slug of ["elsewhere", "alpha", null]) {
    assert.deepEqual(linkedBoard(l, slug, "11111111"), { kind: "matched", entry: l.boards[1] });
  }
  assert.deepEqual(linkedBoard(l, "alpha", "33333333"), { kind: "missing", clash: true });
  assert.deepEqual(linkedBoard(l, "nope", "33333333"), { kind: "missing", clash: false });
});

Deno.test("linkedBoard — ambiguous fingerprint never chooses by slug or list order", () => {
  const twins = {
    ...emptyList(),
    boards: [entry({ slug: "x-one", topic: "abcdef01" + "0".repeat(56) }), entry({ slug: "x-two", topic: "abcdef01" + "1".repeat(56) })],
  };
  for (const slug of ["x-one", "x-two", "other"]) {
    assert.deepEqual(linkedBoard(twins, slug, "abcdef01"), { kind: "ambiguous", candidates: twins.boards });
  }
});
