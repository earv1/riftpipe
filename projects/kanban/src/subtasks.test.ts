import assert from "node:assert/strict";
import { addSubtask, findSubtask, parseSubtasks, progressLabel, setSubtaskDone, setSubtaskDoneMatching, subtaskProgress } from "./subtasks.ts";

const DESC = [
  "Intro with a [ ] that isn't a task.",
  "",
  "## Subtasks",
  "",
  "- [ ] write the parser",
  "- [x] render boxes",
  "  - [X] nested, counted",
  "* [ ] other bullet",
  "1. [ ] ordered",
  "> - [x] quoted",
  "",
  "```",
  "- [ ] in a fence: not a task",
  "```",
  "",
  "    - [ ] indented code: not a task",
  "",
  "- [ ]",
  "- [] no space",
  "- plain item",
].join("\n");

Deno.test("parseSubtasks — every task item, with its line, state and text; code, empty boxes and plain items aren't", () => {
  assert.deepEqual(parseSubtasks(DESC), [
    { line: 4, done: false, text: "write the parser" },
    { line: 5, done: true, text: "render boxes" },
    { line: 6, done: true, text: "nested, counted" },
    { line: 7, done: false, text: "other bullet" },
    { line: 8, done: false, text: "ordered" },
    { line: 9, done: true, text: "quoted" },
  ]);
  assert.deepEqual(parseSubtasks("no tasks here"), []);
  assert.deepEqual(parseSubtasks(""), []);
});

Deno.test("subtaskProgress / progressLabel — done of total", () => {
  assert.deepEqual(subtaskProgress(DESC), { done: 3, total: 6 });
  assert.deepEqual(subtaskProgress("text"), { done: 0, total: 0 });
  assert.equal(progressLabel({ done: 3, total: 7 }), "3 of 7 subtasks done");
  assert.equal(progressLabel({ done: 1, total: 1 }), "1 of 1 subtask done");
});

Deno.test("setSubtaskDone — changes only that item's box character", () => {
  const ticked = setSubtaskDone(DESC, 0, true);
  const before = DESC.split("\n");
  const after = ticked.split("\n");
  assert.equal(after[4], "- [x] write the parser");
  assert.deepEqual(after.filter((_, i) => i !== 4), before.filter((_, i) => i !== 4));
  assert.equal(setSubtaskDone(DESC, 2, false).split("\n")[6], "  - [ ] nested, counted");
  assert.equal(setSubtaskDone(DESC, 5, false).split("\n")[9], "> - [ ] quoted");
  assert.equal(setSubtaskDone(DESC, 4, true).split("\n")[8], "1. [x] ordered");
  // Ticking a ticked item is a no-op; an index past the end changes nothing.
  assert.equal(setSubtaskDone(DESC, 1, true), DESC);
  assert.equal(setSubtaskDone(DESC, 6, true), DESC);
  // A box inside the text stays put.
  assert.equal(setSubtaskDone("- [ ] keep [ ] this", 0, true), "- [x] keep [ ] this");
});

Deno.test("setSubtaskDoneMatching — a tick made in an older copy lands on its item in the text stored now, keeping what changed meanwhile", () => {
  const seen = "## Subtasks\n\n- [ ] one\n- [ ] two\n- [ ] three";
  // Unchanged text: the item at that index.
  assert.equal(setSubtaskDoneMatching(seen, seen, 1, true), setSubtaskDone(seen, 1, true));
  // A peer added an item above and edited another line: "two" is now item 2; both changes kept.
  const remote = "## Subtasks\n\n- [ ] zero\n- [ ] one\n- [ ] two\n- [ ] three (edited)";
  assert.equal(setSubtaskDoneMatching(remote, seen, 1, true), "## Subtasks\n\n- [ ] zero\n- [ ] one\n- [x] two\n- [ ] three (edited)");
  // A second tick made before the first one was stored: applied to the stored text, both stay.
  const stored = setSubtaskDoneMatching(seen, seen, 0, true);
  const seenAfterFirst = setSubtaskDone(seen, 0, true);
  assert.equal(setSubtaskDoneMatching(stored, seenAfterFirst, 2, true), "## Subtasks\n\n- [x] one\n- [ ] two\n- [x] three");
  // The same text twice: the one that comes as often before it.
  const twice = "- [ ] a\n- [ ] dup\n- [ ] b\n- [ ] dup";
  assert.equal(setSubtaskDoneMatching("- [ ] new\n" + twice, twice, 3, true), "- [ ] new\n- [ ] a\n- [ ] dup\n- [ ] b\n- [x] dup");
  assert.equal(setSubtaskDoneMatching("- [ ] new\n" + twice, twice, 1, true), "- [ ] new\n- [ ] a\n- [x] dup\n- [ ] b\n- [ ] dup");
  // An item edited away, or an index past the end: nothing changes.
  assert.equal(setSubtaskDoneMatching(remote, seen.replace("two", "gone"), 1, true), remote);
  assert.equal(setSubtaskDoneMatching(remote, seen, 9, true), remote);
});

Deno.test("addSubtask — a new section when there's none, else after the section's last item", () => {
  assert.equal(addSubtask("", "first"), "## Subtasks\n\n- [ ] first");
  assert.equal(addSubtask("Some text.\n", "first"), "Some text.\n\n## Subtasks\n\n- [ ] first");
  assert.equal(
    addSubtask("## Subtasks\n\n- [ ] a\n- [x] b\n\n## Notes\n\nn", "c"),
    "## Subtasks\n\n- [ ] a\n- [x] b\n- [ ] c\n\n## Notes\n\nn",
  );
  // Nested items and continuation lines stay with their item; the top-level marker is reused.
  assert.equal(addSubtask("### subtasks\n* [ ] a\n  * [ ] a1\n  more of a", "b"), "### subtasks\n* [ ] a\n  * [ ] a1\n  more of a\n* [ ] b");
  // An ordered list counts on.
  assert.equal(addSubtask("## Subtasks\n1. [ ] a\n2. [ ] b", "c"), "## Subtasks\n1. [ ] a\n2. [ ] b\n3. [ ] c");
  // A section with no items yet: after its last line, before the next section.
  assert.equal(addSubtask("## Subtasks\n\nTo do:\n\n## Next\nx", "a"), "## Subtasks\n\nTo do:\n\n- [ ] a\n\n## Next\nx");
  // Task items outside the section don't decide where it goes.
  assert.equal(addSubtask("- [ ] elsewhere\n\n## Subtasks\n", "a"), "- [ ] elsewhere\n\n## Subtasks\n\n- [ ] a");
  // One line of text; never empty.
  assert.equal(addSubtask("", "two\nlines"), "## Subtasks\n\n- [ ] two lines");
  assert.throws(() => addSubtask("", "  "));
});

Deno.test("subtasks in CRLF and lone-CR text — lines counted as markdown-it counts them, separators kept on edit", () => {
  for (const eol of ["\r\n", "\r"]) {
    const name = JSON.stringify(eol);
    const desc = ["Intro", "", "## Subtasks", "", "- [ ] one", "- [x] two", "", "## Notes", "", "n"].join(eol);
    assert.deepEqual(parseSubtasks(desc), [
      { line: 4, done: false, text: "one" },
      { line: 5, done: true, text: "two" },
    ], name);
    assert.deepEqual(subtaskProgress(desc), { done: 1, total: 2 }, name);
    assert.equal(setSubtaskDone(desc, 0, true), desc.replace("- [ ] one", "- [x] one"), name);
    assert.equal(setSubtaskDone(desc, 1, false), desc.replace("- [x] two", "- [ ] two"), name);
    assert.equal(addSubtask(desc, "three"), desc.replace(`- [x] two${eol}`, `- [x] two${eol}- [ ] three${eol}`), name);
    assert.equal(addSubtask(`Text${eol}`, "a"), `Text${eol}${eol}## Subtasks${eol}${eol}- [ ] a`, name);
    assert.equal(addSubtask(`## Subtasks${eol}${eol}To do:${eol}${eol}## Next`, "a"), `## Subtasks${eol}${eol}To do:${eol}${eol}- [ ] a${eol}${eol}## Next`, name);
  }
  // Mixed separators: each kept where it was; the item after a lone CR is still found.
  const mixed = "a\r\n- [ ] one\r- [ ] two\nend";
  assert.equal(parseSubtasks(mixed).length, 2);
  assert.equal(setSubtaskDone(mixed, 1, true), "a\r\n- [ ] one\r- [x] two\nend");
});

Deno.test("findSubtask — a 1-based number, an exact text, else a unique substring", () => {
  const items = parseSubtasks("- [ ] write docs\n- [ ] write tests\n- [x] Ship");
  assert.equal(findSubtask(items, "2"), 1);
  assert.equal(findSubtask(items, "ship"), 2);
  assert.equal(findSubtask(items, "docs"), 0);
  assert.throws(() => findSubtask(items, "4"), /no subtask 4 \(there are 3\)/);
  assert.throws(() => findSubtask(items, "0"), /no subtask 0/);
  assert.throws(() => findSubtask(items, "write"), /matches subtasks 1, 2/);
  assert.throws(() => findSubtask(items, "nope"), /no subtask matches/);
});
