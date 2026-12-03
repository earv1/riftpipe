import assert from "node:assert/strict";
import { appendSection } from "./boardFormat.ts";

Deno.test("appendSection — appends a block, with or without a heading, after a blank line", () => {
  assert.equal(appendSection("", "x"), "x");
  assert.equal(appendSection("a\n\n", "b"), "a\n\nb");
  assert.equal(appendSection("a", " notes ", "Grooming"), "a\n\n## Grooming\n\nnotes");
});
