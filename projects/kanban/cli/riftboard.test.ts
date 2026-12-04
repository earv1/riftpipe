import assert from "node:assert/strict";
import { deviceIdFor, installId } from "./cliEvents.ts";
import { createBoard } from "../src/boardCore.ts";
import { subdirFs } from "../src/boardFs.ts";
import { isValidProjectSlug } from "../src/projects.ts";
import { denoFs } from "./denoFs.ts";
import { run, type Io } from "./riftboard.ts";

interface Fixture {
  dir: string;
  ids: { a1: string; a2: string; a3: string; b1: string };
}

async function makeFixture(): Promise<Fixture> {
  const dir = await Deno.makeTempDir();
  const fs = denoFs(dir);
  const board = createBoard({
    fs,
    fsOf: (p) => {
      if (!isValidProjectSlug(p)) throw new Error(`invalid project “${p}”`);
      return subdirFs(fs, p);
    },
    boardId: () => "fixture",
    logEvent: async () => {},
  });
  await board.createProject("alpha", "Alpha");
  await board.createProject("beta", "Beta");
  const a1 = await board.addCard("alpha", "Todo", "a1", { tags: ["ungroomed"] });
  const a2 = await board.addCard("alpha", "Todo", "a2");
  const a3 = await board.addCard("alpha", "Doing", "a3");
  await board.patchCard("alpha", a3.id, { done: true });
  const b1 = await board.addCard("beta", "Todo", "b1");
  return { dir, ids: { a1: a1.id, a2: a2.id, a3: a3.id, b1: b1.id } };
}

async function runCli(
  dir: string,
  args: string[],
  stdin = "",
): Promise<{ code: number; out: string[]; err: string[] }> {
  const out: string[] = [];
  const err: string[] = [];
  const io: Io = {
    env: { HOME: dir },
    out: (s) => out.push(s),
    err: (s) => err.push(s),
    readStdin: () => Promise.resolve(stdin),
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

Deno.test("riftboard project create — board.md, event, then usable", async () => {
  await withFixture(async ({ dir }) => {
    const { code } = await runCli(dir, [
      "project",
      "create",
      "gamma",
      "--title",
      "Gamma App",
      "--columns",
      "Backlog, Now",
      "--author",
      "agent-1",
    ]);
    assert.equal(code, 0);
    assert.equal(await Deno.readTextFile(`${dir}/gamma/board.md`), "# Gamma App\n\n- Backlog\n- Now\n");

    const device = await deviceIdFor("agent-1", await installId({ HOME: dir }));
    const lines = (await Deno.readTextFile(`${dir}/gamma/events/${device}.jsonl`)).trim().split("\n").map((l) => JSON.parse(l));
    assert.equal(lines.length, 1);
    assert.equal(lines[0].kind, "project.create");
    assert.equal(lines[0].title, "Gamma App");
    assert.deepEqual(lines[0].columns, ["Backlog", "Now"]);
    assert.equal(lines[0].author, "agent-1");

    const { out: projectsOut } = await runCli(dir, ["projects"]);
    assert.ok(projectsOut.some((l) => l.startsWith("gamma")));

    const { code: createCode } = await runCli(dir, ["create", "gamma", "--title", "x", "--column", "Now", "--author", "agent-1"]);
    assert.equal(createCode, 0);
  });
});

Deno.test("riftboard project create delta — default columns", async () => {
  await withFixture(async ({ dir }) => {
    const { code } = await runCli(dir, ["project", "create", "delta", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.equal(await Deno.readTextFile(`${dir}/delta/board.md`), "# delta\n\n- Todo\n- Doing\n- Done\n");
  });
});

Deno.test("riftboard project create — errors", async () => {
  await withFixture(async ({ dir }) => {
    const { code: already } = await runCli(dir, ["project", "create", "alpha", "--author", "agent-1"]);
    assert.equal(already, 1);

    const { code: bad } = await runCli(dir, ["project", "create", "Bad", "--author", "agent-1"]);
    assert.equal(bad, 1);

    const { code: reserved } = await runCli(dir, ["project", "create", "events", "--author", "agent-1"]);
    assert.equal(reserved, 1);

    const { code: dupColumn } = await runCli(dir, ["project", "create", "x", "--columns", "A,A", "--author", "agent-1"]);
    assert.equal(dupColumn, 1);

    const { code: noSlug } = await runCli(dir, ["project", "create", "--author", "agent-1"]);
    assert.equal(noSlug, 2);

    const { code: noAuthor, err } = await runCli(dir, ["project", "create", "zeta"]);
    assert.equal(noAuthor, 1);
    assert.match(err.join("\n"), /set --author/);
  });
});

Deno.test("riftboard project rename", async () => {
  await withFixture(async ({ dir }) => {
    const { code } = await runCli(dir, ["project", "rename", "alpha", "--title", "Alpha 2", "--author", "agent-1"]);
    assert.equal(code, 0);
    const text = await Deno.readTextFile(`${dir}/alpha/board.md`);
    assert.ok(text.startsWith("# Alpha 2\n"));
    assert.ok(text.includes("- Todo"));

    const device = await deviceIdFor("agent-1", await installId({ HOME: dir }));
    const lines = (await Deno.readTextFile(`${dir}/alpha/events/${device}.jsonl`)).trim().split("\n").map((l) => JSON.parse(l));
    assert.ok(lines.some((l) => l.kind === "project.rename"));

    const { code: noTitle } = await runCli(dir, ["project", "rename", "alpha", "--author", "agent-1"]);
    assert.equal(noTitle, 2);

    const { code: noProject } = await runCli(dir, ["project", "rename", "nope", "--title", "x", "--author", "agent-1"]);
    assert.equal(noProject, 1);
  });
});

Deno.test("riftboard project — no / unknown sub-command, code 2", async () => {
  await withFixture(async ({ dir }) => {
    const { code: none } = await runCli(dir, ["project", "--author", "agent-1"]);
    assert.equal(none, 2);
    const { code: unknown } = await runCli(dir, ["project", "delete", "alpha", "--author", "agent-1"]);
    assert.equal(unknown, 2);
  });
});

Deno.test("riftboard migrate — moves the root board into a project", async () => {
  const dir = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${dir}/tickets/tk_old00001`, { recursive: true });
    await Deno.writeTextFile(`${dir}/board.md`, "# Old Thing\n\n- Todo\n");
    await Deno.writeTextFile(`${dir}/tickets/tk_old00001/card.md`, "# old\n");
    await Deno.writeTextFile(`${dir}/tickets/tk_old00001/row.toml`, 'column = "Todo"\ndone = false\nposition = 0\n');
    await Deno.writeTextFile(`${dir}/votes.wal`, "x\n");

    const { code: listCode, err: listErr } = await runCli(dir, ["list", "--all", "--author", "agent-1"]);
    assert.equal(listCode, 0);
    assert.match(listErr.join("\n"), /riftboard migrate/);

    const { code, out } = await runCli(dir, ["migrate", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.equal(out[0], "migrated the root board into old-thing (1 card)");
    assert.match(out[1], /^root votes\.wal left in place/);

    assert.equal(await Deno.readTextFile(`${dir}/old-thing/board.md`), "# Old Thing\n\n- Todo\n");
    assert.equal(await Deno.readTextFile(`${dir}/old-thing/tickets/tk_old00001/card.md`), "# old\n");
    await assert.rejects(() => Deno.stat(`${dir}/board.md`));
    await assert.rejects(() => Deno.stat(`${dir}/tickets/tk_old00001`));
    await Deno.stat(`${dir}/votes.wal`); // still there

    const device = await deviceIdFor("agent-1", await installId({ HOME: dir }));
    const lines = (await Deno.readTextFile(`${dir}/old-thing/events/${device}.jsonl`)).trim().split("\n").map((l) => JSON.parse(l));
    const migrated = lines.find((l) => l.kind === "project.migrate");
    assert.equal(migrated.title, "Old Thing");
    assert.equal(migrated.cards, 1);

    const { code: again, out: againOut } = await runCli(dir, ["migrate", "--author", "agent-1"]);
    assert.equal(again, 0);
    assert.deepEqual(againOut, ["nothing to migrate"]);

    const { err: cleanErr } = await runCli(dir, ["list", "--all", "--author", "agent-1"]);
    assert.deepEqual(cleanErr, []);
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
});

Deno.test("riftboard migrate — a stale root copy never overwrites the project that already has it", async () => {
  const dir = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${dir}/tickets/tk_old00001`, { recursive: true });
    await Deno.mkdir(`${dir}/old-thing/tickets/tk_old00001`, { recursive: true });
    await Deno.writeTextFile(`${dir}/old-thing/board.md`, "# Old Thing\n\n- Todo\n- Done\n");
    await Deno.writeTextFile(`${dir}/old-thing/tickets/tk_old00001/card.md`, "# old, edited since\n");
    await Deno.writeTextFile(`${dir}/old-thing/tickets/tk_old00001/row.toml`, 'column = "Done"\n');
    await Deno.writeTextFile(`${dir}/tickets/tk_old00001/card.md`, "# old\n");
    await Deno.writeTextFile(`${dir}/tickets/tk_old00001/row.toml`, 'column = "Todo"\n');

    const { code, out } = await runCli(dir, ["migrate", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.deepEqual(out, ["1 card already in a project: removed the root copy only"]);
    assert.equal(await Deno.readTextFile(`${dir}/old-thing/tickets/tk_old00001/card.md`), "# old, edited since\n");
    assert.equal(await Deno.readTextFile(`${dir}/old-thing/tickets/tk_old00001/row.toml`), 'column = "Done"\n');
    await assert.rejects(() => Deno.stat(`${dir}/tickets/tk_old00001`));
    await assert.rejects(() => Deno.stat(`${dir}/main`), "no main project is invented");
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
});

Deno.test("riftboard flatten — moves a project folder to the tree root", async () => {
  await withFixture(async ({ dir }) => {
    const { code, out } = await runCli(dir, ["flatten", "alpha", "--author", "t"]);
    assert.equal(code, 0);
    assert.match(out[0], /^moved 3 cards \(\d+ files\) from alpha\/ to the tree root$/);
    const rootBoard = await Deno.readTextFile(`${dir}/board.md`);
    assert.ok(rootBoard.startsWith("# Alpha"));

    const { code: listCode, out: listOut } = await runCli(dir, ["list", "--all"]);
    assert.equal(listCode, 0);
    assert.ok(!listOut.some((l) => l.startsWith("alpha/")));
    assert.equal(listOut.length, 1);

    const { code: projCode, out: projOut } = await runCli(dir, ["projects"]);
    assert.equal(projCode, 0);
    assert.equal(projOut.length, 1);
    assert.match(projOut[0], /^beta\s+/);
  });
});

Deno.test("riftboard flatten --tree — flattens a tree different from --dir", async () => {
  await withFixture(async ({ dir }) => {
    const other = await Deno.makeTempDir();
    try {
      const { code, out } = await runCli(other, ["flatten", "alpha", "--tree", dir, "--author", "t"]);
      assert.equal(code, 0);
      assert.match(out[0], /^moved 3 cards \(\d+ files\) from alpha\/ to the tree root$/);
      assert.ok((await Deno.readTextFile(`${dir}/board.md`)).startsWith("# Alpha"));
    } finally {
      await Deno.remove(other, { recursive: true });
    }
  });
});

Deno.test("riftboard flatten --tree — succeeds when default --dir does not exist, fails when --tree does not exist", async () => {
  await withFixture(async ({ dir }) => {
    const missingDefault = `${dir}-missing-default`;
    const missingTree = `${dir}-missing-tree`;

    const badTree = await runCli(dir, ["flatten", "alpha", "--tree", missingTree, "--author", "t"]);
    assert.equal(badTree.code, 1);
    assert.match(badTree.err[0], new RegExp(`no such directory ${missingTree}`));

    const ok = await runCli(missingDefault, ["flatten", "alpha", "--tree", dir, "--author", "t"]);
    assert.equal(ok.code, 0);
    assert.match(ok.out[0], /^moved 3 cards \(\d+ files\) from alpha\/ to the tree root$/);
  });
});

Deno.test("riftboard flatten — rejects reserved slug and reports already flattened when only votes.wal remains", async () => {
  await withFixture(async ({ dir }) => {
    const reserved = await runCli(dir, ["flatten", "tickets", "--author", "t"]);
    assert.equal(reserved.code, 1);
    assert.match(reserved.err[0], /invalid project slug/);

    await Deno.writeTextFile(`${dir}/alpha/votes.wal`, "vote\n");
    const first = await runCli(dir, ["flatten", "alpha", "--author", "t"]);
    assert.equal(first.code, 0);

    const eventsBefore = await Deno.readTextFile(`${dir}/events/d1.jsonl`).catch(() => "");
    const rerun = await runCli(dir, ["flatten", "alpha", "--author", "t"]);
    assert.equal(rerun.code, 0);
    assert.deepEqual(rerun.out, ["already flattened (votes.wal left in place)"]);
    const eventsAfter = await Deno.readTextFile(`${dir}/events/d1.jsonl`).catch(() => "");
    assert.equal(eventsAfter, eventsBefore);
  });
});

Deno.test("riftboard flatten — unreadable source file is kept, reported, and exits non-zero", async () => {
  await withFixture(async ({ dir }) => {
    const target = `${dir}/alpha/notes.txt`;
    await Deno.writeTextFile(target, "keep me\n");
    await Deno.chmod(target, 0o000);
    try {
      const res = await runCli(dir, ["flatten", "alpha", "--author", "t"]);
      assert.equal(res.code, 1);
      assert.match(res.err[0], /1 file\(s\) failed to copy and were left in alpha\//);
      await Deno.chmod(target, 0o644);
      assert.equal(await Deno.readTextFile(target), "keep me\n");
    } finally {
      await Deno.chmod(target, 0o644).catch(() => {});
    }
  });
});
