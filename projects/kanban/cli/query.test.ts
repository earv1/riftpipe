import assert from "node:assert/strict";
import { type CardRow, cardJson, filterCards, formatCardLine, sortCards } from "./query.ts";

const rows: CardRow[] = [
  { project: "alpha", id: "a1", title: "Alpha One", column: "Todo", position: 0, done: false, tags: ["bug", "p1"], assignee: null, description: "", subtasks: { done: 0, total: 0 }, updated: "2024-01-02T00:00:00.000Z" },
  { project: "alpha", id: "a2", title: "Alpha Two", column: "Todo", position: 1, done: false, tags: [], assignee: "unseen", description: "", subtasks: { done: 0, total: 0 }, updated: null },
  { project: "beta", id: "b1", title: "Beta One", column: "Doing", position: 0, done: true, tags: ["bug"], assignee: "everyone", description: "", subtasks: { done: 0, total: 0 }, updated: "2024-01-01T00:00:00.000Z" },
  { project: "beta", id: "b2", title: "Beta Two", column: "Backlog", position: 0, done: false, tags: [], assignee: "pi riftpipe 2", description: "", subtasks: { done: 0, total: 0 }, updated: "2024-01-03T00:00:00.000Z" },
  { project: "gamma", id: "g1", title: "Gamma One", column: "Todo", position: 0, done: false, tags: ["ungroomed"], assignee: null, description: "", subtasks: { done: 0, total: 0 }, updated: null },
];

const columnOrder: Record<string, string[]> = {
  alpha: ["Todo", "Doing"],
  beta: ["Backlog", "Doing"],
  gamma: ["Todo"],
};

const ids = (out: CardRow[]) => out.map((r) => r.id);

Deno.test("filterCards — not done, groomed, Todo, project alpha", () => {
  const out = filterCards(rows, { projects: ["alpha"], columns: ["Todo"], tags: [], noTags: ["ungroomed"], done: false, assignees: [] });
  assert.deepEqual(ids(out), ["a1", "a2"]);
});

Deno.test("filterCards — tags requires every tag in the list", () => {
  const out = filterCards(rows, { projects: null, columns: [], tags: ["bug", "p1"], noTags: [], done: null, assignees: [] });
  assert.deepEqual(ids(out), ["a1"]);
});

Deno.test("filterCards — projects: null spans every board", () => {
  const out = filterCards(rows, { projects: null, columns: [], tags: [], noTags: [], done: null, assignees: [] });
  assert.deepEqual(ids(out), ["a1", "a2", "b1", "b2", "g1"]);
});

Deno.test("filterCards — assignees: any of the names, exact; unassigned cards never match", () => {
  const f = { projects: null, columns: [], tags: [], noTags: [], done: null };
  assert.deepEqual(ids(filterCards(rows, { ...f, assignees: ["unseen"] })), ["a2"]);
  assert.deepEqual(ids(filterCards(rows, { ...f, assignees: ["everyone", "pi riftpipe 2"] })), ["b1", "b2"]);
  assert.deepEqual(ids(filterCards(rows, { ...f, assignees: ["Unseen"] })), []);
});

Deno.test("sortCards — board order: project, then the column's index in columnOrder, then position, then id", () => {
  const out = sortCards(rows, "board", false, columnOrder);
  assert.deepEqual(ids(out), ["a1", "a2", "b2", "b1", "g1"]);
});

Deno.test("sortCards — updated: desc puts the newest first, asc the oldest first, null rows always last", () => {
  const desc = sortCards(rows, "updated", true, columnOrder);
  assert.deepEqual(ids(desc), ["b2", "a1", "b1", "a2", "g1"]);

  const asc = sortCards(rows, "updated", false, columnOrder);
  assert.deepEqual(ids(asc), ["b1", "a1", "b2", "a2", "g1"]);
});

Deno.test("formatCardLine — exact string; [done/total] after the title only with subtasks, then @assignee", () => {
  assert.equal(formatCardLine(rows[0]), "alpha/a1  [Todo]  ·  Alpha One  #bug  #p1");
  assert.equal(formatCardLine(rows[2]), "beta/b1  [Doing]  ✓  Beta One  @everyone  #bug");
  assert.equal(formatCardLine({ ...rows[0], subtasks: { done: 3, total: 7 } }), "alpha/a1  [Todo]  ·  Alpha One  [3/7]  #bug  #p1");
  assert.equal(formatCardLine({ ...rows[2], column: "Done", archived: true }), "beta/b1  [Done · archived]  ✓  Beta One  @everyone  #bug");
  assert.equal(formatCardLine({ ...rows[1], subtasks: { done: 1, total: 2 } }), "alpha/a2  [Todo]  ·  Alpha Two  [1/2]  @unseen");
});

Deno.test("cardJson — the card row's JSON shape", () => {
  assert.deepEqual(cardJson(rows[0]), {
    project: "alpha",
    id: "a1",
    title: "Alpha One",
    column: "Todo",
    position: 0,
    done: false,
    tags: ["bug", "p1"],
    assignee: null,
    subtasks: { done: 0, total: 0 },
    updated: "2024-01-02T00:00:00.000Z",
    archived: false,
  });
  assert.equal(cardJson({ ...rows[0], archived: true }).archived, true);
  assert.equal(cardJson(rows[3]).assignee, "pi riftpipe 2");
});
