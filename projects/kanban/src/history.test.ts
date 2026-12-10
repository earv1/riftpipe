import assert from "node:assert/strict";
import {
  absoluteTime,
  affectsEventLog,
  boardActivity,
  cardHistory,
  dedupe,
  describe as describeEvent,
  deviceHandle,
  deviceLabel,
  commentWho,
  eventWho,
  type HistoryEvent,
  isCardEvent,
  isEventLogPath,
  isoFromFileStamp,
  isWellFormedEvent,
  keepIdentity,
  knownTitles,
  lastChangeByCard,
  relativeTime,
  staleness,
  type Viewer,
  wellFormed,
} from "./history.ts";

const NOW = Date.parse("2026-07-20T12:00:00Z");

Deno.test("relativeTime", () => {
  assert.equal(relativeTime("2026-07-20T11:59:30Z", NOW), "just now");
  assert.equal(relativeTime("2026-07-20T11:55:00Z", NOW), "5 min ago");
  assert.equal(relativeTime("2026-07-20T09:00:00Z", NOW), "3 h ago");
  assert.equal(relativeTime("2026-07-19T12:00:00Z", NOW), "yesterday");
  assert.equal(relativeTime("2026-07-17T12:00:00Z", NOW), "3 days ago");
  assert.equal(relativeTime("2026-07-01T12:00:00Z", NOW), "2026-07-01");
  assert.equal(relativeTime("bogus", NOW), "bogus");
  // The future: a little clock skew still reads "just now"; far ahead shows the date.
  assert.equal(relativeTime("2026-07-20T12:00:30Z", NOW), "just now");
  assert.equal(relativeTime("2026-07-20T12:05:00Z", NOW), "2026-07-20");
  assert.equal(relativeTime("2027-01-01T00:00:00Z", NOW), "2027-01-01");
  assert.equal(relativeTime(new Date(NOW + 10_000).toISOString(), NOW), "just now");
});

Deno.test("deviceHandle and deviceLabel", () => {
  const device = "00ff123456789abc";
  assert.equal(deviceHandle(device), "amber-wren");

  const v: Viewer = { me: "aaaa", owner: "cccc" };
  assert.equal(deviceLabel("aaaa", v), "You");
  assert.equal(deviceLabel("bbbb", v), `${deviceHandle("bbbb")} ${"bbbb".slice(0, 8)}`);
  const meOwner: Viewer = { me: "aaaa", owner: "aaaa" };
  assert.equal(deviceLabel("aaaa", meOwner), "You (owner)");
  const otherOwner: Viewer = { me: "aaaa", owner: "cccc" };
  assert.equal(deviceLabel("cccc", otherOwner), `${deviceHandle("cccc")} cccc (owner)`);
  assert.equal(deviceLabel(device, v), `amber-wren ${device.slice(0, 8)}`);
});

const titleOf = (id: string): string => (id === "tk_1" ? "alpha" : id);

Deno.test("describe — board-wide (inCard=false)", () => {
  const v: Viewer = { me: "me", owner: "me" };
  const e = (kind: string, rest: Record<string, unknown> = {}): HistoryEvent =>
    ({ ts: "t", device: "me", kind, ...rest } as HistoryEvent);

  assert.equal(
    describeEvent(e("card.create", { id: "tk_1", title: "alpha", column: "Todo" }), titleOf, v, false),
    "created “alpha” in Todo",
  );
  assert.equal(
    describeEvent(e("card.move", { id: "tk_1", from: "Todo", to: "Done" }), titleOf, v, false),
    "moved “alpha” from Todo to Done",
  );
  assert.equal(
    describeEvent(e("card.check", { id: "tk_1", done: true }), titleOf, v, false),
    "marked “alpha” done",
  );
  assert.equal(
    describeEvent(e("card.check", { id: "tk_1", done: false }), titleOf, v, false),
    "reopened “alpha”",
  );
  assert.equal(
    describeEvent(e("card.edit", { id: "tk_1", field: "title", value: "beta" }), titleOf, v, false),
    "renamed a card to “beta”",
  );
  assert.equal(
    describeEvent(e("card.edit", { id: "tk_1", field: "description" }), titleOf, v, false),
    "edited the description of “alpha”",
  );
  assert.equal(
    describeEvent(e("comment.add", { id: "tk_1" }), titleOf, v, false),
    "commented on “alpha”",
  );
  assert.equal(describeEvent(e("auth.claim"), titleOf, v, false), "claimed the board");
  assert.equal(describeEvent(e("auth.request"), titleOf, v, false), "asked to join");
  assert.equal(
    describeEvent(e("auth.grant", { target: "me" }), titleOf, v, false),
    "approved you",
  );
  assert.equal(describeEvent(e("auth.grant"), titleOf, v, false), "approved a device");
  assert.equal(
    describeEvent(e("auth.revoke", { target: "me" }), titleOf, v, false),
    "removed you",
  );
  assert.equal(describeEvent(e("auth.revoke"), titleOf, v, false), "removed a device");
  assert.equal(
    describeEvent(e("mesh.merge", { path: "board.md" }), titleOf, v, false),
    "received board.md",
  );
  assert.equal(
    describeEvent(e("card.delete", { id: "tk_1", title: "gone" }), titleOf, v, false),
    "deleted “gone”",
  );
  assert.equal(
    describeEvent(e("comment.delete", { id: "tk_1" }), titleOf, v, false),
    "deleted a comment on “alpha”",
  );
  assert.equal(describeEvent(e("mesh.delete", { path: "x.md" }), titleOf, v, false), "removed x.md");
  assert.equal(
    describeEvent(e("card.archive", { id: "tk_1", title: "fin" }), titleOf, v, false),
    "archived “fin”",
  );
  assert.equal(
    describeEvent(e("card.unarchive", { id: "tk_1", title: "fin", to: "Todo" }), titleOf, v, false),
    "brought “fin” back from the archive to Todo",
  );
  const card = ["tickets/tk_1/card.md", "tickets/tk_1/meta.toml"];
  assert.equal(
    describeEvent(e("mesh.delete", { path: card[0], paths: card, dir: "tickets/tk_1" }), titleOf, v, false),
    "removed 2 files under tickets/tk_1",
  );
  assert.equal(
    describeEvent(e("mesh.delete", { path: "a.md", paths: ["a.md", "b/c.md"], dir: "" }), titleOf, v, false),
    "removed 2 files",
  );
  assert.equal(describeEvent(e("something.else"), titleOf, v, false), "something.else");
});

Deno.test("describe — in card (inCard=true)", () => {
  const v: Viewer = { me: "me", owner: "me" };
  const e = (kind: string, rest: Record<string, unknown> = {}): HistoryEvent =>
    ({ ts: "t", device: "me", kind, ...rest } as HistoryEvent);

  assert.equal(
    describeEvent(e("card.create", { id: "tk_1", title: "alpha", column: "Todo" }), titleOf, v, true),
    "created in Todo",
  );
  assert.equal(
    describeEvent(e("card.move", { id: "tk_1", from: "Todo", to: "Done" }), titleOf, v, true),
    "moved from Todo to Done",
  );
  assert.equal(
    describeEvent(e("card.check", { id: "tk_1", done: true }), titleOf, v, true),
    "marked done",
  );
  assert.equal(
    describeEvent(e("card.check", { id: "tk_1", done: false }), titleOf, v, true),
    "reopened",
  );
  assert.equal(
    describeEvent(e("card.edit", { id: "tk_1", field: "title", value: "beta" }), titleOf, v, true),
    "renamed to “beta”",
  );
  assert.equal(
    describeEvent(e("card.edit", { id: "tk_1", field: "description" }), titleOf, v, true),
    "edited the description",
  );
  assert.equal(describeEvent(e("comment.add", { id: "tk_1" }), titleOf, v, true), "commented");
  assert.equal(
    describeEvent(e("card.delete", { id: "tk_1", title: "gone" }), titleOf, v, true),
    "deleted the card",
  );
  assert.equal(describeEvent(e("comment.delete", { id: "tk_1" }), titleOf, v, true), "deleted a comment");
  assert.equal(describeEvent(e("card.archive", { id: "tk_1", title: "fin" }), titleOf, v, true), "archived the card");
  assert.equal(
    describeEvent(e("card.unarchive", { id: "tk_1", title: "fin", to: "Todo" }), titleOf, v, true),
    "brought back from the archive to Todo",
  );
  assert.ok(isCardEvent(e("card.archive", { id: "tk_1" })));
  assert.ok(isCardEvent(e("card.unarchive", { id: "tk_1" })));
});

Deno.test("describe — card.assign, in and out of the card; a card event", () => {
  const v: Viewer = { me: "me", owner: "me" };
  const e = (kind: string, rest: Record<string, unknown> = {}): HistoryEvent =>
    ({ ts: "t", device: "me", kind, ...rest } as HistoryEvent);
  assert.equal(describeEvent(e("card.assign", { id: "tk_1", assignee: "unseen" }), titleOf, v, false), "assigned “alpha” to “unseen”");
  assert.equal(describeEvent(e("card.assign", { id: "tk_1", assignee: "unseen" }), titleOf, v, true), "assigned to “unseen”");
  assert.equal(describeEvent(e("card.assign", { id: "tk_1", assignee: null }), titleOf, v, false), "unassigned “alpha”");
  assert.equal(describeEvent(e("card.assign", { id: "tk_1", assignee: null }), titleOf, v, true), "unassigned the card");
  assert.ok(isCardEvent(e("card.assign", { id: "tk_1" })));
});
Deno.test("describe — attachments, in and out of the card", () => {
  const v: Viewer = { me: "me", owner: "me" };
  const e = (kind: string, rest: Record<string, unknown> = {}): HistoryEvent =>
    ({ ts: "t", device: "me", kind, ...rest } as HistoryEvent);
  const add = e("attachment.add", { id: "tk_1", name: "pic.png" });
  const del = e("attachment.delete", { id: "tk_1", name: "pic.png" });
  assert.equal(describeEvent(add, titleOf, v, false), "attached “pic.png” to “alpha”");
  assert.equal(describeEvent(add, titleOf, v, true), "attached “pic.png”");
  assert.equal(describeEvent(del, titleOf, v, false), "deleted attachment “pic.png” from “alpha”");
  assert.equal(describeEvent(del, titleOf, v, true), "deleted attachment “pic.png”");
  assert.ok(isCardEvent(add) && isCardEvent(del), "attachment events show in the card's History");
});

Deno.test("describe — tags and projects", () => {
  const v: Viewer = { me: "me", owner: "owner" };
  const e = (kind: string, rest: Record<string, unknown> = {}): HistoryEvent =>
    ({ ts: "t", device: "me", kind, ...rest } as HistoryEvent);

  assert.equal(
    describeEvent(e("card.tag", { id: "tk_1", added: ["bug"], removed: [] }), titleOf, v, false),
    "tagged #bug on “alpha”",
  );
  assert.equal(
    describeEvent(e("card.tag", { id: "tk_1", added: ["bug"], removed: [] }), titleOf, v, true),
    "tagged #bug",
  );
  assert.equal(
    describeEvent(e("card.tag", { id: "tk_1", added: [], removed: ["ungroomed"] }), titleOf, v, false),
    "groomed “alpha”",
  );
  assert.equal(
    describeEvent(e("card.tag", { id: "tk_1", added: [], removed: ["ungroomed"] }), titleOf, v, true),
    "groomed",
  );
  assert.equal(
    describeEvent(e("card.tag", { id: "tk_1", added: ["a"], removed: ["b"] }), titleOf, v, true),
    "tagged #a, untagged #b",
  );
  assert.equal(
    describeEvent(e("project.create", { title: "X" }), titleOf, v, false),
    "created this board, “X”",
  );
  assert.equal(
    describeEvent(e("project.rename", { title: "Y" }), titleOf, v, false),
    "renamed the board to “Y”",
  );
  assert.equal(
    describeEvent(e("project.migrate", { title: "My Board", cards: 3 }), titleOf, v, false),
    "moved the old single board “My Board” here",
  );
  assert.equal(describeEvent(e("column.add", { column: "Review" }), titleOf, v, false), "added the column “Review”");
  assert.equal(
    describeEvent(e("column.rename", { from: "Doing", to: "In progress", cards: 2 }), titleOf, v, false),
    "renamed the column “Doing” to “In progress”",
  );
  assert.equal(describeEvent(e("column.move", { column: "Review", to: 1 }), titleOf, v, false), "moved the column “Review” to position 2");
  assert.equal(describeEvent(e("column.move", { column: "Review" }), titleOf, v, false), "moved the column “Review”");
  assert.equal(describeEvent(e("column.remove", { column: "Review" }), titleOf, v, false), "removed the column “Review”");

  assert.equal(
    eventWho({ ts: "t", device: "me", kind: "k", author: "agent-1" }, v),
    "agent-1 (via You)",
  );
  // A forged author can't hide the device that wrote the line.
  const forged = eventWho({ ts: "t", device: "dev-evil", kind: "k", author: "owner" }, v);
  assert.equal(forged, `owner (via ${deviceLabel("dev-evil", v)})`);
  assert.equal(eventWho({ ts: "t", device: "me", kind: "k" }, v), "You");

  assert.ok(isCardEvent(e("card.tag", { id: "tk_1", added: [], removed: [] })));
});

Deno.test("commentWho — the comment.add event's author label, else null", () => {
  const v = { me: "me", owner: "own" };
  const evs: HistoryEvent[] = [
    { ts: "1", device: "me", kind: "comment.add", id: "tk_1", comment: "c1" },
    { ts: "2", device: "dev-b", kind: "comment.add", id: "tk_1", comment: "c2", author: "agent-1" },
    { ts: "3", device: "dev-c", kind: "comment.delete", id: "tk_1", comment: "c3" },
  ];
  assert.equal(commentWho(evs, "c1", v), "You");
  assert.equal(commentWho(evs, "c2", v), `agent-1 (via ${deviceLabel("dev-b", v)})`);
  assert.equal(commentWho(evs, "c3", v), null);
  assert.equal(commentWho([], "c1", v), null);
});

Deno.test("cardHistory — filters, drops non-card events, newest first, no mutation", () => {
  const evs: HistoryEvent[] = [
    { ts: "1", device: "me", kind: "card.create", id: "tk_1" },
    { ts: "2", device: "me", kind: "auth.claim" },
    { ts: "3", device: "me", kind: "card.move", id: "tk_1", from: "a", to: "b" },
    { ts: "4", device: "me", kind: "card.create", id: "tk_2" },
  ];
  const snapshot = [...evs];
  const h = cardHistory(evs, "tk_1");
  assert.deepEqual(h.map((e) => e.ts), ["3", "1"]);
  assert.deepEqual(evs, snapshot);
});

Deno.test("boardActivity — hides mesh.* by default, caps + totals", () => {
  const evs: HistoryEvent[] = [
    { ts: "1", device: "d", kind: "card.create", id: "tk_1" },
    { ts: "2", device: "d", kind: "mesh.merge", path: "x" },
    { ts: "3", device: "d", kind: "card.move", id: "tk_1" },
    { ts: "4", device: "d", kind: "card.check", id: "tk_1" },
    { ts: "5", device: "d", kind: "comment.add", id: "tk_1" },
  ];
  const hidden = boardActivity(evs, { showSync: false, limit: 2 });
  assert.deepEqual(hidden.items.map((e) => e.ts), ["5", "4"]);
  assert.equal(hidden.total, 4);

  const shown = boardActivity(evs, { showSync: true, limit: 2 });
  assert.deepEqual(shown.items.map((e) => e.ts), ["5", "4"]);
  assert.equal(shown.total, 5);
});

Deno.test("knownTitles — create then rename gives the renamed title", () => {
  const evs: HistoryEvent[] = [
    { ts: "1", device: "d", kind: "card.create", id: "tk_1", title: "alpha" },
    { ts: "2", device: "d", kind: "card.edit", id: "tk_1", field: "title", value: "alpha-renamed" },
  ];
  const titles = knownTitles(evs);
  assert.equal(titles.get("tk_1"), "alpha-renamed");
});

Deno.test("dedupe — removes exact duplicates, keeps order", () => {
  const a: HistoryEvent = { ts: "1", device: "d", kind: "card.create", id: "tk_1" };
  const b: HistoryEvent = { ts: "2", device: "d", kind: "card.move", id: "tk_1" };
  const out = dedupe([a, b, { ...a }]);
  assert.deepEqual(out, [a, b]);
});

Deno.test("wellFormed — drops lines without string ts/device/kind, keeps order", () => {
  const good1 = { ts: "2026-07-20T10:00:00Z", device: "d1", kind: "card.create", id: "tk_1" };
  const good2 = { ts: "2026-07-20T11:00:00Z", device: "d2", kind: "x" };
  const raw: unknown[] = [
    null, 7, "line", [], {}, good1,
    { ts: 1, device: "d", kind: "k" },
    { ts: "t", device: null, kind: "k" },
    { ts: "t", device: "d" },
    good2,
  ];
  assert.deepEqual(wellFormed(raw), [good1, good2]);
  assert.deepEqual(wellFormed(null), []);
  assert.deepEqual(wellFormed({ ts: "t" }), []);
  assert.equal(isWellFormedEvent(good1), true);
  assert.equal(isWellFormedEvent([good1]), false);
  // The renderers survive what's left.
  const v: Viewer = { me: "d1", owner: "" };
  const shown = boardActivity(wellFormed(raw), { showSync: true, limit: 10 }).items;
  assert.deepEqual(shown.map((e) => deviceLabel(e.device, v)), ["unknown d2", "You"]);
  assert.equal(knownTitles(wellFormed(raw)).size, 0);
});

Deno.test("absoluteTime — local date-time, raw string when unparseable", () => {
  assert.equal(absoluteTime("bogus"), "bogus");
  assert.equal(absoluteTime(""), "");
  const ts = "2026-07-20T12:00:00Z";
  assert.equal(absoluteTime(ts), new Date(ts).toLocaleString());
  assert.notEqual(absoluteTime(ts), "Invalid Date");
});

Deno.test("isoFromFileStamp", () => {
  assert.equal(isoFromFileStamp("2026-11-23T20-39-25.925Z"), "2026-11-23T20:39:25.925Z");
  assert.equal(isoFromFileStamp("2026-11-23T20-39-25Z"), "2026-11-23T20:39:25Z");
  assert.equal(isoFromFileStamp("2026-11-23T20:39:25.925Z"), "2026-11-23T20:39:25.925Z");
  assert.equal(isoFromFileStamp("bogus"), "bogus");
  assert.equal(isoFromFileStamp(""), "");
  assert.equal(relativeTime(isoFromFileStamp("2026-07-20T11-55-00.000Z"), NOW), "5 min ago");
  assert.notEqual(absoluteTime(isoFromFileStamp("2026-11-23T20-39-25.925Z")), "2026-11-23T20-39-25.925Z");
});

Deno.test("affectsEventLog — events/* and the board-switch nudge, nothing else", () => {
  assert.equal(affectsEventLog("events/abc.jsonl"), true);
  assert.equal(affectsEventLog("events/abc.000001.jsonl"), true);
  assert.equal(affectsEventLog(""), true, "an in-tab board switch reloads history");
  assert.equal(affectsEventLog("board.md"), false);
  assert.equal(affectsEventLog("tickets/tk_1/card.md"), false);
  assert.equal(affectsEventLog(undefined), false);
  assert.equal(affectsEventLog(1), false);
  assert.equal(affectsEventLog("alpha/events/abc.jsonl"), true);
  assert.equal(affectsEventLog("alpha/tickets/tk_1/card.md"), false);
});

Deno.test("isEventLogPath", () => {
  assert.equal(isEventLogPath("events/a.jsonl"), true);
  assert.equal(isEventLogPath("alpha/events/a.000001.jsonl"), true);
  assert.equal(isEventLogPath("alpha/eventsx/a.jsonl"), false);
  assert.equal(isEventLogPath("board.md"), false);
  assert.equal(isEventLogPath("myevents/a.jsonl"), false);
});

Deno.test("keepIdentity — unchanged events keep their objects across loads", () => {
  const first = [
    { ts: "t1", device: "d", kind: "a" },
    { ts: "t2", device: "d", kind: "b" },
  ];
  const r1 = keepIdentity(new Map(), first);
  assert.equal(r1.list[0], first[0]);
  // A fresh load: equal-but-new objects, plus one new event.
  const second = [
    { ts: "t1", device: "d", kind: "a" },
    { ts: "t2", device: "d", kind: "b" },
    { ts: "t3", device: "d", kind: "c" },
  ];
  const r2 = keepIdentity(r1.byKey, second);
  assert.equal(r2.list[0], first[0], "same object reused");
  assert.equal(r2.list[1], first[1]);
  assert.equal(r2.list[2], second[2], "new event is the new object");
  assert.equal(r2.byKey.size, 3);
  // Events that disappear (e.g. a board switch) drop out of the map.
  const r3 = keepIdentity(r2.byKey, [second[2]]);
  assert.deepEqual([...r3.byKey.values()], [second[2]]);
});

Deno.test("lastChangeByCard — the newest per-card event's ts per id; other events and bad stamps don't count", () => {
  const evs: HistoryEvent[] = [
    { ts: "2026-07-10T00:00:00Z", device: "d", kind: "card.create", id: "a" },
    { ts: "2026-07-12T00:00:00Z", device: "d", kind: "card.edit", id: "a", field: "description" },
    { ts: "2026-07-11T00:00:00Z", device: "e", kind: "comment.add", id: "a" }, // older, merged later
    { ts: "2026-07-15T00:00:00Z", device: "d", kind: "auth.claim", id: "a" },
    { ts: "nonsense", device: "d", kind: "card.move", id: "a" },
    { ts: "2026-07-01T00:00:00Z", device: "d", kind: "card.create", id: "b" },
  ];
  assert.deepEqual([...lastChangeByCard(evs)], [["a", "2026-07-12T00:00:00Z"], ["b", "2026-07-01T00:00:00Z"]]);
});

Deno.test("staleness — shown after 2 days, strong after 7; none for a missing or bad ts", () => {
  const ago = (days: number) => new Date(NOW - days * 86_400_000).toISOString();
  assert.equal(staleness(ago(1), NOW), null);
  assert.equal(staleness(ago(2), NOW), null);
  assert.deepEqual(staleness(ago(2.5), NOW), { days: 2, very: false });
  assert.deepEqual(staleness(ago(5), NOW), { days: 5, very: false });
  assert.deepEqual(staleness(ago(7), NOW), { days: 7, very: false });
  assert.deepEqual(staleness(ago(7.2), NOW), { days: 7, very: true });
  assert.deepEqual(staleness(ago(40), NOW), { days: 40, very: true });
  assert.equal(staleness(undefined, NOW), null);
  assert.equal(staleness("junk", NOW), null);
});
