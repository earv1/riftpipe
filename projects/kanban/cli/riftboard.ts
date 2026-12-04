// riftboard — the kanban CLI for coding agents. Reads and writes a LOCAL board-tree dir (the one
// a local `riftpipe connect <link> <dir>` keeps in sync); never talks to a server. Same domain
// code as the web app (src/boardCore.ts), so it writes the exact files the browser writes.
import { createBoard } from "../src/boardCore.ts";
import { subdirFs } from "../src/boardFs.ts";
import { cleanTags, normalizeTag, UNGROOMED } from "../src/tags.ts";
import { appendSection, type Card, DEFAULT_COLUMNS } from "../src/boardFormat.ts";
import { isValidProjectSlug, parseColumnList } from "../src/projects.ts";
import { VOTES_PATH } from "../src/votes.ts";
import { type CardRow, cardJson, filterCards, formatCardLine, type Filter, sortCards, type SortBy } from "./query.ts";
import { cliEventLogger, deviceIdFor, installId, withFileLock } from "./cliEvents.ts";
import { flattenProject } from "../src/flatten.ts";
import { denoFs } from "./denoFs.ts";
import { resolveConfig } from "./config.ts";

export interface Io {
  env: Record<string, string | undefined>;
  out(s: string): void; // one line, no trailing newline needed
  err(s: string): void;
  readStdin(): Promise<string>;
  readFile(path: string): Promise<string>;
  readConfig(path: string): string | null;
}

const USAGE = `riftboard — kanban CLI for coding agents (works on a local, riftpipe-synced board dir)

usage: riftboard [--dir <boards>] [--author <name>] [--json] <command> …

read:
  projects                                list the boards (one per project dir)
  list [<project>…|--all] [filters] [--sort board|position|updated|title] [--desc] [--limit N]
       filters (all combine): --column C (repeat = any of)  --tag T / --no-tag T (repeat = all of)
                              --open | --done   --groomed (= --no-tag ungroomed) | --ungroomed
  show <project> <id>                     a card with its description and comments
write (need --author / RIFTBOARD_AUTHOR):
  create <project> --title T [--column C] [--description D | --description-file F | --description-stdin]
         [--add-tag T]… [--groomed]       new card; tagged #ungroomed unless --groomed
  edit <project> <id> [--title T] [--description D | --description-file F | --description-stdin]
         [--append TEXT | --append-file F | --append-stdin] [--section HEADING]
         [--add-tag T]… [--remove-tag T]… [--groomed | --ungroomed] [--column C] [--done | --open]
  move <project> <id> <column>
  done <project> <id>     reopen <project> <id>
  tag <project> <id> <tag>…     untag <project> <id> <tag>…
  comment <project> <id> (<text> | --file F | --stdin)
projects (need --author too):
  project create <slug> [--title T] [--columns Todo,Doing,Done]   a new board (e.g. for a new repo)
  project rename <slug> --title T         change a board's title (its slug never changes)
  migrate                                 move an old single board at the tree root into a project
                                          (run it on ONE device, while that device is synced)
  flatten <slug> [--tree <dir>]   move project <slug> to the tree root — ONE device, while synced, after every peer is upgraded

dir:    --dir, else $RIFTBOARD_DIR, else \`dir\` in ~/.config/riftboard/config.toml, else ~/boards
author: --author, else $RIFTBOARD_AUTHOR, else \`author\` in the config file`;

function printUsage(out: (s: string) => void): void {
  for (const line of USAGE.split("\n")) out(line);
}

interface Flags {
  dir?: string;
  tree?: string;
  author?: string;
  columns?: string;
  sort?: string;
  limit?: string;
  title?: string;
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
  help: boolean;
}

const FLAG_KEY: Record<string, keyof Flags> = {
  dir: "dir",
  tree: "tree",
  author: "author",
  column: "column",
  columns: "columns",
  tag: "tag",
  "no-tag": "noTag",
  sort: "sort",
  limit: "limit",
  title: "title",
  description: "description",
  "description-file": "descriptionFile",
  append: "append",
  "append-file": "appendFile",
  section: "section",
  "add-tag": "addTag",
  "remove-tag": "removeTag",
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
  help: "help",
};
const REPEATABLE_FLAGS = new Set(["column", "tag", "no-tag", "add-tag", "remove-tag"]);
const VALUE_FLAGS = new Set([
  "dir",
  "tree",
  "author",
  "column",
  "columns",
  "tag",
  "no-tag",
  "sort",
  "limit",
  "title",
  "description",
  "description-file",
  "append",
  "append-file",
  "section",
  "add-tag",
  "remove-tag",
  "file",
]);
const BOOL_FLAGS = new Set([
  "json",
  "all",
  "done",
  "open",
  "groomed",
  "ungroomed",
  "desc",
  "description-stdin",
  "append-stdin",
  "stdin",
  "help",
]);

function newFlags(): Flags {
  return {
    column: [],
    tag: [],
    noTag: [],
    addTag: [],
    removeTag: [],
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

type Board = ReturnType<typeof createBoard>;
type Fs = ReturnType<typeof denoFs>;

/** `<project>`'s mtime-derived `updated` (ISO), or `null` if neither file has one. */
async function cardUpdated(fs: Fs, project: string, id: string): Promise<string | null> {
  const a = await fs.mtime(`${project}/tickets/${id}/card.md`);
  const b = await fs.mtime(`${project}/tickets/${id}/row.toml`);
  const vals = [a, b].filter((v): v is number => v !== null);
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
  const usingTree = command === "flatten" && flags.tree !== undefined;
  const targetDir = usingTree ? flags.tree! : resolved.dir;
  try {
    const st = await Deno.stat(targetDir);
    if (usingTree && !st.isDirectory) {
      io.err(`riftboard: no such directory ${targetDir}`);
      return 1;
    }
  } catch {
    if (usingTree) {
      io.err(`riftboard: no such directory ${targetDir}`);
    } else {
      io.err(
        `riftboard: ${resolved.dir} doesn't exist — start the local sync copy first (riftpipe connect '<share-link>' ${resolved.dir}; see docs/riftboard-cli.md)`,
      );
    }
    return 1;
  }

  const fs = denoFs(resolved.dir);
  const author = resolved.author;
  const needAuthor = (): string => {
    if (!author) throw new Error("set --author, RIFTBOARD_AUTHOR or author in the config — writes are attributed");
    return author;
  };
  const logEvent = author
    ? cliEventLogger(
      fs,
      await deviceIdFor(author, await installId(io.env)),
      author,
      (rel, fn) => withFileLock(`${resolved.dir}/${rel}`, fn),
    )
    : async (): Promise<void> => {
      needAuthor();
    };
  const board = createBoard({
    fs,
    fsOf: (p) => {
      if (!isValidProjectSlug(p)) throw new Error(`invalid project “${p}”`);
      return subdirFs(fs, p);
    },
    boardId: () => "riftboard",
    logEvent,
  });

  /** `name` checked against the known projects, else throws. */
  const project = async (name: string): Promise<string> => {
    const slugs = (await board.listProjects()).map((p) => p.slug);
    if (!slugs.includes(name)) throw new Error(`no project “${name}” in ${resolved.dir} (riftboard projects lists them)`);
    return name;
  };

  /** If the tree root still has an old single board, warn (once) that `migrate` would move it. */
  const warnRootBoard = async (): Promise<void> => {
    const hasBoard = (await fs.read("board.md")) !== null;
    const hasTickets = (await fs.list("tickets")).length > 0;
    if (hasBoard || hasTickets) {
      io.err(
        `riftboard: an old single board is at the tree root — move it into a project with "riftboard migrate" (on one device, while it is synced) or the web app's "Move it into a project"`,
      );
    }
  };

  /** Every card of `projects`, as `CardRow`s, plus each project's column order. */
  const loadRows = async (projects: string[]): Promise<{ rows: CardRow[]; columnOrder: Record<string, string[]> }> => {
    const rows: CardRow[] = [];
    const columnOrder: Record<string, string[]> = {};
    for (const p of projects) {
      const b = await board.getBoard(p);
      columnOrder[p] = b.columns;
      for (const card of b.cards) rows.push({ ...card, project: p, updated: await cardUpdated(fs, p, card.id) });
    }
    return { rows, columnOrder };
  };

  const card = async (projectName: string, id: string) => {
    const detail = await board.getCardDetail(projectName, id);
    if (!detail) throw new Error(`no card ${id} in ${projectName}`);
    return detail;
  };

  /** Print the result of a write command: `formatCardLine`, or `cardJson` with `--json`. */
  const printCard = async (projectName: string, c: Card): Promise<void> => {
    const updated = await cardUpdated(fs, projectName, c.id);
    const row: CardRow = { ...c, project: projectName, updated };
    io.out(flags.json ? JSON.stringify(cardJson(row)) : formatCardLine(row));
  };

  /** Print a card like `show`: its description and comments, or JSON with `--json`. */
  const printShow = async (projectName: string, id: string): Promise<void> => {
    const detail = await card(projectName, id);
    const updated = await cardUpdated(fs, projectName, id);
    if (flags.json) {
      io.out(JSON.stringify({
        ...cardJson({ ...detail, project: projectName, updated }),
        description: detail.description,
        comments: detail.comments.map((c) => ({ id: c.id, author: c.author, ts: c.ts, text: c.text })),
        attachments: detail.attachments.map((a) => a.name),
      }));
      return;
    }
    io.out(`${projectName}/${id}  [${detail.column}]  ${detail.done ? "done" : "open"}`);
    io.out(`# ${detail.title}`);
    io.out(detail.tags.length ? `tags: ${detail.tags.map((t) => "#" + t).join(" ")}` : "tags: (none)");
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

  try {
    const code = await (async (): Promise<number> => {
      switch (command) {
        case "projects": {
          await warnRootBoard();
          for (const p of await board.listProjects()) {
            const b = await board.getBoard(p.slug);
            const open = b.cards.filter((c) => !c.done).length;
            if (flags.json) {
              io.out(JSON.stringify({ project: p.slug, title: p.title, columns: b.columns, cards: b.cards.length, open }));
            } else {
              io.out(`${p.slug.padEnd(20)} ${p.title}  (${b.cards.length} cards, ${open} open)`);
            }
          }
          return 0;
        }
        case "list": {
          await warnRootBoard();
          if (flags.done && flags.open) throw new UsageError("--done and --open can't both be given");
          const sortBy = flags.sort ?? "board";
          if (!["board", "position", "updated", "title"].includes(sortBy)) throw new UsageError(`invalid --sort "${flags.sort}"`);
          let limit: number | undefined;
          if (flags.limit !== undefined) {
            limit = Number(flags.limit);
            if (!Number.isInteger(limit) || limit < 0) throw new UsageError(`invalid --limit "${flags.limit}"`);
          }

          let chosen: string[];
          if (flags.all || rest.length === 0) chosen = (await board.listProjects()).map((p) => p.slug);
          else {
            chosen = [];
            for (const p of rest) chosen.push(await project(p));
          }

          const { rows, columnOrder } = await loadRows(chosen);
          const filter: Filter = {
            projects: chosen,
            columns: flags.column,
            tags: [...flags.tag, ...(flags.ungroomed ? ["ungroomed"] : [])].map(normalizeTag),
            noTags: [...flags.noTag, ...(flags.groomed ? ["ungroomed"] : [])].map(normalizeTag),
            done: flags.done ? true : flags.open ? false : null,
          };
          let out = filterCards(rows, filter);
          out = sortCards(out, sortBy as SortBy, flags.desc, columnOrder);
          if (limit !== undefined) out = out.slice(0, limit);
          for (const r of out) io.out(flags.json ? JSON.stringify(cardJson(r)) : formatCardLine(r));
          return 0;
        }
        case "show": {
          const [projectName, id] = rest;
          if (!projectName || !id) throw new UsageError("show needs <project> <id>");
          await project(projectName);
          await printShow(projectName, id);
          return 0;
        }
        case "create": {
          const [projectName] = rest;
          if (!projectName) throw new UsageError("create needs <project>");
          needAuthor();
          await project(projectName);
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
          const b = await board.getBoard(projectName);
          const column = flags.column[0];
          if (column !== undefined && !b.columns.includes(column)) {
            throw new Error(`no column “${column}” (columns: ${b.columns.join(", ")})`);
          }
          const tags = flags.groomed ? flags.addTag : [...flags.addTag, UNGROOMED];
          const created = await board.addCard(projectName, column ?? b.columns[0], flags.title, { tags, description });
          await printCard(projectName, created);
          return 0;
        }
        case "move": {
          const [projectName, id, column] = rest;
          if (!projectName || !id || !column) throw new UsageError("move needs <project> <id> <column>");
          needAuthor();
          await project(projectName);
          const moved = await board.moveCard(projectName, id, column);
          await printCard(projectName, moved);
          return 0;
        }
        case "done":
        case "reopen": {
          const [projectName, id] = rest;
          if (!projectName || !id) throw new UsageError(`${command} needs <project> <id>`);
          needAuthor();
          await project(projectName);
          await card(projectName, id);
          const patched = await board.patchCard(projectName, id, { done: command === "done" });
          await printCard(projectName, patched);
          return 0;
        }
        case "tag":
        case "untag": {
          const [projectName, id, ...tags] = rest;
          if (!projectName || !id || tags.length === 0) throw new UsageError(`${command} needs <project> <id> <tag>…`);
          needAuthor();
          await project(projectName);
          const tagged = command === "tag"
            ? await board.setTags(projectName, id, tags, [])
            : await board.setTags(projectName, id, [], tags);
          await printCard(projectName, tagged);
          return 0;
        }
        case "comment": {
          const [projectName, id, ...textWords] = rest;
          if (!projectName || !id) throw new UsageError("comment needs <project> <id> (<text> | --file F | --stdin)");
          const literal = textWords.join(" ");
          const sources = [literal !== "", flags.file !== undefined, flags.stdin].filter(Boolean).length;
          if (sources > 1) throw new UsageError("give exactly one of <text>, --file, --stdin");
          if (sources === 0) throw new UsageError("comment needs <text>, --file or --stdin");
          const text = literal !== "" ? literal : flags.file !== undefined ? await io.readFile(flags.file) : await io.readStdin();
          const authorName = needAuthor();
          await project(projectName);
          await card(projectName, id);
          await board.addComment(projectName, id, text, authorName);
          io.out(`commented on ${projectName}/${id}`);
          return 0;
        }
        case "edit": {
          const [projectName, id] = rest;
          if (!projectName || !id) throw new UsageError("edit needs <project> <id>");
          const column = flags.column[0];
          const hasChange = flags.title !== undefined || flags.description !== undefined ||
            flags.descriptionFile !== undefined || flags.descriptionStdin || flags.append !== undefined ||
            flags.appendFile !== undefined || flags.appendStdin || flags.addTag.length > 0 ||
            flags.removeTag.length > 0 || flags.groomed || flags.ungroomed || column !== undefined ||
            flags.done || flags.open;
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
          needAuthor();
          await project(projectName);
          const b = await board.getBoard(projectName);
          if (column !== undefined && !b.columns.includes(column)) {
            throw new Error(`no column “${column}” (columns: ${b.columns.join(", ")})`);
          }
          await card(projectName, id);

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
          await board.editCard(projectName, id, {
            title: flags.title?.trim(),
            description,
            column,
            done: flags.done ? true : flags.open ? false : undefined,
            addTags,
            removeTags,
          });

          await board.flushPendingEdits();
          await printShow(projectName, id);
          return 0;
        }
        case "migrate": {
          needAuthor();
          const r = await board.migrateRootBoard();
          if (flags.json) {
            io.out(JSON.stringify(
              r
                ? { project: r.slug, cards: r.cards, alreadyMoved: r.alreadyMoved, orphans: r.orphans, left: r.left }
                : { project: null, cards: 0, alreadyMoved: 0, orphans: 0, left: [] },
            ));
            return 0;
          }
          const n = (k: number) => `${k} card${k === 1 ? "" : "s"}`;
          if (r) {
            if (r.slug !== null) io.out(`migrated the root board into ${r.slug} (${n(r.cards)})`);
            if (r.alreadyMoved > 0) io.out(`${n(r.alreadyMoved)} already in a project: removed the root copy only`);
            if (r.orphans > 0) io.out(`removed the leftover files of ${n(r.orphans)} deleted before`);
            if (r.left.length > 0) {
              io.out(`left at the tree root (no root board.md names a project, and projects exist): ${r.left.join(", ")}`);
            }
            if ((await fs.read(VOTES_PATH)) !== null) {
              io.out(
                "root votes.wal left in place (its votes aren't carried over by the CLI — open the board in the web app to carry them)",
              );
            }
          } else {
            io.out("nothing to migrate");
          }
          return 0;
        }
        case "flatten": {
          if (rest.length !== 1 || !rest[0]) throw new UsageError("flatten needs <slug>");
          const [slug] = rest;
          const treeAuthor = needAuthor();
          const treeDir = flags.tree ?? resolved.dir;
          const treeFs = denoFs(treeDir);
          const treeLog = cliEventLogger(
            treeFs,
            await deviceIdFor(treeAuthor, await installId(io.env)),
            treeAuthor,
            (rel, fn) => withFileLock(`${treeDir}/${rel}`, fn),
          );
          const r = await flattenProject(treeFs, slug, treeLog);
          if (r.alreadyFlattened) {
            io.out("already flattened (votes.wal left in place)");
            return 0;
          }
          io.out(`moved ${r.cards} cards (${r.files} files) from ${slug}/ to the tree root`);
          if (r.kept.length > 0) io.out(`kept (already at the root): ${r.kept.join(", ")}`);
          if (r.votesLeft) io.out(`votes stay in ${slug}/votes.wal (not moved)`);
          if (r.skipped > 0) {
            io.err(`riftboard: ${r.skipped} file(s) failed to copy and were left in ${slug}/`);
            return 1;
          }
          return 0;
        }
        case "project": {
          const sub = rest[0];
          const slug = rest[1];
          if (sub === "create") {
            if (!slug) throw new UsageError("project create needs <slug>");
            needAuthor();
            const columns = flags.columns !== undefined ? parseColumnList(flags.columns) : DEFAULT_COLUMNS;
            await board.createProject(slug, flags.title ?? "", columns);
            const title = (flags.title ?? "").trim() || slug;
            if (flags.json) io.out(JSON.stringify({ project: slug, title, columns }));
            else io.out(`created ${slug}  “${title}”  columns: ${columns.join(", ")}`);
            return 0;
          }
          if (sub === "rename") {
            if (!slug) throw new UsageError("project rename needs <slug>");
            needAuthor();
            await project(slug);
            if (flags.title === undefined || flags.title.trim() === "") throw new UsageError("project rename needs --title");
            const title = flags.title.trim();
            await board.renameProject(slug, title);
            if (flags.json) io.out(JSON.stringify({ project: slug, title }));
            else io.out(`renamed ${slug} → “${title}”`);
            return 0;
          }
          throw new UsageError(`project needs a sub-command (create, rename)`);
        }
        default:
          throw new UsageError(`unknown command "${command}"`);
      }
    })();
    await board.flushPendingEdits();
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
