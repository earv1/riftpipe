import assert from "node:assert/strict";
import { boardFilterStatus, matchesBoardSearch } from "./boardSearch.ts";

const card = {
  title: "Fix Login bug",
  description: "The session cookie expires early.\n\n## Subtasks\n\n- [ ] reproduce",
  tags: ["p1", "needs-review"],
};

Deno.test("matchesBoardSearch — an empty or blank query matches every card", () => {
  assert.equal(matchesBoardSearch(card, ""), true);
  assert.equal(matchesBoardSearch(card, "   "), true);
});

Deno.test("matchesBoardSearch — title, description and #tags, any case", () => {
  assert.equal(matchesBoardSearch(card, "login"), true);
  assert.equal(matchesBoardSearch(card, "COOKIE"), true);
  assert.equal(matchesBoardSearch(card, "reproduce"), true);
  assert.equal(matchesBoardSearch(card, "p1"), true);
  assert.equal(matchesBoardSearch(card, "#needs-review"), true);
  assert.equal(matchesBoardSearch(card, "logout"), false);
});

Deno.test("matchesBoardSearch — every term must match, each in any field", () => {
  assert.equal(matchesBoardSearch(card, "fix cookie #p1"), true);
  assert.equal(matchesBoardSearch(card, "fix logout"), false);
});

Deno.test("matchesBoardSearch — a term does not span two fields", () => {
  assert.equal(matchesBoardSearch({ title: "ab", description: "cd", tags: [] }, "bc"), false);
});

const NONE = { tags: [], noTags: [] };

Deno.test("boardFilterStatus — counts with a query, speaks for the tag filter only when it empties the board", () => {
  assert.equal(boardFilterStatus(5, "", NONE), "");
  assert.equal(boardFilterStatus(2, "", { tags: ["bug"], noTags: [] }), "");
  assert.equal(boardFilterStatus(0, "", { tags: ["bug"], noTags: [] }), "No cards with #bug");
  assert.equal(boardFilterStatus(0, "", { tags: [], noTags: ["ungroomed"] }), "No cards without #ungroomed");
  assert.equal(boardFilterStatus(0, " zzz ", NONE), "No cards match “zzz”");
  assert.equal(boardFilterStatus(1, "login", NONE), "1 card matches “login”");
  assert.equal(boardFilterStatus(3, "login", { tags: ["bug"], noTags: [] }), "3 cards match “login” with #bug");
  assert.equal(boardFilterStatus(0, "login", { tags: [], noTags: ["ungroomed"] }), "No cards match “login” without #ungroomed");
  assert.equal(boardFilterStatus(2, "login", { tags: ["a", "b"], noTags: ["c"] }), "2 cards match “login” with #a #b without #c");
  assert.equal(boardFilterStatus(0, "", { tags: [], noTags: ["c", "d"] }), "No cards without #c #d");
});
