import assert from "node:assert/strict";
import { createBoard } from "../src/boardCore.ts";
import { denoFs } from "../cli/denoFs.ts";
import { ciKey, parseJunit, parseQuarantine, parseResultsTsv, report, type Options, type ReportIo, waitForSync } from "./report.ts";

type Board = ReturnType<typeof createBoard>;

async function withBoard(fn: (ctx: { dir: string; board: Board }) => Promise<void>): Promise<void> {
  const dir = await Deno.makeTempDir();
  try {
    const board = createBoard({ fsOf: (p) => denoFs(`${dir}/${p}`), boardId: () => "ci-test", logEvent: async () => {} });
    await board.initBoard("riftpipe", "Riftpipe");
    await fn({ dir, board });
  } finally {
    await Deno.remove(dir, { recursive: true });
  }
}

function makeIo(dir: string): { io: ReportIo; out: string[]; err: string[] } {
  const out: string[] = [];
  const err: string[] = [];
  return { io: { out: (s) => out.push(s), err: (s) => err.push(s), env: { HOME: dir } }, out, err };
}

interface RunFiles {
  junit?: string;
  tsv?: string;
  meta: Record<string, unknown>;
}

async function writeRun(dir: string, name: string, files: RunFiles): Promise<string> {
  const runDir = `${dir}/${name}`;
  await Deno.mkdir(runDir, { recursive: true });
  if (files.junit !== undefined) await Deno.writeTextFile(`${runDir}/junit.xml`, files.junit);
  if (files.tsv !== undefined) await Deno.writeTextFile(`${runDir}/results.tsv`, files.tsv);
  await Deno.writeTextFile(`${runDir}/meta.json`, JSON.stringify(files.meta));
  return runDir;
}

function baseOpts(dir: string, runDir: string, overrides: Partial<Options> = {}): Options {
  return {
    run: runDir,
    boards: dir,
    board: "riftpipe",
    state: `${dir}/history.json`,
    quarantine: `${dir}/quarantine.txt`,
    dryRun: false,
    waitSync: false,
    stableSecs: 1,
    capSecs: 2,
    ...overrides,
  };
}

async function snapshotDir(dir: string): Promise<Record<string, string>> {
  const out: Record<string, string> = {};
  async function walk(abs: string, rel: string): Promise<void> {
    try {
      for await (const e of Deno.readDir(abs)) {
        const childAbs = `${abs}/${e.name}`;
        const childRel = rel ? `${rel}/${e.name}` : e.name;
        if (e.isDirectory) await walk(childAbs, childRel);
        else out[childRel] = await Deno.readTextFile(childAbs);
      }
    } catch {
      // dir is absent — nothing to add
    }
  }
  await walk(dir, "");
  return out;
}

async function fileExists(p: string): Promise<boolean> {
  try {
    await Deno.stat(p);
    return true;
  } catch {
    return false;
  }
}

const META = { commit: "abc123", started: "t1", finished: "t1", seconds: { rust: 1, e2e: 2, web: 3 }, devImage: "dev1", out: "" };

Deno.test("parseJunit — ids, statuses, seconds, failure detail; a skipped case is left out", () => {
  const xml =
    `<testsuites><testsuite name="riftpipe::mesh"><testcase name="a" classname="riftpipe::mesh" time="1.5"/>` +
    `<testcase name="b" classname="riftpipe::mesh" time="2"><failure message="boom">panicked at x</failure></testcase>` +
    `<testcase name="c" classname="riftpipe::mesh" time="0.1"><skipped/></testcase></testsuite></testsuites>`;
  assert.deepEqual(parseJunit(xml), [
    { id: "riftpipe::mesh a", status: "pass", seconds: 1.5, detail: "" },
    { id: "riftpipe::mesh b", status: "fail", seconds: 2, detail: "panicked at x" },
  ]);
});

Deno.test("ciKey — ci-<10 hex>, stable for one id, differs between ids", async () => {
  const k1 = await ciKey("riftpipe::mesh a");
  const k2 = await ciKey("riftpipe::mesh a");
  const k3 = await ciKey("riftpipe::mesh b");
  assert.match(k1, /^ci-[0-9a-f]{10}$/);
  assert.equal(k1, k2);
  assert.notEqual(k1, k3);
});

Deno.test("parseResultsTsv — flaky counts as pass; a failing row's detail is its log's last lines", async () => {
  await withBoard(async ({ dir }) => {
    const runDir = `${dir}/run`;
    await Deno.mkdir(`${runDir}/e2e`, { recursive: true });
    await Deno.writeTextFile(`${runDir}/e2e/crud-smoke.log`, Array.from({ length: 25 }, (_, i) => `line ${i}`).join("\n"));
    const tsv = "e2e crud-smoke\tfail\t5\ne2e tags\tflaky\t3\ne2e board-list\tpass\t2\n";
    const results = parseResultsTsv(tsv, runDir);
    assert.deepEqual(results.map((r) => [r.id, r.status, r.seconds]), [
      ["e2e crud-smoke", "fail", 5],
      ["e2e tags", "pass", 3],
      ["e2e board-list", "pass", 2],
    ]);
    assert.equal(results[0].detail.split("\n").length, 20);
    assert.equal(results[0].detail.split("\n")[0], "line 5");
    assert.equal(results[1].detail, "");
  });
});

Deno.test("parseQuarantine — rust and e2e lines, comments and blanks skipped", () => {
  const text = `# a comment
rust  riftpipe        sync::tree::tests::safety_net_rescan_runs_once_per_interval  tk_f9e2710e
rust  riftpipe::mesh  mesh_rendezvous_joiner_finds_host_without_bootstrap          tk_55402343
e2e   -               subtasks                                                     tk_678c1b35

`;
  const q = parseQuarantine(text);
  assert.equal(q.get("riftpipe sync::tree::tests::safety_net_rescan_runs_once_per_interval"), "tk_f9e2710e");
  assert.equal(q.get("riftpipe::mesh mesh_rendezvous_joiner_finds_host_without_bootstrap"), "tk_55402343");
  assert.equal(q.get("e2e subtasks"), "tk_678c1b35");
  assert.equal(q.size, 3);
});

Deno.test("report — a new failure creates one card (test, ci, key, ungroomed); a repeat comments the same card", async () => {
  await withBoard(async ({ dir, board }) => {
    await Deno.writeTextFile(`${dir}/quarantine.txt`, "");
    const junit =
      `<testsuites><testsuite name="riftpipe::mesh"><testcase name="a" classname="riftpipe::mesh" time="1">` +
      `<failure message="x">boom</failure></testcase></testsuite></testsuites>`;
    const key = await ciKey("riftpipe::mesh a");
    const { io } = makeIo(dir);

    const run1 = await writeRun(dir, "run1", { junit, meta: META });
    assert.equal(await report(baseOpts(dir, run1), io), 0);
    const b1 = await board.getBoard("riftpipe");
    const found1 = b1.cards.filter((c) => c.tags.includes(key));
    assert.equal(found1.length, 1);
    assert.equal(found1[0].tags.includes("test"), true);
    assert.equal(found1[0].tags.includes("ci"), true);
    assert.equal(found1[0].tags.includes("ungroomed"), true);
    const detail1 = await board.getCardDetail("riftpipe", found1[0].id);
    assert.equal(detail1!.comments.length, 1);

    const run2 = await writeRun(dir, "run2", { junit, meta: { ...META, started: "t2" } });
    assert.equal(await report(baseOpts(dir, run2), io), 0);
    const b2 = await board.getBoard("riftpipe");
    const found2 = b2.cards.filter((c) => c.tags.includes(key));
    assert.equal(found2.length, 1);
    assert.equal(found2[0].id, found1[0].id);
    const detail2 = await board.getCardDetail("riftpipe", found2[0].id);
    assert.equal(detail2!.comments.length, 2);
  });
});

Deno.test("report — a Done card with the key is reopened and commented", async () => {
  await withBoard(async ({ dir, board }) => {
    const key = await ciKey("riftpipe::mesh done_case");
    const card = await board.addCard("riftpipe", "Todo", "Was failing", { tags: ["test", "ci", key] });
    await board.editCard("riftpipe", card.id, { done: true });
    await Deno.writeTextFile(`${dir}/quarantine.txt`, "");
    const junit =
      `<testsuites><testsuite name="riftpipe::mesh"><testcase name="done_case" classname="riftpipe::mesh" time="1">` +
      `<failure message="x">boom</failure></testcase></testsuite></testsuites>`;
    const run1 = await writeRun(dir, "run1", { junit, meta: META });
    const { io } = makeIo(dir);
    assert.equal(await report(baseOpts(dir, run1), io), 0);
    const b = await board.getBoard("riftpipe");
    const reopened = b.cards.find((c) => c.id === card.id)!;
    assert.equal(reopened.done, false);
    const detail = await board.getCardDetail("riftpipe", card.id);
    assert.equal(detail!.comments.length, 1);
  });
});

Deno.test("report — a quarantined failure comments on its card and adds the key tag, no new card", async () => {
  await withBoard(async ({ dir, board }) => {
    const card = await board.addCard("riftpipe", "Todo", "Flaky", {});
    await Deno.writeTextFile(`${dir}/quarantine.txt`, `rust  riftpipe::mesh  flaky_case  ${card.id}\n`);
    const junit =
      `<testsuites><testsuite name="riftpipe::mesh"><testcase name="flaky_case" classname="riftpipe::mesh" time="1">` +
      `<failure message="x">boom</failure></testcase></testsuite></testsuites>`;
    const run1 = await writeRun(dir, "run1", { junit, meta: META });
    const { io } = makeIo(dir);
    assert.equal(await report(baseOpts(dir, run1), io), 0);
    const key = await ciKey("riftpipe::mesh flaky_case");
    const b = await board.getBoard("riftpipe");
    // Only the quarantine card and the summary card exist: no extra failure card was created.
    assert.equal(b.cards.length, 2);
    const updated = b.cards.find((c) => c.id === card.id)!;
    assert.equal(updated.tags.includes(key), true);
    const detail = await board.getCardDetail("riftpipe", card.id);
    assert.equal(detail!.comments.length, 1);
  });
});

Deno.test("report — the summary card is created once; two reports give it two comments", async () => {
  await withBoard(async ({ dir, board }) => {
    await Deno.writeTextFile(`${dir}/quarantine.txt`, "");
    const { io } = makeIo(dir);

    const run1 = await writeRun(dir, "run1", { tsv: "e2e crud-smoke\tpass\t5\n", meta: META });
    assert.equal(await report(baseOpts(dir, run1), io), 0);
    const b1 = await board.getBoard("riftpipe");
    const summaries1 = b1.cards.filter((c) => c.tags.includes("ci-summary"));
    assert.equal(summaries1.length, 1);
    const d1 = await board.getCardDetail("riftpipe", summaries1[0].id);
    assert.equal(d1!.comments.length, 1);

    const run2 = await writeRun(dir, "run2", { tsv: "e2e crud-smoke\tpass\t5\n", meta: { ...META, started: "t2" } });
    assert.equal(await report(baseOpts(dir, run2), io), 0);
    const b2 = await board.getBoard("riftpipe");
    const summaries2 = b2.cards.filter((c) => c.tags.includes("ci-summary"));
    assert.equal(summaries2.length, 1);
    assert.equal(summaries2[0].id, summaries1[0].id);
    const d2 = await board.getCardDetail("riftpipe", summaries2[0].id);
    assert.equal(d2!.comments.length, 2);
  });
});

Deno.test("report — a quarantined test's 14th straight pass comments once; the 15th adds no new one", async () => {
  await withBoard(async ({ dir, board }) => {
    const card = await board.addCard("riftpipe", "Todo", "Flaky", {});
    await Deno.writeTextFile(`${dir}/quarantine.txt`, `rust  riftpipe::mesh  flaky_case  ${card.id}\n`);
    await Deno.writeTextFile(`${dir}/history.json`, JSON.stringify({ "riftpipe::mesh flaky_case": "p".repeat(13) }));
    const junitPass =
      `<testsuites><testsuite name="riftpipe::mesh"><testcase name="flaky_case" classname="riftpipe::mesh" time="1"/></testsuite></testsuites>`;
    const { io } = makeIo(dir);

    const run14 = await writeRun(dir, "run14", { junit: junitPass, meta: META });
    assert.equal(await report(baseOpts(dir, run14), io), 0);
    const d14 = await board.getCardDetail("riftpipe", card.id);
    assert.equal(d14!.comments.length, 1);
    assert.match(d14!.comments[0].text, /Passed 14 periodic runs/);

    const run15 = await writeRun(dir, "run15", { junit: junitPass, meta: { ...META, started: "t15" } });
    assert.equal(await report(baseOpts(dir, run15), io), 0);
    const d15 = await board.getCardDetail("riftpipe", card.id);
    assert.equal(d15!.comments.length, 1);
  });
});

Deno.test("report --dry-run — the tickets dir is untouched, no state file, prints a create line", async () => {
  await withBoard(async ({ dir }) => {
    await Deno.writeTextFile(`${dir}/quarantine.txt`, "");
    const junit =
      `<testsuites><testsuite name="riftpipe::mesh"><testcase name="a" classname="riftpipe::mesh" time="1">` +
      `<failure message="x">boom</failure></testcase></testsuite></testsuites>`;
    const run1 = await writeRun(dir, "run1", { junit, meta: META });
    const before = await snapshotDir(`${dir}/riftpipe/tickets`);
    const { io, out } = makeIo(dir);
    assert.equal(await report(baseOpts(dir, run1, { dryRun: true }), io), 0);
    const after = await snapshotDir(`${dir}/riftpipe/tickets`);
    assert.deepEqual(before, after);
    assert.equal(await fileExists(`${dir}/history.json`), false);
    assert.ok(out.some((l) => l.startsWith('create "')));
    assert.ok(out.some((l) => l.startsWith("comment summary:")));
  });
});

Deno.test("waitForSync — an empty dir times out false; a populated dir settles true", async () => {
  const empty = await Deno.makeTempDir();
  try {
    assert.equal(await waitForSync(`${empty}/nope`, 1, 2), false);
  } finally {
    await Deno.remove(empty, { recursive: true });
  }
  await withBoard(async ({ dir, board }) => {
    await board.addCard("riftpipe", "Todo", "x", {});
    assert.equal(await waitForSync(`${dir}/riftpipe/tickets`, 1, 2), true);
  });
});
