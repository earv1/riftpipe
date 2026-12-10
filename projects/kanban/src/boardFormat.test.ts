import assert from "node:assert/strict";
import { appendSection, isValidRepo, parseBoardMd } from "./boardFormat.ts";

Deno.test("appendSection — appends a block, with or without a heading, after a blank line", () => {
  assert.equal(appendSection("", "x"), "x");
  assert.equal(appendSection("a\n\n", "b"), "a\n\nb");
  assert.equal(appendSection("a", " notes ", "Grooming"), "a\n\n## Grooming\n\nnotes");
});

Deno.test("parseBoardMd — an optional `repo: owner/name` line names the board's GitHub repo; columns and title ignore it", () => {
  const text = "# riftpipe\n\nrepo: earv1/riftpipe\n\n- Todo\n- Done\n";
  assert.deepEqual(parseBoardMd(text), { title: "riftpipe", columns: ["Todo", "Done"], repo: "earv1/riftpipe" });
  assert.equal(parseBoardMd("# B\n\n- Todo\n").repo, null);
  // Not a repo: left unset (and never a column or the title).
  for (const bad of ["repo: earv1", "repo: https://github.com/earv1/riftpipe", "repo: a/b c", "repo: -x/y", "repo: x/..", "repo:"]) {
    assert.equal(parseBoardMd(`# B\n${bad}\n- Todo\n`).repo, null, bad);
  }
  assert.equal(parseBoardMd("# B\nrepo:   o-1/n.a_me  \n").repo, "o-1/n.a_me");
  // The first valid one wins.
  assert.equal(parseBoardMd("repo: a/b\nrepo: c/d\n").repo, "a/b");
});

Deno.test("isValidRepo — owner/name as GitHub allows", () => {
  for (const ok of ["earv1/riftpipe", "a/b", "my-org/my.repo_1"]) assert.equal(isValidRepo(ok), true, ok);
  for (const bad of ["", "earv1", "a/b/c", "-a/b", "a/", "/b", "a/b c", "a/.", "a/..", "a b/c"]) assert.equal(isValidRepo(bad), false, bad);
});

Deno.test("parseBoardMd — a column listed twice counts once, where it first appears", () => {
  assert.deepEqual(parseBoardMd("# B\n- Todo\n- Review\n- Done\n- Review\n").columns, ["Todo", "Review", "Done"]);
  // In any case: two devices adding `review` and `Review` at once.
  assert.deepEqual(parseBoardMd("# B\n- Todo\n- review\n- Review\n- Done\n").columns, ["Todo", "review", "Done"]);
});
