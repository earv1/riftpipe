// Where a card add's time goes (tk_4d7772ed): the app records User Timing measures on the add
// path, the board reload and the file API (src/perfTrace.ts) once a page turns them on; this
// turns them on and reads the ones in a time window back from a page, summed by name.

/** Turn the app's measures on, and record long tasks, in every page of `context` (call before
 *  its pages load). */
export async function tracePerf(context) {
  await context.addInitScript(() => {
    globalThis.__riftpipePerf = true;
    globalThis.__longTasks = [];
    try {
      new PerformanceObserver((l) => {
        for (const e of l.getEntries()) globalThis.__longTasks.push([e.startTime, e.duration]);
      }).observe({ type: "longtask", buffered: true });
    } catch { /* no long-task timing */ }
  });
}

/** The page's `performance.now()` — the start of a window for {@link phaseSummary}. */
export const pageNow = (pg) => pg.evaluate(() => performance.now());

/** `name n=<count> sum=<ms> max=<ms>` per measure name started in [since, now], plus long tasks. */
export async function phaseSummary(pg, since) {
  return await pg.evaluate((since) => {
    const by = new Map();
    const add = (name, d) => {
      const s = by.get(name) ?? { n: 0, sum: 0, max: 0 };
      s.n++;
      s.sum += d;
      s.max = Math.max(s.max, d);
      by.set(name, s);
    };
    for (const m of performance.getEntriesByType("measure")) if (m.startTime >= since) add(m.name, m.duration);
    for (const [start, d] of globalThis.__longTasks ?? []) if (start >= since) add("longtask", d);
    const order = (n) => ["add:", "refresh:", "fs:", "longtask"].findIndex((p) => n.startsWith(p));
    return [...by.entries()]
      .sort((a, b) => order(a[0]) - order(b[0]) || a[0].localeCompare(b[0]))
      .map(([n, s]) => `${n} n=${s.n} sum=${Math.round(s.sum)} max=${Math.round(s.max)}`)
      .join(" · ");
  }, since).catch((e) => `(no timings: ${e.message})`);
}
