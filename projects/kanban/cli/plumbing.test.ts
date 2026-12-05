import assert from "node:assert/strict";
import { denoFs } from "./denoFs.ts";
import { cliEventLogger, deviceIdFor, installId, withFileLock } from "./cliEvents.ts";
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
    const log = cliEventLogger(fs, device, "agent-1", (rel, fn) => withFileLock(`${dir}/${rel}`, fn), () => "2024-01-01T00:00:00.000Z");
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

Deno.test("denoFs.writeNew — creates a missing file, never replaces an existing one, leaves no tmp file", async () => {
  await withTempDir(async (dir) => {
    const fs = denoFs(dir);
    assert.equal(await fs.writeNew("e/a.jsonl", "first\n"), true);
    assert.equal(await fs.writeNew("e/a.jsonl", "second\n"), false);
    assert.equal(await fs.read("e/a.jsonl"), "first\n");
    assert.deepEqual(await fs.list("e"), ["a.jsonl"]);
  });
});

// tk_eae61782: a segment moved into events/ (flatten) wasn't in the rotating writer's listing, and
// the rotation archived over it. A listing that misses an existing segment must not cost it.
Deno.test("cliEventLogger — rotation with a stale listing skips an existing segment instead of overwriting it", async () => {
  await withTempDir(async (dir) => {
    const disk = denoFs(dir);
    const device = "dev1";
    const moved = '{"kind":"mesh.merge","path":"riftpipe/board.md"}\n';
    await disk.write(`events/${device}.000001.jsonl`, moved);
    const full = `${'{"kind":"x"}\n'.repeat(1400)}`; // > 16 KiB with one more line
    await disk.write(`events/${device}.jsonl`, full);
    const stale = { ...disk, list: async (p: string) => (await disk.list(p)).filter((n) => !n.includes(".000001.")) };
    const log = cliEventLogger(stale, device, "agent-1", (rel, fn) => withFileLock(`${dir}/${rel}`, fn));
    await log("board.flatten", { from: "riftpipe", cards: 1 }, "");
    assert.equal(await disk.read(`events/${device}.000001.jsonl`), moved, "the existing segment is untouched");
    assert.equal(await disk.read(`events/${device}.000002.jsonl`), full, "the archive takes the next free number");
    assert.equal(((await disk.read(`events/${device}.jsonl`)) ?? "").trim().split("\n").length, 1);
    assert.ok(!(await disk.list("events")).some((n) => n.includes("riftboard-tmp")), "no tmp file left");
  });
});

Deno.test("deviceIdFor — 64 hex chars, stable, distinct per author and per install", async () => {
  const a = await deviceIdFor("a", "i1");
  const a2 = await deviceIdFor("a", "i1");
  const b = await deviceIdFor("b", "i1");
  assert.equal(a.length, 64);
  assert.match(a, /^[0-9a-f]{64}$/);
  assert.equal(a, a2);
  assert.notEqual(a, b);
  assert.notEqual(a, await deviceIdFor("a", "i2"), "the same author on another install is another device");
});

Deno.test("installId — created once under $XDG_CONFIG_HOME (else ~/.config), one id for concurrent first uses", async () => {
  await withTempDir(async (dir) => {
    const ids = await Promise.all(Array.from({ length: 8 }, () => installId({ HOME: `${dir}/home` })));
    assert.match(ids[0], /^[0-9a-f]{32}$/);
    assert.equal(new Set(ids).size, 1, "concurrent first uses agree");
    assert.equal((await Deno.readTextFile(`${dir}/home/.config/riftboard/install-id`)).trim(), ids[0]);
    assert.equal(await installId({ HOME: `${dir}/home` }), ids[0], "stable");

    const xdg = await installId({ HOME: `${dir}/home`, XDG_CONFIG_HOME: `${dir}/xdg` });
    assert.equal((await Deno.readTextFile(`${dir}/xdg/riftboard/install-id`)).trim(), xdg);
    assert.notEqual(xdg, ids[0]);
    const leftovers = [...Deno.readDirSync(`${dir}/xdg/riftboard`)].map((e) => e.name);
    assert.deepEqual(leftovers, ["install-id"], "no temp file left");
  });
});

Deno.test("cliEventLogger — concurrent appends by writers sharing a device id lose no line, across rotations", async () => {
  await withTempDir(async (dir) => {
    const device = "dev1";
    const writers = 4, each = 30;
    // Each writer its own fs + logger, as separate riftboard processes would be.
    const logs = Array.from({ length: writers }, () =>
      cliEventLogger(denoFs(dir), device, "agent-1", (rel, fn) => withFileLock(`${dir}/${rel}`, fn))
    );
    const pad = "p".repeat(400); // ~40 lines per 16 KiB segment: several rotations under contention
    await Promise.all(logs.map(async (log, w) => {
      for (let i = 0; i < each; i++) await log("test.append", { w, i, pad }, "alpha");
    }));
    const lines: { w: number; i: number }[] = [];
    for (const name of await denoFs(dir).list("alpha/events")) {
      if (name.startsWith(".")) continue;
      const text = await Deno.readTextFile(`${dir}/alpha/events/${name}`);
      for (const l of text.trim().split("\n")) lines.push(JSON.parse(l));
    }
    assert.equal(lines.length, writers * each, "every appended line is in the active file or a segment");
    assert.equal(new Set(lines.map((l) => `${l.w}/${l.i}`)).size, writers * each);
    const names = await denoFs(dir).list("alpha/events");
    assert.ok(names.filter((n) => /^dev1\.\d{6}\.jsonl$/.test(n)).length >= 2, `rotated: ${names}`);
    assert.ok(!names.some((n) => n.endsWith(".lock")), "the lock is released");
  });
});

Deno.test("withFileLock — a stale lock (its writer died) is taken over", async () => {
  await withTempDir(async (dir) => {
    const lock = `${dir}/events/.dev1.lock`;
    await Deno.mkdir(`${dir}/events`, { recursive: true });
    await Deno.writeTextFile(lock, "");
    const old = new Date(Date.now() - 60_000);
    await Deno.utime(lock, old, old);
    assert.equal(await withFileLock(lock, async () => "ran"), "ran");
    await assert.rejects(() => Deno.stat(lock));
  });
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

Deno.test("resolveConfig — webUrl: RIFTBOARD_WEB_URL beats the config's web_url beats the default", () => {
  const file = (_p: string) => 'web_url = "https://file.example"\n';
  assert.equal(resolveConfig({}, { HOME: "/h" }, () => null).webUrl, "https://riftboard.rat-catfish.ts.net");
  assert.equal(resolveConfig({}, { HOME: "/h" }, file).webUrl, "https://file.example");
  assert.equal(resolveConfig({}, { HOME: "/h", RIFTBOARD_WEB_URL: "https://env.example" }, file).webUrl, "https://env.example");
  assert.equal(resolveConfig({}, { HOME: "/h", RIFTBOARD_WEB_URL: " " }, () => null).webUrl, "https://riftboard.rat-catfish.ts.net");
});
