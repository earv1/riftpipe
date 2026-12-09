// A card's assignee — pure helpers (no I/O). One `assignee = "<name>"` field in
// tickets/<id>/row.toml (absent = unassigned), a per-field LWW register like `column`: two people
// assigning the same card at once resolve last-writer-wins. One assignee per card, not several: a
// list would need a field per name (like tags) and a multi-pick in the UI, and the use is to hand
// a card to one project, one session or everyone.
//
// The name is free text: a board name on this device (the project), `everyone`, or anything else
// (a pi session name). What it means is up to the reader (pi-kit's board-wake: `everyone` = all
// sessions, a board name = the sessions working in that project, else a session name).

/** The row field holding the assignee. */
export const ASSIGNEE_FIELD = "assignee";
/** The assignee meaning every session. */
export const EVERYONE = "everyone";
export const MAX_ASSIGNEE_LEN = 64;

/** User input → an assignee: trimmed, inner whitespace runs as one space; `null` for an empty one
 *  (= unassigned). Throws `invalid assignee “<raw>”` when longer than MAX_ASSIGNEE_LEN or holding a
 *  control character. */
export function cleanAssignee(raw: string): string | null {
  // deno-lint-ignore no-control-regex
  if (/[\u0000-\u0008\u000b\u000c\u000e-\u001f\u007f]/.test(raw)) throw new Error(`invalid assignee “${raw}”`);
  const name = raw.trim().replace(/\s+/g, " ");
  if (name === "") return null;
  if (name.length > MAX_ASSIGNEE_LEN) throw new Error(`invalid assignee “${raw}” (at most ${MAX_ASSIGNEE_LEN} characters)`);
  return name;
}

/** The names the assignee picker offers: `everyone`, then the device's board names (sorted,
 *  unique, `everyone` itself not repeated). Free text stays allowed. */
export function assigneeChoices(boardNames: string[]): string[] {
  const names = new Set(boardNames.map((n) => n.trim()).filter((n) => n !== "" && n !== EVERYONE));
  return [EVERYONE, ...[...names].sort((a, b) => a.localeCompare(b))];
}
