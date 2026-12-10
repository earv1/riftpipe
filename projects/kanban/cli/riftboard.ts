// riftboard — the kanban CLI for coding agents. Reads and writes LOCAL board dirs (the ones
// `riftpipe boards run` keeps in sync); never talks to a server. Same domain code as the web app
// (src/boardCore.ts), so it writes the exact files the browser writes.
import { createBoard } from "../src/boardCore.ts";
import { BOARD_NAME_FILE } from "../src/boardName.ts";
import { cleanTags, normalizeTag, UNGROOMED } from "../src/tags.ts";
import { cleanAssignee, EVERYONE } from "../src/assignee.ts";
import { appendSection, type Card } from "../src/boardFormat.ts";
import { appendImageLink, isInlineImageName } from "../src/attachments.ts";
import { addSubtask, findSubtask, parseSubtasks, setSubtaskDone } from "../src/subtasks.ts";
import { type CardRow, cardJson, filterCards, formatCardLine, type Filter, sortCards, type SortBy } from "./query.ts";
import { cliEventLogger, deviceIdFor, installId, withFileLock } from "./cliEvents.ts";
import { denoFs } from "./denoFs.ts";
import { DEFAULT_WEB_URL, resolveConfig } from "./config.ts";
import { cardShareLink } from "../src/projects.ts";
import { boardFingerprint } from "../src/boardList.ts";
import { boardTopic } from "./boardTopic.ts";
import { boardListPath, parseBoardList, riftpipeConfigDir } from "./boardList.ts";
import { describeSync, readSyncInputs, type SyncReport, syncJson, syncLine, syncSummary } from "./syncState.ts";

export interface Io {
  env: Record<string, string | undefined>;
  out(s: string): void; // one line, no trailing newline needed
  err(s: string): void;
  readStdin(): Promise<string>;
  readFile(path: string): Promise<string>;
  readBytes(path: string): Promise<Uint8Array>;
  readConfig(path: string): string | null;
}

const USAGE = `riftboard — kanban CLI for coding agents (works on local, riftpipe-synced board dirs)

usage: riftboard [--dir <boards>] [--author <name>] [--json] <command> …

read:
  boards                                  the boards on this device, by name, with their sync state
  list [<board>…|--all] [filters] [--sort board|position|updated|title] [--desc] [--limit N]
       filters (all combine): --column C (repeat = any of)  --tag T / --no-tag T (repeat = all of)
                              --open | --done (--done adds archived cards)   --groomed (= --no-tag ungroomed) | --ungroomed
                              --assignee NAME (repeat = any of; exact name, e.g. a board name or ${EVERYONE})
  show <board> <id>                       a card with its description and comments (an archived one too)
  subtask <board> <id>                    the card's subtasks (task items - [ ] / - [x]), numbered
  link <board> <id>                       the card's link in the web app (names the board by slug and fingerprint; opens on devices that have the board; holds no secret)
write (need --author / RIFTBOARD_AUTHOR; each ends with one line on stderr: "sync: connected …" or "saved here; not synced yet: <why>"):
  create <board> --title T [--column C] [--description D | --description-file F | --description-stdin]
         [--add-tag T]… [--groomed] [--assign NAME]   new card; tagged #ungroomed unless --groomed
  edit <board> <id> [--title T] [--description D | --description-file F | --description-stdin]
         [--append TEXT | --append-file F | --append-stdin] [--section HEADING]
         [--add-tag T]… [--remove-tag T]… [--groomed | --ungroomed] [--column C] [--done | --open]
         [--assign NAME | --unassign]
       assign: one assignee per card, any name — a board on this device (the project), ${EVERYONE}, or a session name
  move <board> <id> <column>
  done <board> <id>     reopen <board> <id>   move into the Done column / from it (or from the archive) to the first other column
  tag <board> <id> <tag>…     untag <board> <id> <tag>…
  comment <board> <id> (<text> | --file F | --stdin)
  subtask <board> <id> add <text>         add an open subtask at the end of the description's ## Subtasks (made if missing)
  subtask <board> <id> done|undo <n|text> tick / untick subtask n (1-based) or the one whose text matches
  attach <board> <id> <file> [--name N] [--no-link]   copy a file into the card's attachments; an image (png/jpg/gif/webp) is also shown at the end of the description
  rename <board> --name N                 change a board's name (synced: every device sees it)
  archive <board> [<id>]                  move every card in the Done column (or just <id>, which must be done) to the board's archive

dir:    the folder holding one folder per board: --dir, else $RIFTBOARD_DIR, else \`dir\` in ~/.config/riftboard/config.toml, else ~/boards. Boards on riftpipe's list (~/.config/riftpipe/boards.toml) are found wherever they live.
author: --author, else $RIFTBOARD_AUTHOR, else \`author\` in the config file
web:    the web app links open on: $RIFTBOARD_WEB_URL, else \`web_url\` in the config file, else ${DEFAULT_WEB_URL}`;

function printUsage(out: (s: string) => void): void {
  for (const line of USAGE.split("\n")) out(line);
}

interface Flags {
  dir?: string;
  author?: string;
  columns?: string;
  sort?: string;
  limit?: string;
  title?: string;
  name?: string;
  description?: string;
  descriptionFile?: string;
  append?: string;
  appendFile?: string;
  section?: string;
  file?: string;
  column: string[];
  tag: string[];
  noTag: string[];
  addTag: string[];
  removeTag: string[];
  assign?: string;
  assignee: string[];
  unassign: boolean;
  json: boolean;
  all: boolean;
  done: boolean;
  open: boolean;
  groomed: boolean;
  ungroomed: boolean;
  desc: boolean;
  descriptionStdin: boolean;
  appendStdin: boolean;
  stdin: boolean;
  noLink: boolean;
  help: boolean;
}

const FLAG_KEY: Record<string, keyof Flags> = {
  dir: "dir",
  author: "author",
  column: "column",
  columns: "columns",
  tag: "tag",
  "no-tag": "noTag",
  sort: "sort",
  limit: "limit",
  title: "title",
  name: "name",
  description: "description",
  "description-file": "descriptionFile",
  append: "append",
  "append-file": "appendFile",
  section: "section",
  "add-tag": "addTag",
  "remove-tag": "removeTag",
  assign: "assign",
  assignee: "assignee",
  unassign: "unassign",
  file: "file",
  json: "json",
  all: "all",
  done: "done",
  open: "open",
  groomed: "groomed",
  ungroomed: "ungroomed",
  desc: "desc",
  "description-stdin": "descriptionStdin",
  "append-stdin": "appendStdin",
  stdin: "stdin",
  "no-link": "noLink",
  help: "help",
};
const REPEATABLE_FLAGS = new Set(["column", "tag", "no-tag", "add-tag", "remove-tag", "assignee"]);
const VALUE_FLAGS = new Set([
  "dir",
  "author",
  "column",
  "columns",
  "tag",
  "no-tag",
  "sort",
  "limit",
  "title",
  "name",
  "description",
  "description-file",
  "append",
  "append-file",
  "section",
  "add-tag",
  "remove-tag",
  "assign",
  "assignee",
  "file",
]);
const BOOL_FLAGS = new Set([
  "json",
  "all",
  "done",
  "open",
  "groomed",
  "ungroomed",
  "unassign",
  "desc",
  "description-stdin",
  "append-stdin",
  "stdin",
  "no-link",
  "help",
]);

function newFlags(): Flags {
  return {
    column: [],
    tag: [],
    noTag: [],
    addTag: [],
    removeTag: [],
    assignee: [],
    unassign: false,
    json: false,
    all: false,
    done: false,
    open: false,
    groomed: false,
    ungroomed: false,
    desc: false,
    descriptionStdin: false,
    appendStdin: false,
    stdin: false,
    noLink: false,
    help: false,
  };
}

/** `argv` split into flags and positional args, or a usage error message. */
function parseArgs(argv: string[]): { flags: Flags; positional: string[] } | { usageError: string } {
  const flags = newFlags();
  const positional: string[] = [];
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (!a.startsWith("--")) {
      positional.push(a);
      continue;
    }
    const name = a.slice(2);
    if (VALUE_FLAGS.has(name)) {
      const v = argv[++i];
      if (v === undefined) return { usageError: `--${name} needs a value` };
      const key = FLAG_KEY[name];
      if (REPEATABLE_FLAGS.has(name)) (flags[key] as string[]).push(v);
      else (flags as unknown as Record<string, string>)[key] = v;
    } else if (BOOL_FLAGS.has(name)) {
      (flags as unknown as Record<string, boolean>)[FLAG_KEY[name]] = true;
    } else {
      return { usageError: `unknown flag --${name}` };
    }
  }
  return { flags, positional };
}

class UsageError extends Error {}

/** Commands that write a board (`rest[0]` is the board); each ends with a sync line on stderr.
 *  `subtask` writes only with an action. */
const WRITE_COMMANDS = new Set(["create", "edit", "move", "done", "reopen", "tag", "untag", "comment", "attach", "rename", "archive"]);
function isWrite(command: string, rest: string[]): boolean {
  return WRITE_COMMANDS.has(command) || (command === "subtask" && rest[2] !== undefined);
}

type Board = ReturnType<typeof createBoard>;
type Fs = ReturnType<typeof denoFs>;

/** Card `id`'s mtime-derived `updated` (ISO): the newest of its card.md and row.toml, or `null` if
 *  neither has one. An archived card (`dir` "archive") counts its late tickets/<id>/ files too. */
async function cardUpdated(bfs: Fs, id: string, dir: "tickets" | "archive" = "tickets"): Promise<string | null> {
  const dirs = dir === "archive" ? ["archive", "tickets"] : ["tickets"];
  const vals: number[] = [];
  for (const d of dirs) {
    for (const f of ["card.md", "row.toml"]) {
      const t = await bfs.mtime(`${d}/${id}/${f}`);
      if (t !== null) vals.push(t);
    }
  }
  return vals.length === 0 ? null : new Date(Math.max(...vals)).toISOString();
}

export async function run(argv: string[], io: Io): Promise<number> {
  const parsed = parseArgs(argv);
  if ("usageError" in parsed) {
    io.err(`riftboard: ${parsed.usageError}`);
    printUsage(io.err);
    return 2;
  }
  const { flags, positional } = parsed;
  if (flags.help) {
    printUsage(io.out);
    return 0;
  }
  const [command, ...rest] = positional;
  if (!command) {
    printUsage(io.err);
    return 2;
  }

  const resolved = resolveConfig({ dir: flags.dir, author: flags.author }, io.env, io.readConfig);
  const listEntries = parseBoardList(io.readConfig(boardListPath(io.env)) ?? "");
  const listBySlug = new Map(listEntries.map((e) => [e.slug, e]));
  let dirExists = false;
  try {
    dirExists = (await Deno.stat(resolved.dir)).isDirectory;
  } catch {
    dirExists = false;
  }
  if (!dirExists && listEntries.length === 0) {
    io.err(
      `riftboard: ${resolved.dir} doesn't exist — add a board first (riftpipe boards host|join, then riftpipe boards run; see docs/riftboard-cli.md)`,
    );
    return 1;
  }

  const isBoardDir = async (dir: string): Promise<boolean> => {
    for (const f of ["board.md", BOARD_NAME_FILE]) {
      try {
        if ((await Deno.stat(`${dir}/${f}`)).isFile) return true;
      } catch { /* absent */ }
    }
    return false;
  };

  let cachedBoards: { slug: string; dir: string }[] | null = null;
  const knownBoards = async (): Promise<{ slug: string; dir: string }[]> => {
    if (cachedBoards) return cachedBoards;
    const bySlug = new Map<string, string>();
    if (dirExists) {
      for await (const entry of Deno.readDir(resolved.dir)) {
        if (!entry.isDirectory || entry.name.startsWith(".")) continue;
        const sub = `${resolved.dir}/${entry.name}`;
        if (await isBoardDir(sub)) bySlug.set(entry.name, sub);
      }
    }
    for (const e of listEntries) bySlug.set(e.slug, e.dir);
    cachedBoards = [...bySlug.entries()]
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([slug, dir]) => ({ slug, dir }));
    return cachedBoards;
  };

  const dirOf = (slug: string): string => {
    const found = cachedBoards?.find((b) => b.slug === slug) ?? listBySlug.get(slug);
    return found ? found.dir : `${resolved.dir}/${slug}`;
  };

  const fsCache = new Map<string, Fs>();
  const fsOf = (slug: string): Fs => {
    let f = fsCache.get(slug);
    if (!f) {
      f = denoFs(dirOf(slug));
      fsCache.set(slug, f);
    }
    return f;
  };
  const author = resolved.author;
  const needAuthor = (): string => {
    if (!author) throw new Error("set --author, RIFTBOARD_AUTHOR or author in the config — writes are attributed");
    return author;
  };
  let cachedDevice: string | null = null;
  const loggerCache = new Map<string, ReturnType<typeof cliEventLogger>>();
  const logEvent = async (kind: string, data: Record<string, unknown>, slug: string): Promise<void> => {
    const auth = needAuthor();
    let logger = loggerCache.get(slug);
    if (!logger) {
      cachedDevice ??= await deviceIdFor(auth, await installId(io.env));
      const d = dirOf(slug);
      logger = cliEventLogger(fsOf(slug), cachedDevice, auth, (rel, fn) => withFileLock(`${d}/${rel}`, fn));
      loggerCache.set(slug, logger);
    }
    await logger(kind, data, "");
  };
  const board = createBoard({
    fsOf,
    boardId: () => "riftboard",
    logEvent,
  });

  /** `slug`'s sync state at `now` (unix s), from the files riftpipe leaves (syncState.ts). */
  const syncReport = async (slug: string, now: number): Promise<SyncReport> =>
    describeSync(await readSyncInputs({ board: slug, boardDir: dirOf(slug), listed: listBySlug.has(slug), cfgDir: riftpipeConfigDir(io.env), now }));

  /** `name` checked against the known boards, else throws. */
  const checkBoard = async (name: string): Promise<string> => {
    const slugs = (await knownBoards()).map((b) => b.slug);
    if (!slugs.includes(name)) throw new Error(`no board “${name}” on this device (riftboard boards lists them)`);
    return name;
  };

  /** The assignee `--assign` / `--unassign` ask for: a cleaned name, null (`--unassign`), or
   *  undefined (neither). Throws on both, an empty `--assign` or a bad name. */
  const assignFlag = (): string | null | undefined => {
    if (flags.assign !== undefined && flags.unassign) throw new UsageError("--assign and --unassign can't both be given");
    if (flags.unassign) return null;
    if (flags.assign === undefined) return undefined;
    const name = cleanAssignee(flags.assign);
    if (name === null) throw new UsageError("--assign needs a name (--unassign clears the assignee)");
    return name;
  };

  /** Every card of `boards`, as `CardRow`s, plus each board's column order. `includeArchived` adds
   *  each board's archived cards too (`archived: true`, `updated` from `archive/<id>/`). */
  const loadRows = async (boards: string[], includeArchived: boolean): Promise<{ rows: CardRow[]; columnOrder: Record<string, string[]> }> => {
    const rows: CardRow[] = [];
    const columnOrder: Record<string, string[]> = {};
    for (const p of boards) {
      const b = await board.getBoard(p);
      columnOrder[p] = b.columns;
      for (const card of b.cards) rows.push({ ...card, project: p, updated: await cardUpdated(fsOf(p), card.id) });
      if (includeArchived) {
        for (const a of await board.listArchive(p)) {
          rows.push({ ...a, project: p, archived: true, updated: await cardUpdated(fsOf(p), a.id, "archive") });
        }
      }
    }
    return { rows, columnOrder };
  };

  const card = async (boardSlug: string, id: string) => {
    const detail = await board.getCardDetail(boardSlug, id);
    if (!detail) {
      if (await board.isArchived(boardSlug, id)) {
        throw new Error(`${id} is archived in ${boardSlug} — riftboard reopen ${boardSlug} ${id} brings it back`);
      }
      throw new Error(`no card ${id} in ${boardSlug}`);
    }
    return detail;
  };

  /** Print the result of a write command: `formatCardLine`, or `cardJson` with `--json`. */
  const printCard = async (boardSlug: string, c: Card): Promise<void> => {
    const updated = await cardUpdated(fsOf(boardSlug), c.id);
    const row: CardRow = { ...c, project: boardSlug, updated };
    io.out(flags.json ? JSON.stringify(cardJson(row)) : formatCardLine(row));
  };

  /** Print a card like `show`: its description and comments, or JSON with `--json`. Falls back to
   *  the archive when the card isn't live. */
  const printShow = async (boardSlug: string, id: string): Promise<void> => {
    const live = await board.getCardDetail(boardSlug, id);
    const archived = live === null ? await board.getArchivedCardDetail(boardSlug, id) : null;
    const detail = live ?? archived;
    if (!detail) throw new Error(`no card ${id} in ${boardSlug}`);
    const updated = await cardUpdated(fsOf(boardSlug), id, archived ? "archive" : "tickets");
    if (flags.json) {
      io.out(JSON.stringify({
        ...cardJson({ ...detail, project: boardSlug, updated, archived: archived !== null }),
        ...(archived ? { archivedAt: archived.archivedAt } : {}),
        description: detail.description,
        comments: detail.comments.map((c) => ({ id: c.id, author: c.author, ts: c.ts, text: c.text })),
        attachments: detail.attachments.map((a) => a.name),
      }));
      return;
    }
    io.out(`${boardSlug}/${id}  [${detail.column}]  ${detail.done ? "done" : "open"}` + (archived ? `  archived${archived.archivedAt ? " " + archived.archivedAt : ""}` : ""));
    io.out(`# ${detail.title}`);
    io.out(detail.tags.length ? `tags: ${detail.tags.map((t) => "#" + t).join(" ")}` : "tags: (none)");
    io.out(`assignee: ${detail.assignee ?? "(none)"}`);
    io.out(detail.subtasks.total ? `subtasks: ${detail.subtasks.done}/${detail.subtasks.total}` : "subtasks: (none)");
    io.out(`updated: ${updated ?? "unknown"}`);
    io.out("");
    io.out(detail.description.trim() ? detail.description : "(no description)");
    io.out("");
    io.out(`comments (${detail.comments.length}):`);
    for (const c of detail.comments) {
      const lines = c.text.split("\n");
      io.out(`- ${c.ts} ${c.author}: ${lines[0]}`);
      for (const l of lines.slice(1)) io.out(`  ${l}`);
    }
    if (detail.attachments.length) io.out(`attachments: ${detail.attachments.map((a) => a.name).join(", ")}`);
  };

  // A write command that turned out to change nothing (`archive` with an empty Done column): no sync line.
  let wroteNothing = false;
  try {
    const code = await (async (): Promise<number> => {
      switch (command) {
        case "boards": {
          const now = Math.floor(Date.now() / 1000);
          for (const { slug } of await knownBoards()) {
            const b = await board.getBoard(slug);
            const name = (await board.boardName(slug)) ?? slug;
            const open = b.cards.filter((c) => !c.done).length;
            const sync = await syncReport(slug, now);
            if (flags.json) {
              io.out(JSON.stringify({ board: slug, name, columns: b.columns, cards: b.cards.length, open, archived: b.archived, sync: syncJson(sync) }));
            } else {
              io.out(`${slug.padEnd(20)} ${name}  (${b.cards.length} cards, ${open} open${b.archived > 0 ? `, ${b.archived} archived` : ""})  sync: ${syncSummary(sync, now)}`);
            }
          }
          return 0;
        }
        case "list": {
          if (flags.done && flags.open) throw new UsageError("--done and --open can't both be given");
          const sortBy = flags.sort ?? "board";
          if (!["board", "position", "updated", "title"].includes(sortBy)) throw new UsageError(`invalid --sort "${flags.sort}"`);
          let limit: number | undefined;
          if (flags.limit !== undefined) {
            limit = Number(flags.limit);
            if (!Number.isInteger(limit) || limit < 0) throw new UsageError(`invalid --limit "${flags.limit}"`);
          }
          const assignees = flags.assignee.map((a) => {
            const name = cleanAssignee(a);
            if (name === null) throw new UsageError("--assignee needs a name");
            return name;
          });

          let chosen: string[];
          if (flags.all || rest.length === 0) chosen = (await knownBoards()).map((b) => b.slug);
          else {
            chosen = [];
            for (const p of rest) chosen.push(await checkBoard(p));
          }

          const { rows, columnOrder } = await loadRows(chosen, flags.done);
          const filter: Filter = {
            projects: chosen,
            columns: flags.column,
            tags: [...flags.tag, ...(flags.ungroomed ? ["ungroomed"] : [])].map(normalizeTag),
            noTags: [...flags.noTag, ...(flags.groomed ? ["ungroomed"] : [])].map(normalizeTag),
            done: flags.done ? true : flags.open ? false : null,
            assignees,
          };
          let out = filterCards(rows, filter);
          out = sortCards(out, sortBy as SortBy, flags.desc, columnOrder);
          if (limit !== undefined) out = out.slice(0, limit);
          for (const r of out) io.out(flags.json ? JSON.stringify(cardJson(r)) : formatCardLine(r));
          return 0;
        }
        case "show": {
          const [boardSlug, id] = rest;
          if (!boardSlug || !id) throw new UsageError("show needs <board> <id>");
          await checkBoard(boardSlug);
          await printShow(boardSlug, id);
          return 0;
        }
        case "link": {
          const [boardSlug, id] = rest;
          if (!boardSlug || !id) throw new UsageError("link needs <board> <id>");
          await checkBoard(boardSlug);
          if (!(await board.isArchived(boardSlug, id))) await card(boardSlug, id);
          const topic = await boardTopic(dirOf(boardSlug));
          const fp = topic === null ? null : boardFingerprint(topic);
          let url: string;
          try {
            url = cardShareLink(resolved.webUrl, boardSlug, id, fp);
          } catch {
            throw new Error(`the web app URL "${resolved.webUrl}" isn't a URL (RIFTBOARD_WEB_URL / web_url)`);
          }
          io.out(flags.json ? JSON.stringify({ board: boardSlug, id, url }) : url);
          return 0;
        }
        case "create": {
          const [boardSlug] = rest;
          if (!boardSlug) throw new UsageError("create needs <board>");
          needAuthor();
          const assignee = assignFlag();
          if (assignee === null) throw new UsageError("create takes --assign, not --unassign");
          await checkBoard(boardSlug);
          if (flags.title === undefined) throw new UsageError("create needs --title");
          const descSources = [flags.description !== undefined, flags.descriptionFile !== undefined, flags.descriptionStdin].filter(Boolean).length;
          if (descSources > 1) throw new UsageError("give at most one of --description / --description-file / --description-stdin");
          const description = flags.description !== undefined
            ? flags.description
            : flags.descriptionFile !== undefined
            ? await io.readFile(flags.descriptionFile)
            : flags.descriptionStdin
            ? await io.readStdin()
            : "";
          const b = await board.getBoard(boardSlug);
          const column = flags.column[0];
          if (column !== undefined && !b.columns.includes(column)) {
            throw new Error(`no column “${column}” (columns: ${b.columns.join(", ")})`);
          }
          const tags = flags.groomed ? flags.addTag : [...flags.addTag, UNGROOMED];
          await board.backfillBoardName(boardSlug);
          const created = await board.addCard(boardSlug, column ?? b.columns[0], flags.title, { tags, description, assignee });
          await printCard(boardSlug, created);
          return 0;
        }
        case "move": {
          const [boardSlug, id, column] = rest;
          if (!boardSlug || !id || !column) throw new UsageError("move needs <board> <id> <column>");
          needAuthor();
          await checkBoard(boardSlug);
          await card(boardSlug, id);
          await board.backfillBoardName(boardSlug);
          const moved = await board.moveCard(boardSlug, id, column);
          await printCard(boardSlug, moved);
          return 0;
        }
        case "done":
        case "reopen": {
          const [boardSlug, id] = rest;
          if (!boardSlug || !id) throw new UsageError(`${command} needs <board> <id>`);
          needAuthor();
          await checkBoard(boardSlug);
          if (command === "reopen" && (await board.isArchived(boardSlug, id))) {
            await board.backfillBoardName(boardSlug);
            await printCard(boardSlug, await board.unarchiveCard(boardSlug, id));
            return 0;
          }
          await card(boardSlug, id);
          await board.backfillBoardName(boardSlug);
          // Done follows the column: `done` moves the card into the Done column, `reopen` moves it
          // from there to the first column that isn't Done (a card already open stays where it is).
          const patched = await board.editCard(boardSlug, id, { done: command === "done" });
          await printCard(boardSlug, patched);
          return 0;
        }
        case "tag":
        case "untag": {
          const [boardSlug, id, ...tags] = rest;
          if (!boardSlug || !id || tags.length === 0) throw new UsageError(`${command} needs <board> <id> <tag>…`);
          needAuthor();
          await checkBoard(boardSlug);
          await card(boardSlug, id);
          await board.backfillBoardName(boardSlug);
          const tagged = command === "tag"
            ? await board.setTags(boardSlug, id, tags, [])
            : await board.setTags(boardSlug, id, [], tags);
          await printCard(boardSlug, tagged);
          return 0;
        }
        case "comment": {
          const [boardSlug, id, ...textWords] = rest;
          if (!boardSlug || !id) throw new UsageError("comment needs <board> <id> (<text> | --file F | --stdin)");
          const literal = textWords.join(" ");
          const sources = [literal !== "", flags.file !== undefined, flags.stdin].filter(Boolean).length;
          if (sources > 1) throw new UsageError("give exactly one of <text>, --file, --stdin");
          if (sources === 0) throw new UsageError("comment needs <text>, --file or --stdin");
          const text = literal !== "" ? literal : flags.file !== undefined ? await io.readFile(flags.file) : await io.readStdin();
          const authorName = needAuthor();
          await checkBoard(boardSlug);
          await card(boardSlug, id);
          await board.backfillBoardName(boardSlug);
          await board.addComment(boardSlug, id, text, authorName);
          io.out(`commented on ${boardSlug}/${id}`);
          return 0;
        }
        case "attach": {
          const [boardSlug, id, file] = rest;
          if (!boardSlug || !id || !file) throw new UsageError("attach needs <board> <id> <file>");
          needAuthor();
          await checkBoard(boardSlug);
          await card(boardSlug, id);
          const bytes = await io.readBytes(file);
          await board.backfillBoardName(boardSlug);
          const { name } = await board.addAttachment(boardSlug, id, flags.name ?? file.slice(file.lastIndexOf("/") + 1), bytes);
          const linked = !flags.noLink && isInlineImageName(name);
          if (linked) await board.editCard(boardSlug, id, { description: (cur) => appendImageLink(cur, name) });
          await board.flushPendingEdits();
          if (flags.json) io.out(JSON.stringify({ board: boardSlug, id, attachment: name, linked }));
          else io.out(`attached ${name} to ${boardSlug}/${id}${linked ? " and showed it in the description" : isInlineImageName(name) ? "" : " (not in the description: only png/jpg/gif/webp show inline)"}`);
          return 0;
        }
        case "edit": {
          const [boardSlug, id] = rest;
          if (!boardSlug || !id) throw new UsageError("edit needs <board> <id>");
          const column = flags.column[0];
          const hasChange = flags.title !== undefined || flags.description !== undefined ||
            flags.descriptionFile !== undefined || flags.descriptionStdin || flags.append !== undefined ||
            flags.appendFile !== undefined || flags.appendStdin || flags.addTag.length > 0 ||
            flags.removeTag.length > 0 || flags.groomed || flags.ungroomed || column !== undefined ||
            flags.done || flags.open || flags.assign !== undefined || flags.unassign;
          if (!hasChange) throw new UsageError("edit needs at least one change flag");
          // Every check before any write (and before reading slow input).
          if (flags.title !== undefined && flags.title.trim() === "") throw new UsageError("--title can't be empty");
          const descSources = [flags.description !== undefined, flags.descriptionFile !== undefined, flags.descriptionStdin]
            .filter(Boolean).length;
          if (descSources > 1) throw new UsageError("give at most one of --description / --description-file / --description-stdin");
          const appendSources = [flags.append !== undefined, flags.appendFile !== undefined, flags.appendStdin]
            .filter(Boolean).length;
          if (appendSources > 1) throw new UsageError("give at most one of --append / --append-file / --append-stdin");
          if (flags.section !== undefined && appendSources === 0) {
            throw new UsageError("--section needs --append / --append-file / --append-stdin");
          }
          if (flags.descriptionStdin && flags.appendStdin) {
            throw new UsageError("--description-stdin and --append-stdin can't both be given");
          }
          if (flags.done && flags.open) throw new UsageError("--done and --open can't both be given");
          if (flags.groomed && flags.ungroomed) throw new UsageError("--groomed and --ungroomed can't both be given");
          const addTags = [...flags.addTag, ...(flags.ungroomed ? [UNGROOMED] : [])];
          const removeTags = [...flags.removeTag, ...(flags.groomed ? [UNGROOMED] : [])];
          cleanTags(addTags);
          cleanTags(removeTags);
          const assignee = assignFlag();
          needAuthor();
          await checkBoard(boardSlug);
          const b = await board.getBoard(boardSlug);
          if (column !== undefined && !b.columns.includes(column)) {
            throw new Error(`no column “${column}” (columns: ${b.columns.join(", ")})`);
          }
          await card(boardSlug, id);

          // Slow input (a file, an agent's piped output) first; the card is re-read when the edit
          // runs, so a browser edit synced meanwhile isn't reverted.
          const replaced = flags.description !== undefined
            ? flags.description
            : flags.descriptionFile !== undefined
            ? await io.readFile(flags.descriptionFile)
            : flags.descriptionStdin
            ? await io.readStdin()
            : undefined;
          const appended = flags.append !== undefined
            ? flags.append
            : flags.appendFile !== undefined
            ? await io.readFile(flags.appendFile)
            : flags.appendStdin
            ? await io.readStdin()
            : undefined;
          const description = replaced === undefined && appended === undefined ? undefined : (current: string) => {
            const base = replaced === undefined ? current : replaced.replace(/\s+$/, "");
            return appended === undefined ? base : appendSection(base, appended, flags.section);
          };
          await board.backfillBoardName(boardSlug);
          await board.editCard(boardSlug, id, {
            title: flags.title?.trim(),
            description,
            column,
            done: flags.done ? true : flags.open ? false : undefined,
            addTags,
            removeTags,
            assignee,
          });

          await board.flushPendingEdits();
          await printShow(boardSlug, id);
          return 0;
        }
        case "subtask": {
          const [boardSlug, id, action, ...words] = rest;
          if (!boardSlug || !id) throw new UsageError("subtask needs <board> <id> [add <text> | done <n|text> | undo <n|text>]");
          const arg = words.join(" ").trim();
          if (action !== undefined) {
            if (!["add", "done", "undo"].includes(action)) throw new UsageError(`unknown subtask action "${action}" (add, done, undo)`);
            if (!arg) throw new UsageError(action === "add" ? "subtask add needs <text>" : `subtask ${action} needs <n|text>`);
            needAuthor();
          }
          await checkBoard(boardSlug);
          const before = await card(boardSlug, id);
          if (action !== undefined) {
            // Checked against the card now (nothing written on a bad <n|text>), then applied to the
            // description current when the edit runs, through the edit path a browser edit merges with.
            if (action !== "add") findSubtask(parseSubtasks(before.description), arg);
            const change = action === "add"
              ? (cur: string) => addSubtask(cur, arg)
              : (cur: string) => setSubtaskDone(cur, findSubtask(parseSubtasks(cur), arg), action === "done");
            await board.backfillBoardName(boardSlug);
            await board.editCard(boardSlug, id, { description: change });
            await board.flushPendingEdits();
          }
          const items = parseSubtasks((await card(boardSlug, id)).description);
          const done = items.filter((s) => s.done).length;
          if (flags.json) {
            io.out(JSON.stringify({
              board: boardSlug,
              id,
              subtasks: { done, total: items.length },
              items: items.map((s, i) => ({ n: i + 1, done: s.done, text: s.text })),
            }));
          } else {
            io.out(`${boardSlug}/${id}  subtasks: ${items.length ? `${done}/${items.length}` : "(none)"}`);
            items.forEach((s, i) => io.out(`${i + 1}. [${s.done ? "x" : " "}] ${s.text}`));
          }
          return 0;
        }
        case "archive": {
          const [boardSlug, id] = rest;
          if (!boardSlug) throw new UsageError("archive needs <board> [<id>]");
          needAuthor();
          await checkBoard(boardSlug);
          await board.backfillBoardName(boardSlug);
          const archived = id ? [await board.archiveCard(boardSlug, id)] : await board.archiveDone(boardSlug);
          wroteNothing = archived.length === 0;
          if (wroteNothing && !flags.json) io.out(`nothing to archive: ${boardSlug}'s Done column is empty`);
          for (const c of archived) {
            io.out(flags.json ? JSON.stringify({ board: boardSlug, id: c.id, title: c.title, archivedAt: c.archivedAt }) : `archived ${boardSlug}/${c.id}  ${c.title}`);
          }
          return 0;
        }
        case "rename": {
          const [slug] = rest;
          if (!slug) throw new UsageError("rename needs <board>");
          if (flags.name === undefined) throw new UsageError("rename needs --name");
          needAuthor();
          await checkBoard(slug);
          const name = await board.renameBoard(slug, flags.name);
          if (flags.json) io.out(JSON.stringify({ board: slug, name }));
          else io.out(`renamed ${slug} to “${name}”`);
          return 0;
        }
        default:
          throw new UsageError(`unknown command "${command}"`);
      }
    })();
    await board.flushPendingEdits();
    if (code === 0 && isWrite(command, rest) && !wroteNothing) {
      try {
        io.err(syncLine(await syncReport(rest[0], Math.floor(Date.now() / 1000))));
      } catch (e) {
        io.err(`saved here; can't tell whether it synced: ${e instanceof Error ? e.message : String(e)}`);
      }
    }
    return code;
  } catch (e) {
    await board.flushPendingEdits().catch(() => {});
    if (e instanceof UsageError) {
      io.err(`riftboard: ${e.message}`);
      printUsage(io.err);
      return 2;
    }
    io.err(`riftboard: ${e instanceof Error ? e.message : String(e)}`);
    return 1;
  }
}

if (import.meta.main) {
  const code = await run(Deno.args, {
    env: Deno.env.toObject(),
    out: (s) => console.log(s),
    err: (s) => console.error(s),
    readStdin: () => new Response(Deno.stdin.readable).text(),
    readFile: (p) => Deno.readTextFile(p),
    readBytes: (p) => Deno.readFile(p),
    readConfig: (p) => {
      try {
        return Deno.readTextFileSync(p);
      } catch {
        return null;
      }
    },
  });
  Deno.exit(code);
}
