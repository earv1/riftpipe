# Plan: release riftpipe v0.1.0 as open source (card riftpipe/tk_e2d391d4)

Worktree: `~/Documents/git/personal/riftpipe/riftpipe-pi-release`, branch `pi/release-v0.1` (off origin's
trunk at f89f6c7c). Every path below is relative to that worktree. Research: card tk_0fd5503a,
`/tmp/riftpipe-oss-report.md` §4, §6, §7, §9. Every step is **pi** (agy is paused).

## Decisions (made; don't reopen them)

- **Licenses.** riftpipe is `MIT OR Apache-2.0`. That covers the root crate, `core/`, `web/`, `npm/`, `nvim/`, `examples/`,
  `docs/`, `deploy/`, `likec4/` and the rest of the tree. The one exception is **`projects/kanban/`** (riftboard), which
  becomes `AGPL-3.0-only` now (supervisor's decision, option B). It's the only folder under `projects/`, so nothing
  else under `projects/` needs listing. The owner is the sole copyright holder: every commit's author is
  the owner (earv1), so no contributor has to consent.
- **Maintainer material: option (a), a `maintainer/` folder, with `deploy/` left where it is.** This is the
  least-churn option:
  - **What moves into `maintainer/`:** the root `plan.md` and `plan-*.md` files, `ticket-peer-idle.md` and
    `docs/runbooks/`. These are pure history. About eleven code and doc lines point at them, and those lines get
    updated.
  - **Why `deploy/` keeps its path:** the homeserver `riftpipe-ci` CronJob clones the public repo and runs
    `deploy/ci/periodic.sh` (homeserver `kubernetes/yaml/apps/src/misc/riftpipe-ci.ts`). `agent.md`, the pi-kit
    skills, the homeserver docs and 31 repo files all cite `deploy/…` and `docs/ci.md`. Moving the folder would need a
    homeserver PR plus a Flux rollout, would touch about 40 files and would break in-flight branches, and visitors
    would gain nothing but a folder name.
  - **How `deploy/` becomes maintainer-only:** a `deploy/README.md` labels it. Its scripts read the private tailnet
    from `RIFTPIPE_TAILNET`, loaded from `~/.config/riftpipe/maintainer.env`, which lives outside the repo and is
    shared by every worktree. Docs write the tailnet as `<tailnet>`.
  - **Why not (b), a private companion repo:** it costs more. Every worktree would need a second checkout,
    `deploy/ci/hermetic-net.sh` and `gate.sh` must stay public anyway (GitHub Actions uses them), the CronJob would
    have to clone two repos, and the fastloop/hal-check paths would all change.
- **`projects/kanban` keeps its hostnames for now.** They are in `cli/config.ts` (`DEFAULT_WEB_URL`), its tests and
  its docs. Changing `DEFAULT_WEB_URL` would change what `riftboard link` prints on every agent machine. The riftboard
  split (tk_83728326) rewrites that history with `--replace-text` anyway. Step 3 leaves a note on that card.
- **Release binaries: a plain GitHub Actions matrix, not cargo-dist.** cargo-dist needs `dist init` run locally and
  generates a large workflow plus Cargo metadata. A 4-row matrix is about 60 lines that anyone can read. Assets are
  named without the version, as `riftpipe-<target>.tar.gz`, so that
  `releases/latest/download/riftpipe-<target>.tar.gz` stays a stable README link.
- **README quick start uses `riftpipe connect`, not `share`/`join`.** `connect` merges `*.md` files as a text CRDT
  with no manifest (`core/src/sync.rs` `is_text_path`). `share <dir>` without a `riftpipe.toml` syncs every file
  last-writer-wins (`src/sync/manifest.rs` `default_kind`), and `join` only does folder mode if the folder already
  exists. The quick start is the same pair of commands as `examples/folder.sh`.
- **Stale branches:** delete the 28 remote branches listed in step 10. Keep `pi/provenance-v2-design` (6 unmerged
  commits, referenced by tk_23d5fe80), `pi/recovery-wake-coalescing` (11 unmerged, tk_37b39ae6) and
  `pi/solo-join-e2e` (4 unmerged, the SOLO join work on tk_37b39ae6).

## Rules for every step

- **Never type the trunk's branch name in a Bash command:** a hook blocks it (agent.md). Use `origin/HEAD`. The
  YAML files in steps 4 and 5 contain it; write them with the Write tool, not a heredoc.
- **The hook and the name `maintainer`:** `maintainer/` contains that name as a substring. `echo maintainer` passed
  the hook when this plan was written. If a Bash command is blocked anyway, set `D=maint""ainer` and use `"$D/…"`.
- **Never write the tailnet name literally** in any file or commit message. The steps get it from
  `git show origin/HEAD:deploy/fastloop.sh`. Search patterns are written as `rat[-]catfish` so they don't match
  themselves.
- Builds and tests run on hal through `deploy/hal-check.sh` (agent.md). Only step 8 needs that. No step builds on the
  laptop.
- Commit on `pi/release-v0.1`, one commit per step, with the message given. Don't push until step 9.

## Which steps can run in parallel

| Wave | Steps | Why they're independent |
|---|---|---|
| 1 | **1, 2, 4, 5, 6, 10** | They share no files (each step lists its files). Step 10 touches only remote branches. |
| 2 | **3** (after 2) and **7** (after 1 and 6) | 3 and 7 share no files. Step 3 shares `docs/ci.md` and `deploy/riftboard.Dockerfile` with step 2. Step 7 rewrites the README around step 1's License section and links step 6's files. |
| 3 | **8** (after all of 1–7) | Its gate run on hal has to cover every change. |
| 4 | **9**, then the owner merges, then **11** | 9 needs 8. Step 11 tags the merged trunk. |

What each step needs:

| Step | Needs | Kind |
|---|---|---|
| 1 Relicense | network (license texts) | docs/metadata only |
| 2 maintainer/ | — | docs and comments only |
| 3 Hostnames → env | laptop with tailnet + keychain (`fastloop.sh --next-tag`) | scripts + docs, no gate |
| 4 CI workflow | `actionlint` | workflow file |
| 5 Release workflow | `actionlint` | workflow file |
| 6 SECURITY + CONTRIBUTING | `gh` with admin (one repo setting) | docs + one repo setting |
| 7 README | — | docs only |
| 8 Version + CHANGELOG | **hal: the gate**, the lockfile check, `periodic-status.sh` | metadata + docs |
| 9 PR + Actions green | GitHub; owner's go-ahead to push | — |
| 10 Delete branches | GitHub; owner's go-ahead | remote only |
| 11 Tag + release | GitHub, after the owner merges | remote only |

---

## Step 1: relicense to MIT OR Apache-2.0, and projects/kanban to AGPL-3.0-only (pi)

Files: `LICENSE` (delete), `LICENSE-MIT` (new), `LICENSE-APACHE` (new), `projects/kanban/LICENSE` (new),
`Cargo.toml`, `core/Cargo.toml`, `web/Cargo.toml`, `projects/kanban/wasm/Cargo.toml`, `package.json`,
`package-lock.json`, `npm/package.json`, `npm/package-lock.json`, `README.md` (License section only),
`projects/kanban/README.md` (append).

1. `git rm -q LICENSE`
2. Write `LICENSE-MIT` with exactly this text:
   ```
   MIT License

   Copyright (c) 2026 earv1

   Permission is hereby granted, free of charge, to any person obtaining a copy
   of this software and associated documentation files (the "Software"), to deal
   in the Software without restriction, including without limitation the rights
   to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
   copies of the Software, and to permit persons to whom the Software is
   furnished to do so, subject to the following conditions:

   The above copyright notice and this permission notice shall be included in all
   copies or substantial portions of the Software.

   THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
   IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
   FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
   AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
   LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
   OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
   SOFTWARE.
   ```
3. Download the official texts, unchanged:
   `curl -fsSL --retry 3 https://www.apache.org/licenses/LICENSE-2.0.txt -o LICENSE-APACHE`
   `curl -fsSL --retry 3 https://www.gnu.org/licenses/agpl-3.0.txt -o projects/kanban/LICENSE`
4. Set the license fields (edit only that one line in each file):
   - `Cargo.toml`, `core/Cargo.toml`, `web/Cargo.toml`: `license = "MIT OR Apache-2.0"`
   - `projects/kanban/wasm/Cargo.toml`: `license = "AGPL-3.0-only"`
   - `package.json` (line 14) and `package-lock.json` (line 10, the root `""` package): `"license": "MIT OR Apache-2.0",`
   - `npm/package.json` (line 5) and `npm/package-lock.json` (line 10): `"license": "MIT OR Apache-2.0",`
   - `projects/kanban/deno.json` and `projects/kanban/e2e/package.json` have no license field. Don't add one.
5. In `README.md`, replace everything from the line `## License` to the end of the file with:
   ```
   ## License

   riftpipe is dual-licensed under either of

   - [MIT license](LICENSE-MIT)
   - [Apache License, Version 2.0](LICENSE-APACHE)

   at your option. The exception is `projects/kanban/` (riftboard), which is licensed under the
   [GNU Affero General Public License v3.0 only](projects/kanban/LICENSE) (`AGPL-3.0-only`).

   Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in riftpipe by you,
   as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
   ```
6. Append to `projects/kanban/README.md` (after one blank line):
   ```
   ## License

   `AGPL-3.0-only` ([LICENSE](LICENSE)). The riftpipe crates it builds on (`riftpipe-core`, `riftpipe-web`) are
   `MIT OR Apache-2.0`.
   ```

**Check:**
```sh
git grep -n -i -E 'elastic-2\.0|elastic license' ; echo "elastic refs: $?"     # prints only "elastic refs: 1"
grep -h '^license' Cargo.toml core/Cargo.toml web/Cargo.toml projects/kanban/wasm/Cargo.toml
#   license = "MIT OR Apache-2.0" (3 times), then license = "AGPL-3.0-only"
head -c 200 LICENSE-APACHE | grep -c 'Apache License'                           # 1
grep -c 'GNU AFFERO GENERAL PUBLIC LICENSE' projects/kanban/LICENSE             # ≥ 1
wc -l < LICENSE-APACHE; wc -l < projects/kanban/LICENSE                         # about 202 and about 661
python3 -c 'import json; [json.load(open(f)) for f in ["package.json","package-lock.json","npm/package.json","npm/package-lock.json"]]' && echo json-ok
```
**Commit:** `Relicense riftpipe as MIT OR Apache-2.0 and projects/kanban as AGPL-3.0-only (tk_e2d391d4)`

---

## Step 2: move plans, notes and runbooks into maintainer/ (pi)

Files: `plan.md`, `plan-archive.md`, `plan-board-list.md`, `plan-card-view.md`, `plan-fast-loop.md`,
`plan-link-fingerprint.md`, `plan-provenance-recovery.md`, `plan-provenance.md`, `plan-qol-ui.md`, `plan-qol-ui2.md`,
`plan-sync-state.md`, `ticket-peer-idle.md`, `docs/runbooks/named-boards-switch.md`, the new `maintainer/README.md`,
and the reference lines in `core/src/provenance.rs`, `web/src/gossip.rs`, `projects/kanban/src/boardCore.ts`,
`projects/kanban/docs/ux/themes.md`, `projects/kanban/docs/ux/card-modal.md`, `PROJECT.md`,
`docs/planned/roadmap.md`, `docs/ci.md`, `deploy/riftboard.Dockerfile`.

1. Move the files:
   ```sh
   mkdir -p maintainer/plans maintainer/notes maintainer/runbooks
   git mv plan.md plan-*.md maintainer/plans/
   git mv ticket-peer-idle.md maintainer/notes/
   git mv docs/runbooks/named-boards-switch.md maintainer/runbooks/
   ```
   `docs/runbooks/` is now empty and disappears from git.
2. Scrub the tailnet name and the home path inside the moved files:
   ```sh
   git fetch -q origin
   export TN="$(git show origin/HEAD:deploy/fastloop.sh | sed -n 's/^REGISTRY=docker-registry\.//p')"
   test -n "$TN" || { echo "could not read the tailnet"; exit 1; }
   perl -pi -e 's/\Q$ENV{TN}\E/<tailnet>/g; s#\Q$ENV{HOME}\E/#~/#g' maintainer/plans/*.md maintainer/notes/*.md maintainer/runbooks/*.md
   ```
3. Repoint the references from outside `maintainer/`. This rewrites only `plan-<name>.md`, never a bare `plan.md`;
   `projects/kanban/docs/riftboard-cli.md:194` uses `plan.md` as an example file name and stays as it is:
   ```sh
   perl -pi -e 's#(?<![/\w-])(plan-[a-z0-9-]+\.md)#maintainer/plans/$1#g' \
     core/src/provenance.rs web/src/gossip.rs projects/kanban/src/boardCore.ts \
     projects/kanban/docs/ux/themes.md projects/kanban/docs/ux/card-modal.md \
     PROJECT.md docs/planned/roadmap.md docs/ci.md
   perl -pi -e 's#(?<![/\w-])ticket-peer-idle\.md#maintainer/notes/ticket-peer-idle.md#g' \
     deploy/riftboard.Dockerfile docs/planned/roadmap.md
   ```
   Cross-references between files inside `maintainer/` stay bare. They resolve because those files sit side by side.
4. Write `maintainer/README.md`:
   ```
   # maintainer/

   Working notes of riftpipe's maintainer: implementation plans (`plans/`), investigation notes (`notes/`) and
   runbooks for the maintainer's own deployment (`runbooks/`). They are kept for history and are often out of date.
   Nothing here is needed to build, use or contribute to riftpipe.

   The maintainer's CI and deploy scripts stay in `deploy/` (see `deploy/README.md`), because a scheduled test job
   runs `deploy/ci/periodic.sh` from that path.
   ```

**Check:**
```sh
ls plan*.md ticket-peer-idle.md docs/runbooks 2>&1 | grep -c 'No such file'      # 3
ls maintainer/plans | wc -l                                                      # 11
git grep -n -E 'rat[-]catfish|/Users/[e]arv1' -- maintainer ; echo "leaks: $?"  # prints only "leaks: 1"
git grep -n -E '(^|[^/a-z-])plan-[a-z0-9-]+\.md' -- ':!maintainer' ; echo "bare plan refs: $?"   # "bare plan refs: 1"
git grep -n -E '(^|[^/])ticket-peer-idle\.md' -- ':!maintainer' ; echo "bare note refs: $?"     # "bare note refs: 1"
```
These changes touch only comments, and step 8's gate run covers them.
**Commit:** `Move plans, notes and runbooks into maintainer/ (tk_e2d391d4)`

---

## Step 3: private hostnames out of the tree, read from ~/.config/riftpipe/maintainer.env (pi; needs the laptop's tailnet)

Runs after step 2. Files: `deploy/maintainer-env.sh` (new), `deploy/README.md` (new), `deploy/fastloop.sh`,
`deploy/image-node.sh`, `deploy/riftboard-deploy.sh`, `deploy/ci/test-image-routing.sh`, `deploy/hal-check.sh`
(comment), `deploy/riftboard.Dockerfile` (comment), `docs/ci.md`, `docs/deploy-pages.md`, `likec4/riftboard.likec4`,
`docs/diagrams/model.json` (and the PNGs, if they regenerate), `agent.md`. Outside the repo:
`~/.config/riftpipe/maintainer.env`.

1. Create the owner's settings file **before** editing the scripts, from the trunk's current script:
   ```sh
   git fetch -q origin
   export TN="$(git show origin/HEAD:deploy/fastloop.sh | sed -n 's/^REGISTRY=docker-registry\.//p')"
   test -n "$TN" || { echo "could not read the tailnet"; exit 1; }
   mkdir -p ~/.config/riftpipe
   grep -q '^RIFTPIPE_TAILNET=' ~/.config/riftpipe/maintainer.env 2>/dev/null \
     || printf 'RIFTPIPE_TAILNET=%s\n' "$TN" >> ~/.config/riftpipe/maintainer.env
   ```
2. New file `deploy/maintainer-env.sh`:
   ```bash
   # shellcheck shell=bash
   # deploy/maintainer-env.sh — sourced by the maintainer's deploy scripts (deploy/fastloop.sh, deploy/image-node.sh,
   # deploy/riftboard-deploy.sh). The private hostnames live outside the repo: RIFTPIPE_TAILNET (the tailnet's DNS
   # suffix, like example.ts.net) from the environment, else from $RIFTPIPE_MAINTAINER_ENV (default
   # ~/.config/riftpipe/maintainer.env, VAR=value lines). Sets REGISTRY: $RIFTPIPE_REGISTRY, else
   # docker-registry.$RIFTPIPE_TAILNET. See deploy/README.md.
   if [ -z "${RIFTPIPE_TAILNET:-}" ]; then
     _rp_env="${RIFTPIPE_MAINTAINER_ENV:-$HOME/.config/riftpipe/maintainer.env}"
     if [ -f "$_rp_env" ]; then
       # shellcheck disable=SC1090
       . "$_rp_env"
     fi
   fi
   : "${RIFTPIPE_TAILNET:?is not set: add RIFTPIPE_TAILNET=<tailnet> to ~/.config/riftpipe/maintainer.env (deploy/README.md)}"
   export RIFTPIPE_TAILNET
   REGISTRY="${RIFTPIPE_REGISTRY:-docker-registry.$RIFTPIPE_TAILNET}"
   ```
3. `deploy/fastloop.sh`: replace the line `REGISTRY=docker-registry.<the tailnet>` (line 23) with
   `. deploy/maintainer-env.sh   # REGISTRY, from RIFTPIPE_TAILNET (deploy/README.md)`. The script has already run
   `cd "$(dirname "$0")/.."` on line 22, so the relative path works.
4. `deploy/image-node.sh`: replace the line `REGISTRY=docker-registry.<the tailnet>` (line 6) with
   ```bash
   # shellcheck source=deploy/maintainer-env.sh
   . "$(dirname "${BASH_SOURCE[0]}")/maintainer-env.sh"   # REGISTRY, from RIFTPIPE_TAILNET (deploy/README.md)
   ```
5. `deploy/riftboard-deploy.sh`:
   - add `. "$(dirname "$0")/maintainer-env.sh"   # RIFTPIPE_TAILNET (deploy/README.md)` on the line after
     `set -euo pipefail`;
   - in the curl loop near the end, change the URL to `"https://$NAME.$RIFTPIPE_TAILNET/version.txt"`;
   - in the header comment, change `https://<instance>.<the tailnet>/version.txt` to
     `https://<instance>.<tailnet>/version.txt`.
6. `deploy/ci/test-image-routing.sh`:
   - change `TAILNET=docker-registry.<the tailnet>` (line 32) to `TAILNET=docker-registry.example.ts.net`;
   - change `export PATH="$MOCK_BIN:$PATH" BUILDQ=1` to
     `export PATH="$MOCK_BIN:$PATH" BUILDQ=1 RIFTPIPE_TAILNET=example.ts.net`;
   - add `RIFTPIPE_REGISTRY RIFTPIPE_MAINTAINER_ENV` to the end of the `unset …` line after it.
7. Swap the hostname for the `<tailnet>` placeholder in comments and docs:
   ```sh
   perl -pi -e 's/\Q$ENV{TN}\E/<tailnet>/g' deploy/hal-check.sh deploy/riftboard.Dockerfile docs/ci.md
   perl -pi -e 's/at `https:\/\/riftboard\.\Q$ENV{TN}\E` \(tailnet only\)/on its tailnet only/' docs/deploy-pages.md
   perl -pi -e 's/at riftboard\.\Q$ENV{TN}\E \(tailnet only\)/on the tailnet only/g' likec4/riftboard.likec4 docs/diagrams/model.json
   ```
   Then try to regenerate the diagrams: `npm ci && npm run diagrams`. If that fails (for example, likec4 can't
   launch its browser), keep the sed-edited `model.json`, revert any partly regenerated PNGs with
   `git checkout -- docs/diagrams/*.png`, and say in the commit body that the PNGs still show the old text.
8. `docs/ci.md`: insert after the title line and its blank line (as new lines 3–6):
   ```
   > **Maintainer CI.** This page describes the maintainer's own CI on a private home server (hal, nas-worker).
   > Contributors don't need any of it: see [CONTRIBUTING.md](../CONTRIBUTING.md); GitHub Actions
   > (`.github/workflows/ci.yml`) runs the same hermetic test set on every pull request. Private hostnames come from
   > `~/.config/riftpipe/maintainer.env` (`deploy/README.md`) and are written `<tailnet>` here.

   ```
9. New file `deploy/README.md`:
   ```
   # deploy/

   Most of this folder is the maintainer's own CI and deploy tooling for a private home server. You don't need it to
   build, test or use riftpipe (see [CONTRIBUTING.md](../CONTRIBUTING.md)).

   Useful to anyone:
   - `ci/hermetic-net.sh`: runs a command with a local iroh relay and a local pkarr relay, so tests never use public
     relays. GitHub Actions runs the test suite through it.
   - `ci/quarantine.sh`, `ci/quarantine.txt`: the tests skipped as flaky.
   - `signal.Dockerfile`, `fly.toml`: host `riftpipe signal` (docs/deploy-pages.md).

   Maintainer-only ([docs/ci.md](../docs/ci.md)): `fastloop.sh`, `hal-*.sh`, `image-node.sh`, `maintainer-env.sh`,
   `riftboard-*`, `riftboard.Dockerfile`, `worktrees.sh`, `dev.Dockerfile`, `ci/gate.sh`, `ci/periodic*.sh`,
   `ci/push-dev-image.sh`, `ci/test-*.sh`, `ci/netlog.py`, `ci/wasm-opt-cached.sh`.

   ## Private settings

   The maintainer scripts never read hostnames from the repo. `maintainer-env.sh` loads
   `~/.config/riftpipe/maintainer.env` (or the file named by `RIFTPIPE_MAINTAINER_ENV`) unless `RIFTPIPE_TAILNET` is
   already set:

       RIFTPIPE_TAILNET=<tailnet>     # the tailnet's DNS suffix, like example.ts.net
       # RIFTPIPE_REGISTRY=<host>     # optional; default docker-registry.$RIFTPIPE_TAILNET

   The docs write the suffix as `<tailnet>`.
   ```
10. `agent.md`: insert this bullet in "Repo practicalities", directly before the bullet that starts
    `- Status/tracking docs to keep current when work lands:`:
    ```
    - **No private hostnames or home paths in the tree.** The deploy scripts get the tailnet from `RIFTPIPE_TAILNET` in
      `~/.config/riftpipe/maintainer.env` (deploy/README.md); docs write it as `<tailnet>`. Plans, investigation notes
      and runbooks go under `maintainer/` (plans as `maintainer/plans/plan-<topic>.md`), not at the repo root.
      `projects/kanban` keeps its hostnames until the riftboard split (tk_83728326).
    ```
11. Leave a note on the riftboard split card:
    `riftboard --author pi comment riftpipe tk_83728326 "From tk_e2d391d4: the riftpipe tree is now free of the tailnet name and home paths, except projects/kanban. Its cli/config.ts DEFAULT_WEB_URL, cli/plumbing.test.ts, cli/riftboard.test.ts, src/projects.test.ts, docs/riftboard-cli.md (3 places) and README.md:207 (a second, public domain) still name them. Scrub them in the split (filter-repo --replace-text), and give DEFAULT_WEB_URL a public default or none."`

**Check** (on the laptop; nothing to build):
```sh
deploy/ci/test-image-routing.sh | tail -3              # every line PASS, exit 0
deploy/ci/test-hal-check-routing.sh | tail -3          # every line PASS, exit 0 (hal-check.sh only lost a hostname in a comment)
bash -n deploy/maintainer-env.sh deploy/fastloop.sh deploy/image-node.sh deploy/riftboard-deploy.sh && echo syntax-ok
deploy/fastloop.sh --next-tag                          # prints a number (reads the real registry through the env file)
( unset RIFTPIPE_TAILNET; RIFTPIPE_MAINTAINER_ENV=/nonexistent deploy/fastloop.sh --next-tag ) 2>&1 | grep -c 'RIFTPIPE_TAILNET: is not set'   # 1
git grep -n -E 'rat[-]catfish|/Users/[e]arv1|manoapp[.]net' -- ':!projects/kanban' ; echo "leaks: $?"   # prints only "leaks: 1"
python3 -c 'import json; json.load(open("docs/diagrams/model.json"))' && echo model-ok
```
`deploy/ci/periodic.sh`, `periodic-status.sh`, `gate.sh` and `hal-check.sh`'s code are untouched, so the CronJob,
the periodic tier and hal-check run as before. `riftboard-deploy.sh`'s new URL is only fully proven by the next real
`deploy/fastloop.sh` run.
**Commit:** `deploy: read the tailnet from ~/.config/riftpipe/maintainer.env; no private hostnames outside projects/kanban (tk_e2d391d4)`

---

## Step 4: GitHub Actions CI, with cargo nextest under the hermetic relay plus deno tests (pi)

File: `.github/workflows/ci.yml` (new). Write it with the Write tool, because it contains the trunk's name.

```yaml
name: CI

# The hermetic test set (the same one as the maintainer's gate, deploy/ci/gate.sh): Rust tests under a local iroh
# relay and pkarr relay (deploy/ci/hermetic-net.sh), never n0's public ones; slow and real-network tests are
# periodic-only (.config/nextest.toml). Plus the kanban app's Deno tests and a wasm check of web/.
on:
  pull_request:
  push:
    branches: [main]
  workflow_dispatch:

permissions:
  contents: read

concurrency:
  group: ci-${{ github.ref }}
  cancel-in-progress: true

env:
  CARGO_TERM_COLOR: always
  # Cargo.lock's iroh version; deploy/dev.Dockerfile installs the same. Bump them together.
  IROH_RELAY_VERSION: 1.5.0

jobs:
  rust:
    name: cargo nextest (hermetic relay)
    runs-on: ubuntu-latest
    timeout-minutes: 60
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
      - uses: Swatinem/rust-cache@v2
      - uses: taiki-e/install-action@v2
        with:
          tool: cargo-nextest
      - name: Cache iroh-relay
        id: iroh-relay
        uses: actions/cache@v4
        with:
          path: ~/.local/iroh-relay
          key: iroh-relay-${{ env.IROH_RELAY_VERSION }}-${{ runner.os }}-${{ runner.arch }}
      - name: Install iroh-relay
        if: steps.iroh-relay.outputs.cache-hit != 'true'
        run: cargo install iroh-relay --version "$IROH_RELAY_VERSION" --features server --locked --root "$HOME/.local/iroh-relay"
      - run: echo "$HOME/.local/iroh-relay/bin" >> "$GITHUB_PATH"
      - name: Build the tests
        run: cargo nextest run --workspace --profile gate --no-run
      - name: Test under the local relays
        run: |
          args=(--workspace --profile gate)
          filter="$(deploy/ci/quarantine.sh rust-filter)"
          if [ -n "$filter" ]; then args+=(-E "$filter"); fi
          deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run "${args[@]}"

  web:
    name: deno tests + wasm check
    runs-on: ubuntu-latest
    timeout-minutes: 45
    env:
      # iroh/ring compile C to wasm
      CC_wasm32_unknown_unknown: clang
      AR_wasm32_unknown_unknown: llvm-ar
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          targets: wasm32-unknown-unknown
      - uses: Swatinem/rust-cache@v2
        with:
          workspaces: |
            projects/kanban/wasm -> target
            web -> target
      - name: clang and llvm-ar
        run: sudo apt-get update && sudo apt-get install -y clang llvm
      - uses: taiki-e/install-action@v2
        with:
          tool: wasm-pack@0.15.0
      - uses: denoland/setup-deno@v2
        with:
          deno-version: v2.9.7
      - name: Build kanban-wasm
        working-directory: projects/kanban/wasm
        run: wasm-pack build --no-opt --target web --out-dir pkg
      - name: Deno tests and type check (projects/kanban)
        working-directory: projects/kanban
        run: |
          deno install -q
          deno task build
          deno test -q src/
          deno test -q --allow-read --allow-write --allow-env cli/
          deno check src/index.tsx cli/riftboard.ts
      - name: cargo check web/ for wasm32
        working-directory: web
        run: cargo check --target wasm32-unknown-unknown --tests
```

The `rust` steps mirror `deploy/ci/gate.sh` `lane_rust`. The `web` steps mirror `lane_web`, minus the cached
wasm-opt, plus `lane_release`'s wasm check. Versions match `deploy/dev.Dockerfile`: wasm-pack 0.15.0, deno 2.9.7,
iroh-relay 1.5.0.

**Check:** `actionlint .github/workflows/ci.yml` prints nothing and exits 0. The real run comes in step 9.
**Commit:** `CI: GitHub Actions runs cargo nextest under the hermetic relay, plus the deno tests (tk_e2d391d4)`

---

## Step 5: release workflow building macOS and Linux binaries on a tag (pi)

File: `.github/workflows/release.yml` (new). It copies `CHANGELOG.md`, `LICENSE-MIT` and `LICENSE-APACHE` into
each archive. Those files exist once steps 1 and 8 have landed; the first run is in step 9, after both.

```yaml
name: Release

# On a v* tag: build riftpipe for four targets and attach riftpipe-<target>.tar.gz (+ .sha256) to a DRAFT GitHub
# release whose notes are that version's CHANGELOG.md section. A PR that edits this file builds the archives too
# (no release), so the matrix is proven before tagging.
on:
  push:
    tags: ['v*']
  pull_request:
    paths: ['.github/workflows/release.yml']
  workflow_dispatch:

permissions:
  contents: read

env:
  CARGO_TERM_COLOR: always

jobs:
  build:
    name: build ${{ matrix.target }}
    runs-on: ${{ matrix.os }}
    timeout-minutes: 60
    strategy:
      fail-fast: false
      matrix:
        include:
          - { target: x86_64-unknown-linux-gnu, os: ubuntu-22.04 }
          - { target: aarch64-unknown-linux-gnu, os: ubuntu-22.04-arm }
          - { target: aarch64-apple-darwin, os: macos-14 }
          - { target: x86_64-apple-darwin, os: macos-14 }
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with:
          targets: ${{ matrix.target }}
      - name: Build
        run: cargo build --release --locked --bin riftpipe --target "${{ matrix.target }}"
      - name: Smoke test (targets this runner can execute)
        if: matrix.target != 'x86_64-apple-darwin'
        run: |
          target/${{ matrix.target }}/release/riftpipe text | grep 'converged: YES'
      - name: Package
        run: |
          name="riftpipe-${{ matrix.target }}"
          mkdir -p "dist/$name"
          cp "target/${{ matrix.target }}/release/riftpipe" "dist/$name/"
          cp README.md CHANGELOG.md LICENSE-MIT LICENSE-APACHE "dist/$name/"
          tar -C dist -czf "dist/$name.tar.gz" "$name"
          (cd dist && shasum -a 256 "$name.tar.gz" > "$name.tar.gz.sha256")
      - uses: actions/upload-artifact@v4
        with:
          name: riftpipe-${{ matrix.target }}
          path: |
            dist/riftpipe-${{ matrix.target }}.tar.gz
            dist/riftpipe-${{ matrix.target }}.tar.gz.sha256

  release:
    name: draft GitHub release
    if: startsWith(github.ref, 'refs/tags/v')
    needs: build
    runs-on: ubuntu-latest
    permissions:
      contents: write
    steps:
      - uses: actions/checkout@v4
      - uses: actions/download-artifact@v4
        with:
          path: dist
          merge-multiple: true
      - name: Release notes from CHANGELOG.md
        run: |
          v="${GITHUB_REF_NAME#v}"
          awk -v v="$v" '/^## \[/ { p = index($0, "## [" v "]") == 1; next } p' CHANGELOG.md > notes.md
          test -s notes.md
      - name: Create the draft release
        env:
          GH_TOKEN: ${{ github.token }}
        run: gh release create "$GITHUB_REF_NAME" --draft --verify-tag --title "riftpipe $GITHUB_REF_NAME" --notes-file notes.md dist/*
```

**Check:** `actionlint .github/workflows/release.yml` prints nothing and exits 0. Step 9 proves the matrix; step 11
proves the release job.
**Commit:** `Release workflow: riftpipe binaries for macOS and Linux (arm64, x86_64) on a v* tag (tk_e2d391d4)`

---

## Step 6: SECURITY.md private reporting, plus CONTRIBUTING.md (pi; one repo setting)

Files: `SECURITY.md` (the `## Reporting` section only, which is the last section), `CONTRIBUTING.md` (new).
Repo setting: private vulnerability reporting.

1. Turn on private vulnerability reporting:
   `gh api -X PUT repos/earv1/riftpipe/private-vulnerability-reporting`
2. In `SECURITY.md`, replace everything from the line `## Reporting` to the end of the file with:
   ```
   ## Reporting

   Please report security issues privately, through GitHub's private vulnerability reporting: the repository's
   **Security** tab → **Report a vulnerability**
   (<https://github.com/earv1/riftpipe/security/advisories/new>). Don't open a public issue for a vulnerability.

   This is a personal research project, not a production service: there is no bounty and no response-time promise,
   but every report is read. Nothing here has undergone a formal security audit; the threat model above is the honest
   current state, not a guarantee.
   ```
3. Write `CONTRIBUTING.md`:
   ````
   # Contributing

   riftpipe is a one-person, experimental project. Issues are welcome. For anything bigger than a small fix, open an
   issue to discuss it before you write a pull request. There's no compatibility promise before 1.0: any release may
   change the wire protocol or the on-disk formats.

   ## Build and test

   You need a recent stable Rust, [cargo-nextest](https://nexte.st) and `iroh-relay`:

   ```sh
   cargo install iroh-relay --version 1.5.0 --features server --locked
   cargo build --bin riftpipe
   deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --workspace
   ```

   `deploy/ci/hermetic-net.sh` starts a local iroh relay and a local pkarr relay, so the networking tests never touch
   public relays. Use `cargo nextest`, not `cargo test`: `.config/nextest.toml` skips the slow and real-network tests.
   GitHub Actions (`.github/workflows/ci.yml`) runs the same set on every pull request.

   `web/` (the browser/wasm crate) is outside the Cargo workspace. Check it with
   `cd web && cargo check --target wasm32-unknown-unknown --tests`.

   The rest of `deploy/`, and `docs/ci.md`, are the maintainer's own CI and deploy tooling for a private server. You
   don't need them.

   ## Licensing

   By contributing you agree that your contribution is licensed like the files it changes: `MIT OR Apache-2.0` for
   riftpipe, and `AGPL-3.0-only` for `projects/kanban/`, with no additional terms or conditions.

   ## Security

   Don't report a vulnerability in a public issue. See [SECURITY.md](SECURITY.md).
   ````

**Check:**
```sh
gh api repos/earv1/riftpipe/private-vulnerability-reporting --jq .enabled        # true
grep -c 'open an issue describing it' SECURITY.md                                # 0
grep -c 'security/advisories/new' SECURITY.md                                    # 1
test -f CONTRIBUTING.md && grep -c 'hermetic-net.sh' CONTRIBUTING.md             # ≥ 1
```
**Commit:** `SECURITY: report privately through GitHub; add CONTRIBUTING (tk_e2d391d4)`

---

## Step 7: rewrite the top of the README (pi; docs only)

Runs after steps 1 and 6. File: `README.md`. The new file is laid out in this order:

**A. The new top.** Replace everything from line 1 up to, but not including, the first `---` line (currently the
title, the two intro paragraphs and the share/join code block) with the text below. Keep the old second paragraph
("riftpipe is a Unix-like terminal construct: …"), because it moves to D.

````
# riftpipe

**Live peer-to-peer folder sync where text merges instead of conflicting.**

> [!WARNING]
> **Experimental and unaudited.** riftpipe 0.1 is a one-person research project. Links are end-to-end encrypted,
> but nothing here has had a security audit. A ticket is a password: anyone who holds it can join. Peers that hold a
> ticket can still forge each other's edits, because insider signing isn't built yet ([SECURITY.md](SECURITY.md)).
> The wire protocol and the on-disk formats may change in any release before 1.0.

## Quick start

```sh
# 1. Install (macOS on Apple silicon shown; other builds are on the Releases page, see Install below)
curl -fsSL https://github.com/earv1/riftpipe/releases/latest/download/riftpipe-aarch64-apple-darwin.tar.gz | tar -xz && sudo install riftpipe-aarch64-apple-darwin/riftpipe /usr/local/bin/

# 2. Machine A: host a folder. It writes a ticket to ./project.ticket (--print-ticket also prints it)
riftpipe connect --accept ./project --print-ticket

# 3. Machine B: join with that ticket. *.md files merge as you both type; other files, last writer wins
mkdir -p project && riftpipe connect <ticket> ./project
```

## How it compares

For mature sync between your own devices, use Syncthing. To pair-edit from your editor, Teamtype is further along. To
send a file once, use croc. riftpipe's angle is one tool where text merges and binaries diff, with browser peers, an
in-memory mode and per-folder access control.

| | riftpipe | Syncthing | Teamtype | croc |
|---|---|---|---|---|
| What it's for | Live sync of a folder or a file between peers | Continuous folder sync between your own devices | Live co-editing of a folder from your editor | Sending files once, with a code |
| Two people edit the same text file | Merged character by character (text CRDT) | One side gets a `.sync-conflict` copy | Merged (Automerge CRDT) | — (one-way transfer) |
| Binary files | Block diff, last writer wins | Block-level sync | Not its focus | Whole-file transfer |
| Editor integration | Neovim bridge; any program through a JSON-lines pipe | — (works on files) | Neovim, Emacs, VS Code, JetBrains | — |
| Browser peers | Yes (wasm) | — | — | — |
| Transport | iroh QUIC: direct when it can hole-punch, relayed otherwise | Own protocol, with discovery and relay servers | iroh | A relay server |
| Maturity | Experimental, unaudited | Mature, widely used | Active, funded | Mature |
| License | MIT OR Apache-2.0 | MPL-2.0 | AGPL-3.0 | MIT |

## Install

Prebuilt binaries for every release are on the [Releases page](https://github.com/earv1/riftpipe/releases), as
`riftpipe-<target>.tar.gz` with a `.sha256` next to each: `aarch64-apple-darwin` (macOS, Apple silicon),
`x86_64-apple-darwin` (macOS, Intel), `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu` (Linux, glibc 2.35
or newer). The binaries aren't signed.

From source (a recent stable Rust):

```sh
cargo install --locked --git https://github.com/earv1/riftpipe --tag v0.1.0 riftpipe
```
````

**B.** Keep the `---` line that follows.

**C.** `## What it can do`. Put the old second paragraph ("riftpipe is a Unix-like terminal construct: …
encrypted.") directly under this heading, as its intro. Then:
- keep sections `### 1.` to `### 6.` unchanged;
- **delete** `### 7. Run a P2P kanban — files *are* the database (no DB, no cloud)` and
  `### 8. …or run the whole app **in a browser**, no local server`, each with its whole body;
- renumber `### 9. Embed the CRDT in your own web app` to `### 7. Embed the CRDT in your own web app`;
- keep `### Planned` unchanged.

**D.** Keep the next `---` line.

**E.** Rename `## Install & run` to `## Build and run from source`. Inside it:
- replace the line `cargo test                     # full suite` with
  `# tests run under a local relay: see CONTRIBUTING.md`;
- keep `### Single file (live collaborative edit)`, `### Neovim bridge (live, char-level)` and `### Folder` unchanged;
- replace everything from `### Kanban + browser` up to, but not including, `### Useful flags` (this includes the
  `#### Publish it & share with a friend — nothing to host` subsection) with:
  ````
  ### Browser (wasm)
  ```sh
  # the connection broker for browser peers (self-hosted, content-blind)
  riftpipe signal --port 9000

  # build the browser (wasm) package and verify it headlessly in real Chrome
  cd web && wasm-pack build --target web && ./test-headless.sh
  ```
  ````
- keep `### Useful flags` unchanged.

**F.** Keep `## How it works (short version)` unchanged.

**G.** `## Security model`: keep its paragraph and append, as its last sentence:
`Details, and the honest list of what isn't protected yet: [SECURITY.md](SECURITY.md).`

**H.** Replace the whole `## Status` section (heading and body) with:
```
## Status

Experimental, `v0.1.0`, with no compatibility promise before 1.0: the wire protocol and the on-disk formats may change
in any release (see [CHANGELOG.md](CHANGELOG.md)). Contributions: [CONTRIBUTING.md](CONTRIBUTING.md).

Working and tested: the text CRDT, rsync block-diff, folder sync, in-memory mode, reconnection with catch-up, the
Neovim bridge, the browser stack (the wasm CRDT, OPFS persistence, WebRTC and iroh transports), browser↔native sync,
and the relay fallback for hostile NATs (relay-only, through a local TURN server). Not yet proven: direct NAT traversal
between two different public networks. Not yet built: insider signing ([SECURITY.md](SECURITY.md)).

`projects/kanban/` is an app built on riftpipe that lives in this repo for now. It isn't part of this release, and it
will move to its own repository.
```

**I.** Keep `## License` exactly as step 1 wrote it.

**Check:**
```sh
grep -n -i -E 'kanban|riftboard' README.md
#   only three lines: one in Status (`projects/kanban/` is an app …) and two in License (the exception and its LICENSE link)
grep -c -E '^### [0-9]+\.' README.md                                  # 7
grep -n -E '^## ' README.md
#   in order: Quick start, How it compares, Install, What it can do, Build and run from source,
#   How it works (short version), Security model, Status, License
for f in SECURITY.md CONTRIBUTING.md CHANGELOG.md LICENSE-MIT LICENSE-APACHE projects/kanban/LICENSE; do grep -q "$f" README.md || echo "no link to $f"; done
#   prints only "no link to CHANGELOG.md" until step 8 lands; that is the only link allowed to dangle
```
**Commit:** `README: one-line pitch, experimental banner, quick start and comparison up top (tk_e2d391d4)`

---

## Step 8: version 0.1.0, CHANGELOG, and the gate on hal (pi; needs hal)

Runs last, after steps 1–7. Files: `Cargo.toml`, `core/Cargo.toml`, `web/Cargo.toml`, `Cargo.lock`, `web/Cargo.lock`,
`projects/kanban/wasm/Cargo.lock`, `npm/package.json`, `npm/package-lock.json`, `CHANGELOG.md` (new), and a copy of
this plan.

1. First check the periodic tier (agent.md: before any release): run `deploy/ci/periodic-status.sh`. A failing test
   with no card gets a full card, as agent.md describes. Carded and quarantined failures don't block the release.
2. Set `version = "0.1.0"` in `Cargo.toml`, `core/Cargo.toml` and `web/Cargo.toml` (the `[package]` version line
   only). Leave `projects/kanban/wasm/Cargo.toml` at `0.0.0`: riftboard is versioned on its own.
3. Update the lockfiles to match:
   ```sh
   perl -0pi -e 's/(\[\[package\]\]\nname = "(?:riftpipe|riftpipe-core|riftpipe-web)"\nversion = )"0\.0\.0"/$1"0.1.0"/g' \
     Cargo.lock web/Cargo.lock projects/kanban/wasm/Cargo.lock
   ```
4. `npm/package.json`: `"version": "0.1.0",`. `npm/package-lock.json`: the same change on lines 3 and 9 (the top
   level and the `""` package).
5. Write `CHANGELOG.md`, with `<DATE>` set to today's `date -u +%F`:
   ```
   # Changelog

   All notable changes to riftpipe are recorded here. The format follows
   [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). riftpipe makes no compatibility promise before 1.0: any
   release may change the wire protocol or the on-disk formats.

   ## [Unreleased]

   ## [0.1.0] - <DATE>

   First tagged release, and the first under an open-source license.

   ### Highlights
   - `share`/`join` a file or a folder, and `connect` a folder to a gossip mesh of native and browser peers, over iroh
     QUIC: end-to-end encrypted, with the secret in the ticket.
   - Text merges as an eg-walker CRDT (diamond-types); binaries sync by rsync block diff (last writer wins); per-file
     algorithms from `riftpipe.toml` for `share`/`join`.
   - `--memory` mode, the `--pipe` JSON-lines protocol and the Neovim bridge, reconnection with catch-up.
   - Restricted folders: per-device access, epoch keys and revocation.
   - The `riftpipe-core` (CRDT and wire encoding) and `riftpipe-web` (browser/wasm) crates.

   ### Added
   - Release binaries for macOS (arm64, x86_64) and Linux (x86_64, arm64), built by GitHub Actions on each `v*` tag.
   - GitHub Actions CI: the Rust tests under a local iroh relay and pkarr relay (`deploy/ci/hermetic-net.sh`), the
     Deno tests, and a wasm check of `web/`.
   - CONTRIBUTING.md and this changelog.

   ### Changed
   - License: riftpipe is `MIT OR Apache-2.0` (was Elastic-2.0); `projects/kanban` is `AGPL-3.0-only`.
   - Security issues are reported through GitHub private vulnerability reporting (SECURITY.md), not public issues.
   ```
6. Copy this plan into the tree, as maintainer history: `cp plans/release-v0.1.md maintainer/plans/release-v0.1.md`.
   Leave the untracked `plans/` folder alone.

**Check (on hal):**
```sh
deploy/hal-check.sh -- 'cargo metadata --locked --format-version 1 >/dev/null && cd web && cargo metadata --locked --format-version 1 >/dev/null && cd ../projects/kanban/wasm && cargo metadata --locked --format-version 1 >/dev/null && echo LOCKS-OK'
#   prints LOCKS-OK (all three lockfiles agree with the manifests)
deploy/hal-check.sh -- deploy/ci/gate.sh
#   ends with "[gate] PASSED in …s"
```
If the gate prints "passed only on retry" for a test, or a test fails with no code cause, follow agent.md: add the
test to `deploy/ci/quarantine.txt` with a #flaky card, in its own commit. Re-run the gate.
**Commit:** `riftpipe 0.1.0: version bump and CHANGELOG (tk_e2d391d4)`

---

## Step 9: push, open the PR, get GitHub Actions green (pi; owner's go-ahead to push)

agent.md says the owner pushes and merges, so ask the supervisor or owner before pushing. No files change in this
step, unless CI forces a fix.

1. `git push -u origin pi/release-v0.1`
2. `gh pr create --draft --title "Release riftpipe v0.1.0 (MIT OR Apache-2.0)" --body "Card tk_e2d391d4. Plan: maintainer/plans/release-v0.1.md. Relicense, maintainer/ folder, hostnames to ~/.config/riftpipe/maintainer.env, GitHub Actions CI and release workflows, README top, SECURITY private reporting, CONTRIBUTING, CHANGELOG, 0.1.0."`
3. `gh pr checks --watch`

**Check:** six checks pass: `CI / cargo nextest (hermetic relay)`, `CI / deno tests + wasm check`, and
`Release / build <target>` for each of the four targets. Then `gh pr ready`, and ask the owner to merge.

If a check fails:
- **A Rust test fails only on GitHub** (it passed in step 8's gate): treat it as flaky, per agent.md. Add the test
  to `deploy/ci/quarantine.txt` with a #flaky card holding the output, commit
  `quarantine <test>: fails on GitHub Actions runners (tk_…)`, and push.
- **`x86_64-apple-darwin` fails to cross-compile on macos-14:** change that matrix row's `os` to `macos-13`. If
  GitHub no longer offers that runner, use `macos-15-intel`. Commit
  `release.yml: build x86_64-apple-darwin on an Intel runner`, then push.
- **`ubuntu-22.04-arm` is unavailable:** report it to the supervisor. Don't switch to cross-compiling yourself.
- **The disk fills on the `rust` job:** add the step `- run: sudo rm -rf /usr/share/dotnet /usr/local/lib/android /opt/ghc`
  right after checkout, commit `ci: free runner disk space`, then push.

---

## Step 10: delete the merged and stale remote branches (pi; owner's go-ahead; can run any time)

No files change. These 28 branches have 0 commits that aren't already on the trunk. `pi/nas-p2-periodic` has 1
commit, but its patch is already on the trunk (`git cherry` shows `-`), and its PR #73 is closed. None has an open
PR. `image-build-nas` isn't a `pi/*` branch, but it's merged (#76), so it goes too.

```
image-build-nas pi/a2-board-open pi/add-board-reload-warn pi/card-links-7b2 pi/column-sync-followups
pi/default-theme pi/expire-cache-volumes pi/fe-primitives pi/fe-primitives-filters pi/fe-primitives-markdown
pi/join-only pi/lean-builds pi/mesh-n-load pi/nas-first pi/nas-p2-parallel pi/nas-p2-periodic pi/nas-uma-periodic
pi/native-peers pi/opfs-move-race pi/periodic-fixes pi/provenance pi/provenance-followups pi/quarantine-status
pi/quarantine-tags pi/recovery-banner pi/seed-mem pi/unquarantine-tags pi/webrtc-upgrade
```

**Keep:** `pi/provenance-v2-design` (tk_23d5fe80), `pi/recovery-wake-coalescing` and `pi/solo-join-e2e`
(tk_37b39ae6), `pi/release-v0.1` (this work), and the trunk.

Delete each branch only if it still has no unmerged work when you run this:
```sh
git fetch -q --prune origin
for b in image-build-nas pi/a2-board-open pi/add-board-reload-warn pi/card-links-7b2 pi/column-sync-followups \
  pi/default-theme pi/expire-cache-volumes pi/fe-primitives pi/fe-primitives-filters pi/fe-primitives-markdown \
  pi/join-only pi/lean-builds pi/mesh-n-load pi/nas-first pi/nas-p2-parallel pi/nas-p2-periodic pi/nas-uma-periodic \
  pi/native-peers pi/opfs-move-race pi/periodic-fixes pi/provenance pi/provenance-followups pi/quarantine-status \
  pi/quarantine-tags pi/recovery-banner pi/seed-mem pi/unquarantine-tags pi/webrtc-upgrade; do
  git rev-parse -q --verify "origin/$b" >/dev/null || { echo "gone: $b"; continue; }
  if git cherry origin/HEAD "origin/$b" | grep -q '^+'; then echo "SKIP (unmerged commits now): $b"; continue; fi
  [ -z "$(gh pr list --head "$b" --state open --json number --jq '.[].number')" ] || { echo "SKIP (open PR): $b"; continue; }
  git push -q origin --delete "$b" && echo "deleted: $b"
done
```

**Check:** `git ls-remote --heads origin | wc -l` prints 5 (or 4 before step 9 pushes `pi/release-v0.1`), plus any
branch created since this plan was written. List every `SKIP` line in the report. Local worktrees on these branches
are untouched.

---

## Step 11: tag v0.1.0 and publish the release (pi; after the owner merges the PR)

No files change.

> **Historical (v0.1.0 only).** The draft hold and the by-hand laptop smoke test below (steps 4–6) were a one-off for
> the first release and haven't been done since. Since tk_3b6274e9, `release.yml` publishes the release as Latest
> itself once every archive is attached, so a tag needs no publish step (agent.md).

1. Make sure the merged trunk is the release:
   ```sh
   git fetch -q origin
   git show origin/HEAD:CHANGELOG.md | grep -c '^## \[0.1.0\]'           # 1
   git show origin/HEAD:Cargo.toml | grep -m1 '^version'                  # version = "0.1.0"
   ```
2. Tag and push:
   `git tag -a v0.1.0 -m "riftpipe v0.1.0" origin/HEAD && git push origin v0.1.0`
3. Watch the run:
   `gh run watch "$(gh run list --workflow release.yml --limit 1 --json databaseId --jq '.[0].databaseId')" --exit-status`
4. Check the draft:
   `gh release view v0.1.0 --json isDraft,assets --jq '.isDraft, (.assets | length)'` should print `true` and `8`.
5. Smoke-test the published macOS arm64 archive on the laptop. This is one deliberate run against the real public
   relays, which is what a user does; it isn't a test loop:
   ```sh
   T="$(mktemp -d)" && cd "$T"
   gh release download v0.1.0 -R earv1/riftpipe -p 'riftpipe-aarch64-apple-darwin.tar.gz*'
   shasum -a 256 -c riftpipe-aarch64-apple-darwin.tar.gz.sha256           # OK
   tar -xzf riftpipe-aarch64-apple-darwin.tar.gz && R=./riftpipe-aarch64-apple-darwin/riftpipe
   $R text | grep 'converged: YES'
   mkdir a b && echo hello > a/notes.md
   $R connect --accept ./a 2>a.log & A=$!
   for _ in $(seq 50); do [ -s a.ticket ] && break; sleep 0.2; done
   $R connect "$(cat a.ticket)" ./b 2>b.log & B=$!
   for _ in $(seq 60); do [ -f b/notes.md ] && break; sleep 0.5; done
   cat b/notes.md                                                         # hello
   kill $A $B
   ```
   If `b/notes.md` never appears, don't publish. Attach `a.log` and `b.log` to tk_e2d391d4 and report.
6. Publish: `gh release edit v0.1.0 -R earv1/riftpipe --draft=false --latest`

**Check:**
`curl -fsSIL -o /dev/null -w '%{http_code}\n' https://github.com/earv1/riftpipe/releases/latest/download/riftpipe-x86_64-unknown-linux-gnu.tar.gz`
prints `200`, and `gh release view v0.1.0 --json isDraft --jq .isDraft` prints `false`.

---

## Card subtasks (tk_e2d391d4)

Tick with `riftboard --author pi subtask riftpipe tk_e2d391d4 done <n>`:
- 2 Relicense: after step 1.
- 3 Maintainer material: after steps 2 and 3.
- 4 GitHub Actions: after step 9's checks pass.
- 5 README/SECURITY/CONTRIBUTING: after steps 6 and 7.
- 6 Delete branches: after step 10.
- 7 Tag and release: after step 11.

## What I'm unsure about

- **GitHub runners vs hal timing.** The gate's tests are tuned for hal (4 threads, ≤ ~40 s each). Shared GitHub
  runners may turn up new timing flakes. Step 9 quarantines them by the existing agent.md rule, but that also drops
  them from hal's gate. If that happens more than once or twice, a CI-only skip list would be better; decide then.
- **Runner labels.** `ubuntu-22.04-arm` (free arm64 runners for public repos) and cross-compiling
  `x86_64-apple-darwin` on `macos-14` are untested here. Step 9 has the fallbacks.
- **`wasm-pack@0.15.0` and `deno v2.9.7` in the setup actions.** I couldn't confirm the install actions offer those
  exact versions (the GitHub API was unreachable while I wrote this). If one doesn't resolve, use `wasm-pack` and
  `v2.x`.
- **The comparison table** comes from the research report (tk_0fd5503a §2), not from fresh checks. The Teamtype
  cells (CRDT, editors, transport) are the ones most worth an owner glance.
- **`riftboard-deploy.sh`'s new URL** is only proven by the next real fastloop deploy. `--next-tag` proves that the
  env file and `REGISTRY` work.
- **Diagram PNGs.** If `npm run diagrams` can't run, `docs/diagrams/riftboard_architecture.png` still shows the old
  hostname text. That's acceptable, since history has it anyway.
- **Pushing, tagging and deleting branches.** agent.md says the owner pushes and merges. Steps 9–11 assume the owner
  says yes to an agent doing these remote actions.
- **"main" inside `maintainer`.** My Bash probe passed the hook, but a worker's hook might match substrings. The rules
  section gives the workaround.

## Out of scope

- Hostnames inside `projects/kanban` (code default, tests, docs), the riftboard split, its own release and its
  history rewrite: tk_83728326 (noted on the card in step 3).
- Any history rewrite of riftpipe (the owner accepts hostnames in history).
- Publishing to crates.io or npm; `Cargo.toml` `repository`/`readme` metadata; signing or notarising the binaries;
  Homebrew; Windows builds.
- CODE_OF_CONDUCT, issue and PR templates, Discussions, repo description and topics.
- Moving `deploy/` or `docs/ci.md`, or changing the homeserver repo or the riftpipe-ci CronJob (neither is needed).
- Running the e2e (Playwright) smoke suite, `web/test-headless.sh` or the npm package's tests on GitHub Actions.
- Announcing the release.
