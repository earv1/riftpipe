import type { BoardFs } from "./boardCore.ts";

/** An in-memory BoardFs (tests): files by path; `deleted` = paths removed (tombstones). */
export function memFs(initial: Record<string, string> = {}): BoardFs & { files: Map<string, string | Uint8Array>; deleted: Set<string> } {
  const files = new Map<string, string | Uint8Array>(Object.entries(initial));
  const deleted = new Set<string>();
  return {
    files, deleted,
    read: async (p) => { const v = files.get(p); return typeof v === "string" ? v : null; },
    write: async (p, c) => { files.set(p, c); deleted.delete(p); },
    readBytes: async (p) => { const v = files.get(p); return v === undefined ? null : typeof v === "string" ? new TextEncoder().encode(v) : v; },
    writeBytes: async (p, d) => { files.set(p, d); deleted.delete(p); return true; },
    remove: async (p) => { const had = files.delete(p); if (had) deleted.add(p); return had; },
    isDeleted: async (p) => deleted.has(p),
    isFile: async (p) => files.has(p),
    list: async (dir) => {
      const pre = dir === "" ? "" : dir + "/";
      const names = new Set<string>();
      for (const k of files.keys()) if (k.startsWith(pre)) names.add(k.slice(pre.length).split("/")[0]);
      return [...names].sort();
    },
  };
}
