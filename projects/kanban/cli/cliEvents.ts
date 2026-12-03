import { eventLine, eventsDir, logPath, nextSegmentSeq, planAppend, segmentPath } from "../src/eventLog.ts";
import type { BoardFs } from "../src/boardCore.ts";

/** The CLI's device id for `author`: sha256("riftboard\0" + author), hex — one log file per
 *  agent. A file name only: the local `riftpipe connect` signs what it pushes (decision 13). */
export async function deviceIdFor(author: string): Promise<string> {
  const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(`riftboard\0${author}`));
  return [...new Uint8Array(d)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

/** A boardCore `logEvent` appending to `<project>/events/<device>.jsonl` (`events/` for
 *  project ""), rotating at 16 KiB like the browser, every line carrying `author`. */
export function cliEventLogger(fs: BoardFs, device: string, author: string, now = () => new Date().toISOString()) {
  return async (kind: string, data: Record<string, unknown>, project: string): Promise<void> => {
    const line = eventLine(now(), device, kind, { ...data, author });
    const path = logPath(project, device);
    const planned = planAppend((await fs.read(path)) ?? "", line);
    if (planned.archive !== null) {
      await fs.write(segmentPath(project, device, nextSegmentSeq(await fs.list(eventsDir(project)), device)), planned.archive);
    }
    await fs.write(path, planned.active);
  };
}
