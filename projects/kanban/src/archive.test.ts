import assert from "node:assert/strict";
import {
  archiveSearch,
  type ArchivedCard,
  cardAccess,
  matchesArchiveSearch,
  parseArchiveParam,
  sortArchived,
} from "./archive.ts";

Deno.test("sortArchived — archived-at descending (null last), then position descending, then id", () => {
  const c = (id: string, archivedAt: string | null, position: number): ArchivedCard => ({
    id,
    title: id,
    column: "Done",
    position,
    done: true,
    tags: [],
    assignee: null,
    description: "",
    subtasks: { done: 0, total: 0 },
    archivedAt,
  });
  const a = c("a", "2026-01-01T00:00:00.000Z", 5);
  const b = c("b", "2026-01-02T00:00:00.000Z", 1);
  const cc = c("c", "2026-01-02T00:00:00.000Z", 3);
  const d = c("d", null, 9);
  const e = c("e", "2026-01-02T00:00:00.000Z", 3);
  const input = [a, b, cc, d, e];
  const snapshot = [...input];
  assert.deepEqual(sortArchived(input).map((x) => x.id), ["c", "e", "b", "a", "d"]);
  assert.deepEqual(input, snapshot);
});

Deno.test("matchesArchiveSearch — every term, any case, in title, id or #tags", () => {
  const card = {
    id: "tk_00ab12cd",
    title: "Fix Login bug",
    column: "Done",
    position: 0,
    done: true,
    tags: ["p1"],
    assignee: null,
    description: "",
    subtasks: { done: 0, total: 0 },
  };
  assert.equal(matchesArchiveSearch(card, ""), true);
  assert.equal(matchesArchiveSearch(card, "login"), true);
  assert.equal(matchesArchiveSearch(card, "FIX bug"), true);
  assert.equal(matchesArchiveSearch(card, "00ab"), true);
  assert.equal(matchesArchiveSearch(card, "#p1"), true);
  assert.equal(matchesArchiveSearch(card, "p1 login"), true);
  assert.equal(matchesArchiveSearch(card, "logout"), false);
  assert.equal(matchesArchiveSearch(card, "login #p2"), false);
});

Deno.test("parseArchiveParam / archiveSearch", () => {
  assert.equal(parseArchiveParam("?b=a&archive=1"), true);
  assert.equal(parseArchiveParam("?b=a"), false);
  assert.equal(archiveSearch("?b=a", true), "?b=a&archive=1");
  assert.equal(archiveSearch("?b=a&archive=1&card=tk_1", false), "?b=a&card=tk_1");
  assert.equal(archiveSearch("?archive=1", false), "");
  assert.equal(archiveSearch("?b=a&archive=1", true), "?b=a&archive=1");
});

Deno.test("cardAccess — an archived card is read-only with Reopen for a writer; a viewer never gets Reopen", () => {
  assert.deepEqual(cardAccess(false, false), { readOnly: false, reopen: false });
  assert.deepEqual(cardAccess(false, true), { readOnly: true, reopen: true });
  assert.deepEqual(cardAccess(true, true), { readOnly: true, reopen: false });
  assert.deepEqual(cardAccess(true, false), { readOnly: true, reopen: false });
});
