import MarkdownIt from "markdown-it";
import { LINE_BREAK, taskTokens } from "./subtasks.ts";
import { isValidRepo } from "./boardFormat.ts";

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

/** What one rendering knows about the card's board. */
export interface RenderEnv {
  /** The board's GitHub repo (`owner/name`): `PR #123`, and commit hashes on a `Code:` line,
   *  link to it. */
  repo?: string | null;
}

/** A card id as the board writes it: `tk_` + 8 hex. */
export const CARD_ID_RE = /^tk_[0-9a-f]{8}$/;

/** In text (not code, not already a link): a card id; `PR #123`'s number; and, on a line that
 *  starts with `Code:`, a commit hash (7–40 hex with a digit in it, so an all-letter word like
 *  "defaced" isn't one). */
const ARTIFACT_RE = /\b(tk_[0-9a-f]{8})\b|\b(PR ?)(#(\d+))\b|\b([0-9a-f]{7,40})\b/g;

/** The source of the first code span at or after `from` in `src` whose delimiter is `markup` and
 *  whose content (line breaks as spaces, one padding space trimmed) is `content`. */
function codeSpanSource(src: string, from: number, markup: string, content: string): { text: string; end: number } | null {
  const esc = (x: string) => x.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const ws = "(?: |\\r\\n?|\\n)";
  const body = [...content].map((ch) => (ch === " " ? ws : esc(ch))).join("");
  const re = new RegExp(`${esc(markup)}${ws}?${body}${ws}?${esc(markup)}`, "g");
  re.lastIndex = from;
  const m = re.exec(src);
  return m ? { text: m[0], end: m.index + m[0].length } : null;
}

export interface RendererOptions {
  /** Mark each block with `data-line` (its first source line, 0-based), so a click in the
   *  rendered text can find its place in the source (the card view's click-to-edit). */
  sourceLines?: boolean;
}

export function createRenderer(plugins: MarkdownPlugin[], opts: RendererOptions = {}): (src: string, env?: RenderEnv) => string {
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

  // Task-list items (`- [ ] x` / `- [x] x`, the same items subtasks.ts counts) render as a
  // disabled checkbox numbered by its order among them; the card view enables a writer's.
  md.core.ruler.push("task_list", (state) => {
    const tokens = state.tokens;
    taskTokens(tokens, state.src.split("\n")).forEach((task, index) => {
      const inline = tokens[task.tokenIndex];
      const first = inline.children?.[0];
      if (!first || first.type !== "text") return;
      first.content = first.content.replace(/^\[[ xX]\][ \t]+/, "");
      const box = new state.Token("task_checkbox", "input", 0);
      box.meta = { index, done: task.done };
      inline.children!.unshift(box);
      tokens[task.tokenIndex - 2].attrJoin("class", "md-task");
    });
  });
  // The first "Subtasks" heading, where the card view shows the progress (subtasks.ts finds the
  // same one), and the source lines of blocks when asked.
  md.core.ruler.push("block_marks", (state) => {
    let marked = false;
    state.tokens.forEach((t, i) => {
      if (opts.sourceLines && t.nesting === 1 && t.block && t.map) t.attrSet("data-line", String(t.map[0]));
      if (!marked && t.type === "heading_open" && state.tokens[i + 1]?.content.trim().toLowerCase() === "subtasks") {
        t.attrJoin("class", "md-subtasks-heading");
        marked = true;
      }
    });
  });
  // Artifact links: a card id opens that card (the card view wires `a.md-card-link`); with the
  // board's repo, `PR #123` and a `Code:` line's commit hashes link to GitHub.
  md.core.ruler.push("artifact_links", (state) => {
    const repo = typeof state.env?.repo === "string" && isValidRepo(state.env.repo) ? state.env.repo : null;
    for (const inline of state.tokens) {
      if (inline.type !== "inline" || !inline.children) continue;
      const src = inline.content;
      const lines = src.split(LINE_BREAK);
      // Each line's offset in `src`, to find a code span's source from the line it starts on.
      const lineBreaks = new RegExp(LINE_BREAK.source, "g");
      const lineStart = [0, ...[...src.matchAll(lineBreaks)].map((m) => m.index + m[0].length)];
      let line = 0;
      let searchFrom = 0;
      const isCodeLine = () => /^\s*Code:/.test(lines[line] ?? "");
      let codeLine = isCodeLine();
      let inLink = 0;
      const out: typeof inline.children = [];
      for (const t of inline.children) {
        if (t.type === "softbreak" || t.type === "hardbreak") {
          line++;
          searchFrom = Math.max(searchFrom, lineStart[line] ?? src.length);
          codeLine = isCodeLine();
        }
        // A code span's line breaks are spaces in its content and make no break token: count
        // them in its source, so the lines after it stay in step.
        if (t.type === "code_inline") {
          const span = codeSpanSource(src, searchFrom, t.markup, t.content);
          if (span) {
            const breaks = span.text.match(lineBreaks)?.length ?? 0;
            searchFrom = span.end;
            if (breaks) {
              line += breaks;
              codeLine = isCodeLine();
            }
          }
        }
        if (t.type === "link_open") inLink++;
        if (t.type === "link_close") inLink--;
        if (t.type !== "text" || inLink > 0) {
          out.push(t);
          continue;
        }
        let last = 0;
        const text = (s: string) => {
          if (!s) return;
          const tok = new state.Token("text", "", 0);
          tok.content = s;
          out.push(tok);
        };
        const link = (label: string, attrs: [string, string][], meta?: { card: string }) => {
          const open = new state.Token("link_open", "a", 1);
          open.attrs = attrs;
          if (meta) open.meta = meta;
          out.push(open);
          text(label);
          out.push(new state.Token("link_close", "a", -1));
        };
        for (const m of t.content.matchAll(ARTIFACT_RE)) {
          const [whole, card, prWord, prRef, prNum, sha] = m;
          const at = m.index;
          if (card) {
            text(t.content.slice(last, at));
            link(card, [], { card });
          } else if (prRef && repo) {
            text(t.content.slice(last, at) + prWord);
            link(prRef, [["href", `https://github.com/${repo}/pull/${prNum}`]]);
          } else if (sha && repo && codeLine && /\d/.test(sha)) {
            text(t.content.slice(last, at));
            link(sha, [["href", `https://github.com/${repo}/commit/${sha}`]]);
          } else continue;
          last = at + whole.length;
        }
        if (last === 0) out.push(t);
        else text(t.content.slice(last));
      }
      inline.children = out;
    }
  });
  md.renderer.rules.task_checkbox = (tokens, idx) => {
    const { index, done } = tokens[idx].meta as { index: number; done: boolean };
    return `<input type="checkbox" class="md-task-box" data-task="${index}"${done ? " checked" : ""} disabled> `;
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
    const card = (t.meta as { card?: string } | null)?.card;
    if (card && CARD_ID_RE.test(card)) return `<a class="md-card-link" data-card="${card}">`;
    const href = String(t.attrGet("href") ?? "");
    if (/^(https?:|mailto:)/i.test(href)) {
      return `<a href="${escapeHtml(href)}" target="_blank" rel="noopener noreferrer nofollow">`;
    }
    return `<a class="md-link-inert">`;
  };

  return (src: string, env: RenderEnv = {}) => md.render(src, { ...env });
}

/** Where in `src` a click in rendered text lands: in the block starting at source line `line`,
 *  just after `before` (the clicked text node's text up to the click) or else just before
 *  `after` (its text from the click), else the block's start. Approximate by design: markup
 *  between the two (escapes, emphasis) can make it miss, and then the block start is close. */
export function sourceCaret(src: string, line: number, before: string, after: string): number {
  // Lines counted as markdown-it counts them (`\r\n`, a lone `\r`, `\n`), like `data-line`.
  const breaks = new RegExp(LINE_BREAK.source, "g");
  let start = 0;
  for (let i = 0; i < line; i++) {
    const m = breaks.exec(src);
    if (!m) return src.length;
    start = m.index + m[0].length;
  }
  const b = before.slice(-32);
  if (b) {
    const at = src.indexOf(b, start);
    if (at >= 0) return at + b.length;
  }
  const a = after.slice(0, 32);
  if (a) {
    const at = src.indexOf(a, start);
    if (at >= 0) return at;
  }
  return start;
}
