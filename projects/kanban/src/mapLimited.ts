// `f` over a list with a cap on how many run at once (tk_4d7772ed): a board reload reads every
// card's files, and each OPFS read is a few IPC round trips. Read one after another, a reload of N
// cards takes N round-trip waits, which under CPU load are 100–1000 ms each; overlapped, the waits
// mostly run together.

/** `f` of each item, at most `limit` running at once; the results in `items`' order. */
export async function mapLimited<T, R>(items: readonly T[], limit: number, f: (item: T) => Promise<R>): Promise<R[]> {
  const out = new Array<R>(items.length);
  let next = 0;
  const worker = async () => {
    while (next < items.length) {
      const i = next++;
      out[i] = await f(items[i]);
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, worker));
  return out;
}
