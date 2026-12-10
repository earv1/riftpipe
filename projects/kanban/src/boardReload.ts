// The board reload (App.tsx, tk_76692241): after a change it rereads only the files of the cards
// that changed, patching the board the last reload read; a full reload stays for whatever a patch
// can't do (`BoardReloadSource.patch` says when). Under CPU load a full reload costs ~1.5 s for a
// dozen cards (each OPFS read can take 100+ ms), and every change from this tab, a sibling tab or a
// peer paid it.
//
// One reload runs at a time (`singleFlight`, tk_4d7772ed): changes that land while one runs queue
// ONE more, which patches every path they named. A finished reload always paints unless the scope
// changed while it read: when a newer change discarded the running reload unpainted, under load
// with changes arriving faster than a reload took, an added card didn't show in 60 s. A reload's
// reads all start after the changes it covers landed, so the board it paints holds them, and
// anything newer is the queued reload's.
// Full instead of a patch: the first load, a `full()` call (opening a board, a view change, after a
// user action), a scope change (another live board or view) since the last load, a failed reload.
import { measureSince } from "./perfTrace.ts";
import { singleFlight } from "./singleFlight.ts";

export interface BoardReloadSource<S extends readonly unknown[], T> {
  /** What a reload is for (the live board, the view), compared element by element with `===`;
   *  null while there's nothing to load. A reload whose scope changed while it read isn't
   *  painted, and a board loaded for one scope is never patched for another. */
  scope(): S | null;
  /** Read the whole board for `scope`. */
  load(scope: S): Promise<T>;
  /** `loaded` (read for `scope`) with the files at `paths` (changed since it was read) read
   *  again, or null when a patch can't cover them (then `load` runs). `paths` may be empty. */
  patch(scope: S, loaded: T, paths: string[]): Promise<T | null>;
  /** Show a board a reload read for `scope`, which is still current. */
  paint(scope: S, loaded: T): Promise<void>;
  /** A reload threw (in `load`, `patch` or `paint`); the next one is a full reload. */
  failed(e: unknown): void;
}

export interface BoardReload {
  /** Reload the whole board. Resolves once a reload that started after the call has finished. */
  full(): Promise<void>;
  /** File `path` of the board changed: reread it (with any others changed meanwhile). Resolves
   *  like `full`. */
  changed(path: string): Promise<void>;
  /** Reloads run so far (each pass, painted or not; e2e use). */
  passes(): number;
}

const sameScope = (a: readonly unknown[], b: readonly unknown[]) =>
  a.length === b.length && a.every((x, i) => x === b[i]);

export function boardReload<S extends readonly unknown[], T>(src: BoardReloadSource<S, T>): BoardReload {
  /** Paths changed since the running reload started (the next one rereads them). */
  let changedPaths = new Set<string>();
  let fullWanted = false;
  /** The last painted reload's board and the scope it was read for; null when it can't be
   *  patched (none yet, or a reload is running or failed since). */
  let last: { scope: S; loaded: T } | null = null;
  let passes = 0;

  /** One reload; `true` when it didn't paint because the scope changed while it read. */
  const pass = async (): Promise<boolean> => {
    const scope = src.scope();
    if (scope === null) return false;
    passes++;
    const paths = [...changedPaths];
    changedPaths = new Set();
    const base = !fullWanted && last !== null && sameScope(last.scope, scope) ? last.loaded : null;
    fullWanted = false;
    last = null;
    const t0 = performance.now();
    try {
      const patched = base === null ? null : await src.patch(scope, base, paths);
      const loaded = patched ?? (await src.load(scope));
      const now = src.scope();
      if (now === null || !sameScope(now, scope)) {
        measureSince("refresh:stale", t0);
        return true;
      }
      measureSince(patched === null ? "refresh:full" : "refresh:patch", t0);
      last = { scope, loaded };
      await src.paint(scope, loaded);
      measureSince("refresh:painted", t0);
    } catch (e) {
      last = null;
      src.failed(e);
    }
    return false;
  };
  const run = singleFlight(pass);

  return {
    full: () => {
      fullWanted = true;
      return run();
    },
    changed: (path) => {
      changedPaths.add(path);
      return run();
    },
    passes: () => passes,
  };
}
