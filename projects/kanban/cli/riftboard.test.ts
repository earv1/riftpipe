import assert from "node:assert/strict";
import { deviceIdFor } from "./cliEvents.ts";
import { createBoard } from "../src/boardCore.ts";
import { denoFs } from "./denoFs.ts";
import { run, type Io } from "./riftboard.ts";

interface Fixture {
  dir: string;
  ids: { a1: string; a2: string; a3: string; b1: string };
}

async function makeFixture(): Promise<Fixture> {
  const dir = await Deno.makeTempDir();
  const fs = denoFs(dir);
  const board = createBoard({ fs, boardId: () => "fixture", logEvent: async () => {} });
  await board.createProject("alpha", "Alpha");
  await board.createProject("beta", "Beta");
  const a1 = await board.addCard("alpha", "Todo", "a1", { tags: ["ungroomed"] });
  const a2 = await board.addCard("alpha", "Todo", "a2");
  const a3 = await board.addCard("alpha", "Doing", "a3");
  await board.patchCard("alpha", a3.id, { done: true });
  const b1 = await board.addCard("beta", "Todo", "b1");
  return { dir, ids: { a1: a1.id, a2: a2.id, a3: a3.id, b1: b1.id } };
}

async function runCli(dir: string, args: string[]): Promise<{ code: number; out: string[]; err: string[] }> {
  const out: string[] = [];
  const err: string[] = [];
  const io: Io = {
    env: { HOME: dir },
    out: (s) => out.push(s),
    err: (s) => err.push(s),
    readStdin: () => Promise.resolve(""),
    readFile: (p) => Deno.readTextFile(p),
    readConfig: () => null,
  };
  const code = await run(["--dir", dir, ...args], io);
  return { code, out, err };
}

async function withFixture(fn: (f: Fixture) => Promise<void>): Promise<void> {
  const f = await makeFixture();
  try {
    await fn(f);
  } finally {
    await Deno.remove(f.dir, { recursive: true });
  }
}

Deno.test("riftboard projects — lists every project", async () => {
  await withFixture(async ({ dir }) => {
    const { code, out } = await runCli(dir, ["projects"]);
    assert.equal(code, 0);
    assert.equal(out.length, 2);
    assert.match(out[0], /^alpha\s+Alpha\s+\(3 cards, 2 open\)$/);
    assert.match(out[1], /^beta\s+Beta\s+\(1 cards, 1 open\)$/);
  });
});

Deno.test("riftboard list — combinable filters: project, column, groomed, open, json", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code, out } = await runCli(dir, ["list", "alpha", "--column", "Todo", "--groomed", "--open", "--json"]);
    assert.equal(code, 0);
    assert.equal(out.length, 1);
    assert.equal(JSON.parse(out[0]).id, ids.a2);
  });
});

Deno.test("riftboard list --all --ungroomed — only a1", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code, out } = await runCli(dir, ["list", "--all", "--ungroomed"]);
    assert.equal(code, 0);
    assert.equal(out.length, 1);
    assert.match(out[0], new RegExp(`^alpha/${ids.a1}`));
  });
});

Deno.test("riftboard list --tag nope — empty, code 0", async () => {
  await withFixture(async ({ dir }) => {
    const { code, out } = await runCli(dir, ["list", "--tag", "nope"]);
    assert.equal(code, 0);
    assert.deepEqual(out, []);
  });
});

Deno.test("riftboard list --done --open — usage error, code 2", async () => {
  await withFixture(async ({ dir }) => {
    const { code } = await runCli(dir, ["list", "--done", "--open"]);
    assert.equal(code, 2);
  });
});

Deno.test("riftboard show --json — tags and empty comments", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code, out } = await runCli(dir, ["show", "alpha", ids.a1, "--json"]);
    assert.equal(code, 0);
    const parsed = JSON.parse(out[0]);
    assert.deepEqual(parsed.tags, ["ungroomed"]);
    assert.deepEqual(parsed.comments, []);
  });
});

Deno.test("riftboard show — unknown project, code 1", async () => {
  await withFixture(async ({ dir }) => {
    const { code, err } = await runCli(dir, ["show", "nope", "x"]);
    assert.equal(code, 1);
    assert.match(err.join("\n"), /no project/);
  });
});

Deno.test("riftboard --dir /nonexistent list — code 1, doesn't exist", async () => {
  const io: Io = {
    env: {},
    out: () => {},
    err: (s) => err.push(s),
    readStdin: () => Promise.resolve(""),
    readFile: (p) => Deno.readTextFile(p),
    readConfig: () => null,
  };
  const err: string[] = [];
  const code = await run(["--dir", "/nonexistent", "list"], io);
  assert.equal(code, 1);
  assert.match(err.join("\n"), /doesn't exist/);
});

Deno.test("riftboard create — ungroomed by default, tags, author event, no tree-level events/", async () => {
  await withFixture(async ({ dir }) => {
    const { code, out } = await runCli(dir, ["create", "alpha", "--title", "new", "--add-tag", "bug", "--author", "agent-1"]);
    assert.equal(code, 0);
    const id = out[0].match(/^alpha\/(\S+)/)?.[1];
    assert.ok(id);
    const row = await Deno.readTextFile(`${dir}/alpha/tickets/${id}/row.toml`);
    assert.ok(row.includes("tag-bug = true"));
    assert.ok(row.includes("tag-ungroomed = true"));
    assert.equal(await Deno.readTextFile(`${dir}/alpha/tickets/${id}/card.md`), "# new\n");

    const device = await deviceIdFor("agent-1");
    const log = await Deno.readTextFile(`${dir}/alpha/events/${device}.jsonl`);
    const lines = log.trim().split("\n").map((l) => JSON.parse(l));
    const created = lines.find((l) => l.kind === "card.create");
    assert.equal(created.author, "agent-1");
    assert.equal("project" in created, false);
    await assert.rejects(() => Deno.stat(`${dir}/events`));
  });
});

Deno.test("riftboard create --groomed — no #ungroomed tag", async () => {
  await withFixture(async ({ dir }) => {
    const { code, out } = await runCli(dir, ["create", "alpha", "--title", "g", "--groomed", "--author", "agent-1"]);
    assert.equal(code, 0);
    const id = out[0].match(/^alpha\/(\S+)/)?.[1];
    const row = await Deno.readTextFile(`${dir}/alpha/tickets/${id}/row.toml`);
    assert.ok(!row.includes("tag-ungroomed"));
  });
});

Deno.test("riftboard create --column Nope — code 1", async () => {
  await withFixture(async ({ dir }) => {
    const { code } = await runCli(dir, ["create", "alpha", "--title", "x", "--column", "Nope", "--author", "agent-1"]);
    assert.equal(code, 1);
  });
});

Deno.test("riftboard create — without an author, code 1 with 'set --author'", async () => {
  await withFixture(async ({ dir }) => {
    const { code, err } = await runCli(dir, ["create", "alpha", "--title", "x"]);
    assert.equal(code, 1);
    assert.match(err.join("\n"), /set --author/);
  });
});

Deno.test("riftboard move — row.toml column changes", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code } = await runCli(dir, ["move", "alpha", ids.a1, "Doing", "--author", "agent-1"]);
    assert.equal(code, 0);
    const row = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/row.toml`);
    assert.ok(row.includes('column = "Doing"'));
  });
});

Deno.test("riftboard done / reopen — row.toml done flag", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code } = await runCli(dir, ["done", "alpha", ids.a2, "--author", "agent-1"]);
    assert.equal(code, 0);
    let row = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a2}/row.toml`);
    assert.ok(row.includes("done = true"));
    const { code: code2 } = await runCli(dir, ["reopen", "alpha", ids.a2, "--author", "agent-1"]);
    assert.equal(code2, 0);
    row = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a2}/row.toml`);
    assert.ok(row.includes("done = false"));
  });
});

Deno.test("riftboard comment — writes comments/<ts>__<author>.md", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code, out } = await runCli(dir, ["comment", "alpha", ids.a1, "looks good", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.deepEqual(out, [`commented on alpha/${ids.a1}`]);
    const names = [...Deno.readDirSync(`${dir}/alpha/tickets/${ids.a1}/comments`)].map((e) => e.name);
    assert.equal(names.length, 1);
    assert.match(names[0], /__agent-1\.md$/);
    assert.equal(await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/comments/${names[0]}`), "looks good");
  });
});

Deno.test("riftboard tag / untag — round trip", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code: code1 } = await runCli(dir, ["tag", "alpha", ids.a2, "p1", "--author", "agent-1"]);
    assert.equal(code1, 0);
    let row = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a2}/row.toml`);
    assert.ok(row.includes("tag-p1 = true"));
    const { code: code2 } = await runCli(dir, ["untag", "alpha", ids.a2, "p1", "--author", "agent-1"]);
    assert.equal(code2, 0);
    row = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a2}/row.toml`);
    assert.ok(!row.includes("tag-p1"));
  });
});
