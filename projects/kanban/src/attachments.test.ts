import assert from "node:assert/strict";
import { attachmentTooLarge, isTiledImage, MAX_ATTACHMENT_BYTES, MAX_WHOLE_FILE_BYTES, notSyncedNote } from "./attachments.ts";

Deno.test("attachment size limits: whole files ≤ 15 MiB, tiled PNGs ≤ 64 MiB", () => {
  assert.equal(attachmentTooLarge("a.pdf", MAX_WHOLE_FILE_BYTES), null);
  assert.match(attachmentTooLarge("a.pdf", MAX_WHOLE_FILE_BYTES + 1) ?? "", /other than PNG/);
  assert.equal(attachmentTooLarge("big.PNG", MAX_WHOLE_FILE_BYTES * 2), null);
  assert.match(attachmentTooLarge("big.png", MAX_ATTACHMENT_BYTES + 1) ?? "", /limited to 64 MB/);
  assert.ok(isTiledImage("x.Png") && !isTiledImage("x.jpg"));
  assert.match(notSyncedNote("p.png"), /not synced/);
});
