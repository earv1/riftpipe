# Plan: the kanban card view — a wide modal, extensible markdown, images, UX loops, themes

Cards: `tk_37bccd06` (modal), `tk_c1d7cfe0` (extensible markdown), `tk_03ff51eb` (images; its
security rules are requirements). Owner asks of 2026-12-04, plus two later additions: UX loops on
the card pop-up, then theme support for the whole app.

## Open questions for the owner (the plan proceeds on the default in brackets)

1. Image scope: `![](attachments/x.png)` resolves only to **this card's** `tickets/<id>/attachments/`
   [yes; there is no board-wide `attachments/` dir today and the plan adds none].
2. SVG attachments: **not shown inline** (they show as alt text) [yes; PNG/JPEG/GIF/WebP only].
3. Relative links in markdown (`[x](attachments/a.pdf)`, `[x](?b=…&card=…)`) are shown as text
   with no link; only `http:`, `https:` and `mailto:` link [yes; card-to-card links are later].
4. Comments are rendered but still can't be edited, only added and deleted [yes].
5. Themes: Classic (today's colours, AA-fixed) + Harbour, Cobalt Clinic, Sea Glass (light) +
   Graphite & Ice, Night & Brass, Forest & Coral (dark) from unseen's palette library; the default
   is "System" (Classic in light mode, Graphite & Ice in dark mode) [yes].

## Baseline (what is on named-boards now)

- `ae054c1` (merge `5a5d43e`): card-links is in. The open card is in the URL
  (`?b=<slug>&card=<id>`, All view `card=<board>/<id>`). Opening a card pushes a history entry, so
  Back closes it. Closing or switching cards replaces the entry (`showCard` in `src/App.tsx`). The 👍
  vote button and `votes.ts` are gone. `e2e/run-card-links.sh` covers the URL behaviour, and
  `crud-smoke.mjs` expects a reload to reopen the card.
- The card view is `src/CardDetail.tsx`: a right-hand drawer 420 px wide (`.drawer`,
  `.drawer-backdrop`, `src/styles.css` ~l.296–340). The title is an `<input>` and the description
  a `<textarea class="detail-description">`. Both save live, with no debounce (`liveSaver`), and a
  focus guard stops remote refreshes from clobbering typing. Comments show as plain text
  (`.comment-text`, `white-space: pre-wrap`). Attachments get a preview, Download and Delete
  (`AttachmentView`). Then come Sketch and History.
- `src/attachments.ts` holds the pure size rules (`MAX_ATTACHMENT_BYTES` 64 MiB,
  `MAX_WHOLE_FILE_BYTES` 15 MiB, `isTiledImage`, `attachmentTooLarge`, `notSyncedNote`).
  `boardCore.ts` has `addAttachment` (sanitised name), `readAttachment(project, path)`,
  `listAttachments` and `deleteAttachment`. Attachments sync and are sealed like every board file.
- There is no markdown rendering anywhere, and no CSP (`index.html` has no meta; `deploy/` sets
  none).
- Editing today: the web textarea; `riftboard edit … --description*/--append*`; any `$EDITOR` on
  `~/boards/<b>/tickets/<id>/card.md` under `riftpipe boards run`; the Neovim `--pipe` bridge. The
  "no homegrown editor" rule (`agent.md`, `docs/planned.md`) holds: **this plan adds rendering, not
  an editor**. The description is rendered by default. **Edit** shows the same plain textarea with the
  same live save, and **Done** (or Esc in the textarea) goes back to the rendered view. Nothing else
  changes in how text is edited.
- The e2e contract uses the class names `.drawer`, `.drawer-close`, `.detail-title`,
  `.add-comment`, `.comment-text`, `.attachment-*` and `.card-delete` (11 e2e files). **Keep these
  class names.** The modal is `<dialog class="drawer card-modal">`.

## Design decisions (made here; executors don't revisit them)

**Modal.** A native `<dialog>` opened with `showModal()`. That gives a top layer, an inert
background, `:modal` and a focus-contained Tab order. Esc is handled in `keydown`: we
`preventDefault()` and call `onClose`. `onCancel` is a fallback for other close requests. A backdrop
click closes it only when both pointerdown and click land on the dialog element itself, so a drag
that selects text doesn't close it. On cleanup, focus goes back to the element that had it when the
card opened. The card title on the board becomes focusable (`role="button"`, `tabIndex=0`, Enter or
Space opens it) so that element exists. Size is `min(1100px, 100vw − 3rem)` wide, centred; at 640 px
and below it takes the full screen. Background scroll is locked with `html:has(dialog.card-modal[open])`.
The URL behaviour is unchanged because `showCard` still drives open and close.

**Renderer libraries** (all versions checked on npm on 2026-12-04):
- **markdown-it `^15.0.3`** parses markdown. It is CommonMark with GFM tables and strikethrough, and
  it ships its own types (`import MarkdownIt, { type Token } from "markdown-it"`). It is safe by
  default: `html: false` escapes all raw HTML, and the `validateLink` hook and per-token render
  rules (`fence`, `image`, `link_open`) are exactly the extension points we need. *Not* `marked`:
  it passes raw HTML through and has no link validation. *Not* unified/remark: it is several times
  bigger for nothing we need.
- **DOMPurify `^3.2.6`** sanitises the HTML, as a second layer over markdown-it's output and over
  highlight.js spans, with a strict allowlist. It is about 9 KB gzipped and in the main bundle.
- **highlight.js `^11.11.1`** highlights code, using `lib/core` plus 15 registered languages. It is
  pure (no DOM) and escapes its input. It is **lazy-loaded**: `src/highlight.ts` is reached only by
  a dynamic `import()`, so Vite gives it its own chunk and the board's first load doesn't grow. *Not*
  Shiki: a WASM regex engine and themes add hundreds of KB.
- markdown-it and DOMPurify add about 45 KB gzipped to a 149 KB main bundle that loads next to a
  6 MB wasm, so they stay static. Everything heavy (highlight.js now, mermaid later) loads lazily.
- **CSP**: add `<meta http-equiv="Content-Security-Policy" content="img-src 'self' blob: data:;
  object-src 'none'; base-uri 'self'">`. It has no `default-src` and no `script-src` or
  `connect-src`, so wasm, iroh relays and the inline theme `<style>` are unaffected. A renderer bug
  still can't fetch a remote image.

**Extension point** (`src/markdown.ts`): one `MarkdownPlugin` interface with two registries.
Fenced-code languages are claimed by `fences`; image sources are resolved by `resolveImage`. Each
plugin has a **sync, pure** render phase that emits placeholder HTML carrying `data-md="<plugin
name>"`, and an optional **async browser `hydrate(el, ctx)`** phase where a plugin can lazy-load
code or read attachments. `ctx` gives `project`, `cardId`, an `AbortSignal` and `onCleanup`. Output
always goes markdown-it → DOMPurify → `innerHTML` → hydrate. Built-in plugins: `code` (any fence,
with lazy highlight.js) and `attachment` (images from this card's attachments). Mermaid later is one
more plugin, `fences: ["mermaid"]`, with a lazy `import("mermaid")` in `hydrate` (see the end).

**Image rules (tk_03ff51eb):** only `attachments/<name>` or `./attachments/<name>` resolves, where
`<name>` is percent-decoded and must equal `sanitizeFileName(name)` and match
`.png/.jpg/.jpeg/.gif/.webp`. The bytes are read from the board's own OPFS (`readAttachment`), shown
through a `blob:` URL made in the page, and revoked when the rendered markdown is replaced or the
card closes. They are capped at `MAX_INLINE_IMAGE_BYTES` = 16 MiB, and anything over the cap shows as
its alt text. A `http(s)` image becomes a plain link (`a.md-remote-img`) and is never fetched. Every
other src (data:, absolute, `..`, another card, SVG) shows as alt text. View-only devices see images.
Only writers get Edit and the attachments' **Insert** button. `riftboard attach` is the CLI and text
editor path.

**Themes:** see Phase E. Tokens are the 37 CSS custom properties listed in step 13. Theme data lives
only in `src/themes.ts`, and `themeCss()` turns it into a `<style>` at startup. Every theme must pass
WCAG 2.2 AA token-pair contrast (step 14's test). The choice is stored per device in `localStorage`
under `riftpipe-kanban-theme` and never synced.

**New colours before Phase E** go into the `:root` block of `styles.css` as tokens (as named in
step 13), never as literals in rules. Phase E's token step then only has to move what was there
before.

## Executors and parallelism

| Step | Executor | Needs | Can run in parallel with |
| --- | --- | --- | --- |
| 1 modal | worker | — | 2, 3 |
| 2 attachment helpers | plan-worker | — | 1, 3 |
| 3 deps + markdown core | plan-worker | — | 1, 2 |
| 4 highlight + code plugin + sanitiser | plan-worker | 3 | 1, 2, 6 |
| 5 render in the card view + CSP | worker | 1, 4 | 6 |
| 6 `riftboard attach` | plan-worker | 2 | 3, 4, 5 |
| 7 attachment images | worker | 2, 5 | 6 |
| 8 docs | plan-worker | 6, 7 | — |
| 9–12 UX loops on the card pop-up | worker | 8 | — (sequential) |
| 13 colour tokens | plan-worker | 12 | — |
| 14 themes data + contrast test | plan-worker | 13 | — |
| 15 theme switcher | plan-worker | 14 | — |
| 16 theme UX check | worker | 15 | — |

Common commands (from `projects/kanban`):
- unit: `deno test src/` (no permissions), CLI: `deno test --allow-read --allow-write --allow-env cli/`
- types: `deno check src/index.tsx cli/riftboard.ts`
- build: `deno task build` (after editing `deno.json` imports, run `deno install` first and commit
  `deno.lock`)
- e2e: `projects/kanban/e2e/run-<name>.sh` from anywhere (each one builds the wasm and the bundle).
  New ports: card-modal 8168, card-markdown 8169, card-images 8170, themes 8171, shot-card-modal
  8172. Tracker servers in the e2e listen on port 0 (random).

---

## Phase A — the card opens as a wide modal

### Step 1 — `CardDetail` becomes a centred `<dialog>` modal (worker)

Files: `src/CardDetail.tsx`, `src/styles.css`, `src/App.tsx`, new `e2e/card-modal.mjs`, new
`e2e/run-card-modal.sh`.

1. `CardDetail.tsx`, in the returned JSX:
   - Remove `<div class="drawer-backdrop" …/>` and replace `<aside class="drawer">` with:
     ```tsx
     <dialog
       ref={dlg}
       class="drawer card-modal"
       aria-label={title() || "Card"}
       onCancel={(e) => { e.preventDefault(); props.onClose(); }}
       onKeyDown={(e) => {
         if (e.key !== "Escape" || e.defaultPrevented) return;
         e.preventDefault();
         props.onClose();
       }}
       onPointerDown={(e) => { downOnBackdrop = e.target === dlg; }}
       onClick={(e) => {
         if (e.target === dlg && downOnBackdrop) props.onClose();
         downOnBackdrop = false;
       }}
     >
       <div class="card-modal-body"> …existing content… </div>
     </dialog>
     ```
     Before the `return`, add: `let dlg!: HTMLDialogElement; let downOnBackdrop = false;
     const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
     onMount(() => dlg.showModal());
     onCleanup(() => { if (dlg.open) dlg.close(); if (opener?.isConnected) opener.focus(); });`
     (`onMount` and `onCleanup` are already imported.)
   - Inside `.card-modal-body`, put the content into three wrappers:
     `<header class="card-head">` holds the close button, `.detail-title` and `.detail-meta`;
     `<div class="card-main">` holds Description, Sketch, Comments and the add-comment form;
     `<aside class="card-side">` holds Tags, Attachments and History. The loading and not-found
     fallbacks stay where they are (inside the body). Leave every inner element and class as it is.
2. `styles.css`: replace the `.drawer-backdrop` and `.drawer` rules (and fix the comment
   "Card detail drawer" → "Card view (modal)"). Add to `:root`:
   `--backdrop: rgba(9, 30, 66, 0.5); --shadow-strong: rgba(9, 30, 66, 0.25);`. Then:
   ```css
   dialog.card-modal { padding: 0; border: none; border-radius: 10px; width: min(1100px, calc(100vw - 3rem));
     max-width: none; max-height: calc(100dvh - 3rem); overflow-y: auto; background: var(--card);
     color: var(--text); box-shadow: 0 12px 40px var(--shadow-strong); }
   dialog.card-modal::backdrop { background: var(--backdrop); }
   html:has(dialog.card-modal[open]) { overflow: hidden; }
   .card-modal-body { position: relative; display: grid; grid-template-columns: minmax(0, 1fr) 18rem;
     grid-template-areas: "head head" "main side"; gap: 1rem 1.75rem; padding: 1.5rem 1.75rem 2rem; }
   .card-head { grid-area: head; display: flex; flex-direction: column; gap: 0.5rem; }
   .card-main, .card-side { display: flex; flex-direction: column; gap: 0.75rem; min-width: 0; }
   .card-main { grid-area: main; } .card-side { grid-area: side; }
   @media (max-width: 900px) { .card-modal-body { grid-template-columns: minmax(0, 1fr);
     grid-template-areas: "head" "main" "side"; } }
   @media (max-width: 640px) { dialog.card-modal { width: 100vw; height: 100dvh; max-height: 100dvh;
     margin: 0; border-radius: 0; } .card-modal-body { padding: 1rem 1rem 1.5rem; } }
   ```
   Keep `.drawer-close` (now absolute inside `.card-modal-body`), `.drawer-loading` and
   `.drawer-notfound`. Update the z-index comment near `.activity` (it mentions drawer 50/51; the
   top layer now covers it).
3. `App.tsx` (~l.1121): on the `<span class="title title-link">` add `role="button"`,
   `tabIndex={0}`, and `onKeyDown={(e) => { if ((e.key === "Enter" || e.key === " ") && !card.readonly) { e.preventDefault(); showCard({ project: card.project, id: card.id }); } }}`.
   The Escape window handler (`if (showActivity() && !open())`) stays as it is.
4. `e2e/card-modal.mjs` (pattern: `card-links.mjs`, with `step()` and `openBoard` from
   `boards.mjs`) at viewport 1280×800:
   1. Add cards `m1` and `m2`. `locator(".card .title-link", {hasText:"m1"}).focus()`, then
      `keyboard.press("Enter")`. The dialog `.drawer` is a `DIALOG`, `open` is true and it
      `matches(":modal")`.
   2. Its `getBoundingClientRect()` has width ≥ 1000, `|left + width/2 − 640| ≤ 2` and
      `|top + height/2 − 400| ≤ 2`.
   3. `document.activeElement.closest("dialog.card-modal")` is not null. Press Tab 25 times; each
      time the active element is inside the dialog or is `document.body` (browser chrome), and
      never a board element.
   4. Esc: the dialog is detached, the URL has no `card`, and the active element is the
      `.title-link` with text `m1`.
   5. Click the title to open, then `mouse.click(5, 5)`: it closes. Open again,
      `mouse.down()` on the `.detail-title` centre, `mouse.move(5, 5)`, `mouse.up()`: it is still
      open. Then `goBack()`: it closes.
   6. New context 390×844: open `m1`, and the rect width ≥ 388 and left ≤ 1.
   Print `OK card-modal`. `run-card-modal.sh` is a copy of `run-card-links.sh` with
   `PORT=8168` and `node card-modal.mjs`.

Check: `deno check src/index.tsx`; `deno test src/`; `e2e/run-card-modal.sh` →
`== exit: 0 ==`; regressions `e2e/run-card-links.sh`, `run-crud-smoke.sh`, `run-tags.sh`,
`run-history.sh`, `run-sketch.sh` all exit 0.
Commit: `kanban web: a card opens as a wide centred modal (<dialog>; Esc, backdrop or Back closes; focus returns to the card)`

---

## Phase B — extensible markdown rendering + code blocks

### Step 2 — attachment image helpers (plan-worker) · parallel with 1, 3

Files: `src/attachments.ts`, `src/attachments.test.ts`. `attachments.ts` imports
`sanitizeFileName` from `./boardFormat.ts` (pure).

Add, exported:
```ts
/** Attachment types the card view shows inline (no SVG: it can carry script). */
export const INLINE_IMAGE_RE = /\.(png|jpe?g|gif|webp)$/i;
export function isInlineImageName(name: string): boolean { return INLINE_IMAGE_RE.test(name); }
/** Largest attachment shown inline in card markdown; bigger ones show as their alt text. */
export const MAX_INLINE_IMAGE_BYTES = 16 * 1024 * 1024;
/** The MIME type a blob of attachment `name` gets (copy of CardDetail's mimeOf). */
export function mimeOf(name: string): string { /* png, jpg/jpeg, gif, webp; else application/octet-stream */ }
/** Markdown that shows attachment `name` inline. */
export function imageMarkdown(name: string): string { return `![${name}](attachments/${name})`; }
/** `desc` with imageMarkdown(name) as its own last paragraph; unchanged when it already contains it. */
export function appendImageLink(desc: string, name: string): string {
  const md = imageMarkdown(name);
  if (desc.includes(md)) return desc;
  const base = desc.replace(/\s+$/, "");
  return base ? `${base}\n\n${md}\n` : `${md}\n`;
}
/** The attachment an image src names: `attachments/<n>` or `./attachments/<n>`, percent-decoded,
 *  `<n>` already a sanitised inline-image file name; else null. */
export function attachmentImageName(src: string): string | null {
  const m = /^(?:\.\/)?attachments\/([^/]+)$/.exec(src.trim());
  if (!m) return null;
  let n: string;
  try { n = decodeURIComponent(m[1]); } catch { return null; }
  return n === sanitizeFileName(n) && isInlineImageName(n) ? n : null;
}
```
Tests (new `Deno.test`s): `attachmentImageName` gives `"pic.png"` for `attachments/pic.png`,
`./attachments/pic.png` and `attachments/PIC.PNG` (→ `"PIC.PNG"`). It gives `null` for
`attachments/a%2Fb.png`, `attachments/../x.png`, `/attachments/x.png`, `attachments/x.svg`,
`attachments/my pic.png`, `attachments/.hidden.png`, `https://h/attachments/x.png`, `pic.png`,
`attachments/x.png/y` and `attachments/%E0%A4%A.png` (bad escape). `appendImageLink("", "a.png")`
is `"![a.png](attachments/a.png)\n"`. `appendImageLink("Hi\n\n", "a.png")` is
`"Hi\n\n![a.png](attachments/a.png)\n"`. Applying it twice changes nothing. `mimeOf("x.JPG")` is
`"image/jpeg"` and `mimeOf("x.bin")` is `"application/octet-stream"`.

Check: `deno test src/attachments.test.ts` then `deno test src/`, all pass.
Commit: `kanban: attachment helpers for inline images (attachmentImageName, appendImageLink, MAX_INLINE_IMAGE_BYTES)`

### Step 3 — dependencies + the pure markdown core with its plugin registry (plan-worker) · parallel with 1, 2

Files: `deno.json`, `deno.lock`, new `src/markdown.ts`, new `src/markdown.test.ts`.

1. `deno.json` `imports`: add `"markdown-it": "npm:markdown-it@^15.0.3"`,
   `"dompurify": "npm:dompurify@^3.2.6"` and `"highlight.js/": "npm:/highlight.js@^11.11.1/"`.
   Run `deno install`.
2. `src/markdown.ts` (no DOM use at module level; DOM types only in signatures):
   ```ts
   import MarkdownIt from "markdown-it";
   export type ImageTarget =
     | { kind: "attachment"; name: string } // this card's attachments/<name>, shown from local bytes
     | { kind: "link"; href: string }        // a remote image: a plain link, never fetched
     | { kind: "text" };                     // anything else: its alt text
   export interface HydrateContext {
     project: string; cardId: string;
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
   export function escapeHtml(s: string): string // & < > " ' → entities
   export function fenceLang(info: string): string // first word, lower-cased, kept only if /^[a-z0-9_+-]{1,32}$/, else ""
   export function defaultResolveImage(src: string): ImageTarget // /^https?:/i → link, else text
   export function createRenderer(plugins: MarkdownPlugin[]): (src: string) => string
   ```
   `createRenderer`:
   - Throw on a duplicate name or one that doesn't match `/^[a-z][a-z0-9-]*$/`.
   - `const md = new MarkdownIt({ html: false, linkify: true, breaks: true, typographer: false })`.
   - `md.validateLink = (url) => { const u = url.trim(); return /^(https?:|mailto:)/i.test(u) || !/^[a-z][a-z0-9+.-]*:/i.test(u); }`.
     This lets relative paths through for images, and rejects javascript:, data:, vbscript: and
     file:.
   - `byFence`: for each plugin and each `fences` entry, the first plugin wins.
   - `md.renderer.rules.fence = (tokens, idx) => …`: `lang = fenceLang(t.info)`, then
     `byFence.get(lang) ?? byFence.get("*")`, then its `renderFence(t.content, lang)`, else
     `<pre><code>${escapeHtml(t.content)}</code></pre>\n`.
   - `md.renderer.rules.image = (tokens, idx, options, env, self) => …`: `src =
     String(t.attrGet("src") ?? "")`, `alt = self.renderInlineAsText(t.children ?? [], options, env)`.
     Ask the plugins' `resolveImage` in order (the first non-null wins and gives the owner name),
     else use `defaultResolveImage`. For an attachment, output
     `<img class="md-img" data-md="${owner}" data-attachment="${escapeHtml(name)}" alt="${escapeHtml(alt)}">`
     (**no src**). For a link, output
     `<a class="md-remote-img" href="${escapeHtml(href)}" title="Remote image (not loaded)">${escapeHtml(alt || href)}</a>`.
     For text, output `<span class="md-img-alt">${escapeHtml(alt)}</span>`.
   - `md.renderer.rules.link_open = (tokens, idx) => …`: when the href matches
     `/^(https?:|mailto:)/i`, output
     `<a href="${escapeHtml(href)}" target="_blank" rel="noopener noreferrer nofollow">`, else
     `<a class="md-link-inert">`. (`link_close` stays `</a>`.)
   - Return `(src) => md.render(src)`.
   Rule params get their types from assigning to `md.renderer.rules.*`. No `any`.
3. `src/markdown.test.ts` (with `node:assert/strict`), using `const r = createRenderer([])`:
   - `# H\n\n**b** _i_ ~~s~~` contains `<h1>H</h1>`, `<strong>b</strong>`, `<em>i</em>`, `<s>s</s>`.
     `a\nb` contains `a<br>`. A GFM table gives `<table>`.
   - `<script>x</script>` and `<img src=x onerror=alert(1)>` produce no `<script` and no `<img`, and
     do produce `&lt;script&gt;`.
   - For each of `[x](javascript:alert(1))`, `[x](JaVaScRiPt:alert(1))`,
     `[x](&#106;avascript:alert(1))`, `[x](data:text/html,hi)` and `[x](vbscript:x)`: the output
     has no `href=` and no `javascript`. `[x](/abs)` and `[x](attachments/a.pdf)` give
     `class="md-link-inert"` with no `href`. `[x](https://e.example/p)` gives
     `href="https://e.example/p" target="_blank" rel="noopener noreferrer nofollow"`. The bare text
     `see https://e.example/q` is linkified the same way.
   - `![r](https://e.example/r.png)` gives `class="md-remote-img"` and no `<img`.
     `![a](attachments/a.png)` with no plugins gives `<span class="md-img-alt">a</span>` and no
     `<img`.
   - Fences: with no plugins, ` ```rust\nlet a = "<b>";\n``` ` gives
     `<pre><code>let a = &quot;&lt;b&gt;&quot;;\n</code></pre>`. With a plugin
     `{name:"mm", fences:["mermaid"], renderFence:(c,l)=>`<div data-md="mm">${l}:${escapeHtml(c)}</div>`}`
     plus a `"*"` plugin, ```` ```mermaid ```` goes to `mm` and ```` ```ts ```` goes to `*`.
     `fenceLang("Rust {.x}")` is `"rust"`, `fenceLang('a"b')` is `""`.
   - Images: a plugin whose `resolveImage` returns `{kind:"attachment", name:"a.png"}` for
     `attachments/a.png` gives `<img class="md-img" data-md="<its name>" data-attachment="a.png" alt="a">`
     and no `src=`. With two plugins, the first non-null wins. A duplicate plugin name throws.

Check: `deno test src/markdown.test.ts`, `deno test src/`, `deno check src/index.tsx` all pass;
`deno task build` succeeds (bundle unchanged: nothing imports markdown.ts yet).
Commit: `kanban: a pure, extensible markdown core (markdown-it; fence and image plugins with a hydrate phase)`

### Step 4 — lazy highlight.js, the `code` plugin, the sanitiser (plan-worker) · after 3

Files: new `src/highlight.ts`, `src/highlight.test.ts`, `src/markdownPlugins.ts`,
`src/markdownPlugins.test.ts`, `src/sanitize.ts`.

1. `src/highlight.ts` (reached only by dynamic import):
   ```ts
   import hljs from "highlight.js/lib/core";
   import bash from "highlight.js/lib/languages/bash"; // + css, diff, go, ini, javascript, json,
   // markdown, python, rust, shell, sql, typescript, xml, yaml
   hljs.registerLanguage("bash", bash); // … one per import, under the same names
   /** Highlighted HTML (hljs spans; the code escaped) of `code` in `lang` (a name or alias), or null if not bundled. */
   export function highlightCode(code: string, lang: string): string | null {
     if (!lang || !hljs.getLanguage(lang)) return null;
     return hljs.highlight(code, { language: lang, ignoreIllegals: true }).value;
   }
   ```
2. `src/sanitize.ts` (browser):
   ```ts
   import DOMPurify from "dompurify";
   const MD_TAGS = ["a","blockquote","br","code","del","div","em","h1","h2","h3","h4","h5","h6","hr","img","li","ol","p","pre","s","span","strong","table","tbody","td","th","thead","tr","ul"];
   const MD_ATTR = ["href","target","rel","title","alt","class","data-md","data-lang","data-attachment","start"];
   export function sanitizeMarkdownHtml(html: string): string {
     return DOMPurify.sanitize(html, { ALLOWED_TAGS: MD_TAGS, ALLOWED_ATTR: MD_ATTR, ALLOW_DATA_ATTR: false,
       ALLOWED_URI_REGEXP: /^(?:https?:|mailto:)/i, FORBID_ATTR: ["src", "srcset", "style"] });
   }
   export function sanitizeHighlightHtml(html: string): string {
     return DOMPurify.sanitize(html, { ALLOWED_TAGS: ["span"], ALLOWED_ATTR: ["class"], ALLOW_DATA_ATTR: false });
   }
   ```
3. `src/markdownPlugins.ts`:
   ```ts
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
   ```
   (If importing `dompurify` under `deno test` throws, change to
   `const { sanitizeHighlightHtml } = await import("./sanitize.ts")` inside `hydrate`.)
4. Tests: `highlightCode("fn main() {}", "rust")` contains `hljs-keyword`;
   `highlightCode('let a = "<b>";', "ts")` contains `&lt;b&gt;` and no `<b>`; aliases `rs`, `ts`,
   `js`, `sh`, `yml`, `toml`, `py` and `html` are all non-null; `brainfuck` and `""` give null.
   `codePlugin.renderFence!('<x>', "rust")` is
   `<pre class="md-code" data-md="code" data-lang="rust"><code>&lt;x&gt;</code></pre>\n`, and with
   `""` there is no `data-lang`. `createRenderer([codePlugin])` routes a ```` ```py ```` fence to it.

Check: `deno test src/` and `deno check src/index.tsx` pass.
Commit: `kanban: the code plugin — fenced code highlighted by a lazy-loaded highlight.js; DOMPurify sanitiser`

### Step 5 — render the description and comments; Edit / Done; CSP (worker) · after 1, 4

Files: new `src/Markdown.tsx`, `src/CardDetail.tsx`, `src/styles.css`, `index.html`, new
`e2e/card-markdown.mjs`, new `e2e/run-card-markdown.sh`.

1. `src/Markdown.tsx`:
   ```tsx
   export const CARD_PLUGINS: MarkdownPlugin[] = [codePlugin]; // step 7 prepends the attachment plugin
   const render = createRenderer(CARD_PLUGINS);
   export function Markdown(props: { text: string; project: string; cardId: string; class?: string }) {
     let el!: HTMLDivElement;
     const text = createMemo(() => props.text); // a refresh with the same text doesn't re-render
     createEffect(() => {
       const src = text(); const project = props.project; const cardId = props.cardId;
       el.innerHTML = sanitizeMarkdownHtml(render(src));
       const ac = new AbortController(); const cleanups: (() => void)[] = [];
       const ctx: HydrateContext = { project, cardId, signal: ac.signal,
         onCleanup: (f) => (ac.signal.aborted ? f() : void cleanups.push(f)) };
       for (const p of CARD_PLUGINS) {
         if (!p.hydrate) continue;
         for (const node of el.querySelectorAll<HTMLElement>(`[data-md="${p.name}"]`)) {
           void Promise.resolve(p.hydrate(node, ctx)).catch((e) => console.warn(`markdown plugin ${p.name}:`, e));
         }
       }
       onCleanup(() => { ac.abort(); for (const f of cleanups.splice(0)) f(); });
     });
     return <div ref={el} class={props.class ? `markdown ${props.class}` : "markdown"} />;
   }
   ```
2. `CardDetail.tsx`, Description section (in `.card-main`):
   - Add `const [editing, setEditing] = createSignal(false); let descEl: HTMLTextAreaElement | undefined;`,
     `const startEdit = () => { if (ro()) return; setEditing(true); requestAnimationFrame(() => descEl?.focus()); };`,
     `const stopEdit = () => { setEditing(false); void saveDescription(); };`, and
     `createEffect(on(() => props.id, () => setEditing(false), { defer: true }));` (import `on`).
   - Replace `<label class="detail-label">Description</label>` + textarea with a
     `<div class="detail-section-head">` holding `<h3 class="detail-label">Description</h3>`,
     `<Show when={!ro() && !editing()}><button type="button" class="detail-edit" onClick={startEdit}>Edit</button></Show>`
     and `<Show when={editing()}><button type="button" class="detail-edit-done" onClick={stopEdit}>Done</button></Show>`.
     Then `<Show when={editing()} fallback={…view…}>` holds the **existing** textarea, unchanged
     except for `ref={descEl}` and
     `onKeyDown={(e) => { if (e.key === "Escape") { e.preventDefault(); stopEdit(); } }}`. The view
     is `<Show when={description().trim() !== ""} fallback={<p class="detail-description-empty" onClick={startEdit}>{ro() ? "No description." : "No description. Click Edit to add one."}</p>}><Markdown class="detail-description-view" text={description()} project={props.project} cardId={props.id} /></Show>`.
     The dialog's Esc handler already skips a `defaultPrevented` event, so Esc in the textarea only
     leaves edit mode.
   - Comments: `<div class="comment-text">{c.text}</div>` →
     `<Markdown class="comment-text" text={c.text} project={props.project} cardId={props.id} />`.
     The add-comment form stays a plain textarea.
3. `styles.css`: in `.comment-text`, drop `white-space: pre-wrap`. Add `.detail-section-head`
   (flex, `align-items: baseline`, `gap: .5rem`; `.detail-edit` and `.detail-edit-done` get
   `margin-left: auto`, styled like `.attachment-delete` but `font-size: 12px; color: var(--link)`).
   Add `.detail-description-empty` (muted, italic, `cursor: pointer` unless read-only), and the
   `.markdown` rules: `line-height 1.5; overflow-wrap: anywhere`; first and last child margin 0;
   `p, ul, ol, blockquote, pre, table { margin: 0 0 .6rem }`; `h1` 1.25rem, `h2` 1.1rem, `h3` 1rem,
   `h4–h6` .9rem, all 600 weight with `margin .9rem 0 .4rem`; inline `code` monospace .85em on
   `var(--code-bg)`, `padding .1em .3em`, radius 4px; `pre` on `var(--code-bg)`,
   `padding .6rem .75rem`, radius 6px, `overflow-x: auto`; `pre code` with no background and
   .82rem; `blockquote` `border-left: 3px solid var(--border)`, `padding-left .75rem`, muted;
   `th, td` `1px solid var(--border)`, `padding .25rem .5rem`, `border-collapse: collapse`;
   `img.md-img` `display:block; max-width:100%; max-height:480px; border-radius:4px`;
   `a { color: var(--link) }`; `.md-link-inert` with inherited colour and a dotted underline;
   `.md-remote-img::before { content: "🖼 " }`; `.md-img-alt` muted italic. Add the hljs classes:
   `.hljs-keyword, .hljs-built_in, .hljs-type, .hljs-literal, .hljs-selector-tag` → `--hl-keyword`;
   `.hljs-string, .hljs-regexp, .hljs-symbol` → `--hl-string`;
   `.hljs-number, .hljs-variable, .hljs-template-variable` → `--hl-number`;
   `.hljs-title, .hljs-title.function_, .hljs-title.class_` → `--hl-title`;
   `.hljs-comment, .hljs-quote, .hljs-meta` → `--hl-comment` (italic);
   `.hljs-attr, .hljs-attribute, .hljs-property, .hljs-params, .hljs-section` → `--hl-attr`.
   `:root` gains `--link: #0052cc; --code-bg: #ebecf0; --hl-keyword: #cf222e; --hl-string: #0a3069;
   --hl-number: #0550ae; --hl-title: #6f42c1; --hl-comment: #57606a; --hl-attr: #953800;`.
   These are all ≥ 4.5:1 on `#ebecf0`.
4. `index.html`: after the viewport meta, add
   `<meta http-equiv="Content-Security-Policy" content="img-src 'self' blob: data:; object-src 'none'; base-uri 'self'" />`.
5. `e2e/card-markdown.mjs` (one browser, 1280×900; a `node:http` tracker server on port 0 counts
   hits; `context.on("request")` records every URL):
   1. Open a board and add card `md1`. Before opening anything, no request URL contains
      `/assets/highlight-`.
   2. Open `md1`, click `.detail-edit`, fill `.detail-description` with:
      `# Heading one`, `Some **bold** and \`inline\`.`, a ```` ```rust ```` fence `fn main() { let x = 1; }`,
      `[evil](javascript:alert(1)) [ok](https://example.invalid/page)`,
      `<img src="http://127.0.0.1:T/raw.png">`, `![remote](http://127.0.0.1:T/remote.png)` and
      `<script>window.__pwned = 1</script>` (blank lines between), then click `.detail-edit-done`.
   3. Inside `.detail-description-view`: `h1` is "Heading one"; `strong` is "bold"; within 10 s,
      `pre.md-code code.hljs .hljs-keyword` exists; a request to `/assets/highlight-*.js` happened;
      `a[href^="javascript"]` count is 0; `a.md-link-inert` contains "evil";
      `a[href="https://example.invalid/page"][target="_blank"][rel~="noopener"]` exists; `img`
      count is 0; `a.md-remote-img[href="http://127.0.0.1:T/remote.png"]` exists; `textContent`
      contains `<img src=`; `window.__pwned` is undefined.
   4. CSP probe: `page.evaluate` appends `new Image()` with src `http://127.0.0.1:T/csp.png`.
      After 1500 ms the tracker has 0 hits and no recorded request goes to `127.0.0.1:T`.
   5. Click `.detail-edit`, press Escape in the textarea: `.detail-description` is detached and
      `.drawer` is still open. Escape again: the modal closes.
   6. Reload: the card reopens (`card=` in the URL) and `.detail-description-view h1` is there.
   7. Comment ``use `x` and **y**``: `.comment-text code` is "x" and `.comment-text strong` is "y".
   Print `OK card-markdown`. `run-card-markdown.sh`: copy `run-card-links.sh` with `PORT=8169`.

Check: `deno test src/`, `deno check src/index.tsx`; `deno task build`, then
`ls dist/assets | grep -E '^highlight-.*\.js$'` lists one file; `e2e/run-card-markdown.sh`,
`run-card-modal.sh`, `run-crud-smoke.sh`, `run-card-links.sh`, `run-history.sh` exit 0.
Commit: `kanban web: card descriptions and comments render as sanitised markdown (code highlighted, lazy); Edit shows the plain textarea; CSP img-src`

---

## Phase C — images from the board's own attachments

### Step 6 — `riftboard attach` (plan-worker) · after 2; parallel with 3, 4, 5

Files: `cli/riftboard.ts`, `cli/riftboard.test.ts`, `docs/riftboard-cli.md`.

1. `Io` gains `readBytes(path: string): Promise<Uint8Array>`. In `import.meta.main`:
   `readBytes: (p) => Deno.readFile(p)`. In `riftboard.test.ts`, add
   `readBytes: (p) => Deno.readFile(p),` after each of the 3 `readFile:` lines.
2. Flags: add `noLink: boolean` (`newFlags` → `false`), `FLAG_KEY["no-link"] = "noLink"`,
   `"no-link"` in `BOOL_FLAGS`. `--name` is already a value flag (rename) and is reused.
3. USAGE, under `write`, after `comment`:
   `  attach <board> <id> <file> [--name N] [--no-link]   copy a file into the card's attachments; an image (png/jpg/gif/webp) is also shown at the end of the description`
4. `case "attach"` (after `comment`), imports `isInlineImageName` and `appendImageLink` from
   `../src/attachments.ts`:
   ```ts
   const [boardSlug, id, file] = rest;
   if (!boardSlug || !id || !file) throw new UsageError("attach needs <board> <id> <file>");
   needAuthor();
   await checkBoard(boardSlug);
   await card(boardSlug, id);
   const bytes = await io.readBytes(file);
   await board.backfillBoardName(boardSlug);
   const { name } = await board.addAttachment(boardSlug, id, flags.name ?? file.slice(file.lastIndexOf("/") + 1), bytes);
   const linked = !flags.noLink && isInlineImageName(name);
   if (linked) await board.editCard(boardSlug, id, { description: (cur) => appendImageLink(cur, name) });
   await board.flushPendingEdits();
   if (flags.json) io.out(JSON.stringify({ board: boardSlug, id, attachment: name, linked }));
   else io.out(`attached ${name} to ${boardSlug}/${id}${linked ? " and showed it in the description" : isInlineImageName(name) ? "" : " (not in the description: only png/jpg/gif/webp show inline)"}`);
   return 0;
   ```
5. Tests (the existing fixture; the board dir is `${dir}/alpha`):
   - `attach alpha <a1> <tmp>/pic.png`: the bytes at `alpha/tickets/<a1>/attachments/pic.png` equal
     the source, `card.md` ends with `![pic.png](attachments/pic.png)\n`, and the output starts
     `attached pic.png`.
   - A `notes.txt` is attached and `card.md` is unchanged ("not in the description" in the output).
   - `--name "my pic.png"` stores `my_pic.png` and links it.
   - `--no-link` with a png leaves `card.md` unchanged. Attaching twice gives one link.
   - A missing file exits 1. With no author, it exits 1. A `big.bin` of 15 MiB + 1 exits 1 with
     `other than PNG` in the error, and nothing is written.
   - `--json` prints `{"board":"alpha","id":…,"attachment":"pic.png","linked":true}`.
6. `docs/riftboard-cli.md` §6 Recipes: add
   `- attach a screenshot and show it in the card: riftboard attach <board> <id> shot.png`.
   §7: add `- <board>/tickets/<id>/attachments/<name>: written by riftboard attach (an image is also linked as ![name](attachments/name) in card.md)`.

Check: `deno test --allow-read --allow-write --allow-env cli/` and `deno check cli/riftboard.ts` pass.
Commit: `riftboard attach <board> <id> <file>: copy a file into the card's attachments; an image is also shown in the description`

### Step 7 — the `attachment` image plugin + an Insert button (worker) · after 2, 5

Files: `src/markdownPlugins.ts`, `src/markdownPlugins.test.ts`, `src/Markdown.tsx`,
`src/CardDetail.tsx`, `src/styles.css`, new `e2e/card-images.mjs`, new `e2e/run-card-images.sh`.

1. `markdownPlugins.ts`:
   ```ts
   export interface AttachmentDeps {
     read(project: string, path: string): Promise<Uint8Array | null>;
     watch(cb: (path: string) => void): () => void;
   }
   export function attachmentImagePlugin(deps: AttachmentDeps): MarkdownPlugin {
     return {
       name: "attachment",
       resolveImage: (src) => { const name = attachmentImageName(src); return name ? { kind: "attachment", name } : null; },
       async hydrate(el, ctx) {
         const img = el as HTMLImageElement;
         const name = img.dataset.attachment ?? "";
         if (!isInlineImageName(name)) return;
         const path = `tickets/${ctx.cardId}/attachments/${name}`;
         let url: string | null = null;
         const swap = (next: string | null) => { if (url) URL.revokeObjectURL(url); url = next; if (next) img.src = next; else img.removeAttribute("src"); };
         ctx.onCleanup(() => swap(null));
         const missing = (why: string) => { swap(null); img.classList.add("md-img-missing"); img.title = `${name}: ${why}`; };
         let seq = 0;
         const load = async () => {
           const n = ++seq;
           const bytes = await deps.read(ctx.project, path);
           if (ctx.signal.aborted || n !== seq) return;
           if (!bytes) return missing("not attached to this card");
           if (bytes.length > MAX_INLINE_IMAGE_BYTES) return missing("too large to show inline (see Attachments)");
           img.classList.remove("md-img-missing"); img.removeAttribute("title");
           swap(URL.createObjectURL(new Blob([new Uint8Array(bytes)], { type: mimeOf(name) })));
         };
         ctx.onCleanup(deps.watch((p) => { if (p === path) void load(); }));
         await load();
       },
     };
   }
   ```
   Tests (pure): `resolveImage` gives an attachment for `attachments/a.png` and null for
   `https://x/a.png` and `attachments/a.svg`. `createRenderer([attachmentImagePlugin(stub), codePlugin])`
   renders `![a](attachments/a.png)` as `<img class="md-img" data-md="attachment" data-attachment="a.png" alt="a">`
   and `![r](https://x/r.png)` as `a.md-remote-img`.
2. `Markdown.tsx`: `CARD_PLUGINS = [attachmentImagePlugin({ read: readAttachment, watch }), codePlugin]`
   (`readAttachment` and `watch` from `./api.ts`).
3. `CardDetail.tsx`: delete the local `IMAGE_RE` and `mimeOf`, and use `isInlineImageName` and
   `mimeOf` from `./api.ts` (re-exported through `export * from "./attachments.ts"`).
   `AttachmentView` gets props `canInsert: boolean; onInsert: () => void`, and in `.attachment-row`
   before Delete:
   `<Show when={props.canInsert}><button class="attachment-insert" type="button" title="Show this image in the description" onClick={() => props.onInsert()}>Insert</button></Show>`.
   At the call site: `canInsert={!ro() && isInlineImageName(name)}` and
   `onInsert={() => onDescInput(appendImageLink(description(), name))}`. Style
   `.attachment-insert` like `.attachment-delete` (without `margin-left: auto`; Delete keeps it).
   Add `.markdown img.md-img-missing` (dashed 1px `var(--border)`, `padding .25rem`).
4. `e2e/card-images.mjs` (copy the PNG encoder `crc32/chunk/pngEncode/picture` from
   `image-merge.mjs`, the claim/ask/approve steps from `lock-grant.mjs`, and `joinView`/`setDial`
   from `access-dial.mjs`; a tracker server on port 0; every context records request URLs):
   1. A hosts (`openBoard`). B and C join `base#ticket` (`openBoard`). A claims (`.lock-btn`).
      B asks (`.ask-btn`) and A approves it (`.req` with B's id → `.approve-btn`). B reaches
      `.auth-status.editor`. C never asks.
   2. A adds card `img-card`, opens it, `setInputFiles(".attach-input", picture())` as `pic.png`,
      waits for `.attachment-name` `pic.png`, clicks `.attachment-insert`, then Edit → appends
      `\n\n![remote](http://127.0.0.1:T/remote.png)\n` → Done.
   3. On A, `.detail-description-view img.md-img[data-attachment="pic.png"]` has a `src` starting
      `blob:` and `naturalWidth === 128`. Keep that src.
   4. B opens `img-card` from its board. The same image has `naturalWidth === 128` within 30 s.
   5. C: the card never shows (`waitCard` false after 5 s), `window.riftpipe.listDir("tickets")`
      lacks the card id (taken from A's `card=` param), and
      `listDir("tickets/<id>/attachments")` is `[]`.
   6. A closes the modal. `page.evaluate(src => fetch(src).then(() => "ok", () => "revoked"))` gives
      `"revoked"`.
   7. Viewer: A `setDial(a, "viewer")`. D `joinView(base#ticket)`, waits for
      `.auth-status.view-only`, opens `img-card`, sees the image (`naturalWidth 128`), and has no
      `.detail-edit` and no `.attachment-insert`.
   8. Across A–D: tracker hits 0; no recorded request URL contains `/attachments/` or `pic.png`
      (the static server never sees the bytes); `a.md-remote-img` exists on A and B.
   Print `OK card-images`. `run-card-images.sh`: copy `run-browser-auth.sh` with `PORT=8170` and only
   `node card-images.mjs`.

Check: `deno test src/`, `deno check src/index.tsx`; `e2e/run-card-images.sh`,
`run-card-markdown.sh`, `run-image-merge.sh` (it still uses `img.attachment-img`) and
`run-crud-smoke.sh` exit 0.
Commit: `kanban web: images in card markdown from the card's own attachments (blob URLs, revoked on close; remote images stay links); Insert button`

### Step 8 — docs (plan-worker) · after 6, 7

Files: `projects/kanban/README.md`, `projects/kanban/docs/planned.md`,
`projects/kanban/docs/app-and-frontends.md`, `projects/kanban/docs/data-model.md`, `SECURITY.md`,
`PROJECT.md`.

- README "Status": replace "detail drawer" with "card view (a wide modal)", and add one paragraph,
  **Card view**: the modal; markdown rendered (code highlighted); `![](attachments/<file>)` shows
  the card's own images; Edit is the plain textarea; `riftboard attach`.
- planned.md: Status gets a bullet "**Card view**" with the same facts. Strike the TODO "Markdown
  rendering" (*done*). Add a TODO "**Markdown plugins, later**" holding the mermaid note from the
  end of this plan, plus card-to-card links and comment editing (owner questions 3–4).
- app-and-frontends.md "The bundled web UI": the detail panel is now a modal; it renders by default
  and Edit shows the same plain textarea (the principle is unchanged).
- data-model.md Layout: after `attachments/`, add the comment
  `# shown inline in card.md via ![alt](attachments/<name>) (png/jpg/gif/webp ≤ 16 MiB)`.
- SECURITY.md, under "## Untrusted image input": add a subsection **Card markdown** with the image
  rules, the sanitiser, the link allowlist and the CSP, in 6–8 lines, using the decision text above.
- PROJECT.md resume notes: one line on the card view.

Check: `grep -n "drawer" projects/kanban/README.md projects/kanban/docs/*.md` shows no stale "detail
drawer" claims (the CSS class names are fine); the links resolve.
Commit: `docs: the kanban card view — modal, markdown rendering and its plugin point, images from attachments, riftboard attach`

---

## Phase D — UX loops on the card pop-up (worker, `ux` skill)

Read `/Users/earv1/Documents/git/personal/pi-kit/main/skills/ux/SKILL.md` and its `references/`
(heuristics.md, checklist.md, review-report.md) first. Scope: **the card pop-up and what it renders,
nothing else on the board.** Users and task (inferred): a board member opens a card to read it, then
edits the description, comments or attaches. The one action that counts is reading and acting on a
card without losing their place on the board. Findings use the skill's format (S0–4, element,
viewport, measured value → target, Nielsen heuristic, WCAG 2.2 SC). Fix at the root (shared CSS
and tokens in `styles.css`, the `CardDetail`/`Markdown` components), never with per-instance
overrides. New colours go in as `:root` tokens. Screenshots go **outside the repo**, under
`/tmp/riftpipe-ux/card-modal/<loop>/{before,after}`. Notes go in
`projects/kanban/docs/ux/card-modal.md`, one section per loop.

### Step 9 — the shot harness + baseline review (worker)

Files: new `e2e/shot-card-modal.mjs`, new `e2e/run-shot-card-modal.sh`, `e2e/package.json` and
`e2e/package-lock.json` (add `"@axe-core/playwright": "^4.14.1"` to devDependencies; `npm install`),
new `projects/kanban/docs/ux/card-modal.md`.

`shot-card-modal.mjs` (env `PORT`, `OUT`, `THEME` optional (set by `addInitScript` into
`localStorage["riftpipe-kanban-theme"]`; inert until step 15), `SCENES=card[,board]`):
- Seed through `window.riftpipe.writeFile` (pattern: `shot-card-tags.mjs`):
  - a long card `tk_ux000001` with tags `bug`, `ui` and `ungroomed`, whose description has an h1,
    h2, h3, 6 paragraphs, a list, a table, a blockquote, a `rust` and a `ts` fence (one with a
    120-char line), a 200-char unbroken URL, `![pic](attachments/pic.png)` and a remote image line;
  - an empty card `tk_ux000002`.
  Upload `pic.png` (the encoder from step 7) through `.attach-input`, and add 4 comments through the
  UI (one with code, one 600 chars long).
- Per viewport (1440×900, 768×1024, 390×844): shoot the open modal (`<vp>-open.png`), then scroll
  the dialog by its `clientHeight` into `<vp>-tile-N.png` until the end. Also shoot `<vp>-edit.png`
  (Edit mode), `<vp>-empty.png` (card 2) and `<vp>-images.png` (the image in view). Run axe
  (`new AxeBuilder({ page }).include("dialog.card-modal").withTags(["wcag2a","wcag2aa","wcag21a","wcag21aa","wcag22aa"])`)
  into `axe-<vp>.json`. Write `targets-<vp>.json`: focusable elements in the dialog whose rect is
  under 24×24.
- Keyboard pass (desktop): focus the board title, press Enter, then Tab ×40. Save `kbd-NN.png` and
  `keyboard.json` (tag, class, text and whether a focus indicator is visible for each step), then
  press Esc and record where focus lands.
- `summary.md`: counts of axe violations by impact, small targets, keyboard steps without a visible
  focus, and horizontal overflow inside the dialog.
- `SCENES` including `board` also shoots the board at the three viewports (for step 16).
`run-shot-card-modal.sh`: a copy of `run-card-links.sh` with `PORT=8172` that runs
`OUT=${OUT:-/tmp/riftpipe-ux/card-modal/baseline} node shot-card-modal.mjs`.

Then do REVIEW mode: two passes plus the information-load pass, over the shots and the code. Write
`docs/ux/card-modal.md` § "Baseline" in the review-report format. Light only for now (dark arrives
in Phase E). Keyboard-only: yes. Screen reader and 200 % zoom: "not checked" unless done.

Check: `e2e/run-shot-card-modal.sh` exits 0 and writes the shots, `axe-*.json` and `summary.md`;
the note lists every finding with severity, evidence path and a concrete fix.
Commit: `kanban e2e: card-modal shot + axe harness; UX baseline review of the card pop-up`

### Steps 10, 11, 12 — UX loops 1–3 (worker; one commit each; stop early)

Each loop: take the open findings of severity ≥ 2, highest first, and fix them at the root. Re-run
`run-shot-card-modal.sh` with `OUT=/tmp/riftpipe-ux/card-modal/loop-<n>/after` (the previous loop's
after, or the baseline, is the before). Compare before and after side by side. Append §
"Loop <n>" to `docs/ux/card-modal.md` with: findings fixed (id → change → file:line), the
before/after shot paths, the `summary.md` counts before → after, what regressed, and any new
findings with severity. **Stop** after the loop that leaves no finding of severity ≥ 2 and no
regression. Loop 3 is the cap: anything ≥ 2 still open after it goes into the note as "open, for
the owner", and the loop stops.

Check per loop: `deno test src/`, `deno check src/index.tsx`, and `e2e/run-card-modal.sh`,
`run-card-markdown.sh`, `run-card-images.sh`, `run-card-links.sh` and `run-crud-smoke.sh` exit 0.
The after `summary.md` shows 0 serious or critical axe violations in the dialog and no keyboard step
without a visible focus. If an e2e selector had to change because of a fix, update the e2e in the
same commit and say so in the note.
Commit: `kanban web: card pop-up UX loop <n> — <the main fixes, short>`

---

## Phase E — themes for the whole app

Palette source: unseen's bundled library `/Users/earv1/Documents/git/personal/unseen/main/runner/palettes/seeds.json`
(at `dec96df4d`). It holds 10 palettes `{id, name, kind: light|dark, feel, suits, tokens}` with 13
kebab-case roles (`ground, surface, surface-2, ink, muted, rule, accent, accent-hover, accent-ink,
on-accent, band, band-ink, focus`; labels in `runner/lib/palette/roles.ts`). Its admission pairs are
in `runner/lib/palette/pairs.ts`. Generated palettes beyond the seeds live in unseen's database
(`runner/palettes/store.ts`, Design → Palettes) and `seed-revisions.json`, which is empty. The plan
vendors the seed values (copied, with the attribution comment
`// colours: unseen runner/palettes/seeds.json @ dec96df4d`).

Role → kanban token: `ground→--bg`, `surface→--card`, `surface-2→--panel` and `--code-bg`,
`ink→--text`, `muted→--muted`, `rule→--border`, `accent→--accent`, `accent-hover→--accent-hover`,
`on-accent→--on-accent`, `accent-ink→--link`, `focus→--focus`. `band`/`band-ink` are unused.
`--border-strong` and the status, highlight and project tokens come from the tables in step 14. Every
value below was checked with the WCAG 2 formula on 2026-12-04, and every theme passes every pair in
step 14.

### Step 13 — move every hard-coded colour in `styles.css` to tokens (plan-worker)

Files: `src/styles.css`, `src/projects.ts`, `src/projects.test.ts`, `src/App.tsx`,
`src/ActivityPanel.tsx`.

1. The `:root` block holds exactly these tokens, in today's values:
   `--bg #f4f5f7; --panel #ebecf0; --card #ffffff; --border #dfe1e6; --border-strong #c3c8ce;
   --text #172b4d; --muted #6b778c; --accent #0052cc; --accent-hover #0747a6; --on-accent #ffffff;
   --link #0052cc; --focus #0052cc; --success #0b6b3a; --success-bg #e6f4ea; --warning #7a4d00;
   --warning-bg #fff4e5; --warning-border #f0d9b5; --danger #b3261e; --danger-bg #fdecea;
   --danger-border #f5c6c0; --info #0b57d0; --info-bg #e4ebf9; --tag-text #253858;
   --code-bg #ebecf0; --hl-keyword … --hl-attr (as in step 5); --shadow rgba(9, 30, 66, 0.15);
   --shadow-strong rgba(9, 30, 66, 0.25); --backdrop rgba(9, 30, 66, 0.5); --canvas #ffffff;
   --project-fill-l 42%; --project-text-l 42%; --on-project #ffffff;` (37 tokens), plus any tokens
   that Phase D added (keep them).
2. Replace every literal outside `:root` using this table:
   - `#fff`/`#ffffff`: as a background → `--card`; as text on the accent (`.add-card button`,
     `.add-comment button`) → `--on-accent`; `.project-tag` text → `--on-project`;
     `.sketch-canvas` → `--canvas`.
   - `#f7f8fa` → `--bg`; `#eef1f6` → `--panel`; `#e6e8eb` → `--border`; `#c3c8ce` → `--border-strong`.
   - `#3b4352`, `#1f2328` → `--text`; `#253858` → `--tag-text`; `#5a6069`, `#8a9099` → `--muted`.
   - `#0b6b3a`, `#1e6b34` → `--success`; `#e6f4ea`, `#eaf6ef` → `--success-bg`.
   - `#7a4d00`, `#8a4d00` → `--warning`; `#fff4e5` → `--warning-bg`; `#f0d9b5` → `--warning-border`.
   - `#b3261e`, `#c9372c`, `#b04632`, `#8a1f11` → `--danger`; `#fdecea`, `#fbeceb` → `--danger-bg`;
     `#f5c6c0` → `--danger-border`.
   - `#0b57d0` → `--info`; `#e4ebf9` → `--info-bg`; `#0747a6` → `--accent-hover`.
   - `rgba(9,30,66,0.12|0.15)` → `--shadow`; `rgba(9,30,66,0.25)` and `rgba(0,0,0,0.2)` →
     `--shadow-strong`; `rgba(9,30,66,0.5)` and `rgba(0,0,0,0.25)` → `--backdrop`.
     `var(--card, #fff)` → `var(--card)`.
   - `var(--accent)` used as a text `color` (l.58, 292, 439, 623, 789, 810, 852) → `var(--link)`,
     and the `border`/`border-color` next to it on the same rule (l.59, 438, 624, 790, 811, 852) →
     `var(--link)`. `border-color: var(--accent)` in `:focus` rules (l.269, 362, 421, 572) and
     `outline … var(--accent)` (l.600, 717) → `var(--focus)`. `background: var(--accent)` stays.
     (Line numbers are as of `ae054c1`; find them by selector if they moved.)
3. Project colours: in `projects.ts`, replace `projectColor` with
   `export function projectHue(project: string): number` (same hash, returns `h % 360`). Update
   the test: `projectHue("alpha") === 38`, `projectHue("beta") === 232`. In `App.tsx` (2 places),
   `style={{ background: projectColor(x) }}` → `style={{ "--project-hue": String(projectHue(x)) }}`.
   In `ActivityPanel.tsx`, `style={{ color: projectColor(…) }}` → the same `--project-hue`. CSS:
   `.project-tag { background: hsl(var(--project-hue) 60% var(--project-fill-l)); color: var(--on-project); }`
   and `.event-project { color: hsl(var(--project-hue) 60% var(--project-text-l)); }`.

Check: `grep -nE "#[0-9a-fA-F]{3,8}\b|rgba?\(|hsl\(" src/styles.css` hits only lines inside
`:root { … }` and the two `hsl(var(--project-hue) …)` rules; `grep -rn "projectColor" src` is
empty; `deno test src/`; `deno check src/index.tsx`. Run `e2e/run-shot-card-modal.sh` with
`SCENES=card,board OUT=/tmp/riftpipe-ux/tokens/{before,after}` (before = the commit before this
one) and compare the pairs: the only differences allowed are the merged near-duplicates above
(auth bar, mesh pill, hint greys). `run-crud-smoke.sh`, `run-card-modal.sh` and
`run-multi-board.sh` exit 0.
Commit: `kanban web: every colour is a CSS custom property (design tokens); project chips take a hue token`

### Step 14 — `src/themes.ts`: 7 themes + System, and a WCAG contrast test (plan-worker)

Files: new `src/themes.ts`, new `src/themes.test.ts`, `src/index.tsx`, `src/styles.css`.

1. `src/themes.ts` (pure apart from `installThemes`/`applyTheme`):
   ```ts
   export const TOKENS = ["bg","panel","card","border","border-strong","text","muted","accent","accent-hover","on-accent","link","focus","success","success-bg","warning","warning-bg","warning-border","danger","danger-bg","danger-border","info","info-bg","tag-text","code-bg","hl-keyword","hl-string","hl-number","hl-title","hl-comment","hl-attr","shadow","shadow-strong","backdrop","canvas","project-fill-l","project-text-l","on-project"] as const;
   export type Token = typeof TOKENS[number];
   export type ThemeId = "classic" | "harbour" | "cobalt" | "sea-glass" | "graphite-ice" | "night-brass" | "forest-coral";
   export type ThemeChoice = ThemeId | "system";
   export interface Theme { id: ThemeId; label: string; scheme: "light" | "dark"; tokens: Record<Token, string> }
   export const THEME_KEY = "riftpipe-kanban-theme";
   export const DEFAULT_LIGHT: ThemeId = "classic", DEFAULT_DARK: ThemeId = "graphite-ice";
   export const THEMES: Theme[]; // order: classic, harbour, cobalt, sea-glass, graphite-ice, night-brass, forest-coral
   export function parseThemeChoice(v: string | null): ThemeChoice; // unknown/null → "system"
   export function themeCss(): string;
   export function contrastRatio(a: string, b: string): number; // #rrggbb, WCAG 2 relative luminance
   export function hslHex(h: number, s: number, l: number): string; // s, l in 0..1
   export function contrastChecks(t: Theme): { what: string; fg: string; bg: string; ratio: number; min: number }[];
   export function applyTheme(choice: ThemeChoice, root: HTMLElement): void; // root.dataset.theme = choice
   export function installThemes(doc: Document, storage: Storage): ThemeChoice; // append <style id="theme-tokens">themeCss()</style> to head, apply the saved choice, return it
   ```
   Per-theme values (base roles; `code-bg` = `panel`):

   | id (label) | scheme | bg | card | panel | border | border-strong | text | muted | accent | accent-hover | on-accent | link | focus |
   | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
   | classic (Classic) | light | #f4f5f7 | #ffffff | #ebecf0 | #dfe1e6 | #7b869a | #172b4d | #56637a | #0052cc | #0747a6 | #ffffff | #0052cc | #0052cc |
   | harbour (Harbour) | light | #F2F8FC | #FFFFFF | #E6EEF4 | #D0D9E0 | #7b8895 | #0E2036 | #4E5C6B | #DC600B | #E97729 | #091B31 | #AC430E | #AC430E |
   | cobalt (Cobalt Clinic) | light | #F8FAFD | #FFFFFF | #EDF0F6 | #D7DBE1 | #828892 | #121B29 | #555E6C | #1E59CD | #0A46B9 | #FFFFFF | #1A51BD | #1E59CD |
   | sea-glass (Sea Glass) | light | #F1FAFA | #FFFFFF | #E4F2F2 | #CBDDDE | #728d91 | #00272F | #446066 | #007C59 | #00694A | #FFFFFF | #006B50 | #006B50 |
   | graphite-ice (Graphite & Ice) | dark | #16191B | #1F2225 | #282C30 | #3C4045 | #73767a | #ECEFF1 | #A9AFB4 | #5CD0EA | #88E0F6 | #13161A | #70D5ED | #70D5ED |
   | night-brass (Night & Brass) | dark | #0C1626 | #152133 | #1F2C40 | #323E50 | #6e7784 | #ECEFF2 | #A9B2BE | #E9B452 | #F5CB70 | #0C1626 | #EEC066 | #EEC066 |
   | forest-coral (Forest & Coral) | dark | #091E17 | #102820 | #1A342B | #30453D | #6d7e76 | #E9F1EA | #A7B9AF | #F28979 | #FCA391 | #061A14 | #FA9A87 | #FA9A87 |

   The rest is shared by scheme:

   | token | light | dark |
   | --- | --- | --- |
   | success / success-bg | #0b6b3a / #e6f4ea | #7ee2a8 / #12301f |
   | warning / warning-bg / warning-border | #7a4d00 / #fff4e5 / #f0d9b5 | #f5c97a / #33270f / #5c4718 |
   | danger / danger-bg / danger-border | #b3261e / #fdecea / #f5c6c0 | #ff9b8f / #3a1714 / #6b2a24 |
   | info / info-bg / tag-text | #0b57d0 / #e4ebf9 / #253858 | #8ab4f8 / #1e2a45 / #c9d6f7 |
   | hl-keyword, string, number, title, comment, attr | #cf222e, #0a3069, #0550ae, #6f42c1, #57606a, #953800 | #ff7b72, #a5d6ff, #79c0ff, #d2a8ff, #9aa4ae, #ffa657 |
   | shadow / shadow-strong / backdrop | rgba(9, 30, 66, 0.15) / rgba(9, 30, 66, 0.25) / rgba(9, 30, 66, 0.5) | rgba(0, 0, 0, 0.4) / rgba(0, 0, 0, 0.6) / rgba(0, 0, 0, 0.6) |
   | canvas / on-project / project-fill-l / project-text-l | #ffffff / #ffffff / 30% / 25% | #ffffff / #ffffff / 30% / 75% |

   `themeCss()` outputs `:root, [data-theme="classic"], [data-theme="system"] { color-scheme: light; --bg: …; … }`,
   then one `[data-theme="<id>"] { color-scheme: <scheme>; … }` per other theme, then
   `@media (prefers-color-scheme: dark) { :root:not([data-theme]), [data-theme="system"] { color-scheme: dark; …graphite-ice… } }`.
   `contrastChecks(t)` returns:
   - ≥ 4.5: `text`, `muted`, `link`, `success`, `warning`, `danger` and `info` each on `bg`,
     `card` and `panel`; each of success/warning/danger/info on its own `-bg`; `tag-text` on
     `info-bg`; `on-accent` on `accent` and on `accent-hover`; each `hl-*` on `code-bg`;
     `on-project` on `hslHex(h, .6, fill-l)` for every hue h = 0…359 (the minimum is reported);
     `hslHex(h, .6, text-l)` on `bg`, `card` and `panel` for every h (the minimum).
   - ≥ 3: `focus` and `border-strong` on `bg`, `card` and `panel`; `accent` on `bg`.
2. `src/themes.test.ts`: every theme defines every `TOKENS` entry; every `contrastChecks` entry has
   `ratio >= min` (the failure message names the theme, the pair and the ratio);
   `contrastRatio("#000000", "#ffffff")` ≈ 21 and `contrastRatio("#6b778c", "#f4f5f7")` ≈ 4.15
   (±0.01); `parseThemeChoice("nope") === "system"`; `themeCss()` contains
   `[data-theme="night-brass"]` and `prefers-color-scheme: dark`; the ids are unique.
3. `src/index.tsx`: before `render(…)`, call `installThemes(document, localStorage)`.
4. `src/styles.css`: delete the token declarations from `:root` (they now come from `themeCss()`).
   The colour-literal grep from step 13 then hits only the two `hsl(var(--project-hue) …)` rules.

Check: `deno test src/themes.test.ts` passes (it is the AA gate; it must fail if any value above is
changed to a failing one, so try one by hand, see it fail, and revert); `deno test src/`;
`deno check src/index.tsx`; `deno task build`; `e2e/run-crud-smoke.sh` exits 0 (Classic looks as
before, apart from the AA fixes to muted and border-strong).
Commit: `kanban web: 7 themes (Classic + 6 from unseen's palette library) as token sets, with a WCAG 2.2 AA contrast test over every pair`

### Step 15 — the theme switcher, saved per device (plan-worker)

Files: `src/App.tsx`, `src/styles.css`, new `e2e/themes.mjs`, new `e2e/run-themes.sh`,
`projects/kanban/README.md`, `projects/kanban/docs/planned.md`.

1. `App.tsx`: `const [theme, setThemeSig] = createSignal<ThemeChoice>(parseThemeChoice(localStorage.getItem(THEME_KEY)));`
   and `const setTheme = (c: ThemeChoice) => { setThemeSig(c); localStorage.setItem(THEME_KEY, c); applyTheme(c, document.documentElement); };`.
   As the last child of `<div class="topbar-actions">`, outside every `<Show>`:
   ```tsx
   <select class="theme-select" aria-label="Theme" title="Theme (this device only)"
     onChange={(e) => setTheme(parseThemeChoice(e.currentTarget.value))}>
     <option value="system" selected={theme() === "system"}>Theme: System</option>
     <For each={THEMES}>{(t) => <option value={t.id} selected={theme() === t.id}>{t.label}</option>}</For>
   </select>
   ```
   Style `.theme-select` like `.board-select`.
2. `e2e/themes.mjs`: on a fresh page, `documentElement.dataset.theme` is `"system"` and the body
   background is `rgb(244, 245, 247)`. Select `graphite-ice`: the body background is
   `rgb(22, 25, 27)`. Reload and it is still `graphite-ice`. Open a card and the dialog background
   is `rgb(31, 34, 37)`. Select `system` with `page.emulateMedia({ colorScheme: "dark" })` and the
   body is `rgb(22, 25, 27)`; switch to `"light"` and it is `rgb(244, 245, 247)`. A second fresh
   context is `"system"` (per device). Print `OK themes`. `run-themes.sh`: a copy of
   `run-card-links.sh` with `PORT=8171`.
3. README "Status" and planned.md Status: one line "**Themes**: a topbar switcher (System, Classic
   + 6 palettes from unseen), saved per device, all passing WCAG 2.2 AA contrast (`themes.test.ts`)".

Check: `deno test src/`, `deno check src/index.tsx`; `e2e/run-themes.sh` and `run-crud-smoke.sh`
exit 0.
Commit: `kanban web: a theme switcher in the topbar (System + 7 themes), saved per device`

### Step 16 — UX check of every theme on the card pop-up and the board (worker, `ux` skill)

Run `run-shot-card-modal.sh` with `SCENES=card,board` once per theme (`THEME=<id>`, plus `system`
under dark emulation) at 1440×900 and 390×844, into `/tmp/riftpipe-ux/themes/<id>/before`. Review
each theme for contrast in real use (axe `color-contrast`, focus visibility, `::backdrop`, native
controls under `color-scheme`, code blocks, images on dark grounds, the project chips, status
pills, the sketch canvas on dark themes), Nielsen + WCAG 2.2 AA, with S0–4. Fix severity ≥ 2 at the
root: token values in `themes.ts` (the contrast test must still pass) or shared CSS. Cap: 2 loops,
one commit each. Write the note to `projects/kanban/docs/ux/themes.md` (per theme: findings, fixes,
before/after paths, axe counts).

Check per loop: `deno test src/`; `e2e/run-themes.sh`, `run-card-modal.sh` and
`run-card-markdown.sh` exit 0; 0 serious or critical axe violations on the board and the dialog in
every theme.
Commit: `kanban web: theme UX loop <n> — <the main fixes, short>`

---

## Later: mermaid as a lazy plugin (not implemented)

Mermaid would be `mermaidPlugin` in `markdownPlugins.ts`: `name: "mermaid"`, `fences: ["mermaid"]`.
`renderFence` emits `<div class="md-mermaid" data-md="mermaid"><pre><code>${escapeHtml(code)}</code></pre></div>`,
so the source shows until it renders, and on failure. `hydrate` does
`const { default: mermaid } = await import("mermaid")` (a lazy chunk of about 700 KB that nobody
pays for until a card has a diagram), then
`mermaid.initialize({ startOnLoad: false, securityLevel: "strict", htmlLabels: false })` and
`const { svg } = await mermaid.render(id, code)`. The SVG is **shown as `<img src=blob:image/svg+xml>`**
(an SVG in an img can't run script or fetch anything). It is never put in `innerHTML`, and the blob
is revoked through `ctx.onCleanup`. Then add it to `CARD_PLUGINS` and `"mermaid": "npm:mermaid@^12"`
to `deno.json`. KaTeX math (fence `math`) would follow the same pattern.

## Out of scope

- A WYSIWYG or collaborative in-browser editor, markdown toolbars, live preview while typing (the
  "no homegrown editor" rule). Editing stays the plain textarea, `riftboard edit`/`attach`,
  `$EDITOR`, and the Neovim bridge.
- Comment editing; card-to-card links in markdown; links to non-image attachments; a board-wide
  `attachments/` dir; SVG inline; data: images.
- Mermaid and KaTeX (above); task-list checkboxes; table cell alignment (styles are stripped).
- Vote features (removed in `2e8a4e2`).
- Theme sync across devices; per-board themes; user-made palettes; importing unseen's database
  palettes at runtime.
- Board-level UX beyond the theme check in step 16.
