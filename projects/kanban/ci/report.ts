// riftboard CI reporter (docs/ci.md → The periodic tier). Turns a deploy/ci/periodic.sh run
// (junit.xml + results.tsv + meta.json) into cards on a riftboard board: one dedup-tagged card per
// failing test (reopened if Done, created if new), the matching quarantine card for a quarantined
// test, a "CI: periodic test runs" summary card commented every run, and a 14-pass "take it out of
// quarantine" comment. Writes through riftboard's own CLI (cli/riftboard.ts run()), so a report is
// the same operation as an agent's `riftboard` command — no second board-writing path.
//
//   deno run --allow-read --allow-write --allow-env ci/report.ts --run <out dir> --boards <dir> --board <slug>
//       --state <history.json> --quarantine <quarantine.txt> [--dry-run] [--wait-sync] [--dev-image <hash>]
//       [--stable-secs 20] [--cap-secs 180]
//
// Exit codes: 0 done, 1 error (bad args, unreadable input), 3 --wait-sync gave up (board not synced).
import { run, type Io } from "../cli/riftboard.ts";

export interface Result {
  id: string;
  status: "pass" | "fail";
  seconds: number;
  detail: string;
}

export interface ReportIo {
  out(s: string): void;
  err(s: string): void;
  env: Record<string, string | undefined>;
}

export interface Options {
  run: string;
  boards: string;
  board: string;
  state: string;
  quarantine: string;
  dryRun: boolean;
  waitSync: boolean;
  devImage?: string;
  stableSecs: number;
  capSecs: number;
}

interface Meta {
  commit: string;
  started: string;
  finished: string;
  seconds: { rust: number; e2e: number; web: number };
  devImage: string;
  out: string;
}

/** "ci-" + the first 10 hex chars of SHA-256(testId) — the dedup tag a failure's card carries. */
export async function ciKey(testId: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(testId));
  const hex = [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
  return "ci-" + hex.slice(0, 10);
}

function unescapeXml(s: string): string {
  return s.replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"').replace(/&apos;/g, "'").replace(/&amp;/g, "&");
}

function xmlAttr(tag: string, name: string): string {
  const m = new RegExp(`${name}="([^"]*)"`).exec(tag);
  return m ? unescapeXml(m[1]) : "";
}

/** nextest's JUnit output, one `Result` per `<testcase>` (`<skipped>` cases are left out). */
export function parseJunit(xml: string): Result[] {
  const out: Result[] = [];
  for (const chunk of xml.split("<testcase ").slice(1)) {
    const tagEnd = chunk.indexOf(">");
    if (tagEnd < 0) continue;
    const openTag = chunk.slice(0, tagEnd + 1);
    const id = `${xmlAttr(openTag, "classname")} ${xmlAttr(openTag, "name")}`;
    const seconds = Number(xmlAttr(openTag, "time")) || 0;
    if (openTag.endsWith("/>")) {
      out.push({ id, status: "pass", seconds, detail: "" });
      continue;
    }
    const closeIdx = chunk.indexOf("</testcase>");
    const body = closeIdx < 0 ? chunk.slice(tagEnd + 1) : chunk.slice(tagEnd + 1, closeIdx);
    if (/<skipped/.test(body)) continue;
    if (/<failure|<error/.test(body)) {
      const m = /<(?:failure|error)[^>]*>([\s\S]*?)<\/(?:failure|error)>/.exec(body);
      const detail = m ? unescapeXml(m[1]).trim().slice(0, 1500) : "";
      out.push({ id, status: "fail", seconds, detail });
    } else {
      out.push({ id, status: "pass", seconds, detail: "" });
    }
  }
  return out;
}

/** The log a failing `id` from a results.tsv row points to, under `outDir` ("" if none named). */
function tsvLogPath(id: string, outDir: string): string {
  if (id.startsWith("e2e ")) return `${outDir}/e2e/${id.slice(4)}.log`;
  if (id === "web headless") return `${outDir}/web-headless.log`;
  if (id === "rust build") return `${outDir}/nextest.log`;
  return "";
}

/** `deploy/ci/periodic.sh`'s results.tsv (`id<TAB>pass|fail<TAB>seconds`; "flaky" counts as pass).
 *  A failing row's detail is the last 20 lines of its log ("" if the log is missing). */
export function parseResultsTsv(text: string, outDir: string): Result[] {
  const out: Result[] = [];
  for (const line of text.split("\n")) {
    if (line.trim() === "") continue;
    const [id, statusRaw, secondsRaw] = line.split("\t");
    const status: "pass" | "fail" = statusRaw === "fail" ? "fail" : "pass";
    const seconds = Number(secondsRaw) || 0;
    let detail = "";
    if (status === "fail") {
      const logPath = tsvLogPath(id, outDir);
      if (logPath) {
        try {
          detail = Deno.readTextFileSync(logPath).split("\n").slice(-20).join("\n");
        } catch {
          detail = "";
        }
      }
    }
    out.push({ id, status, seconds, detail });
  }
  return out;
}

/** `deploy/ci/quarantine.txt` → test id to card id. Rust lines give `${binary} ${test}`, e2e lines
 *  give `e2e ${spec}`. Comments and blank lines are skipped. */
export function parseQuarantine(text: string): Map<string, string> {
  const out = new Map<string, string>();
  for (const line of text.split("\n")) {
    const t = line.trim();
    if (t === "" || t.startsWith("#")) continue;
    const parts = t.split(/\s+/);
    const [kind, a, b, card] = parts;
    if (kind === "rust" && card) out.set(`${a} ${b}`, card);
    else if (kind === "e2e" && card) out.set(`e2e ${b}`, card);
  }
  return out;
}

/** `relative path:mtimeMs` of every file under `dir`, sorted ("" if `dir` is absent or empty). */
async function treeSignature(dir: string): Promise<string> {
  const lines: string[] = [];
  async function walk(abs: string, rel: string): Promise<void> {
    try {
      for await (const e of Deno.readDir(abs)) {
        const childAbs = `${abs}/${e.name}`;
        const childRel = rel ? `${rel}/${e.name}` : e.name;
        if (e.isDirectory) await walk(childAbs, childRel);
        else if (e.isFile) {
          const st = await Deno.stat(childAbs);
          lines.push(`${childRel}:${st.mtime?.getTime() ?? 0}`);
        }
      }
    } catch {
      // dir is absent — contributes nothing to the signature
    }
  }
  await walk(dir, "");
  return lines.sort().join("\n");
}

/** Poll `ticketsDir` every second until its tree signature is non-empty and unchanged for
 *  `stableSecs`. At `capSecs`, returns true if it's non-empty (printing a warning), else false. */
export async function waitForSync(ticketsDir: string, stableSecs: number, capSecs: number): Promise<boolean> {
  let last = "";
  let stableSince = Date.now();
  const start = Date.now();
  for (;;) {
    const sig = await treeSignature(ticketsDir);
    const now = Date.now();
    if (sig !== last) {
      last = sig;
      stableSince = now;
    }
    if (sig !== "" && (now - stableSince) / 1000 >= stableSecs) return true;
    if ((now - start) / 1000 >= capSecs) {
      if (sig !== "") {
        console.error(`waitForSync: ${ticketsDir} not settled after ${capSecs}s; reporting anyway`);
        return true;
      }
      return false;
    }
    await new Promise((r) => setTimeout(r, 1000));
  }
}

async function boardFolderExists(boardsDir: string, board: string): Promise<boolean> {
  try {
    return (await Deno.stat(`${boardsDir}/${board}`)).isDirectory;
  } catch {
    return false;
  }
}

/** Run one riftboard command in-process (as author/device `riftpipe-ci`); a non-zero exit throws
 *  with the collected stderr lines. */
async function riftboard(opts: Options, io: ReportIo, args: string[], stdin = ""): Promise<string[]> {
  const out: string[] = [];
  const err: string[] = [];
  const rbIo: Io = {
    env: { HOME: io.env.HOME, RIFTBOARD_AUTHOR: "riftpipe-ci" },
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
  const code = await run(["--dir", opts.boards, "--author", "riftpipe-ci", "--json", ...args], rbIo);
  if (code !== 0) throw new Error(err.join("\n"));
  return out;
}

function createDescription(id: string): string {
  return `## Why
The periodic test run (riftpipe deploy/ci/periodic.sh, every 6 h on hal) saw this test fail on the trunk.

## What
\`${id}\` passes in the periodic runs again, or is quarantined (deploy/ci/quarantine.txt, docs/ci.md) with this card while it is fixed.

## Notes
Each failing run adds a comment.
`;
}

const SUMMARY_DESCRIPTION = "## Why\nEvery periodic test run (riftpipe docs/ci.md) comments here, so a silent CI is visible.\n";

/** The CI reporter's main logic: file failures as cards, comment the summary card, save history.
 *  `--dry-run` reads the board as usual but prints each write instead of making it. */
export async function report(opts: Options, io: ReportIo): Promise<number> {
  const meta: Meta = JSON.parse(await Deno.readTextFile(`${opts.run}/meta.json`));
  let results: Result[] = [];
  try {
    results = results.concat(parseJunit(await Deno.readTextFile(`${opts.run}/junit.xml`)));
  } catch {
    // no junit.xml this run
  }
  try {
    results = results.concat(parseResultsTsv(await Deno.readTextFile(`${opts.run}/results.tsv`), opts.run));
  } catch {
    // no results.tsv this run
  }
  let quarantineText = "";
  try {
    quarantineText = await Deno.readTextFile(opts.quarantine);
  } catch {
    // no quarantine file
  }
  const quarantine = parseQuarantine(quarantineText);
  let history: Record<string, string> = {};
  try {
    history = JSON.parse(await Deno.readTextFile(opts.state));
  } catch {
    // no history yet
  }

  if (opts.waitSync) {
    const ok = await waitForSync(`${opts.boards}/${opts.board}/tickets`, opts.stableSecs, opts.capSecs);
    if (!ok) {
      io.err(`board not synced after ${opts.capSecs}s; no report`);
      return 3;
    }
  }

  for (const r of results) {
    const h = (history[r.id] ?? "") + (r.status === "pass" ? "p" : "f");
    history[r.id] = h.slice(-30);
  }

  const boardMissing = opts.dryRun && !(await boardFolderExists(opts.boards, opts.board));
  if (boardMissing) io.err(`board ${opts.board} not found under ${opts.boards}; assuming no cards`);

  const cli = (args: string[], stdin = ""): Promise<string[]> => riftboard(opts, io, args, stdin);

  const doCreate = async (title: string, tags: string[], desc: string, groomed = false): Promise<string> => {
    if (opts.dryRun) {
      io.out(`create "${title}" [${tags.join(" ")}]`);
      return "";
    }
    const args = ["create", opts.board, "--title", title, "--description-stdin"];
    if (groomed) args.push("--groomed");
    for (const t of tags) args.push("--add-tag", t);
    const [line] = await cli(args, desc);
    return (JSON.parse(line) as { id: string }).id;
  };
  const doReopen = async (id: string): Promise<void> => {
    if (opts.dryRun) {
      io.out(`reopen ${id}`);
      return;
    }
    await cli(["reopen", opts.board, id]);
  };
  const doTag = async (id: string, key: string): Promise<void> => {
    if (opts.dryRun) {
      io.out(`tag ${id} ${key}`);
      return;
    }
    await cli(["tag", opts.board, id, key]);
  };
  const doComment = async (realId: string, label: string, text: string): Promise<void> => {
    if (opts.dryRun) {
      io.out(`comment ${label}: ${text.split("\n")[0]}`);
      return;
    }
    await cli(["comment", opts.board, realId, "--stdin"], text);
  };
  const showCard = async (id: string): Promise<{ id: string; done: boolean; tags: string[] } | null> => {
    if (boardMissing) return null;
    const [line] = await cli(["show", opts.board, id]);
    return JSON.parse(line);
  };
  const pickCard = async (testId: string, key: string): Promise<{ id: string; done: boolean } | null> => {
    const qCardId = quarantine.get(testId);
    if (qCardId !== undefined) {
      const detail = await showCard(qCardId);
      if (!detail) return { id: qCardId, done: false };
      if (!detail.tags.includes(key)) await doTag(qCardId, key);
      return { id: qCardId, done: detail.done };
    }
    if (boardMissing) return null;
    const lines = await cli(["list", opts.board, "--tag", key]);
    if (lines.length === 0) return null;
    const row = JSON.parse(lines[0]);
    return { id: row.id, done: row.done };
  };

  for (const r of results) {
    if (r.status !== "fail") continue;
    const key = await ciKey(r.id);
    const card = await pickCard(r.id, key);
    let realId: string;
    let label: string;
    if (card) {
      realId = card.id;
      label = card.id;
      if (card.done) await doReopen(realId);
    } else {
      realId = await doCreate(`CI: ${r.id} fails on the trunk`, ["test", "ci", key], createDescription(r.id));
      label = "new";
    }
    const commentText = `Failed in the periodic run of ${meta.started} on ${meta.commit} (${r.seconds} s).` +
      (r.detail ? `\n\n\`\`\`text\n${r.detail}\n\`\`\`` : "");
    await doComment(realId, label, commentText);
  }

  for (const [testId, cardId] of quarantine) {
    const h = history[testId];
    if (h && /(^|f)p{14}$/.test(h)) {
      await doComment(
        cardId,
        cardId,
        `Passed 14 periodic runs in a row (last: ${meta.started} on ${meta.commit}). Take it out of deploy/ci/quarantine.txt and move this card to Done.`,
      );
    }
  }

  let summaryId = "";
  if (!boardMissing) {
    const lines = await cli(["list", opts.board, "--tag", "ci-summary"]);
    if (lines.length > 0) summaryId = JSON.parse(lines[0]).id;
  }
  if (!summaryId) summaryId = await doCreate("CI: periodic test runs", ["ci", "ci-summary"], SUMMARY_DESCRIPTION, true);

  const total = results.length;
  const passed = results.filter((r) => r.status === "pass").length;
  const failed = total - passed;
  const failingIds = results.filter((r) => r.status === "fail").map((r) => r.id);
  const s = meta.seconds ?? { rust: 0, e2e: 0, web: 0 };
  let summaryText = `${meta.started} · ${meta.commit} · ${passed}/${total} passed, ${failed} failed · rust ${s.rust}s, e2e ${s.e2e}s, web ${s.web}s`;
  for (const id of failingIds.slice(0, 10)) summaryText += `\n- ${id}`;
  if (failingIds.length > 10) summaryText += `\n- … and ${failingIds.length - 10} more`;
  if (opts.devImage !== undefined && opts.devImage !== meta.devImage) {
    summaryText +=
      `\ndeploy/dev.Dockerfile changed since the CronJob's image (${opts.devImage} → ${meta.devImage}): run deploy/ci/push-dev-image.sh and bump DEV_IMAGE_TAG in homeserver src/misc/riftpipe-ci.ts.`;
  }
  await doComment(summaryId, "summary", summaryText);

  if (!opts.dryRun) {
    const tmp = `${opts.state}.tmp.${Deno.pid}`;
    await Deno.writeTextFile(tmp, JSON.stringify(history));
    await Deno.rename(tmp, opts.state);
  }

  return 0;
}

const VALUE_FLAGS = new Set(["run", "boards", "board", "state", "quarantine", "dev-image", "stable-secs", "cap-secs"]);

function parseArgs(argv: string[]): { opts: Options } | { usageError: string } {
  const v: Record<string, string> = {};
  let dryRun = false;
  let waitSync = false;
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith("--")) return { usageError: `unexpected argument "${a}"` };
    const name = a.slice(2);
    if (VALUE_FLAGS.has(name)) {
      const val = argv[++i];
      if (val === undefined) return { usageError: `--${name} needs a value` };
      v[name] = val;
    } else if (name === "dry-run") {
      dryRun = true;
    } else if (name === "wait-sync") {
      waitSync = true;
    } else {
      return { usageError: `unknown flag --${name}` };
    }
  }
  for (const req of ["run", "boards", "board", "state", "quarantine"]) {
    if (v[req] === undefined) return { usageError: `--${req} is required` };
  }
  return {
    opts: {
      run: v.run,
      boards: v.boards,
      board: v.board,
      state: v.state,
      quarantine: v.quarantine,
      dryRun,
      waitSync,
      devImage: v["dev-image"],
      stableSecs: v["stable-secs"] !== undefined ? Number(v["stable-secs"]) : 20,
      capSecs: v["cap-secs"] !== undefined ? Number(v["cap-secs"]) : 180,
    },
  };
}

if (import.meta.main) {
  const parsed = parseArgs(Deno.args);
  if ("usageError" in parsed) {
    console.error(`report: ${parsed.usageError}`);
    Deno.exit(1);
  }
  const io: ReportIo = { out: (s) => console.log(s), err: (s) => console.error(s), env: Deno.env.toObject() };
  try {
    const code = await report(parsed.opts, io);
    Deno.exit(code);
  } catch (e) {
    console.error(`report: ${e instanceof Error ? e.message : String(e)}`);
    Deno.exit(1);
  }
}
