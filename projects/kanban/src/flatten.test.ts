import assert from "node:assert/strict";
import { flattenProject } from "./flatten.ts";
import { memFs } from "./memFs.ts";

Deno.test("flattenProject — moves cards, comments, attachments, board.md; leaves votes.wal; logs board.flatten", async () => {
  const fs = memFs({
    "alpha/board.md": "# Alpha\n\n- Todo\n- Done\n",
    "alpha/tickets/tk_00000001/card.md": "# Card 1\n\nBody\n",
    "alpha/tickets/tk_00000001/row.toml": 'column = "Todo"\nposition = 1\ndone = false\n',
    "alpha/tickets/tk_00000001/comments/2026-01-01T00-00-00Z__a.md": "hi",
    "alpha/tickets/tk_00000002/card.md": "# Card 2\n",
    "alpha/tickets/tk_00000002/row.toml": 'column = "Done"\nposition = 1\ndone = true\n',
    "alpha/votes.wal": "vote-data\n",
    "alpha/migrated-from-root.toml": 'votes = "2026-01-01"\n',
  });
  const png = new Uint8Array([0x89, 0x50, 0x4e, 0x47]);
  await fs.writeBytes("alpha/tickets/tk_00000001/attachments/shot.png", png);

  const events: { kind: string; data: Record<string, unknown>; project: string }[] = [];
  const res = await flattenProject(fs, "alpha", async (kind, data, project) => {
    events.push({ kind, data, project });
  });

  assert.equal(res.cards, 2);
  assert.equal(res.files, 7);
  assert.deepEqual(res.kept, []);
  assert.equal(res.votesLeft, true);

  assert.equal(await fs.read("board.md"), "# Alpha\n\n- Todo\n- Done\n");
  assert.equal(await fs.read("tickets/tk_00000001/card.md"), "# Card 1\n\nBody\n");
  assert.equal(await fs.read("tickets/tk_00000001/comments/2026-01-01T00-00-00Z__a.md"), "hi");
  assert.deepEqual(await fs.readBytes("tickets/tk_00000001/attachments/shot.png"), png);
  assert.equal(await fs.read("tickets/tk_00000002/card.md"), "# Card 2\n");
  assert.deepEqual(await fs.list("alpha"), ["votes.wal"]);
  assert.equal(await fs.read("migrated-from-root.toml"), null);
  assert.deepEqual(events, [{ kind: "board.flatten", data: { from: "alpha", cards: 2 }, project: "" }]);
});

Deno.test("flattenProject — existing root ticket card.md is kept and listed; remaining files copy and source is removed", async () => {
  const fs = memFs({
    "board.md": "# Old Root\n",
    "tickets/tk_00000001/card.md": "# Existing root card\n",
    "alpha/board.md": "# Alpha\n",
    "alpha/tickets/tk_00000001/card.md": "# Stale alpha card\n",
    "alpha/tickets/tk_00000001/row.toml": 'column = "Todo"\n',
  });

  const res = await flattenProject(fs, "alpha", async () => {});
  assert.equal(res.cards, 0);
  assert.deepEqual(res.kept, ["tickets/tk_00000001/card.md"]);
  assert.equal(res.votesLeft, false);
  assert.equal(await fs.read("tickets/tk_00000001/card.md"), "# Existing root card\n");
  assert.equal(await fs.read("tickets/tk_00000001/row.toml"), 'column = "Todo"\n');
  assert.deepEqual(await fs.list("alpha"), []);
});

Deno.test("flattenProject — existing root board.md is overwritten", async () => {
  const fs = memFs({
    "board.md": "# Old Root\n",
    "alpha/board.md": "# Alpha\n",
  });

  const res = await flattenProject(fs, "alpha", async () => {});
  assert.equal(res.cards, 0);
  assert.equal(res.files, 1);
  assert.deepEqual(res.kept, []);
  assert.equal(await fs.read("board.md"), "# Alpha\n");
  assert.equal(await fs.read("alpha/board.md"), null);
});

Deno.test("flattenProject — conflicting events/d1.jsonl lands as events/d1.from-<slug>.jsonl", async () => {
  const fs = memFs({
    "events/d1.jsonl": '{"kind":"old"}\n',
    "alpha/board.md": "# Alpha\n",
    "alpha/events/d1.jsonl": '{"kind":"alpha"}\n',
    "alpha/events/d2.jsonl": '{"kind":"alpha2"}\n',
  });

  const res = await flattenProject(fs, "alpha", async () => {});
  assert.equal(res.files, 3);
  assert.deepEqual(res.kept, []);
  assert.equal(await fs.read("events/d1.jsonl"), '{"kind":"old"}\n');
  assert.equal(await fs.read("events/d1.from-alpha.jsonl"), '{"kind":"alpha"}\n');
  assert.equal(await fs.read("events/d2.jsonl"), '{"kind":"alpha2"}\n');
  assert.deepEqual(await fs.list("alpha"), []);
});

Deno.test("flattenProject — unknown slug throws", async () => {
  const fs = memFs({});
  await assert.rejects(
    () => flattenProject(fs, "nope", async () => {}),
    /no project “nope” in this tree/,
  );
});

Deno.test("flattenProject — failed copy keeps ticket dir untouched in <slug>/; re-run finishes all files at root", async () => {
  const base = memFs({
    "alpha/board.md": "# Alpha\n",
    "alpha/tickets/tk_00000001/card.md": "# Card 1\n",
    "alpha/tickets/tk_00000001/row.toml": 'column = "Todo"\n',
    "alpha/tickets/tk_00000001/comments/c1.md": "hello",
  });
  let failRow = true;
  const fs = {
    ...base,
    readBytes: async (p: string) =>
      failRow && p === "alpha/tickets/tk_00000001/row.toml" ? null : await base.readBytes(p),
  };

  const res1 = await flattenProject(fs, "alpha", async () => {});
  assert.equal(res1.skipped, 1);
  assert.equal(res1.cards, 1);
  // Whole ticket dir in alpha/ is untouched (including card.md and comment)
  assert.equal(await base.read("alpha/tickets/tk_00000001/card.md"), "# Card 1\n");
  assert.equal(await base.read("alpha/tickets/tk_00000001/row.toml"), 'column = "Todo"\n');
  assert.equal(await base.read("alpha/tickets/tk_00000001/comments/c1.md"), "hello");
  assert.equal(await base.read("tickets/tk_00000001/row.toml"), null);
  assert.equal(await base.read("tickets/tk_00000001/card.md"), "# Card 1\n");
  assert.equal(await base.read("tickets/tk_00000001/comments/c1.md"), "hello");

  // Re-run after fixing the transient failure -> remaining files copy, existing root files kept, alpha/ cleaned
  failRow = false;
  const res2 = await flattenProject(fs, "alpha", async () => {});
  assert.equal(res2.skipped, 0);
  assert.equal(res2.files, 1);
  assert.deepEqual(res2.kept, ["tickets/tk_00000001/card.md", "tickets/tk_00000001/comments/c1.md"]);
  assert.equal(await base.read("tickets/tk_00000001/card.md"), "# Card 1\n");
  assert.equal(await base.read("tickets/tk_00000001/row.toml"), 'column = "Todo"\n');
  assert.equal(await base.read("tickets/tk_00000001/comments/c1.md"), "hello");
  assert.deepEqual(await base.list("alpha"), []);
});

Deno.test("flattenProject — deleted card leftovers are removed without copying; tombstoned root card skips all files", async () => {
  const fs = memFs({
    "tickets/tk_tomb0001/card.md": "# Tomb\n",
    "alpha/tickets/tk_leftover/row.toml": 'column = "Todo"\n',
    "alpha/tickets/tk_leftover/comments/c1.md": "orphan",
    "alpha/tickets/tk_tomb0001/card.md": "# Stale\n",
    "alpha/tickets/tk_tomb0001/row.toml": 'column = "Done"\n',
  });
  await fs.remove("tickets/tk_tomb0001/card.md");

  const res = await flattenProject(fs, "alpha", async () => {});
  assert.equal(res.cards, 0);
  assert.equal(res.files, 0);
  assert.deepEqual(res.kept, ["tickets/tk_tomb0001/card.md"]);
  assert.equal(await fs.read("tickets/tk_leftover/row.toml"), null);
  assert.equal(await fs.read("tickets/tk_leftover/comments/c1.md"), null);
  assert.equal(await fs.read("tickets/tk_tomb0001/row.toml"), null);
  assert.deepEqual(await fs.list("alpha"), []);
});

Deno.test("flattenProject — rejects invalid and reserved slugs", async () => {
  const fs = memFs({});
  for (const bad of ["tickets", "events", "comments", "attachments", ".git", "Bad"]) {
    await assert.rejects(
      () => flattenProject(fs, bad, async () => {}),
      /invalid project slug/,
    );
  }
});

Deno.test("flattenProject — appends to existing events/d1.from-<slug>.jsonl instead of overwriting", async () => {
  const fs = memFs({
    "events/d1.jsonl": '{"kind":"root"}\n',
    "events/d1.from-alpha.jsonl": '{"kind":"prev"}\n',
    "alpha/events/d1.jsonl": '{"kind":"next"}\n',
  });

  const res = await flattenProject(fs, "alpha", async () => {});
  assert.equal(res.files, 1);
  assert.equal(await fs.read("events/d1.from-alpha.jsonl"), '{"kind":"prev"}\n{"kind":"next"}\n');
  assert.deepEqual(await fs.list("alpha"), []);
});

Deno.test("flattenProject — only votes.wal left is alreadyFlattened and logs no event", async () => {
  const fs = memFs({ "alpha/votes.wal": "vote-data\n" });
  const events: unknown[] = [];
  const res = await flattenProject(fs, "alpha", async (kind, data, project) => {
    events.push({ kind, data, project });
  });
  assert.equal(res.alreadyFlattened, true);
  assert.equal(res.votesLeft, true);
  assert.equal(res.cards, 0);
  assert.equal(res.files, 0);
  assert.deepEqual(events, []);
  assert.deepEqual(await fs.list("alpha"), ["votes.wal"]);
});
