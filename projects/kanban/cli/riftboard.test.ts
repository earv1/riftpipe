import assert from "node:assert/strict";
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
