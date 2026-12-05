import assert from "node:assert/strict";
import { deviceIdFor, installId } from "./cliEvents.ts";
import { createBoard } from "../src/boardCore.ts";
import { denoFs } from "./denoFs.ts";
import { run, type Io } from "./riftboard.ts";

interface Fixture {
  dir: string;
  ids: { a1: string; a2: string; a3: string; b1: string };
}

async function makeFixture(): Promise<Fixture> {
  const dir = await Deno.makeTempDir();
  const board = createBoard({
    fsOf: (p) => denoFs(`${dir}/${p}`),
    boardId: () => "fixture",
    logEvent: async () => {},
  });
  await board.initBoard("alpha", "Alpha");
  await board.initBoard("beta", "Beta");
  const a1 = await board.addCard("alpha", "Todo", "a1", { tags: ["ungroomed"] });
  const a2 = await board.addCard("alpha", "Todo", "a2");
  const a3 = await board.addCard("alpha", "Done", "a3");
  const b1 = await board.addCard("beta", "Todo", "b1");
  return { dir, ids: { a1: a1.id, a2: a2.id, a3: a3.id, b1: b1.id } };
}

async function runCli(
  dir: string,
  args: string[],
  stdin = "",
  envExtra: Record<string, string | undefined> = {},
): Promise<{ code: number; out: string[]; err: string[] }> {
  const out: string[] = [];
  const err: string[] = [];
  const io: Io = {
    env: { HOME: dir, ...envExtra },
    out: (s) => out.push(s),
    err: (s) => err.push(s),
    readStdin: () => Promise.resolve(stdin),
    readFile: (p) => Deno.readTextFile(p),
    readBytes: (p) => Deno.readFile(p),
    readConfig: (p) => {
      try {
        return Deno.readTextFileSync(p);
      } catch {
        return null;
      }
    },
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

Deno.test("riftboard boards — lists every board", async () => {
  await withFixture(async ({ dir }) => {
    const { code, out } = await runCli(dir, ["boards"]);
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

Deno.test("riftboard show — unknown board, code 1", async () => {
  await withFixture(async ({ dir }) => {
    const { code, err } = await runCli(dir, ["show", "nope", "x"]);
    assert.equal(code, 1);
    assert.match(err.join("\n"), /no board “nope” on this device \(riftboard boards lists them\)/);
  });
});

Deno.test("riftboard --dir /nonexistent list — code 1, doesn't exist", async () => {
  const io: Io = {
    env: {},
    out: () => {},
    err: (s) => err.push(s),
    readStdin: () => Promise.resolve(""),
    readFile: (p) => Deno.readTextFile(p),
    readBytes: (p) => Deno.readFile(p),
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

    const device = await deviceIdFor("agent-1", await installId({ HOME: dir }));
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

Deno.test("riftboard done / reopen — move into the Done column and back to the first, the flag following", async () => {
  await withFixture(async ({ dir, ids }) => {
    const rowOf = (id: string) => Deno.readTextFile(`${dir}/alpha/tickets/${id}/row.toml`);
    const { code } = await runCli(dir, ["done", "alpha", ids.a2, "--author", "agent-1"]);
    assert.equal(code, 0);
    let row = await rowOf(ids.a2);
    assert.ok(row.includes('column = "Done"') && row.includes("done = true"), row);
    const { code: code2 } = await runCli(dir, ["reopen", "alpha", ids.a2, "--author", "agent-1"]);
    assert.equal(code2, 0);
    row = await rowOf(ids.a2);
    assert.ok(row.includes('column = "Todo"') && row.includes("done = false"), row);

    // reopen leaves an open card where it is.
    await runCli(dir, ["move", "alpha", ids.a2, "Doing", "--author", "agent-1"]);
    await runCli(dir, ["reopen", "alpha", ids.a2, "--author", "agent-1"]);
    assert.ok((await rowOf(ids.a2)).includes('column = "Doing"'));
  });
});

Deno.test("riftboard move / create --column — the done flag follows the Done column", async () => {
  await withFixture(async ({ dir, ids }) => {
    const rowOf = (id: string) => Deno.readTextFile(`${dir}/alpha/tickets/${id}/row.toml`);
    assert.equal((await runCli(dir, ["move", "alpha", ids.a1, "Done", "--author", "agent-1"])).code, 0);
    assert.ok((await rowOf(ids.a1)).includes("done = true"));
    assert.equal((await runCli(dir, ["list", "alpha", "--done", "--json"])).out.map((l) => JSON.parse(l).id).sort().join(), [ids.a1, ids.a3].sort().join());
    assert.equal((await runCli(dir, ["move", "alpha", ids.a1, "Doing", "--author", "agent-1"])).code, 0);
    assert.ok((await rowOf(ids.a1)).includes("done = false"));

    const { out } = await runCli(dir, ["create", "alpha", "--title", "shipped", "--column", "Done", "--json", "--author", "agent-1"]);
    const created = JSON.parse(out[0]);
    assert.equal(created.done, true);
    assert.ok((await rowOf(created.id)).includes("done = true"));

    // A flag that disagrees with the column (an older peer's write) reads by column; nothing migrates.
    const stale = (await rowOf(ids.a2)).replace("done = false", "done = true");
    await Deno.writeTextFile(`${dir}/alpha/tickets/${ids.a2}/row.toml`, stale);
    const shown = JSON.parse((await runCli(dir, ["show", "alpha", ids.a2, "--json"])).out[0]);
    assert.equal(shown.done, false);
    assert.equal(await rowOf(ids.a2), stale);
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

Deno.test("riftboard edit — full groom in one command", async () => {
  await withFixture(async ({ dir, ids }) => {
    const pick = (text: string, key: string) => text.split("\n").find((l) => l.startsWith(`${key} `));
    const before = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/row.toml`);

    const { code } = await runCli(dir, [
      "edit",
      "alpha",
      ids.a1,
      "--title",
      "A1 groomed",
      "--description",
      "Do X.",
      "--append",
      "Check Y.",
      "--section",
      "Acceptance",
      "--add-tag",
      "p1",
      "--groomed",
      "--author",
      "agent-1",
    ]);
    assert.equal(code, 0);
    assert.equal(
      await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`),
      "# A1 groomed\n\nDo X.\n\n## Acceptance\n\nCheck Y.\n",
    );
    const after = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/row.toml`);
    assert.ok(after.includes("tag-p1 = true"));
    assert.ok(!after.includes("tag-ungroomed"));
    for (const key of ["column", "position", "done"]) assert.equal(pick(after, key), pick(before, key));

    const device = await deviceIdFor("agent-1", await installId({ HOME: dir }));
    const lines = (await Deno.readTextFile(`${dir}/alpha/events/${device}.jsonl`)).trim().split("\n").map((l) => JSON.parse(l));
    const editTitle = lines.find((l) => l.kind === "card.edit" && l.field === "title");
    assert.equal(editTitle.value, "A1 groomed");
    assert.equal(editTitle.author, "agent-1");
    const editDescription = lines.find((l) => l.kind === "card.edit" && l.field === "description");
    assert.equal(editDescription.author, "agent-1");
    const tagged = lines.find((l) => l.kind === "card.tag");
    assert.deepEqual(tagged.added, ["p1"]);
    assert.deepEqual(tagged.removed, ["ungroomed"]);
    assert.equal(tagged.author, "agent-1");

    const { out } = await runCli(dir, ["list", "alpha", "--groomed", "--column", "Todo", "--json"]);
    assert.ok(out.some((l) => JSON.parse(l).id === ids.a1));
  });
});

Deno.test("riftboard edit --description-file — replaces the description", async () => {
  await withFixture(async ({ dir, ids }) => {
    const file = await Deno.makeTempFile();
    await Deno.writeTextFile(file, "from a file");
    const { code } = await runCli(dir, ["edit", "alpha", ids.a1, "--description-file", file, "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.equal(await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`), "# a1\n\nfrom a file\n");
    await Deno.remove(file);
  });
});

Deno.test("riftboard edit --description-stdin — reads io.readStdin", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code } = await runCli(dir, ["edit", "alpha", ids.a1, "--description-stdin", "--author", "agent-1"], "from stdin");
    assert.equal(code, 0);
    assert.equal(await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`), "# a1\n\nfrom stdin\n");
  });
});

Deno.test("riftboard edit — a tag-only edit leaves card.md untouched, no card.edit event", async () => {
  await withFixture(async ({ dir, ids }) => {
    const before = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`);
    const { code } = await runCli(dir, ["edit", "alpha", ids.a1, "--add-tag", "bug", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.equal(await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`), before);
    const device = await deviceIdFor("agent-1", await installId({ HOME: dir }));
    const lines = (await Deno.readTextFile(`${dir}/alpha/events/${device}.jsonl`)).trim().split("\n").map((l) => JSON.parse(l));
    assert.ok(!lines.some((l) => l.kind === "card.edit"));
  });
});

Deno.test("riftboard edit — a concurrent row edit (an unnamed field) survives", async () => {
  await withFixture(async ({ dir, ids }) => {
    const rowPath = `${dir}/alpha/tickets/${ids.a1}/row.toml`;
    await Deno.writeTextFile(rowPath, (await Deno.readTextFile(rowPath)) + `x-reviewer = "ann"\n`);
    const { code } = await runCli(dir, ["edit", "alpha", ids.a1, "--groomed", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.ok((await Deno.readTextFile(rowPath)).includes(`x-reviewer = "ann"`));
  });
});

Deno.test("riftboard edit — usage and column errors", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code: noFlags } = await runCli(dir, ["edit", "alpha", ids.a1, "--author", "agent-1"]);
    assert.equal(noFlags, 2);

    const { code: both } = await runCli(dir, ["edit", "alpha", ids.a1, "--groomed", "--ungroomed", "--author", "agent-1"]);
    assert.equal(both, 2);

    const before = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`);
    const { code: badColumn } = await runCli(dir, ["edit", "alpha", ids.a1, "--column", "Nope", "--author", "agent-1"]);
    assert.equal(badColumn, 1);
    assert.equal(await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`), before);
  });
});

Deno.test("riftboard edit — a usage error or a bad tag writes nothing (no partial edit)", async () => {
  await withFixture(async ({ dir, ids }) => {
    const files = async () => ({
      row: await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/row.toml`),
      md: await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`),
    });
    const before = await files();
    const cases: [string[], number][] = [
      [["--column", "Doing", "--title", "T", "--done", "--open"], 2],
      [["--column", "Doing", "--title", "T", "--groomed", "--ungroomed"], 2],
      [["--column", "Doing", "--title", "T", "--add-tag", "!!"], 1],
      [["--column", "Doing", "--add-tag", "x", "--remove-tag", "x"], 1],
      [["--title", "T", "--column", "Nope"], 1],
      [["--title", "T", "--column", "Doing", "--done"], 1],
    ];
    for (const [flags, want] of cases) {
      const { code } = await runCli(dir, ["edit", "alpha", ids.a1, ...flags, "--author", "agent-1"]);
      assert.equal(code, want, flags.join(" "));
      assert.deepEqual(await files(), before, `${flags.join(" ")} wrote something`);
    }
  });
});

Deno.test("riftboard edit --append-stdin — a browser edit synced while stdin is read isn't reverted", async () => {
  await withFixture(async ({ dir, ids }) => {
    const cardPath = `${dir}/alpha/tickets/${ids.a1}/card.md`;
    const rowPath = `${dir}/alpha/tickets/${ids.a1}/row.toml`;
    const io: Io = {
      env: { HOME: dir },
      out: () => {},
      err: () => {},
      // The agent's slow output: while it is read, a browser edit (description + a move) syncs in.
      readStdin: async () => {
        await Deno.writeTextFile(cardPath, "# a1\n\nEdited in the browser.\n");
        await Deno.writeTextFile(rowPath, (await Deno.readTextFile(rowPath)).replace('column = "Todo"', 'column = "Doing"'));
        return "agent notes";
      },
      readFile: (p) => Deno.readTextFile(p),
    readBytes: (p) => Deno.readFile(p),
      readConfig: () => null,
    };
    const code = await run(["--dir", dir, "edit", "alpha", ids.a1, "--append-stdin", "--section", "Notes", "--groomed", "--author", "agent-1"], io);
    assert.equal(code, 0);
    assert.equal(await Deno.readTextFile(cardPath), "# a1\n\nEdited in the browser.\n\n## Notes\n\nagent notes\n");
    const row = await Deno.readTextFile(rowPath);
    assert.ok(row.includes('column = "Doing"'), row);
    assert.ok(!row.includes("tag-ungroomed"), row);
  });
});

Deno.test("riftboard rename — rewrites both files and logs board.rename", async () => {
  await withFixture(async ({ dir }) => {
    const { code, out } = await runCli(dir, ["rename", "alpha", "--name", "Alpha 2", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.deepEqual(out, ["renamed alpha to “Alpha 2”"]);
    assert.equal(await Deno.readTextFile(`${dir}/alpha/riftpipe-board.toml`), 'name = "Alpha 2"\n');
    const text = await Deno.readTextFile(`${dir}/alpha/board.md`);
    assert.ok(text.startsWith("# Alpha 2\n"));
    assert.ok(text.includes("- Todo"));

    const device = await deviceIdFor("agent-1", await installId({ HOME: dir }));
    const lines = (await Deno.readTextFile(`${dir}/alpha/events/${device}.jsonl`)).trim().split("\n").map((l) => JSON.parse(l));
    assert.ok(lines.some((l) => l.kind === "board.rename" && l.name === "Alpha 2"));

    const { code: noName } = await runCli(dir, ["rename", "alpha", "--author", "agent-1"]);
    assert.equal(noName, 2);

    const { code: noBoard, err } = await runCli(dir, ["rename", "nope", "--name", "x", "--author", "agent-1"]);
    assert.equal(noBoard, 1);
    assert.match(err.join("\n"), /no board “nope” on this device/);
  });
});

Deno.test("riftboard boards — includes a board only in boards.toml and list works on it", async () => {
  await withFixture(async ({ dir }) => {
    const cfgDir = await Deno.makeTempDir();
    const tmp2 = await Deno.makeTempDir();
    try {
      const b = createBoard({
        fsOf: (p) => denoFs(`${tmp2}/${p}`),
        boardId: () => "ext",
        logEvent: async () => {},
      });
      await b.initBoard("gamma", "Gamma External");
      await b.addCard("gamma", "Todo", "g1");
      await Deno.writeTextFile(
        `${cfgDir}/boards.toml`,
        `version = 1\n\n[[board]]\nslug = "gamma"\ndir = "${tmp2}/gamma"\nrole = "join"\n`,
      );

      const { code, out } = await runCli(dir, ["boards"], "", { RIFTPIPE_CONFIG_DIR: cfgDir });
      assert.equal(code, 0);
      assert.equal(out.length, 3);
      assert.match(out[2], /^gamma\s+Gamma External\s+\(1 cards, 1 open\)$/);

      const { code: listCode, out: listOut } = await runCli(dir, ["list", "gamma"], "", { RIFTPIPE_CONFIG_DIR: cfgDir });
      assert.equal(listCode, 0);
      assert.equal(listOut.length, 1);
      assert.match(listOut[0], /^gamma\/tk_/);
    } finally {
      await Deno.remove(cfgDir, { recursive: true });
      await Deno.remove(tmp2, { recursive: true });
    }
  });
});

Deno.test("riftboard create — on a board with board.md but no toml writes riftpipe-board.toml", async () => {
  await withFixture(async ({ dir }) => {
    await Deno.mkdir(`${dir}/legacy`, { recursive: true });
    await Deno.writeTextFile(`${dir}/legacy/board.md`, "# Legacy Board\n\n- Todo\n");
    const { code } = await runCli(dir, ["create", "legacy", "--title", "first", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.equal(await Deno.readTextFile(`${dir}/legacy/riftpipe-board.toml`), 'name = "Legacy Board"\n');
  });
});

Deno.test("riftboard attach — attaches png, links in card.md, and prints summary", async () => {
  await withFixture(async ({ dir, ids }) => {
    const tmp = await Deno.makeTempDir();
    try {
      const pic = new Uint8Array([137, 80, 78, 71, 1, 2, 3]);
      await Deno.writeFile(`${tmp}/pic.png`, pic);
      const { code, out } = await runCli(dir, ["attach", "alpha", ids.a1, `${tmp}/pic.png`, "--author", "agent-1"]);
      assert.equal(code, 0);
      assert.ok(out[0].startsWith("attached pic.png"));
      const stored = await Deno.readFile(`${dir}/alpha/tickets/${ids.a1}/attachments/pic.png`);
      assert.deepEqual(stored, pic);
      const md = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`);
      assert.ok(md.endsWith("![pic.png](attachments/pic.png)\n"));
    } finally {
      await Deno.remove(tmp, { recursive: true });
    }
  });
});

Deno.test("riftboard attach — non-image leaves card.md unchanged", async () => {
  await withFixture(async ({ dir, ids }) => {
    const tmp = await Deno.makeTempDir();
    try {
      await Deno.writeTextFile(`${tmp}/notes.txt`, "hello");
      const before = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`);
      const { code, out } = await runCli(dir, ["attach", "alpha", ids.a1, `${tmp}/notes.txt`, "--author", "agent-1"]);
      assert.equal(code, 0);
      assert.ok(out[0].includes("not in the description"));
      assert.equal(await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`), before);
      assert.equal(await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/attachments/notes.txt`), "hello");
    } finally {
      await Deno.remove(tmp, { recursive: true });
    }
  });
});

Deno.test("riftboard attach — --name sanitises and links; --no-link and duplicate attach", async () => {
  await withFixture(async ({ dir, ids }) => {
    const tmp = await Deno.makeTempDir();
    try {
      const pic = new Uint8Array([1, 2, 3]);
      await Deno.writeFile(`${tmp}/pic.png`, pic);

      const { code: c1 } = await runCli(dir, [
        "attach",
        "alpha",
        ids.a1,
        `${tmp}/pic.png`,
        "--name",
        "my pic.png",
        "--author",
        "agent-1",
      ]);
      assert.equal(c1, 0);
      assert.deepEqual(await Deno.readFile(`${dir}/alpha/tickets/${ids.a1}/attachments/my_pic.png`), pic);
      const md1 = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`);
      assert.ok(md1.endsWith("![my_pic.png](attachments/my_pic.png)\n"));

      const { code: c2 } = await runCli(dir, [
        "attach",
        "alpha",
        ids.a1,
        `${tmp}/pic.png`,
        "--name",
        "my pic.png",
        "--author",
        "agent-1",
      ]);
      assert.equal(c2, 0);
      const md2 = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`);
      assert.equal(md2.split("![my_pic.png](attachments/my_pic.png)").length - 1, 1);

      const beforeNoLink = await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a2}/card.md`);
      const { code: c3 } = await runCli(dir, [
        "attach",
        "alpha",
        ids.a2,
        `${tmp}/pic.png`,
        "--no-link",
        "--author",
        "agent-1",
      ]);
      assert.equal(c3, 0);
      assert.equal(await Deno.readTextFile(`${dir}/alpha/tickets/${ids.a2}/card.md`), beforeNoLink);
    } finally {
      await Deno.remove(tmp, { recursive: true });
    }
  });
});

Deno.test("riftboard attach — errors: missing file, no author, oversized non-PNG", async () => {
  await withFixture(async ({ dir, ids }) => {
    const tmp = await Deno.makeTempDir();
    try {
      const pic = new Uint8Array([1, 2, 3]);
      await Deno.writeFile(`${tmp}/pic.png`, pic);

      const { code: missing } = await runCli(dir, ["attach", "alpha", ids.a1, `${tmp}/nope.png`, "--author", "agent-1"]);
      assert.equal(missing, 1);

      const { code: noAuthor } = await runCli(dir, ["attach", "alpha", ids.a1, `${tmp}/pic.png`]);
      assert.equal(noAuthor, 1);

      const big = new Uint8Array(15 * 1024 * 1024 + 1);
      await Deno.writeFile(`${tmp}/big.bin`, big);
      const { code: tooBig, err } = await runCli(dir, ["attach", "alpha", ids.a1, `${tmp}/big.bin`, "--author", "agent-1"]);
      assert.equal(tooBig, 1);
      assert.ok(err.join("\n").includes("other than PNG"));
      await assert.rejects(() => Deno.stat(`${dir}/alpha/tickets/${ids.a1}/attachments/big.bin`));
    } finally {
      await Deno.remove(tmp, { recursive: true });
    }
  });
});

Deno.test("riftboard attach — --json output", async () => {
  await withFixture(async ({ dir, ids }) => {
    const tmp = await Deno.makeTempDir();
    try {
      await Deno.writeFile(`${tmp}/pic.png`, new Uint8Array([1, 2, 3]));
      const { code, out } = await runCli(dir, ["attach", "alpha", ids.a1, `${tmp}/pic.png`, "--json", "--author", "agent-1"]);
      assert.equal(code, 0);
      assert.deepEqual(JSON.parse(out[0]), {
        board: "alpha",
        id: ids.a1,
        attachment: "pic.png",
        linked: true,
      });
    } finally {
      await Deno.remove(tmp, { recursive: true });
    }
  });
});

