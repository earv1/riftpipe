import MarkdownIt from "markdown-it";

export type ImageTarget =
  | { kind: "attachment"; name: string } // this card's attachments/<name>, shown from local bytes
  | { kind: "link"; href: string } // a remote image: a plain link, never fetched
  | { kind: "text" }; // anything else: its alt text

export interface HydrateContext {
  project: string;
  cardId: string;
  /** Aborted when this rendering is replaced or unmounted. */
  signal: AbortSignal;
  /** Run `fn` then (immediately if already aborted). */
  onCleanup(fn: () => void): void;
}

export interface MarkdownPlugin {
  /** Unique, [a-z][a-z0-9-]*; its placeholders carry data-md="<name>". */
  name: string;
  /** Fence languages (lower-case) it renders; "*" = every fence no other plugin claims. */
  fences?: string[];
  /** Sync, pure: placeholder HTML for a fence. MUST escape `code` (escapeHtml). */
  renderFence?(code: string, lang: string): string;
  /** Sync, pure: where an image src points, or null to ask the next plugin. */
  resolveImage?(src: string): ImageTarget | null;
  /** Browser only: bring one data-md="<name>" element to life. Check ctx.signal after every await. */
  hydrate?(el: HTMLElement, ctx: HydrateContext): void | Promise<void>;
}

const HTML_ESCAPES: Record<string, string> = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#39;",
};

export function escapeHtml(s: string): string {
  return s.replace(/[&<>"']/g, (ch) => HTML_ESCAPES[ch]);
}

export function fenceLang(info: string): string {
  const word = info.trim().split(/\s+/, 1)[0]?.toLowerCase() ?? "";
  return /^[a-z0-9_+-]{1,32}$/.test(word) ? word : "";
}

export function defaultResolveImage(src: string): ImageTarget {
  const trimmed = src.trim();
  return /^https?:/i.test(trimmed) ? { kind: "link", href: trimmed } : { kind: "text" };
}

export function createRenderer(plugins: MarkdownPlugin[]): (src: string) => string {
  const seen = new Set<string>();
  const byFence = new Map<string, MarkdownPlugin>();

  for (const plugin of plugins) {
    if (!/^[a-z][a-z0-9-]*$/.test(plugin.name)) {
      throw new Error(`Invalid markdown plugin name: "${plugin.name}"`);
    }
    if (seen.has(plugin.name)) {
      throw new Error(`Duplicate markdown plugin name: "${plugin.name}"`);
    }
    seen.add(plugin.name);

    if (plugin.renderFence && plugin.fences) {
      for (const lang of plugin.fences) {
        if (!byFence.has(lang)) {
          byFence.set(lang, plugin);
        }
      }
    }
  }

  const md = new MarkdownIt({
    html: false,
    linkify: true,
    breaks: true,
    typographer: false,
  });

  md.validateLink = (url: string) => {
    const u = url.trim();
    return /^(https?:|mailto:)/i.test(u) || !/^[a-z][a-z0-9+.-]*:/i.test(u);
  };

  md.renderer.rules.fence = (tokens, idx) => {
    const t = tokens[idx];
    const lang = fenceLang(t.info);
    const plugin = (lang ? byFence.get(lang) : undefined) ?? byFence.get("*");
    if (plugin?.renderFence) {
      return plugin.renderFence(t.content, lang);
    }
    return `<pre><code>${escapeHtml(t.content)}</code></pre>\n`;
  };

  md.renderer.rules.image = (tokens, idx, options, env, self) => {
    const t = tokens[idx];
    const src = String(t.attrGet("src") ?? "");
    const alt = self.renderInlineAsText(t.children ?? [], options, env);

    let target: ImageTarget | null = null;
    let owner = "";
    for (const plugin of plugins) {
      if (!plugin.resolveImage) continue;
      const res = plugin.resolveImage(src);
      if (res !== null) {
        target = res;
        owner = plugin.name;
        break;
      }
    }
    if (target === null) {
      target = defaultResolveImage(src);
    }

    if (target.kind === "attachment") {
      return `<img class="md-img" data-md="${owner}" data-attachment="${escapeHtml(target.name)}" alt="${escapeHtml(alt)}">`;
    }
    if (target.kind === "link") {
      return `<a class="md-remote-img" href="${escapeHtml(target.href)}" title="Remote image (not loaded)">${escapeHtml(alt || target.href)}</a>`;
    }
    return `<span class="md-img-alt">${escapeHtml(alt)}</span>`;
  };

  md.renderer.rules.link_open = (tokens, idx) => {
    const t = tokens[idx];
    const href = String(t.attrGet("href") ?? "");
    if (/^(https?:|mailto:)/i.test(href)) {
      return `<a href="${escapeHtml(href)}" target="_blank" rel="noopener noreferrer nofollow">`;
    }
    return `<a class="md-link-inert">`;
  };

  return (src: string) => md.render(src);
}
