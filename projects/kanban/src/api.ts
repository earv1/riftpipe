// The app-facing API barrel. There is **no server and no domain logic here**:
//   - the board model (getBoard/addCard/patchCard/…) lives in `board.ts`, built
//     on the generic file API (`fs.ts`) — read/write/list/watch over the synced
//     OPFS tree, the same file layout the native CLI materializes;
//   - this module adds transport/lifecycle (connect, start-fresh), the change
//     subscription (`watch`), and the auth surface.
// riftpipe's wasm bundle is a generic file-sync library; nothing kanban-specific
// is baked into it.
import {
  connectAndSync,
  connectionId,
  configureIce,
  irohConnect,
  setDiscovery,
  setIrohNet,
  connectedPeers,
  routingMap,
  deviceId,
  lockBoard,
  grantDevice,
  revokeDevice,
  setBoardAccess,
  boardMembers,
  requestAccess,
  pendingRequests,
  authState,
  passkeySupported,
  claimWithPasskey,
  linkWithPasskey,
  meshStatus as wasmMeshStatus,
  meshCaughtUpTopic,
  meshCatchUpHeldTopic,
  meshStats as wasmMeshStats,
  secretGet,
  secretRemove,
} from "../wasm/pkg/kanban_wasm.js";
import { isDeleted, list, listQuarantine, read, ready, remove, restoreQuarantine, walAppend, walEntries, watch, write } from "./fs.ts";
import { logEvent, readEvents } from "./events.ts";
import { parseSiteConfig, type SiteConfig } from "./siteConfig.ts";

// Domain model + types (Board, Card, Comment, CardDetail, getBoard, addCard,
// patchCard, getCardDetail, addComment, …) — over the file API.
export * from "./board.ts";
export * from "./projects.ts";
export * from "./tags.ts";
export * from "./assignee.ts";
// The file-tree change subscription: fires on local writes, remote merges, and
// sibling-tab edits. The app calls `watch(() => refresh())` once.
export { watch, read as readFile, write as writeFile, list as listDir, remove as deleteFile, listQuarantine, restoreQuarantine, boardId, readBytes, writeBytes, isFile, linkTopic, ready } from "./fs.ts";
export * from "./attachments.ts";
// The synced, cross-peer event log (history + debugging).
export { logEvent, readEvents, onEvent, type RiftEvent } from "./events.ts";
// Live peer-to-peer connection status, for a status pill or similar UI.
export type MeshStatus = {
  state: "idle" | "waiting" | "connected" | "reconnecting" | "offline";
  peers: number;
};
export const meshStatus = (): MeshStatus => JSON.parse(wasmMeshStatus());
/** The lib fires `riftpipe:mesh-status` whenever the connection state changes. */
export function onMeshStatus(cb: (s: MeshStatus) => void): void {
  window.addEventListener("riftpipe:mesh-status", (e) => {
    try {
      cb(JSON.parse((e as CustomEvent<string>).detail));
    } catch {
      /* ignore */
    }
  });
}
export { meshCaughtUpTopic, meshCatchUpHeldTopic };
/** The lib fires this once the session has caught up with a peer and the merges have landed. */
export function onMeshCaughtUp(cb: (topic: string) => void): void {
  window.addEventListener("riftpipe:mesh-caught-up", (e) => cb((e as CustomEvent<string>).detail));
}
/** A direct host comparison is waiting on unresolved local text.
 */
export function onMeshCatchUpHold(cb: (topic: string, held: boolean) => void): void {
  window.addEventListener("riftpipe:mesh-catch-up-held", (e) => cb((e as CustomEvent<string>).detail, true));
  window.addEventListener("riftpipe:mesh-catch-up-released", (e) => cb((e as CustomEvent<string>).detail, false));
}
// The shared, live history store (Activity panel + per-card History) and the
// pure history helpers (labels, relative time, describe, filters) it's built on.
export { events as historyEvents, now as historyNow, startHistory } from "./historyStore.ts";
export * from "./history.ts";
import { sanitizeMarkdownHtml } from "./sanitize.ts";

// The auth surface, backed entirely by the lib (wasm). Also on window.riftpipe
// for console use:
//   riftpipe.deviceId()          → this browser's device id
//   riftpipe.lockBoard()         → become this board's author (locks it)
//   riftpipe.requestAccess(name?) → ask the author for write access, signed with a display name
//   riftpipe.pendingRequests()   → author-only: who's asking [{device,name,safety}]
//   riftpipe.grantDevice(id)     → author-only: approve a device to write
//   riftpipe.revokeDevice(id)    → admin-only: remove a device (rotates the read key)
//   riftpipe.setBoardAccess(mode)  → admin-only: "restricted" | "viewer" | "editor"
//   riftpipe.boardMembers()      → authorized devices [{device,role,founder,me}]
//   riftpipe.authState()         → { locked, device, authorized, isAuthor, author, requested, myRequest, canRead, canWrite, access, epoch, isAdmin, passkeys, passkeyHere }
//   riftpipe.passkeySupported()  → can this page use passkey device-linking (secure domain origin)?
//   riftpipe.claimWithPasskey()  → claim the board (if unclaimed) and register a passkey — no approve click for other devices
//   riftpipe.linkWithPasskey()   → join a claimed board by asserting its registered passkey — no approve click
//   riftpipe.logEvent(kind, data, project?) → append an event to a project's (or the tree-level) log
//   riftpipe.listDir(path)           → entry names under a synced tree path
//   riftpipe.readFile(path)          → a synced file's text (null if absent)
//   riftpipe.writeFile(path, text)   → write + sync a file (debug / e2e)
//   riftpipe.deleteFile(path)          → delete + sync a file (debug / e2e)
//   riftpipe.isDeleted(path)           → is the path tombstoned (deleted), not merely absent?
//   riftpipe.listQuarantine()          → files kept aside in .legacy-root/ (never synced)
//   riftpipe.restoreQuarantine(paths)  → move them into this board (skips existing paths)
//   riftpipe.walAppend(path, line)     → append one line to a *.wal log (true = sent live)
//   riftpipe.walEntries(path)          → a *.wal log's entries [{writer,seq,payload}] in agreed order
/** The general-access dial: who can open the board with just its link. */
export type AccessMode = "restricted" | "viewer" | "editor";
export type AuthState = {
  locked: boolean;
  device: string;
  authorized: boolean;
  isAuthor: boolean;
  author: string;
  requested: boolean;
  /** Our waiting access request: its signed name and the safety code the owner sees. */
  myRequest: { name: string; safety: string } | null;
  canRead: boolean;
  access: AccessMode;
  canWrite: boolean;
  epoch: number;
  isAdmin: boolean;
  passkeys: number;
  passkeyHere: boolean;
};
export type PendingRequest = { device: string; name: string; safety: string };
export type Member = { device: string; role: "admin" | "member"; founder: boolean; me: boolean };
export const auth = {
  deviceId: (): string => deviceId(),
  lockBoard: (): Promise<boolean> => lockBoard(),
  requestAccess: (name: string): boolean => requestAccess(name),
  pending: (): PendingRequest[] => JSON.parse(pendingRequests()),
  grantDevice: (id: string): Promise<boolean> => grantDevice(id),
  revokeDevice: (id: string): Promise<boolean> => revokeDevice(id),
  setAccess: (m: AccessMode): Promise<boolean> => setBoardAccess(m),
  members: (): Member[] => JSON.parse(boardMembers()),
  state: (): AuthState => JSON.parse(authState()),
  passkeySupported: (): boolean => passkeySupported(),
  claimWithPasskey: (): Promise<boolean> => claimWithPasskey(),
  linkWithPasskey: (): Promise<boolean> => linkWithPasskey(),
};
(globalThis as any).riftpipe = {
  connectedPeers: () => JSON.parse(connectedPeers()),
  routingMap: () => JSON.parse(routingMap()),
  deviceId: () => deviceId(),
  lockBoard: () => lockBoard(),
  requestAccess: (name?: string) => requestAccess(name),
  pendingRequests: () => JSON.parse(pendingRequests()),
  grantDevice: (id: string) => grantDevice(id),
  revokeDevice: (id: string) => revokeDevice(id),
  setBoardAccess: (m: string) => setBoardAccess(m),
  boardMembers: () => JSON.parse(boardMembers()),
  authState: () => JSON.parse(authState()),
  readEvents: () => readEvents(),
  passkeySupported: () => passkeySupported(),
  claimWithPasskey: () => claimWithPasskey(),
  linkWithPasskey: () => linkWithPasskey(),
  meshStatus: () => meshStatus(),
  meshCaughtUpTopic,
  // Whether this browser has a board secret (hosts a board of its own).
  hostsOwnBoard: () => hostsOwnBoard(),
  // Anti-entropy + outbound-queue counters (diagnostics; see the lib's `meshStats`).
  meshStats: () => JSON.parse(wasmMeshStats()),
  logEvent: (kind: string, data: Record<string, unknown> = {}, project?: string) => logEvent(kind, data, project),
  listDir: (p: string) => list(p),
  readFile: (p: string) => read(p),
  writeFile: (p: string, text: string) => write(p, text),
  deleteFile: (p: string) => remove(p),
  isDeleted: (p: string) => isDeleted(p),
  listQuarantine: () => listQuarantine(),
  restoreQuarantine: (paths: string[]) => restoreQuarantine(paths),
  walAppend: (p: string, s: string) => walAppend(p, s),
  walEntries: (p: string) => walEntries(p),
  // The card view's markdown sanitiser, for the e2e (card-markdown.mjs) to probe directly.
  sanitizeMarkdownHtml: (html: string) => sanitizeMarkdownHtml(html),
};

// Build-time config (Vite env). Set these for a deployed/cross-network build:
//   VITE_SIGNAL_URL  — public signaling server, e.g. wss://signal.example.com
//   VITE_STUN        — STUN url (defaults to a public one so hole-punch works)
//   VITE_TURN/_USER/_PASS — optional relay for hostile NATs
//   VITE_DISCOVERY   — how iroh peers find each other: n0 (default) | dht | both
//                      (`?discovery=` overrides); dht = a sealed board record on
//                      pkarr relays, nothing published to n0 DNS
//   VITE_PKARR_RELAYS — comma-separated pkarr relay URLs for dht/both, or `none`
//                      (`?pkarr=` overrides; empty = the built-in defaults)
const env: Record<string, string | undefined> = (import.meta as any).env || {};

/**
 * Can this browser persist the board? We need OPFS with main-thread
 * `createWritable` (Chrome/Edge/Firefox; Safari/iOS 18.4+). Older WebKit has
 * OPFS reads but not writes — the board would render yet lose every edit.
 */
export function storageSupported(): boolean {
  return (
    typeof navigator !== "undefined" &&
    !!navigator.storage?.getDirectory &&
    typeof globalThis.FileSystemFileHandle !== "undefined" &&
    "createWritable" in FileSystemFileHandle.prototype
  );
}

/**
 * Signaling server URL. Priority: `?signal=…` (per-link override) → build-time
 * `VITE_SIGNAL_URL` (the deployed default) → localhost:9000 (dev). A page served
 * over HTTPS (e.g. GitHub Pages) must use `wss://` here — browsers block `ws://`.
 */
function signalUrl(): string {
  const override = new URL(location.href).searchParams.get("signal");
  return (
    override ??
    env.VITE_SIGNAL_URL ??
    `ws://${location.hostname || "localhost"}:9000`
  );
}

/**
 * Connect peer-to-peer and sync the board. A peer's merged edit lands in the
 * synced OPFS tree and fires `riftpipe:file-changed`, which `watch` delivers —
 * so connecting needs no callback; the caller just `watch`es.
 *
 * Default transport is **iroh** — no signaling server, no host you run (traffic
 * rides n0's free relays). `ticket` is the board's link (the app keeps it on the
 * board list, never in the address bar); an empty `ticket` means *this* tab hosts
 * (this browser's own board, minting it when there's none). `?transport=ws` (or
 * `VITE_TRANSPORT=ws`) selects the WebSocket-signaling + WebRTC path instead (used
 * by the native bridge; its room id is the URL hash, and `ticket` is unused).
 * Resolves to whether it connected and, when this tab hosts the board, the ticket
 * it now answers on (the board's link to share and store).
 */
export async function connectPeer(ticket: string): Promise<{ connected: boolean; hostTicket: string | null }> {
  await ready();
  // The lib nudges the app on every merge via `riftpipe:file-changed`; connect
  // just needs a callback argument, so pass a no-op.
  const noop = () => {};
  if (transport() === "iroh") {
    // Discovery must be set before the page's endpoint binds (in irohConnect).
    const q = new URLSearchParams(location.search);
    try {
      setDiscovery(q.get("discovery") ?? env.VITE_DISCOVERY ?? "", q.get("pkarr") ?? env.VITE_PKARR_RELAYS ?? "");
    } catch (e) {
      console.warn("bad discovery config; using n0:", e);
    }
    // The e2e harness's local relays (e2e/boards.mjs launchBrowser; docs/ci.md → Hermetic network): set before
    // the app loads, they replace n0's relays and DNS. Unset in a normal page.
    const net = (globalThis as any).riftpipeIrohNet as { relay?: string; pkarr?: string } | undefined;
    try {
      setIrohNet(net?.relay ?? "", net?.pkarr ?? "");
    } catch (e) {
      console.warn("bad riftpipeIrohNet; using n0's relays and DNS:", e);
    }
    try {
      const result = await irohConnect(ticket, noop);
      if (typeof result === "string" && result) return { connected: true, hostTicket: result };
      return { connected: true, hostTicket: null };
    } catch (e) {
      console.warn("iroh connect failed; working solo:", e);
      return { connected: false, hostTicket: null };
    }
  }

  // WebSocket signaling + WebRTC (native bridge / legacy).
  const id = connectionId();
  if (!id) return { connected: false, hostTicket: null };
  configureIce(
    env.VITE_STUN ?? "stun:stun.l.google.com:19302",
    env.VITE_TURN ?? "",
    env.VITE_TURN_USER ?? "",
    env.VITE_TURN_PASS ?? "",
    false,
  );
  await connectAndSync(signalUrl(), id, noop);
  return { connected: true, hostTicket: null };
}

/** The transport this page connects with: `iroh` (a board link from the board list), or `ws` (a
 *  signaling room id in the hash — the native bridge; no board list). */
export function transport(): string {
  return env.VITE_TRANSPORT ?? new URLSearchParams(location.search).get("transport") ?? "iroh";
}

/** Whether this site starts new boards: config.json's `newBoards` (siteConfig.ts), on until it's read. */
let siteNewBoards = true;

/** Read the site's config.json beside index.html, once at startup. No file, or a fetch that fails, is the
 *  default config (new boards on). */
export async function loadSiteConfig(): Promise<SiteConfig> {
  let text: string | null = null;
  try {
    const res = await fetch(new URL("config.json", document.baseURI), { cache: "no-cache" });
    if (res.ok) text = await res.text();
  } catch {
    // no config.json reachable: the default
  }
  const config = parseSiteConfig(text);
  siteNewBoards = config.newBoards;
  return config;
}

/** Does this browser host a board of its own (a persisted board secret)? Call after `ready()`. */
export function hostsOwnBoard(): boolean {
  return secretGet("riftpipe:board_secret") !== undefined;
}

/**
 * Prepare to host a fresh board: drop the board secret (the next connect with an
 * empty ticket mints a new one ⇒ a new topic and a brand-new, unrelated share link).
 * No reload — the caller connects. The iroh identity
 * (`riftpipe:iroh_sk`) is KEPT: every board this browser hosts shares its
 * EndpointId, and the link's address tells host from joiner per board. Each
 * board's files live in their own OPFS directory (keyed by topic), so the new
 * board starts empty and the other boards' files stay where they are.
 */
export function startNewBoard(): void {
  if (!siteNewBoards) throw new Error("this site only opens board links; it doesn't start new boards");
  // Nothing in OPFS is wiped: boards live under `.boards/<topic>/`, and a
  // pre-scoping tree was already adopted or quarantined (`.legacy-root/`, never
  // synced) on the first connect — decided once, so a new board can't adopt it.
  secretRemove("riftpipe:board_secret");
  // Drop the legacy (board-unscoped) trust log: it belonged to the old board.
  // The per-board claim + epoch announces (`riftpipe:trust:v2:<topic>`,
  // `riftpipe:epochs:<topic>`) are kept ON PURPOSE: the new board has a new
  // topic so they can't collide, and they keep the old board claimed (sealed,
  // owner-only) if this device reopens it with nobody else online. Cost: one
  // small localStorage entry per board ever claimed/joined.
  localStorage.removeItem("riftpipe:trust");
}
