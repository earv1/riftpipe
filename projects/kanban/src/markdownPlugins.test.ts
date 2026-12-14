import assert from "node:assert/strict";
import { createRenderer } from "./markdown.ts";
import { attachmentImagePlugin, codePlugin, hydrateCodeBlock } from "./markdownPlugins.ts";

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

Deno.test("hydrateCodeBlock makes the block a named keyboard-focusable region", async () => {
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
  const signal = new AbortController().signal;
  for (const [lang, label] of [["rust", "Code, rust"], [undefined, "Code"]] as const) {
    const el = block(lang);
    await hydrateCodeBlock(el as unknown as HTMLElement, signal);
    assert.equal(el.tabIndex, 0);
    assert.equal(el.attrs.get("role"), "region");
    assert.equal(el.attrs.get("aria-label"), label);
  }
});

Deno.test("hydrateCodeBlock skips highlighting when its render is replaced", async () => {
  const added: string[] = [];
  const code = {
    textContent: "fn main() {}",
    innerHTML: "unchanged",
    classList: { add: (name: string) => added.push(name) },
  };
  const block = {
    dataset: { lang: "rust" },
    tabIndex: -1,
    setAttribute: () => {},
    querySelector: () => code,
  };
  const ac = new AbortController();
  const pending = hydrateCodeBlock(block as unknown as HTMLElement, ac.signal);
  ac.abort(); // simulates the replaced render's cleanup during the import
  await pending;
  assert.equal(code.innerHTML, "unchanged");
  assert.deepEqual(added, []);
});

Deno.test("attachmentImagePlugin.resolveImage accepts only this card's inline images", () => {
  assert.deepEqual(attachmentImagePlugin.resolveImage!("attachments/a.png"), { kind: "attachment", name: "a.png" });
  assert.equal(attachmentImagePlugin.resolveImage!("https://x/a.png"), null);
  assert.equal(attachmentImagePlugin.resolveImage!("attachments/a.svg"), null);
});

Deno.test("createRenderer with the attachment plugin renders src-less images and remote links", () => {
  const render = createRenderer([attachmentImagePlugin, codePlugin]);
  assert.ok(
    render("![a](attachments/a.png)").includes(
      '<img class="md-img" data-md="attachment" data-attachment="a.png" alt="a">',
    ),
  );
  assert.equal(render("![a](attachments/a.png)").includes("src="), false);
  assert.ok(render("![r](https://x/r.png)").includes('class="md-remote-img"'));
});
