import { attachmentImageName, isInlineImageName, MAX_INLINE_IMAGE_BYTES, mimeOf } from "./attachments.ts";
import { sanitizeFileName } from "./boardFormat.ts";
import { escapeHtml, type MarkdownPlugin } from "./markdown.ts";
import { sanitizeHighlightHtml } from "./sanitize.ts";
import { ARCHIVE_DIR } from "./archive.ts";

export const codePlugin: MarkdownPlugin = {
  name: "code",
  fences: ["*"],
  renderFence: (code, lang) =>
    `<pre class="md-code" data-md="code"${lang ? ` data-lang="${escapeHtml(lang)}"` : ""}><code>${escapeHtml(code)}</code></pre>\n`,
  async hydrate(el, ctx) {
    const lang = el.dataset.lang;
    // A long line scrolls inside the block: make it a keyboard stop (WCAG 2.1.1), named for the
    // region list. Set here because the sanitiser keeps no tabindex/role/aria attributes.
    el.tabIndex = 0;
    el.setAttribute("role", "region");
    el.setAttribute("aria-label", lang ? `Code, ${lang}` : "Code");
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

export interface AttachmentDeps {
  read(project: string, path: string): Promise<Uint8Array | null>;
  watch(cb: (path: string) => void): () => void;
}

export function attachmentImagePlugin(deps: AttachmentDeps): MarkdownPlugin {
  return {
    name: "attachment",
    resolveImage: (src) => {
      const name = attachmentImageName(src);
      return name ? { kind: "attachment", name } : null;
    },
    async hydrate(el, ctx) {
      const img = el as HTMLImageElement;
      const name = img.dataset.attachment ?? "";
      // Re-checked here: only a sanitised inline-image name may become a path under attachments/.
      if (name !== sanitizeFileName(name) || !isInlineImageName(name)) return;
      const path = `tickets/${ctx.cardId}/attachments/${name}`;
      const archivedPath = `${ARCHIVE_DIR}/${ctx.cardId}/attachments/${name}`; // an archived card's copy
      let url: string | null = null;
      const swap = (next: string | null) => {
        if (url) URL.revokeObjectURL(url);
        url = next;
        if (next) img.src = next;
        else img.removeAttribute("src");
      };
      ctx.onCleanup(() => swap(null));
      const missing = (why: string) => {
        swap(null);
        img.classList.add("md-img-missing");
        img.title = `${name}: ${why}`;
      };
      let seq = 0;
      const load = async () => {
        const n = ++seq;
        const bytes = (await deps.read(ctx.project, path)) ?? (await deps.read(ctx.project, archivedPath));
        if (ctx.signal.aborted || n !== seq) return;
        if (!bytes) return missing("not attached to this card");
        if (bytes.length > MAX_INLINE_IMAGE_BYTES) return missing("too large to show inline (see Attachments)");
        img.classList.remove("md-img-missing");
        img.removeAttribute("title");
        swap(URL.createObjectURL(new Blob([new Uint8Array(bytes)], { type: mimeOf(name) })));
      };
      ctx.onCleanup(deps.watch((p) => {
        if (p === path || p === archivedPath) void load();
      }));
      await load();
    },
  };
}
