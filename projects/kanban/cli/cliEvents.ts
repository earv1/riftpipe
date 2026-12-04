import { eventLine, eventsDir, logPath, nextSegmentSeq, planAppend, segmentPath } from "../src/eventLog.ts";
import type { DiskFs } from "./denoFs.ts";

const hex = (bytes: Uint8Array) => [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");

/** This install's random id: `$XDG_CONFIG_HOME/riftboard/install-id` (else
 *  `~/.config/riftboard/install-id`), created on first use. It keeps two machines (or two
 *  homes) whose agents share an author name off each other's log files. */
export async function installId(env: Record<string, string | undefined>): Promise<string> {
  const dir = `${env.XDG_CONFIG_HOME ?? `${env.HOME}/.config`}/riftboard`;
  const path = `${dir}/install-id`;
  for (let attempt = 0; attempt < 50; attempt++) {
    try {
      const id = (await Deno.readTextFile(path)).trim();
      if (/^[0-9a-f]{32}$/.test(id)) return id;
      throw new Error(`${path} is not a riftboard install id — remove it to make a new one`);
    } catch (e) {
      if (!(e instanceof Deno.errors.NotFound)) throw e;
    }
    // First use: write it whole under a temp name, then link it in place — `link` fails if
    // another process got there first, so every process ends up reading the one id.
    await Deno.mkdir(dir, { recursive: true });
    const tmp = `${dir}/.install-id.${crypto.randomUUID()}`;
    await Deno.writeTextFile(tmp, hex(crypto.getRandomValues(new Uint8Array(16))) + "\n");
    try {
      await Deno.link(tmp, path);
    } catch (e) {
      if (!(e instanceof Deno.errors.AlreadyExists)) throw e;
    } finally {
      await Deno.remove(tmp).catch(() => {});
    }
  }
  throw new Error(`couldn't read or create ${path}`);
}

/** The CLI's device id for `author` on this install: sha256("riftboard\0" + author + "\0" +
 *  install id), hex — one log file per agent name per install. A file name only: the local
 *  `riftpipe connect` signs what it pushes (decision 13). */
export async function deviceIdFor(author: string, install: string): Promise<string> {
  const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(`riftboard\0${author}\0${install}`));
  return hex(new Uint8Array(d));
}

/** A held lock is taken over once it is this old: an append takes milliseconds, so only a
 *  writer that died holding it leaves one this old. */
export const LOCK_STALE_MS = 10_000;

/** Run `fn` holding the lock file `lockPath` (created exclusively; removed after). Waits while
 *  another process holds it, and takes over a lock older than `staleMs`. */
export async function withFileLock<T>(lockPath: string, fn: () => Promise<T>, staleMs = LOCK_STALE_MS): Promise<T> {
  await Deno.mkdir(lockPath.slice(0, lockPath.lastIndexOf("/")), { recursive: true });
  const deadline = Date.now() + 3 * staleMs;
  for (;;) {
    try {
      (await Deno.open(lockPath, { write: true, createNew: true })).close();
      break;
    } catch (e) {
      if (!(e instanceof Deno.errors.AlreadyExists)) throw e;
    }
    const mtime = await Deno.stat(lockPath).then((s) => s.mtime?.getTime() ?? 0, () => null);
    if (mtime !== null && Date.now() - mtime > staleMs) {
      await Deno.remove(lockPath).catch(() => {});
      continue;
    }
    if (Date.now() > deadline) throw new Error(`${lockPath} stays locked — another riftboard is stuck?`);
    await new Promise((r) => setTimeout(r, 5 + Math.random() * 10));
  }
  try {
    return await fn();
  } finally {
    await Deno.remove(lockPath).catch(() => {});
  }
}

/** A boardCore `logEvent` appending to `<project>/events/<device>.jsonl` (`events/` for
 *  project ""), rotating at 16 KiB like the browser, every line carrying `author`. Each
 *  append (and rotation) holds `<events dir>/.<device>.lock` — via `lock` — so agents that
 *  share a device id (one author, parallel runs) never lose each other's lines or segments.
 *  The lock is dot-named: never synced. A segment is created exclusively at the next free
 *  number (see `archiveSegment`), never over an existing file. */
export function cliEventLogger(
  fs: DiskFs,
  device: string,
  author: string,
  lock: <T>(lockRel: string, fn: () => Promise<T>) => Promise<T>,
  now = () => new Date().toISOString(),
) {
  return async (kind: string, data: Record<string, unknown>, project: string): Promise<void> => {
    const line = eventLine(now(), device, kind, { ...data, author });
    const path = logPath(project, device);
    await lock(`${eventsDir(project)}/.${device}.lock`, async () => {
      const planned = planAppend((await fs.read(path)) ?? "", line);
      if (planned.archive !== null) await archiveSegment(fs, project, device, planned.archive);
      await fs.write(path, planned.active);
    });
  };
}

/** Write `archive` as `device`'s next segment in log dir `project`, returning its path: the
 *  number comes from a fresh listing, and the file is created exclusively, so a segment that
 *  appeared meanwhile (another writer's, or one sync or a move just landed) is skipped, never
 *  overwritten. */
async function archiveSegment(fs: DiskFs, project: string, device: string, archive: string): Promise<string> {
  const first = nextSegmentSeq(await fs.list(eventsDir(project)), device);
  for (let seq = first; seq < first + 10_000; seq++) {
    const seg = segmentPath(project, device, seq);
    if (await fs.writeNew(seg, archive)) return seg;
  }
  throw new Error(`no free event-log segment number for ${device} in ${eventsDir(project)}`);
}
