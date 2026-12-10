import assert from "node:assert/strict";
import {
  columnFilterLabel,
  filterSearch,
  isFilterActive,
  matchesTags,
  NO_FILTER,
  parseFilterParams,
  tagChoice,
  type ViewFilter,
  withBoardHidden,
  withColumnHidden,
  withTag,
} from "./viewFilter.ts";

const f = (over: Partial<ViewFilter> = {}): ViewFilter => ({ ...NO_FILTER, ...over });

Deno.test("parseFilterParams — no params is no filter; each param read; bad values and repeats dropped", () => {
  assert.deepEqual(parseFilterParams(""), NO_FILTER);
  assert.deepEqual(parseFilterParams("?b=riftpipe&card=tk_1"), NO_FILTER);
  assert.deepEqual(
    parseFilterParams("?b=riftpipe&q=login+bug&tag=security&tag=%23UI&notag=ungroomed&hide=Done&hide=In%20progress&hideboard=beta"),
    { query: "login bug", tags: ["security", "ui"], noTags: ["ungroomed"], hiddenColumns: ["Done", "In progress"], hiddenBoards: ["beta"] },
  );
  // Not a tag, a blank column, a bad slug, repeats: dropped. A tag both wanted and excluded stays wanted.
  assert.deepEqual(
    parseFilterParams("?tag=%21%21&tag=bug&tag=bug&notag=bug&notag=wip&hide=+&hide=Todo&hide=Todo&hideboard=Not+A+Slug"),
    { query: "", tags: ["bug"], noTags: ["wip"], hiddenColumns: ["Todo"], hiddenBoards: [] },
  );
});

Deno.test("filterSearch — the filter after the other params, empty parts left out; it reads back the same", () => {
  assert.equal(filterSearch("", NO_FILTER), "");
  assert.equal(filterSearch("?b=riftpipe", NO_FILTER), "?b=riftpipe");
  assert.equal(filterSearch("?b=x&q=old&tag=a&card=tk_1", NO_FILTER), "?b=x&card=tk_1");
  assert.equal(filterSearch("?b=x", f({ query: "   " })), "?b=x");
  const full = f({ query: "login bug", tags: ["security", "ui"], noTags: ["ungroomed"], hiddenColumns: ["In progress"], hiddenBoards: ["beta"] });
  const s = filterSearch("?b=riftpipe&card=tk_1", full);
  assert.equal(s, "?b=riftpipe&card=tk_1&q=login+bug&tag=security&tag=ui&notag=ungroomed&hide=In+progress&hideboard=beta");
  assert.deepEqual(parseFilterParams(s), full);
});

Deno.test("isFilterActive — anything but a blank query", () => {
  assert.equal(isFilterActive(NO_FILTER), false);
  assert.equal(isFilterActive(f({ query: "  " })), false);
  for (const over of [{ query: "x" }, { tags: ["a"] }, { noTags: ["a"] }, { hiddenColumns: ["Done"] }, { hiddenBoards: ["b"] }]) {
    assert.equal(isFilterActive(f(over)), true, JSON.stringify(over));
  }
});

Deno.test("matchesTags — every wanted tag, no excluded one", () => {
  assert.equal(matchesTags([], NO_FILTER), true);
  assert.equal(matchesTags(["bug", "ui"], f({ tags: ["bug", "ui"] })), true);
  assert.equal(matchesTags(["bug"], f({ tags: ["bug", "ui"] })), false);
  assert.equal(matchesTags(["bug", "ungroomed"], f({ tags: ["bug"], noTags: ["ungroomed"] })), false);
  assert.equal(matchesTags(["bug"], f({ tags: ["bug"], noTags: ["ungroomed"] })), true);
  assert.equal(matchesTags([], f({ noTags: ["ungroomed"] })), true);
});

Deno.test("withTag / withColumnHidden / withBoardHidden — new objects; a tag is wanted, excluded or neither", () => {
  const a = withTag(NO_FILTER, "ui", "with");
  assert.deepEqual(a.tags, ["ui"]);
  assert.deepEqual(NO_FILTER.tags, []);
  const b = withTag(withTag(a, "bug", "with"), "ui", "without");
  assert.deepEqual([b.tags, b.noTags], [["bug"], ["ui"]]);
  const c = withTag(b, "ui", null);
  assert.deepEqual([c.tags, c.noTags], [["bug"], []]);
  const h = withColumnHidden(withColumnHidden(NO_FILTER, "Done", true), "Todo", true);
  assert.deepEqual(h.hiddenColumns, ["Done", "Todo"]);
  assert.deepEqual(withColumnHidden(h, "Done", false).hiddenColumns, ["Todo"]);
  assert.deepEqual(withColumnHidden(h, "Done", true).hiddenColumns, ["Todo", "Done"]);
  assert.deepEqual(NO_FILTER.hiddenColumns, []);
  assert.deepEqual(withBoardHidden(NO_FILTER, "beta", true).hiddenBoards, ["beta"]);
  assert.deepEqual(withBoardHidden(withBoardHidden(NO_FILTER, "beta", true), "beta", false).hiddenBoards, []);
});

Deno.test("tagChoice — the tag select's option values", () => {
  assert.deepEqual(tagChoice("bug"), { tag: "bug", mode: "with" });
  assert.deepEqual(tagChoice("!ungroomed"), { tag: "ungroomed", mode: "without" });
  assert.equal(tagChoice(""), null);
  assert.equal(tagChoice("!"), null);
  assert.equal(tagChoice("Not a tag"), null);
});

Deno.test("columnFilterLabel — counts the hidden columns the board has", () => {
  assert.equal(columnFilterLabel(["Todo", "Done"], NO_FILTER), "Columns");
  assert.equal(columnFilterLabel(["Todo", "Done"], f({ hiddenColumns: ["Done"] })), "Columns (1 hidden)");
  assert.equal(columnFilterLabel(["Todo", "Done"], f({ hiddenColumns: ["Done", "Todo", "Gone"] })), "Columns (2 hidden)");
});
