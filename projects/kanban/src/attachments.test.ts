import assert from "node:assert/strict";
import {
  appendImageLink,
  attachmentImageName,
  attachmentTooLarge,
  isInlineImageName,
  isTiledImage,
  MAX_ATTACHMENT_BYTES,
  MAX_INLINE_IMAGE_BYTES,
  MAX_WHOLE_FILE_BYTES,
  mimeOf,
  notSyncedNote,
} from "./attachments.ts";

Deno.test("attachment size limits: whole files ≤ 15 MiB, tiled PNGs ≤ 64 MiB", () => {
  assert.equal(attachmentTooLarge("a.pdf", MAX_WHOLE_FILE_BYTES), null);
  assert.match(attachmentTooLarge("a.pdf", MAX_WHOLE_FILE_BYTES + 1) ?? "", /other than PNG/);
  assert.equal(attachmentTooLarge("big.PNG", MAX_WHOLE_FILE_BYTES * 2), null);
  assert.match(attachmentTooLarge("big.png", MAX_ATTACHMENT_BYTES + 1) ?? "", /limited to 64 MB/);
  assert.ok(isTiledImage("x.Png") && !isTiledImage("x.jpg"));
  assert.match(notSyncedNote("p.png"), /not synced/);
});

Deno.test("attachmentImageName accepts safe inline images and rejects unsafe or non-inline srcs", () => {
  assert.equal(attachmentImageName("attachments/pic.png"), "pic.png");
  assert.equal(attachmentImageName("./attachments/pic.png"), "pic.png");
  assert.equal(attachmentImageName("attachments/PIC.PNG"), "PIC.PNG");

  for (const bad of [
    "attachments/a%2Fb.png",
    "attachments/../x.png",
    "/attachments/x.png",
    "attachments/x.svg",
    "attachments/my pic.png",
    "attachments/.hidden.png",
    "https://h/attachments/x.png",
    "pic.png",
    "attachments/x.png/y",
    "attachments/%E0%A4%A.png",
  ]) {
    assert.equal(attachmentImageName(bad), null, `expected null for ${bad}`);
  }
});

Deno.test("appendImageLink appends as last paragraph once and is idempotent", () => {
  assert.equal(appendImageLink("", "a.png"), "![a.png](attachments/a.png)\n");
  const once = appendImageLink("Hi\n\n", "a.png");
  assert.equal(once, "Hi\n\n![a.png](attachments/a.png)\n");
  assert.equal(appendImageLink(once, "a.png"), once);
});

Deno.test("mimeOf and inline image constants", () => {
  assert.equal(mimeOf("x.JPG"), "image/jpeg");
  assert.equal(mimeOf("x.bin"), "application/octet-stream");
  assert.ok(isInlineImageName("a.webp") && !isInlineImageName("a.svg"));
  assert.equal(MAX_INLINE_IMAGE_BYTES, 16 * 1024 * 1024);
});
