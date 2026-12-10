// The board's gossip topic as riftpipe keeps it on this device: what `riftboard link` takes the
// board's fingerprint from (card links, tk_3d6aad83). Reads files only.

/** riftpipe's never-synced records dir in a mesh board's dir (`sync::tree::SYNC_DIR`): a mesh
 *  session keeps its board's records under `<64 lowercase hex topic>/` in it. */
export const RECORDS_DIR = ".riftpipe-sync";

const TOPIC_RE = /^[0-9a-f]{64}$/;

/** The topic (64 lowercase hex) of the board riftpipe syncs at `boardDir`: the one
 *  `<boardDir>/.riftpipe-sync/<topic>/` dir. Null when there is none (not synced here yet, or the
 *  board sits inside a tree synced as one, whose records are in the tree's dir), more than one (the
 *  dir held another board once: which is current is unknown), or the dir can't be read. */
export async function boardTopic(boardDir: string): Promise<string | null> {
  const dir = `${boardDir.replace(/\/+$/, "")}/${RECORDS_DIR}`;
  const found: string[] = [];
  try {
    for await (const e of Deno.readDir(dir)) {
      if (e.isDirectory && TOPIC_RE.test(e.name)) found.push(e.name);
    }
  } catch {
    return null;
  }
  return found.length === 1 ? found[0] : null;
}
