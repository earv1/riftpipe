// The hosted site's config.json, served next to index.html and read once at startup (api.ts loadSiteConfig;
// tk_f088ac4d). `{"newBoards": false}` makes the site join-only: it opens board links, card links and the boards
// already on the device, and starts no board. A missing or invalid file, or any other `newBoards`, keeps new boards
// on. This is UX, not a security boundary: anyone can serve the same bundle without the file.

export type SiteConfig = { newBoards: boolean };

/** The site config `text` (config.json's body, or null when there is none) asks for. */
export function parseSiteConfig(text: string | null): SiteConfig {
  if (text === null) return { newBoards: true };
  let v: unknown;
  try {
    v = JSON.parse(text);
  } catch {
    return { newBoards: true };
  }
  const off = typeof v === "object" && v !== null && (v as { newBoards?: unknown }).newBoards === false;
  return { newBoards: !off };
}
