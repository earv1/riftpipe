import assert from "node:assert/strict";
import { assigneeChoices, cleanAssignee, EVERYONE, MAX_ASSIGNEE_LEN } from "./assignee.ts";

Deno.test("cleanAssignee — trimmed, inner whitespace as one space, empty = null", () => {
  assert.equal(cleanAssignee("  unseen "), "unseen");
  assert.equal(cleanAssignee("pi \t riftpipe\n2"), "pi riftpipe 2");
  assert.equal(cleanAssignee("Ann"), "Ann");
  assert.equal(cleanAssignee(""), null);
  assert.equal(cleanAssignee("   "), null);
  assert.equal(cleanAssignee("x".repeat(MAX_ASSIGNEE_LEN)), "x".repeat(MAX_ASSIGNEE_LEN));
});

Deno.test("cleanAssignee — too long or a control character throws", () => {
  assert.throws(() => cleanAssignee("x".repeat(MAX_ASSIGNEE_LEN + 1)), /invalid assignee/);
  assert.throws(() => cleanAssignee("a\u0000b"), /invalid assignee/);
  assert.throws(() => cleanAssignee("a\u007fb"), /invalid assignee/);
});

Deno.test("assigneeChoices — everyone first, then the board names sorted and unique", () => {
  assert.deepEqual(assigneeChoices(["unseen", "riftpipe", " unseen", "", EVERYONE, "agents"]), [EVERYONE, "agents", "riftpipe", "unseen"]);
  assert.deepEqual(assigneeChoices([]), [EVERYONE]);
});
