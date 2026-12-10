import { isInlineImageName, MAX_INLINE_IMAGE_BYTES, mimeOf } from "./attachments.ts";
import { sanitizeFileName } from "./boardFormat.ts";
import { ARCHIVE_DIR } from "./archive.ts";

interface AttachmentImageDeps {
  read(project: string, path: string): Promise<Uint8Array | null>;
  watch(cb: (path: string) => void): () => void;
}

function trackAttachmentImage(deps: AttachmentImageDeps, project: string, cardId: string, name: string) {
  const path = `tickets/${cardId}/attachments/${name}`;
  const archivedPath = `${ARCHIVE_DIR}/${cardId}/attachments/${name}`;
  let bytes: Uint8Array | null = null;
  let url: string | null = null;
  let missing: string | null = null;
  let seq = 0;

  function show(img: HTMLImageElement) {
    if (url) img.src = url;
    else img.removeAttribute("src");
    img.classList.toggle("md-img-missing", missing !== null);
    if (missing !== null) img.title = `${name}: ${missing}`;
    else img.removeAttribute("title");
  }

  const entry = {
    images: [] as HTMLImageElement[],
    show,
    dispose() {
      seq++;
      off();
      if (url) URL.revokeObjectURL(url);
    },
  };
  async function load() {
    const n = ++seq;
    const next = (await deps.read(project, path)) ?? (await deps.read(project, archivedPath));
    if (n !== seq) return;
    const previous = bytes;
    if (next && previous && next.length === previous.length && next.every((byte, i) => byte === previous[i])) return;
    missing = !next ? "not attached to this card"
      : next.length > MAX_INLINE_IMAGE_BYTES ? "too large to show inline (see Attachments)"
      : null;
    bytes = missing ? null : next;
    const old = url;
    url = bytes ? URL.createObjectURL(new Blob([new Uint8Array(bytes)], { type: mimeOf(name) })) : null;
    for (const img of entry.images) show(img);
    if (old) URL.revokeObjectURL(old);
  }
  const reload = () => void load().catch((error) => console.warn("markdown attachment:", error));
  const off = deps.watch((p) => {
    if (p === path || p === archivedPath) reload();
  });
  reload();
  return entry;
}

/** One URL per filename in this Markdown view. Move the decoded nodes into the next render
 *  rather than making the browser decode unchanged attachments again. */
export function createAttachmentImages(deps: AttachmentImageDeps) {
  const entries = new Map<string, ReturnType<typeof trackAttachmentImage>>();
  let scope: { project: string; cardId: string } | undefined;

  function dispose() {
    for (const entry of entries.values()) entry.dispose();
    entries.clear();
  }

  function reconcile(fragment: DocumentFragment, project: string, cardId: string) {
    if (!scope || scope.project !== project || scope.cardId !== cardId) {
      dispose();
      scope = { project, cardId };
    }
    const used = new Map<string, HTMLImageElement[]>();
    for (const placeholder of fragment.querySelectorAll<HTMLImageElement>('img[data-md="attachment"]')) {
      const name = placeholder.dataset.attachment ?? "";
      // Only a sanitised inline-image name may become a path under attachments/.
      if (name !== sanitizeFileName(name) || !isInlineImageName(name)) continue;
      let entry = entries.get(name);
      if (!entry) {
        entry = trackAttachmentImage(deps, project, cardId, name);
        entries.set(name, entry);
      }
      let images = used.get(name);
      if (!images) used.set(name, images = []);
      const existing = entry.images[images.length];
      if (existing) {
        existing.alt = placeholder.alt;
        placeholder.replaceWith(existing);
        images.push(existing);
      } else {
        entry.show(placeholder);
        images.push(placeholder);
      }
    }
    for (const [name, entry] of entries) {
      const images = used.get(name);
      if (images) entry.images = images;
      else {
        entry.dispose();
        entries.delete(name);
      }
    }
  }

  return { reconcile, dispose };
}
