import assert from "node:assert/strict";
import { parseSiteConfig } from "./siteConfig.ts";

Deno.test("parseSiteConfig: newBoards false makes the site join-only", () => {
  assert.deepEqual(parseSiteConfig('{"newBoards": false}'), { newBoards: false });
  assert.deepEqual(parseSiteConfig('{"newBoards": false, "other": 1}\n'), { newBoards: false });
});

Deno.test("parseSiteConfig: no file keeps new boards on", () => {
  assert.deepEqual(parseSiteConfig(null), { newBoards: true });
});

Deno.test("parseSiteConfig: invalid JSON (e.g. a host's index.html fallback) keeps new boards on", () => {
  for (const text of ["", "<!doctype html><html></html>", "{newBoards: false}"]) {
    assert.deepEqual(parseSiteConfig(text), { newBoards: true }, text);
  }
});

Deno.test("parseSiteConfig: only the boolean false turns new boards off", () => {
  for (const text of ["{}", '{"newBoards": true}', '{"newBoards": "false"}', '{"newBoards": 0}', '{"newBoards": null}', "null", "false", "[false]"]) {
    assert.deepEqual(parseSiteConfig(text), { newBoards: true }, text);
  }
});
