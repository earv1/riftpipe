// Pure attachment rules (no I/O, no wasm): what can be attached and synced.

import { sanitizeFileName } from "./boardFormat.ts";

/** Largest attachment accepted at all. */
export const MAX_ATTACHMENT_BYTES = 64 * 1024 * 1024;
/** Largest non-PNG attachment that can reach peers: it syncs as ONE whole-file message, and the
 *  mesh drops a message beyond ~15 MiB. (A `.png` travels as ~1 MiB tile patches.) */
export const MAX_WHOLE_FILE_BYTES = 15 * 1024 * 1024;

/** Whether `name` tile-merges (and so may be big) rather than syncing as one whole file. */
export function isTiledImage(name: string): boolean {
  return /\.png$/i.test(name);
}

/** Why an attachment named `name` of `size` bytes can't be added, or `null` if it can. */
export function attachmentTooLarge(name: string, size: number): string | null {
  const mb = (n: number) => `${Math.round(n / (1024 * 1024))} MB`;
  if (size > MAX_ATTACHMENT_BYTES) return `${name} is ${mb(size)} — attachments are limited to ${mb(MAX_ATTACHMENT_BYTES)}`;
  if (!isTiledImage(name) && size > MAX_WHOLE_FILE_BYTES) {
    return `${name} is ${mb(size)} — files other than PNG must be ≤ ${mb(MAX_WHOLE_FILE_BYTES)} to sync`;
  }
  return null;
}

/** The note shown when an attachment was stored but won't sync (an undecodable `.png`). */
export function notSyncedNote(name: string): string {
  return `${name} is not a decodable PNG (≤ 16384 px a side, ≤ 16.7 MP, not animated) — kept on this device, not synced`;
}

/** Attachment types the card view shows inline (no SVG: it can carry script). */
export const INLINE_IMAGE_RE = /\.(png|jpe?g|gif|webp)$/i;

export function isInlineImageName(name: string): boolean {
  return INLINE_IMAGE_RE.test(name);
}

/** Largest attachment shown inline in card markdown; bigger ones show as their alt text. */
export const MAX_INLINE_IMAGE_BYTES = 16 * 1024 * 1024;

/** The MIME type a blob of attachment `name` gets (copy of CardDetail's mimeOf). */
export function mimeOf(name: string): string {
  const ext = name.slice(name.lastIndexOf(".") + 1).toLowerCase();
  const types: Record<string, string> = {
    png: "image/png",
    jpg: "image/jpeg",
    jpeg: "image/jpeg",
    gif: "image/gif",
    webp: "image/webp",
  };
  return types[ext] ?? "application/octet-stream";
}

/** Markdown that shows attachment `name` inline. */
export function imageMarkdown(name: string): string {
  return `![${name}](attachments/${name})`;
}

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
  try {
    n = decodeURIComponent(m[1]);
  } catch {
    return null;
  }
  return n === sanitizeFileName(n) && isInlineImageName(n) ? n : null;
}
