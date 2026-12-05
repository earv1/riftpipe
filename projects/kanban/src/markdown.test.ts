import assert from "node:assert/strict";
import { createRenderer, escapeHtml, fenceLang, type MarkdownPlugin } from "./markdown.ts";

Deno.test("basic markdown formatting, line breaks, and GFM tables", () => {
  const r = createRenderer([]);
  const out = r("# H\n\n**b** _i_ ~~s~~");
  assert.match(out, /<h1>H<\/h1>/);
  assert.match(out, /<strong>b<\/strong>/);
  assert.match(out, /<em>i<\/em>/);
  assert.match(out, /<s>s<\/s>/);

  assert.match(r("a\nb"), /a<br>/);

  const table = r("| A | B |\n| --- | --- |\n| 1 | 2 |");
  assert.match(table, /<table>/);
});

Deno.test("raw HTML is escaped, never rendered", () => {
  const r = createRenderer([]);
  const out = r("<script>x</script>\n\n<img src=x onerror=alert(1)>");
  assert.equal(out.includes("<script"), false);
  assert.equal(out.includes("<img"), false);
  assert.match(out, /&lt;script&gt;/);
});

Deno.test("dangerous, relative, and safe links", () => {
  const r = createRenderer([]);

  for (const bad of [
    "[x](javascript:alert(1))",
    "[x](JaVaScRiPt:alert(1))",
    "[x](&#106;avascript:alert(1))",
    "[x](data:text/html,hi)",
    "[x](vbscript:x)",
  ]) {
    const out = r(bad);
    assert.equal(out.includes("href="), false, `expected no href for ${bad}: ${out}`);
    assert.equal(out.includes("<a"), false, `expected no <a> for ${bad}: ${out}`);
  }

  for (const inert of ["[x](/abs)", "[x](attachments/a.pdf)"]) {
    const out = r(inert);
    assert.match(out, /class="md-link-inert"/);
    assert.equal(out.includes("href="), false);
  }

  const safe = r("[x](https://e.example/p)");
  assert.match(safe, /href="https:\/\/e\.example\/p" target="_blank" rel="noopener noreferrer nofollow"/);

  const linkified = r("see https://e.example/q");
  assert.match(linkified, /href="https:\/\/e\.example\/q" target="_blank" rel="noopener noreferrer nofollow"/);
});

Deno.test("images without plugins: remote becomes link, local becomes alt text", () => {
  const r = createRenderer([]);

  const remote = r("![r](https://e.example/r.png)");
  assert.match(remote, /class="md-remote-img"/);
  assert.equal(remote.includes("<img"), false);

  const local = r("![a](attachments/a.png)");
  assert.match(local, /<span class="md-img-alt">a<\/span>/);
  assert.equal(local.includes("<img"), false);
});

Deno.test("fences: default escaping, plugin dispatch, and fenceLang", () => {
  const rDefault = createRenderer([]);
  assert.equal(
    rDefault('```rust\nlet a = "<b>";\n```'),
    "<pre><code>let a = &quot;&lt;b&gt;&quot;;\n</code></pre>\n",
  );

  const mm: MarkdownPlugin = {
    name: "mm",
    fences: ["mermaid"],
    renderFence: (c, l) => `<div data-md="mm">${l}:${escapeHtml(c)}</div>`,
  };
  const star: MarkdownPlugin = {
    name: "code",
    fences: ["*"],
    renderFence: (c, l) => `<pre data-md="code" data-lang="${l}"><code>${escapeHtml(c)}</code></pre>\n`,
  };
  const rPlugins = createRenderer([mm, star]);
  assert.match(rPlugins("```mermaid\ngraph TD\n```"), /^<div data-md="mm">mermaid:graph TD\n<\/div>/);
  assert.match(rPlugins("```ts\nconst x = 1;\n```"), /^<pre data-md="code" data-lang="ts"><code>const x = 1;\n<\/code><\/pre>/);

  assert.equal(fenceLang("Rust {.x}"), "rust");
  assert.equal(fenceLang('a"b'), "");
});

Deno.test("image plugins: attachment placeholder, first non-null wins, duplicate name throws", () => {
  const att: MarkdownPlugin = {
    name: "attachment",
    resolveImage: (src) => src === "attachments/a.png" ? { kind: "attachment", name: "a.png" } : null,
  };
  const r = createRenderer([att]);
  const out = r("![a](attachments/a.png)");
  assert.match(out, /<img class="md-img" data-md="attachment" data-attachment="a\.png" alt="a">/);
  assert.equal(out.includes("src="), false);

  const first: MarkdownPlugin = {
    name: "first",
    resolveImage: () => ({ kind: "attachment", name: "one.png" }),
  };
  const second: MarkdownPlugin = {
    name: "second",
    resolveImage: () => ({ kind: "attachment", name: "two.png" }),
  };
  const rTwo = createRenderer([first, second]);
  assert.match(rTwo("![a](x.png)"), /data-md="first" data-attachment="one\.png"/);

  assert.throws(() => createRenderer([att, { name: "attachment" }]));
});
