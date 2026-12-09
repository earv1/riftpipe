import assert from "node:assert/strict";
import { createRenderer } from "./markdown.ts";
import { attachmentImagePlugin, codePlugin } from "./markdownPlugins.ts";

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

Deno.test("codePlugin.hydrate makes the block a named keyboard-focusable region", async () => {
  const block = (lang?: string) => {
    const attrs = new Map<string, string>();
    return {
      dataset: lang ? { lang } : {},
      tabIndex: -1,
      setAttribute: (k: string, v: string) => void attrs.set(k, v),
      querySelector: () => null, // no <code>: hydrate stops before highlighting
      attrs,
    };
  };
  const ctx = { project: "p", cardId: "tk_1", signal: new AbortController().signal, onCleanup: () => {} };
  for (const [lang, label] of [["rust", "Code, rust"], [undefined, "Code"]] as const) {
    const el = block(lang);
    await codePlugin.hydrate!(el as unknown as HTMLElement, ctx);
    assert.equal(el.tabIndex, 0);
    assert.equal(el.attrs.get("role"), "region");
    assert.equal(el.attrs.get("aria-label"), label);
  }
});

const stub = attachmentImagePlugin({ read: () => Promise.resolve(null), watch: () => () => {} });

Deno.test("attachmentImagePlugin.resolveImage accepts only this card's inline images", () => {
  assert.deepEqual(stub.resolveImage!("attachments/a.png"), { kind: "attachment", name: "a.png" });
  assert.equal(stub.resolveImage!("https://x/a.png"), null);
  assert.equal(stub.resolveImage!("attachments/a.svg"), null);
});

Deno.test("createRenderer with the attachment plugin renders src-less images and remote links", () => {
  const render = createRenderer([stub, codePlugin]);
  assert.ok(
    render("![a](attachments/a.png)").includes(
      '<img class="md-img" data-md="attachment" data-attachment="a.png" alt="a">',
    ),
  );
  assert.equal(render("![a](attachments/a.png)").includes("src="), false);
  assert.ok(render("![r](https://x/r.png)").includes('class="md-remote-img"'));
});

Deno.test("attachmentImagePlugin.hydrate — an archived card's image is read from archive/<id>/attachments/", async () => {
  const reads: string[] = [];
  const plugin = attachmentImagePlugin({
    read: (_project, path) => {
      reads.push(path);
      return Promise.resolve(path.startsWith("archive/") ? new Uint8Array([137, 80, 78, 71]) : null);
    },
    watch: () => () => {},
  });
  const classes = new Set<string>();
  const img = {
    dataset: { attachment: "a.png" },
    src: "",
    title: "",
    classList: { add: (c: string) => void classes.add(c), remove: (c: string) => void classes.delete(c) },
    removeAttribute: () => {},
  };
  const ctx = { project: "p", cardId: "tk_00000001", signal: new AbortController().signal, onCleanup: () => {} };
  await plugin.hydrate!(img as unknown as HTMLElement, ctx);
  assert.deepEqual(reads, ["tickets/tk_00000001/attachments/a.png", "archive/tk_00000001/attachments/a.png"]);
  assert.ok(img.src.startsWith("blob:"), img.src);
  assert.equal(classes.has("md-img-missing"), false);
});
