import { escapeHtml, type MarkdownPlugin } from "./markdown.ts";
import { sanitizeHighlightHtml } from "./sanitize.ts";

export const codePlugin: MarkdownPlugin = {
  name: "code",
  fences: ["*"],
  renderFence: (code, lang) =>
    `<pre class="md-code" data-md="code"${lang ? ` data-lang="${escapeHtml(lang)}"` : ""}><code>${escapeHtml(code)}</code></pre>\n`,
  async hydrate(el, ctx) {
    const lang = el.dataset.lang;
    const code = el.querySelector("code");
    if (!lang || !code) return;
    const { highlightCode } = await import("./highlight.ts");
    if (ctx.signal.aborted) return;
    const html = highlightCode(code.textContent ?? "", lang);
    if (html === null) return;
    code.innerHTML = sanitizeHighlightHtml(html);
    code.classList.add("hljs");
  },
};
