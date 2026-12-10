import assert from "node:assert/strict";
import {
  BOARD_FP_PARAM,
  cardKey,
  cardSearch,
  boardInviteLink,
  cardShareLink,
  eventInCardScope,
  eventInView,
  eventProject,
  isValidProjectSlug,
  linkFingerprint,
  parseCardParam,
  parseColumnList,
  parseView,
  projectHue,
  retitleBoardMd,
  slugifyProjectName,
  unionColumns,
  viewSearch,
  withoutFingerprint,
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
  for (const s of ["", "-a", "a-", "A", "a/b", ".x", "x".repeat(41)]) {
    assert.equal(isValidProjectSlug(s), false, s);
  }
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

Deno.test("projectHue", () => {
  assert.equal(projectHue("alpha"), 38);
  assert.equal(projectHue("beta"), 232);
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

Deno.test("parseCardParam", () => {
  assert.equal(parseCardParam(""), null);
  assert.equal(parseCardParam("?b=alpha"), null);
  assert.deepEqual(parseCardParam("?b=alpha&card=tk_0a1b2c3d"), { project: "alpha", id: "tk_0a1b2c3d" });
  // The All view's form names the board; so may a board link (its board wins over `?b=`).
  assert.deepEqual(parseCardParam("?view=all&card=beta%2Ftk_1"), { project: "beta", id: "tk_1" });
  assert.deepEqual(parseCardParam("?view=all&card=beta/tk_1"), { project: "beta", id: "tk_1" });
  assert.deepEqual(parseCardParam("?b=alpha&card=beta%2Ftk_1"), { project: "beta", id: "tk_1" });
  // A bare id needs `?b=`: in the All view, or with an old `?p=`, it names no board.
  assert.equal(parseCardParam("?view=all&card=tk_1"), null);
  assert.equal(parseCardParam("?p=alpha&card=tk_1"), null);
  assert.equal(parseCardParam("?card=tk_1"), null);
  for (const bad of ["", "a/b/c", "Bad/tk_1", "alpha/", "/tk_1", "tk.1", "..%2Fx"]) {
    assert.equal(parseCardParam(`?b=alpha&card=${bad}`), null, bad);
  }
});

Deno.test("cardSearch", () => {
  const c = { project: "alpha", id: "tk_0a1b2c3d" };
  assert.equal(cardSearch("?b=alpha", c), "?b=alpha&card=tk_0a1b2c3d");
  assert.equal(cardSearch("?view=all", c), "?view=all&card=alpha%2Ftk_0a1b2c3d");
  assert.equal(cardSearch("?b=beta", c), "?b=beta&card=alpha%2Ftk_0a1b2c3d");
  // Switching cards replaces the param in place; other params stay.
  assert.equal(cardSearch("?signal=x&b=alpha&card=tk_9&z=1", c), "?signal=x&b=alpha&card=tk_0a1b2c3d&z=1");
  assert.equal(cardSearch("?b=alpha&card=tk_9", null), "?b=alpha");
  assert.equal(cardSearch("?card=tk_9", null), "");
  assert.equal(cardSearch("", null), "");
  // What it writes parses back to the same card.
  for (const s of ["?b=alpha", "?view=all", "?b=beta"]) assert.deepEqual(parseCardParam(cardSearch(s, c)), c, s);
});

Deno.test("viewSearch keeps the card param", () => {
  assert.equal(viewSearch("?b=a&card=tk_1", { kind: "board", project: "a" }), "?b=a&card=tk_1");
  assert.equal(viewSearch("?view=all&card=a%2Ftk_1", { kind: "all" }), "?view=all&card=a%2Ftk_1");
});

Deno.test("cardShareLink — ?b=<board>&card=<id> on the app's URL; its query and any fragment (a board link) dropped", () => {
  assert.equal(cardShareLink("https://riftboard.rat-catfish.ts.net", "riftpipe", "tk_1b2c3d4e"), "https://riftboard.rat-catfish.ts.net/?b=riftpipe&card=tk_1b2c3d4e");
  assert.equal(cardShareLink("http://127.0.0.1:8167/", "a-b", "tk_00000001"), "http://127.0.0.1:8167/?b=a-b&card=tk_00000001");
  assert.equal(cardShareLink("https://x.example/app/?b=old&card=tk_00000002#secret", "new", "tk_00000003"), "https://x.example/app/?b=new&card=tk_00000003");
  // It reads back as the card it names.
  const link = new URL(cardShareLink("https://x.example/", "riftpipe", "tk_1b2c3d4e"));
  assert.deepEqual(parseCardParam(link.search), { project: "riftpipe", id: "tk_1b2c3d4e" });
  assert.equal(link.hash, "");
});

Deno.test("boardInviteLink / cardShareLink — keep only ?discovery= and ?pkarr= from the app's URL", () => {
  const app = "http://127.0.0.1:8150/?view=all&discovery=dht&card=x%2Ftk_00000001&pkarr=http%3A%2F%2F127.0.0.1%3A9%2F&transport=ws#old";
  assert.equal(boardInviteLink(app, "alpha", "LINK"), "http://127.0.0.1:8150/?discovery=dht&pkarr=http%3A%2F%2F127.0.0.1%3A9%2F&b=alpha#LINK");
  assert.equal(cardShareLink(app, "alpha", "tk_1b2c3d4e"), "http://127.0.0.1:8150/?discovery=dht&pkarr=http%3A%2F%2F127.0.0.1%3A9%2F&b=alpha&card=tk_1b2c3d4e");
  // Without them: the plain forms.
  assert.equal(boardInviteLink("https://x.example/app/?b=old&card=tk_00000002#secret", "new", "L"), "https://x.example/app/?b=new#L");
  const u = new URL(boardInviteLink(app, "alpha", "LINK"));
  assert.equal(u.searchParams.get("discovery"), "dht");
  assert.equal(u.searchParams.get("pkarr"), "http://127.0.0.1:9/");
  for (const k of ["view", "card", "transport"]) assert.equal(u.searchParams.has(k), false, k);
});

Deno.test("cardShareLink — fp=<fingerprint> between b= and card= when given and well-formed", () => {
  assert.equal(
    cardShareLink("https://riftboard.rat-catfish.ts.net", "riftpipe", "tk_1b2c3d4e", "e7c05b0d"),
    "https://riftboard.rat-catfish.ts.net/?b=riftpipe&fp=e7c05b0d&card=tk_1b2c3d4e",
  );
  assert.equal(cardShareLink("https://x.example/", "a", "tk_00000001", null), "https://x.example/?b=a&card=tk_00000001");
  assert.equal(cardShareLink("https://x.example/", "a", "tk_00000001", "NOTHEX12"), "https://x.example/?b=a&card=tk_00000001");
  // It reads back: the card, and the fingerprint.
  const link = new URL(cardShareLink("https://x.example/?fp=00000000", "riftpipe", "tk_1b2c3d4e", "e7c05b0d"));
  assert.deepEqual(parseCardParam(link.search), { project: "riftpipe", id: "tk_1b2c3d4e" });
  assert.deepEqual(linkFingerprint(link.search), { kind: "valid", value: "e7c05b0d" });
  assert.equal(link.searchParams.getAll(BOARD_FP_PARAM).length, 1);
});

Deno.test("linkFingerprint — absent, one well-formed value, or invalid", () => {
  assert.deepEqual(linkFingerprint("?b=a"), { kind: "absent" });
  assert.deepEqual(linkFingerprint("?b=a&fp=e7c05b0d&card=tk_1"), { kind: "valid", value: "e7c05b0d" });
  for (const param of ["fp", "fp=", "fp=E7C05B0D", "fp=e7c05b0", "fp=e7c05b0d%0A", "fp=e7c05b0d&fp=e7c05b0d"]) {
    assert.deepEqual(linkFingerprint(`?b=a&${param}`), { kind: "invalid" });
  }
});

Deno.test("withoutFingerprint / viewSearch — fp= is dropped", () => {
  assert.equal(withoutFingerprint("?b=a&fp=e7c05b0d&card=tk_1"), "?b=a&card=tk_1");
  assert.equal(withoutFingerprint("?fp=e7c05b0d"), "");
  assert.equal(viewSearch("?b=a&fp=e7c05b0d&card=tk_1", { kind: "board", project: "b" }), "?b=b&card=tk_1");
  assert.equal(viewSearch("?b=a&fp=e7c05b0d", { kind: "all" }), "?view=all");
  assert.deepEqual(parseCardParam("?b=alpha&fp=e7c05b0d&card=tk_0a1b2c3d"), { project: "alpha", id: "tk_0a1b2c3d" });
});
