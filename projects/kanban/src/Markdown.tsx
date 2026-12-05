import { createEffect, createMemo, onCleanup } from "solid-js";
import { createRenderer, type HydrateContext, type MarkdownPlugin } from "./markdown.ts";
import { readAttachment, watch } from "./api.ts";
import { attachmentImagePlugin, codePlugin } from "./markdownPlugins.ts";
import { sanitizeMarkdownHtml } from "./sanitize.ts";

export const CARD_PLUGINS: MarkdownPlugin[] = [attachmentImagePlugin({ read: readAttachment, watch }), codePlugin];
const render = createRenderer(CARD_PLUGINS);

export function Markdown(props: { text: string; project: string; cardId: string; class?: string }) {
  let el!: HTMLDivElement;
  const text = createMemo(() => props.text); // a refresh with the same text doesn't re-render
  createEffect(() => {
    const src = text();
    const project = props.project;
    const cardId = props.cardId;
    el.innerHTML = sanitizeMarkdownHtml(render(src));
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
    onCleanup(() => {
      ac.abort();
      for (const f of cleanups.splice(0)) f();
    });
  });
  return <div ref={el} class={props.class ? `markdown ${props.class}` : "markdown"} />;
}
