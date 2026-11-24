// The "Recovered files" panel's wording (App.tsx) — pure, so it is unit-tested.

/** What one "Restore" click did, as the panel's message. `restored` is what
 *  `restoreQuarantine` resolved to, or `null` if it threw (`error`); `remaining`
 *  is the quarantine as listed afterwards; `boardChanged` means the page switched
 *  boards during the run (the restore stops there). A requested path that wasn't
 *  restored but is still quarantined was skipped here (the board already has a
 *  file there — unless the run stopped first); one that is gone from the
 *  quarantine was moved by someone else (another tab). */
export function restoreMessage(r: {
  requested: string[];
  restored: string[] | null;
  remaining: string[];
  error?: string;
  boardChanged?: boolean;
}): string {
  const left = new Set(r.remaining);
  // After an error the resolved list is lost: what left the quarantine moved.
  const moved = r.restored ?? r.requested.filter((p) => !left.has(p));
  const notMoved = r.requested.filter((p) => !moved.includes(p));
  const kept = notMoved.filter((p) => left.has(p));
  const gone = notMoved.filter((p) => !left.has(p));
  const stopped = r.error !== undefined || r.boardChanged === true;
  const parts: string[] = [];
  if (r.error !== undefined) parts.push(`Restore stopped by an error: ${r.error}.`);
  else if (r.boardChanged) parts.push("Restore stopped: the board changed.");
  if (moved.length > 0) {
    parts.push(`Restored ${moved.length} file${moved.length === 1 ? "" : "s"}${r.boardChanged ? " into the previous board" : ""}.`);
  }
  if (kept.length > 0) {
    parts.push(stopped ? `Not restored: ${kept.join(", ")}` : `Not restored (this board already has a file there): ${kept.join(", ")}`);
  }
  if (gone.length > 0) parts.push(`No longer in Recovered files (moved elsewhere, e.g. in another tab): ${gone.join(", ")}`);
  return parts.length > 0 ? parts.join(" ") : "Nothing restored.";
}
