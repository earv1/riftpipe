// Is this board's edit synced? riftboard reads what riftpipe leaves on disk — never the network:
// - <peer dir>/.riftpipe-sync.json: the mesh session's link (src/sync/status.rs), written on change;
// - <peer dir>/.riftpipe-peer.lock: flock-held by a running mesh peer for its whole session;
// - <riftpipe config>/boards-run.lock + boards-run.json: `riftpipe boards run` and its boards.
// The peer dir is the board dir, or its parent when one peer syncs a folder of boards
// (`riftpipe connect <link> ~/boards`).

export const SYNC_FILE = ".riftpipe-sync.json";
export const PEER_LOCK_FILE = ".riftpipe-peer.lock";
export const RUN_LOCK_FILE = "boards-run.lock";
export const RUN_STATUS_FILE = "boards-run.json";

/** The fields of `.riftpipe-sync.json` riftboard uses. */
export interface SyncFile {
  peers: number;
  state: string;
  connectedSince: number | null;
  lastPeerAt: number | null;
  blocked: string | null;
}

export interface SyncInputs {
  board: string;
  /** On riftpipe's boards.toml. */
  listed: boolean;
  /** `boards-run.json` exists but neither lock file does: written by a riftpipe from before the locks. */
  oldRiftpipe: boolean;
  /** A process holds the peer dir's `.riftpipe-peer.lock`. */
  peerRunning: boolean;
  file: SyncFile | null;
  /** A process holds `boards-run.lock`. */
  runAlive: boolean;
  /** This board's entry in `boards-run.json`. */
  runBoard: { state: string; error: string | null } | null;
  /** Unix seconds. */
  now: number;
}

export type SyncState = "synced" | "offline" | "held" | "stopped" | "unknown";

export interface SyncReport {
  state: SyncState;
  /** The edit goes out now. */
  ok: boolean;
  peers: number;
  /** Unix seconds: `now` while connected, else when the board last had a peer; null = never or unknown. */
  lastSync: number | null;
  /** Why it isn't synced; null when `ok`. */
  why: string | null;
}

export function parseSyncFile(text: string): SyncFile | null {
  try {
    const v = JSON.parse(text);
    if (typeof v !== "object" || v === null || typeof v.peers !== "number") return null;
    const num = (x: unknown): number | null => (typeof x === "number" ? x : null);
    return {
      peers: v.peers,
      state: typeof v.state === "string" ? v.state : "",
      connectedSince: num(v.connectedSince),
      lastPeerAt: num(v.lastPeerAt),
      blocked: typeof v.blocked === "string" ? v.blocked : null,
    };
  } catch {
    return null;
  }
}

/** `secs` as `42s`, `5m`, `3h` or `2d` (rounded down). */
export function agoText(secs: number): string {
  const s = Math.max(0, Math.floor(secs));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

export const OLD_RIFTPIPE_WHY = "riftpipe on this machine is too old to report sync state";

const BLOCKED_WHY: Record<string, string> = {
  "view-only": "this device can only view this board; ask an admin to approve it to edit",
  "not-approved": "this device isn't approved on this board yet; approve it in the browser",
  "no-key": "this device doesn't hold the board's current key yet; an admin's browser wraps it in",
};

function lastSyncText(t: number | null, now: number): string {
  return t === null ? "never synced with a peer" : `last synced ${agoText(now - t)} ago`;
}

/** `text` (e.g. an error riftpipe wrote to boards-run.json) folded onto one line. */
function oneLine(text: string): string {
  return text.trim().replace(/\s*\n\s*/g, " ");
}

export function describeSync(i: SyncInputs): SyncReport {
  const f = i.file;
  if (i.oldRiftpipe) return { state: "unknown", ok: false, peers: 0, lastSync: null, why: OLD_RIFTPIPE_WHY };
  // The lock still held but the file says "stopped": the session is ending (it writes that last).
  const ending = i.peerRunning && f?.state === "stopped";
  if (!i.peerRunning || ending) {
    // A killed session's file may still say connected: it had a peer until at least then.
    const candidates = [f?.lastPeerAt ?? null, f !== null && f.peers > 0 ? f.connectedSince : null]
      .filter((t): t is number => t !== null);
    const last = candidates.length ? Math.max(...candidates) : null;
    let why: string;
    if (ending) why = "riftpipe's session on this board is ending";
    else if (!i.listed) why = "no riftpipe peer is running on this board (riftpipe boards join, then riftpipe boards run)";
    else if (!i.runAlive) why = "riftpipe boards run isn't running here (start it: riftpipe boards run, or its launchd/systemd service)";
    else if (i.runBoard?.state === "retrying") why = `riftpipe boards run is retrying ${i.board}: ${oneLine(i.runBoard.error ?? "its session ended")}`;
    else why = `riftpipe boards run hasn't started ${i.board} yet`;
    return { state: "stopped", ok: false, peers: 0, lastSync: last, why: `${why}; ${lastSyncText(last, i.now)}` };
  }
  if (f === null) return { state: "unknown", ok: false, peers: 0, lastSync: null, why: OLD_RIFTPIPE_WHY };
  if (f.blocked !== null) {
    return {
      state: "held",
      ok: false,
      peers: f.peers,
      lastSync: f.peers > 0 ? i.now : f.lastPeerAt,
      why: BLOCKED_WHY[f.blocked] ?? `local edits are held (${f.blocked})`,
    };
  }
  if (f.peers === 0) {
    return {
      state: "offline",
      ok: false,
      peers: 0,
      lastSync: f.lastPeerAt,
      why: `no peer connected, ${lastSyncText(f.lastPeerAt, i.now)}; it goes out when one connects`,
    };
  }
  return { state: "synced", ok: true, peers: f.peers, lastSync: i.now, why: null };
}

/** The one stderr line after a write. */
export function syncLine(r: SyncReport): string {
  return r.ok
    ? `sync: connected to ${r.peers} peer${r.peers === 1 ? "" : "s"}; this edit goes out now`
    : `saved here; not synced yet: ${r.why}`;
}

/** The short form `riftboard boards` shows after a board's card counts. */
export function syncSummary(r: SyncReport, now: number): string {
  const last = r.lastSync === null ? "never synced" : `last synced ${agoText(now - r.lastSync)} ago`;
  switch (r.state) {
    case "synced":
      return `synced (${r.peers} peer${r.peers === 1 ? "" : "s"})`;
    case "offline":
      return `no peer connected, ${last}`;
    case "held":
      return `edits held: ${r.why}`;
    case "stopped":
      return `not running, ${last}`;
    case "unknown":
      return "unknown (update riftpipe)";
  }
}

/** The report as `riftboard boards --json` gives it (`lastSync` as ISO). */
export function syncJson(r: SyncReport): Record<string, unknown> {
  return {
    state: r.state,
    ok: r.ok,
    peers: r.peers,
    lastSync: r.lastSync === null ? null : new Date(r.lastSync * 1000).toISOString(),
    why: r.why,
  };
}

async function exists(path: string): Promise<boolean> {
  try {
    await Deno.stat(path);
    return true;
  } catch {
    return false;
  }
}

async function readText(path: string): Promise<string | null> {
  try {
    return await Deno.readTextFile(path);
  } catch {
    return null;
  }
}

/** Whether some process holds a flock on `path` (riftpipe's `control::lock_held`): probes with a
 *  shared lock, released at once. False when the file doesn't exist. */
export async function lockHeld(path: string): Promise<boolean> {
  let f: Deno.FsFile;
  try {
    f = await Deno.open(path, { read: true });
  } catch {
    return false;
  }
  try {
    const got = await f.tryLock(false);
    if (got) await f.unlock();
    return !got;
  } catch {
    return false;
  } finally {
    f.close();
  }
}

/** The dir riftpipe's peer files for `boardDir` are in: the board dir or its parent, whichever a
 *  running peer holds the lock of (the board dir first); else the first of them with a peer lock
 *  or sync file left behind; else the board dir. */
export async function peerDirFor(boardDir: string): Promise<string> {
  const trimmed = boardDir.replace(/\/+$/, "");
  const parent = trimmed.slice(0, trimmed.lastIndexOf("/")) || "/";
  for (const d of [trimmed, parent]) {
    if (await lockHeld(`${d}/${PEER_LOCK_FILE}`)) return d;
  }
  for (const d of [trimmed, parent]) {
    if ((await exists(`${d}/${PEER_LOCK_FILE}`)) || (await exists(`${d}/${SYNC_FILE}`))) return d;
  }
  return trimmed;
}

export async function readSyncInputs(a: {
  board: string;
  boardDir: string;
  listed: boolean;
  cfgDir: string;
  now: number;
}): Promise<SyncInputs> {
  const peerDir = await peerDirFor(a.boardDir);
  const peerLock = `${peerDir}/${PEER_LOCK_FILE}`;
  const runLock = `${a.cfgDir}/${RUN_LOCK_FILE}`;
  const syncText = await readText(`${peerDir}/${SYNC_FILE}`);
  const runText = await readText(`${a.cfgDir}/${RUN_STATUS_FILE}`);
  let runBoard: SyncInputs["runBoard"] = null;
  if (runText !== null) {
    try {
      const b = JSON.parse(runText)?.boards?.[a.board];
      if (b && typeof b.state === "string") runBoard = { state: b.state, error: typeof b.error === "string" ? b.error : null };
    } catch { /* unreadable: no entry */ }
  }
  return {
    board: a.board,
    listed: a.listed,
    oldRiftpipe: runText !== null && !(await exists(runLock)) && !(await exists(peerLock)),
    peerRunning: await lockHeld(peerLock),
    file: syncText === null ? null : parseSyncFile(syncText),
    runAlive: await lockHeld(runLock),
    runBoard,
    now: a.now,
  };
}
