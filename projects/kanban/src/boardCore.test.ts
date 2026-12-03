import assert from "node:assert/strict";
import { createBoard } from "./boardCore.ts";
import { memFs } from "./memFs.ts";

const mk = (init = {}) => {
  const fs = memFs(init);
  const events: { kind: string; data: Record<string, unknown>; project: string }[] = [];
  const b = createBoard({ fs, boardId: () => "b1", logEvent: async (kind, data, project) => { events.push({ kind, data, project }); } });
  return { fs, events, b };
};

Deno.test("getBoard — a project with no board.md yet is the default board, titled by its slug, nothing written", async () => {
  const { fs, b } = mk();
  const board = await b.getBoard("alpha");
  assert.equal(board.title, "alpha");
  assert.deepEqual(board.columns, ["Todo", "Doing", "Done"]);
  assert.equal(fs.files.size, 0);
});

Deno.test("createProject — writes <slug>/board.md, logs project.create", async () => {
  const { fs, events, b } = mk();
  const slug = await b.createProject("alpha", "Alpha App");
  assert.equal(slug, "alpha");
  assert.equal(fs.files.get("alpha/board.md"), "# Alpha App\n\n- Todo\n- Doing\n- Done\n");
  assert.deepEqual(events, [{ kind: "project.create", data: { title: "Alpha App", columns: ["Todo", "Doing", "Done"] }, project: "alpha" }]);

  await b.createProject("beta", "", ["Backlog", " Now "]);
  assert.equal(fs.files.get("beta/board.md"), "# beta\n\n- Backlog\n- Now\n");

  await assert.rejects(() => b.createProject("alpha", "x"), /already exists/);
  await assert.rejects(() => b.createProject("Tickets", "x"));
  await assert.rejects(() => b.createProject("tickets", "x"));
  await assert.rejects(() => b.createProject("a", "x", []));
  await assert.rejects(() => b.createProject("a", "x", ["A", "A"]));
});

Deno.test("listProjects — every <slug>/board.md, not a ticket-only dir or a root board", async () => {
  const { b } = mk({ "zed/tickets/x/card.md": "# X\n", "board.md": "# Root\n\n- Todo\n" });
  await b.createProject("alpha", "Alpha App");
  await b.createProject("beta", "", ["Backlog", " Now "]);
  assert.deepEqual(await b.listProjects(), [{ slug: "alpha", title: "Alpha App" }, { slug: "beta", title: "beta" }]);
});

Deno.test("renameProject — rewrites the board.md title, logs project.rename", async () => {
  const { fs, events, b } = mk();
  await b.createProject("alpha", "Alpha App");
  events.length = 0;
  await b.renameProject("alpha", "Renamed");
  assert.equal(fs.files.get("alpha/board.md"), "# Renamed\n\n- Todo\n- Doing\n- Done\n");
  assert.deepEqual(events, [{ kind: "project.rename", data: { title: "Renamed" }, project: "alpha" }]);
  await assert.rejects(() => b.renameProject("nope", "x"), /no project/);
});

Deno.test("getAllBoards — every project, loaded, with its project set", async () => {
  const { b } = mk();
  await b.createProject("alpha", "Alpha App");
  await b.createProject("beta", "", ["Backlog", " Now "]);
  const boards = await b.getAllBoards(await b.listProjects());
  assert.deepEqual(boards.map((x) => x.project), ["alpha", "beta"]);
});

Deno.test("addCard — writes card.md/row.toml, positions in order, logs card.create with the project (not in the data)", async () => {
  const { fs, events, b } = mk();
  await b.createProject("alpha", "Alpha");
  events.length = 0;
  const card = await b.addCard("alpha", "Todo", "x");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# x\n");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/row.toml`), 'column = "Todo"\ndone = false\nposition = 0\n');
  assert.deepEqual(events, [{ kind: "card.create", data: { id: card.id, column: "Todo", title: "x" }, project: "alpha" }]);

  const second = await b.addCard("alpha", "Todo", "y");
  assert.equal(second.position, 1);
});

Deno.test("patchCard — column change patches row.toml, keeps card.md, logs card.move", async () => {
  const { fs, events, b } = mk();
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  events.length = 0;
  await b.patchCard("alpha", card.id, { column: "Doing" });
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/row.toml`), 'column = "Doing"\ndone = false\nposition = 0\n');
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# x\n");
  assert.deepEqual(events, [{ kind: "card.move", data: { id: card.id, from: "Todo", to: "Doing" }, project: "alpha" }]);
});

Deno.test("patchCard — title change rewrites card.md, settles one card.edit event", async () => {
  const { fs, events, b } = mk();
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  events.length = 0;
  await b.patchCard("alpha", card.id, { title: "y" });
  await b.flushPendingEdits();
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# y\n");
  assert.deepEqual(events, [{ kind: "card.edit", data: { id: card.id, field: "title", value: "y" }, project: "alpha" }]);
});

Deno.test("addComment — writes <project>/tickets/<id>/comments/<ts>__<author>.md, trimmed", async () => {
  const { fs, b } = mk();
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  const comment = await b.addComment("alpha", card.id, " hi ", "Agent 7");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/comments/${comment.id}.md`), "hi");
  assert.ok(comment.id.endsWith("__agent-7"));
});

Deno.test("deleteCard — removes card.md and row.toml", async () => {
  const { fs, b } = mk();
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  await b.deleteCard("alpha", card.id);
  const remaining = [...fs.files.keys()].filter((k) => k.startsWith(`alpha/tickets/${card.id}/`));
  assert.deepEqual(remaining, []);
});
