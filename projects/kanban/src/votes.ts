// kanban votes: STATE = `votes.wal` (synced, append-only, one frame per vote);
// VIEW = the per-card tally (derived here, never written). Pure, so it is
// unit-tested; `readVotes`/`vote` (api.ts) do the I/O over the file API.
import { projectPath } from "./projects.ts";

/** A board's vote log, relative to its project dir. */
export const VOTES_PATH = "votes.wal";

/** `project`'s vote log path. */
export function votesPath(project: string): string {
  return projectPath(project, VOTES_PATH);
}

/** The card id a vote payload (`{"card":"<id>"}`) names, or `null` if malformed. */
export function parseVote(payload: string): string | null {
  try {
    const v = JSON.parse(payload);
    return v && typeof v === "object" && typeof v.card === "string" && v.card !== "" ? v.card : null;
  } catch {
    return null;
  }
}

/** Votes per card id over the log's entries (any order gives the same tally). A
 *  prototype-less object, so a card id like `__proto__` or `constructor` is just a key. */
export function tallyVotes(entries: { payload: string }[]): Record<string, number> {
  const out: Record<string, number> = Object.create(null);
  for (const e of entries) {
    const card = parseVote(e.payload);
    if (card !== null) out[card] = (out[card] ?? 0) + 1;
  }
  return out;
}

/** A vote's payload for `cardId`. */
export function votePayload(cardId: string): string {
  return JSON.stringify({ card: cardId });
}
