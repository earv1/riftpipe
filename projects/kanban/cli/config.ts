// Where riftboard works and as whom, resolved from flags, env, and a config file — pure (the
// env and file reader are injected so this is unit-testable with no real filesystem/env).
import { parseRawRow } from "../../../npm/src/rows.ts";

export interface Resolved {
  dir: string;
  author: string | null;
  /** The Riftboard web app's URL (card links are made on it). */
  webUrl: string;
  configPath: string;
}

/** The Riftboard web app card links open on when nothing else is set. */
export const DEFAULT_WEB_URL = "https://riftboard.rat-catfish.ts.net";

/** Strip one pair of surrounding `"` and unescape `\\`, `\"` (the config's only quoting rules). */
export function unquote(raw: string): string {
  const s = raw.trim();
  const inner = s.length >= 2 && s.startsWith('"') && s.endsWith('"') ? s.slice(1, -1) : s;
  return inner.replace(/\\(["\\])/g, "$1");
}

function expandHome(p: string, home: string | undefined): string {
  if (p === "~") return home ?? p;
  if (p.startsWith("~/")) return `${home ?? ""}${p.slice(1)}`;
  return p;
}

/** Where riftboard works and as whom: --dir / --author flags, then RIFTBOARD_DIR /
 *  RIFTBOARD_AUTHOR, then the config file (`dir = "…"`, `author = "…"`), then dir = ~/boards
 *  (the folder holding one folder per board). The web app's URL: RIFTBOARD_WEB_URL, then the
 *  config's `web_url = "…"`, then DEFAULT_WEB_URL. */
export function resolveConfig(
  flags: { dir?: string; author?: string },
  env: Record<string, string | undefined>,
  readConfig: (path: string) => string | null,
): Resolved {
  const configPath = env.RIFTBOARD_CONFIG ?? `${env.XDG_CONFIG_HOME ?? `${env.HOME}/.config`}/riftboard/config.toml`;
  const text = readConfig(configPath);
  const raw = text === null ? {} : parseRawRow(text);
  const fileDir = raw.dir !== undefined ? unquote(raw.dir) : undefined;
  const fileAuthor = raw.author !== undefined ? unquote(raw.author) : undefined;
  const fileWebUrl = raw.web_url !== undefined ? unquote(raw.web_url) : undefined;

  const dir = flags.dir ?? env.RIFTBOARD_DIR ?? fileDir ?? "~/boards";
  const authorRaw = flags.author ?? env.RIFTBOARD_AUTHOR ?? fileAuthor ?? "";
  const author = authorRaw.trim() === "" ? null : authorRaw.trim();

  const webUrl = (env.RIFTBOARD_WEB_URL ?? fileWebUrl ?? "").trim() || DEFAULT_WEB_URL;

  return { dir: expandHome(dir, env.HOME), author, webUrl, configPath };
}
