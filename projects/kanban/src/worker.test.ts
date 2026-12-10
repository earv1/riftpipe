import assert from "node:assert/strict";
import { commentFiles, isDoingColumn, isStartedComment, lastActivity, notAfter, workerFrom } from "./worker.ts";

Deno.test("isDoingColumn and isStartedComment", () => {
  assert.equal(isDoingColumn("Doing"), true);
  assert.equal(isDoingColumn(" doing "), true);
  assert.equal(isDoingColumn("Todo"), false);
  assert.equal(isStartedComment("started: worker x"), true);
  assert.equal(isStartedComment("  Started: y"), true);
  assert.equal(isStartedComment("not started: z"), false);
  assert.equal(isStartedComment(""), false);
});

Deno.test("commentFiles — .md comment files only, newest first, times as ISO", () => {
  assert.deepEqual(
    commentFiles(["2026-12-01T10-00-00.000Z__a.md", "notes.txt", "bad.md", "2026-12-01T12-00-00.000Z__b.md"]),
    [
      { stem: "2026-12-01T12-00-00.000Z__b", author: "b", ts: "2026-12-01T12:00:00.000Z" },
      { stem: "2026-12-01T10-00-00.000Z__a", author: "a", ts: "2026-12-01T10:00:00.000Z" },
    ],
  );
});

Deno.test("workerFrom — the started comment's author and that author's newest comment", () => {
  const a12 = { stem: "a12", author: "a", ts: "2026-12-01T12:00:00.000Z" };
  const b11 = { stem: "b11", author: "b", ts: "2026-12-01T11:00:00.000Z" };
  const a10 = { stem: "a10", author: "a", ts: "2026-12-01T10:00:00.000Z" };
  const files = [a12, b11, a10];
  assert.deepEqual(workerFrom(files, a10), { who: "a", startedAt: "2026-12-01T10:00:00.000Z", lastCommentAt: "2026-12-01T12:00:00.000Z" });
});

Deno.test("lastActivity — the author's newer card event wins; others' events, other cards and older ones don't", () => {
  const w = { who: "agent-a", startedAt: "2026-12-01T10:00:00.000Z", lastCommentAt: "2026-12-01T11:00:00.000Z" };
  assert.equal(
    lastActivity(w, "c1", [{ ts: "2026-12-01T12:00:00.000Z", device: "d", kind: "card.edit", id: "c1", author: "Agent A" }]),
    "2026-12-01T12:00:00.000Z",
  );
  assert.equal(
    lastActivity(w, "c1", [{ ts: "2026-12-01T12:00:00.000Z", device: "d", kind: "card.edit", id: "c1", author: "agent-b" }]),
    "2026-12-01T11:00:00.000Z",
  );
  assert.equal(
    lastActivity(w, "c1", [{ ts: "2026-12-01T12:00:00.000Z", device: "d", kind: "card.edit", id: "c2", author: "agent-a" }]),
    "2026-12-01T11:00:00.000Z",
  );
  assert.equal(
    lastActivity(w, "c1", [{ ts: "2026-12-01T12:00:00.000Z", device: "d", kind: "board.rename", author: "agent-a" }]),
    "2026-12-01T11:00:00.000Z",
  );
  assert.equal(
    lastActivity(w, "c1", [{ ts: "2026-12-01T09:00:00.000Z", device: "d", kind: "card.edit", id: "c1", author: "agent-a" }]),
    "2026-12-01T11:00:00.000Z",
  );
  // A hand-named comment file ("…__Agent A.md") still matches the CLI's sanitized author.
  assert.equal(
    lastActivity({ ...w, who: "Agent A" }, "c1", [{ ts: "2026-12-01T12:00:00.000Z", device: "d", kind: "card.edit", id: "c1", author: "agent-a" }]),
    "2026-12-01T12:00:00.000Z",
  );
});

Deno.test("notAfter — a stamp later than now becomes now; earlier or unparsable ones stay", () => {
  const now = Date.parse("2026-12-01T12:00:00.000Z");
  assert.equal(notAfter("2026-12-01T13:00:00.000Z", now), "2026-12-01T12:00:00.000Z");
  assert.equal(notAfter("2026-12-01T11:00:00.000Z", now), "2026-12-01T11:00:00.000Z");
  assert.equal(notAfter("junk", now), "junk");
});
