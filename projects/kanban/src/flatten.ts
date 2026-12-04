import type { BoardFs } from "./boardCore.ts";
import { isValidProjectSlug } from "./projects.ts";

const FLATTEN_RESERVED_SLUGS = new Set(["tickets", "events", "comments", "attachments"]);

export interface FlattenResult {
  cards: number;
  files: number;
  kept: string[];
  votesLeft: boolean;
  skipped: number;
  alreadyFlattened: boolean;
}

/** Move project `slug`'s files (`<slug>/…`) to the tree root, for a tree that should become one
 *  board. Copy-then-delete, file by file. Rules per source file:
 *  - `<slug>/board.md`: always copied over the root `board.md` (it is the board being moved in);
 *  - `<slug>/events/<f>.jsonl`: to `events/<f>.jsonl`, or — when that exists or is deleted — to
 *    `events/<f without .jsonl>.from-<slug>.jsonl` (an immutable extra file: readers read every
 *    `*.jsonl`, segment numbering ignores the name), so no history is lost;
 *  - `<slug>/votes.wal`: left in place (`votesLeft`); `<slug>/migrated-from-root.toml`: removed;
 *  - anything else: a destination that already exists or is deleted (a tombstone) is never
 *    overwritten — the source is still removed and its root path listed in `kept`.
 *  Order: every `tickets/<id>/` (all its files copied, then its sources removed, card.md source
 *  removed LAST), then every other file except board.md, then board.md (copied last so a peer that
 *  sees the root board.md already has the cards). Logs `board.flatten` {from: slug, cards} to the
 *  root log via `logEvent(kind, data, "")`. Throws Error(`no project “${slug}” in this tree`) when
 *  `<slug>/` lists nothing. */
export async function flattenProject(
  fs: BoardFs,
  slug: string,
  logEvent: (kind: string, data: Record<string, unknown>, project: string) => Promise<void>,
): Promise<FlattenResult> {
  if (slug.startsWith(".") || FLATTEN_RESERVED_SLUGS.has(slug) || !isValidProjectSlug(slug)) {
    throw new Error(`invalid project slug “${slug}”`);
  }

  const isFile = (p: string): Promise<boolean> => (fs.isFile ? fs.isFile(p) : Promise.resolve(false));
  const isDeleted = (p: string): Promise<boolean> => (fs.isDeleted ? fs.isDeleted(p) : Promise.resolve(false));
  const exists = async (p: string): Promise<boolean> => (await isFile(p)) || (await isDeleted(p));

  const top = (await fs.list(slug)).filter((n) => !n.startsWith("."));
  if (top.length === 0) throw new Error(`no project “${slug}” in this tree`);

  const allFiles: string[] = [];
  const walk = async (prefix: string, base: string): Promise<void> => {
    const entries = (await fs.list(prefix)).filter((n) => !n.startsWith(".")).sort();
    for (const name of entries) {
      const full = `${prefix}/${name}`;
      const rel = base === "" ? name : `${base}/${name}`;
      if (await isFile(full)) allFiles.push(rel);
      else await walk(full, rel);
    }
  };
  await walk(slug, "");

  if (allFiles.length === 1 && allFiles[0] === "votes.wal") {
    return { cards: 0, files: 0, kept: [], votesLeft: true, skipped: 0, alreadyFlattened: true };
  }

  const tickets = new Map<string, string[]>();
  const others: string[] = [];
  let hasBoardMd = false;
  for (const rel of allFiles) {
    if (rel === "board.md") {
      hasBoardMd = true;
      continue;
    }
    const parts = rel.split("/");
    if (parts[0] === "tickets" && parts.length >= 3) {
      const id = parts[1];
      let list = tickets.get(id);
      if (!list) {
        list = [];
        tickets.set(id, list);
      }
      list.push(rel);
    } else {
      others.push(rel);
    }
  }

  let cards = 0;
  let files = 0;
  let skipped = 0;
  const kept: string[] = [];
  let votesLeft = false;

  const copyFile = async (src: string, dst: string): Promise<boolean> => {
    const bytes = await fs.readBytes(src);
    if (bytes === null || !(await fs.writeBytes(dst, bytes))) {
      skipped++;
      return false;
    }
    files++;
    return true;
  };

  const appendEventFile = async (src: string, dst: string): Promise<boolean> => {
    if (!(await isFile(dst))) return await copyFile(src, dst);
    const srcBytes = await fs.readBytes(src);
    if (srcBytes === null) {
      skipped++;
      return false;
    }
    const existing = await fs.readBytes(dst);
    if (existing === null) {
      skipped++;
      return false;
    }
    const needsNl = existing.length > 0 && existing[existing.length - 1] !== 0x0a && srcBytes.length > 0;
    const combined = new Uint8Array(existing.length + (needsNl ? 1 : 0) + srcBytes.length);
    combined.set(existing, 0);
    if (needsNl) combined[existing.length] = 0x0a;
    combined.set(srcBytes, existing.length + (needsNl ? 1 : 0));
    if (!(await fs.writeBytes(dst, combined))) {
      skipped++;
      return false;
    }
    files++;
    return true;
  };

  // 1. Every tickets/<id>/: copy all files, then remove sources (card.md source removed LAST).
  for (const id of [...tickets.keys()].sort()) {
    const tFiles = tickets.get(id)!.sort();
    const cardRel = `tickets/${id}/card.md`;
    const hasCard = tFiles.includes(cardRel);
    if (!hasCard) {
      for (const rel of tFiles) await fs.remove(`${slug}/${rel}`);
      continue;
    }
    if (await exists(cardRel)) {
      kept.push(cardRel);
      for (const rel of tFiles) {
        if (rel !== cardRel) await fs.remove(`${slug}/${rel}`);
      }
      await fs.remove(`${slug}/${cardRel}`);
      continue;
    }
    const toRemove: string[] = [];
    for (const rel of tFiles) {
      const src = `${slug}/${rel}`;
      if (await exists(rel)) {
        kept.push(rel);
        toRemove.push(rel);
      } else if (await copyFile(src, rel)) {
        if (rel === cardRel) cards++;
        toRemove.push(rel);
      }
    }
    for (const rel of toRemove) {
      if (rel !== cardRel) await fs.remove(`${slug}/${rel}`);
    }
    if (toRemove.includes(cardRel)) await fs.remove(`${slug}/${cardRel}`);
  }

  // 2. Every other file except board.md.
  for (const rel of others) {
    const src = `${slug}/${rel}`;
    if (rel === "votes.wal") {
      votesLeft = true;
      continue;
    }
    if (rel === "migrated-from-root.toml") {
      await fs.remove(src);
      continue;
    }
    if (rel.startsWith("events/") && rel.endsWith(".jsonl")) {
      const dst = (await exists(rel)) ? `${rel.slice(0, -".jsonl".length)}.from-${slug}.jsonl` : rel;
      if (await appendEventFile(src, dst)) await fs.remove(src);
      continue;
    }
    if (await exists(rel)) {
      kept.push(rel);
      await fs.remove(src);
    } else if (await copyFile(src, rel)) {
      await fs.remove(src);
    }
  }

  // 3. board.md last.
  if (hasBoardMd) {
    const src = `${slug}/board.md`;
    if (await copyFile(src, "board.md")) await fs.remove(src);
  }

  await logEvent("board.flatten", { from: slug, cards }, "");
  return { cards, files, kept, votesLeft, skipped, alreadyFlattened: false };
}
