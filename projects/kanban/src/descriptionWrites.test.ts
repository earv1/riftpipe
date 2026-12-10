import assert from "node:assert/strict";
import { descriptionWrites } from "./descriptionWrites.ts";

Deno.test("descriptionWrites rejects a stale read started during a write even after it drains", async () => {
  let stored = "- [ ] three";
  let reloaded: string | undefined;
  const writes = descriptionWrites(() => {
    if (writes.canApplyRead()()) reloaded = stored;
  });
  const started = Promise.withResolvers<void>();
  const finish = Promise.withResolvers<void>();
  const ticking = writes.run(async () => {
    started.resolve();
    await finish.promise;
    stored = "- [x] three";
  });
  await started.promise;

  // The card detail already read card.md, but is still loading comments or attachments.
  const canApply = writes.canApplyRead();
  const stale = stored;
  finish.resolve();
  await ticking;
  if (canApply()) reloaded = stale;
  assert.equal(reloaded, "- [x] three");
});

Deno.test("descriptionWrites rejects a read that started before a write was queued", async () => {
  const writes = descriptionWrites(() => {});
  const canApply = writes.canApplyRead();
  assert.equal(canApply(), true);
  const write = writes.run(() => Promise.resolve());
  assert.equal(canApply(), false);
  await write;
  assert.equal(canApply(), false);
  assert.equal(writes.canApplyRead()(), true);
});

Deno.test("descriptionWrites runs both quick ticks in order and reloads once they drain", async () => {
  const steps: string[] = [];
  const writes = descriptionWrites(() => steps.push("reload"));
  const finish = Promise.withResolvers<void>();
  const first = writes.run(async () => {
    steps.push("first");
    await finish.promise;
    throw new Error("first failed");
  });
  const second = writes.run(() => Promise.resolve(steps.push("second")));
  await Promise.resolve();
  assert.deepEqual(steps, ["first"]);
  finish.resolve();
  await assert.rejects(first, /first failed/);
  await second;
  assert.deepEqual(steps, ["first", "second", "reload"]);
});
