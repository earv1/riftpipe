import assert from "node:assert/strict";
import { restoreMessage } from "./quarantine.ts";

Deno.test("restoreMessage — all restored", () => {
  assert.equal(restoreMessage({ requested: ["a.md", "b.md"], restored: ["a.md", "b.md"], remaining: [] }), "Restored 2 files.");
  assert.equal(restoreMessage({ requested: ["a.md"], restored: ["a.md"], remaining: [] }), "Restored 1 file.");
});

Deno.test("restoreMessage — a path the board already has is still quarantined", () => {
  assert.equal(
    restoreMessage({ requested: ["a.md", "board.md"], restored: ["a.md"], remaining: ["board.md"] }),
    "Restored 1 file. Not restored (this board already has a file there): board.md",
  );
});

Deno.test("restoreMessage — a path moved by another tab is not blamed on the board", () => {
  assert.equal(
    restoreMessage({ requested: ["a.md", "b.md"], restored: ["a.md"], remaining: [] }),
    "Restored 1 file. No longer in Recovered files (moved elsewhere, e.g. in another tab): b.md",
  );
  assert.equal(
    restoreMessage({ requested: ["b.md"], restored: [], remaining: [] }),
    "No longer in Recovered files (moved elsewhere, e.g. in another tab): b.md",
  );
});

Deno.test("restoreMessage — an error still reports what moved before it", () => {
  assert.equal(
    restoreMessage({ requested: ["a.md", "b.md", "c.md"], restored: null, remaining: ["b.md", "c.md"], error: "TypeMismatchError" }),
    "Restore stopped by an error: TypeMismatchError. Restored 1 file. Not restored: b.md, c.md",
  );
  assert.equal(
    restoreMessage({ requested: ["a.md"], restored: null, remaining: ["a.md"], error: "boom" }),
    "Restore stopped by an error: boom. Not restored: a.md",
  );
});

Deno.test("restoreMessage — a board switch stops the run", () => {
  assert.equal(
    restoreMessage({ requested: ["a.md", "b.md"], restored: ["a.md"], remaining: ["b.md"], boardChanged: true }),
    "Restore stopped: the board changed. Restored 1 file into the previous board. Not restored: b.md",
  );
});

Deno.test("restoreMessage — nothing requested", () => {
  assert.equal(restoreMessage({ requested: [], restored: [], remaining: [] }), "Nothing restored.");
});
