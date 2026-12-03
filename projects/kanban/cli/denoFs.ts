// The riftboard CLI's file API over a local board-tree dir (the one `riftpipe connect` syncs).
// Same contract as the browser's fs.ts, so boardCore runs unchanged. Writes go to a dot-temp
// file + rename (riftpipe's tree sync skips dot paths), so sync never reads a half-written file.
import type { BoardFs } from "../src/boardCore.ts";

function abs(root: string, p: string): string {
  if (p.startsWith("/")) throw new Error(`unsafe path "${p}"`);
  const segs = p === "" ? [] : p.split("/");
  for (const seg of segs) {
    if (seg === "" || seg === "..") throw new Error(`unsafe path "${p}"`);
  }
  return `${root}/${p}`;
}

/** Remove empty directories from `dir` up to (not including) `root`. */
async function pruneEmptyParents(root: string, dir: string): Promise<void> {
  let cur = dir;
  while (cur.length > root.length) {
    let empty = true;
    try {
      for await (const _ of Deno.readDir(cur)) {
        empty = false;
        break;
      }
    } catch {
      return;
    }
    if (!empty) return;
    try {
      await Deno.remove(cur);
    } catch {
      return;
    }
    const i = cur.lastIndexOf("/");
    if (i < 0) return;
    cur = cur.slice(0, i);
  }
}

export function denoFs(root: string): BoardFs & { mtime(p: string): Promise<number | null> } {
  const dirOf = (p: string) => (p.includes("/") ? p.slice(0, p.lastIndexOf("/")) : "");

  const write = async (p: string, content: Uint8Array | string): Promise<void> => {
    const path = abs(root, p);
    const dirPath = dirOf(path);
    await Deno.mkdir(dirPath, { recursive: true });
    const name = path.slice(dirPath.length + 1);
    const tmp = `${dirPath}/.${name}.riftboard-tmp`;
    if (typeof content === "string") await Deno.writeTextFile(tmp, content);
    else await Deno.writeFile(tmp, content);
    await Deno.rename(tmp, path);
  };

  return {
    async read(p) {
      const path = abs(root, p);
      try {
        const bytes = await Deno.readFile(path);
        return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
      } catch {
        return null;
      }
    },
    async readBytes(p) {
      const path = abs(root, p);
      try {
        return await Deno.readFile(path);
      } catch {
        return null;
      }
    },
    async write(p, content) {
      await write(p, content);
    },
    async writeBytes(p, data) {
      await write(p, data);
      return true;
    },
    async remove(p) {
      const path = abs(root, p);
      try {
        await Deno.remove(path);
      } catch (e) {
        if (e instanceof Deno.errors.NotFound) return false;
        throw e;
      }
      await pruneEmptyParents(root, dirOf(path));
      return true;
    },
    async list(p) {
      const path = abs(root, p);
      try {
        const names: string[] = [];
        for await (const entry of Deno.readDir(path)) names.push(entry.name);
        return names.sort();
      } catch (e) {
        if (e instanceof Deno.errors.NotFound) return [];
        throw e;
      }
    },
    async isFile(p) {
      const path = abs(root, p);
      try {
        return (await Deno.stat(path)).isFile;
      } catch {
        return false;
      }
    },
    async isDeleted(_p) {
      return false;
    },
    async mtime(p) {
      const path = abs(root, p);
      try {
        const stat = await Deno.stat(path);
        return stat.mtime?.getTime() ?? null;
      } catch {
        return null;
      }
    },
  };
}
