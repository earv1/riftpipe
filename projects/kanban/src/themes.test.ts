import assert from "node:assert/strict";
import { contrastChecks, contrastRatio, DEFAULT_THEME, parseThemeChoice, THEMES, themeCss, TOKENS } from "./themes.ts";

Deno.test("every theme defines every token", () => {
  for (const t of THEMES) {
    for (const k of TOKENS) {
      assert.ok(
        typeof t.tokens[k] === "string" && t.tokens[k].length > 0,
        `${t.id} is missing token ${k}`,
      );
    }
  }
});

Deno.test("theme ids are unique", () => {
  const ids = THEMES.map((t) => t.id);
  assert.equal(ids.length, new Set(ids).size);
});

Deno.test("every theme passes every WCAG 2.2 AA token-pair contrast check (step 14's gate)", () => {
  for (const t of THEMES) {
    for (const check of contrastChecks(t)) {
      assert.ok(
        check.ratio >= check.min,
        `${t.id}: ${check.what} is ${check.ratio.toFixed(2)}:1, needs >= ${check.min}:1`,
      );
    }
  }
});

Deno.test("contrastRatio matches the WCAG 2 formula", () => {
  assert.ok(Math.abs(contrastRatio("#000000", "#ffffff") - 21) < 0.01);
  assert.ok(Math.abs(contrastRatio("#6b778c", "#f4f5f7") - 4.15) < 0.01);
});

Deno.test("the default theme is Night & Brass", () => {
  assert.equal(DEFAULT_THEME, "night-brass");
});

Deno.test("parseThemeChoice falls back to night-brass for unknown or missing values, keeps stored choices", () => {
  assert.equal(parseThemeChoice("nope"), "night-brass");
  assert.equal(parseThemeChoice(""), "night-brass");
  assert.equal(parseThemeChoice(null), "night-brass");
  assert.equal(parseThemeChoice("system"), "system");
  assert.equal(parseThemeChoice("classic"), "classic");
  assert.equal(parseThemeChoice("graphite-ice"), "graphite-ice");
});

Deno.test("themeCss covers every theme and the prefers-color-scheme fallback", () => {
  const css = themeCss();
  assert.match(css, /\[data-theme="night-brass"\]/);
  assert.match(css, /prefers-color-scheme: dark/);
  for (const t of THEMES) {
    assert.match(css, new RegExp(`\\[data-theme="${t.id}"\\]`));
  }
});

Deno.test("themeCss gives a root with no data-theme the night-brass tokens, light or dark OS", () => {
  const css = themeCss();
  const nightBrass = THEMES.find((t) => t.id === "night-brass")!;
  const noThemeBlock = css.split("\n\n").filter((b) => b.includes(":root:not([data-theme])"));
  assert.equal(noThemeBlock.length, 1, "exactly one block styles a root with no data-theme");
  assert.match(noThemeBlock[0], /^:root:not\(\[data-theme\]\), \[data-theme="night-brass"\] \{/);
  assert.match(noThemeBlock[0], /color-scheme: dark;/);
  assert.ok(noThemeBlock[0].includes(`--bg: ${nightBrass.tokens.bg};`));
  assert.doesNotMatch(css, /:root[,\s{]/, "no bare :root block (it would paint another theme first)");
});

Deno.test("themeCss keeps System as Classic under a light OS and Graphite & Ice under a dark one", () => {
  const css = themeCss();
  const blocks = css.split("\n\n");
  const classic = THEMES.find((t) => t.id === "classic")!;
  const graphite = THEMES.find((t) => t.id === "graphite-ice")!;
  const systemLight = blocks.find((b) => b.startsWith('[data-theme="classic"], [data-theme="system"] {'));
  assert.ok(systemLight?.includes(`--bg: ${classic.tokens.bg};`), "System's light block is Classic");
  const systemDark = blocks.find((b) => b.startsWith("@media (prefers-color-scheme: dark)"));
  assert.ok(systemDark?.includes('[data-theme="system"] {'), "the dark media block styles System");
  assert.ok(!systemDark?.includes(":root"), "the dark media block leaves a root with no data-theme alone");
  assert.ok(systemDark?.includes(`--bg: ${graphite.tokens.bg};`), "System's dark block is Graphite & Ice");
});
