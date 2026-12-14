// colours: unseen runner/palettes/seeds.json @ dec96df4d

export const TOKENS = [
  "bg",
  "panel",
  "card",
  "border",
  "border-strong",
  "text",
  "muted",
  "accent",
  "accent-hover",
  "on-accent",
  "link",
  "focus",
  "success",
  "success-bg",
  "warning",
  "warning-bg",
  "warning-border",
  "danger",
  "danger-bg",
  "danger-border",
  "info",
  "info-bg",
  "tag-text",
  "code-bg",
  "hl-keyword",
  "hl-string",
  "hl-number",
  "hl-title",
  "hl-comment",
  "hl-attr",
  "shadow",
  "shadow-strong",
  "backdrop",
  "canvas",
  "project-fill-l",
  "project-text-l",
  "on-project",
] as const;

export type Token = typeof TOKENS[number];

export type ThemeId =
  | "classic"
  | "harbour"
  | "cobalt"
  | "sea-glass"
  | "graphite-ice"
  | "night-brass"
  | "forest-coral";

export type ThemeChoice = ThemeId | "system";

export interface Theme {
  id: ThemeId;
  label: string;
  scheme: "light" | "dark";
  tokens: Record<Token, string>;
}

export const THEME_KEY = "riftpipe-kanban-theme";
/** The theme of a device with no stored choice, whatever its OS colour scheme. */
export const DEFAULT_THEME: ThemeId = "night-brass";
/** What "System" shows under a light / dark OS colour scheme. */
export const SYSTEM_LIGHT: ThemeId = "classic";
export const SYSTEM_DARK: ThemeId = "graphite-ice";

/** Base roles shared by light themes (unseen seeds, status/syntax/shadow/project). */
const SHARED_LIGHT = {
  success: "#0b6b3a",
  "success-bg": "#e6f4ea",
  warning: "#7a4d00",
  "warning-bg": "#fff4e5",
  "warning-border": "#f0d9b5",
  danger: "#b3261e",
  "danger-bg": "#fdecea",
  "danger-border": "#f5c6c0",
  info: "#0b57d0",
  "info-bg": "#e4ebf9",
  "tag-text": "#253858",
  "hl-keyword": "#cf222e",
  "hl-string": "#0a3069",
  "hl-number": "#0550ae",
  "hl-title": "#6f42c1",
  "hl-comment": "#57606a",
  "hl-attr": "#953800",
  shadow: "rgba(9, 30, 66, 0.15)",
  "shadow-strong": "rgba(9, 30, 66, 0.25)",
  backdrop: "rgba(9, 30, 66, 0.5)",
  canvas: "#ffffff",
  "on-project": "#ffffff",
  "project-fill-l": "30%",
  "project-text-l": "25%",
};

/** Base roles shared by dark themes. */
const SHARED_DARK = {
  success: "#7ee2a8",
  "success-bg": "#12301f",
  warning: "#f5c97a",
  "warning-bg": "#33270f",
  "warning-border": "#5c4718",
  danger: "#ff9b8f",
  "danger-bg": "#3a1714",
  "danger-border": "#6b2a24",
  info: "#8ab4f8",
  "info-bg": "#1e2a45",
  "tag-text": "#c9d6f7",
  "hl-keyword": "#ff7b72",
  "hl-string": "#a5d6ff",
  "hl-number": "#79c0ff",
  "hl-title": "#d2a8ff",
  "hl-comment": "#9aa4ae",
  "hl-attr": "#ffa657",
  shadow: "rgba(0, 0, 0, 0.4)",
  "shadow-strong": "rgba(0, 0, 0, 0.6)",
  backdrop: "rgba(0, 0, 0, 0.6)",
  canvas: "#ffffff",
  "on-project": "#ffffff",
  "project-fill-l": "30%",
  "project-text-l": "75%",
};

interface BaseRoles {
  bg: string;
  card: string;
  panel: string;
  border: string;
  borderStrong: string;
  text: string;
  muted: string;
  accent: string;
  accentHover: string;
  onAccent: string;
  link: string;
  focus: string;
}

function makeTheme(id: ThemeId, label: string, scheme: "light" | "dark", base: BaseRoles): Theme {
  const shared = scheme === "light" ? SHARED_LIGHT : SHARED_DARK;
  return {
    id,
    label,
    scheme,
    tokens: {
      bg: base.bg,
      panel: base.panel,
      card: base.card,
      border: base.border,
      "border-strong": base.borderStrong,
      text: base.text,
      muted: base.muted,
      accent: base.accent,
      "accent-hover": base.accentHover,
      "on-accent": base.onAccent,
      link: base.link,
      focus: base.focus,
      "code-bg": base.panel,
      ...shared,
    },
  };
}

export const THEMES: Theme[] = [
  makeTheme("classic", "Classic", "light", {
    bg: "#f4f5f7",
    card: "#ffffff",
    panel: "#ebecf0",
    border: "#dfe1e6",
    borderStrong: "#7b869a",
    text: "#172b4d",
    muted: "#56637a",
    accent: "#0052cc",
    accentHover: "#0747a6",
    onAccent: "#ffffff",
    link: "#0052cc",
    focus: "#0052cc",
  }),
  makeTheme("harbour", "Harbour", "light", {
    bg: "#F2F8FC",
    card: "#FFFFFF",
    panel: "#E6EEF4",
    border: "#D0D9E0",
    borderStrong: "#7b8895",
    text: "#0E2036",
    muted: "#4E5C6B",
    accent: "#DC600B",
    accentHover: "#E97729",
    onAccent: "#091B31",
    link: "#AC430E",
    focus: "#AC430E",
  }),
  makeTheme("cobalt", "Cobalt Clinic", "light", {
    bg: "#F8FAFD",
    card: "#FFFFFF",
    panel: "#EDF0F6",
    border: "#D7DBE1",
    borderStrong: "#828892",
    text: "#121B29",
    muted: "#555E6C",
    accent: "#1E59CD",
    accentHover: "#0A46B9",
    onAccent: "#FFFFFF",
    link: "#1A51BD",
    focus: "#1E59CD",
  }),
  makeTheme("sea-glass", "Sea Glass", "light", {
    bg: "#F1FAFA",
    card: "#FFFFFF",
    panel: "#E4F2F2",
    border: "#CBDDDE",
    borderStrong: "#728d91",
    text: "#00272F",
    muted: "#446066",
    accent: "#007C59",
    accentHover: "#00694A",
    onAccent: "#FFFFFF",
    link: "#006B50",
    focus: "#006B50",
  }),
  makeTheme("graphite-ice", "Graphite & Ice", "dark", {
    bg: "#16191B",
    card: "#1F2225",
    panel: "#282C30",
    border: "#3C4045",
    borderStrong: "#73767a",
    text: "#ECEFF1",
    muted: "#A9AFB4",
    accent: "#5CD0EA",
    accentHover: "#88E0F6",
    onAccent: "#13161A",
    link: "#70D5ED",
    focus: "#70D5ED",
  }),
  makeTheme("night-brass", "Night & Brass", "dark", {
    bg: "#0C1626",
    card: "#152133",
    panel: "#1F2C40",
    border: "#323E50",
    borderStrong: "#6e7784",
    text: "#ECEFF2",
    muted: "#A9B2BE",
    accent: "#E9B452",
    accentHover: "#F5CB70",
    onAccent: "#0C1626",
    link: "#EEC066",
    focus: "#EEC066",
  }),
  makeTheme("forest-coral", "Forest & Coral", "dark", {
    bg: "#091E17",
    card: "#102820",
    panel: "#1A342B",
    border: "#30453D",
    borderStrong: "#6d7e76",
    text: "#E9F1EA",
    muted: "#A7B9AF",
    accent: "#F28979",
    accentHover: "#FCA391",
    onAccent: "#061A14",
    link: "#FA9A87",
    focus: "#FA9A87",
  }),
];

/** Unknown or missing values are DEFAULT_THEME, never an error; "system" is a choice like any theme. */
export function parseThemeChoice(v: string | null): ThemeChoice {
  if (v === "system") return "system";
  if (v !== null && THEMES.some((t) => t.id === v)) return v as ThemeId;
  return DEFAULT_THEME;
}

function declBlock(t: Theme, indent: string): string {
  return TOKENS.map((k) => `${indent}--${k}: ${t.tokens[k]};`).join("\n");
}

export function themeCss(): string {
  const dark = THEMES.find((t) => t.id === SYSTEM_DARK)!;
  const blocks: string[] = [];
  for (const t of THEMES) {
    const selectors = [`[data-theme="${t.id}"]`];
    // A root with no data-theme yet (first paint) shows the default theme.
    if (t.id === DEFAULT_THEME) selectors.unshift(":root:not([data-theme])");
    if (t.id === SYSTEM_LIGHT) selectors.push(`[data-theme="system"]`);
    blocks.push(`${selectors.join(", ")} {\n  color-scheme: ${t.scheme};\n${declBlock(t, "  ")}\n}`);
  }
  blocks.push(
    `@media (prefers-color-scheme: dark) {\n  [data-theme="system"] {\n    color-scheme: dark;\n${declBlock(dark, "    ")}\n  }\n}`,
  );
  return blocks.join("\n\n");
}

function srgbToLinear(channel: number): number {
  const c = channel / 255;
  return c <= 0.03928 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
}

function relativeLuminance(hex: string): number {
  const h = hex.replace("#", "");
  const r = parseInt(h.slice(0, 2), 16);
  const g = parseInt(h.slice(2, 4), 16);
  const b = parseInt(h.slice(4, 6), 16);
  return 0.2126 * srgbToLinear(r) + 0.7152 * srgbToLinear(g) + 0.0722 * srgbToLinear(b);
}

/** WCAG 2 contrast ratio between two #rrggbb colours (1..21). */
export function contrastRatio(a: string, b: string): number {
  const la = relativeLuminance(a);
  const lb = relativeLuminance(b);
  const lighter = Math.max(la, lb);
  const darker = Math.min(la, lb);
  return (lighter + 0.05) / (darker + 0.05);
}

/** #rrggbb for hsl(h, s, l); s and l in 0..1. */
export function hslHex(h: number, s: number, l: number): string {
  const c = (1 - Math.abs(2 * l - 1)) * s;
  const x = c * (1 - Math.abs(((h / 60) % 2) - 1));
  const m = l - c / 2;
  let r = 0, g = 0, b = 0;
  if (h < 60) { r = c; g = x; b = 0; }
  else if (h < 120) { r = x; g = c; b = 0; }
  else if (h < 180) { r = 0; g = c; b = x; }
  else if (h < 240) { r = 0; g = x; b = c; }
  else if (h < 300) { r = x; g = 0; b = c; }
  else { r = c; g = 0; b = x; }
  const toHex = (v: number) => Math.round((v + m) * 255).toString(16).padStart(2, "0");
  return `#${toHex(r)}${toHex(g)}${toHex(b)}`;
}

export interface ContrastCheck {
  what: string;
  fg: string;
  bg: string;
  ratio: number;
  min: number;
}

const GROUNDS: Token[] = ["bg", "card", "panel"];
const AA_TEXT: Token[] = ["text", "muted", "link", "success", "warning", "danger", "info"];
const STATUS_ON_OWN_BG: [Token, Token][] = [
  ["success", "success-bg"],
  ["warning", "warning-bg"],
  ["danger", "danger-bg"],
  ["info", "info-bg"],
];
const HL_TOKENS: Token[] = ["hl-keyword", "hl-string", "hl-number", "hl-title", "hl-comment", "hl-attr"];

/** Every WCAG 2.2 AA token-pair check a theme must pass (step 14). */
export function contrastChecks(t: Theme): ContrastCheck[] {
  const T = t.tokens;
  const out: ContrastCheck[] = [];
  const push = (what: string, fg: string, bg: string, min: number) =>
    out.push({ what, fg, bg, ratio: contrastRatio(fg, bg), min });

  for (const fg of AA_TEXT) {
    for (const bg of GROUNDS) push(`${fg} on ${bg}`, T[fg], T[bg], 4.5);
  }
  for (const [fg, bg] of STATUS_ON_OWN_BG) push(`${fg} on ${bg}`, T[fg], T[bg], 4.5);
  push("tag-text on info-bg", T["tag-text"], T["info-bg"], 4.5);
  push("on-accent on accent", T["on-accent"], T.accent, 4.5);
  push("on-accent on accent-hover", T["on-accent"], T["accent-hover"], 4.5);
  for (const hl of HL_TOKENS) push(`${hl} on code-bg`, T[hl], T["code-bg"], 4.5);

  const fillL = parseFloat(T["project-fill-l"]) / 100;
  let onProjectMin = Infinity, onProjectHue = 0;
  for (let h = 0; h < 360; h++) {
    const r = contrastRatio(T["on-project"], hslHex(h, 0.6, fillL));
    if (r < onProjectMin) { onProjectMin = r; onProjectHue = h; }
  }
  out.push({
    what: `on-project on hslHex(${onProjectHue}, .6, project-fill-l) [worst hue]`,
    fg: T["on-project"],
    bg: hslHex(onProjectHue, 0.6, fillL),
    ratio: onProjectMin,
    min: 4.5,
  });

  const textL = parseFloat(T["project-text-l"]) / 100;
  for (const bg of GROUNDS) {
    let min = Infinity, minHue = 0;
    for (let h = 0; h < 360; h++) {
      const r = contrastRatio(hslHex(h, 0.6, textL), T[bg]);
      if (r < min) { min = r; minHue = h; }
    }
    out.push({
      what: `hslHex(${minHue}, .6, project-text-l) on ${bg} [worst hue]`,
      fg: hslHex(minHue, 0.6, textL),
      bg: T[bg],
      ratio: min,
      min: 4.5,
    });
  }

  for (const fg of ["focus", "border-strong"] as const) {
    for (const bg of GROUNDS) push(`${fg} on ${bg}`, T[fg], T[bg], 3);
  }
  push("accent on bg", T.accent, T.bg, 3);
  // Subtask progress (SubtaskProgress.tsx): the bar's fill on its track.
  push("success on border (subtask bar fill on its track)", T.success, T.border, 3);

  return out;
}

/** Sets the theme for this device; `root` is `document.documentElement`. */
export function applyTheme(choice: ThemeChoice, root: HTMLElement): void {
  root.dataset.theme = choice;
}

/** Appends the theme `<style>` to `doc.head` and applies the stored (or default) choice. */
export function installThemes(doc: Document, storage: Storage): ThemeChoice {
  const style = doc.createElement("style");
  style.id = "theme-tokens";
  style.textContent = themeCss();
  doc.head.appendChild(style);
  const choice = parseThemeChoice(storage.getItem(THEME_KEY));
  applyTheme(choice, doc.documentElement);
  return choice;
}
