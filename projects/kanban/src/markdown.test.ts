import assert from "node:assert/strict";
import { createRenderer, escapeHtml, fenceLang, type MarkdownPlugin, sourceCaret } from "./markdown.ts";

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

Deno.test("task items render as disabled checkboxes numbered in order; code, empty boxes and plain items stay text", () => {
  const r = createRenderer([]);
  const out = r("- [ ] a **b**\n- [x] done\n  - [X] nested\n1. [ ] ordered\n\n```\n- [ ] fenced\n```\n\n- [ ]\n- plain\n- [ ] <b>x</b>");
  const boxes = [...out.matchAll(/<input type="checkbox" class="md-task-box" data-task="(\d)"( checked)? disabled>/g)];
  assert.deepEqual(boxes.map((m) => [m[1], m[2] === " checked"]), [["0", false], ["1", true], ["2", true], ["3", false], ["4", false]]);
  assert.match(out, /<li class="md-task"><input [^>]*data-task="0" disabled> a <strong>b<\/strong><\/li>/);
  assert.match(out, /<pre><code>- \[ \] fenced/);
  assert.match(out, /<li>\[ \]<\/li>/);
  assert.match(out, /<li>plain<\/li>/);
  // The item's own text stays escaped.
  assert.match(out, /data-task="4" disabled> &lt;b&gt;x&lt;\/b&gt;/);
  assert.equal(r("no tasks [ ] here").includes("<input"), false);
});

Deno.test("the first Subtasks heading is marked; sourceLines marks blocks with their first line", () => {
  const out = createRenderer([])("## Subtasks\n\n- [ ] a\n\n### subtasks");
  assert.match(out, /<h2 class="md-subtasks-heading">Subtasks<\/h2>/);
  assert.match(out, /<h3>subtasks<\/h3>/);
  assert.equal(out.includes("data-line"), false);
  const lines = createRenderer([], { sourceLines: true })("# T\n\npara\n\n- item");
  assert.match(lines, /<h1 data-line="0">T<\/h1>/);
  assert.match(lines, /<p data-line="2">para<\/p>/);
  assert.match(lines, /<li data-line="4">item<\/li>/);
});

Deno.test("sourceCaret — after the text before the click, else before the text after it, else the block start", () => {
  const src = "# Title\n\nSome **bold** text here\n\n- item one";
  assert.equal(sourceCaret(src, 2, "So", "me "), src.indexOf("me "));
  assert.equal(sourceCaret(src, 2, " te", "xt here"), src.indexOf("xt here"));
  assert.equal(sourceCaret(src, 2, "", "bold"), src.indexOf("bold"));
  assert.equal(sourceCaret(src, 4, "item", " one"), src.indexOf(" one"));
  // Searched from the block's line, not from the top.
  assert.equal(sourceCaret("a x\n\na x", 2, "a", " x"), 6);
  assert.equal(sourceCaret(src, 2, "zzz", "qqq"), src.indexOf("Some"));
  assert.equal(sourceCaret(src, 99, "a", ""), src.length);
  // Lines end at CRLF, a lone CR or LF, as markdown-it's line numbers count them.
  for (const eol of ["\r\n", "\r"]) {
    const text = ["# Title", "", "Some text", "", "- item one"].join(eol);
    assert.equal(sourceCaret(text, 4, "item", " one"), text.indexOf(" one"), JSON.stringify(eol));
    assert.equal(sourceCaret(text, 2, "zzz", "qqq"), text.indexOf("Some"), JSON.stringify(eol));
  }
});

Deno.test("artifact links — a card id becomes a card link anywhere in text, never in code or inside a link", () => {
  const r = createRenderer([]);
  assert.equal(r("see tk_1b2c3d4e."), '<p>see <a class="md-card-link" data-card="tk_1b2c3d4e">tk_1b2c3d4e</a>.</p>\n');
  assert.match(r("- Ticket: tk_91ba9229 (links)"), /<li>Ticket: <a class="md-card-link" data-card="tk_91ba9229">tk_91ba9229<\/a> \(links\)<\/li>/);
  assert.match(r("# Blocked by tk_00000001"), /<h1>Blocked by <a class="md-card-link" data-card="tk_00000001">/);
  // Not an id: wrong length, upper case, part of a word.
  for (const no of ["tk_1234567", "tk_123456789", "tk_ABCDEF12", "xtk_12345678", "tk_12345678x"]) {
    assert.equal(r(no).includes("md-card-link"), false, no);
  }
  // Code spans and blocks stay code.
  assert.equal(r("`tk_1b2c3d4e`"), "<p><code>tk_1b2c3d4e</code></p>\n");
  assert.equal(r("```\ntk_1b2c3d4e\n```").includes("md-card-link"), false);
  assert.equal(r("    tk_1b2c3d4e").includes("md-card-link"), false);
  // Inside a link's text it stays that link's text.
  assert.equal(r("[tk_1b2c3d4e](https://example.com)").includes("md-card-link"), false);
});

Deno.test("artifact links — with the board's repo, PR #n and a Code: line's commit hashes link to GitHub", () => {
  const r = createRenderer([]);
  const env = { repo: "earv1/riftpipe" };
  const pr = r("Fixed in PR #123, see PR#7.", env);
  assert.match(pr, /PR <a href="https:\/\/github\.com\/earv1\/riftpipe\/pull\/123" target="_blank" rel="noopener noreferrer nofollow">#123<\/a>/);
  assert.match(pr, /PR<a href="https:\/\/github\.com\/earv1\/riftpipe\/pull\/7"/);
  // A bare #123 (no PR before it) is left alone.
  assert.equal(r("issue #123", env).includes("<a"), false);

  const code = r("## Artifacts\n- Code: src/App.tsx (2b83f78, c21a11b4f00d)\n- Doc: deadbee 1234abc\n", env);
  assert.match(code, /<a href="https:\/\/github\.com\/earv1\/riftpipe\/commit\/2b83f78"[^>]*>2b83f78<\/a>/);
  assert.match(code, /<a href="https:\/\/github\.com\/earv1\/riftpipe\/commit\/c21a11b4f00d"/);
  // Not on a Code: line, so not a commit.
  assert.equal(code.includes("commit/1234abc"), false);
  // A Code: line inside a paragraph's soft break counts per line.
  const lines = r("Code: abc1234\nNotes: def5678", env);
  assert.match(lines, /commit\/abc1234/);
  assert.equal(lines.includes("commit/def5678"), false);
  // A code span across lines makes no break token: the lines after it still count right.
  for (const [src, yes, no] of [
    ["Notes: `a\nb` x\nCode: abc1234\nDoc: def5678", "abc1234", "def5678"],
    ["Notes: `a\nb` `c\nd` x\nCode: abc1234\nDoc: def5678", "abc1234", "def5678"],
    ["Notes: ``a\n`b`` x\r\nCode: abc1234\r\nDoc: def5678", "abc1234", "def5678"],
  ]) {
    const out = r(src, env);
    assert.match(out, new RegExp(`commit/${yes}`), src);
    assert.equal(out.includes(`commit/${no}`), false, src);
  }
  // An all-letter hex word, too short or too long a run, or code: not a commit.
  for (const no of ["Code: defaced", "Code: abc123", "Code: " + "a1".repeat(21), "Code: `abc1234`"]) {
    assert.equal(r(no, env).includes("/commit/"), false, no);
  }
  // Without a (valid) repo nothing links to GitHub; card ids still link.
  for (const bad of [{}, { repo: null }, { repo: "not a repo" }, { repo: "javascript:alert(1)//x" }]) {
    const out = r("PR #1\n\nCode: abc1234 tk_1b2c3d4e", bad);
    assert.equal(out.includes("github.com"), false);
    assert.match(out, /md-card-link/);
  }
});
