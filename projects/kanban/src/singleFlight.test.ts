import assert from "node:assert/strict";
import { singleFlight } from "./singleFlight.ts";

// A run the test finishes by hand: `runs` holds each started run's finisher.
function harness() {
  const runs: ((again: boolean) => void)[] = [];
  const call = singleFlight(() => new Promise<boolean>((resolve) => runs.push(resolve)));
  return { runs, call };
}
const settle = () => new Promise((r) => setTimeout(r, 0));

Deno.test("singleFlight — calls during a run ask for one more run, not one each", async () => {
  const { runs, call } = harness();
  const first = call();
  const during = [call(), call(), call()];
  await settle();
  assert.equal(runs.length, 1, "one run at a time");
  runs[0](false);
  await first;
  await settle();
  assert.equal(runs.length, 2, "the calls made during the run share one more run");
  let resolved = false;
  void Promise.all(during).then(() => (resolved = true));
  await settle();
  assert.equal(resolved, false, "a call made during a run waits for the run after it");
  runs[1](false);
  await Promise.all(during);
  await settle();
  assert.equal(runs.length, 2, "nothing left to run");
});

Deno.test("singleFlight — a run that finishes completes its callers even when newer calls came in", async () => {
  const { runs, call } = harness();
  let firstDone = false;
  void call().then(() => (firstDone = true));
  void call();
  runs[0](false);
  await settle();
  assert.equal(firstDone, true, "the first caller doesn't wait for the newer run");
  assert.equal(runs.length, 2);
  runs[1](false);
});

Deno.test("singleFlight — a run that says it was stale runs again before its callers resolve", async () => {
  const { runs, call } = harness();
  let done = false;
  void call().then(() => (done = true));
  runs[0](true);
  await settle();
  assert.equal(runs.length, 2, "ran again");
  assert.equal(done, false, "the caller waits for the rerun");
  runs[1](false);
  await settle();
  assert.equal(done, true);
});

Deno.test("singleFlight — a run that throws doesn't wedge the next call", async () => {
  let n = 0;
  const call = singleFlight(() => (++n === 1 ? Promise.reject(new Error("boom")) : Promise.resolve(false)));
  await call();
  await call();
  assert.equal(n, 2);
});
