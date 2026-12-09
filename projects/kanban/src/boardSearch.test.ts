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

Deno.test("boardFilterStatus — counts with a query, speaks for the tag filter only when it empties the board", () => {
  assert.equal(boardFilterStatus(5, "", ""), "");
  assert.equal(boardFilterStatus(2, "", "bug"), "");
  assert.equal(boardFilterStatus(0, "", "bug"), "No cards with #bug");
  assert.equal(boardFilterStatus(0, "", "!ungroomed"), "No cards without #ungroomed");
  assert.equal(boardFilterStatus(0, " zzz ", ""), "No cards match “zzz”");
  assert.equal(boardFilterStatus(1, "login", ""), "1 card matches “login”");
  assert.equal(boardFilterStatus(3, "login", "bug"), "3 cards match “login” with #bug");
  assert.equal(boardFilterStatus(0, "login", "!ungroomed"), "No cards match “login” without #ungroomed");
});
