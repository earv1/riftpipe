import assert from "node:assert/strict";
import { contrastChecks, contrastRatio, parseThemeChoice, THEMES, themeCss, TOKENS } from "./themes.ts";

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

Deno.test("parseThemeChoice falls back to system for unknown or missing values", () => {
  assert.equal(parseThemeChoice("nope"), "system");
  assert.equal(parseThemeChoice(null), "system");
  assert.equal(parseThemeChoice("system"), "system");
  assert.equal(parseThemeChoice("night-brass"), "night-brass");
});

Deno.test("themeCss covers every theme and the prefers-color-scheme fallback", () => {
  const css = themeCss();
  assert.match(css, /\[data-theme="night-brass"\]/);
  assert.match(css, /prefers-color-scheme: dark/);
  for (const t of THEMES) {
    assert.match(css, new RegExp(`\\[data-theme="${t.id}"\\]`));
  }
});
