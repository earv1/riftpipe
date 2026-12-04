import type { BoardFs } from "./boardCore.ts";

/** A `BoardFs` scoped to `dir` under `fs`: every path `p` maps to `dir/p` (or `dir` when `""`). */
export function subdirFs(fs: BoardFs, dir: string): BoardFs {
  const at = (p: string): string => (p === "" ? dir : `${dir}/${p}`);
  return {
    read: (p) => fs.read(at(p)),
    write: (p, c) => fs.write(at(p), c),
    remove: (p) => fs.remove(at(p)),
    list: (p) => fs.list(at(p)),
    readBytes: (p) => fs.readBytes(at(p)),
    writeBytes: (p, data) => fs.writeBytes(at(p), data),
    isDeleted: (p) => (fs.isDeleted ? fs.isDeleted(at(p)) : Promise.resolve(false)),
    isFile: (p) => (fs.isFile ? fs.isFile(at(p)) : Promise.resolve(false)),
  };
}
