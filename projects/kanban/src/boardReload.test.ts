import assert from "node:assert/strict";
import { boardReload, type BoardReloadSource } from "./boardReload.ts";
import { boardColumnsReady, cardsToReread, createBoard, type LoadedBoard } from "./boardCore.ts";
import { subdirFs } from "./boardFs.ts";
import { memFs } from "./memFs.ts";

const settle = () => new Promise((r) => setTimeout(r, 0));

/** A source over board `alpha` in memory, read the way the app reads it (`loadBoard`, then
 *  `cardsToReread` + `patchBoard`), recording each reload's kind and what it painted. `hold`, when
 *  set, runs inside the next read before it returns: a change landing mid-reload. */
function boardSource() {
  const fs = memFs();
  const b = createBoard({ fsOf: (p) => subdirFs(fs, p), boardId: () => "b1", logEvent: async () => {} });
  const log: string[] = [];
  const painted: LoadedBoard[] = [];
  let scope: [string] | null = ["alpha"];
  let hold: (() => Promise<void>) | null = null;
  const during = async () => {
    const h = hold;
    hold = null;
    if (h) await h();
  };
  const src: BoardReloadSource<[string], LoadedBoard> = {
    scope: () => scope,
    load: async ([p]) => {
      log.push("full");
      const l = await b.loadBoard(p);
      await during();
      return l;
    },
    patch: async ([p], loaded, paths) => {
      const ids = cardsToReread(loaded, paths);
      if (ids === null) return null;
      log.push(`patch ${[...ids].join(",")}`);
      const l = await b.patchBoard(p, loaded, ids);
      await during();
      return l;
    },
    paint: async (_, l) => {
      painted.push(l);
    },
    failed: () => log.push("failed"),
  };
  const titles = () => painted.at(-1)!.board.cards.map((c) => c.title).sort();
  return {
    fs, b, log, painted, titles,
    reload: boardReload(src),
    setScope: (s: [string] | null) => (scope = s),
    hold: (f: () => Promise<void>) => (hold = f),
  };
}

/** Card `id`'s card.md, board-relative (what the app's `watch` hears). */
const cardMd = (id: string) => `tickets/${id}/card.md`;

Deno.test("boardReload — the first reload is full; a change after it rereads only that card", async () => {
  const s = boardSource();
  await s.b.initBoard("alpha", "Alpha");
  const a = await s.b.addCard("alpha", "Todo", "a");
  await s.b.addCard("alpha", "Todo", "b");
  await s.reload.full();
  await s.fs.write(`alpha/${cardMd(a.id)}`, "# a2\n");
  await s.reload.changed(cardMd(a.id));
  assert.deepEqual(s.log, ["full", `patch ${a.id}`]);
  assert.deepEqual(s.titles(), ["a2", "b"]);
  assert.equal(s.reload.passes(), 2);
});

Deno.test("boardReload — a change landing mid-reload is patched in by the one reload after it", async () => {
  const s = boardSource();
  await s.b.initBoard("alpha", "Alpha");
  const a = await s.b.addCard("alpha", "Todo", "a");
  const b = await s.b.addCard("alpha", "Todo", "b");
  // During the first (full) reload, after it read the cards: a's file changes and a new card lands.
  let c = "";
  s.hold(async () => {
    await s.fs.write(`alpha/${cardMd(a.id)}`, "# a2\n");
    void s.reload.changed(cardMd(a.id));
    c = (await s.b.addCard("alpha", "Doing", "c")).id;
    void s.reload.changed(cardMd(c));
    void s.reload.changed(`tickets/${c}/row.toml`);
  });
  await s.reload.full();
  assert.deepEqual(s.titles(), ["a", "b"], "the full reload painted what it read");
  await settle();
  assert.deepEqual(s.log, ["full", `patch ${a.id},${c}`], "one more reload, for every change that landed");
  assert.deepEqual(s.titles(), ["a2", "b", "c"]);

  // During a patch: b moves to Done; the patch paints, the next one moves it.
  s.hold(async () => {
    await s.b.moveCard("alpha", b.id, "Done");
    void s.reload.changed(`tickets/${b.id}/row.toml`);
  });
  await s.fs.write(`alpha/${cardMd(a.id)}`, "# a3\n");
  await s.reload.changed(cardMd(a.id));
  await settle();
  assert.deepEqual(s.log.slice(2), [`patch ${a.id}`, `patch ${b.id}`]);
  assert.deepEqual(s.titles(), ["a3", "b", "c"]);
  assert.equal(s.painted.at(-1)!.board.cards.find((x) => x.id === b.id)!.column, "Done");
  const byId = (l: LoadedBoard) => [...l.board.cards].sort((x, y) => x.id.localeCompare(y.id));
  assert.deepEqual(byId(s.painted.at(-1)!), byId(await s.b.loadBoard("alpha")), "the cards a full reload reads");
});

Deno.test("boardReload — a delete between reloads drops the card; a delete mid-reload drops it the reload after", async () => {
  const s = boardSource();
  await s.b.initBoard("alpha", "Alpha");
  const a = await s.b.addCard("alpha", "Todo", "a");
  const b = await s.b.addCard("alpha", "Todo", "b");
  await s.reload.full();
  await s.b.deleteCard("alpha", a.id);
  await s.reload.changed(cardMd(a.id));
  assert.deepEqual(s.titles(), ["b"]);
  s.hold(async () => {
    await s.b.deleteCard("alpha", b.id);
    void s.reload.changed(cardMd(b.id));
    void s.reload.changed(`tickets/${b.id}/row.toml`);
  });
  await s.reload.changed(`tickets/${a.id}/row.toml`);
  assert.deepEqual(s.titles(), ["b"]);
  await settle();
  assert.deepEqual(s.titles(), []);
  assert.deepEqual(s.log, ["full", `patch ${a.id}`, `patch ${a.id}`, `patch ${b.id}`]);
});

Deno.test("boardReload — full reload for paths a patch can't cover, after full(), and after a failed reload", async () => {
  const s = boardSource();
  await s.b.initBoard("alpha", "Alpha");
  const a = await s.b.addCard("alpha", "Todo", "a");
  await s.reload.full();
  await s.b.renameBoard("alpha", "Alpha 2");
  await s.reload.changed("board.md");
  assert.equal(s.painted.at(-1)!.board.title, "Alpha 2");
  await s.reload.changed(cardMd(a.id));
  await s.reload.full();
  assert.deepEqual(s.log, ["full", "full", `patch ${a.id}`, "full"]);

  const read = s.fs.read;
  s.fs.read = () => Promise.reject(new Error("storage gone"));
  await s.reload.changed(cardMd(a.id));
  s.fs.read = read;
  await s.reload.changed(cardMd(a.id));
  assert.deepEqual(s.log.slice(4), [`patch ${a.id}`, "failed", "full"]);
});

Deno.test("boardReload — a scope change mid-reload: not painted, and the next reload is full for the new scope", async () => {
  const s = boardSource();
  await s.b.initBoard("alpha", "Alpha");
  await s.b.initBoard("beta", "Beta");
  const a = await s.b.addCard("alpha", "Todo", "a");
  await s.b.addCard("beta", "Todo", "x");
  await s.reload.full();
  s.hold(async () => {
    s.setScope(["beta"]);
  });
  await s.reload.changed(cardMd(a.id));
  assert.deepEqual(s.log, ["full", `patch ${a.id}`, "full"]);
  assert.equal(s.painted.length, 2, "the stale patch didn't paint");
  assert.deepEqual(s.titles(), ["x"]);
});

Deno.test("boardReload — nothing is read while there's no scope (no live board)", async () => {
  const s = boardSource();
  s.setScope(null);
  await s.reload.changed("tickets/tk_1/card.md");
  await s.reload.full();
  assert.deepEqual(s.log, []);
  assert.equal(s.reload.passes(), 0);
  s.setScope(["alpha"]);
  await s.reload.changed("tickets/tk_1/card.md");
  assert.deepEqual(s.log, ["full"]);
});

Deno.test("boardColumnsReady — a join needs its own board.md or a load after catching up", () => {
  const initial = { topic: "alpha", hasBoardMd: false, caughtUp: false };
  assert.equal(boardColumnsReady(initial, "alpha", false), false);
  assert.equal(boardColumnsReady({ ...initial, hasBoardMd: true }, "alpha", false), true);
  assert.equal(boardColumnsReady({ ...initial, caughtUp: true }, "alpha", false), true);
  assert.equal(boardColumnsReady({ ...initial, hasBoardMd: true, caughtUp: true }, "beta", false), false);
  assert.equal(boardColumnsReady(initial, "alpha", true), true);
  assert.equal(boardColumnsReady(null, "alpha", true), false);
});

Deno.test("boardReload — an incoming card paints before board.md and survives the real columns arriving", async () => {
  const s = boardSource();
  await s.reload.full();
  assert.equal(s.painted.at(-1)!.board.hasBoardMd, false);
  const id = "tk_incoming";
  await s.fs.write(`alpha/${cardMd(id)}`, "# incoming\n");
  await s.reload.changed(cardMd(id));
  assert.deepEqual(s.titles(), ["incoming"]);
  assert.equal(s.painted.at(-1)!.board.hasBoardMd, false);

  await s.fs.write("alpha/board.md", "# Alpha\n\n- Backlog\n- Done\n");
  assert.equal(cardsToReread(s.painted.at(-1)!, [cardMd(id), "board.md"]), null);
  await s.reload.changed("board.md");
  const { columns, hasBoardMd, cards } = s.painted.at(-1)!.board;
  assert.deepEqual(s.log, ["full", `patch ${id}`, "full"]);
  assert.deepEqual(columns, ["Backlog", "Done"]);
  assert.equal(hasBoardMd, true);
  assert.equal(cards[0].column, "Backlog");
  assert.deepEqual(s.titles(), ["incoming"]);

  await s.fs.write(`alpha/${cardMd(id)}`, "# changed\n");
  await s.reload.changed(cardMd(id));
  assert.equal(s.log.at(-1), `patch ${id}`);
  assert.equal(s.painted.at(-1)!.board.hasBoardMd, true);
  assert.deepEqual(s.titles(), ["changed"]);
});
