import assert from "node:assert/strict";
import { denoFs } from "./denoFs.ts";
import { cliEventLogger, deviceIdFor } from "./cliEvents.ts";
import { resolveConfig } from "./config.ts";

async function withTempDir(fn: (dir: string) => Promise<void>): Promise<void> {
  const dir = await Deno.makeTempDir();
  try {
    await fn(dir);
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
}

Deno.test("denoFs — write/read/list/isFile/remove, pruning empty dirs, no leftover tmp file", async () => {
  await withTempDir(async (dir) => {
    const fs = denoFs(dir);
    await fs.write("a/b/c.md", "hello");
    assert.equal(await fs.read("a/b/c.md"), "hello");
    assert.deepEqual(await fs.list("a"), ["b"]);
    assert.equal(await fs.isFile("a/b/c.md"), true);

    let sawTmp = false;
    for await (const entry of Deno.readDir(`${dir}/a/b`)) if (entry.name.includes("riftboard-tmp")) sawTmp = true;
    assert.equal(sawTmp, false);

    assert.equal(await fs.remove("a/b/c.md"), true);
    assert.deepEqual(await fs.list(""), []);

    await assert.rejects(() => fs.read("../x"));
  });
});

Deno.test("cliEventLogger — appends with author, per-project dir, rotates at 16 KiB", async () => {
  await withTempDir(async (dir) => {
    const fs = denoFs(dir);
    const device = "dev1";
    const log = cliEventLogger(fs, device, "agent-1", () => "2024-01-01T00:00:00.000Z");
    await log("card.create", { id: "tk_1" }, "alpha");
    await log("card.move", { id: "tk_1", to: "Doing" }, "alpha");

    const text = (await fs.read(`alpha/events/${device}.jsonl`)) ?? "";
    const lines = text.trim().split("\n").map((l) => JSON.parse(l));
    assert.equal(lines.length, 2);
    for (const l of lines) {
      assert.equal(l.author, "agent-1");
      assert.equal("project" in l, false);
    }
    assert.deepEqual(lines.map((l) => l.kind), ["card.create", "card.move"]);
    assert.deepEqual(await fs.list("events"), []);

    // Rotation: a 16 KiB active file, then one more append rolls it into a segment.
    const big = "x".repeat(16 * 1024);
    await fs.write(`alpha/events/${device}.jsonl`, big);
    await log("card.check", { id: "tk_1" }, "alpha");
    assert.equal(await fs.isFile(`alpha/events/${device}.000001.jsonl`), true);
    const activeAfter = ((await fs.read(`alpha/events/${device}.jsonl`)) ?? "").trim().split("\n");
    assert.equal(activeAfter.length, 1);

    // The tree-level log, project "".
    await log("auth.claim", {}, "");
    assert.equal(await fs.isFile(`events/${device}.jsonl`), true);
  });
});

Deno.test("deviceIdFor — 64 hex chars, stable, distinct per author", async () => {
  const a = await deviceIdFor("a");
  const a2 = await deviceIdFor("a");
  const b = await deviceIdFor("b");
  assert.equal(a.length, 64);
  assert.match(a, /^[0-9a-f]{64}$/);
  assert.equal(a, a2);
  assert.notEqual(a, b);
});

Deno.test("resolveConfig — flags beat env beat config; defaults; ~ expansion", () => {
  const noConfig = () => null;
  const r1 = resolveConfig({ dir: "/flag/dir", author: "flag-author" }, { RIFTBOARD_DIR: "/env/dir", RIFTBOARD_AUTHOR: "env-author", HOME: "/home/x" }, noConfig);
  assert.deepEqual(r1.dir, "/flag/dir");
  assert.equal(r1.author, "flag-author");

  const r2 = resolveConfig({}, { RIFTBOARD_DIR: "/env/dir", RIFTBOARD_AUTHOR: "env-author", HOME: "/home/x" }, noConfig);
  assert.equal(r2.dir, "/env/dir");
  assert.equal(r2.author, "env-author");

  const r3 = resolveConfig({}, { HOME: "/home/x" }, noConfig);
  assert.equal(r3.dir, "/home/x/boards");
  assert.equal(r3.author, null);

  const r4 = resolveConfig({ dir: "~/x" }, { HOME: "/home/x" }, noConfig);
  assert.equal(r4.dir, "/home/x/x");

  const r5 = resolveConfig({}, { HOME: "/home/x" }, (_p) => 'dir = "~/b"\nauthor = "bot"\n');
  assert.equal(r5.dir, "/home/x/b");
  assert.equal(r5.author, "bot");
});
