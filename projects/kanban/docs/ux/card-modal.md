# UX: the card pop-up

The UX loops of `maintainer/plans/plan-card-view.md` Phase D. Scope: the card pop-up (`dialog.card-modal`,
`src/CardDetail.tsx`, `src/Markdown.tsx`, the card rules in `src/styles.css`) and what it renders,
nothing else on the board. One section per loop. Screenshots live outside the repo under
`/tmp/riftpipe-ux/card-modal/<loop>/`; re-create them with `e2e/run-shot-card-modal.sh`
(`OUT=<dir>`, optional `THEME=<id>` and `SCENES=card,board`).

## Baseline

### Scope
- Users and primary task: a board member opens a card to read it, then edits the description,
  comments or attaches a file. The action that counts: reading and acting on a card without losing
  their place on the board. (Inferred from the plan; nobody has stated users.)
- Template reviewed: the card pop-up, with a long card `tk_ux000001` (h1–h3, 6 paragraphs, a list, a
  table, a quote, a `rust` and a `ts` fence with a 120-char line, a 200-char URL, an attached
  `pic.png` shown inline, a remote image, tags `bug`/`ui`/`ungroomed`, 4 comments: one with code,
  one 600 chars) and an empty card `tk_ux000002`.
- Viewports: 1440×900 (desktop), 768×1024 (tablet), 390×844 (mobile). States shot: open, scroll
  tiles, Edit mode, empty card, the inline image in view; keyboard walk at desktop. Light only
  (dark arrives in Phase E). Writer (editor) role only.
- Evidence: `/tmp/riftpipe-ux/card-modal/baseline/` (`summary.md`, `axe-<vp>.json`,
  `targets-<vp>.json`, `overflow-<vp>.json`, `keyboard.json`, `<vp>-{open,tile-N,edit,empty,images}.png`,
  `kbd-NN.png`, `kbd-esc.png`); F1's evidence in `/tmp/riftpipe-ux/card-modal/baseline-race/`.
  Code at `fc478c3` (steps 1–8). Computed colours and sizes measured with Playwright on the same build.

### Summary
The pop-up reads well as a document: every markdown block renders, nothing overflows the dialog at
any viewport, Esc/backdrop/Back close it and focus returns to the card. The worst problem is a data
bug: closing a card while its description save is in flight and opening another card at once
writes the first card's description into the second (F1, synced to everyone). For the primary task
the layout is the next problem: an empty 728×455 sketch canvas sits between the description and the
comments on every card (F3), Edit turns a long rendered description into a 160 px box that opens at
its end (F4), and the mobile title is cut to its first 34 characters (F5). axe reports two
violations on every viewport (unlabelled title and file input, a code scroller) (F2, F12).

| Severity | Count |
| --- | --- |
| 4 catastrophe | 1 |
| 3 major | 4 |
| 2 minor | 9 |
| 1 cosmetic | 3 |

Primary task walkthrough (desktop, writer): board → click the card title (1 click) → read: the long
card is 2 dialog-heights at 1440 (3 scroll tiles at 390) → **Edit** (1 click) → type in a 160 px box →
**Done** (1 click) → scroll past the sketch to the comment box (the Comments heading is 1,775 px
down the dialog) → type → **Comment** (1 click) → Esc. 4 clicks plus typing. It breaks at F4 (the
editor loses the reader's place), F3 (comments hidden under an empty canvas) and, when the user
moves on quickly, F1.

Information load (desktop, long card): 7 blocks (header, Description, Sketch, Comments, Tags,
Attachments, History), 30 Tab stops, one filled primary button (Comment) competing with a red
outlined Delete card at the top, 5 different button looks (F14), and 4 of 5 History rows repeating
the comments (F15).

### Findings

#### F1 [S4] A late description save lands in the next card that opens
- Where: all viewports · `src/CardDetail.tsx:173` (`await patchCard(props.project, props.id, patch)`
  in `liveSaver`) with `src/App.tsx:1166` (`<Show when={open()}>` passing `open()!.project` and
  `open()!.id` as live getters)
- Heuristic / standard: H5 Error prevention · data integrity
- Problem: Done (and the textarea's blur) start a save loop that re-reads `props.project` and
  `props.id` on every pass. After the modal closes these getters follow `open()`: `null` (the
  `Cannot read properties of null (reading 'project')` page error, 3 per harness run) or the card
  opened next, which then gets the old card's description. Repro: a card with a 3,300-char
  description → Edit → Done → Esc → click another card at once; the other card's `card.md` became
  `# Beta\n\nalpha text alpha text …` in 2 of 3 runs. It syncs to every member.
- Evidence: `baseline-race/{desktop,tablet,mobile}-empty.png` (the first harness run opened the empty
  card straight after Edit → Done → Esc: "An empty card" shows the long card's description),
  `baseline-race/repro.mjs`; `baseline/summary.md` "console errors" (one per close after Edit).
- Fix: bind each `CardDetail` to one card: `<Show when={open()} keyed>{(c) => <CardDetail project={c.project} id={c.id} … />}</Show>`
  in `App.tsx`, so a closed or replaced instance keeps saving to its own card (and never reads
  `null`). Add the repro to `e2e/card-modal.mjs`: Edit → Done → Esc → open another card at once →
  its `card.md` is unchanged and no page error.
- Affects: every card that is edited.

#### F2 [S3] The title and the file picker have no accessible name; two fields are named only by placeholder
- Where: all viewports · `.detail-title` (`CardDetail.tsx:291`), `.attach-input` (`:472`),
  `.tag-input` (`:434`, placeholder "add tag…"), the add-comment textarea (`:407`, "Add a comment…")
- Heuristic / standard: H6 · WCAG 4.1.2, 1.3.1, 3.3.2
- Problem: axe `label` (critical) on `.detail-title` and `.attach-input` at every viewport; a screen
  reader announces "edit text" for the card title. The tag and comment fields lose their only label
  once the user types.
- Evidence: `baseline/axe-desktop.json` (`label`, 2 nodes), same in `axe-tablet.json`, `axe-mobile.json`.
- Fix: `aria-label="Card title"` on `.detail-title`; wrap `.attach-input` in a visible
  `<label class="attach-label">Attach files …</label>`; `aria-label="Add a tag"` on `.tag-input` and
  `aria-label="Add a comment"` on the comment textarea.
- Affects: all cards.

#### F3 [S3] An empty sketch canvas sits between the description and the comments on every card
- Where: all viewports · `<Sketch>` at `CardDetail.tsx:368`; `.sketch-canvas` (`styles.css:505`,
  `width: 100%; aspect-ratio: 16 / 10`)
- Heuristic / standard: H8 Aesthetic and minimalist design · checklist Information load
  (progressive disclosure)
- Problem: the canvas is 728×455 px at 1440 and 358×224 at 390, plus a 7-control toolbar, whether or
  not the card has a sketch. On the empty card the comment box starts at y = 802 of 900
  (`desktop-empty.png`); on the long card the Comments heading is 1,775 px down the dialog
  (`summary.md` layout; `desktop-tile-2.png`), 455 px of it blank canvas (`desktop-tile-1.png`).
- Evidence: `baseline/desktop-empty.png`, `desktop-tile-1.png`, `desktop-tile-2.png`,
  `mobile-empty.png`, `tablet-tile-1.png`.
- Fix: in `CardDetail`, show Sketch as a disclosure: a `Sketch` button that mounts the toolbar and
  canvas when clicked, and that starts open when the card already has strokes. (`e2e/sketch*.mjs`
  then open it first.)
- Affects: all cards, all viewports.

#### F4 [S3] Edit turns a long description into a 160 px box that opens at its end
- Where: all viewports · `.detail-description` (`styles.css:465`, `min-height: 160px`);
  `startEdit` (`CardDetail.tsx:187`)
- Heuristic / standard: H3 User control, H6 Recognition rather than recall · checklist "Rows are
  sized to their content"
- Problem: the rendered description is 1,079 px tall at 1440 (1,289 at 390); Edit replaces it with a 160 px
  (7-line) textarea scrolled to the last lines ("![remote diagram](…)"), so the writer loses the
  place they were reading and edits through a keyhole.
- Evidence: `baseline/desktop-edit.png`, `tablet-edit.png`, `mobile-edit.png` vs `desktop-open.png`.
- Fix: `.detail-description { field-sizing: content; min-height: 160px; max-height: 70dvh; }` (grows
  with the text; browsers without `field-sizing` keep 160 px and the resize handle), and in
  `startEdit` focus with `descEl.setSelectionRange(0, 0)` and `descEl.scrollTop = 0`.
- Affects: every card with more than ~7 lines of description.

#### F5 [S3] On a phone the card title is cut to its first 34 characters
- Where: mobile 390 (wider viewports cut longer titles the same way) · `.detail-title` is a one-line `<input>`
  (`CardDetail.tsx:291`, `styles.css:403`)
- Heuristic / standard: content truth · H1 / H8
- Problem: the 65-char fixture title shows as "Card pop-up review fixture: a long" with no ellipsis
  (613 px of text in a 316 px field, `summary.md` layout); the rest is reachable only by focusing
  the input and moving the caret.
- Evidence: `baseline/mobile-open.png`, `mobile-edit.png`, `mobile-empty.png` (short title, fine).
- Fix: make the title `<textarea class="detail-title" rows="1">` with
  `field-sizing: content; resize: none; overflow: hidden` and Enter = blur (no newlines); the e2e
  read `.detail-title` `.value`, which a textarea keeps.
- Affects: cards with titles over ~34 chars on phones.

#### F6 [S2] Muted text on the grey blocks is under 4.5:1
- Where: all viewports · `--muted #6b778c` (`styles.css:7`) on `--bg #f4f5f7`: `.comment-ts` 12px,
  `.comment-delete` 11px, `.attachment-insert` / `.attachment-delete` 11px, History `.event-when` 12px
- Heuristic / standard: WCAG 1.4.3
- Problem: 4.15:1 (needs 4.5:1). On white, `.detail-label` (12px bold), `.detail-done`,
  `.drawer-close` and the blockquote are 4.52:1, just over. axe reported no `color-contrast`
  violation (1 node "incomplete"), so this was measured from computed styles, not taken from axe.
- Evidence: `baseline/desktop-tile-2.png` (comment heads), `desktop-open.png` (History, attachment
  row); measured `rgb(107,119,140)` on `rgb(244,245,247)`.
- Fix: `--muted: #56637a` in `:root` (6.07:1 on #fff, 5.56:1 on #f4f5f7, 5.14:1 on #ebecf0; the
  value step 14 gives Classic).
- Affects: all cards.

#### F7 [S2] Description text runs 111 characters a line at 14 px
- Where: desktop 1440 · `.detail-description-view` in `.card-main` (728 px); body `font-size: 14px`
  (`styles.css:31`), `.markdown` line-height 1.5 (`styles.css:970`)
- Heuristic / standard: checklist Type and layout (50–75, at most 80 characters; body ≥ 16px) ·
  WCAG 1.4.8 (AAA) as the guide
- Problem: measured 111 characters per line at 14 px in the description at 1440; the 600-char
  comment wraps the same way.
- Evidence: `baseline/desktop-open.png` (paragraph four), `desktop-tile-2.png` (long comment).
- Fix: `.markdown { font-size: 15px; max-width: 75ch; }` (75ch at 15 px ≈ 600 px: about 75 characters;
  code blocks and tables inside follow the same width).
- Affects: desktop; tablet (664 px column) is about 100 characters.

#### F8 [S2] A markdown h1 is as big as the card title
- Where: all viewports · `.markdown h1` 1.25rem / 600 (`styles.css:1002`) = `.detail-title` 1.25rem /
  600 (`styles.css:403`); section labels are `h3` (`CardDetail.tsx` "Description", "Comments", …)
- Heuristic / standard: H8 (hierarchy) · WCAG 1.3.1 (heading order, best practice)
- Problem: "What this card covers" (20 px) reads as a second card title right under the real one.
  The description's `h1`/`h2` also sit under an `h3` section label.
- Evidence: `baseline/desktop-open.png`, `tablet-open.png`, `mobile-open.png`.
- Fix: scale the description's headings under the title: `.markdown h1 { font-size: 1.125rem }`,
  `h2 1rem`, `h3 .9375rem`, `h4–h6 .875rem`; keep the title at 1.25rem.
- Affects: any description with headings.

#### F9 [S2] Two different "Done" controls, 42 px apart
- Where: all viewports, Edit mode · the "Done" checkbox (`CardDetail.tsx:304`, marks the card done)
  and the "Done" button that leaves Edit (`.detail-edit-done`, `:329`)
- Heuristic / standard: H4 Consistency and standards · checklist "an action keeps its name"
- Problem: in Edit mode the header's "Done" (card state) and the description's "Done" (stop editing)
  are the same word for different actions (y = 102 and y = 144 at 1440).
- Evidence: `baseline/desktop-edit.png`, `mobile-edit.png`.
- Fix: label the edit button "Done editing" (class unchanged).
- Affects: writers, in Edit mode.

#### F10 [S2] "Delete card" is the loudest control in the header
- Where: all viewports · `.card-delete` (`CardDetail.tsx:315`; `styles.css:446`, `#c9372c` border
  and text) at the header's top right, 55 px under the close button
- Heuristic / standard: H5 Error prevention · von Restorff, Fitts (destructive next to frequent)
- Problem: the only coloured control in the header is the destructive one, next to ×; it draws the
  eye before the title and Edit. A `confirm()` protects it.
- Evidence: `baseline/desktop-open.png`, `tablet-open.png`, `mobile-open.png`.
- Fix: move it to the end of `.card-side` (after History) as a quiet text button, `--danger`
  colour on hover/focus only (class `.card-delete` kept for the e2e).
- Affects: all cards.

#### F11 [S2] On a phone the close button scrolls away
- Where: mobile ≤ 640 px · `.drawer-close` is `position: absolute` in `.card-modal-body`
  (`styles.css:380`); the full-screen dialog's content is 3,138 px (3.7 screens) on the long card
- Heuristic / standard: H3 User control and freedom
- Problem: after one scroll there is no visible way to close the card (no Esc key on a phone); the
  user must scroll back up or use the browser's Back.
- Evidence: `baseline/mobile-tile-1.png`, `mobile-tile-2.png`, `mobile-tile-3.png` (no ×).
- Fix: at `max-width: 640px`, `.drawer-close { position: sticky; top: .5rem; float: right; z-index: 1;
  background: var(--card); border-radius: 50%; }` (or a sticky `.card-head` row holding it).
- Affects: phones, any card taller than the screen.

#### F12 [S2] A wide code block is a scroll region with no keyboard stop of its own
- Where: all viewports · `pre.md-code` from `codePlugin.renderFence` (`src/markdownPlugins.ts:9`),
  `pre[data-lang="ts"]` 728/956 px at 1440, 358/956 at 390
- Heuristic / standard: WCAG 2.1.1 Keyboard
- Problem: axe `scrollable-region-focusable` (serious) at every viewport. Chromium makes the
  scroller focusable on its own (Tab stop 7, `kbd-07.png`), Safari does not.
- Evidence: `baseline/axe-desktop.json`, `overflow-desktop.json` (`innerScrollers`), `desktop-tile-1.png`.
- Fix: in `codePlugin.hydrate` (`markdownPlugins.ts:11`, after the sanitiser), set
  `el.tabIndex = 0`, `role="region"` and `aria-label` "Code" / "Code, <lang>"; it gets the focus ring
  `pre.md-code:focus-visible { outline: 2px solid var(--accent); }`.
- Affects: descriptions and comments with long code lines.

#### F13 [S2] The same person is "anon" in Comments and "You" in History
- Where: all viewports · `.comment-author` renders the stored author (`CardDetail.tsx:379`; the web
  UI never passes one, so `boardCore.ts:314` stores "anon"); History uses `eventWho` → "You"
- Heuristic / standard: H4 Consistency and standards
- Problem: 4 comments by "anon" next to 4 History rows "You commented" from the same device.
- Evidence: `baseline/tablet-tile-3.png`, `desktop-tile-2.png` with `desktop-open.png`.
- Fix: in the comment head, show the History label of the device that logged the comment's
  `comment.add` event (`eventWho` on the event whose `comment` equals the comment id), falling back
  to the stored author.
- Affects: every comment written in the web UI.

#### F14 [S2] Secondary actions are 11–12 px text in 5 different looks
- Where: all viewports · `.detail-edit` 12px, 33×16 (`styles.css:953`); `.comment-delete`,
  `.attachment-insert`, `.attachment-delete` 11px, 40–44×14; `.tag-remove` "×" 7×15; native grey
  buttons (Sketch toolbar, "Choose Files"); red outline (`.card-delete`); filled blue (Comment)
- Heuristic / standard: H4 · Fitts · WCAG 2.5.8 passes (every small target meets the spacing
  exception, `targets-desktop.json`)
- Problem: Edit, the writer's main action on the description, is a 33×16 px 12 px link; the other
  row actions are 14 px tall. Five button styles in one dialog.
- Evidence: `baseline/targets-desktop.json` (25 targets under 24 px, 0 failing 2.5.8),
  `desktop-open.png`, `desktop-tile-1.png`.
- Fix: one shared secondary button rule for `.detail-edit`, `.detail-edit-done`, `.comment-delete`,
  `.attachment-insert`, `.attachment-delete` and the Sketch toolbar: 13px, `min-height: 24px`,
  `padding: 0 .5rem`, 1px `var(--border)` border, radius 4px, `var(--card)` background.
- Affects: all cards.

#### F15 [S1] History repeats every comment
- Where: all viewports · `.card-history` (`CardDetail.tsx`, History section)
- Heuristic / standard: H8 · checklist Information load
- Problem: 4 of 5 History rows are "You commented", duplicating the Comments list right beside it.
- Evidence: `baseline/desktop-open.png`, `tablet-tile-3.png`.
- Fix: leave `comment.add` out of the card's History (the comment itself is shown), or fold
  consecutive comment rows into one "commented 4×".
- Affects: cards with comments.

#### F16 [S1] The whole dialog wears a focus ring when it opens
- Where: all viewports · `dialog.card-modal` (Chrome focuses the `<dialog>` itself on `showModal()`)
- Heuristic / standard: cosmetic
- Problem: a 2 px blue ring around the entire modal on open (`desktop-open.png` edge), until the
  first Tab.
- Fix: `dialog.card-modal:focus { outline: none; }` (the dialog is a container, not a control;
  every control keeps its ring).
- Affects: all cards.

#### F17 [S1] A remote image doesn't say it isn't shown
- Where: all viewports · `a.md-remote-img` ("🖼 remote diagram", `styles.css` `.md-remote-img::before`)
- Heuristic / standard: H1 Visibility of system status
- Problem: only the `title` tooltip says "Remote image (not loaded)"; the link looks like any link
  and opens an external site in a new tab.
- Evidence: `baseline/desktop-images.png`, `mobile-images.png`.
- Fix: `.markdown .md-remote-img::after { content: " (remote image, not loaded)"; color: var(--muted); }`.
- Affects: descriptions with remote images.

### Automated results (`baseline/summary.md`)

| viewport | tiles | axe critical / serious / moderate / minor (nodes) | targets < 24 px (failing 2.5.8) | h-overflow in dialog | inner h-scrollers |
| --- | --- | --- | --- | --- | --- |
| desktop 1440×900 | 2 | 1(2) / 1(1) / 0 / 0 | 25 (0) | 0 px, 0 elements | 1 |
| tablet 768×1024 | 3 | 1(2) / 1(1) / 0 / 0 | 25 (0) | 0 px, 0 elements | 1 |
| mobile 390×844 | 3 | 1(2) / 1(1) / 0 / 0 | 25 (0) | 0 px, 0 elements | 1 |

- axe: critical `label` (`.detail-title`, `.attach-input`) → F2; serious
  `scrollable-region-focusable` (`pre[data-lang="ts"]`) → F12. Both confirmed on screen. axe left
  `color-contrast` (1 node) and `link-in-text-block` (1 node) "incomplete"; F6 is the measured result.
- Keyboard (desktop): Enter on the board title opens the modal with focus on the dialog; 40 Tabs
  stay in the dialog (one step on the browser chrome, then it wraps); 0 steps without a visible
  focus (checked by pixel diff and by eye on `kbd-01`, `kbd-03`, `kbd-05`, `kbd-07`, `kbd-22`,
  `kbd-28`); Esc returns focus to the card's title on the board (`kbd-esc.png`).
- Console: 3 page errors `Cannot read properties of null (reading 'project')`, one per close after
  Edit → Done, and one in the keyboard pass → F1.
- Layout (long card, desktop / tablet / mobile): content 2,369 / 2,980 / 3,138 px; description
  1,079 / 1,079 / 1,289 px; Comments heading at 1,775 / 1,735 / 1,773 px; sketch canvas 728×455 /
  664×415 / 358×224; title clipped at mobile only; the close button scrolls away at all three.
- Empty card: the empty state ("No description. Click Edit to add one.") shows at all three
  viewports in the final run (`<vp>-empty.png`).

### What works
- Closing: Esc, backdrop, × and Back all close it, Esc in the textarea only leaves Edit, and focus
  returns to the card on the board (`keyboard.json` `focusReturnedToCard: true`).
- Every block of markdown renders, with code highlighted, and nothing overflows the dialog at
  390 px (long URL wraps, code scrolls inside its block).
- Every Tab stop shows a focus indicator.

### Not checked
- Screen reader (no VoiceOver/NVDA pass); 200 % zoom and 320 px reflow; dark themes (Phase E);
  the loading and not-found states; the read-only (Viewer) card; browsers other than Chromium;
  Core Web Vitals. Severities are one evaluator's, not an average of 3 passes.

### Suggested order of work
1. F1: key `CardDetail` to its card in `App.tsx` and add the regression e2e.
2. F2 + F12: labels and the code region, to clear every axe violation.
3. F3 + F4 + F5: Sketch behind a disclosure, the auto-sizing description editor and title.
4. F6 + F7 + F8: the `--muted` token, the reading measure, the heading scale (all in `styles.css`).
5. F9, F10, F11, F13, F14, then the S1s.

## Loop 1

Fixes for the S4 and every S3 (F1–F5), plus F12 so the dialog has no serious or critical axe
violation. Before = `baseline/` (copied to `/tmp/riftpipe-ux/card-modal/loop-1/before/`), after =
`/tmp/riftpipe-ux/card-modal/loop-1/after/`.

### Fixed
- **F1 [S4]** → the card view is keyed to one card: `App.tsx:102` `openCard` (a memo of `open()`
  that changes only when another card, or none, is open) and `App.tsx:1172`
  `<Show when={openCard()} keyed>{(c) => <CardDetail project={c.project} id={c.id} …/>}`. A closed or
  replaced `CardDetail` keeps saving to its own card and never reads `null`. The now-dead
  "leave Edit when the id changes" effect is gone (`CardDetail.tsx`). Regression e2e:
  `e2e/card-modal.mjs:136` step 7 (a 3,300-char description, Edit → Done → Esc → open another card
  at once: its `card.md` is unchanged, it shows no description, no page error).
- **F2 [S3]** → `aria-label="Card title"` (`CardDetail.tsx:309`), a visible
  `<label class="attach-label" for="card-attach-input">Attach files</label>` (`:511`, in
  `.attach-field`, `styles.css:564`), `aria-label="Add a comment"` (`:444`), `aria-label="Add a tag"`
  (`:474`).
- **F3 [S3]** → Sketch is a disclosure: a `.sketch-toggle` button ("Show"/"Hide",
  `aria-expanded`, `CardDetail.tsx:393`) mounts the toolbar and canvas. It starts shown when the card
  has a stroke log from any writer and opens when one arrives (`hasSketch`/`isSketchOf`,
  `Sketch.tsx:128`, `:134`; `CardDetail.tsx:206`). **E2e changed:** `sketch-two-browser.mjs:102`
  `openCard` clicks the toggle when it is collapsed.
- **F4 [S3]** → `.detail-description` has `field-sizing: content; max-height: 70dvh`
  (`styles.css:479`), and `startEdit` focuses without scrolling and puts the caret and scroll at the
  top (`CardDetail.tsx:194`).
- **F5 [S3]** → the title is a one-row `<textarea class="detail-title" rows=1>` with
  `field-sizing: content; resize: none; overflow: hidden` (`styles.css:415`; without field-sizing it
  stays one line, `:420`). Enter blurs it (ends the edit) and a pasted newline becomes a space
  (`CardDetail.tsx:306`). The e2e read `.value`/`inputValue()`, which a textarea keeps.
- **F12 [S2]** → `codePlugin.hydrate` makes every code block `tabindex=0`, `role="region"`,
  `aria-label="Code, <lang>"` (`markdownPlugins.ts:15`), with a focus ring
  `pre.md-code:focus-visible` (`styles.css:1064`). Unit test: `markdownPlugins.test.ts`
  "codePlugin.hydrate makes the block a named keyboard-focusable region".

### Before → after
| | before (`baseline/summary.md`) | after (`loop-1/after/summary.md`) |
| --- | --- | --- |
| axe critical / serious (nodes), each viewport | 1(2) / 1(1) | 0 / 0 |
| targets < 24 px (failing 2.5.8), desktop | 25 (0) | 20 (0) |
| h-overflow in the dialog | 0 | 0 |
| keyboard: steps without visible focus | 0 | 0 |
| Tab stops in the dialog (long card) | 30 | 27 |
| console errors | 3 (`reading 'project'`) | 0 |
| content height desktop / tablet / mobile | 2,369 / 2,980 / 3,138 px | 1,873 / 2,542 / 2,891 px |
| Comments heading from the top, desktop / tablet / mobile | 1,775 / 1,735 / 1,773 px | 1,279 / 1,279 / 1,507 px |
| mobile title | clipped (613 px of text in 316) | fits (2 lines) |

Shots compared side by side:
- `desktop-edit.png`: before, a 160 px box showing the last 4 lines; after, the editor opens at
  `# What this card covers` and fills to 630 px (70dvh), the rest scrolls inside it.
- `mobile-open.png`: the whole title wraps onto 2 lines ("…a long / card with every markdown block").
- `desktop-tile-1.png`: the 455 px blank canvas and 7-control toolbar are replaced by one
  "SKETCH · Show" row; Comments follow straight after the images.
- `desktop-empty.png`: the empty card is 414 px tall instead of filling the screen; the comment box
  is at y = 524 (was 802).
- `kbd-08.png`: the wide `ts` block is a Tab stop with a 2 px ring; `kbd-02.png` the title is
  announced as "Card title".
- `<vp>-empty.png` after Edit → Done → close on the long card: "No description" (F1's race no
  longer happens: its `card.md` stays 16 bytes in every viewport).

### Regressed
- Nothing visible. Every code block is now a Tab stop, also the ones that don't scroll (3 on the
  fixture), see N2.

### New findings
- **N1 [S2] A viewer is offered "Attach files".** All viewports, view-only (Viewer) card ·
  `CardDetail.tsx:511` (`.attach-field` is not inside `<Show when={!ro()}>`, unlike Edit, Insert,
  Delete and the comment form) · H5 Error prevention. A file picked there can't sync. Fix: render
  `.attach-field` only when `!ro()`. (Found in the code; the harness shoots the writer role only.)
- **N2 [S1] Code blocks that don't scroll are Tab stops too.** Desktop, `kbd-07.png` (the `rust`
  block, 728 px wide, no overflow) · H7. Cosmetic: 2 extra stops on the fixture; the role and name
  still help screen-reader navigation.

### Checks
`deno test src/` (128 passed), `deno check src/index.tsx`; `run-card-modal.sh`,
`run-card-markdown.sh`, `run-card-images.sh`, `run-card-links.sh` (first run failed at step 3 on the
ticket in the hash changing relay after the reload, a network flake; passed on the retry),
`run-crud-smoke.sh`, plus `run-sketch.sh` (its e2e changed) and `run-history.sh` (it types into the
title) all exit 0.

### Still open (≥ 2)
F6, F7, F8, F9, F10, F11, F13, F14 (all S2), N1 (S2).

## Loop 2

The S2s of reading and layout (F6–F11) and N1. Before = `loop-1/after` (copied to
`/tmp/riftpipe-ux/card-modal/loop-2/before/`), after = `/tmp/riftpipe-ux/card-modal/loop-2/after/`.

### Fixed
- **F6 [S2]** → `--muted: #56637a` (`styles.css:7`, the value step 14 gives Classic): 6.07:1 on
  #fff, 5.56:1 on #f4f5f7, 5.14:1 on #ebecf0 (was 4.52 / 4.15 / 3.83). A root token, so the board's
  muted text gets it too.
- **F7 [S2]** → `.markdown { font-size: 15px }` and `max-width: 36em` on its `p, ul, ol, blockquote`
  (`styles.css:1037`, `:1047`); code, tables and images keep the column width so wide code scrolls
  no more than before. Counted on `desktop-open.png`: paragraph four's full lines hold 79 and 75
  characters (baseline: 111 at 14 px). A first try with `max-width: 75ch` on the whole block was ~709 px (the
  `ch` of the UI font is wide) and changed nothing, so it was replaced.
- **F8 [S2]** → description headings scale under the 1.25rem title: `h1 1.125rem`, `h2 1rem`,
  `h3 .9375rem`, `h4–h6 .875rem` (`styles.css:1078`).
- **F9 [S2]** → the Edit-mode button reads "Done editing" (`CardDetail.tsx:349`, class unchanged).
- **F10 [S2]** → "Delete card" moved from the header to the end of `.card-side` (after History,
  `CardDetail.tsx:558`), a quiet outlined button in `--muted` that turns `--danger` (new `:root`
  token `#b3261e`, 6.54:1 on #fff) on hover and focus (`styles.css:487`). The `confirm()` stays.
- **F11 [S2]** → × moved out of the header into `.card-modal-bar` (`CardDetail.tsx:285`). Above
  640 px the bar is `display: contents` and × sits in the dialog's corner as before
  (`styles.css:405`); at ≤ 640 px the bar is sticky at the top with the card background and a
  bottom rule, × 40×40 (`styles.css:381`). A first try with a `position: fixed` round × covered the
  comments' Delete buttons while scrolling (`loop-2` first run, `mobile-tile-2.png`), so the bar
  replaced it.
- **N1 [S2]** → `.attach-field` renders only for writers (`CardDetail.tsx:508`). **E2e changed:**
  `card-images.mjs` step 7 now also checks the viewer has no `.attach-input`.
- Also fixed on the way: × had no accessible name beyond "×"; it now has `aria-label="Close card"`
  and `title="Close (Esc)"`. And **F16 [S1]**: × is now the first focusable element while the card
  loads, so `showModal()` focuses it instead of the whole dialog; the 2 px ring around the entire
  modal is gone (`kbd-00.png`: the ring is on ×).

### Before → after
| | before (`loop-1/after/summary.md`) | after (`loop-2/after/summary.md`) |
| --- | --- | --- |
| axe critical / serious, each viewport | 0 / 0 | 0 / 0 |
| targets < 24 px (failing 2.5.8), desktop / tablet / mobile | 20 / 20 / 20 (0) | 20 / 20 / 19 (0) |
| h-overflow in the dialog | 0 | 0 |
| keyboard: steps without visible focus | 0 | 0 |
| focus on open | the `<dialog>` | `button.drawer-close` |
| console errors | 0 | 0 |
| content height desktop / tablet / mobile | 1,873 / 2,542 / 2,891 px | 2,101 / 2,795 / 3,098 px |
| mobile close button | scrolls away | stays in view |

Shots compared side by side:
- `desktop-open.png`: the description's h1 is visibly smaller than the title; prose wraps at
  ~540 px; "Delete card" no longer sits next to ×, it is the last item in the side column, grey.
- `tablet-edit.png`: the edit button reads "Done editing"; the card-state checkbox keeps "Done".
- `mobile-open.png`, `mobile-tile-1..3.png`: a 48 px bar with × stays on top of every tile; the
  comments' Delete buttons scroll under it instead of being covered.
- Comment heads (`desktop-tile-1.png`): timestamps and Delete are darker (#56637a).

### Regressed
- Caught and fixed in this loop: with × outside `.card-modal-body`, the body (positioned, later in
  the DOM) sat on top of it at desktop width, so × looked fine in the shots but a click hit the
  body (`run-card-links.sh` step 5 timed out on `.drawer-close`). `.drawer-close` got `z-index: 1`
  (`styles.css:413`); card-links passes.
- Content is 228 / 253 / 207 px taller (15 px prose, the narrower measure); one more scroll tile at
  no viewport. Accepted: reading comfort is the point of F7.
- The mobile bar takes 48 px of every screen. Accepted for H3 (the only visible way out on a phone).

### New findings
- none of severity ≥ 2.

### Checks
`deno test src/`, `deno check src/index.tsx`; `run-card-modal.sh`, `run-card-markdown.sh`,
`run-card-images.sh`, `run-card-links.sh`, `run-crud-smoke.sh` all exit 0 on the final build.

### Still open (≥ 2)
F13, F14 (S2).

## Loop 3

The last two S2s (F13, F14) and F17 (S1). Before = `loop-2/after` (copied to
`/tmp/riftpipe-ux/card-modal/loop-3/before/`), after = `/tmp/riftpipe-ux/card-modal/loop-3/after/`.
The harness now also shoots the open Sketch toolbar (`<viewport>-sketch.png`, `shot-card-modal.mjs`),
since F14 restyles it and no earlier shot showed it.

### Fixed
- **F13 [S2]** → the comment head shows the label History uses for the device that logged the
  comment's `comment.add` event, falling back to the stored author when no event is known (an old
  comment, a log not yet synced): new pure `commentWho(evs, commentId, viewer)` in `history.ts`
  (unit test `commentWho — the comment.add event's author label, else null`), used at
  `CardDetail.tsx:418`. The card's board-scoped event list is now one `scopedEvents()` shared by
  Comments and History (`CardDetail.tsx:114`). `desktop-tile-1.png`: the four comments read "You",
  as History does.
- **F14 [S2]** → one secondary-button rule (`styles.css:488`): Edit, Done editing, Show/Hide,
  the Sketch toolbar, comment and attachment Delete, Insert, Delete card and the native "Choose
  Files" (`::file-selector-button`) are 13 px text, `min-height: 24px`, `padding: 0 .5rem`, 1 px
  `--border` outline, radius 4, `--card` background, `--muted` border on hover. Comment stays the
  one filled button; Delete card keeps its red hover/focus; the Pen/Eraser `.active` state keeps its
  accent outline. The overrides those buttons carried (`color: var(--link)`, `font-size: 11px|12px`,
  `border: none`) are gone. Tag "×" and "Mark groomed" are tag-chip controls, not row actions, and
  stay as they are.
- **F17 [S1]** → `.md-remote-img::after` adds "(remote image, not loaded)" in `--muted` at 0.875em,
  `inline-block` so the link underline stops at the link text (`styles.css:1173`).

### Before → after
| | before (`loop-2/after/summary.md`) | after (`loop-3/after/summary.md`) |
| --- | --- | --- |
| axe critical / serious, each viewport | 0 / 0 | 0 / 0 |
| targets < 24 px (failing 2.5.8), desktop / tablet / mobile | 20 / 20 / 19 (0) | 10 / 10 / 9 (0) |
| h-overflow in the dialog | 0 | 0 |
| keyboard: steps without visible focus | 0 | 0 |
| console errors | 0 | 0 |
| content height desktop / tablet / mobile | 2,101 / 2,795 / 3,098 px | 2,135 / 2,842 / 3,145 px |
| comment author on a web-UI comment | "anon" | "You" (History's label) |
| button looks in the dialog | 5 | 2 (outlined secondary, filled Comment) |

Shots compared side by side:
- `desktop-open.png`: Edit is an outlined 41×24 button (was a 33×16 blue link); attachment Insert
  and Delete are 24 px tall outlined buttons; "Choose Files" matches them instead of the grey
  native button; Delete card matches too.
- `desktop-tile-1.png`, `mobile-tile-2.png`: comment heads read "You · just now · [Delete]", the
  Delete a 57×24 button.
- `desktop-sketch.png`, `mobile-sketch.png`: Pen (active, blue outline), Eraser, Undo (disabled,
  muted), Export PNG, Save to card share the look; at 390 px the toolbar wraps to two rows.
- `desktop-images.png`: "🖼 remote diagram (remote image, not loaded)".
- The 10 remaining sub-24 px targets are the × (15×26), the Done checkbox, inline links, tag ×,
  Mark groomed, the tag input and the attachment name; all pass 2.5.8 by spacing or as inline.

### Regressed
- Content is 34 / 47 / 47 px taller (24 px rows instead of 14–16 px). Accepted for H4 and Fitts.

### New findings
- none of severity ≥ 2.

### Checks
`deno test src/` (128 passed, 127 before plus `commentWho`), `deno check src/index.tsx`; `run-card-modal.sh`,
`run-card-markdown.sh`, `run-card-images.sh`, `run-card-links.sh`, `run-sketch.sh` (its toolbar is
restyled), `run-history.sh` (Comments and History now share one event list) and
`run-crud-smoke.sh` all exit 0; card-markdown and card-images re-ran on the final CSS.

### Still open
No finding of severity ≥ 2 remains, so the loops stop here. Open S1s: F15 (History repeats every
comment; its fix changes what `history.mjs` asserts for the card History, so it is left for the
owner) and N2 (static code blocks are Tab stops). F16 was fixed in loop 2, F17 here.
