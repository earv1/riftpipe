import assert from "node:assert/strict";
import { highlightCode } from "./highlight.ts";

Deno.test("highlightCode highlights supported languages and escapes HTML", () => {
  const rustOut = highlightCode("fn main() {}", "rust");
  assert.notEqual(rustOut, null);
  assert.match(rustOut!, /hljs-keyword/);

  const tsOut = highlightCode('let a = "<b>";', "ts");
  assert.notEqual(tsOut, null);
  assert.equal(tsOut!.includes("&lt;b&gt;"), true);
  assert.equal(tsOut!.includes("<b>"), false);
});

Deno.test("highlightCode supports common aliases and returns null for unknown or empty langs", () => {
  for (const alias of ["rs", "ts", "js", "sh", "yml", "toml", "py", "html"]) {
    assert.notEqual(highlightCode("x", alias), null, `expected non-null for alias ${alias}`);
  }

  assert.equal(highlightCode("+++", "brainfuck"), null);
  assert.equal(highlightCode("x", ""), null);
});
