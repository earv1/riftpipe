import assert from "node:assert/strict";
import { eventLine, eventsDir, logPath, nextSegmentSeq, planAppend, segmentPath } from "./eventLog.ts";

Deno.test("eventsDir / logPath / segmentPath", () => {
  assert.equal(eventsDir(""), "events");
  assert.equal(eventsDir("alpha"), "alpha/events");
  assert.equal(segmentPath("", "d", 3), "events/d.000003.jsonl");
  assert.equal(segmentPath("alpha", "d", 3), "alpha/events/d.000003.jsonl");
  assert.equal(logPath("alpha", "d"), "alpha/events/d.jsonl");
});

Deno.test("nextSegmentSeq", () => {
  assert.equal(
    nextSegmentSeq(["d.jsonl", "d.000002.jsonl", "d.000010.jsonl", "e.000099.jsonl", "d.x.jsonl"], "d"),
    11,
  );
  assert.equal(nextSegmentSeq([], "d"), 1);
});

Deno.test("planAppend", () => {
  assert.deepEqual(planAppend("", "a", 10), { archive: null, active: "a\n" });
  assert.equal(planAppend("x", "a", 10).active, "x\na\n");
  const rotated = planAppend("12345678\n", "abc", 10);
  assert.equal(rotated.archive, "12345678\n");
  assert.equal(rotated.active, "abc\n");
  // an empty active never rotates
  assert.equal(planAppend("", "x".repeat(20), 10).archive, null);
});

Deno.test("eventLine — reserved data fields are dropped", () => {
  const line = eventLine("t", "d", "k", { id: "x", ts: "evil", kind: "evil", scope: "evil" });
  assert.deepEqual(JSON.parse(line), { ts: "t", device: "d", kind: "k", id: "x" });
});
