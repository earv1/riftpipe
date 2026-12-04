// The riftpipe event-log file rules, ported from web/src/events.rs so a non-browser writer (the
// riftboard CLI) appends lines the browser's readEvents merges: one writer per file
// `[<dir>/]events/<device>.jsonl`; past 16 KiB the active file is frozen into
// `[<dir>/]events/<device>.NNNNNN.jsonl`. dir "" = the tree-level log, else a project's.

export const SEGMENT_MAX_BYTES = 16 * 1024;
const RESERVED = ["ts", "device", "kind", "scope"];

export function eventsDir(dir: string): string { return dir === "" ? "events" : `${dir}/events`; }
export function logPath(dir: string, device: string): string { return `${eventsDir(dir)}/${device}.jsonl`; }
export function segmentPath(dir: string, device: string, seq: number): string {
  return `${eventsDir(dir)}/${device}.${String(seq).padStart(6, "0")}.jsonl`;
}
/** One past the highest `<device>.<n>.jsonl` among `names` (entries of one events/ dir), or 1.
 *  Only a starting point: a writer creates the segment exclusively and moves past taken numbers.
 *  That still can't see a file in flight from another peer, so anything that moves files into
 *  another device's writer-owned names (`<device>.jsonl`, `<device>.<n>.jsonl`) can be
 *  overwritten by that device's own rotation before the moved file reaches it (tk_eae61782). */
export function nextSegmentSeq(names: string[], device: string): number {
  let max = 0;
  for (const n of names) {
    if (!n.startsWith(device + ".") || !n.endsWith(".jsonl")) continue;
    const mid = n.slice(device.length + 1, -".jsonl".length);
    if (/^\d+$/.test(mid)) max = Math.max(max, parseInt(mid, 10));
  }
  return max + 1;
}
/** Appending `line` to `active` under a `max`-byte cap (byte length, UTF-8): see plan_append. */
export function planAppend(active: string, line: string, max = SEGMENT_MAX_BYTES): { archive: string | null; active: string } {
  let cur = active;
  if (cur !== "" && !cur.endsWith("\n")) cur += "\n";
  const bytes = (s: string) => new TextEncoder().encode(s).length;
  if (cur !== "" && bytes(cur) + bytes(line) + 1 > max) return { archive: cur, active: `${line}\n` };
  return { archive: null, active: `${cur}${line}\n` };
}
/** One event line `{ts, device, kind, …data}`; data fields named ts/device/kind/scope are dropped. */
export function eventLine(ts: string, device: string, kind: string, data: Record<string, unknown>): string {
  const obj: Record<string, unknown> = { ts, device, kind };
  for (const [k, v] of Object.entries(data)) if (!RESERVED.includes(k)) obj[k] = v;
  return JSON.stringify(obj);
}
