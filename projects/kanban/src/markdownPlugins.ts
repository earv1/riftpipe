import { attachmentImageName } from "./attachments.ts";
import { escapeHtml, type MarkdownPlugin } from "./markdown.ts";
import { sanitizeHighlightHtml } from "./sanitize.ts";

export const codePlugin: MarkdownPlugin = {
  name: "code",
  fences: ["*"],
  renderFence: (code, lang) =>
    `<pre class="md-code" data-md="code"${lang ? ` data-lang="${escapeHtml(lang)}"` : ""}><code>${escapeHtml(code)}</code></pre>\n`,
};

export async function hydrateCodeBlock(el: HTMLElement, signal: AbortSignal): Promise<void> {
  const lang = el.dataset.lang;
  // A long line scrolls inside the block: make it a keyboard stop (WCAG 2.1.1), named for the
  // region list. Set here because the sanitiser keeps no tabindex/role/aria attributes.
  el.tabIndex = 0;
  el.setAttribute("role", "region");
  el.setAttribute("aria-label", lang ? `Code, ${lang}` : "Code");
  const code = el.querySelector("code");
  if (!lang || !code) return;
  const { highlightCode } = await import("./highlight.ts");
  if (signal.aborted) return;
  const html = highlightCode(code.textContent ?? "", lang);
  if (html === null) return;
  code.innerHTML = sanitizeHighlightHtml(html);
  code.classList.add("hljs");
}

export const attachmentImagePlugin: MarkdownPlugin = {
  name: "attachment",
  resolveImage: (src) => {
    const name = attachmentImageName(src);
    return name ? { kind: "attachment", name } : null;
  },
};
