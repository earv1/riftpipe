import assert from "node:assert/strict";
import { createAttachmentImages } from "./attachmentImages.ts";

function image(alt: string) {
  const loaded = Promise.withResolvers<string>();
  let src = "";
  return {
    alt,
    dataset: { attachment: "a.png" },
    get src() { return src; },
    set src(url: string) { src = url; loaded.resolve(url); },
    loaded: loaded.promise,
    classList: { toggle: () => {} },
    removeAttribute: () => {},
    reused: undefined as HTMLImageElement | undefined,
    replaceWith(img: HTMLImageElement) { this.reused = img; },
  };
}

const fragment = (...nodes: ReturnType<typeof image>[]) => ({
  querySelectorAll: () => nodes,
}) as unknown as DocumentFragment;

Deno.test("createAttachmentImages reuses nodes and the archived blob until the last reference is removed", async () => {
  const reads: string[] = [];
  let unwatched = 0;
  let onChange: ((path: string) => void) | undefined;
  const attachments = createAttachmentImages({
    read: (_project, path) => {
      reads.push(path);
      return Promise.resolve(path.startsWith("archive/") ? new Uint8Array([137, 80, 78, 71]) : null);
    },
    watch: (cb) => {
      onChange = cb;
      return () => { unwatched++; };
    },
  });
  const reconcile = (...nodes: ReturnType<typeof image>[]) => attachments.reconcile(fragment(...nodes), "p", "tk_00000001");
  try {
    const first = image("first");
    const second = image("second");
    reconcile(first, second);
    const url = await first.loaded;
    assert.deepEqual(reads, ["tickets/tk_00000001/attachments/a.png", "archive/tk_00000001/attachments/a.png"]);
    assert.ok(url.startsWith("blob:"));
    assert.equal(await second.loaded, url);

    const placeholder = image("updated alt");
    reconcile(placeholder);
    assert.equal(placeholder.reused, first);
    assert.equal(first.alt, "updated alt");
    assert.equal(first.src, url);
    assert.equal(reads.length, 2);
    assert.equal(unwatched, 0);
    assert.equal((await fetch(url)).ok, true);

    // A file-change notification may carry the same bytes, not an image replacement.
    assert(onChange);
    onChange("archive/tk_00000001/attachments/a.png");
    assert.equal((await fetch(url)).ok, true);
    assert.equal(first.src, url);
    assert.equal(reads.length, 4);

    reconcile();
    assert.equal(unwatched, 1);
    await assert.rejects(() => fetch(url));
  } finally {
    attachments.dispose();
  }
});
