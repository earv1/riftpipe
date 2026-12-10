import { unquote } from "./config.ts";

export interface ListedBoard {
  slug: string;
  dir: string;
  role: string;
  name: string | null;
}

const QUOTED_VAL_RE = /^("(?:[^"\\]|\\.)*")\s*(?:#.*)?$/;

function parseTomlString(raw: string): string | null {
  const m = raw.match(QUOTED_VAL_RE);
  return m ? unquote(m[1]) : null;
}

/** The `[[board]]` entries of a riftpipe boards.toml (the subset riftpipe writes: `[[board]]`
 *  headers, `key = "string" | true | false | <int>` lines, `#` comments). Entries without a string
 *  `slug` and `dir` are skipped. Other tables are ignored. */
export function parseBoardList(text: string): ListedBoard[] {
  const out: ListedBoard[] = [];
  let current: { slug?: string; dir?: string; role?: string; name?: string | null } | null = null;

  const flush = () => {
    if (current && typeof current.slug === "string" && typeof current.dir === "string") {
      out.push({
        slug: current.slug,
        dir: current.dir,
        role: current.role ?? "",
        name: current.name ?? null,
      });
    }
    current = null;
  };

  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;

    if (line.startsWith("[")) {
      flush();
      if (/^\[\[board\]\]\s*(?:#.*)?$/.test(line)) {
        current = {};
      }
      continue;
    }

    if (!current) continue;
    const eq = line.indexOf("=");
    if (eq < 0) continue;
    const key = line.slice(0, eq).trim();
    const val = parseTomlString(line.slice(eq + 1).trim());
    if (val === null) continue;
    if (key === "slug") current.slug = val;
    else if (key === "dir") current.dir = val;
    else if (key === "role") current.role = val;
    else if (key === "name") current.name = val;
  }
  flush();
  return out;
}

/** riftpipe's config dir (as `boards::list::config_dir`): $RIFTPIPE_CONFIG_DIR, else
 *  ($XDG_CONFIG_HOME ?? $HOME/.config)/riftpipe. */
export function riftpipeConfigDir(env: Record<string, string | undefined>): string {
  return env.RIFTPIPE_CONFIG_DIR || `${env.XDG_CONFIG_HOME || `${env.HOME ?? "."}/.config`}/riftpipe`;
}

/** riftpipeConfigDir + /boards.toml. */
export function boardListPath(env: Record<string, string | undefined>): string {
  return `${riftpipeConfigDir(env)}/boards.toml`;
}
