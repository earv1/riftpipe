import assert from "node:assert/strict";
import {
  cardKey,
  eventInCardScope,
  eventInView,
  eventProject,
  isValidProjectSlug,
  migrationSlug,
  parseColumnList,
  parseView,
  projectColor,
  projectOfPath,
  projectPath,
  retitleBoardMd,
  slugifyProjectName,
  unionColumns,
  viewSearch,
} from "./projects.ts";

Deno.test("slugifyProjectName", () => {
  assert.equal(slugifyProjectName("Alpha Project"), "alpha-project");
  assert.equal(slugifyProjectName("  Riftpipe!! "), "riftpipe");
  assert.equal(slugifyProjectName("Café Ünïcode"), "cafe-unicode");
  assert.equal(slugifyProjectName("***"), "");
  assert.equal(slugifyProjectName("riftpipe/kanban"), "riftpipe-kanban");
  assert.equal(slugifyProjectName("x".repeat(60)), "x".repeat(40));
});

Deno.test("isValidProjectSlug", () => {
  for (const s of ["alpha", "a", "my-app2", "main", "all"]) {
    assert.equal(isValidProjectSlug(s), true, s);
  }
  for (const s of ["", "-a", "a-", "A", "tickets", "events", "a/b", ".x", "x".repeat(41)]) {
    assert.equal(isValidProjectSlug(s), false, s);
  }
});

Deno.test("migrationSlug", () => {
  assert.equal(migrationSlug("My Board"), "my-board");
  assert.equal(migrationSlug(null), "main");
  assert.equal(migrationSlug("***"), "main");
  assert.equal(migrationSlug("Tickets"), "main");
  assert.equal(migrationSlug("riftpipe kanban"), "riftpipe-kanban");
});

Deno.test("projectPath", () => {
  assert.equal(projectPath("alpha", "tickets/t/card.md"), "alpha/tickets/t/card.md");
  assert.throws(() => projectPath("", "board.md"));
  assert.throws(() => projectPath("tickets", "x"));
});

Deno.test("projectOfPath", () => {
  assert.equal(projectOfPath("alpha/tickets/t/card.md"), "alpha");
  assert.equal(projectOfPath("tickets/t/card.md"), null);
  assert.equal(projectOfPath("board.md"), null);
  assert.equal(projectOfPath("events/x.jsonl"), null);
  assert.equal(projectOfPath("Bad/x"), null);
  assert.equal(projectOfPath("alpha"), null);
});

Deno.test("eventProject", () => {
  assert.equal(eventProject({ kind: "card.create", scope: "a" }), "a");
  assert.equal(eventProject({ kind: "auth.claim", scope: "" }), "");
  assert.equal(eventProject({ kind: "card.create" }), "");
  assert.equal(eventProject({ kind: "x", scope: 7 }), "");
});

Deno.test("eventInView", () => {
  assert.equal(eventInView({ kind: "card.move", scope: "b" }, { kind: "all" }), true);
  assert.equal(eventInView({ kind: "mesh.merge", scope: "" }, { kind: "all" }), true);
  assert.equal(
    eventInView({ kind: "auth.grant", scope: "" }, { kind: "board", project: "a" }),
    true,
  );
  assert.equal(
    eventInView({ kind: "card.move", scope: "b" }, { kind: "board", project: "a" }),
    false,
  );
  assert.equal(
    eventInView({ kind: "card.move", scope: "a" }, { kind: "board", project: "a" }),
    true,
  );
  assert.equal(
    eventInView({ kind: "mesh.merge", scope: "" }, { kind: "board", project: "a" }),
    false,
  );
});

Deno.test("eventInCardScope", () => {
  assert.equal(eventInCardScope({ kind: "card.edit", scope: "" }, "a"), true);
  assert.equal(eventInCardScope({ kind: "card.edit", scope: "a" }, "a"), true);
  assert.equal(eventInCardScope({ kind: "card.edit", scope: "b" }, "a"), false);
});

Deno.test("parseView", () => {
  assert.equal(parseView(""), null);
  assert.deepEqual(parseView("?view=all"), { kind: "all" });
  assert.deepEqual(parseView("?b=alpha"), { kind: "board", project: "alpha" });
  assert.deepEqual(parseView("?b=tickets"), { kind: "board", project: "tickets" });
  assert.equal(parseView("?b=Bad"), null);
  assert.equal(parseView("?p=alpha"), null); // an old project link: no param
  assert.deepEqual(parseView("?b=Bad&view=all"), { kind: "all" });
  assert.deepEqual(parseView("?view=all&b=a"), { kind: "board", project: "a" });
  assert.deepEqual(parseView("?signal=ws%3A%2F%2Fx&b=b"), { kind: "board", project: "b" });
});

Deno.test("viewSearch", () => {
  assert.equal(
    viewSearch("?signal=ws%3A%2F%2Fx", { kind: "board", project: "a" }),
    "?signal=ws%3A%2F%2Fx&b=a",
  );
  assert.equal(viewSearch("?b=a", { kind: "all" }), "?view=all");
  assert.equal(viewSearch("?p=a", { kind: "all" }), "?view=all");
  assert.equal(
    viewSearch("?view=all&p=a&x=1", { kind: "board", project: "b" }),
    "?x=1&b=b",
  );
});

Deno.test("unionColumns", () => {
  assert.deepEqual(
    unionColumns([{ columns: ["Todo", "Doing"] }, { columns: ["Todo", "Review", "Doing"] }]),
    ["Todo", "Doing", "Review"],
  );
});

Deno.test("projectColor", () => {
  assert.equal(projectColor("alpha"), "hsl(38 60% 42%)");
  assert.equal(projectColor("beta"), "hsl(232 60% 42%)");
});

Deno.test("cardKey", () => {
  assert.equal(cardKey("a", "tk_1"), "a/tk_1");
});

Deno.test("retitleBoardMd", () => {
  assert.equal(retitleBoardMd("# Old\n\n- Todo\n", "New"), "# New\n\n- Todo\n");
  assert.equal(retitleBoardMd("- Todo\n", "New"), "# New\n\n- Todo\n");
  assert.equal(retitleBoardMd("intro\n# Old  \n- A\n", "New"), "intro\n# New\n- A\n");
});

Deno.test("parseColumnList", () => {
  assert.deepEqual(parseColumnList("Todo, Doing,Done"), ["Todo", "Doing", "Done"]);
  assert.deepEqual(parseColumnList(" A ,, B "), ["A", "B"]);
  assert.throws(() => parseColumnList(""));
  assert.throws(() => parseColumnList("A,A"));
});
