// The rows helper (`src/rows.ts`) over an in-memory file API.
import { test } from "node:test";
import assert from "node:assert/strict";
import {
  Table,
  decodeValue,
  encodeValue,
  isValidId,
  newId,
  parseRow,
  serializeRow,
} from "../dist/rows.js";

/** Shared with `src/file_types/record/rows.rs` — keep byte-identical. */
const FIXTURE = 'done = false\nn = -3\nnote = "line1\\nline2 \\"q\\" \\\\ end"\nratio = 0.5\nslug = bare-word\n';

/** A plain-object copy (parseRow returns a prototype-less record). */
const plain = (o) => ({ ...o });

/** An in-memory file API: `files` (path → text, or `{ binary: true }` for a file with no
 *  text), the `removed` set + `removes` call order, directories derived from file keys. */
function memFs(init = {}) {
  const files = new Map(Object.entries(init));
  const removed = new Set();
  const removes = [];
  const writes = [];
  const reads = new Map();
  return {
    files,
    removed,
    removes,
    writes,
    reads,
    async read(p) {
      reads.set(p, (reads.get(p) ?? 0) + 1);
      const f = files.get(p);
      return typeof f === "string" ? f : null;
    },
    async write(p, c) {
      writes.push(p);
      files.set(p, c);
      removed.delete(p);
    },
    async remove(p) {
      removes.push(p);
      if (!files.has(p)) return false;
      files.delete(p);
      removed.add(p);
      return true;
    },
    async list(dir) {
      const prefix = dir === "" ? "" : dir + "/";
      const names = new Set();
      for (const k of files.keys()) if (k.startsWith(prefix)) names.add(k.slice(prefix.length).split("/")[0]);
      return [...names];
    },
    async isDeleted(p) {
      return removed.has(p);
    },
    async isFile(p) {
      return files.has(p);
    },
  };
}

const TICKETS = { name: "t", fields: { column: "string", position: "int", done: "bool" }, text: ["card"], index: ["column"] };

test("decode fixture", () => {
  assert.deepEqual(plain(parseRow(FIXTURE)), {
    done: false,
    n: -3,
    note: 'line1\nline2 "q" \\ end',
    ratio: 0.5,
    slug: "bare-word",
  });
  const typed = parseRow(FIXTURE, { name: "x", fields: { n: "string", slug: "int", ratio: "float", done: "bool" } });
  assert.equal(typed.n, "-3", "a string hint keeps the raw text");
  assert.equal(typed.slug, "bare-word", "a misfit int hint falls back to untyped");
  assert.equal(typed.ratio, 0.5);
  assert.equal(typed.done, false);

  assert.equal(decodeValue("bare-word", "int"), null);
  assert.equal(decodeValue("3", "float"), 3);
  assert.equal(decodeValue("1.5", "int"), null);
  assert.equal(decodeValue("yes", "bool"), null);
  assert.equal(decodeValue(" 12 "), 12);
  assert.equal(decodeValue(".5e1"), 5);
  assert.equal(decodeValue("1."), 1);
  assert.equal(decodeValue("1e"), "1e");
  assert.equal(decodeValue("99999999999999999999"), "99999999999999999999", "an unsafe int stays text");
  assert.equal(decodeValue('"'), '"', "a lone quote is not quoted");

  // core's line rules: CRLF, comments, malformed lines, later duplicates.
  assert.deepEqual(plain(parseRow("a = 1\r\n# c = 2\nnoeq\n = 3\na = 4\n")), { a: 4 });
  assert.equal(Object.getPrototypeOf(parseRow("__proto__ = 1\n")), null, "a __proto__ field is just a key");
});

test("serializeRow is canonical and rejects bad keys", () => {
  const text = serializeRow({ slug: "bare-word", ratio: 0.5, n: -3, done: false, note: 'a"b\nc' });
  assert.equal(text, 'done = false\nn = -3\nnote = "a\\"b\\nc"\nratio = 0.5\nslug = "bare-word"\n');
  assert.deepEqual(plain(parseRow(text)), { slug: "bare-word", ratio: 0.5, n: -3, done: false, note: 'a"b\nc' });
  assert.throws(() => serializeRow({ "a b": 1 }), /invalid field name: a b/);
  assert.throws(() => serializeRow({ "x=y": 1 }), /invalid field name/);

  assert.equal(encodeValue(2, "float"), "2.0");
  assert.equal(encodeValue(2.5), "2.5");
  assert.equal(encodeValue(7), "7");
  assert.equal(encodeValue("t\tr\r\\"), '"t\\tr\\r\\\\"');
  assert.throws(() => encodeValue(1.5, "int"), RangeError);
  assert.throws(() => encodeValue(Infinity, "float"), RangeError);
  assert.throws(() => encodeValue("1", "int"), TypeError);
  assert.throws(() => encodeValue(1, "bool"), TypeError);
  assert.throws(() => encodeValue(true, "string"), TypeError);
});

test("ids: validation and newId", () => {
  assert.ok(isValidId("tk_0a1b-2c"));
  assert.ok(!isValidId("a.b"));
  assert.ok(!isValidId(""));
  assert.ok(!isValidId("x".repeat(65)));
  const id = newId("tk_");
  assert.match(id, /^tk_[0-9a-f]{16}$/);
  assert.ok(isValidId(id));
  assert.notEqual(newId(), newId());
});

test("put/get/ids/all", async () => {
  const fs = memFs({ "t/.hidden/row.toml": "x = 1\n", "t/z/card.md": "# rowless\n" });
  const t = new Table(fs, TICKETS);
  assert.equal(t.dir, "t");
  assert.equal(t.rowPath("a"), "t/a/row.toml");
  assert.equal(t.textPath("a", "card"), "t/a/card.md");
  assert.throws(() => t.rowPath("../x"), /invalid row id/);
  assert.throws(() => t.textPath("a", "b c"), /invalid field name/);

  const row = await t.put("b", { column: "Todo", position: 2, done: false });
  assert.deepEqual({ id: row.id, fields: plain(row.fields) }, { id: "b", fields: { column: "Todo", position: 2, done: false } });
  assert.equal(fs.files.get("t/b/row.toml"), 'column = "Todo"\ndone = false\nposition = 2\n');
  await t.put("a", { column: "Done", position: 1, done: true });
  assert.deepEqual(await t.ids(), ["a", "b"]);
  assert.equal((await t.get("a")).fields.column, "Done");
  assert.equal(await t.get("nope"), null);
  assert.deepEqual((await t.all()).map((r) => r.id), ["a", "b"]);
  assert.equal(new Table(fs, { name: "x", dir: "t" }).rowPath("a"), "t/a/row.toml", "dir overrides name");
  await assert.rejects(t.put("c", { position: "2" }), TypeError, "a typed field must fit its hint");
});

test("patch keeps other fields; null deletes", async () => {
  const fs = memFs({ "t/a/row.toml": 'column = "Todo"\ndone = false\nextra = "cli"\nposition = 1\n' });
  const t = new Table(fs, TICKETS);
  const row = await t.patch("a", { done: true, position: null });
  assert.deepEqual(plain(row.fields), { column: "Todo", done: true, extra: "cli" });
  assert.equal(fs.files.get("t/a/row.toml"), 'column = "Todo"\ndone = true\nextra = "cli"\n');
  assert.deepEqual(fs.writes, ["t/a/row.toml"], "one write");
});

test("patch keeps untouched keys' raw text byte-identical", async () => {
  // Non-canonical, untyped and hint-mismatched values, and a key the helper wouldn't write.
  const before = 'big = 1e3\ndue.date = 2026-01-01\nn = +3\nposition = "x"\nratio = 1.50\nslug = bare-word\n';
  const fs = memFs({ "t/a/row.toml": before });
  const t = new Table(fs, TICKETS);
  await t.patch("a", { done: true });
  assert.equal(
    fs.files.get("t/a/row.toml"),
    'big = 1e3\ndone = true\ndue.date = 2026-01-01\nn = +3\nposition = "x"\nratio = 1.50\nslug = bare-word\n',
    "only the changed key is encoded; every other value keeps its exact text",
  );
  // Formatting is canonicalized, values are not.
  fs.files.set("t/a/row.toml", "# a comment\nslug=bare-word   \r\n  ratio  =1.50\n");
  const row = await t.patch("a", { column: "Doing", ratio: null });
  assert.equal(fs.files.get("t/a/row.toml"), 'column = "Doing"\nslug = bare-word\n');
  assert.deepEqual(plain(row.fields), { column: "Doing", slug: "bare-word" });
  // The changed keys are validated against their hints and the field-name rule.
  await assert.rejects(t.patch("a", { position: "2" }), TypeError);
  await assert.rejects(t.patch("a", { "due.date": "x" }), /invalid field name/);
  assert.equal(fs.files.get("t/a/row.toml"), 'column = "Doing"\nslug = bare-word\n', "a rejected patch writes nothing");
  // Patching a missing row creates it.
  await t.patch("new", { done: false });
  assert.equal(fs.files.get("t/new/row.toml"), "done = false\n");
});

test("patch never writes a partial row when the row's read fails", async () => {
  // A row.toml that is there but reads as null (unreadable, or not text): patch throws, writes nothing.
  const fs = memFs({ "t/a/row.toml": { binary: true } });
  const t = new Table(fs, TICKETS);
  await assert.rejects(t.patch("a", { assignee: "everyone" }), /can't read t\/a\/row\.toml/);
  assert.deepEqual(fs.writes, [], "nothing written");
  assert.deepEqual(fs.files.get("t/a/row.toml"), { binary: true });

  // A read that fails once (a write to the file in flight) is read again, and the row keeps its fields.
  const row = 'column = "Todo"\ndone = false\nposition = 3\n';
  const flaky = memFs({ "t/b/row.toml": row });
  let failNext = true;
  const read = flaky.read;
  flaky.read = async (p) => (failNext ? ((failNext = false), null) : read(p));
  const patched = await new Table(flaky, TICKETS).patch("b", { assignee: "everyone" });
  assert.equal(flaky.files.get("t/b/row.toml"), 'assignee = "everyone"\ncolumn = "Todo"\ndone = false\nposition = 3\n');
  assert.deepEqual(plain(patched.fields), { assignee: "everyone", column: "Todo", done: false, position: 3 });

  // Without isFile, a null read is a missing row: created from the patch alone.
  const bare = memFs();
  delete bare.isFile;
  await new Table(bare, TICKETS).patch("c", { done: true });
  assert.equal(bare.files.get("t/c/row.toml"), "done = true\n");
});

test("delete order: text first, row.toml last", async () => {
  const fs = memFs({
    "t/a/row.toml": 'column = "Todo"\n',
    "t/a/card.md": "# A\n",
    "t/a/comments/2__x.md": "hi",
    "t/a/attachments/pic.png": { binary: true },
    "t/a/.local": "never synced",
    "t/a/log.wal": "@w 0 x\n",
    "t/a/b.md": "other text",
  });
  const t = new Table(fs, TICKETS);
  await t.query(); // loads the cache
  await t.delete("a");
  assert.deepEqual(fs.removes, [
    "t/a/card.md",
    "t/a/attachments/pic.png",
    "t/a/b.md",
    "t/a/comments/2__x.md",
    "t/a/row.toml",
  ]);
  assert.ok(fs.files.has("t/a/log.wal"), "a .wal log is append-only: never removed");
  assert.ok(fs.files.has("t/a/.local"), "dot entries are skipped");
  assert.deepEqual(await t.query(), [], "the cache dropped the row");
});

test("delete honors isFile for binary files", async () => {
  const fs = memFs({ "t/a/row.toml": "x = 1\n", "t/a/pic.png": { binary: true } });
  const t = new Table(fs, { name: "t" });
  await t.delete("a");
  assert.deepEqual(fs.removes, ["t/a/pic.png", "t/a/row.toml"]);

  const noIsFile = memFs({ "t/a/row.toml": "x = 1\n", "t/a/pic.png": { binary: true } });
  delete noIsFile.isFile;
  await new Table(noIsFile, { name: "t" }).delete("a");
  assert.deepEqual(noIsFile.removes, ["t/a/row.toml"], "without isFile a text-less file is invisible");
});

test("leftovers", async () => {
  const fs = memFs({
    "t/kept/row.toml": "x = 1\n",
    "t/gone/card.md": "# kept by a concurrent edit\n",
    "t/walonly/log.wal": "@w 0 x\n",
    "t/arriving/card.md": "# its row isn't here yet\n",
  });
  fs.removed.add("t/gone/row.toml");
  fs.removed.add("t/walonly/row.toml");
  fs.removed.add("t/empty/row.toml");
  const t = new Table(fs, TICKETS);
  assert.deepEqual(await t.leftovers(), ["gone"], "deleted row + files; a .wal-only or merely missing row is not");
  const noTomb = memFs({ "t/gone/card.md": "x" });
  delete noTomb.isDeleted;
  assert.deepEqual(await new Table(noTomb, TICKETS).leftovers(), []);
});

test("query where/sort/limit + index", async () => {
  const fs = memFs({
    "t/a/row.toml": 'column = "Todo"\nposition = 10\n',
    "t/b/row.toml": 'column = "Todo"\nposition = 9\n',
    "t/c/row.toml": 'column = "Todo"\n',
    "t/d/row.toml": 'column = "Done"\nposition = 1\n',
    "t/e/row.toml": 'column = "Todo"\nposition = 9\n',
  });
  const t = new Table(fs, TICKETS);
  const ids = async (q) => (await t.query(q)).map((r) => r.id);
  assert.deepEqual(await ids({ where: { column: "Todo" }, sort: "position" }), ["b", "e", "a", "c"]);
  assert.deepEqual(await ids({ where: { column: "Todo" }, sort: "position", desc: true }), ["a", "b", "e", "c"]);
  assert.deepEqual(await ids({ where: { column: "Todo" }, sort: "position", desc: true, limit: 1 }), ["a"]);
  assert.deepEqual(await ids({ where: { position: 1 } }), ["d"], "an unindexed where filters by ===");
  assert.deepEqual(await ids({ where: { position: "1" } }), [], "=== — no coercion");
  assert.deepEqual(await ids({ sort: "column" }), ["d", "a", "b", "c", "e"]);
  assert.deepEqual(await ids({ where: { column: "Nope" } }), []);

  // A write behind the helper's back: the cache is stale until refresh.
  fs.files.set("t/d/row.toml", 'column = "Todo"\nposition = 0\n');
  assert.deepEqual(await ids({ where: { column: "Todo" } }), ["a", "b", "c", "e"], "stale until refresh");
  assert.equal(await t.refresh("t/d/row.toml"), "d");
  assert.deepEqual(await ids({ where: { column: "Todo" }, sort: "position" }), ["d", "b", "e", "a", "c"]);
  assert.deepEqual(await ids({ where: { column: "Done" } }), [], "the index moved the row");

  // Writes through the helper keep the cache + index fresh.
  await t.patch("a", { column: "Done" });
  assert.deepEqual(await ids({ where: { column: "Done" } }), ["a"]);
  fs.files.delete("t/b/row.toml");
  await t.refresh("t/b/row.toml");
  assert.ok(!(await ids({})).includes("b"), "refresh drops a row whose row.toml is gone");
});

test("concurrent first queries share one load", async () => {
  const fs = memFs({ "t/a/row.toml": 'column = "Todo"\n', "t/b/row.toml": 'column = "Done"\n' });
  const t = new Table(fs, TICKETS);
  const [q1, q2] = await Promise.all([t.query(), t.query()]);
  assert.deepEqual(q1.map((r) => r.id), ["a", "b"]);
  assert.deepEqual(q2.map((r) => r.id), ["a", "b"], "the second query waited for the load");
});

test("loading reads each row once", async () => {
  const fs = memFs({ "t/a/row.toml": "x = 1\n", "t/b/row.toml": "x = 2\n" });
  const t = new Table(fs, TICKETS);
  await t.query();
  assert.deepEqual([...fs.reads.values()], [1, 1], "query's load");
  fs.reads.clear();
  assert.deepEqual((await t.all()).map((r) => r.fields.x), [1, 2]);
  assert.deepEqual([...fs.reads.values()], [1, 1], "all()");
});

test("refresh maps paths to ids", async () => {
  const t = new Table(memFs(), TICKETS);
  assert.equal(await t.refresh("t/a/row.toml"), "a");
  assert.equal(await t.refresh("t/a/comments/x.md"), "a");
  assert.equal(await t.refresh("t/a"), null);
  assert.equal(await t.refresh("t/bad.id/row.toml"), null);
  assert.equal(await t.refresh("other/a/row.toml"), null);
  assert.equal(await t.refresh("tx/a/row.toml"), null);
});
