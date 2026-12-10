// A ticket's row (`tickets/<id>/row.toml`): its table spec and the structural changes a card patch
// writes. Pure — no file I/O — so it is unit-testable without the wasm file API.
import type { TableSpec, Value } from "../../../npm/src/rows.ts";

/** The tickets table: one row per card (`tickets/<id>/row.toml`), `card.md` its text field. */
export const TICKETS: TableSpec = {
  name: "tickets",
  fields: { column: "string", position: "int", done: "bool", assignee: "string" },
  text: ["card"],
  index: ["column"],
};

/** The row fields a card patch sets: only the structural fields it names. A title/description-only
 *  patch changes none, so it never re-writes (and re-stamps) a field a peer may be changing. */
export function structuralChanges(patch: { column?: string; position?: number; done?: boolean }): Record<string, Value> {
  const out: Record<string, Value> = {};
  if (patch.column !== undefined) out.column = patch.column;
  if (patch.position !== undefined) out.position = patch.position;
  if (patch.done !== undefined) out.done = patch.done;
  return out;
}
