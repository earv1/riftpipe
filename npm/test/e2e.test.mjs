// End-to-end through the package boundary: import the built dist/ and drive
// the REAL riftpipe binary (found via riftpipeBinary()'s cargo fallback).
// Prereq: `cargo build` in the repo root.

import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, writeFileSync, readFileSync, existsSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import {
  PipeSession,
  TreeSession,
  Serve,
  applyEditOp,
  riftpipeBinary,
  requests,
  approve,
  members,
} from "../dist/index.js";

const within = (ms, p, what) =>
  Promise.race([
    p,
    new Promise((_, rej) => setTimeout(() => rej(new Error(`timed out: ${what}`)), ms).unref()),
  ]);

test("binary resolves", () => {
  const bin = riftpipeBinary();
  assert.ok(bin.length > 0);
  assert.ok(existsSync(bin), `expected a real dev binary at ${bin} — run cargo build first`);
});

test("pipe: edits round-trip host <-> joiner", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "riftpipe-npm-pipe-"));
  const fileA = join(dir, "a.md");
  const fileB = join(dir, "b.md");
  writeFileSync(fileA, "");
  writeFileSync(fileB, "");

  const host = PipeSession.share(fileA);
  t.after(() => host.close());
  const ticket = await within(20_000, host.ticket(), "share ticket");
  assert.match(ticket, /^[A-Z2-7]{40,}$/);

  const peer = PipeSession.join(ticket, fileB);
  t.after(() => peer.close());
  let peerText = "";
  const peerGotEdit = new Promise((res) => {
    peer.onRemote((op) => {
      peerText = applyEditOp(peerText, op);
      if (peerText.includes("hello from host")) res(peerText);
    });
  });
  let hostText = "hello from host\n";
  const hostGotEdit = new Promise((res) => {
    host.onRemote((op) => {
      hostText = applyEditOp(hostText, op);
      if (hostText.includes("reply from peer")) res(hostText);
    });
  });

  host.send({ op: "snapshot", text: "hello from host\n" });
  assert.equal(await within(30_000, peerGotEdit, "host edit reaching peer"), "hello from host\n");

  peer.send({ op: "insert", pos: peerText.length, text: "reply from peer\n" });
  assert.equal(
    await within(30_000, hostGotEdit, "peer edit reaching host"),
    "hello from host\nreply from peer\n",
  );
});

test("pipe v1 stays v1 when RIFTPIPE_PIPE_PROTO=2 is inherited", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "riftpipe-npm-pipe-v1env-"));
  const fileA = join(dir, "a.md");
  const fileB = join(dir, "b.md");
  writeFileSync(fileA, "");
  writeFileSync(fileB, "");

  const saved = process.env.RIFTPIPE_PIPE_PROTO;
  process.env.RIFTPIPE_PIPE_PROTO = "2";
  let host, peer;
  try {
    host = PipeSession.share(fileA);
    t.after(() => host.close());
    const ticket = await within(20_000, host.ticket(), "share ticket");
    peer = PipeSession.join(ticket, fileB);
    t.after(() => peer.close());
  } finally {
    if (saved === undefined) delete process.env.RIFTPIPE_PIPE_PROTO;
    else process.env.RIFTPIPE_PIPE_PROTO = saved;
  }
  const peerMsgs = [];
  peer.onMessage((m) => peerMsgs.push(m));
  const peerGotEdit = new Promise((res) => peer.onRemote(res));

  host.send({ op: "snapshot", text: "v1\n" });
  assert.deepEqual(await within(30_000, peerGotEdit, "v1 edit reaching peer"), {
    op: "insert",
    pos: 0,
    text: "v1\n",
  });
  assert.ok(!peerMsgs.some((m) => m.op === "hello" || m.op === "batch"), JSON.stringify(peerMsgs));
});

test("pipe v2: hello first, then an atomic batch", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "riftpipe-npm-pipe-v2-"));
  const fileA = join(dir, "a.md");
  const fileB = join(dir, "b.md");
  writeFileSync(fileA, "");
  writeFileSync(fileB, "");

  const host = PipeSession.share(fileA, { proto: 2 });
  t.after(() => host.close());
  const hostMsgs = [];
  host.onMessage((m) => hostMsgs.push(m));
  const ticket = await within(20_000, host.ticket(), "share ticket");

  const peer = PipeSession.join(ticket, fileB, { proto: 2 });
  t.after(() => peer.close());
  const peerMsgs = [];
  const peerBatch = new Promise((res) => {
    peer.onMessage((m) => {
      peerMsgs.push(m);
      if (m.op === "batch") res(m);
    });
  });

  host.send({ op: "snapshot", text: "hi\n", ack: 0 });
  const batch = await within(30_000, peerBatch, "v2 batch reaching peer");
  assert.deepEqual(peerMsgs[0], { op: "hello", proto: 2 });
  assert.deepEqual(batch, { op: "batch", seq: 1, lseq: 0, ops: [{ op: "insert", pos: 0, text: "hi\n" }] });
  assert.deepEqual(hostMsgs[0], { op: "hello", proto: 2 });
});

test("serve: static files + SSE change events, dotfiles silent", async (t) => {
  const dir = mkdtempSync(join(tmpdir(), "riftpipe-npm-serve-"));
  writeFileSync(join(dir, "index.html"), "<h1>riftpipe</h1>");
  const site = await Serve.start(dir, { port: 18923 });
  t.after(() => site.close());

  const res = await fetch(site.url + "/index.html");
  assert.equal(res.status, 200);
  assert.match(await res.text(), /riftpipe/);

  const ac = new AbortController();
  t.after(() => ac.abort());
  const events = site.events(ac.signal);
  // A dotfile change must never be announced; a real file must. (FSEvents may
  // also replay writes from just before the watch started — e.g. index.html —
  // so scan the stream rather than assuming data.txt arrives first.)
  writeFileSync(join(dir, ".hidden"), "no event for me");
  setTimeout(() => writeFileSync(join(dir, "data.txt"), "fresh"), 500);
  const sawDataTxt = (async () => {
    for await (const ev of events) {
      assert.equal(ev.type, "change");
      assert.ok(!ev.path.startsWith("."), `dotfile announced: ${ev.path}`);
      if (ev.path === "data.txt") return true;
    }
    return false;
  })();
  assert.equal(await within(20_000, sawDataTxt, "data.txt SSE change event"), true);
});

test("tree: mesh host + joiner converge, SYNCED breadcrumbs fire", async (t) => {
  const dirA = mkdtempSync(join(tmpdir(), "riftpipe-npm-tree-a-"));
  const dirB = mkdtempSync(join(tmpdir(), "riftpipe-npm-tree-b-"));
  writeFileSync(join(dirA, "note.md"), "# from the host\n");

  const host = TreeSession.host(dirA);
  t.after(() => host.close());
  const ticket = await within(30_000, host.ticket(), "mesh ticket");
  assert.match(ticket, /^[0-9a-f]{40,}$/i);

  const joiner = TreeSession.join(ticket, dirB);
  t.after(() => joiner.close());
  const arrived = await within(90_000, joiner.synced("note.md"), "note.md syncing to joiner");
  assert.equal(arrived, "note.md");
  assert.equal(readFileSync(join(dirB, "note.md"), "utf8"), "# from the host\n");

  // Reverse direction: the joiner writes, the host's breadcrumb fires.
  const hostSaw = host.synced("reply.md");
  writeFileSync(join(dirB, "reply.md"), "# from the joiner\n");
  await within(90_000, hostSaw, "reply.md syncing back to host");
  assert.equal(readFileSync(join(dirA, "reply.md"), "utf8"), "# from the joiner\n");
});

test("tree: a host delete reaches the joiner, DELETED breadcrumb fires", async (t) => {
  const dirA = mkdtempSync(join(tmpdir(), "riftpipe-npm-del-a-"));
  const dirB = mkdtempSync(join(tmpdir(), "riftpipe-npm-del-b-"));
  writeFileSync(join(dirA, "note.md"), "# keep me\n");
  writeFileSync(join(dirA, "gone.md"), "# delete me\n");

  const host = TreeSession.host(dirA);
  t.after(() => host.close());
  const ticket = await within(30_000, host.ticket(), "mesh ticket");

  const joiner = TreeSession.join(ticket, dirB);
  t.after(() => joiner.close());
  await within(90_000, joiner.synced("gone.md"), "gone.md syncing to joiner");

  const d = joiner.deleted("gone.md");
  rmSync(join(dirA, "gone.md"));
  await within(90_000, d, "gone.md deleted on joiner");

  assert.ok(!existsSync(join(dirB, "gone.md")), "the delete removed gone.md on the joiner");
  assert.ok(existsSync(join(dirB, "note.md")), "note.md is untouched");
});

test("tree: restricted request → approve by safety code → joiner reads", async (t) => {
  const dirA = mkdtempSync(join(tmpdir(), "riftpipe-npm-restr-a-"));
  const dirB = mkdtempSync(join(tmpdir(), "riftpipe-npm-restr-b-"));
  writeFileSync(join(dirA, "secret.md"), "# members only\n");

  const host = TreeSession.host(dirA, { restricted: true });
  t.after(() => host.close());
  const ticket = await within(30_000, host.ticket(), "mesh ticket");

  const asked = new Promise((r) => host.onAccessRequest(r));
  const joiner = TreeSession.join(ticket, dirB, { restricted: true, name: "npm joiner" });
  t.after(() => joiner.close());

  const req = await within(90_000, asked, "founder sees the joiner's access request");
  assert.equal(req.name, "npm joiner");
  assert.match(req.safety, /^[0-9a-f]{4} [0-9a-f]{4}$/);

  const sawRequest = (async () => {
    for (let i = 0; i < 40; i++) {
      const list = await requests(dirA);
      if (list.some((r) => r.device === req.device)) return true;
      await new Promise((r) => setTimeout(r, 250));
    }
    return false;
  })();
  assert.equal(await within(15_000, sawRequest, "founder's requests() lists the joiner"), true);

  const got = joiner.synced("secret.md");
  await approve(dirA, req.safety);
  await within(90_000, got, "secret.md syncing to the approved joiner");
  assert.equal(readFileSync(join(dirB, "secret.md"), "utf8"), "# members only\n");

  const list = await members(dirA);
  assert.ok(
    list.some((m) => m.device === req.device && m.role === "member"),
    `expected ${req.device} as a member, got ${JSON.stringify(list)}`,
  );
});
