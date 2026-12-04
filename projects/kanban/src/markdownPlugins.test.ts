import assert from "node:assert/strict";
import { createRenderer } from "./markdown.ts";
import { codePlugin } from "./markdownPlugins.ts";

Deno.test("codePlugin.renderFence escapes code and includes data-lang only when non-empty", () => {
  assert.equal(
    codePlugin.renderFence!("<x>", "rust"),
    '<pre class="md-code" data-md="code" data-lang="rust"><code>&lt;x&gt;</code></pre>\n',
  );

  const withoutLang = codePlugin.renderFence!("<x>", "");
  assert.equal(
    withoutLang,
    '<pre class="md-code" data-md="code"><code>&lt;x&gt;</code></pre>\n',
  );
  assert.equal(withoutLang.includes("data-lang"), false);
});

Deno.test("createRenderer([codePlugin]) routes fenced code blocks to codePlugin", () => {
  const render = createRenderer([codePlugin]);
  const out = render("```py\nprint(1)\n```");
  assert.equal(
    out,
    '<pre class="md-code" data-md="code" data-lang="py"><code>print(1)\n</code></pre>\n',
  );
});
