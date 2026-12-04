// The kanban domain model, wired to the browser: boardCore.ts's ops over the synced OPFS tree
// (fs.ts) and the lib's event log (events.ts). Pure format helpers live in boardFormat.ts;
// the riftboard CLI runs the same boardCore over a local dir.
//
// One board is live (its link is in `location.hash`; the wasm's active tree holds its files at
// the root); every other board on this browser's list is read from its local copy, read-only.
import { read, readBytes, write, writeBytes, list, remove, isDeleted, isFile, boardId, walAppend, walEntries, readIn, readBytesIn, listIn, isFileIn } from "./fs.ts";
import { logEvent, setLiveScope } from "./events.ts";
import { createBoard, type BoardFs } from "./boardCore.ts";
import { readOnlyFs, ReadOnlyBoardError, type ReadSide } from "./readOnlyFs.ts";
export * from "./boardFormat.ts";
export { TICKETS } from "./ticketRow.ts";
export { EDIT_SETTLE_MS } from "./editSettle.ts";
export type { BoardApi, BoardDeps, BoardFs, RootMigration } from "./boardCore.ts";
export { migrationMessage, MIGRATED_MARKER } from "./boardCore.ts";
export { ReadOnlyBoardError } from "./readOnlyFs.ts";

const treeFs: BoardFs = { read, write, remove, list, isDeleted, isFile, readBytes, writeBytes };

/** The live board ({slug, topic}), or null before one is open. */
let liveOf: () => { slug: string; topic: string } | null = () => null;
/** A listed board's topic (64 hex) by slug, or null. */
let topicOfSlug: (slug: string) => string | null = () => null;

/** Tell the board model which board is live and how to find the others' local copies. */
export function setBoards(
  live: () => { slug: string; topic: string } | null,
  topicOf: (slug: string) => string | null,
): void {
  liveOf = live;
  topicOfSlug = topicOf;
  setLiveScope(() => live()?.slug ?? "");
}

/** The live board's slug, or null. */
export function liveSlug(): string | null {
  return liveOf()?.slug ?? null;
}

/** A listed board's topic (64 hex) by slug, or null. */
export function boardTopic(slug: string): string | null {
  return topicOfSlug(slug);
}

const NOTHING: ReadSide = {
  read: async () => null,
  readBytes: async () => null,
  list: async () => [],
  isFile: async () => false,
};

function readSideOf(topic: string | null): ReadSide {
  if (topic === null) return NOTHING;
  return {
    read: (p) => readIn(topic, p),
    readBytes: (p) => readBytesIn(topic, p),
    list: (p) => listIn(topic, p),
    isFile: (p) => isFileIn(topic, p),
  };
}

const api = createBoard({
  fs: treeFs,
  fsOf: (slug) => (slug === liveSlug() ? treeFs : readOnlyFs(readSideOf(topicOfSlug(slug)), slug)),
  logEvent: async (kind, data, project) => {
    if (project !== liveSlug()) throw new ReadOnlyBoardError(project);
    await logEvent(kind, data, undefined);
  },
  boardId,
  migrateVotes: async (from, to) => {
    if ((await walEntries(to)).length > 0) return; // already carried over (or voted on since)
    for (const e of await walEntries(from)) await walAppend(to, e.payload);
  },
});
export const {
  getBoard, getCard, getCardDetail, addCard, patchCard, moveCard, setTags, flushPendingEdits, addComment, deleteCard,
  cleanLeftovers, listAttachments, addAttachment, readAttachment, deleteAttachment, deleteComment,
  listProjects, createProject, renameProject, getAllBoards, hasRootBoard, migrateRootBoard,
  boardName, backfillBoardName, renameBoard, initBoard,
} = api;

if (typeof window !== "undefined") {
  window.addEventListener("pagehide", () => void flushPendingEdits());
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") void flushPendingEdits();
  });
}
