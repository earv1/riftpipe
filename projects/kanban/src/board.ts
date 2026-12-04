// The kanban domain model, wired to the browser: boardCore.ts's ops over the synced OPFS tree
// (fs.ts) and the lib's event log (events.ts). Pure format helpers live in boardFormat.ts;
// the riftboard CLI runs the same boardCore over a local dir.
import { read, readBytes, write, writeBytes, list, remove, isDeleted, isFile, boardId, walAppend, walEntries } from "./fs.ts";
import { logEvent } from "./events.ts";
import { createBoard, type BoardFs } from "./boardCore.ts";
import { subdirFs } from "./boardFs.ts";
import { isValidProjectSlug } from "./projects.ts";
export * from "./boardFormat.ts";
export { TICKETS } from "./ticketRow.ts";
export { EDIT_SETTLE_MS } from "./editSettle.ts";
export type { BoardApi, BoardDeps, BoardFs, RootMigration } from "./boardCore.ts";
export { migrationMessage, MIGRATED_MARKER } from "./boardCore.ts";

const treeFs: BoardFs = { read, write, remove, list, isDeleted, isFile, readBytes, writeBytes };

const api = createBoard({
  fs: treeFs,
  fsOf: (p) => {
    if (!isValidProjectSlug(p)) throw new Error(`invalid project “${p}”`);
    return subdirFs(treeFs, p);
  },
  logEvent: (kind, data, project) => logEvent(kind, data, project || undefined),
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
} = api;

if (typeof window !== "undefined") {
  window.addEventListener("pagehide", () => void flushPendingEdits());
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") void flushPendingEdits();
  });
}
