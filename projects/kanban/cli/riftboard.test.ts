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
    assert.match(out[0], /^alpha\s+Alpha\s+\(3 cards, 2 open\)  sync: not running, never synced$/);
    assert.match(out[1], /^beta\s+Beta\s+\(1 cards, 1 open\)  sync: not running, never synced$/);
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

Deno.test("riftboard reopen — to the first column that isn't Done, even when Done comes first; an error on a Done-only board", async () => {
  await withFixture(async ({ dir }) => {
    const board = createBoard({ fsOf: (p) => denoFs(`${dir}/${p}`), boardId: () => "fixture", logEvent: async () => {} });
    await board.initBoard("gamma", "Gamma", ["Done", "Todo", "Doing"]);
    await board.initBoard("solo", "Solo", ["Done"]);
    const g = await board.addCard("gamma", "Done", "g");
    const s = await board.addCard("solo", "Done", "s");
    const rowOf = (project: string, id: string) => Deno.readTextFile(`${dir}/${project}/tickets/${id}/row.toml`);

    assert.equal((await runCli(dir, ["reopen", "gamma", g.id, "--author", "agent-1"])).code, 0);
    const row = await rowOf("gamma", g.id);
    assert.ok(row.includes('column = "Todo"') && row.includes("done = false"), row);

    const before = await rowOf("solo", s.id);
    const { code, err } = await runCli(dir, ["reopen", "solo", s.id, "--author", "agent-1"]);
    assert.equal(code, 1);
    assert.match(err.join("\n"), /only column is its Done column “Done”/);
    assert.equal(await rowOf("solo", s.id), before);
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
      assert.match(out[2], /^gamma\s+Gamma External\s+\(1 cards, 1 open\)  sync: not running, never synced$/);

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


/** The kinds of `author`'s events in board `slug`'s log, in order. */
async function eventKinds(dir: string, slug: string, author: string): Promise<string[]> {
  const device = await deviceIdFor(author, await installId({ HOME: dir }));
  const log = await Deno.readTextFile(`${dir}/${slug}/events/${device}.jsonl`);
  return log.trim().split("\n").map((l) => JSON.parse(l).kind);
}

Deno.test("riftboard subtask — add makes ## Subtasks, lists numbered, done/undo by number or text, logs card.edit", async () => {
  await withFixture(async ({ dir, ids }) => {
    const cardPath = `${dir}/alpha/tickets/${ids.a2}/card.md`;
    await Deno.writeTextFile(cardPath, "# a2\n\nIntro.\n");
    const author = ["--author", "agent-1"];
    let r = await runCli(dir, ["subtask", "alpha", ids.a2, "add", "write", "the", "parser", ...author]);
    assert.equal(r.code, 0, r.err.join("\n"));
    assert.deepEqual(r.out, [`alpha/${ids.a2}  subtasks: 0/1`, "1. [ ] write the parser"]);
    assert.equal(await Deno.readTextFile(cardPath), "# a2\n\nIntro.\n\n## Subtasks\n\n- [ ] write the parser\n");
    await runCli(dir, ["subtask", "alpha", ids.a2, "add", "render boxes", ...author]);
    await runCli(dir, ["subtask", "alpha", ids.a2, "add", "ship", ...author]);

    r = await runCli(dir, ["subtask", "alpha", ids.a2, "done", "2", ...author]);
    assert.equal(r.code, 0, r.err.join("\n"));
    r = await runCli(dir, ["subtask", "alpha", ids.a2, "done", "SHIP", ...author]);
    assert.deepEqual(r.out, [`alpha/${ids.a2}  subtasks: 2/3`, "1. [ ] write the parser", "2. [x] render boxes", "3. [x] ship"]);
    r = await runCli(dir, ["subtask", "alpha", ids.a2, "undo", "render", ...author]);
    assert.equal(r.code, 0, r.err.join("\n"));
    assert.equal(
      await Deno.readTextFile(cardPath),
      "# a2\n\nIntro.\n\n## Subtasks\n\n- [ ] write the parser\n- [ ] render boxes\n- [x] ship\n",
    );

    // Listing needs no author and writes nothing; --json gives the items and the counts.
    r = await runCli(dir, ["subtask", "alpha", ids.a2, "--json"]);
    assert.equal(r.code, 0);
    assert.deepEqual(JSON.parse(r.out[0]), {
      board: "alpha",
      id: ids.a2,
      subtasks: { done: 1, total: 3 },
      items: [
        { n: 1, done: false, text: "write the parser" },
        { n: 2, done: false, text: "render boxes" },
        { n: 3, done: true, text: "ship" },
      ],
    });

    // Agent progress resets staleness: every change is a card.edit in the author's log.
    assert.deepEqual(await eventKinds(dir, "alpha", "agent-1"), ["card.edit", "card.edit", "card.edit", "card.edit", "card.edit", "card.edit"]);
  });
});

Deno.test("riftboard subtask — changes only that item's line, so a browser edit elsewhere survives", async () => {
  await withFixture(async ({ dir, ids }) => {
    const cardPath = `${dir}/alpha/tickets/${ids.a1}/card.md`;
    await Deno.writeTextFile(cardPath, "# a1\n\n## Subtasks\n\n- [ ] one\n- [ ] two\n");
    const io: Io = {
      env: { HOME: dir },
      out: () => {},
      err: () => {},
      readStdin: () => Promise.resolve(""),
      readFile: (p) => Deno.readTextFile(p),
      readBytes: (p) => Deno.readFile(p),
      readConfig: () => null,
    };
    // A browser edit synced in before the CLI runs: a new line and a ticked item.
    await Deno.writeTextFile(cardPath, "# a1\n\nBrowser note.\n\n## Subtasks\n\n- [x] one\n- [ ] two\n");
    assert.equal(await run(["--dir", dir, "subtask", "alpha", ids.a1, "done", "two", "--author", "agent-1"], io), 0);
    assert.equal(await Deno.readTextFile(cardPath), "# a1\n\nBrowser note.\n\n## Subtasks\n\n- [x] one\n- [x] two\n");
  });
});

Deno.test("riftboard subtask — errors: usage (code 2), a bad <n|text> (code 1, nothing written), no author", async () => {
  await withFixture(async ({ dir, ids }) => {
    const cardPath = `${dir}/alpha/tickets/${ids.a1}/card.md`;
    await Deno.writeTextFile(cardPath, "# a1\n\n- [ ] write docs\n- [ ] write tests\n");
    const before = await Deno.readTextFile(cardPath);
    const author = ["--author", "agent-1"];
    assert.equal((await runCli(dir, ["subtask", "alpha"])).code, 2);
    assert.equal((await runCli(dir, ["subtask", "alpha", ids.a1, "frob", "x", ...author])).code, 2);
    assert.equal((await runCli(dir, ["subtask", "alpha", ids.a1, "add", ...author])).code, 2);
    assert.equal((await runCli(dir, ["subtask", "alpha", ids.a1, "done", ...author])).code, 2);
    let r = await runCli(dir, ["subtask", "alpha", ids.a1, "done", "3", ...author]);
    assert.equal(r.code, 1);
    assert.match(r.err[0], /no subtask 3 \(there are 2\)/);
    r = await runCli(dir, ["subtask", "alpha", ids.a1, "done", "write", ...author]);
    assert.equal(r.code, 1);
    assert.match(r.err[0], /matches subtasks 1, 2: give its number/);
    r = await runCli(dir, ["subtask", "alpha", ids.a1, "done", "1"]);
    assert.equal(r.code, 1);
    assert.match(r.err.join("\n"), /author/);
    assert.equal(await Deno.readTextFile(cardPath), before);
    r = await runCli(dir, ["subtask", "alpha", "tk_nope", ...author]);
    assert.equal(r.code, 1);
  });
});

Deno.test("riftboard show / list / --json — subtask progress", async () => {
  await withFixture(async ({ dir, ids }) => {
    await Deno.writeTextFile(`${dir}/alpha/tickets/${ids.a1}/card.md`, "# a1\n\n## Subtasks\n\n- [x] a\n- [x] b\n- [ ] c\n");
    let r = await runCli(dir, ["show", "alpha", ids.a1]);
    assert.ok(r.out.includes("subtasks: 2/3"), r.out.join("\n"));
    r = await runCli(dir, ["show", "alpha", ids.a2]);
    assert.ok(r.out.includes("subtasks: (none)"), r.out.join("\n"));
    r = await runCli(dir, ["list", "alpha", "--column", "Todo"]);
    assert.equal(r.out[0], `alpha/${ids.a1}  [Todo]  ·  a1  [2/3]  #ungroomed`);
    assert.equal(r.out[1], `alpha/${ids.a2}  [Todo]  ·  a2`);
    r = await runCli(dir, ["list", "alpha", "--column", "Todo", "--json"]);
    assert.deepEqual(JSON.parse(r.out[0]).subtasks, { done: 2, total: 3 });
    assert.deepEqual(JSON.parse(r.out[1]).subtasks, { done: 0, total: 0 });
    r = await runCli(dir, ["show", "alpha", ids.a1, "--json"]);
    assert.deepEqual(JSON.parse(r.out[0]).subtasks, { done: 2, total: 3 });
  });
});

Deno.test("riftboard — edit, move and comment log events in the author's log (they reset staleness)", async () => {
  await withFixture(async ({ dir, ids }) => {
    const author = ["--author", "agent-2"];
    await runCli(dir, ["edit", "alpha", ids.a1, "--title", "a1 renamed", ...author]);
    await runCli(dir, ["move", "alpha", ids.a1, "Doing", ...author]);
    await runCli(dir, ["comment", "alpha", ids.a1, "started", ...author]);
    assert.deepEqual(await eventKinds(dir, "alpha", "agent-2"), ["card.edit", "card.move", "comment.add"]);
  });
});

Deno.test("riftboard link — prints the card's web link (?b=<board>&card=<id>, no secret) on the default or configured app URL", async () => {
  await withFixture(async ({ dir, ids }) => {
    const def = await runCli(dir, ["link", "alpha", ids.a1]);
    assert.equal(def.code, 0, def.err.join("\n"));
    assert.deepEqual(def.out, [`https://riftboard.rat-catfish.ts.net/?b=alpha&card=${ids.a1}`]);
    assert.equal(def.out[0].includes("#"), false);

    const env = await runCli(dir, ["link", "beta", ids.b1], "", { RIFTBOARD_WEB_URL: "http://localhost:5173/app/" });
    assert.deepEqual(env.out, [`http://localhost:5173/app/?b=beta&card=${ids.b1}`]);

    await Deno.mkdir(`${dir}/.config/riftboard`, { recursive: true });
    await Deno.writeTextFile(`${dir}/.config/riftboard/config.toml`, 'web_url = "https://boards.example"\n');
    const cfg = await runCli(dir, ["--json", "link", "alpha", ids.a2]);
    assert.deepEqual(JSON.parse(cfg.out[0]), { board: "alpha", id: ids.a2, url: `https://boards.example/?b=alpha&card=${ids.a2}` });
    // The env beats the config file.
    const both = await runCli(dir, ["link", "alpha", ids.a2], "", { RIFTBOARD_WEB_URL: "https://env.example" });
    assert.deepEqual(both.out, [`https://env.example/?b=alpha&card=${ids.a2}`]);
  });
});

Deno.test("riftboard link — a missing card or board, a bad app URL, or missing args fail", async () => {
  await withFixture(async ({ dir, ids }) => {
    const missing = await runCli(dir, ["link", "alpha", "tk_00000000"]);
    assert.equal(missing.code, 1);
    assert.match(missing.err.join("\n"), /no card tk_00000000 in alpha/);
    assert.equal((await runCli(dir, ["link", "nope", ids.a1])).code, 1);
    const badUrl = await runCli(dir, ["link", "alpha", ids.a1], "", { RIFTBOARD_WEB_URL: "not a url" });
    assert.equal(badUrl.code, 1);
    assert.match(badUrl.err.join("\n"), /isn't a URL/);
    assert.equal((await runCli(dir, ["link", "alpha"])).code, 2);
  });
});

Deno.test("riftboard link — fp=<the first 8 hex of the topic> when riftpipe keeps exactly one topic in the board dir", async () => {
  await withFixture(async ({ dir, ids }) => {
    const topic = "0123456789abcdef".repeat(4);
    await Deno.mkdir(`${dir}/alpha/.riftpipe-sync/${topic}`, { recursive: true });
    const one = await runCli(dir, ["link", "alpha", ids.a1]);
    assert.equal(one.code, 0, one.err.join("\n"));
    assert.deepEqual(one.out, [`https://riftboard.rat-catfish.ts.net/?b=alpha&fp=01234567&card=${ids.a1}`]);
    const json = await runCli(dir, ["--json", "link", "alpha", ids.a1]);
    assert.deepEqual(JSON.parse(json.out[0]), {
      board: "alpha",
      id: ids.a1,
      url: `https://riftboard.rat-catfish.ts.net/?b=alpha&fp=01234567&card=${ids.a1}`,
    });
    // beta has no records dir: no fp.
    assert.deepEqual((await runCli(dir, ["link", "beta", ids.b1])).out, [`https://riftboard.rat-catfish.ts.net/?b=beta&card=${ids.b1}`]);
    // Two topics (the dir held another board once): which is current is unknown, so no fp.
    await Deno.mkdir(`${dir}/alpha/.riftpipe-sync/${"f".repeat(64)}`);
    assert.deepEqual((await runCli(dir, ["link", "alpha", ids.a1])).out, [`https://riftboard.rat-catfish.ts.net/?b=alpha&card=${ids.a1}`]);
  });
});

Deno.test("riftboard archive — every Done card; list/--done, show, boards and reopen read the archive", async () => {
  await withFixture(async ({ dir, ids: { a3 } }) => {
    const archived = await runCli(dir, ["archive", "alpha", "--author", "agent-1"]);
    assert.equal(archived.code, 0, archived.err.join("\n"));
    assert.deepEqual(archived.out, [`archived alpha/${a3}  a3`]);

    assert.ok((await Deno.stat(`${dir}/alpha/archive/${a3}/card.md`)).isFile);
    await assert.rejects(() => Deno.stat(`${dir}/alpha/tickets/${a3}/card.md`));

    const list = await runCli(dir, ["list", "alpha"]);
    assert.equal(list.out.length, 2);
    assert.ok(!list.out.some((l) => l.includes(a3)));

    const listDone = await runCli(dir, ["list", "alpha", "--done"]);
    assert.deepEqual(listDone.out, [`alpha/${a3}  [Done · archived]  ✓  a3`]);
    const listDoneJson = await runCli(dir, ["list", "alpha", "--done", "--json"]);
    assert.equal(JSON.parse(listDoneJson.out[0]).archived, true);

    const show = await runCli(dir, ["show", "alpha", a3]);
    assert.match(show.out[0], new RegExp(`^alpha/${a3}  \\[Done\\]  done  archived \\d{4}-\\d{2}-\\d{2}T`));
    const showJson = await runCli(dir, ["--json", "show", "alpha", a3]);
    const showParsed = JSON.parse(showJson.out[0]);
    assert.equal(showParsed.archived, true);
    assert.equal(typeof showParsed.archivedAt, "string");

    const boards = await runCli(dir, ["boards"]);
    assert.match(boards.out[0], /\(2 cards, 2 open, 1 archived\)  sync: not running, never synced$/);

    const reopened = await runCli(dir, ["reopen", "alpha", a3, "--author", "agent-1"]);
    assert.equal(reopened.code, 0, reopened.err.join("\n"));
    assert.deepEqual(reopened.out, [`alpha/${a3}  [Todo]  ·  a3`]);
    await assert.rejects(() => Deno.stat(`${dir}/alpha/archive/${a3}/card.md`));
    assert.ok((await Deno.stat(`${dir}/alpha/tickets/${a3}/card.md`)).isFile);

    assert.deepEqual(await eventKinds(dir, "alpha", "agent-1"), ["card.archive", "card.unarchive"]);
  });
});

Deno.test("riftboard archive <id> — one card; not done, already archived, empty Done", async () => {
  await withFixture(async ({ dir, ids: { a1, a3 } }) => {
    const notDone = await runCli(dir, ["archive", "alpha", a1, "--author", "agent-1"]);
    assert.equal(notDone.code, 1);
    assert.match(notDone.err[0], /not the Done column/);
    assert.ok((await Deno.stat(`${dir}/alpha/tickets/${a1}/card.md`)).isFile);

    const one = await runCli(dir, ["archive", "alpha", a3, "--author", "agent-1"]);
    assert.equal(one.code, 0, one.err.join("\n"));
    const again = await runCli(dir, ["archive", "alpha", a3, "--author", "agent-1"]);
    assert.equal(again.code, 1);
    assert.match(again.err[0], /already archived/);

    const empty = await runCli(dir, ["archive", "alpha", "--author", "agent-1"]);
    assert.equal(empty.code, 0, empty.err.join("\n"));
    assert.deepEqual(empty.out, ["nothing to archive: alpha's Done column is empty"]);

    const noAuthor = await runCli(dir, ["archive", "alpha"]);
    assert.equal(noAuthor.code, 1);
    assert.match(noAuthor.err[0], /set --author/);
  });
});

Deno.test("riftboard on an archived card — writes say it is archived", async () => {
  await withFixture(async ({ dir, ids: { a3 } }) => {
    const archived = await runCli(dir, ["archive", "alpha", a3, "--author", "agent-1"]);
    assert.equal(archived.code, 0, archived.err.join("\n"));

    for (
      const args of [
        ["move", "alpha", a3, "Todo"],
        ["tag", "alpha", a3, "x"],
        ["comment", "alpha", a3, "hi"],
        ["edit", "alpha", a3, "--title", "X"],
        ["done", "alpha", a3],
      ]
    ) {
      const r = await runCli(dir, [...args, "--author", "agent-1"]);
      assert.equal(r.code, 1, args.join(" "));
      assert.match(r.err[0], new RegExp(`${a3} is archived in alpha — riftboard reopen alpha ${a3} brings it back`));
    }

    const linked = await runCli(dir, ["link", "alpha", a3]);
    assert.equal(linked.code, 0, linked.err.join("\n"));
    assert.ok(linked.out[0].endsWith(`?b=alpha&card=${a3}`));
  });
});

Deno.test("riftboard show / list --done — an archived card's updated counts a late tickets/<id>/ edit", async () => {
  await withFixture(async ({ dir, ids: { a3 } }) => {
    assert.equal((await runCli(dir, ["archive", "alpha", a3, "--author", "agent-1"])).code, 0);
    const old = new Date("2020-01-01T00:00:00.000Z");
    for (const f of ["card.md", "row.toml"]) await Deno.utime(`${dir}/alpha/archive/${a3}/${f}`, old, old);
    const late = new Date("2030-01-01T00:00:00.000Z");
    await Deno.mkdir(`${dir}/alpha/tickets/${a3}`, { recursive: true });
    await Deno.writeTextFile(`${dir}/alpha/tickets/${a3}/card.md`, "# a3 late\n");
    await Deno.utime(`${dir}/alpha/tickets/${a3}/card.md`, late, late);
    const show = JSON.parse((await runCli(dir, ["--json", "show", "alpha", a3])).out[0]);
    assert.equal(show.updated, late.toISOString());
    const list = JSON.parse((await runCli(dir, ["list", "alpha", "--done", "--json"])).out[0]);
    assert.equal(list.updated, late.toISOString());
  });
});

Deno.test("riftboard create --assign / edit --assign / --unassign — the row's assignee field, card.assign events, show and --json", async () => {
  await withFixture(async ({ dir, ids }) => {
    const author = ["--author", "agent-1"];
    let r = await runCli(dir, ["create", "alpha", "--title", "for unseen", "--assign", "  unseen ", ...author]);
    assert.equal(r.code, 0, r.err.join("\n"));
    assert.match(r.out[0], /  ·  for unseen  @unseen  #ungroomed$/);
    const id = r.out[0].match(/^alpha\/(\S+)/)?.[1];
    assert.ok(id);
    assert.ok((await Deno.readTextFile(`${dir}/alpha/tickets/${id}/row.toml`)).includes(`assignee = "unseen"`));

    const rowPath = `${dir}/alpha/tickets/${ids.a1}/row.toml`;
    r = await runCli(dir, ["edit", "alpha", ids.a1, "--assign", "pi riftpipe 2", "--json", ...author]);
    assert.equal(r.code, 0, r.err.join("\n"));
    assert.equal(JSON.parse(r.out[0]).assignee, "pi riftpipe 2");
    assert.ok((await Deno.readTextFile(rowPath)).includes(`assignee = "pi riftpipe 2"`));

    r = await runCli(dir, ["show", "alpha", ids.a1]);
    assert.ok(r.out.includes("assignee: pi riftpipe 2"), r.out.join("\n"));

    // Re-assigning to the same name changes nothing and logs nothing.
    r = await runCli(dir, ["edit", "alpha", ids.a1, "--assign", "pi riftpipe 2", ...author]);
    assert.equal(r.code, 0, r.err.join("\n"));

    r = await runCli(dir, ["edit", "alpha", ids.a1, "--unassign", "--json", ...author]);
    assert.equal(r.code, 0, r.err.join("\n"));
    assert.equal(JSON.parse(r.out[0]).assignee, null);
    assert.ok(!(await Deno.readTextFile(rowPath)).includes("assignee"));
    r = await runCli(dir, ["show", "alpha", ids.a1]);
    assert.ok(r.out.includes("assignee: (none)"), r.out.join("\n"));

    const device = await deviceIdFor("agent-1", await installId({ HOME: dir }));
    const lines = (await Deno.readTextFile(`${dir}/alpha/events/${device}.jsonl`)).trim().split("\n").map((l) => JSON.parse(l));
    assert.equal(lines.find((l) => l.kind === "card.create").assignee, "unseen");
    assert.deepEqual(
      lines.filter((l) => l.kind === "card.assign").map((l) => [l.id, l.assignee]),
      [[ids.a1, "pi riftpipe 2"], [ids.a1, null]],
    );
  });
});

Deno.test("riftboard list --assignee — any of the names given, exact; the field in every --json row", async () => {
  await withFixture(async ({ dir, ids }) => {
    const author = ["--author", "agent-1"];
    assert.equal((await runCli(dir, ["edit", "alpha", ids.a1, "--assign", "everyone", ...author])).code, 0);
    assert.equal((await runCli(dir, ["edit", "beta", ids.b1, "--assign", "alpha", ...author])).code, 0);

    let r = await runCli(dir, ["list", "--assignee", "everyone", "--json"]);
    assert.equal(r.code, 0, r.err.join("\n"));
    assert.deepEqual(r.out.map((l) => JSON.parse(l).id), [ids.a1]);
    r = await runCli(dir, ["list", "--assignee", "everyone", "--assignee", "alpha"]);
    assert.deepEqual(r.out.map((l) => l.split(/\s+/)[0]), [`alpha/${ids.a1}`, `beta/${ids.b1}`]);
    r = await runCli(dir, ["list", "--assignee", "Everyone"]);
    assert.deepEqual(r.out, []);

    r = await runCli(dir, ["list", "alpha", "--json"]);
    assert.deepEqual(r.out.map((l) => JSON.parse(l).assignee), ["everyone", null, null]);
  });
});

Deno.test("riftboard --assign errors — usage (code 2) or a bad name (code 1), nothing written", async () => {
  await withFixture(async ({ dir, ids }) => {
    const author = ["--author", "agent-1"];
    const rowPath = `${dir}/alpha/tickets/${ids.a1}/row.toml`;
    const before = await Deno.readTextFile(rowPath);
    const cases: [string[], number][] = [
      [["edit", "alpha", ids.a1, "--assign", "x", "--unassign"], 2],
      [["edit", "alpha", ids.a1, "--assign", "  "], 2],
      [["edit", "alpha", ids.a1, "--title", "T", "--assign", "x".repeat(65)], 1],
      [["edit", "alpha", ids.a1, "--title", "T", "--assign", "a\u0007b"], 1],
      [["create", "alpha", "--title", "c", "--unassign"], 2],
      [["list", "--assignee", ""], 2],
    ];
    for (const [args, want] of cases) {
      const { code } = await runCli(dir, [...args, ...author]);
      assert.equal(code, want, args.join(" "));
    }
    assert.equal(await Deno.readTextFile(rowPath), before);
    assert.equal((await runCli(dir, ["list", "alpha"])).out.length, 3, "a failed create made a card");
  });
});

/** Make `dir/<slug>` look like a running, connected (or not) riftpipe peer: hold its peer lock and
 *  write its `.riftpipe-sync.json`. Returns the lock, to close when done. */
async function fakePeer(dir: string, slug: string, sync: Record<string, unknown>): Promise<Deno.FsFile> {
  await Deno.writeTextFile(`${dir}/${slug}/.riftpipe-sync.json`, JSON.stringify({ version: 1, pid: 1, since: 1, ...sync }));
  const lock = await Deno.open(`${dir}/${slug}/.riftpipe-peer.lock`, { read: true, write: true, create: true });
  await lock.lock(true);
  return lock;
}

Deno.test("riftboard write — no riftpipe peer: still writes (code 0), warns on stderr", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code, out, err } = await runCli(dir, ["tag", "alpha", ids.a2, "x", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.match(out[0], /^alpha\//);
    assert.deepEqual(err, [
      "saved here; not synced yet: no riftpipe peer is running on this board (riftpipe boards join, then riftpipe boards run); never synced with a peer",
    ]);
  });
});

Deno.test("riftboard write — listed board, boards run not running: says so", async () => {
  await withFixture(async ({ dir, ids }) => {
    const cfg = `${dir}/.cfg`; // a dot dir: never taken for a board
    await Deno.mkdir(cfg);
    await Deno.writeTextFile(`${cfg}/boards.toml`, `version = 1\n\n[[board]]\nslug = "alpha"\ndir = "${dir}/alpha"\nrole = "join"\n`);
    await Deno.writeTextFile(`${cfg}/boards-run.lock`, "");
    const { code, err } = await runCli(dir, ["comment", "alpha", ids.a1, "hi", "--author", "agent-1"], "", { RIFTPIPE_CONFIG_DIR: cfg });
    assert.equal(code, 0);
    assert.equal(err.length, 1);
    assert.match(err[0], /^saved here; not synced yet: riftpipe boards run isn't running here/);
  });
});

Deno.test("riftboard write — connected peer: one 'sync: connected' line; read commands print none", async () => {
  await withFixture(async ({ dir, ids }) => {
    const lock = await fakePeer(dir, "alpha", { state: "connected", peers: 2, connectedSince: 1, lastPeerAt: null, blocked: null });
    try {
      const w = await runCli(dir, ["move", "alpha", ids.a1, "Done", "--author", "agent-1", "--json"]);
      assert.equal(w.code, 0);
      assert.equal(JSON.parse(w.out[0]).id, ids.a1, "stdout stays the card JSON");
      assert.deepEqual(w.err, ["sync: connected to 2 peers; this edit goes out now"]);
      const sub = await runCli(dir, ["subtask", "alpha", ids.a2, "add", "step", "--author", "agent-1"]);
      assert.deepEqual(sub.err, ["sync: connected to 2 peers; this edit goes out now"]);
      for (const args of [["list", "alpha"], ["show", "alpha", ids.a1], ["subtask", "alpha", ids.a2]]) {
        const r = await runCli(dir, args);
        assert.equal(r.code, 0);
        assert.deepEqual(r.err, [], `${args.join(" ")} prints no sync line`);
      }
    } finally {
      lock.close();
    }
  });
});

Deno.test("riftboard write — running peer with no neighbor, or held edits: warns why", async () => {
  await withFixture(async ({ dir, ids }) => {
    const lastPeerAt = Math.floor(Date.now() / 1000) - 600;
    const lock = await fakePeer(dir, "alpha", { state: "reconnecting", peers: 0, connectedSince: null, lastPeerAt, blocked: null });
    try {
      const { code, err } = await runCli(dir, ["done", "alpha", ids.a2, "--author", "agent-1"]);
      assert.equal(code, 0);
      assert.deepEqual(err, ["saved here; not synced yet: no peer connected, last synced 10m ago; it goes out when one connects"]);
    } finally {
      lock.close();
    }
    const held = await fakePeer(dir, "alpha", { state: "connected", peers: 1, connectedSince: 1, lastPeerAt: null, blocked: "not-approved" });
    try {
      const { err } = await runCli(dir, ["reopen", "alpha", ids.a2, "--author", "agent-1"]);
      assert.deepEqual(err, ["saved here; not synced yet: this device isn't approved on this board yet; approve it in the browser"]);
    } finally {
      held.close();
    }
  });
});

Deno.test("riftboard create — one sync line on stderr, the card line alone on stdout", async () => {
  await withFixture(async ({ dir }) => {
    const lock = await fakePeer(dir, "alpha", { state: "connected", peers: 1, connectedSince: 1, lastPeerAt: null, blocked: null });
    try {
      const { code, out, err } = await runCli(dir, ["create", "alpha", "--title", "n", "--author", "agent-1"]);
      assert.equal(code, 0);
      assert.equal(out.length, 1);
      assert.match(out[0], /^alpha\//);
      assert.deepEqual(err, ["sync: connected to 1 peer; this edit goes out now"]);
    } finally {
      lock.close();
    }
  });
});

Deno.test("riftboard write — an old riftpipe (boards-run.json, no lock files): says it's too old, nothing to install", async () => {
  await withFixture(async ({ dir, ids }) => {
    const cfg = `${dir}/.cfg`;
    await Deno.mkdir(cfg);
    await Deno.writeTextFile(`${cfg}/boards-run.json`, '{"pid":874,"ts":1,"boards":{"alpha":{"state":"running","since":1,"error":null}}}');
    const { code, err } = await runCli(dir, ["tag", "alpha", ids.a2, "x", "--author", "agent-1"], "", { RIFTPIPE_CONFIG_DIR: cfg });
    assert.equal(code, 0);
    assert.deepEqual(err, ["saved here; not synced yet: riftpipe on this machine is too old to report sync state"]);
    const boards = await runCli(dir, ["boards"], "", { RIFTPIPE_CONFIG_DIR: cfg });
    assert.match(boards.out[0], /  sync: unknown \(update riftpipe\)$/);
  });
});

Deno.test("riftboard archive — a sync line when it moved cards, none when there was nothing to archive", async () => {
  await withFixture(async ({ dir }) => {
    const lock = await fakePeer(dir, "alpha", { state: "connected", peers: 1, connectedSince: 1, lastPeerAt: null, blocked: null });
    try {
      const archived = await runCli(dir, ["archive", "alpha", "--author", "agent-1"]);
      assert.equal(archived.code, 0);
      assert.deepEqual(archived.err, ["sync: connected to 1 peer; this edit goes out now"]);
      const empty = await runCli(dir, ["archive", "alpha", "--author", "agent-1"]);
      assert.equal(empty.code, 0);
      assert.deepEqual(empty.out, ["nothing to archive: alpha's Done column is empty"]);
      assert.deepEqual(empty.err, [], "nothing written: no sync line");
    } finally {
      lock.close();
    }
  });
});

Deno.test("riftboard write — a peer syncing the whole boards folder counts (parent dir)", async () => {
  await withFixture(async ({ dir, ids }) => {
    await Deno.writeTextFile(`${dir}/.riftpipe-sync.json`, JSON.stringify({ state: "connected", peers: 1, connectedSince: 1, lastPeerAt: null, blocked: null }));
    const lock = await Deno.open(`${dir}/.riftpipe-peer.lock`, { read: true, write: true, create: true });
    await lock.lock(true);
    try {
      const { err } = await runCli(dir, ["tag", "beta", ids.b1, "y", "--author", "agent-1"]);
      assert.deepEqual(err, ["sync: connected to 1 peer; this edit goes out now"]);
    } finally {
      lock.close();
    }
  });
});

Deno.test("riftboard boards — shows each board's sync state; --json has it as an object", async () => {
  await withFixture(async ({ dir }) => {
    const lock = await fakePeer(dir, "alpha", { state: "connected", peers: 1, connectedSince: 1, lastPeerAt: null, blocked: null });
    try {
      const { code, out } = await runCli(dir, ["boards"]);
      assert.equal(code, 0);
      assert.match(out[0], /^alpha\s+Alpha\s+\(3 cards, 2 open\)  sync: synced \(1 peer\)$/);
      assert.match(out[1], /^beta\s+Beta\s+\(1 cards, 1 open\)  sync: not running, never synced$/);
      const j = await runCli(dir, ["boards", "--json"]);
      const alpha = JSON.parse(j.out[0]);
      assert.equal(alpha.sync.state, "synced");
      assert.equal(alpha.sync.ok, true);
      assert.equal(alpha.sync.peers, 1);
      assert.match(alpha.sync.lastSync, /^\d{4}-\d\d-\d\dT/);
      assert.equal(alpha.sync.why, null);
      const beta = JSON.parse(j.out[1]);
      assert.deepEqual(
        { state: beta.sync.state, ok: beta.sync.ok, lastSync: beta.sync.lastSync },
        { state: "stopped", ok: false, lastSync: null },
      );
    } finally {
      lock.close();
    }
  });
});
