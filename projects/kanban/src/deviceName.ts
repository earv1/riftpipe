// The display name a browser signs into its access request (like the CLI's `--name`), so the
// board owner sees who is asking. Defaults to "<browser> on <OS>"; the requester can change it.

/** "<browser> on <OS>" from a user-agent string, e.g. "Chrome on macOS"; "Browser" parts
 *  stand in for what the string doesn't reveal. */
export function defaultDeviceName(ua: string): string {
  const browser = /Edg(e|A|iOS)?\//.test(ua) ? "Edge"
    : /OPR\/|Opera/.test(ua) ? "Opera"
    : /Firefox\/|FxiOS\//.test(ua) ? "Firefox"
    : /Chrome\/|CriOS\/|Chromium\//.test(ua) ? "Chrome"
    : /Safari\//.test(ua) ? "Safari"
    : "Browser";
  const os = /iPhone|iPad|iPod/.test(ua) ? "iOS"
    : /Android/.test(ua) ? "Android"
    : /CrOS/.test(ua) ? "ChromeOS"
    : /Mac OS X|Macintosh/.test(ua) ? "macOS"
    : /Windows/.test(ua) ? "Windows"
    : /Linux/.test(ua) ? "Linux"
    : "";
  return os ? `${browser} on ${os}` : browser;
}

const NAME_KEY = "kanban:request-name";

/** The name this browser asked with last time (so a re-ask signs the same request and the
 *  same safety code), else the default. */
export function savedDeviceName(): string {
  try {
    const saved = localStorage.getItem(NAME_KEY);
    if (saved !== null) return saved;
  } catch { /* no storage: use the default */ }
  return defaultDeviceName(globalThis.navigator?.userAgent ?? "");
}

/** Remember the name an access request was signed with. */
export function saveDeviceName(name: string): void {
  try { localStorage.setItem(NAME_KEY, name); } catch { /* no storage */ }
}
