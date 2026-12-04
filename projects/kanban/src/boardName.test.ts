import assert from "node:assert/strict";
import {
  boardNameToml,
  cleanBoardName,
  MAX_BOARD_NAME,
  parseBoardName,
} from "./boardName.ts";

Deno.test("boardName: round trip parseBoardName(boardNameToml(n))", () => {
  for (const n of ["riftpipe", 'Client "X"', "a\\b"]) {
    assert.equal(parseBoardName(boardNameToml(n)), n);
  }
});

Deno.test("cleanBoardName: trims and collapses inner whitespace runs", () => {
  assert.equal(cleanBoardName("  My   Board\n"), "My Board");
});

Deno.test("cleanBoardName: throws on empty and 81-char names", () => {
  assert.throws(() => cleanBoardName(""), /a board needs a name/);
  assert.throws(() => cleanBoardName("   \n\t "), /a board needs a name/);
  assert.throws(
    () => cleanBoardName("a".repeat(MAX_BOARD_NAME + 1)),
    new RegExp(`a board name has at most ${MAX_BOARD_NAME} characters`),
  );
  assert.equal(cleanBoardName("a".repeat(MAX_BOARD_NAME)).length, MAX_BOARD_NAME);
});

Deno.test("parseBoardName: ignores other keys and comments", () => {
  assert.equal(parseBoardName('# x\nfoo = 1\nname = "B" # c\n'), "B");
});

Deno.test("parseBoardName: returns null for blank, single-quoted, or empty file", () => {
  assert.equal(parseBoardName('name = ""\n'), null);
  assert.equal(parseBoardName('name = "   "\n'), null);
  assert.equal(parseBoardName("name = 'single'\n"), null);
  assert.equal(parseBoardName(""), null);
});
