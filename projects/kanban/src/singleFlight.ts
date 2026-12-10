// One run at a time, for the board reload (App.tsx's `refresh`, tk_4d7772ed): a call while a run
// is going asks for ONE more run after it, however many calls come in meanwhile, and every call's
// promise resolves once a run that started after the call has finished.

/** `run` one at a time. `run` resolves `true` to ask to be run again (its result was stale). */
export function singleFlight(run: () => Promise<boolean>): () => Promise<void> {
  let running: Promise<void> | null = null;
  let queued: Promise<void> | null = null;
  const call = (): Promise<void> => {
    if (running) {
      return (queued ??= running.then(() => {
        queued = null;
        return call();
      }));
    }
    running = run().then(
      (again) => {
        running = null;
        if (again) return call();
      },
      () => {
        running = null;
      },
    );
    return running;
  };
  return call;
}
