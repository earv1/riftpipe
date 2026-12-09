import assert from "node:assert/strict";
import { structuralChanges, TICKETS } from "./ticketRow.ts";

Deno.test("structuralChanges — only the structural fields a patch names", () => {
  assert.deepEqual(structuralChanges({ column: "Doing" }), { column: "Doing" });
  assert.deepEqual(structuralChanges({ done: false, position: 0 }), { done: false, position: 0 });
  assert.deepEqual(structuralChanges({ column: "Todo", position: 2, done: true }), { column: "Todo", position: 2, done: true });
});

Deno.test("structuralChanges — a title/description-only patch writes no row field", () => {
  // The shape patchCard passes (Partial<Card> & { description }), with only text fields set.
  const patch: { title?: string; description?: string; column?: string; done?: boolean } = { title: "t", description: "d" };
  assert.deepEqual(structuralChanges(patch), {});
  assert.deepEqual(structuralChanges({}), {});
});

Deno.test("TICKETS — every structural field is typed", () => {
  assert.deepEqual(Object.keys(TICKETS.fields ?? {}).sort(), ["assignee", "column", "done", "position"]);
});
