// The **file API** — a thin TS wrapper over riftpipe's generic wasm file exports
// (`readFile`/`writeFile`/`readFileBytes`/`writeFileBytes`/`deleteFile`/`listDir`/`listQuarantine`/`restoreQuarantine`/`walAppend`/`walEntries`).
// This is the whole surface the app uses to talk to the synced tree: read a path (as text or
// bytes), write a path (which persists
// to OPFS *and* pushes to peers), delete a path (removed from OPFS, the delete
// synced to peers), list a directory, append to / list an append-only `*.wal`
// log, and watch for changes. Nothing here
// knows what a "board" or "card" is — the kanban model is built on top in
// `board.ts`, exactly as any other file-based app would build its own.
import init, { readFile, writeFile as wasmWriteFile, readFileBytes, writeFileBytes as wasmWriteFileBytes, isFile as wasmIsFile, deleteFile as wasmDeleteFile, isDeleted as wasmIsDeleted, listDir, listQuarantine as wasmListQuarantine, restoreQuarantine as wasmRestoreQuarantine, activeBoard, walAppend as wasmWalAppend, walEntries as wasmWalEntries, readFileIn, readFileBytesIn, listDirIn, isFileIn as wasmIsFileIn, linkTopic as wasmLinkTopic, unlockSecrets, secretGet, secretSet, secretSetPersisted } from "../wasm/pkg/kanban_wasm.js";
import type { KV } from "./boardList.ts";
import { measured, traceBoardOpen } from "./perfTrace.ts";

// Initialize the wasm module once, lazily — every file op awaits it, so callers
// (board.ts and up) never touch init. Then unlock the sealed secrets (device key, iroh key,
// board secret: IndexedDB, encrypted with a non-extractable WebCrypto key), moving any left
// in localStorage, before anything reads them.
let _ready: Promise<unknown> | null = null;
export function ready(): Promise<unknown> {
  return (_ready ??= (async () => {
    traceBoardOpen("wasm:init:start");
    await init();
    traceBoardOpen("wasm:init:end");
    await unlockSecrets();
    traceBoardOpen("shared-storage:unlocked");
  })());
}

// Cross-tab bridge: tabs in one browser profile share one OPFS tree but not one
// JS heap, so a write in tab A must nudge tab B to re-read. Every change (local,
// remote-merge, or sibling) funnels through `watch`.
const bc: BroadcastChannel | null =
  typeof BroadcastChannel !== "undefined" ? new BroadcastChannel("riftpipe:fs") : null;

// Relay every local/remote change to sibling tabs exactly once — here, not per `watch`
// subscriber (several watchers would each re-post it).
if (typeof window !== "undefined" && bc) {
  window.addEventListener("riftpipe:file-changed", (e) => {
    try { bc.postMessage((e as CustomEvent).detail as string); } catch { /* channel closed */ }
  });
}

/** Read a file as text, or `null` if it doesn't exist. */
export async function read(path: string): Promise<string | null> {
  await ready();
  if (path !== "board.md") return await measured("fs:read", async () => (await readFile(path)) ?? null);
  traceBoardOpen("board.md:read:start");
  const text = await measured("fs:read", async () => (await readFile(path)) ?? null);
  traceBoardOpen("board.md:read:end");
  return text;
}

/** Read a file as raw bytes (binary-safe), or `null` if it doesn't exist. */
export async function readBytes(path: string): Promise<Uint8Array | null> {
  await ready();
  const b = await readFileBytes(path);
  return b ?? null;
}

/** Write raw bytes to `path` on the synced tree (persisted + pushed; a `.png` merges as a tile
 *  image, other binaries last-writer-wins), then fire a local change event. Resolves to
 *  `false` when the file is kept here but won't sync (a `.png` that isn't a decodable PNG). */
export async function writeBytes(path: string, data: Uint8Array): Promise<boolean> {
  await ready();
  const synced = await wasmWriteFileBytes(path, data);
  fireChanged(path);
  return synced;
}

/**
 * Write `content` to `path` on the synced tree — persists to OPFS and pushes the
 * change to peers (the lib picks the text-CRDT vs LWW channel by path). Then
 * fire a local change event so this tab (and siblings) re-read.
 */
export async function write(path: string, content: string): Promise<void> {
  await ready();
  await measured("fs:write", () => wasmWriteFile(path, content));
  fireChanged(path);
}

/** Delete `path` from the synced tree (removes it from OPFS, prunes emptied dirs, syncs the
 *  delete to peers), then fire a local change event. `false` if no file was there. */
export async function remove(path: string): Promise<boolean> {
  await ready();
  const ok = await wasmDeleteFile(path);
  fireChanged(path);
  return ok;
}

/** Whether `path` is known DELETED (a tombstone: someone deleted it), as opposed to merely absent
 *  — never existed, or not synced here yet. */
export async function isDeleted(path: string): Promise<boolean> {
  await ready();
  return await measured("fs:isDeleted", () => wasmIsDeleted(path));
}

/** One entry of an append-only `*.wal` log: who appended it, their seq (`-1` for an
 *  offline append not framed yet), and the payload line. */
export type WalEntry = { writer: string; seq: number; payload: string };

/** Append one `payload` line to the `*.wal` log `path`. `true` = framed and sent live;
 *  `false` = offline (framed on the next connect). The lib fires `riftpipe:file-changed`. */
export async function walAppend(path: string, payload: string): Promise<boolean> {
  await ready();
  return await wasmWalAppend(path, payload);
}

/** The `*.wal` log `path`'s entries in the agreed order (`[]` if it doesn't exist). */
export async function walEntries(path: string): Promise<WalEntry[]> {
  await ready();
  return JSON.parse(await wasmWalEntries(path));
}

/** Whether a file (not a directory) exists at `path` — without reading it. */
export async function isFile(path: string): Promise<boolean> {
  await ready();
  return await measured("fs:isFile", () => wasmIsFile(path));
}

/** Entry names directly under directory `path` (`""` = tree root); `[]` if absent. */
export async function list(path: string): Promise<string[]> {
  await ready();
  return await measured("fs:list", () => listDir(path));
}

// Another board's local copy (`.boards/<topic>/`), read-only: `topic` is its 64-hex id. None of
// these creates the board's directory; an unknown topic reads as absent / empty.

/** Read `path` of board `topic` as text, or `null`. */
export async function readIn(topic: string, path: string): Promise<string | null> {
  await ready();
  return (await readFileIn(topic, path)) ?? null;
}

/** Read `path` of board `topic` as bytes, or `null`. */
export async function readBytesIn(topic: string, path: string): Promise<Uint8Array | null> {
  await ready();
  return (await readFileBytesIn(topic, path)) ?? null;
}

/** Entry names directly under `path` of board `topic`; `[]` if absent. */
export async function listIn(topic: string, path: string): Promise<string[]> {
  await ready();
  return await listDirIn(topic, path);
}

/** Whether a file exists at `path` of board `topic`. */
export async function isFileIn(topic: string, path: string): Promise<boolean> {
  await ready();
  return await wasmIsFileIn(topic, path);
}

/** The board topic (64 hex) a share link or ticket names, or `null` if it isn't one. */
export async function linkTopic(link: string): Promise<string | null> {
  await ready();
  return wasmLinkTopic(link) ?? null;
}

/** Files kept aside in the never-synced quarantine (a pre-board-scoping tree), as `/`-paths. */
export async function listQuarantine(): Promise<string[]> {
  await ready();
  return await wasmListQuarantine();
}

/** Move quarantined `paths` into the current board (persisted + synced, like `write`).
 *  Returns those moved; a path the board already has is skipped, never overwritten. */
export async function restoreQuarantine(paths: string[]): Promise<string[]> {
  await ready();
  const done = await wasmRestoreQuarantine(paths);
  for (const p of done) fireChanged(p);
  return done;
}

/** KV backed by the sealed secret store. Call after `ready()`. */
export function secretKV(): KV {
  return {
    getItem: (k) => secretGet(k) ?? null,
    setItem: (k, v) => secretSet(k, v),
  };
}

/** Write a secret and wait for it to persist. Call after `ready()`. */
export { secretSetPersisted };

/** An opaque id of the board this file API currently addresses (changes when
 *  the page switches boards). Call after `ready()`. */
export function boardId(): string {
  return activeBoard();
}

/** Announce a local write to this tab (the lib fires this itself on a remote merge). */
function fireChanged(path: string): void {
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent("riftpipe:file-changed", { detail: path }));
  }
}

/**
 * Sibling-tab changes only: `cb(path)` for each path another tab in this
 * profile relayed. Listens on this module's own channel object, which never
 * receives its own posts — so this tab's relays don't echo back (a second
 * `BroadcastChannel("riftpipe:fs")` in the same tab would hear them).
 */
export function watchSiblings(cb: (path: string) => void): void {
  bc?.addEventListener("message", (e) => cb(e.data as string));
}

/**
 * Watch the tree: `cb(path)` fires on every change — a local `write`, a remote
 * merge (the lib's `riftpipe:file-changed` event), or a sibling tab's write
 * (BroadcastChannel). Local/remote changes are relayed to siblings once, by this
 * module; a sibling-originated change is not re-broadcast, so there are no loops.
 * Returns an unsubscribe that removes both listeners.
 */
export function watch(cb: (path: string) => void): () => void {
  const onLocal = (e: Event) => cb((e as CustomEvent).detail as string);
  const onSibling = (e: MessageEvent) => cb(e.data as string);
  if (typeof window !== "undefined") window.addEventListener("riftpipe:file-changed", onLocal);
  bc?.addEventListener("message", onSibling);
  return () => {
    if (typeof window !== "undefined") window.removeEventListener("riftpipe:file-changed", onLocal);
    bc?.removeEventListener("message", onSibling);
  };
}
