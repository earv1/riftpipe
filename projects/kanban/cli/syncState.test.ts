import assert from "node:assert/strict";
import {
  agoText,
  describeSync,
  lockHeld,
  OLD_RIFTPIPE_WHY,
  parseSyncFile,
  peerDirFor,
  readSyncInputs,
  type SyncInputs,
  syncJson,
  syncLine,
  syncSummary,
} from "./syncState.ts";
import { boardListPath, riftpipeConfigDir } from "./boardList.ts";

const NOW = 1_000_000;
const base: SyncInputs = {
  board: "alpha",
  listed: true,
  oldRiftpipe: false,
  peerRunning: true,
  file: { peers: 1, state: "connected", connectedSince: NOW - 60, lastPeerAt: null, blocked: null },
  runAlive: true,
  runBoard: { state: "running", error: null },
  now: NOW,
};

Deno.test("describeSync — connected: ok, one line says it goes out now", () => {
  const r = describeSync(base);
  assert.deepEqual(r, { state: "synced", ok: true, peers: 1, lastSync: NOW, why: null });
  assert.equal(syncLine(r), "sync: connected to 1 peer; this edit goes out now");
  assert.equal(syncSummary(r, NOW), "synced (1 peer)");
  assert.equal(syncLine(describeSync({ ...base, file: { ...base.file!, peers: 2 } })), "sync: connected to 2 peers; this edit goes out now");
});

Deno.test("describeSync — no peer: offline, with when it last synced", () => {
  const r = describeSync({ ...base, file: { peers: 0, state: "reconnecting", connectedSince: null, lastPeerAt: NOW - 300, blocked: null } });
  assert.equal(r.state, "offline");
  assert.equal(syncLine(r), "saved here; not synced yet: no peer connected, last synced 5m ago; it goes out when one connects");
  assert.equal(syncSummary(r, NOW), "no peer connected, last synced 5m ago");
  const never = describeSync({ ...base, file: { peers: 0, state: "waiting", connectedSince: null, lastPeerAt: null, blocked: null } });
  assert.equal(never.why, "no peer connected, never synced with a peer; it goes out when one connects");
});

Deno.test("describeSync — held edits name the reason, even when connected", () => {
  const r = describeSync({ ...base, file: { ...base.file!, blocked: "not-approved" } });
  assert.equal(r.state, "held");
  assert.equal(r.ok, false);
  assert.equal(syncLine(r), "saved here; not synced yet: this device isn't approved on this board yet; approve it in the browser");
  assert.equal(describeSync({ ...base, file: { ...base.file!, blocked: "view-only" } }).why, "this device can only view this board; ask an admin to approve it to edit");
  assert.equal(describeSync({ ...base, file: { ...base.file!, blocked: "no-key" } }).why, "this device doesn't hold the board's current key yet; an admin's browser wraps it in");
  assert.equal(describeSync({ ...base, file: { ...base.file!, blocked: "later" } }).why, "local edits are held (later)");
});

Deno.test("describeSync — no running peer: says which part isn't running", () => {
  const stopped = { ...base, peerRunning: false, file: { peers: 0, state: "stopped", connectedSince: null, lastPeerAt: NOW - 7200, blocked: null } };
  const r = describeSync({ ...stopped, runAlive: false });
  assert.equal(r.state, "stopped");
  assert.equal(r.why, "riftpipe boards run isn't running here (start it: riftpipe boards run, or its launchd/systemd service); last synced 2h ago");
  assert.equal(syncSummary(r, NOW), "not running, last synced 2h ago");
  assert.equal(
    describeSync({ ...stopped, runBoard: { state: "retrying", error: "relay unreachable" } }).why,
    "riftpipe boards run is retrying alpha: relay unreachable; last synced 2h ago",
  );
  assert.equal(describeSync(stopped).why, "riftpipe boards run hasn't started alpha yet; last synced 2h ago");
  assert.equal(
    describeSync({ ...stopped, listed: false, file: null }).why,
    "no riftpipe peer is running on this board (riftpipe boards join, then riftpipe boards run); never synced with a peer",
  );
  // Killed while connected: its file still says peers 1 since NOW - 60.
  const killed = describeSync({ ...base, peerRunning: false, runAlive: false });
  assert.equal(killed.lastSync, NOW - 60);
});

Deno.test("describeSync — lock still held but the file says stopped: the session is ending", () => {
  const r = describeSync({ ...base, file: { peers: 0, state: "stopped", connectedSince: null, lastPeerAt: NOW - 5, blocked: null } });
  assert.equal(r.state, "stopped");
  assert.equal(r.why, "riftpipe's session on this board is ending; last synced 5s ago");
});

Deno.test("syncLine — a multi-line error from boards-run.json stays one line", () => {
  const r = describeSync({ ...base, peerRunning: false, file: null, runBoard: { state: "retrying", error: "dial failed:\n  relay unreachable\n" } });
  assert.equal(syncLine(r), "saved here; not synced yet: riftpipe boards run is retrying alpha: dial failed: relay unreachable; never synced with a peer");
  assert.ok(!syncLine(r).includes("\n"));
});

Deno.test("describeSync — an old riftpipe: unknown, and the why tells no one to build or install", () => {
  assert.deepEqual(describeSync({ ...base, oldRiftpipe: true }), { state: "unknown", ok: false, peers: 0, lastSync: null, why: OLD_RIFTPIPE_WHY });
  const noFile = describeSync({ ...base, file: null });
  assert.equal(noFile.state, "unknown");
  assert.equal(syncSummary(noFile, NOW), "unknown (update riftpipe)");
  assert.equal(syncLine(noFile), "saved here; not synced yet: riftpipe on this machine is too old to report sync state");
});

Deno.test("agoText, parseSyncFile, syncJson", () => {
  assert.deepEqual([agoText(0), agoText(59), agoText(60), agoText(3599), agoText(3600), agoText(86400 * 3), agoText(-5)], ["0s", "59s", "1m", "59m", "1h", "3d", "0s"]);
  assert.deepEqual(
    parseSyncFile('{"version":1,"pid":9,"state":"connected","since":5,"peers":2,"connectedSince":5,"lastPeerAt":null,"blocked":null}'),
    { peers: 2, state: "connected", connectedSince: 5, lastPeerAt: null, blocked: null },
  );
  assert.equal(parseSyncFile("{}"), null);
  assert.equal(parseSyncFile("not json"), null);
  assert.deepEqual(syncJson(describeSync(base)), { state: "synced", ok: true, peers: 1, lastSync: new Date(NOW * 1000).toISOString(), why: null });
});

Deno.test("riftpipeConfigDir — like riftpipe's config_dir", () => {
  assert.equal(riftpipeConfigDir({ RIFTPIPE_CONFIG_DIR: "/c" }), "/c");
  assert.equal(riftpipeConfigDir({ XDG_CONFIG_HOME: "/x", HOME: "/h" }), "/x/riftpipe");
  assert.equal(riftpipeConfigDir({ HOME: "/h" }), "/h/.config/riftpipe");
  assert.equal(boardListPath({ HOME: "/h" }), "/h/.config/riftpipe/boards.toml");
});

Deno.test("lockHeld — true while another handle holds the lock, false when free or missing", async () => {
  const d = await Deno.makeTempDir();
  try {
    const p = `${d}/x.lock`;
    assert.equal(await lockHeld(p), false, "missing");
    const f = await Deno.open(p, { read: true, write: true, create: true });
    await f.lock(true);
    assert.equal(await lockHeld(p), true, "held");
    assert.equal(await lockHeld(p), true, "a probe doesn't take it");
    f.close();
    assert.equal(await lockHeld(p), false, "released");
  } finally {
    await Deno.remove(d, { recursive: true });
  }
});

Deno.test("peerDirFor + readSyncInputs — board dir, else the parent that has the peer files", async () => {
  const d = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${d}/boards/alpha`, { recursive: true });
    await Deno.mkdir(`${d}/cfg`);
    assert.equal(await peerDirFor(`${d}/boards/alpha`), `${d}/boards/alpha`, "nothing anywhere");
    await Deno.writeTextFile(`${d}/boards/.riftpipe-sync.json`, '{"peers":0,"state":"waiting","connectedSince":null,"lastPeerAt":null,"blocked":null}');
    assert.equal(await peerDirFor(`${d}/boards/alpha/`), `${d}/boards`, "a tree of boards");
    await Deno.writeTextFile(`${d}/boards/alpha/.riftpipe-sync.json`, '{"peers":3,"state":"connected","connectedSince":1,"lastPeerAt":null,"blocked":null}');
    assert.equal(await peerDirFor(`${d}/boards/alpha`), `${d}/boards/alpha`, "the board's own wins");
    const parentLock = await Deno.open(`${d}/boards/.riftpipe-peer.lock`, { read: true, write: true, create: true });
    await parentLock.lock(true);
    assert.equal(await peerDirFor(`${d}/boards/alpha`), `${d}/boards`, "unless only the parent's peer runs: a leftover file loses");
    parentLock.close();
    await Deno.remove(`${d}/boards/.riftpipe-peer.lock`);

    const lock = await Deno.open(`${d}/boards/alpha/.riftpipe-peer.lock`, { read: true, write: true, create: true });
    await lock.lock(true);
    await Deno.writeTextFile(`${d}/cfg/boards-run.json`, '{"pid":1,"ts":1,"boards":{"alpha":{"state":"running","since":1,"error":null}}}');
    await Deno.writeTextFile(`${d}/cfg/boards-run.lock`, "");
    const i = await readSyncInputs({ board: "alpha", boardDir: `${d}/boards/alpha`, listed: true, cfgDir: `${d}/cfg`, now: 10 });
    lock.close();
    assert.deepEqual(i, {
      board: "alpha",
      listed: true,
      oldRiftpipe: false,
      peerRunning: true,
      file: { peers: 3, state: "connected", connectedSince: 1, lastPeerAt: null, blocked: null },
      runAlive: false,
      runBoard: { state: "running", error: null },
      now: 10,
    });

    await Deno.remove(`${d}/cfg/boards-run.lock`);
    await Deno.remove(`${d}/boards/alpha/.riftpipe-peer.lock`);
    const old = await readSyncInputs({ board: "alpha", boardDir: `${d}/boards/alpha`, listed: true, cfgDir: `${d}/cfg`, now: 10 });
    assert.equal(old.oldRiftpipe, true, "boards-run.json with no lock files");
  } finally {
    await Deno.remove(d, { recursive: true });
  }
});
