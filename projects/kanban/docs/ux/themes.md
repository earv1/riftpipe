# UX: every theme on the card pop-up and the board

The theme check of `maintainer/plans/plan-card-view.md` step 16. Scope: the 7 themes of `src/themes.ts` plus System
under a dark OS (= Graphite & Ice), on the card pop-up and the board. One section per loop.
Screenshots live outside the repo under `/tmp/riftpipe-ux/themes/<theme>/<before|after-N>/`; make
them again with
`THEME=<id> SCENES=card,board VIEWPORTS=desktop,mobile OUT=<dir> e2e/run-shot-card-modal.sh`
(add `COLOR_SCHEME=dark` for System under a dark OS).

## Baseline

### Scope
- Users and primary task: a board member reads and acts on a card without losing their place on
  the board, in the theme they picked for this device. (Inferred from the plan.)
- Templates: the board (one board, then the All view with a second board "Beta", so cards, the
  board filter and the Activity panel show project chips), and the card pop-up (the step-9 fixture:
  every markdown block, an attached image, a remote image, tags, 4 comments, the Sketch toolbar and
  canvas, Edit mode, an empty card).
- Viewports: 1440×900 and 390×844. Themes: classic, harbour, cobalt, sea-glass (light),
  graphite-ice, night-brass, forest-coral (dark), and `system` with `prefers-color-scheme: dark`.
  States: board, open card, scroll tiles, Edit, the image in view, Sketch shown, empty card,
  a 40-step keyboard walk, Esc; the All view and its Activity panel.
- Evidence: per theme, `summary.md`, `axe-<vp>.json` (dialog), `axe-board-<vp>.json` (whole page),
  `keyboard.json`, `kbd-NN.png` and the shots. Placeholder, field and link colours measured with
  Playwright `getComputedStyle` on the same build. Ratios use the WCAG 2 formula. Code at `4084ea8`
  (steps 1–15).
- The harness gained three things for this step: `VIEWPORTS` (a subset of desktop/tablet/mobile),
  `COLOR_SCHEME` (emulated OS scheme), and, for `SCENES=board`, whole-page axe
  (`axe-board-<vp>.json`), the page's sideways overflow, and the All view
  (`board-all-<vp>.png`, `board-all-activity-desktop.png`, `axe-board-all*-<vp>.json`). The baseline
  All-view shots exist for forest-coral only, because the All view was added after the first
  baseline run. The other themes' chips were checked on the after shots. No token changed, so the
  chips look the same before and after.

### Summary
The token sets hold up in real use. axe finds no colour-contrast violation in any theme, on the
board or in the dialog. Code blocks, the status pill, tags, Mark groomed, the backdrop and inline
images all read on every ground. Every problem found comes from **browser defaults that the tokens
never reach**:
- the placeholder grey #757575 is 3.4–3.5:1 on the dark cards, and 2.43:1 in the tag input (T3);
- the focus ring is the browser's blue in every theme, so the tested `--focus` token isn't what
  users see (T5);
- the attachment link is the browser's link blue (T6).

Two theme-independent axe criticals sit on the board: an unnamed Done checkbox on every card (T1)
and the All view's unnamed board select (T2). At 390 px the topbar is 762 px wide, which pushes the
new theme switcher off screen (T4).

| Severity | Count |
| --- | --- |
| 4 catastrophe | 0 |
| 3 major | 4 |
| 2 minor | 2 |
| 1 cosmetic | 3 |

Primary task walkthrough (390×844, any theme): board → open the theme select → it isn't on
screen, and the user has to scroll the page sideways to reach it (T4) → pick a theme → open a card
→ read → Edit → Done → comment. Everything after the theme pick works the same in every theme.

Information load: unchanged from `card-modal.md` (themes change colour only).

### Findings

#### T1 [S3] The Done checkbox on every board card has no name
- Where: board · all themes · both viewports · `src/App.tsx:1126` (`.card input[type=checkbox]`)
- Heuristic / standard: H6 Recognition rather than recall · WCAG 4.1.2, 1.3.1 (axe `label`, critical)
- Problem: 2 nodes per board, read as "checkbox, not checked" with no card named.
- Evidence: `<theme>/before/axe-board-desktop.json`, `summary.md` "board axe" (1 critical, 2 nodes, every theme)
- Fix: `aria-label={`Done: ${card.title}`}`.

#### T2 [S3] The All view's "board for the new card" select has no name
- Where: board, All view · all themes · `src/App.tsx:1224` (`select.add-card-project`, one per column)
- Heuristic / standard: H6 · WCAG 4.1.2 (axe `select-name`, critical)
- Problem: 3 nodes. A screen reader hears "Beta, popup button" with no purpose.
- Evidence: `forest-coral/before/axe-board-all-desktop.json`
- Fix: `aria-label="Board for the new card"`.

#### T3 [S3] Placeholders use the browser grey: 2.43–3.51:1 on the dark themes
- Where: board `.add-card input` ("Add a card…", its only visible label), pop-up `.tag-input`
  ("add tag…") and `.add-comment textarea` · graphite-ice, night-brass, forest-coral, system-dark ·
  both viewports
- Heuristic / standard: H6 · WCAG 1.4.3
- Problem: `::placeholder` is the UA #757575 in every theme: 3.47:1 on #1F2225 (Graphite & Ice
  card), 3.51:1 on #152133 (Night & Brass), 3.39:1 on #102820 (Forest & Coral). The tag input
  keeps the UA dark field #3b3b3b (no background rule), where it is 2.43:1. The light themes are
  4.61:1 on #fff.
- Evidence: `graphite-ice/before/board-desktop.png` ("Add a card…"), `night-brass/before/desktop-open.png`
  (the grey "add tag…" field); computed styles.
- Fix: `::placeholder { color: var(--muted); opacity: 1 }`. `--muted` on `--card` is ≥ 4.5:1 in
  every theme (`themes.test.ts`): 7.21 / 7.55 / 7.58:1 on the dark cards and 6.07:1 for Classic on
  #fff. Every text field and select gets `background-color: var(--card); color: var(--text)`
  through a zero-specificity `:where(…)` rule, so existing class rules still win.

#### T4 [S3] At 390 px the topbar is 762 px wide and the theme switcher is off screen
- Where: board · 390×844 · all themes · `.topbar` / `.topbar-actions` (`src/styles.css`, no wrap)
- Heuristic / standard: H7 Flexibility · WCAG 1.4.10 Reflow
- Problem: `document.documentElement.scrollWidth` is 762 at a 390 viewport. Share, Activity, New
  board, Add board and the theme select (x 629–762) are reachable only by scrolling the page
  sideways. The topbar's `--card` band stops at 390 px. This was already there before step 15; the
  theme select made it 140 px wider.
- Evidence: `harbour/before/board-mobile.png`, `harbour/before/board-mobile-full.png`
- Fix (approved by the supervisor): below 640 px, `.topbar` and `.topbar-actions` wrap. The
  `themes.mjs` e2e gains step 6 (at 390×844 the page is ≤ 390 px wide and the theme select is
  inside it), and the harness reports the page's sideways overflow per board scene.

#### T5 [S2] The focus ring is the browser's blue, not the theme's `--focus`
- Where: board and pop-up · every theme · ~30 controls (all buttons, links, selects and
  checkboxes without their own focus rule; only 6 rules use `--focus`)
- Heuristic / standard: H4 Consistency · WCAG 2.4.7, 1.4.11
- Problem: Chromium draws its own two-tone light-blue ring (`nb-focus-3.png`: Edit on Night &
  Brass). It is visible: the keyboard walk had 0 steps without focus in every theme. But on Harbour,
  Night & Brass and Forest & Coral it clashes with the orange, brass and coral palette. The
  `focus ≥ 3:1` pairs in `themes.test.ts` describe a token that the ring never uses, and other
  browsers' default rings are not tested against these grounds.
- Evidence: `night-brass/before/kbd-03.png`, `kbd-20.png`; `harbour/before/kbd-03.png`
- Fix: a global `:focus-visible { outline: 2px solid var(--focus); outline-offset: 2px }`. Rules
  with their own focus look (inputs with a border-colour focus, `pre.md-code`, `.event-open`) keep
  it.

#### T6 [S2] The attachment link is the browser's link colour
- Where: pop-up · `a.attachment-name` ("pic.png") · every theme
- Heuristic / standard: H4 Consistency
- Problem: it is #0000ee in the light themes and #9e9eff in the dark ones, while every other link
  uses `--link`. On Harbour it is a blue link among rust links (#AC430E). On Night & Brass and
  Forest & Coral it is lavender among brass or coral links. It passes contrast (≥ 5.9:1) but looks
  like a different kind of thing.
- Evidence: `harbour/before/desktop-open.png`, `night-brass/before/desktop-open.png` (attachment row)
- Fix: a base `a { color: var(--link) }`. Class rules (`.md-link-inert`) still win.

#### T7 [S1] Checkboxes and the brush-size slider keep the browser accent
- Where: board, pop-up, Activity · every theme · `input[type=checkbox]`, `.sketch-toolbar input[type=range]`
- Problem: checked boxes and the slider are Chromium blue (light) or light blue (dark), not the
  theme accent. Cosmetic.
- Fix (not done): `:root { accent-color: var(--accent) }`.

#### T8 [S1] The sketch canvas is white on the dark themes
- Where: pop-up, Sketch shown · graphite-ice, night-brass, forest-coral · `.sketch-canvas`
  (`--canvas` #ffffff in both schemes)
- Problem: a 728×455 white area on a dark dialog. This is deliberate: the exported PNG and "Save
  to card" are drawn on white, so the canvas shows what gets saved. Content truth wins over look,
  so it stays.
- Evidence: `graphite-ice/before/desktop-sketch.png`

#### T9 [S1] Project chips on the dark themes sit close to the ground
- Where: board (All view) · forest-coral, night-brass, graphite-ice · `.project-tag`
  (`hsl(h 60% 30%)`)
- Problem: the chip fill at 30 % lightness is dark on a dark ground, so the chip reads mostly by
  its white text. Its text is ≥ 4.5:1 for every hue (`themes.test.ts`), so the board name is
  readable. The chip edge isn't information.
- Evidence: `forest-coral/before/board-all-activity-desktop.png`

### Automated results (before)
| theme | board axe crit/serious (desktop, mobile) | All view axe crit (desktop, mobile) | dialog axe crit/serious | keyboard steps without visible focus | console errors |
| --- | --- | --- | --- | --- | --- |
| classic | 1(2)/0, 1(2)/0 | not shot | 0/0 | 0 | 0 |
| harbour | 1(2)/0, 1(2)/0 | not shot | 0/0 | 0 | 0 |
| cobalt | 1(2)/0, 1(2)/0 | not shot | 0/0 | 0 | 0 |
| sea-glass | 1(2)/0, 1(2)/0 | not shot | 0/0 | 0 | 0 |
| graphite-ice | 1(2)/0, 1(2)/0 | not shot | 0/0 | 0 | 0 |
| night-brass | 1(2)/0, 1(2)/0 | not shot | 0/0 | 0 | 0 |
| forest-coral | 1(2)/0, 1(2)/0 | 2(4), 2(4) | 0/0 | 0 | 0 |
| system (dark) | 1(2)/0, 1(2)/0 | not shot | 0/0 | 0 | 0 |

axe `incomplete` in the dialog (desktop, every theme): `color-contrast` 1 node,
`link-in-text-block` 1, `label-content-name-mismatch` 1. These are the same as the light baseline
in `card-modal.md`, and none is theme-specific.

### What works
- Code blocks: every `--hl-*` colour reads on `--code-bg` in all 8 runs (`*/before/desktop-tile-1.png`).
- The backdrop dims the board in every theme, and the dialog's `--card` stands out from it, on the
  dark themes too (`*/before/desktop-open.png`).
- The status pill, tags, Mark groomed and the remote-image note all keep their meaning in every theme.

### Not checked
Screen reader; 200 % zoom and 320 px reflow; tablet 768 (it was not in this step's viewports);
Firefox and Safari focus rings and form controls; Windows forced colours; the claimed and
view-only auth states, the Share and New board dialogs, the quarantine panel; transparent PNGs
on dark grounds (the fixture image is opaque).

## Loop 1

### Fixed
- **T1** → `aria-label={`Done: ${card.title}`}` on the board card's checkbox (`src/App.tsx:1128`).
- **T2** → `aria-label="Board for the new card"` on `select.add-card-project` (`src/App.tsx:1226`).
- **T3** → `::placeholder { color: var(--muted); opacity: 1 }`, and
  `:where(input:not([type=checkbox|radio|range|color|file]), select, textarea) { background-color: var(--card); color: var(--text) }`
  (`src/styles.css:27–35`). The tag input is now a `--card` field with a `--muted` placeholder.
- **T4** → `@media (max-width: 640px) { .topbar, .topbar-actions { flex-wrap: wrap } }`
  (`src/styles.css:764`). At 390 px the topbar is three rows: title, board
  select and status; Rename, Share, Activity and New board; Add board and the theme select.
  Guarded by `e2e/themes.mjs` step 6 and the harness's "page h-overflow" column.
- **T5** → `:focus-visible { outline: 2px solid var(--focus); outline-offset: 2px }` (`src/styles.css:22`).
- **T6** → `a { color: var(--link) }` (`src/styles.css:18`).

No token value changed. `themes.test.ts` passes unchanged.

### Before → after (every theme: classic, harbour, cobalt, sea-glass, graphite-ice, night-brass, forest-coral, system dark)
| | before | after (`<theme>/after-1/summary.md`) |
| --- | --- | --- |
| board axe critical (desktop / mobile) | 1(2) / 1(2) | 0 / 0 |
| All view axe critical (desktop / mobile; + Activity) | 2(4) / 2(4) / 2(4) (forest-coral) | 0 / 0 / 0, every theme |
| dialog axe critical / serious | 0 / 0 | 0 / 0 |
| page sideways overflow at 390 | 372 px (762 in 390) | 0 px |
| keyboard steps without a visible focus | 0 | 0 |
| placeholder on the card ground, dark themes | 3.39–3.51:1 (tag input 2.43:1) | 7.21–7.58:1 |
| focus ring colour | Chromium light blue | `--focus` (#0052cc, #AC430E, #1E59CD, #006B50, #70D5ED, #EEC066, #FA9A87) |
| console errors | 0 | 0 |

Shots compared side by side:
- `harbour/after-1/board-mobile.png`: the topbar wraps into three rows inside its `--card` band,
  and the theme select is at the left of row 3. The page doesn't scroll sideways.
- `night-brass/after-1/kbd-21.png`: the tag input is a `--card` field with a `--muted` "add tag…",
  and its focus ring is brass. `pic.png` is a brass link.
- `harbour/after-1/kbd-03.png`: Edit has a 2 px rust ring 2 px off its edge.
- `forest-coral/after-1/board-all-activity-desktop.png`, `night-brass/after-1/board-all-mobile.png`:
  the All view is unchanged apart from the placeholders and the field backgrounds.
- `classic/after-1/*` against `classic/before/*`: the placeholder is #56637a (was #757575), field
  text is `--text` #172b4d (was #000), and the board title's focus ring sits 2 px off. Nothing
  else differs (`mobile-open.png` is pixel-identical).

### Regressed
- None seen. In Classic, field text is #172b4d instead of black, which is the theme's own text colour.

### New findings
- None of severity ≥ 2. T7–T9 (S1) stay open.

### Checks
`deno test src/` (134 passed), `deno check src/index.tsx`; `e2e/run-themes.sh` (with the new 390 px
step), `run-card-modal.sh`, `run-card-markdown.sh`, `run-crud-smoke.sh` and `run-multi-board.sh`
(the All view's add-card select) exit 0. `run-card-markdown.sh` and `run-multi-board.sh` failed once
on a shared machine and passed on the retry. card-markdown failed in its step 3, which has timed
waits for the lazy highlight chunk; only the last lines of its log were kept. multi-board hit a
`waitForURL` timeout in its `?b=nope` step. Neither step touches what changed here.

### Still open
No finding of severity ≥ 2 remains after loop 1, so loop 2 isn't run. Open S1s, for the owner:
T7 (checkbox and slider accent), T8 (white sketch canvas on dark themes, kept on purpose) and T9
(dark project-chip fills).
