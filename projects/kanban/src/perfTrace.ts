// User Timing measures (`performance.measure`) on the card add path, the board reload and the file
// API, so an e2e can read where an add's time goes (tk_4d7772ed; e2e/addTiming.mjs). Off unless
// the page sets `globalThis.__riftpipePerf = true` before the app loads: measures pile up in the
// performance timeline, and a tab stays open for days.

/** Whether measures are recorded (see the header). */
export const perfTraceOn = (): boolean => (globalThis as { __riftpipePerf?: boolean }).__riftpipePerf === true;

/** Record a measure `name` from `start` (a `performance.now()`) to now, when tracing is on. */
export function measureSince(name: string, start: number): void {
  if (perfTraceOn()) performance.measure(name, { start, end: performance.now() });
}

/** Run `f`, recording a measure `name` over it (also when it throws), when tracing is on. */
export async function measured<T>(name: string, f: () => Promise<T>): Promise<T> {
  if (!perfTraceOn()) return await f();
  const start = performance.now();
  try {
    return await f();
  } finally {
    measureSince(name, start);
  }
}

/** Board-open milestones, collected only when a browser diagnostic installs the observer. */
export function traceBoardOpen(phase: string): void {
  (globalThis as { riftpipeBoardOpenTrace?: (phase: string) => void }).riftpipeBoardOpenTrace?.(phase);
}
