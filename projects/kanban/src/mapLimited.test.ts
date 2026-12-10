import assert from "node:assert/strict";
import { mapLimited } from "./mapLimited.ts";

Deno.test("mapLimited — results in input order, at most `limit` at once", async () => {
  let running = 0;
  let most = 0;
  const out = await mapLimited([5, 1, 4, 2, 3], 2, async (n) => {
    running++;
    most = Math.max(most, running);
    await new Promise((r) => setTimeout(r, n));
    running--;
    return n * 10;
  });
  assert.deepEqual(out, [50, 10, 40, 20, 30]);
  assert.equal(most, 2);
});

Deno.test("mapLimited — an empty list, and a rejection propagates", async () => {
  assert.deepEqual(await mapLimited([], 4, async (n: number) => n), []);
  await assert.rejects(mapLimited([1, 2], 4, async (n) => {
    if (n === 2) throw new Error("boom");
    return n;
  }), /boom/);
});
