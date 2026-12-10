/** Serialize typed edits and checkbox ticks. A detail read can seed the editable description
 *  only if no write straddled it: even a write that drains before the read returns may have
 *  let that read pick up old text. Reload once when the queue drains. */
export function descriptionWrites(onIdle: () => void) {
  let queued = 0;
  let generation = 0;
  let chain: Promise<unknown> = Promise.resolve();
  return {
    run<T>(write: () => Promise<T>): Promise<T> {
      queued++;
      generation++;
      const run = chain.then(write);
      chain = run.catch(() => {});
      return run.finally(() => {
        if (--queued === 0) onIdle();
      });
    },
    canApplyRead(): () => boolean {
      const startedIdle = queued === 0;
      const before = generation;
      return () => startedIdle && generation === before;
    },
  };
}
