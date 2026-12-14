# Plan: one tree per named board + a local board list per device

(Replaces the multi-board plan, which stays in git history on `kanban-multi-board`.) Paths are relative
to the repo root. Steps 1–25; each step = one commit; the step's card is tagged `named-boards`.

Card: riftpipe/tk_fd90b408. Design: `likec4/riftboard.likec4`, `docs/diagrams/riftboard_architecture.png`
(branch `board-list-design`). Implementation branch: **`named-boards`**, cut from `kanban-multi-board`
at `4893f0c` or later (it already holds the tag-layout and safety-code/name fixes). Every step below
is one commit on `named-boards` (or on a step branch merged into it). The homeserver step (22) is on a
branch `riftboard-named-boards` of the homeserver repo (step 22 says where it starts).

## Decided (supervisor, 2026-12-04; the owner may override)

1. **Scope.** Planned in full: (a) the board model, names, local board lists, the riftboard CLI, the web
   switcher and one native sync process for all boards; the browser keeps **one live session** (switching
   boards reconnects, as a hash change does today) and the All view reads the other boards' local OPFS
   copies read-only; (c) the key store, browser and native; (d) the hal deploy change. (b) a browser
   holding several live sessions at once is **out of scope** (sketch at the end).
2. **Live data.** The deployed tree (hal `/data/boards`, this laptop's `~/boards`) holds one project
   folder `riftpipe/`. A one-shot `riftboard flatten <slug>` moves `<slug>/*` to the tree root
   (copy, then delete), run on one synced device after every peer is upgraded. The tree keeps its link,
   founder and members, and simply becomes board "riftpipe". `flatten` is deleted at the end (step 24).
3. **Name clash.** A device's list is keyed by a **slug** (the folder `~/boards/<slug>/`, the CLI
   argument, the web route `?b=<slug>`). Adding a board whose slug is already on the list asks for a
   local label: the web app prompts (default `<slug>-2`); the native verbs refuse unless `--as <label>`.
   The slug is fixed when the board is added.
4. **Where the name lives.** A synced file at the tree root, **`riftpipe-board.toml`**, holding
   `name = "…"` (generic riftpipe, no kanban code; LWW like any non-`.md` file). When it is missing and
   the board has a `board.md`, the first device that can write creates it from board.md's `# Title`.
   The web app and CLI show and edit that name. **board.md's title follows it**: a rename writes both
   files, so old clients and text editors still see the right title. A link carries `?b=<slug>` so a
   joiner has a slug before anything syncs; without it the slug is `board-<first 8 hex of topic>`.
5. **Native keys on hal.** hal's container has no OS keychain: its key store is 0600 files on the PVC.
   The OS keychain is used only where one exists (macOS `security`; Linux `secret-tool` with a session
   bus).

## Decided in this plan (planner)

- **boardCore keeps its per-board API.** Every op still takes a first argument named `project`; from
  step 5 it means *the board's local slug*, and boardCore gets each board's file API from
  `deps.fsOf(slug)`. Paths inside a board are relative to the board's root (`board.md`, `tickets/<id>/…`).
  The identifier stays `project` to keep the diff mechanical (rename is out of scope).
- **The browser list** is the app's (`src/boardList.ts`), one JSON value under key `riftboard:boards`.
  Phase C keeps it in localStorage (where today's board secret already is); phase D (steps 19, 20) moves
  it and the device/iroh/board secrets into riftpipe-web's sealed store: IndexedDB values encrypted with
  a non-extractable AES-GCM key.
- **Native secrets are sealed with a device master key** held in the OS key store (0600 file on hal),
  only for boards `riftpipe boards` manages (a marker file in the board dir); plain `riftpipe connect`
  keeps today's plaintext files, which the e2e scripts read.
- **Browser "New board" keeps the iroh identity** (today it drops it). All boards this browser founds
  share its EndpointId; the link (secret + address) tells host from joiner per board, as today.
- **Native: one process `riftpipe boards run`, one OS thread per board**, each with its own
  current-thread tokio runtime running the existing `connect_accept` / `connect_dial`. No refactor of
  the mesh code; a board can be stopped by dropping its future.
- **Native list file** `<config>/boards.toml`, `<config>` = `$RIFTPIPE_CONFIG_DIR`, else
  `$XDG_CONFIG_HOME/riftpipe`, else `~/.config/riftpipe`. Board folders default to
  `<boards root>/<slug>`, `<boards root>` = `$RIFTPIPE_BOARDS_DIR`, else `~/boards`. Each entry stores
  its absolute `dir`.
- **Votes are not moved by `flatten`** (a `.wal` log can't be copied as bytes safely). They stay in
  `<slug>/votes.wal`; flatten reports it. The live board has few votes.
- **All view, other boards:** read-only. Their cards show without drag, checkbox or votes; clicking one
  switches to that board and opens the card. Activity in the All view shows the live board's history
  only (labelled with its name).

## Risky parts

- **The live tree (steps 2, 22, 23).** The order is fixed in step 23's runbook: upgrade every peer
  (hal image, this laptop, agent machines, every open browser tab reloaded), *then* flatten once. An
  old web app (image 3) that sees the flattened root board offers its "move it into a project" banner;
  nobody may click it. Between the upgrade and the flatten the new app shows an empty "riftpipe" board,
  so run the flatten right after the upgrade. Back up first (the `riftboard-backup` cronjob and a tarball of `~/boards`, step 23).
- **The folder move on native devices.** Today the tree *is* `~/boards` (and `/data/boards` on hal).
  The new layout wants it at `~/boards/riftpipe/`. Moving a live tree must happen with its sync process
  stopped; step 22's init container and step 23's laptop commands do it.
- **Key migration (steps 18, 19).** Moving secrets out of localStorage / dot-files must never lose
  one: write the sealed copy, read it back and compare, *then* delete the plaintext. Two tabs unlocking
  at once must agree on one AES key (IndexedDB `add`, not `put`). If WebCrypto or IndexedDB is missing,
  keep today's localStorage behaviour and say so in the console.
- **Browser switch (step 13)** is the largest UI change; it is `executor: pi`.
- **Multi-session wasm** (several live boards in one tab) is not attempted; see the sketch.

## Executors

Each step says `executor: agy` (concrete, no judgement left; runs headless in its own worktree, no
network, can't ask questions) or `executor: pi` (needs judgement, a security review or the
supervisor). Card tags: `named-boards` plus `agy` or `pi`.

**Before launching an agy step the supervisor prepares its worktree** (agy's sandbox has no network):

```bash
git -C <repo> worktree add -b agy/step-N ../riftpipe-agy-step-N named-boards
cd ../riftpipe-agy-step-N/projects/kanban && deno install && ./run.sh build   # deno deps + wasm pkg + bundle
cd ../../ && cargo fetch                                                     # native deps (only for Rust steps)
cd web && cargo fetch && cd ..                                               # wasm-crate deps (only for web/ steps)
```

Every agy brief adds: use `CARGO_NET_OFFLINE=true` for cargo; run git from the worktree root without
`git -C`; stage by directory (`git add src tests core projects/kanban web deploy docs` — only the ones the
step touched) and check `git status` shows nothing else; one commit with the message given; no push,
merge, rebase, stash, reset or branch switch. **A hook blocks any shell command containing the name of
the default branch** — that includes the file name of `src/` + the binary's entry file: edit it with the
edit tool, never name it in a shell command (no `git add` / `cat` / `sed` of it by name). E2E and headless-wasm checks need the network (n0 relays, chromedriver,
playwright): they are listed under **post-merge check (pi)** and the supervisor runs them after merging.

## Commands

- Unit tests (app): `cd projects/kanban && deno test src/` — all pass.
- CLI tests: `cd projects/kanban && deno test --allow-read --allow-write --allow-env cli/` — all pass.
- Type-check: `cd projects/kanban && deno check src/index.tsx cli/riftboard.ts` (needs the wasm pkg:
  `./run.sh build`; rebuild it after any `web/` step).
- Native: `CARGO_NET_OFFLINE=true cargo test --lib` and `cargo test --test <name>` from the repo root;
  `cargo clippy --all-targets -- -D warnings` must stay clean.
- wasm crate compile: `cd web && CARGO_NET_OFFLINE=true cargo check --target wasm32-unknown-unknown`
  (with `CC_wasm32_unknown_unknown`/`AR_wasm32_unknown_unknown` set as in `e2e/run-crud-smoke.sh`).
- Headless wasm tests (pi, network): `bash web/test-headless.sh <filter>` — both suites `test result: ok`.
- E2E regression set (pi, network), from `projects/kanban`:
  `for t in crud-smoke history quarantine wal-votes sketch delete-sync; do bash e2e/run-$t.sh 2>&1 | tail -2; done`
  — each ends `== exit: 0 ==`.

## Parallelism

- **Group A (independent, start together):** steps 1, 2, 3, 4, 6, 11, 12.
- Step 5 needs 1 and 2 (2 and 5 both edit `cli/riftboard.ts`). Step 7 needs 3 and 6. Step 8 needs 7. Step 9 needs 7. Steps 8 and 9 touch different
  functions of `src/main.rs` — run them one after the other, not in parallel.
- Step 10 needs 1, 2 and 5 (it edits `cli/riftboard.ts`, which 2 also edits — run after 2).
- Step 13 needs 4, 5, 10, 11, 12. Then 14 and 15 in parallel (both e2e, different files: 14 edits the
  existing scripts, 15 adds `board-list.mjs` + its runner). Step 16 after 14 and 15.
- Phase D: step 17 needs 8; 18 needs 17. Step 19 needs 13; 20 needs 19. The native chain (17→18) and
  the browser chain (19→20) run in parallel.
- Step 21 (image) needs 8, 9, 13, 18. Step 22 (homeserver) needs 21's tag. Step 23 (runbook, pi) needs
  22 merged. Step 24 after 23. Step 25 (docs) last.

---

# Phase A — one board per tree, with a name

## Step 1 — `riftpipe-board.toml` in the app: parse and render the board name

executor: agy · needs: — · parallel group A

Files (new): `projects/kanban/src/boardName.ts`, `projects/kanban/src/boardName.test.ts`.

Change — `boardName.ts` exports exactly:

```ts
/** The synced file at a board's tree root that holds its name (generic riftpipe, LWW). */
export const BOARD_NAME_FILE = "riftpipe-board.toml";
export const MAX_BOARD_NAME = 80;
/** A name as the user typed it → the stored name: trimmed, inner whitespace runs (incl. newlines)
 *  collapsed to one space. Throws Error("a board needs a name") when empty, and
 *  Error(`a board name has at most ${MAX_BOARD_NAME} characters`) when longer. */
export function cleanBoardName(raw: string): string;
/** The file's text for `name` (already clean): exactly `name = "<escaped>"\n`, escaping `\` as `\\`
 *  and `"` as `\"`. */
export function boardNameToml(name: string): string;
/** The name in a riftpipe-board.toml text, or null: the first line matching
 *  /^\s*name\s*=\s*"((?:[^"\\]|\\.)*)"\s*(#.*)?$/, unescaping `\\` → `\` and `\"` → `"`
 *  (any other `\x` → `x`); null when no line matches or the name is blank after trimming. */
export function parseBoardName(text: string): string | null;
```

Tests (`Deno.test`, one per bullet): round trip `parseBoardName(boardNameToml(n)) === n` for
`riftpipe`, `Client "X"`, `a\b`; `cleanBoardName("  My   Board\n")` → `My Board`; empty and 81-char
names throw; `parseBoardName` ignores other keys and comments (`# x\nfoo = 1\nname = "B" # c\n` → `B`),
returns null for `name = ""`, for `name = 'single'` and for an empty file.

Verify: `cd projects/kanban && deno test src/boardName.test.ts` passes, then `deno test src/` passes.

Commit: `kanban: riftpipe-board.toml — parse and render a board's synced name`

## Step 2 — `riftboard flatten <slug>`: move a project folder to the tree root

executor: agy · needs: — · parallel group A

Files: new `projects/kanban/src/flatten.ts`, new `projects/kanban/src/flatten.test.ts`; edit
`projects/kanban/cli/riftboard.ts` (USAGE, flag tables, one new `case`), `projects/kanban/cli/riftboard.test.ts`
(new tests only).

Change — `flatten.ts` (no import from boardCore; works on one tree-level file API):

```ts
import type { BoardFs } from "./boardCore.ts";
export interface FlattenResult { cards: number; files: number; kept: string[]; votesLeft: boolean }
/** Move project `slug`'s files (`<slug>/…`) to the tree root, for a tree that should become one
 *  board. Copy-then-delete, file by file. Rules per source file:
 *  - `<slug>/board.md`: always copied over the root `board.md` (it is the board being moved in);
 *  - `<slug>/events/<f>.jsonl`: to `events/<f>.jsonl`, or — when that exists or is deleted — to
 *    `events/<f without .jsonl>.from-<slug>.jsonl` (an immutable extra file: readers read every
 *    `*.jsonl`, segment numbering ignores the name), so no history is lost;
 *  - `<slug>/votes.wal`: left in place (`votesLeft`); `<slug>/migrated-from-root.toml`: removed;
 *  - anything else: a destination that already exists or is deleted (a tombstone) is never
 *    overwritten — the source is still removed and its root path listed in `kept`.
 *  Order: every `tickets/<id>/` (all its files copied, then its sources removed, card.md source
 *  removed LAST), then every other file except board.md, then board.md (copied last so a peer that
 *  sees the root board.md already has the cards). Logs `board.flatten` {from: slug, cards} to the
 *  root log via `logEvent(kind, data, "")`. Throws Error(`no project “${slug}” in this tree`) when
 *  `<slug>/` lists nothing. */
export async function flattenProject(
  fs: BoardFs,
  slug: string,
  logEvent: (kind: string, data: Record<string, unknown>, project: string) => Promise<void>,
): Promise<FlattenResult>;
```

Walk files recursively with `fs.list` + `fs.isFile` (skip names starting with `.`); copy with
`fs.readBytes` → `fs.writeBytes`; "exists" = `fs.isFile(dst) || fs.isDeleted(dst)` (`isDeleted`/`isFile`
are optional on BoardFs: treat a missing one as `false`). `cards` counts
ticket dirs whose `card.md` was copied. `files` counts all copied files.

CLI (`cli/riftboard.ts`): add value flag `--tree` (`FLAG_KEY.tree = "tree"`, `VALUE_FLAGS`, `Flags.tree?:
string`). New case `"flatten"`: needs author (`needAuthor()`), exactly one positional slug, tree dir =
`flags.tree ?? resolved.dir`; run `flattenProject(denoFs(treeDir), slug, logEvent)` where `logEvent` is
built like the existing one but over `denoFs(treeDir)`; print
`moved <cards> cards (<files> files) from <slug>/ to the tree root` then, if any, `kept (already at the
root): <paths joined by ", ">` and, if `votesLeft`, `votes stay in <slug>/votes.wal (not moved)`.
USAGE line under "projects": `flatten <slug> [--tree <dir>]   move project <slug> to the tree root —
ONE device, while synced, after every peer is upgraded`.

Tests: `flatten.test.ts` over `memFs()` from `src/memFs.ts` (as `src/boardCore.test.ts` uses it): a project with 2 cards (one with a comment and an attachment) and a
votes.wal → after flatten root `board.md`, `tickets/<id>/card.md`, `…/comments/*`, `…/attachments/*`
equal the originals, `<slug>/` lists only `votes.wal`, result `{cards: 2, votesLeft: true}`; a root
`tickets/<id>/card.md` that already exists is kept and listed; an existing root `board.md` is
overwritten; `<slug>/events/d1.jsonl` with a root `events/d1.jsonl` already there lands as
`events/d1.from-<slug>.jsonl` and the root file is unchanged; an unknown slug throws.
`cli/riftboard.test.ts`: on `makeFixture()`, `flatten alpha --author t` exits 0, the root `board.md` starts
`# Alpha`, `riftboard` reading `alpha/` afterwards lists no cards.

Verify: `cd projects/kanban && deno test src/ && deno test --allow-read --allow-write --allow-env cli/ && deno check cli/riftboard.ts`.

Commit: `riftboard flatten: move a project folder to the tree root (one-off, for the switch to one board per tree)`

## Step 3 — riftpipe: the board name file, natively

executor: agy · needs: — · parallel group A

Files: new `src/boards/mod.rs`, new `src/boards/meta.rs`; edit `src/lib.rs` (add `pub mod boards;`).

Change — `src/boards/mod.rs`: `pub mod meta;` (step 6 adds `pub mod list;`). `meta.rs`:

```rust
//! `riftpipe-board.toml`: a board's synced name, at its tree root (LWW like any non-.md file).
pub const BOARD_FILE: &str = "riftpipe-board.toml";
pub const MAX_NAME: usize = 80;
/// Trim, collapse whitespace runs to one space; Err on empty or > MAX_NAME chars.
pub fn clean_name(raw: &str) -> Result<String, String>;
/// `name = "<toml basic string>"\n` (use `toml::Value::String(name).to_string()` for the quoting).
pub fn render(name: &str) -> String;
/// The `name` string of a TOML text; None when unparseable, missing, not a string, or blank.
pub fn parse(text: &str) -> Option<String>;
/// `parse` of `<dir>/riftpipe-board.toml`, None if absent.
pub fn read_name(dir: &std::path::Path) -> Option<String>;
/// Write `<dir>/riftpipe-board.toml` with `name` unless the file exists. Returns whether it wrote.
pub fn write_name_if_absent(dir: &std::path::Path, name: &str) -> std::io::Result<bool>;
```

Unit tests in `meta.rs` (`#[cfg(test)]`): render/parse round trip for `riftpipe`, `Client "X"`, `a\b`;
`parse` of the TS format `name = "B" # c` → `B`; `parse("")` and `parse("name = 3")` → None;
`write_name_if_absent` in a `std::env::temp_dir()` subdir writes once then returns false.

Verify: `CARGO_NET_OFFLINE=true cargo test --lib boards::meta` passes; `cargo clippy --all-targets -- -D warnings` clean.

Commit: `boards: riftpipe-board.toml, a board's synced name (generic)`

## Step 4 — riftpipe-web: read another board's local copy

executor: agy · needs: — · parallel group A · post-merge check (pi): `bash web/test-headless.sh file::` and `opfs::`

Files: `web/src/opfs.rs`, `web/src/file.rs`, `web/src/tree_sync.rs` (one function).

Change:
- `opfs.rs`: add `async fn board_root_existing(topic: &[u8; 32]) -> Option<FileSystemDirectoryHandle>`
  (like `board_root` but `subdir(.., false)` for both levels: never creates a dir). Add
  `pub(crate) async fn read_path_bytes_in(topic, path) -> Option<Vec<u8>>`,
  `pub(crate) async fn list_path_in(topic, path) -> Vec<String>` and
  `pub(crate) async fn path_is_file_in(topic, path) -> bool`, all over `board_root_existing` (copy the
  bodies of `read_path_bytes`, `list_path`, `path_is_file`, swapping the root lookup). Leave the existing
  functions unchanged.
- `tree_sync.rs`: split `wal_entries_json` — the `None` branch (read file, `riftpipe_core::wal::parse_lines`,
  map) becomes `pub(crate) async fn wal_entries_json_in(topic: [u8; 32], path: String) -> String`
  reading with `opfs::read_path_in`; `wal_entries_json` calls it with `active_board()` in that branch.
- `file.rs`: new exports, each taking `board: String` = the topic as 64 hex chars (an invalid hex →
  `None` / `[]` / `false` / `"[]"`):
  - `#[wasm_bindgen(js_name = readFileIn)] pub async fn read_file_in(board: String, path: String) -> Option<String>`
  - `readFileBytesIn(board, path) -> Option<Vec<u8>>`, `listDirIn(board, path) -> Vec<String>`,
    `isFileIn(board, path) -> bool`
  - `walEntriesIn(board, path) -> String`: when `board` is the active board, the same as `walEntries`;
    otherwise `wal_entries_json_in`.
  - `#[wasm_bindgen(js_name = linkTopic)] pub fn link_topic(link: String) -> Option<String>`: the topic
    hex of a ticket (`crate::iroh_link::parse_ticket` → `topic_from_secret`), accepting a full URL (take
    the text after the last `#`); None if it doesn't parse.
  Put a private `fn topic_from_hex(s: &str) -> Option<[u8; 32]>` in `file.rs`. Doc comment on each:
  "read-only; never creates the board's directory".
- Tests (`#[wasm_bindgen_test]` in `file.rs`'s test module, or create one following `opfs.rs`'s): write
  `a/b.md` = "x" into board A with `opfs::write_path_in`, then `read_file_in(hexA, "a/b.md") == Some("x")`,
  `list_dir_in(hexA, "a") == ["b.md"]`, `is_file_in(hexA, "a/b.md")`, `read_file_in(hexB, "a/b.md") == None`,
  `list_dir_in("zz", "")` empty, and `link_topic` of a ticket made with `iroh_link::ticket_of` equals the
  hex of `topic_from_secret(secret)`.

Verify (agy): `cd web && CARGO_NET_OFFLINE=true cargo check --target wasm32-unknown-unknown --tests` compiles
with no warnings; `cd projects/kanban/wasm && CARGO_NET_OFFLINE=true wasm-pack build --target web --out-dir pkg`
succeeds and `grep -c "readFileIn\|listDirIn\|walEntriesIn\|linkTopic" pkg/kanban_wasm.d.ts` ≥ 4.

Commit: `web: read another board's local copy (readFileIn, listDirIn, isFileIn, walEntriesIn) and linkTopic`

## Step 5 — boardCore: each board through its own file API (layout unchanged)

executor: agy · needs: 1, 2 (both 2 and 5 touch `cli/riftboard.ts`)

Files: `projects/kanban/src/boardCore.ts`, new `projects/kanban/src/boardFs.ts`, `projects/kanban/src/board.ts`,
`projects/kanban/cli/riftboard.ts` (the `createBoard` call only), `projects/kanban/src/CardDetail.tsx`
(the `readAttachment` call only), `projects/kanban/src/boardCore.test.ts`, `projects/kanban/cli/riftboard.test.ts`
(the `createBoard` call in `makeFixture` only).

A pure refactor: the files on disk and every test result stay the same.

- `boardFs.ts`: `export function subdirFs(fs: BoardFs, dir: string): BoardFs` — every method maps its
  path `p` to `p === "" ? dir : \`${dir}/${p}\`` and calls `fs`'s method (`isDeleted`/`isFile` forward when
  present).
- `boardCore.ts`:
  - `BoardDeps` gains `fsOf(project: string): BoardFs` — "the file API of board `project`, paths relative
    to that board's root". `deps.fs` stays (tree level; used only by `listProjects`, `createProject`,
    `renameProject`, `getAllBoards`, `hasRootBoard`, `migrateRootBoard`, which stay unchanged).
  - `ticketsOf(project)` → `new Table(deps.fsOf(project), { ...TICKETS, dir: "tickets" })`.
  - `tp(project, id, rel?)` becomes `tp(id, rel?)` → `rel ? \`tickets/${id}/${rel}\` : \`tickets/${id}\``.
  - Every per-board read/write (`metaText`, `migrateLegacyMeta`, `boardText`, `readCard`,
    `readCardIfPresent`, `allCards`, `getCardDetail`, `readComments`, `addCard`, `patchCard`, `editCard`,
    `addComment`, `filesUnder`, `deleteCard`, `cleanLeftovers`, `listAttachments`, `addAttachment`,
    `deleteAttachment`, `deleteComment`) uses `deps.fsOf(project)` with board-relative paths instead of
    `fs` + `projectPath(project, …)`. `filesUnder` takes `(project, dir)`.
  - `listAttachments` returns board-relative `path`s; `readAttachment(path)` becomes
    `readAttachment(project: string, path: string)` reading `deps.fsOf(project).readBytes(path)`.
    Update the call in `CardDetail.tsx` (`readAttachment(props.project, path)` — the component's
    attachment item has `project` in its props).
  - `boardText(project)` falls back to `boardMd(project, DEFAULT_COLUMNS)` as today.
- `board.ts`: pass `fsOf: (p) => subdirFs(treeFs, p)` where `treeFs` is the object it passes as `fs`
  today (hoist it to a `const treeFs`); `subdirFs` gets `isValidProjectSlug(p)` checked first — throw
  `new Error(\`invalid project “${p}”\`)` like `projectPath` does.
- `cli/riftboard.ts` and the fixture in `cli/riftboard.test.ts`: the same `fsOf` over their `fs`.
- `boardCore.test.ts`: its `createBoard` calls get the same `fsOf`; no assertion changes.

Verify: `cd projects/kanban && deno test src/ && deno test --allow-read --allow-write --allow-env cli/ && deno check src/index.tsx cli/riftboard.ts`
— the same test counts as before, all passing.

Commit: `kanban boardCore: every board through its own file API (deps.fsOf) — layout unchanged`

# Phase B — the native board list and one sync process

## Step 6 — riftpipe: the board list model (`boards.toml`)

executor: agy · needs: — · parallel group A (touches only new files + one line in `src/boards/mod.rs`;
if step 3 isn't merged yet, create `src/boards/mod.rs` and the `pub mod boards;` line in `src/lib.rs`
here too, and let whoever merges second keep both `pub mod` lines)

Files: new `src/boards/list.rs`; `src/boards/mod.rs` (`pub mod list;`).

Change — `list.rs`:

```rust
//! This device's board list: which boards it keeps in sync and where. Local, never synced.
//! `<config>/boards.toml`, mode 0600.
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role { Host, Join }
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardEntry {
    pub slug: String,
    pub dir: std::path::PathBuf,           // absolute
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,            // host: "restricted" | "viewer" | "editor"
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restricted: bool,                  // join: sign writes, ask to join
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_name: Option<String>,      // join + restricted: name on the join request
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,              // join: the mesh ticket (hex). Secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,              // last synced name seen (display cache only)
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardList {
    pub version: u32,                      // 1
    #[serde(default, rename = "board")]
    pub boards: Vec<BoardEntry>,
}
#[derive(Debug, PartialEq, Eq)]
pub enum AddError { InvalidSlug(String), Taken(String), DirInUse { slug: String }, SameLink { slug: String } }
impl std::fmt::Display for AddError { /* messages below */ }

pub const LIST_FILE: &str = "boards.toml";
pub const MAX_SLUG: usize = 40;
/// $RIFTPIPE_CONFIG_DIR, else $XDG_CONFIG_HOME/riftpipe, else $HOME/.config/riftpipe.
pub fn config_dir() -> std::path::PathBuf;
/// $RIFTPIPE_BOARDS_DIR, else $HOME/boards.
pub fn boards_root() -> std::path::PathBuf;
pub fn list_path() -> std::path::PathBuf;          // config_dir()/boards.toml
/// ^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$ and at most MAX_SLUG chars (the web app's rule).
pub fn is_valid_slug(s: &str) -> bool;
/// ASCII-lowercase; every run of non-[a-z0-9] chars → one '-'; trim '-'; cut to MAX_SLUG; trim '-'.
pub fn slugify(name: &str) -> String;
/// The default slug for a link that carries none: `board-<first 8 hex chars of topic>`.
pub fn fallback_slug(topic: &[u8; 32]) -> String;
/// A `<dir|slug>` argument: an existing directory as given; else the dir of the list entry `slug`;
/// else the argument unchanged.
pub fn resolve_dir(arg: &str) -> std::path::PathBuf;
impl BoardList {
    pub fn new() -> Self;                                         // version 1, empty
    /// Absent file → empty list. Unparseable → io::ErrorKind::InvalidData with the toml error.
    pub fn load(path: &std::path::Path) -> std::io::Result<Self>;
    /// Create the parent dir (0700), write `<path>.tmp` with mode 0600, rename over `path`. The text is
    /// "# riftpipe board list — this device only, never synced. Managed by `riftpipe boards`.\n" +
    /// toml::to_string(self).
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()>;
    pub fn get(&self, slug: &str) -> Option<&BoardEntry>;
    /// Checks in this order: InvalidSlug, Taken (same slug), DirInUse (same dir), SameLink (same Some(link)).
    pub fn add(&mut self, e: BoardEntry) -> Result<(), AddError>;
    pub fn remove(&mut self, slug: &str) -> Option<BoardEntry>;
}
```

Display texts: `InvalidSlug(s)` → `“{s}” can't name a board folder — use a-z, 0-9 and inner dashes, at
most 40`; `Taken(s)` → `a board “{s}” is already on this device — pass --as <label>`; `DirInUse{slug}` →
`that folder already belongs to board “{slug}”`; `SameLink{slug}` → `this board is already on this
device as “{slug}”`.

Unit tests: save → load round trip of a host and a join entry (optional fields omitted when empty);
the saved file is mode 0600 (unix); the text starts with the header comment; load of a missing file is
empty; load of `version = 1\n[[board]]\nslug = 3` is InvalidData; each AddError; `slugify("Client X!")`
→ `client-x`; `is_valid_slug` rejects `-a`, `A`, `a_b`, 41 chars; `fallback_slug([0xab; 32])` →
`board-abababab`; `resolve_dir` with `RIFTPIPE_CONFIG_DIR` set to a temp dir holding a list with slug
`alpha` (dir `/x/alpha`) → `/x/alpha`, and an existing dir path → itself. Tests that set env vars hold a
`static ENV_LOCK: std::sync::Mutex<()>` so they don't race.

Verify: `CARGO_NET_OFFLINE=true cargo test --lib boards::list`; clippy clean.

Commit: `boards: this device's board list (boards.toml, 0600) — model, slugs, load/save`

## Step 7 — `riftpipe boards list|host|join|remove|link`

executor: agy · needs: 3, 6

Files: new `src/boards/cmd.rs` (+ `pub mod cmd;` in `src/boards/mod.rs`); `src/sync/mesh.rs` (gains the
ticket codec); `src/main.rs` (dispatch + the codec moves out); new `tests/boards_cli.rs`.

Change:
- Move `encode_mesh_ticket` and `decode_mesh_ticket` from `src/main.rs` to `src/sync/mesh.rs` as
  `pub fn encode_ticket(secret: &[u8; 32], addr: &iroh::EndpointAddr) -> String` and
  `pub fn decode_ticket(s: &str) -> Option<([u8; 32], iroh::EndpointAddr)>` (same bodies, same docs).
  `src/main.rs` calls them instead (`connect_accept`, `connect_dial`).
- `cmd.rs`: `pub fn run(args: &[String]) -> i32` for `riftpipe boards <verb> …` (`args[0]` = binary,
  `args[1]` = "boards"). Its own tiny flag parser: value flags `--name --dir --access --as --request-name
  --web`, bool flags `--restricted --json`. Verbs:
  - `list [--json]`: one line per entry, sorted by slug: `format!("{:<20} {}  {}  {}", slug, name, role,
    dir)`, name = `meta::read_name(&dir)` else `entry.name` else `(no name yet)`; role `host`/`join`.
    `--json`: one JSON object per line `{"slug","name","role","dir"}` (name null when none). Empty list:
    stderr `no boards on this device yet — riftpipe boards host <slug> | join <link>`, exit 0.
  - `host <slug> [--name N] [--dir D] [--access restricted|viewer|editor]`: slug valid (else exit 2
    with the InvalidSlug text); dir = `--dir` (made absolute against the cwd) else `boards_root()/slug`;
    `--access` checked with `riftpipe_core::epoch::AccessMode::parse`; name = `meta::clean_name(N or slug)`;
    load the list, `add` (on Err print it, exit 1) BEFORE touching the disk; then `create_dir_all(dir)`,
    `meta::write_name_if_absent`, `riftpipe::sync::mesh::load_or_create_host(&dir, false)` (resumes an
    existing `.riftpipe-host`); save the list; print `hosting board “<slug>” in <dir> — riftpipe boards run
    keeps it in sync`.
  - `join <link> [--as <slug>] [--dir D] [--restricted] [--request-name N]`: ticket = text after the last
    `#` of `<link>`; `decode_ticket` must succeed (else exit 2 `not a board link`). Slug = `--as`, else
    the `b` query parameter of `<link>` when it parses as a URL and is a valid slug, else
    `fallback_slug(topic_from_secret(secret))`. Entry `{role: Join, link: Some(ticket), restricted,
    request_name}`; `add` (Taken → the message tells about `--as`; exit 1); `create_dir_all(dir)`; save;
    print `joined board “<slug>” in <dir> — riftpipe boards run keeps it in sync`.
  - `remove <slug>`: remove from the list (unknown → exit 1 `no board “<slug>” on this device`); save;
    print `removed “<slug>” from this device's list; its files stay in <dir>`. Never deletes files.
  - `link <slug> [--web <origin>]`: host → the text of `<dir>.ticket` (the sidecar `connect --accept`
    writes; missing → exit 1 `no ticket yet — run riftpipe boards run first`); join → `entry.link`.
    With `--web`: print `<origin without trailing />/?b=<slug>#<ticket>`, else the ticket alone.
  - anything else: usage text listing the verbs (incl. `run` and `status`, steps 8), exit 2.
- `src/main.rs` `main()` match: add `"boards" => std::process::exit(riftpipe::boards::cmd::run(&args)),`
  next to `"query"`; add `boards` to the help text where the other verbs are listed.
- `tests/boards_cli.rs` (copy the binary-runner pattern of `tests/query_cli.rs`, with
  `env("RIFTPIPE_CONFIG_DIR", cfg)` and `env("RIFTPIPE_BOARDS_DIR", root)` on every command): `host alpha
  --name "Alpha One"` → exit 0, `root/alpha/riftpipe-board.toml` parses to `Alpha One`,
  `root/alpha/.riftpipe-host` exists, `cfg/boards.toml` mode 0600; `list` prints a line starting `alpha`
  containing `Alpha One  host`; `host alpha` again → exit 1; `join` with a ticket built by
  `riftpipe::sync::mesh::encode_ticket` (secret `[7u8; 32]`, an address built the way `tests/mesh.rs`
  builds one) and link `https://x/?b=client-x#<ticket>` → slug `client-x`; the same link again with
  `--as other` → exit 1 (`already on this device as “client-x”`); `join` without `?b=` → slug
  `board-` + 8 hex; `remove client-x` keeps `root/client-x/`; `link client-x --web https://w/` prints
  `https://w/?b=client-x#<ticket>`.

Verify: `CARGO_NET_OFFLINE=true cargo test --test boards_cli && cargo test --lib`; clippy clean.

Commit: `riftpipe boards: list, host, join, remove, link — this device's board list from the command line`

## Step 8 — `riftpipe boards run`: one process syncs every board on the list

executor: agy · needs: 7 · post-merge check (pi): `cargo test --test boards_cli -- --include-ignored`,
then by hand: `riftpipe boards host a`, `riftpipe boards host b`, `riftpipe boards run`; open each
`riftpipe boards link <slug> --web http://127.0.0.1:5173` in a browser tab running `./run.sh`; a card made
in each tab lands in `~/boards/<slug>/tickets/` (and only there).

Files: `src/main.rs` (new fns `boards_run`, `board_thread`; `Opts` derives); `src/boards/cmd.rs` (`status`
verb + `RunStatus` type); `tests/boards_cli.rs` (one ignored test).

Change:
- `#[derive(Clone, Default)]` on `struct Opts` in `src/main.rs`.
- `src/boards/cmd.rs`: `pub const RUN_STATUS_FILE: &str = "boards-run.json";`
  `#[derive(Serialize, Deserialize, Clone)] pub struct BoardRunState { pub state: String /* "running" |
  "retrying" */, pub since: u64, pub error: Option<String> }` and
  `#[derive(Serialize, Deserialize, Default)] pub struct RunStatus { pub pid: u32, pub ts: u64, pub boards:
  std::collections::BTreeMap<String, BoardRunState> }`. Verb `status`: read `config_dir()/boards-run.json`;
  missing → exit 1 `riftpipe boards run isn't running here`; print `boards run pid <pid>, updated <n>s ago`
  (stderr warning when > 30 s: `stale — is it still running?`) and one line per board
  `<slug padded 20> <state> since <n>s<, error: …>`.
- `src/main.rs`: before the `"boards"` arm add
  `"boards" if args.get(2).map(String::as_str) == Some("run") => boards_run(&args).await,`.
  `async fn boards_run(args: &[String])`:
  1. `let opts = parse(args)` (its `pos` is ignored) — for `--discovery`/`--pkarr-relay`/`--direct-dht`;
     check `discovery_config(&opts)` once (exit 2 on Err).
  2. Single instance: if `boards-run.json` exists with `pid != std::process::id()` and `ts` < 15 s old,
     print `riftpipe boards run is already running (pid N)` and exit 1.
  3. `status: Arc<Mutex<RunStatus>>`; `running: HashMap<String, (BoardEntry, tokio::sync::oneshot::Sender<()>)>`.
  4. Loop with `tokio::time::interval(5 s)`, `tokio::select!` against `tokio::signal::ctrl_c()` and
     `tokio::signal::unix::signal(SignalKind::terminate())` (`#[cfg(unix)]`) — on a signal remove
     `boards-run.json` and `std::process::exit(0)`. Each tick: `BoardList::load(&list_path())` (Err →
     `eprintln!("[boards] can't read <path>: <e> — keeping the boards running")` and skip the diff);
     for each running slug whose entry is gone or differs (compare with `name` set to None on both) →
     send on its stop channel, remove it and its status entry; for each entry not running → spawn
     (below). Then set `ts`/`pid` and write `boards-run.json` (serde_json, write `.tmp` + rename). Empty
     list → once: `[boards] no boards on this device's list (<path>) — riftpipe boards host|join`.
  5. Spawn: `std::thread::Builder::new().name(format!("board-{slug}")).spawn(move || board_thread(entry,
     opts.clone(), stop_rx, status.clone()))`.
  `fn board_thread(entry: BoardEntry, mut opts: Opts, mut stop: oneshot::Receiver<()>, status: Arc<Mutex<RunStatus>>)`:
  build `tokio::runtime::Builder::new_current_thread().enable_all().build()`, then `block_on` a loop:
  set opts for the entry — Host: `opts.accept = true; opts.access = entry.access.clone(); opts.pos =
  vec![dir]`; Join: `opts.restricted = entry.restricted; opts.name = entry.request_name.clone(); opts.pos
  = vec![link, dir]`; set the status to `running` (since now, error None); `let discovery =
  discovery_config(&opts).expect("checked")`; then
  `tokio::select! { r = <connect_accept(dir, &opts, discovery) | connect_dial(link, dir, &opts, discovery)> => …,
  _ = &mut stop => return }`. On `r` (Ok or Err): eprintln `[boards] <slug>: session ended (<e or "ok">) —
  restarting in 10 s`, status `retrying` with the error text, then `tokio::select!` a 10 s sleep against
  `&mut stop` (stop → return), and loop.
  Every `eprintln!` from a board's thread is prefixed by the existing code's own tags; add
  `[boards] <slug>: starting (host|join) in <dir>` at each start.
- `tests/boards_cli.rs`: `#[test] #[ignore = "binds iroh endpoints; run by hand"] fn run_syncs_every_board`:
  `host a`, `host b`, spawn `boards run`, poll `cfg/boards-run.json` ≤ 30 s until both `a` and `b` are
  `running` and `root/a.ticket`, `root/b.ticket` exist; `boards status` exit 0; kill the child.

Verify (agy): `CARGO_NET_OFFLINE=true cargo build && cargo test --test boards_cli && cargo test --lib`;
clippy clean.

Commit: `riftpipe boards run: one process keeps every board on the list in sync (a thread per board, reloads the list every 5 s)`

## Step 9 — admin verbs take a board slug

executor: agy · needs: 7 · run after 8 (same file)

Files: `src/main.rs` (the `"revoke" | "grant"`, `"requests" | "members"`, `"access"`, `"approve"` arms),
`tests/boards_cli.rs`.

Change: in each arm, the `<dir>` argument goes through `riftpipe::boards::list::resolve_dir(arg)` before
use (use the resolved path in messages too). Usage strings say `<dir|board>`. No other change.

Test: after `host alpha`, `riftpipe requests alpha` exits 1 and its stderr contains
`no auth state in <root>/alpha` (the resolved dir).

Verify: `CARGO_NET_OFFLINE=true cargo test --test boards_cli`; clippy clean.

Commit: `riftpipe requests|members|approve|access|grant|revoke: accept a board's slug from this device's list`

## Step 10 — riftboard CLI: `<board>` from the board list, one board per folder

executor: agy · needs: 1, 2, 5

Files: new `projects/kanban/cli/boardList.ts` + `projects/kanban/cli/boardList.test.ts`;
`projects/kanban/cli/riftboard.ts`; `projects/kanban/cli/riftboard.test.ts`; `projects/kanban/src/boardCore.ts`
(three new ops) + `projects/kanban/src/boardCore.test.ts` (their tests); `projects/kanban/cli/config.ts`
(doc comment only).

Change:
- `cli/boardList.ts`:
  ```ts
  export interface ListedBoard { slug: string; dir: string; role: string; name: string | null }
  /** The `[[board]]` entries of a riftpipe boards.toml (the subset riftpipe writes: `[[board]]`
   *  headers, `key = "string" | true | false | <int>` lines, `#` comments). Entries without a string
   *  `slug` and `dir` are skipped. Other tables are ignored. */
  export function parseBoardList(text: string): ListedBoard[];
  /** $RIFTPIPE_CONFIG_DIR, else ($XDG_CONFIG_HOME ?? $HOME/.config)/riftpipe — plus /boards.toml. */
  export function boardListPath(env: Record<string, string | undefined>): string;
  ```
  Reuse the string unquoting of `cli/config.ts` (export its `unquote`).
- `boardCore.ts` new ops (export them from the returned object):
  - `boardName(project): Promise<string | null>` — `parseBoardName` of `riftpipe-board.toml`, else
    board.md's title (`firstHeading`), else null.
  - `backfillBoardName(project): Promise<boolean>` — when `riftpipe-board.toml` is neither a file nor
    deleted and board.md has a title: write `boardNameToml(cleanBoardName(title))`; returns whether it wrote.
  - `renameBoard(project, raw: string): Promise<string>` — `cleanBoardName`, write the toml, rewrite
    board.md with `retitleBoardMd` when board.md exists, log `board.rename` {name}; returns the name.
  - `initBoard(project, raw: string, columns = DEFAULT_COLUMNS): Promise<string>` — for a new board:
    write the toml and (if absent) `board.md` = `boardMd(name, columns)`, log `board.create` {name, columns}.
  All over `deps.fsOf(project)`.
- `cli/riftboard.ts`:
  - `resolved.dir` now means the folder holding one folder per board (default `~/boards`).
  - `knownBoards()`: entries of `boardListPath(io.env)` (read with `io.readConfig`; missing → none) plus
    every subfolder of `resolved.dir` that holds `board.md` or `riftpipe-board.toml` (slug = folder
    name, skip names starting with `.`); a list entry wins a slug clash; sorted by slug.
  - `fsOf(slug)` = cached `denoFs(dirOf(slug))`; `logEvent(kind, data, slug)` = a per-slug cached
    `cliEventLogger(fsOf(slug), device, author, (rel, fn) => withFileLock(\`${dirOf(slug)}/${rel}\`, fn))`
    called with project `""` (each board's own `events/`).
  - `createBoard({ fs: denoFs(resolved.dir), fsOf, boardId: () => "riftboard", logEvent })`.
  - `project(name)` → `board(name)`: Error `no board “${name}” on this device (riftboard boards lists them)`.
  - Command `projects` → `boards`: text `${slug.padEnd(20)} ${name}  (${n} cards, ${open} open)`, JSON
    `{board, name, columns, cards, open}`; name = `boardName(slug) ?? slug`.
  - `list` with no board / `--all` → every known board. Card JSON keeps its `project` key (agents parse
    it); text lines stay `<board>/<id> …`.
  - Every write command (`create edit move done reopen tag untag comment`) calls
    `backfillBoardName(slug)` before its write.
  - New command `rename <board> --name N` (`--name` value flag) → `renameBoard`; prints `renamed <slug>
    to “<name>”`.
  - Delete commands `project create`, `project rename`, `migrate`, the `warnRootBoard` helper and its calls.
  - `flatten <slug> [--tree D]`: tree = `--tree`, else the list entry's dir for `<slug>`, else
    `${resolved.dir}/${slug}`.
  - `cardUpdated(project, id)` stats files through `dirOf(project)`.
  - Missing `resolved.dir` and no list → `riftboard: <dir> doesn't exist — add a board first (riftpipe
    boards host|join, then riftpipe boards run; see docs/riftboard-cli.md)`.
  - USAGE: replace `<project>` with `<board>`, `projects` with `boards` ("the boards on this device, by
    name"), drop the "projects:" section except `flatten`, add `rename <board> --name N   change a
    board's name (synced: every device sees it)`; the `dir:` line becomes `dir: the folder holding one
    folder per board: --dir, else $RIFTBOARD_DIR, else \`dir\` in ~/.config/riftboard/config.toml, else
    ~/boards. Boards on riftpipe's list (~/.config/riftpipe/boards.toml) are found wherever they live.`
- `cli/riftboard.test.ts`: `makeFixture()` builds `<tmp>/alpha` and `<tmp>/beta` as two boards
  (`createBoard` with `fsOf: (p) => denoFs(\`${dir}/${p}\`)`, then `initBoard("alpha", "Alpha")`,
  `initBoard("beta", "Beta")`, same cards as today). Paths in assertions stay `alpha/tickets/…` relative to
  `<tmp>`. Delete the tests of `project create|rename` and `migrate`; replace `projects` tests with
  `boards`. New tests: `boards` lists `alpha  Alpha` and `beta  Beta`; `rename alpha --name "Alpha 2"`
  rewrites both files; a board only in a boards.toml (env `RIFTPIPE_CONFIG_DIR` → a temp config dir with an
  entry `slug = "gamma"`, `dir = "<tmp2>/gamma"`) is listed and `list gamma` works; an unknown board exits 1
  with the new message; `create` on a board with board.md but no toml writes the toml.
- `boardCore.test.ts`: tests for the four ops (rename writes both files and logs; backfill doesn't
  overwrite and doesn't resurrect a deleted toml; initBoard on an existing board.md keeps it).

Verify: `cd projects/kanban && deno test src/ && deno test --allow-read --allow-write --allow-env cli/ && deno check cli/riftboard.ts src/index.tsx`.

Commit: `riftboard: <board> from this device's board list, one board per folder; boards and rename; drop project create/rename and migrate`

# Phase C — the web app: a board list, a switcher, one live board

## Step 11 — the browser's board list model

executor: agy · needs: — · parallel group A

Files (new): `projects/kanban/src/boardList.ts`, `projects/kanban/src/boardList.test.ts`.

Change — `boardList.ts` (pure, plus a load/save over a `Storage`-like object; phase D swaps the storage):

```ts
/** One board on this browser's list. Local, never synced. */
export interface BoardEntry {
  slug: string;          // local label: the ?b= route, unique on this list
  topic: string;         // 64 lowercase hex: the board's OPFS dir (.boards/<topic>/), unique on this list
  link: string;          // the board's ticket (secret + an address). Secret.
  hosted: boolean;       // this browser founded it (its link's address is this browser)
  name: string | null;   // last synced name seen (display cache; the board's riftpipe-board.toml wins)
}
export interface BoardList { version: 1; boards: BoardEntry[]; last: string | null }
export const BOARD_LIST_KEY = "riftboard:boards";
export const MAX_BOARD_SLUG = 40;
export interface KV { getItem(k: string): string | null; setItem(k: string, v: string): void }
/** ^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$, at most MAX_BOARD_SLUG — the native rule (src/boards/list.rs). */
export function isValidBoardSlug(s: string): boolean;
/** NFKD, strip accents, lowercase, runs of non-[a-z0-9] → "-", trim "-", cut to 40, trim "-". */
export function slugifyBoardName(name: string): string;
export function emptyList(): BoardList;                                 // {version:1, boards:[], last:null}
/** Parse the stored JSON. Bad JSON / wrong shape → emptyList(). Entries with an invalid slug, a topic
 *  that isn't 64 hex, an empty link, or a slug/topic already seen earlier are dropped. `last` that
 *  names no entry → null. */
export function parseList(text: string | null): BoardList;
export function loadList(kv: KV): BoardList;                            // parseList(kv.getItem(BOARD_LIST_KEY))
export function saveList(kv: KV, l: BoardList): void;                   // JSON.stringify
export function bySlug(l: BoardList, slug: string): BoardEntry | null;
export function byTopic(l: BoardList, topic: string): BoardEntry | null;
/** The slug a link proposes: `?b=` of `search` when valid, else `board-<topic.slice(0, 8)>`. */
export function proposedSlug(search: string, topic: string): string;
/** `slug` when free, else the first free of `<base>-2`, `<base>-3`, … where base is `slug` cut so the
 *  result fits MAX_BOARD_SLUG (and trimmed of a trailing "-"). */
export function freeSlug(l: BoardList, slug: string): string;
/** Returns a new list with `e` appended. Throws Error(`a board “${e.slug}” is already on this
 *  device`) on a taken slug, Error(`this board is already on this device as “${other.slug}”`) on a
 *  known topic, Error(`“${e.slug}” can't name a board`) on an invalid slug. */
export function addEntry(l: BoardList, e: BoardEntry): BoardList;
/** New list with entry `slug` changed by `patch` (slug and topic can't change); unknown slug → same list. */
export function updateEntry(l: BoardList, slug: string, patch: Partial<Pick<BoardEntry, "link" | "name" | "hosted">>): BoardList;
export function removeEntry(l: BoardList, slug: string): BoardList;      // also clears `last` if it was it
export function setLast(l: BoardList, slug: string): BoardList;
/** Entries sorted for the switcher: by (name ?? slug), case-insensitive, then slug. */
export function sortedEntries(l: BoardList): BoardEntry[];
```

Every function returns a new object (no mutation of its input).

Tests: one `Deno.test` per function covering the doc comment's cases, including: `parseList` of
`"x"`, of a list with a duplicate topic (second dropped), of `last: "gone"` (→ null);
`proposedSlug("?b=client-x", t)` → `client-x`, `proposedSlug("?b=Bad_", "abcdef12…")` → `board-abcdef12`;
`freeSlug` with `a`, `a-2` taken → `a-3`; `freeSlug` of a 40-char slug → 38 chars + `-2`; `addEntry`
throws the three messages; `saveList` then `loadList` over a `Map`-backed KV round-trips.

Verify: `cd projects/kanban && deno test src/boardList.test.ts && deno test src/`.

Commit: `kanban: the browser's board list (slug → topic, link, name; last opened) — model and storage`

## Step 12 — a read-only file API for a board that isn't live

executor: agy · needs: — · parallel group A

Files (new): `projects/kanban/src/readOnlyFs.ts`, `projects/kanban/src/readOnlyFs.test.ts`.

Change:

```ts
import type { BoardFs } from "./boardCore.ts";
/** The read side of another board's local copy (fs.ts's readIn/readBytesIn/listIn/isFileIn bound
 *  to its topic in step 13; a memFs in tests). */
export interface ReadSide {
  read(p: string): Promise<string | null>;
  readBytes(p: string): Promise<Uint8Array | null>;
  list(p: string): Promise<string[]>;
  isFile(p: string): Promise<boolean>;
}
export class ReadOnlyBoardError extends Error { constructor(slug: string) } // name "ReadOnlyBoardError",
// message `board “${slug}” isn't open here — open it to change it`
/** A BoardFs over `r`: reads pass through, `isDeleted` → false, write/writeBytes/remove reject with
 *  ReadOnlyBoardError(slug). */
export function readOnlyFs(r: ReadSide, slug: string): BoardFs;
```

Tests: over `src/memFs.ts`'s in-memory fs: `createBoard({ fs: ro, fsOf: () => ro, logEvent: async () =>
{ throw new Error("no") }, boardId: () => "x" })` on a memFs seeded with `board.md` (`# B\n\n- Todo\n`)
and one card → `getBoard("b")` returns title `B` and the card; `addCard("b", …)` rejects with a
`ReadOnlyBoardError`; nothing in the memFs changed.

Verify: `cd projects/kanban && deno test src/readOnlyFs.test.ts && deno test src/`.

Commit: `kanban: a read-only file API for a board that isn't the live one`

## Step 13 — the web app runs on the board list: one live board, the others read-only

executor: **pi** (largest UI change; needs judgement on the Solid wiring) · needs: 4, 5, 10, 11, 12
· post-merge check (pi): the E2E regression set fails only where step 14 fixes it (they still look for
`.first-project`); a manual two-board run (below) passes.

Files: `projects/kanban/src/fs.ts`, `src/api.ts`, `src/board.ts`, `src/votes.ts` (readVotes only),
`src/events.ts` (readEvents only), `src/projects.ts` (parseView/viewSearch only), `src/App.tsx`,
`src/projects.test.ts` (parseView/viewSearch tests), `src/styles.css`.

The model (all decided — implement as written):

- **Live board** = the one whose link is in `location.hash`; the wasm's active OPFS tree is its files,
  at the tree root. **Other boards** on the list are read through `readFileIn(topic, …)` etc.
- **Route**: `?b=<slug>` = board view of that board; `?view=all` = All view (live board unchanged);
  neither = the list's `last` board. `parseView(search): View | null` (null = neither); `viewSearch`
  writes `b` / `view=all` and deletes `p` (an old `?p=` link → treat as no param). `View` keeps its
  shape (`project` field = the slug).
- **Startup** (replaces the `(async () => {…})()` block's start; in a new function `resolveStart()`):
  1. `list = loadList(localStorage)`.
  2. hash non-empty: `topic = linkTopic(hash)`; null → warn and treat as no hash. Entry by topic →
     that board (`?b=` rewritten to its slug with `history.replaceState`). No entry → **adding a board
     from a link**: slug = `proposedSlug(location.search, topic)`; if taken, show the Add-board dialog
     (below) prefilled with `freeSlug(list, slug)` and wait for it; add `{slug, topic, link: hash,
     hosted: false, name: null}`.
  3. else `?b=<slug>` on the list → `location.hash = entry.link` via `history.replaceState`.
  4. else `last` on the list → same with `last`.
  5. else `localStorage["riftpipe:board_secret"]` exists (a pre-upgrade hosted board): connect as today
     (empty hash → host); after connect add `{slug: freeSlug(list, "my-board"), topic: linkTopic(newHash),
     link: newHash, hosted: true, name: null}`.
  6. else **first visit**: show the `.first-board` form (below) and connect nothing until it is submitted.
  After connecting, always: `setLast(slug)`; if `irohConnect` returned a ticket (host) and it differs
  from the entry's link → `updateEntry(link)` and `hosted: true`; save the list.
- **Switching** (the header select, a card in the All view, the Add-board dialog): `switchBoard(slug)`
  = `flushPendingEdits()`, `history.pushState` to `?b=<slug>#<link>`, then the existing `connect()`
  (it compares `location.hash` with `lastHash`; pushState fires no hashchange, so call it directly),
  then `refresh()`. `popstate` re-resolves the same way.
- **New board** (header button `.new-board`, and the `.first-board` form): a small form (dialog class
  `new-board-dialog`, input `name="board-name"` default `My Board`, submit button `type=submit`): slug =
  `freeSlug(list, slugifyBoardName(name) || "board")`; `startNewBoard()` (api.ts, below); `connect()`
  (empty hash → this browser hosts a fresh board, the hash becomes its ticket); `initBoard(slug, name)`;
  add the entry (`hosted: true`); `history.replaceState` to `?b=<slug>#<ticket>`. No reload, no confirm.
- **Add board** (header button `.add-board`): dialog `add-board-dialog` with a link input and a label
  input (`name="board-slug"`, prefilled from `proposedSlug` as the link is typed, `freeSlug` applied),
  submit → add the entry, `switchBoard`. Invalid link → inline error `that isn't a board link`; known
  topic → `this board is already here as “<slug>”` and a button to switch to it.
- `api.ts`: `newBoard()` → `startNewBoard()`: removes only `riftpipe:board_secret` and the legacy
  `riftpipe:trust`, sets `location.hash = ""` via `history.replaceState`; **keeps `riftpipe:iroh_sk`**
  (every board this browser hosts is recognized by its EndpointId) and does not reload. Update its doc
  comment.
- `fs.ts`: wrappers `readIn(topic, path)`, `readBytesIn`, `listIn`, `isFileIn`, `walEntriesIn`,
  `linkTopic(link)` over step 4's exports (each awaits `ready()`).
- `board.ts`: export `setBoards(live: () => { slug: string; topic: string } | null, topicOf: (slug:
  string) => string | null)`; `fsOf(slug)` = the active tree's fs (today's `treeFs`, no prefix) when
  `slug === live()?.slug`, else `readOnlyFs({read: p => readIn(t, p), …}, slug)` with `t = topicOf(slug)`
  (null → a ReadSide that returns null/[]/false). `logEvent(kind, data, project)`: the live slug →
  `logEvent(kind, data, undefined)` (root `events/`); any other → throw `ReadOnlyBoardError`.
- `votes.ts` `readVotes(project)`: live → `walEntries("votes.wal")`; other → `walEntriesIn(topic,
  "votes.wal")`. Voting stays live-board only.
- `events.ts` `readEvents()`: read `wasmReadEvents("")` and set `scope` to the live slug on every event
  (so `eventInView`/`eventInCardScope` work unchanged). `logEvent` unchanged.
- `App.tsx`:
  - `projects()` becomes the sorted list entries mapped to `{slug, title: name ?? slug}`; the header
    select (`class="board-select"`, renamed from `project-select`) lists them by name plus `All boards`
    (value `all`). Selecting a board → `switchBoard`; `all` → `navigate({kind:"all"})`.
  - After each `refresh()` of the live board: `name = await boardName(liveSlug)`; when it differs from the
    entry's `name` → `updateEntry(name)` + save. Then `backfillBoardName(liveSlug)` once per session when
    `!readOnly()`.
  - All view: `getAllBoards` over every entry (other boards read-only via `fsOf`). Cards of other boards
    get `readonly: true` in the store: no drag, no done checkbox, no vote button; clicking one calls
    `switchBoard(slug)` then opens the card. Activity in the All view shows the live board's events,
    titled `Activity — <live name>`.
  - Delete: the old-root-board banner (`rootBoard`, `moveRootBoard`, `refreshRootBoard`,
    `migrateMsg`, their JSX), the `New project` button and `newProject`, the `.first-project` form and
    `.first-project-note`. `Rename` (`.rename-project` → `.rename-board`) calls
    `renameBoard(liveSlug, name)` (prompt as today), shown in the board view of the live board.
  - The `watch` handler: drop the root-board branch (`board.md`/`tickets/` now are the live board).
  - Share dialog: the link is `location.origin + location.pathname + "?b=" + slug + location.hash`
    (for both the input and Copy link).
  - `.first-board` (replaces `.first-project` in the same place): heading `Name your first board`, the
    New-board form inline, and an `Open a board link` input that runs the Add-board flow.
- `styles.css`: rename `.project-select` → `.board-select`, `.first-project*` → `.first-board*`; add
  `.new-board-dialog`, `.add-board-dialog` copying `.share-dialog`/`.share-backdrop`; `.card.readonly`
  gets `cursor: pointer; opacity: .85`.

Manual check (pi): `./run.sh`; tab 1 at `http://localhost:5173/` → first-board form → `Alpha`; add a
card. New board `Beta`, add a card. The select lists Alpha and Beta; switching shows each one's card
only; All view shows both (Beta's card read-only when Alpha is live). Copy Beta's share link; in a
second browser profile open it → it lands on board `beta` with Beta's card. Reload tab 1 → still on
the last board.

Verify: `cd projects/kanban && deno test src/ && deno check src/index.tsx && ./run.sh build`.

Commit: `kanban web: a local board list, a board switcher by name, New board / Add board; one live board, the others read from their local copies`

## Step 14 — e2e: one board per tree

executor: **pi** (needs the network to run) · needs: 13 · parallel with 15 (different files)

Files: `projects/kanban/e2e/boards.mjs` and every e2e file that uses `BOARD` or `my-board`
(`grep -ln "BOARD\|my-board" projects/kanban/e2e/*.mjs`).

Change:
- `boards.mjs`: `openBoard(page)` waits for `.add-card input, .first-board`; on `.first-board` it
  submits the form (default name `My Board` → slug `my-board`). `BOARD` stays `"my-board"` (the slug)
  and a new `export const boardPath = (...parts) => parts.join("/")` replaces `${BOARD}/…` OPFS paths.
- Native trees (`join(NDIR, BOARD, …)`, `join(F, BOARD, …)`, `join(L, BOARD, …)`, `delete-sync.mjs`'s
  `join(NDIR, "my-board")`) drop the `BOARD` segment: a native `connect` dir IS the board.
- OPFS paths in `page.evaluate` (`"my-board/tickets/…"`, `` `${BOARD}/…` ``) drop the prefix.
- `window.riftpipe.logEvent(…, "my-board")` → no third argument.
- Selectors `.project-select` → `.board-select`, `.first-project` → `.first-board`,
  `.rename-project` → `.rename-board`, `.new-project` removed (tests that made a second project now use
  `.new-board` and the new-board dialog).
- `multi-board.mjs`, `board-isolation.mjs`, `hash-switch.mjs`: their expectations become the board
  list's: a New board keeps the first board on the list; switching via `.board-select` shows only that
  board's cards; the All view lists both.

Verify: the E2E regression set, plus `bash e2e/run-multi-board.sh`, `bash e2e/run-board-isolation.sh`,
`bash e2e/run-tags.sh`, `bash e2e/run-access-dial.sh`, `bash e2e/run-board-cli-mesh.sh` — each
`== exit: 0 ==`.

Commit: `kanban e2e: one board per tree — openBoard names the first board, native dirs are the board`

## Step 15 — e2e: the board list (new test)

executor: agy (writes the test; pi runs it post-merge) · needs: 13 · parallel with 14

Files (new): `projects/kanban/e2e/board-list.mjs`, `projects/kanban/e2e/run-board-list.sh` (copy
`run-tags.sh`, change the script name).

Change — one Playwright script (copy the browser setup of `e2e/tags.mjs`, two contexts A and B):
1. A opens `/` → `.first-board` → name `Alpha` → add card `a1`.
2. A clicks `.new-board`, names `Beta` → add card `b1`; `.board-select` has options `Alpha`, `Beta`,
   `All boards`; URL has `?b=beta`.
3. A selects Alpha → only `a1` shows; selects `All boards` → `a1` and `b1` show; `b1` has class
   `readonly`; clicking `b1` lands on `?b=beta` with `b1`'s drawer open.
4. A renames Beta to `Beta Two` (`.rename-board`, accept the prompt) → the select shows `Beta Two`.
5. B opens A's share link of Beta (from `.share-link-input`) → lands on `?b=beta`, sees `b1`, its
   select shows `Beta Two` within 20 s.
6. B opens `/?b=beta#<Alpha's link>` → the Add-board dialog appears with `beta-2`; B submits → URL
   `?b=beta-2`, sees `a1`.
7. A reloads → still on the board it had open.
Each step asserts with `waitForSelector`/`expect` and a 20 s timeout; on failure print `FAIL <step>`
and exit 1; at the end print `OK board-list`.

Verify (agy): `node --check e2e/board-list.mjs`. Post-merge (pi): `bash e2e/run-board-list.sh` →
`== exit: 0 ==`.

Commit: `kanban e2e: the board list — new board, switch, All view read-only, rename syncs, add with a clashing slug`

## Step 16 — remove project folders from boardCore

executor: agy · needs: 14, 15

Files: `projects/kanban/src/boardCore.ts`, `src/boardCore.test.ts`, `src/board.ts`, `src/projects.ts`,
`src/projects.test.ts`, `src/boardFs.ts` (delete if unused), `src/ActivityPanel.tsx` (comment only).

Change: delete `listProjects`, `createProject`, `renameProject`, `hasRootBoard`, `migrateRootBoard`,
`RootMigration`, `migrationMessage`, `MIGRATED_MARKER`, the `migrateVotes` dep and their tests; from
`projects.ts` delete `RESERVED_PROJECT_NAMES`, `FALLBACK_PROJECT`, `migrationSlug`, `projectPath`,
`projectOfPath` and their tests (keep `View`, `parseView`, `viewSearch`, `eventInView`,
`eventInCardScope`, `unionColumns`, `projectColor`, `cardKey`, `retitleBoardMd`, `parseColumnList`,
`slugifyProjectName`, `isValidProjectSlug`). Fix every import the deletions break
(`deno check` lists them). `BoardDeps.fs` stays only if something still uses it; otherwise remove it
and its callers' argument.

Verify: `cd projects/kanban && deno test src/ && deno test --allow-read --allow-write --allow-env cli/ && deno check src/index.tsx cli/riftboard.ts`;
`grep -rn "migrateRootBoard\|createProject\|listProjects" src cli` prints nothing.

Commit: `kanban: drop project folders and the root-board migration (one board per tree)`

# Phase D — secrets encrypted at rest

The shape is the same on both sides: one **device master key** lives in the platform's key store; the
secret files/values are sealed with it (XChaCha20-Poly1305 natively, AES-GCM in the browser). A sealed
value is text `rpsealed1:<hex(nonce ‖ ciphertext ‖ tag)>`. Readers accept both a sealed and a plaintext
(pre-upgrade) value; writers seal. Migration writes the sealed copy, reads it back, unseals and compares,
and only then removes the plaintext.

## Step 17 — native key store and sealed secret files

executor: **pi** (security) · needs: 8 · parallel with 19

Files: `core/src/crypto.rs` (one constructor), new `src/secrets.rs`, `src/lib.rs` (`pub mod secrets;`),
`Cargo.toml` (no new crates: use `std::process::Command` for the OS tools).

Change:
- `core/src/crypto.rs`: `pub const LOCAL_SECRETS_CONTEXT: &str = "riftpipe local secrets v1";` and
  `impl MeshCipher { pub fn from_local_key(key: &[u8; SECRET_LEN]) -> Self }` (blake3 `derive_key`
  with that context, as `from_rendezvous` does). Unit test: seal/open round trip, a different key
  can't open.
- `src/secrets.rs`:
  ```rust
  pub const SEALED_PREFIX: &str = "rpsealed1:";
  pub const MARKER_FILE: &str = ".riftpipe-sealed";   // in a board dir: write its secrets sealed
  pub enum Backend { MacKeychain, SecretTool, File(std::path::PathBuf) }
  /// RIFTPIPE_KEYSTORE=file|keychain wins; else macOS with /usr/bin/security → MacKeychain; else
  /// `secret-tool` on PATH and DBUS_SESSION_BUS_ADDRESS set → SecretTool; else File(config_dir()/keys).
  pub fn backend() -> Backend;
  /// The device master key: read from the backend (service "riftpipe", account "master"), else
  /// minted (`riftpipe_core::crypto::generate_secret()`), stored, read back and compared (Err if the read-back differs).
  /// Cached in a process-wide OnceLock.
  pub fn master_key() -> std::io::Result<[u8; 32]>;
  pub fn seal(plain: &[u8]) -> std::io::Result<String>;           // rpsealed1:<hex>
  /// A sealed text → its plaintext; a text without the prefix → itself (legacy plaintext).
  /// Err when sealed but it won't open (wrong/missing master key).
  pub fn unseal(text: &str) -> std::io::Result<Vec<u8>>;
  pub fn is_sealed_dir(dir: &std::path::Path) -> bool;            // MARKER_FILE exists
  /// Write `bytes` to `path` owner-only (0600, via a .tmp + rename), sealed when `seal` is true.
  pub fn write_secret_file(path: &std::path::Path, bytes: &[u8], seal: bool) -> std::io::Result<()>;
  /// `unseal` of the file's text; None when it's missing.
  pub fn read_secret_file(path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>>;
  /// Make `dir` sealed: for each of `.riftpipe-host`, `.device` in `dir` and the `<dir>.ticket`
  /// sidecar that exists in plaintext, write the sealed copy to `<file>.sealed-tmp`, read it back,
  /// unseal, compare, rename over the file; then create MARKER_FILE. Idempotent.
  pub fn seal_dir(dir: &std::path::Path) -> std::io::Result<()>;
  ```
  Backends: MacKeychain — `security add-generic-password -U -s riftpipe -a master -w <hex>` /
  `security find-generic-password -s riftpipe -a master -w`; SecretTool — `secret-tool store
  --label="riftpipe device key" service riftpipe account master` (hex on stdin) / `secret-tool lookup
  service riftpipe account master`; File — `<dir>/master` (dir 0700, file 0600, hex). A backend command
  that fails → `io::Error` naming the tool and its stderr (never the key).
- Tests (`#[cfg(test)]`, File backend through `RIFTPIPE_KEYSTORE=file` and `RIFTPIPE_CONFIG_DIR=<tmp>`,
  env guarded by a mutex): master key persists across two calls with the cache cleared (expose
  `#[cfg(test)] fn reset_cache()`); seal/unseal round trip; unseal of plaintext returns it; unseal with
  another master key → Err; `seal_dir` turns a plaintext `.riftpipe-host` into a sealed one that
  `read_secret_file` returns byte-for-byte, and a second `seal_dir` changes nothing.

Verify: `CARGO_NET_OFFLINE=true cargo test --lib secrets && cargo test -p riftpipe-core crypto`; clippy clean.

Commit: `secrets: a device master key in the OS key store (0600 file where there is none) and sealed secret files`

## Step 18 — native: board secrets sealed for every board `riftpipe boards` manages

executor: **pi** (security) · needs: 17

Files: `src/sync/mesh.rs` (`read_host`, `write_host`, `read_auth_mark`, `raise_auth_mark`),
`src/main.rs` (`load_or_create_device`, the two `.ticket` sidecar writes, `boards_run`),
`src/boards/cmd.rs` (`host`, `join`, `link`), `src/boards/list.rs` (link field docs),
`tests/boards_cli.rs`.

Change:
- `mesh.rs`: `read_host` reads with `secrets::read_secret_file` (sealed or plain); `write_host` writes
  with `secrets::write_secret_file(path, bytes, secrets::is_sealed_dir(dir))`. `read_auth_mark` /
  `raise_auth_mark` go through the same two functions (the mark stays the file's third line).
- `main.rs`: `load_or_create_device` the same for `<dir>/.device`. Both `<dir>.ticket` sidecar writes
  use `write_secret_file(…, is_sealed_dir(&dir))`.
- `boards host` and `boards join`: create `<dir>/.riftpipe-sealed` (`secrets::seal_dir`) before anything
  else touches the dir. `boards join` stores `link` as `secrets::seal(ticket)` text; `boards run` and
  `boards link` `unseal` it (a plaintext link from before this step still works).
- `boards run`: before spawning a board, `secrets::seal_dir(&entry.dir)`, and re-save the list with any
  plaintext `link` sealed (write, reload, compare as `seal_dir` does). A failure → the board isn't
  started, its status is `retrying` with the error, and stderr says why.
- `riftpipe connect` on a dir without the marker behaves exactly as today (plaintext): e2e scripts
  read those sidecars.
- Tests in `tests/boards_cli.rs` with `RIFTPIPE_KEYSTORE=file`: after `host alpha`,
  `root/alpha/.riftpipe-host` starts with `rpsealed1:`; `boards.toml` after `join` holds no 64-hex run
  of the ticket in plaintext (it starts `rpsealed1:`); `link` still prints the ticket; a dir prepared
  by a plain `riftpipe connect --accept` (copy a plaintext `.riftpipe-host` from a fixture string) gets
  sealed by `seal_dir` and resumes the same board (same topic from `read_host`).

Verify: `CARGO_NET_OFFLINE=true cargo test --test boards_cli && cargo test --lib`; clippy clean;
post-merge (pi): `cargo test --test boards_cli -- --include-ignored` and the e2e
`bash projects/kanban/e2e/run-board-cli-mesh.sh` (plain `connect` unchanged) → `== exit: 0 ==`.

Commit: `riftpipe boards: a managed board's host file, device key, ticket and join link are sealed at rest`

## Step 19 — browser: a non-extractable WebCrypto key seals the secrets

executor: **pi** (security) · needs: 13 · parallel with 17 · post-merge: `bash web/test-headless.sh secrets`

Files: new `web/src/secrets.rs` (+ `mod secrets;` in `web/src/lib.rs`), `web/src/tree_sync.rs`
(`load_or_create_device`, `load_or_create_secret_key`, `load_or_create_board_secret`,
`persisted_board_secret`, `persist_board_secret`), `web/src/lib.rs` (the `riftpipe:iroh_sk` removal at
line ~506), `web/src/gossip.rs` (its tests that read `riftpipe:board_secret` from localStorage),
`projects/kanban/src/fs.ts` (`ready`), `projects/kanban/src/api.ts` (`startNewBoard`).

Change:
- `secrets.rs` — JS glue in `#[wasm_bindgen(inline_js = r#"…"#)]` (the pattern of `passkey.rs`):
  IndexedDB database `riftpipe-secrets` v1, object stores `keys` and `vals`.
  `openStore()`; `masterKey()` = get `keys/master`, else `crypto.subtle.generateKey({name:"AES-GCM",
  length:256}, false /* non-extractable */, ["encrypt","decrypt"])` and `add` it (an `add` that fails
  with ConstraintError means another tab won: re-read); `sealPut(k, text)` = 12-byte random iv,
  `encrypt`, put `{iv, ct}` at `vals/k`; `getAll()` = decrypt every `vals` record → `{k: text}`;
  `del(k)`.
  Rust side (crate-internal, synchronous over an in-memory cache, so the existing sync callers keep
  their shape):
  ```rust
  pub(crate) const SECRET_KEYS: [&str; 3] = ["riftpipe:device", "riftpipe:iroh_sk", "riftpipe:board_secret"];
  /// Fill the cache from IndexedDB, then migrate: each SECRET_KEYS entry still in localStorage and not in
  /// the cache → sealPut, re-read and compare, then localStorage.removeItem. Without IndexedDB or
  /// crypto.subtle: console.warn once and fall back to localStorage for everything.
  #[wasm_bindgen(js_name = unlockSecrets)] pub async fn unlock();
  pub(crate) fn get(key: &str) -> Option<String>;
  pub(crate) fn set(key: &str, val: &str);    // cache now; sealPut in spawn_local; post {key} on BroadcastChannel "riftpipe:secrets"
  pub(crate) fn remove(key: &str);            // same with del
  #[wasm_bindgen(js_name = secretGet)] pub fn secret_get(key: String) -> Option<String>;
  #[wasm_bindgen(js_name = secretSet)] pub fn secret_set(key: String, val: String);
  #[wasm_bindgen(js_name = secretRemove)] pub fn secret_remove(key: String);
  ```
  A `riftpipe:secrets` message from another tab re-reads that key into the cache. `get` before `unlock`
  finished → `console.error` and fall through to localStorage (never mint a second identity).
- The five `tree_sync.rs` functions and `lib.rs`'s removal use `secrets::get/set/remove` instead of
  localStorage for those three keys. Trust logs, epochs, peers, passkey and the legacy-root decision
  stay in localStorage (not secret).
- `fs.ts` `ready()`: `init().then(() => unlockSecrets())`.
- `api.ts` `startNewBoard()`: `secretRemove("riftpipe:board_secret")` instead of `localStorage.removeItem`.
- Headless tests (`#[wasm_bindgen_test]` in `secrets.rs`): set → reload the cache (`unlock` again) →
  get returns it; a plaintext `riftpipe:device` in localStorage moves into IndexedDB and leaves
  localStorage; the `keys/master` record's `extractable` is false.

Verify (pi): `cd web && cargo check --target wasm32-unknown-unknown --tests`; `bash web/test-headless.sh`
both suites ok; the E2E regression set; by hand, after a reload, DevTools → Application → Local
Storage shows no `riftpipe:device`, `riftpipe:iroh_sk`, `riftpipe:board_secret`, and the board and its
link are unchanged.

Commit: `web: device key, iroh key and board secret sealed at rest with a non-extractable WebCrypto key (IndexedDB)`

## Step 20 — browser: the board list moves into the sealed store

executor: agy · needs: 19

Files: `projects/kanban/src/boardList.ts` (+ test), `projects/kanban/src/App.tsx` (the `loadList` /
`saveList` calls), `projects/kanban/src/fs.ts` (wrappers).

Change: `fs.ts` exports `secretKV(): KV` = `{ getItem: (k) => secretGet(k) ?? null, setItem: (k, v) =>
secretSet(k, v) }` (call after `ready()`). `boardList.ts` adds
`export function migrateList(from: KV & { removeItem(k: string): void }, to: KV): void` — when `to` has no
`BOARD_LIST_KEY` and `from` has one: `to.setItem`, read back, compare, then `from.removeItem`. App.tsx:
after `ready()`, `migrateList(localStorage, secretKV())`, then every `loadList`/`saveList` uses
`secretKV()`. Test: `migrateList` over two Map-backed KVs moves the value once and is a no-op the
second time; a mismatching read-back (a `to` whose setItem drops writes) leaves `from` intact.

Verify: `cd projects/kanban && deno test src/ && deno check src/index.tsx`; post-merge (pi): the E2E
regression set and `bash e2e/run-board-list.sh` → `== exit: 0 ==`.

Commit: `kanban web: the board list (it holds the links) lives in the sealed store`

# Phase E — hal, the laptop, and the switch of the live board

## Step 21 — the riftboard image runs `riftpipe boards run`

executor: agy · needs: 8, 9, 13, 18

Files: `deploy/riftboard.Dockerfile` (header comment + one `RUN` smoke line), new `deploy/riftboard-layout.sh`.

Change:
- `deploy/riftboard-layout.sh` (POSIX sh, `set -eu`), installed in the image as
  `/usr/local/bin/riftboard-layout` (`COPY deploy/riftboard-layout.sh /usr/local/bin/riftboard-layout`
  and `RUN chmod 0755 …` in the final stage). It moves a one-tree volume to the one-folder-per-board
  layout, idempotently:
  ```sh
  # usage: riftboard-layout <data dir> <slug>      e.g. riftboard-layout /data riftpipe
  D="$1"; S="$2"
  if [ -f "$D/boards/.riftpipe-host" ] && [ ! -e "$D/boards/$S/.riftpipe-host" ]; then
    mkdir "$D/boards-new"
    mv "$D/boards" "$D/boards-new/$S"
    mv "$D/boards-new" "$D/boards"
    [ -f "$D/boards.ticket" ] && mv "$D/boards.ticket" "$D/boards/$S.ticket"
    echo "riftboard-layout: moved the board to $D/boards/$S"
  fi
  if [ -d "$D/boards/$S" ] && ! RIFTPIPE_CONFIG_DIR="$D/config" riftpipe boards list --json | grep -q "\"slug\":\"$S\""; then
    RIFTPIPE_CONFIG_DIR="$D/config" RIFTPIPE_BOARDS_DIR="$D/boards" \
      riftpipe boards host "$S" --dir "$D/boards/$S" --access restricted --name "$S"
  fi
  ```
  (A half-done first `mv` leaves `$D/boards-new/`: the script then exits on `mkdir` and says so —
  add `[ -e "$D/boards-new" ] && { echo "riftboard-layout: $D/boards-new exists — finish the move by hand" >&2; exit 1; }`
  as its first check.)
- Dockerfile: the header comment's three uses become `riftpipe boards run` (container `peer`, env
  `RIFTPIPE_CONFIG_DIR=/data/config RIFTPIPE_BOARDS_DIR=/data/boards RIFTPIPE_KEYSTORE=file`),
  `riftboard-layout /data riftpipe` (init container), and the admin commands
  `riftpipe requests|approve|members|access <board>`. Add a smoke line after the existing one:
  `RUN RIFTPIPE_CONFIG_DIR=/tmp/c RIFTPIPE_BOARDS_DIR=/tmp/b RIFTPIPE_KEYSTORE=file riftpipe boards host smoke && RIFTPIPE_CONFIG_DIR=/tmp/c riftpipe boards list | grep -q smoke && rm -r /tmp/c /tmp/b`.
- Test the script locally in a temp dir (agy): build `riftpipe` (`cargo build`), make
  `T/boards/.riftpipe-host` with `riftpipe boards host x --dir T/boards` under a throwaway config, delete
  that config, put a file `T/boards/riftpipe/board.md` and `T/boards.ticket`, run
  `PATH=target/debug:$PATH RIFTPIPE_KEYSTORE=file sh deploy/riftboard-layout.sh T riftpipe` → `T/boards/riftpipe/.riftpipe-host`,
  `T/boards/riftpipe/riftpipe/board.md`, `T/boards/riftpipe.ticket` exist and `T/config/boards.toml`
  lists `riftpipe`; run it again → no output, exit 0.

Verify: the local script test above; `docker build` is the supervisor's (step 22).

Commit: `deploy: the riftboard image runs riftpipe boards run; riftboard-layout moves a one-tree volume to a folder per board`

## Step 22 — homeserver: image 4, `boards run`, the layout init container

executor: **pi** (another repo; builds and pushes the image) · needs: 21 merged into `named-boards`

Repo: `~/Documents/git/personal/homeserver`, worktree `riftboard-named-boards` on a new branch
`riftboard-named-boards` from the `riftboard-image-3` branch (or `origin/main` if image 3 is merged).

1. In the riftpipe repo on `named-boards`: `deploy/riftboard-build.sh 4`.
2. `kubernetes/yaml/apps/src/misc/riftboard.ts`:
   - `IMAGE` → `:4`. `BOARD_DIR` stays `/data/boards`; add `const SLUG = 'riftpipe'`,
     `const TREE = \`${BOARD_DIR}/${SLUG}\``, `const CONFIG_DIR = '/data/config'`.
     `STATE_FILE` → `` `${TREE}/.riftpipe-auth.json` ``.
   - New init container `layout` (before `web-copy`'s ordering doesn't matter; mount `DATA`):
     `command: ['riftboard-layout', '/data', SLUG]`, env `RIFTPIPE_KEYSTORE=file`, same securityContext.
   - `peer`: `command: ['riftpipe', 'boards', 'run']`, env `HOME=/tmp`,
     `RIFTPIPE_CONFIG_DIR=CONFIG_DIR`, `RIFTPIPE_BOARDS_DIR=BOARD_DIR`, `RIFTPIPE_KEYSTORE=file`.
     The comment above it: the ticket is `riftpipe boards link riftpipe` (sealed sidecar at
     `/data/boards/riftpipe.ticket`).
   - Backup script: the `.riftpipe-host` check uses `${TREE}`; its comment lists `/data/config` (the
     board list and the master key) as part of the backup.
3. `docs/riftboard.md`: the table's `peer` row, the admin commands (`kubectl exec … -- riftpipe
   requests riftpipe`, `… approve riftpipe <id>`, `… boards link riftpipe --web https://<web host>`),
   and a "Layout" paragraph: one folder per board under `/data/boards`, the list and the master key
   in `/data/config`.
4. Regenerate the dist yaml the way the repo does (its README/justfile), commit:
   `riftboard: image 4 (one tree per named board; riftpipe boards run; layout init container)`.
   Do **not** merge: the owner merges after reading step 23's runbook.

Verify: the chart synthesizes; `kubectl diff` (if the repo has a recipe) shows only the riftboard
deployment; after the owner merges and Flux applies: `kubectl -n riftboard logs deploy/riftboard -c
layout` says it moved the board, `kubectl -n riftboard exec deploy/riftboard -c peer -- riftpipe boards
status` shows `riftpipe running`, Uptime Kuma stays green.

## Step 23 — runbook: switch the live board (riftpipe) — owner-run, with pi

executor: **pi** with the owner (touches the live board) · needs: 22 merged and deployed

New file `docs/runbooks/named-boards-switch.md` in the riftpipe repo (written by pi from this list,
committed `docs: runbook — switch the live board to one tree per named board`), then carried out:

1. **Back up.** `kubectl -n riftboard create job --from=cronjob/riftboard-backup backup-before-v4`
   and wait for it to succeed; on the laptop `tar czf ~/boards-before-v4.tgz -C ~ boards`.
2. **hal** is on image 4 (step 22). Check `riftpipe boards status` (above).
3. **Laptop**: `launchctl bootout gui/$(id -u)/dev.riftpipe.boards`; `mkdir ~/boards-new && mv ~/boards
   ~/boards-new/riftpipe && mv ~/boards-new ~/boards`; `cargo install --path .` from `named-boards`;
   `riftpipe boards join "<the link the launchd plist used>" --as riftpipe --dir ~/boards/riftpipe`;
   edit `~/Library/LaunchAgents/dev.riftpipe.boards.plist` so `ProgramArguments` is `riftpipe boards
   run`; `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.riftpipe.boards.plist`;
   `riftpipe boards status` → `riftpipe running`.
4. **Agent machines**: the same as the laptop for each machine that syncs the board (list them before
   starting); install the new `riftboard` CLI (`deno install` per `docs/riftboard-cli.md`).
5. **Browsers**: every open riftboard tab reloads (the web bundle is image 4's).
6. **Flatten once**, on the laptop while `boards run` is up:
   `RIFTBOARD_AUTHOR=owner riftboard flatten riftpipe --tree ~/boards/riftpipe`. Check: `riftboard list
   riftpipe` shows the cards; the web app shows them on board "riftpipe"; hal's
   `/data/boards/riftpipe/tickets/` fills within a minute.
7. Leave `riftpipe/votes.wal` where flatten left it (it is reported); nothing else stays in
   `riftpipe/riftpipe/`.
Rollback before step 6: stop `boards run`, move the folders back (`mv ~/boards/riftpipe ~/boards-old &&
rmdir ~/boards && mv ~/boards-old ~/boards`), restore the old plist, revert the homeserver commit. After
step 6: restore the backups from step 1.

## Step 24 — drop `riftboard flatten`

executor: agy · needs: 23 done (the owner says so)

Files: `projects/kanban/src/flatten.ts`, `src/flatten.test.ts` (delete), `cli/riftboard.ts` (the
`flatten` case, USAGE line, `--tree` flag), `cli/riftboard.test.ts` (its test).

Verify: `cd projects/kanban && deno test src/ && deno test --allow-read --allow-write --allow-env cli/ && deno check cli/riftboard.ts`;
`grep -rn flatten src cli` prints nothing.

Commit: `riftboard: drop flatten (the live board is switched)`

## Step 25 — docs and tracking

executor: agy · needs: 16, 20, 21 (any time after; independent of 22–24 except the runbook link)

Files: `projects/kanban/docs/data-model.md`, `docs/riftboard-cli.md` (projects/kanban), `docs/app-and-frontends.md`,
`projects/kanban/docs/planned.md`, `PROJECT.md`, `docs/planned/roadmap.md`, `docs/architecture.md`,
`projects/kanban/README.md`.

Change:
- `data-model.md`: replace the "projects in one tree" section with: one tree = one board; the root
  holds `board.md`, `riftpipe-board.toml` (the synced name; board.md's title follows it), `tickets/`,
  `votes.wal`, `events/`. A device's board list (browser: sealed IndexedDB; native:
  `~/.config/riftpipe/boards.toml`) maps a local slug to the board.
- `riftboard-cli.md`: `<project>` → `<board>`; `boards`, `rename`; the dir is one folder per board;
  boards on riftpipe's list are found wherever they live; remove `project create|rename` and `migrate`.
- `app-and-frontends.md`: the switcher, New board / Add board, the All view (other boards read-only),
  one live board per tab; native `riftpipe boards host|join|list|link|remove|run|status`.
- `planned.md`: move this card's items to done; add "several live boards per tab" (the sketch below)
  as planned.
- `PROJECT.md` resume notes: the new layout and the `boards run` process; `roadmap.md`: the generic
  `riftpipe boards` + key store; `architecture.md`: link `docs/diagrams/riftboard_architecture.png` and
  `likec4/riftboard.likec4`, drop "(green = new)" wording (it all exists now) — validate any mermaid
  touched with `mmdc`.

Verify: `grep -rn "project create\|riftboard migrate\|first-project" projects/kanban/docs docs PROJECT.md`
prints nothing; mermaid blocks pass `mmdc`.

Commit: `docs: one tree per named board, the board lists, riftpipe boards and the key store`

---

# Out of scope

- **Several live sessions in one browser tab** (decision 1b). Sketch for a later plan: riftpipe-web's
  global `ACTIVE` session (`gossip::set_active` / `clear_active`) and `opfs::active_board()` become a
  map topic → session; every file export takes a board (`readFileIn` already does for reads, step 4);
  one iroh endpoint joins several gossip topics; `riftpipe:file-changed` details carry the topic; the
  app's `fsOf` then gives every board a writable fs and the All view loses its read-only cards.
- Renaming the `project` identifier in boardCore / the CLI JSON `project` key.
- A local rename of a board's slug after it is added (remove + add again does it).
- Removing a board from a browser's list in the UI and deleting its OPFS copy (native `boards remove`
  exists; the browser gets it with the multi-session work).
- Moving `votes.wal` in `flatten`.
- Native multi-board in one tokio runtime / one iroh endpoint for all boards (step 8 uses a thread and an
  endpoint per board).
- Any change to the sync protocol, trust log, epochs or access modes.
- Phone/other platforms' key stores (Windows Credential Manager): the File backend covers them.
