import assert from "node:assert/strict";
import {
  allTags,
  cleanTags,
  isValidTag,
  matchesTagFilter,
  normalizeTag,
  tagChanges,
  tagRowFields,
  tagsFromRow,
} from "./tags.ts";

Deno.test("normalizeTag", () => {
  assert.equal(normalizeTag("#Needs Review"), "needs-review");
  assert.equal(normalizeTag("  BUG "), "bug");
  assert.equal(normalizeTag("!!!"), "");
});

Deno.test("isValidTag", () => {
  assert.equal(isValidTag("p1"), true);
  assert.equal(isValidTag(""), false);
  assert.equal(isValidTag("-x"), false);
  assert.equal(isValidTag("a_b"), false);
});

Deno.test("tagsFromRow", () => {
  const text = 'column = "Todo"\ntag-bug = true\ntag-ungroomed = true\ntag-off = false\ntag-Bad = true\n';
  assert.deepEqual(tagsFromRow(text), ["bug", "ungroomed"]);
});

Deno.test("cleanTags", () => {
  assert.deepEqual(cleanTags(["Bug", "bug", "#p1"]), ["bug", "p1"]);
  assert.throws(() => cleanTags(["!!"]));
});

Deno.test("tagRowFields", () => {
  assert.deepEqual(tagRowFields(["b", "a"]), { "tag-a": true, "tag-b": true });
});

Deno.test("tagChanges", () => {
  assert.deepEqual(
    tagChanges(["ungroomed", "bug"], ["p1", "bug"], ["ungroomed", "nope"]),
    { changes: { "tag-p1": true, "tag-ungroomed": null }, added: ["p1"], removed: ["ungroomed"] },
  );
  assert.throws(() => tagChanges([], ["x"], ["x"]));
});

Deno.test("matchesTagFilter", () => {
  assert.equal(matchesTagFilter(["a"], ""), true);
  assert.equal(matchesTagFilter(["a"], "a"), true);
  assert.equal(matchesTagFilter(["a"], "b"), false);
  assert.equal(matchesTagFilter(["a"], "!a"), false);
  assert.equal(matchesTagFilter([], "!ungroomed"), true);
});

Deno.test("allTags", () => {
  assert.deepEqual(allTags([{ tags: ["b"] }, { tags: ["a", "b"] }]), ["a", "b"]);
});
