// Pure attachment rules (no I/O, no wasm): what can be attached and synced.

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
