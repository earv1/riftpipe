import { createEffect, createMemo, onCleanup } from "solid-js";
import { render as mount } from "solid-js/web";
import { CARD_ID_RE, createRenderer, type HydrateContext, type MarkdownPlugin, sourceCaret } from "./markdown.ts";
import { readAttachment, watch } from "./api.ts";
import { createAttachmentImages } from "./attachmentImages.ts";
import { attachmentImagePlugin, codePlugin } from "./markdownPlugins.ts";
import { sanitizeMarkdownHtml } from "./sanitize.ts";
import { subtaskProgress } from "./subtasks.ts";
import { SubtaskProgressBar } from "./SubtaskProgress.tsx";

export const CARD_PLUGINS: MarkdownPlugin[] = [attachmentImagePlugin, codePlugin];
const render = createRenderer(CARD_PLUGINS);
const renderWithLines = createRenderer(CARD_PLUGINS, { sourceLines: true });

/** A task item's text, for its checkbox's name: the item without its nested lists. */
function taskText(box: HTMLInputElement): string {
  const li = box.closest("li");
  if (!li) return "";
  const copy = li.cloneNode(true) as HTMLElement;
  for (const nested of copy.querySelectorAll("ul, ol")) nested.remove();
  return (copy.textContent ?? "").trim();
}

/** The text position under a viewport point, where the browser can tell. */
function caretAt(x: number, y: number): { node: Node; offset: number } | null {
  const doc = document as Document & {
    caretPositionFromPoint?(x: number, y: number): { offsetNode: Node; offset: number } | null;
  };
  const pos = doc.caretPositionFromPoint?.(x, y);
  if (pos) return { node: pos.offsetNode, offset: pos.offset };
  const range = document.caretRangeFromPoint?.(x, y);
  return range ? { node: range.startContainer, offset: range.startOffset } : null;
}

/** Where in `src` a click in its rendered `view` (a `description` Markdown) points: near the
 *  clicked text in the clicked block's source, else the end of `src`. */
export function caretFromClick(e: MouseEvent, view: HTMLElement, src: string): number {
  const pos = caretAt(e.clientX, e.clientY);
  if (!pos || !view.contains(pos.node)) return src.length;
  const at = pos.node instanceof Element ? pos.node : pos.node.parentElement;
  const block = at?.closest<HTMLElement>("[data-line]");
  if (!block || !view.contains(block)) return src.length;
  const text = pos.node instanceof Text ? pos.node.data : "";
  return sourceCaret(src, Number(block.dataset.line), text.slice(0, pos.offset), text.slice(pos.offset));
}

/** Links in a card's text: where its board's cards and code live. */
export interface CardLinks {
  /** The board's GitHub repo (`owner/name`), or null: PRs and commits link to it. */
  repo: string | null;
  /** The URL of card `id` on this board, opened in this tab (a link's href). */
  cardHref(id: string): string;
  /** Open card `id` on this board, in place (a plain click on its link). */
  openCard(id: string): void;
}

export function Markdown(props: {
  text: string;
  project: string;
  cardId: string;
  class?: string;
  /** Given, card ids open their card; without it they stay inert. */
  links?: CardLinks;
  /** The description's view: blocks carry `data-line`, the Subtasks heading shows progress. */
  description?: boolean;
  /** Given (to a writer), task checkboxes are enabled and a tick or untick calls this with the
   *  item's index among the text's task items. */
  onToggleTask?: (index: number, done: boolean) => void;
}) {
  let el!: HTMLDivElement;
  const images = createAttachmentImages({ read: readAttachment, watch });
  onCleanup(images.dispose);
  const text = createMemo(() => props.text); // a refresh with the same text doesn't re-render
  // Auth refreshes can re-evaluate the handler without changing whether tasks are editable.
  const tasksEnabled = createMemo(() => props.onToggleTask !== undefined);
  createEffect(() => {
    const src = text();
    const project = props.project;
    const cardId = props.cardId;
    const links = props.links;
    // Rebuilding the HTML (after a tick, say) drops the focus: a keyboard user's focused box is
    // focused again, by its index among the task items.
    const active = document.activeElement;
    const focusedTask = active instanceof HTMLInputElement && active.classList.contains("md-task-box") && el.contains(active)
      ? active.dataset.task
      : undefined;
    // Keep the fragment in this document: adopting an image into a template's inert document clears currentSrc.
    const range = document.createRange();
    range.selectNodeContents(el);
    const html = sanitizeMarkdownHtml((props.description ? renderWithLines : render)(src, { repo: links?.repo ?? null }));
    const fragment = range.createContextualFragment(html);
    images.reconcile(fragment, project, cardId);
    el.replaceChildren(fragment);
    // A card link's href is set here, after the sanitiser (which keeps only http(s)/mailto hrefs):
    // the app's own URL for a well-formed id.
    for (const a of el.querySelectorAll<HTMLAnchorElement>("a.md-card-link")) {
      const id = a.dataset.card ?? "";
      if (links && CARD_ID_RE.test(id)) a.href = links.cardHref(id);
      else a.classList.replace("md-card-link", "md-link-inert");
    }
    const ac = new AbortController();
    const cleanups: (() => void)[] = [];
    const ctx: HydrateContext = {
      project,
      cardId,
      signal: ac.signal,
      onCleanup: (f) => (ac.signal.aborted ? f() : void cleanups.push(f)),
    };
    for (const p of CARD_PLUGINS) {
      if (!p.hydrate) continue;
      for (const node of el.querySelectorAll<HTMLElement>(`[data-md="${p.name}"]`)) {
        void Promise.resolve(p.hydrate(node, ctx)).catch((e) => console.warn(`markdown plugin ${p.name}:`, e));
      }
    }
    // Set here because the sanitiser keeps no aria attributes.
    for (const box of el.querySelectorAll<HTMLInputElement>("input.md-task-box")) {
      box.setAttribute("aria-label", taskText(box));
      box.disabled = !tasksEnabled();
      if (box.dataset.task === focusedTask) box.focus({ preventScroll: true });
    }
    const heading = props.description ? el.querySelector<HTMLElement>(".md-subtasks-heading") : null;
    const progress = subtaskProgress(src);
    if (heading && progress.total > 0) {
      const slot = document.createElement("span");
      slot.className = "md-subtasks-progress";
      heading.append(" ", slot);
      cleanups.push(mount(() => <SubtaskProgressBar progress={progress} />, slot));
    }
    onCleanup(() => {
      ac.abort();
      for (const f of cleanups.splice(0)) f();
    });
  });
  /** A plain click on a card link opens the card in place; a modified one (new tab) is the
   *  browser's. */
  const onClick = (e: MouseEvent) => {
    const a = (e.target as Element).closest?.<HTMLAnchorElement>("a.md-card-link");
    const id = a?.dataset.card ?? "";
    if (!a || !props.links || !CARD_ID_RE.test(id)) return;
    if (e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    props.links.openCard(id);
  };
  const onChange = (e: Event) => {
    const box = e.target;
    if (!(box instanceof HTMLInputElement) || !box.classList.contains("md-task-box")) return;
    const index = Number(box.dataset.task);
    if (!props.onToggleTask || !Number.isInteger(index)) return;
    props.onToggleTask(index, box.checked);
  };
  return <div ref={el} class={props.class ? `markdown ${props.class}` : "markdown"} onChange={onChange} onClick={onClick} />;
}
