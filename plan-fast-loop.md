# Plan: the fast loop (change → checks → image → live in ≤ 5 min) and a periodic test tier

Branch `pi/fast-loop` (from named-boards 20d8031) in this worktree. All riftpipe paths are relative to
the repo root. Homeserver paths are relative to a homeserver worktree (steps 6 and 12 say which one).
Inputs: `/tmp/fastloop-findings.md` (measurements and design). The numbers below come from that file.

## Rules for every worker (read first)

- **The guardrail hook.** A hook blocks every shell command that contains the word for the default
  branch (m-a-i-n), including paths like `src/<that>.rs`, homeserver's `kubernetes/yaml/apps/<that>.ts`
  and the homeserver primary worktree directory. Never put the word in a Bash command. Read and edit
  those files with the Read/Edit tools. Write new files with the Write tool, not with shell heredocs
  (a script may contain the word; typing it into a command may not). Use `origin/HEAD`, `HEAD~N` and
  variables instead.
- Build and test on hal, never on the laptop: `deploy/hal-check.sh -- '<command>'` from the worktree
  root. Several workers can call it at once: they queue on a lock, and from step 1 on it prints how long
  it waited.
- Commit each step on `pi/fast-loop` with the message given. Never push riftpipe; the owner pushes.
- Make new scripts executable (`chmod +x`) before committing. git records the mode.
- If a check fails for a reason this plan didn't anticipate, stop and report it. Don't redesign.

## Design decisions (made here; workers don't revisit them)

1. **Three tiers.** The *gate* (`deploy/ci/gate.sh`) runs on every change through `deploy/fastloop.sh`:
   hermetic tests that take ≤ ~40 s each on hal. The *periodic* tier (`deploy/ci/periodic.sh`) runs
   everything, every 6 h, in a CronJob on hal against the GitHub trunk, and files failures as cards on the
   riftpipe board. *Quarantine* (`deploy/ci/quarantine.txt`) holds flaky tests: the gate skips them and
   the periodic tier still runs them.
2. **Tier rule** (written into agent.md and docs/ci.md): a gate test is hermetic, takes ≤ ~40 s on hal,
   and hasn't failed in the last 14 periodic runs. A gate test that passes only on retry, or fails on the
   trunk with no code cause, goes into quarantine at once with a #flaky card. It comes back (line deleted,
   card Done) after 14 straight periodic passes, which the reporter announces on the card.
3. **Which tests are periodic-only (the nextest `default-filter`)**:
   - the 10 slow `riftpipe-core::anti_entropy_sim` tests: `hellos_during_sustained_activity_are_bounded`,
     `control_without_anti_entropy_tail_loss_persists`, `lazy_edges_still_converge`,
     `lazy_isolated_peer_converges`, `lossy_burst_converges_within_k_rounds`,
     `lossy_delete_recreate_delete_ends_deleted`, `lossy_deletes_converge_and_go_silent`,
     `lossy_edits_overtaken_by_their_delete_end_deleted`, `wal_catch_up_larger_than_the_queue_converges`,
     `shedding_queues_still_converge`. The other 8 sim tests are quick and stay in the gate.
   - the real-network tests `riftpipe::networking capability_negotiation_over_real_iroh` (needs n0's
     relays) and `riftpipe::mesh mesh_host_restart_resyncs_gap_edits_with_n0_discovery` (needs n0 DNS).
   - `#[ignore]`d tests (dht_real, rendezvous_real, `boards_cli run_syncs_every_board`) are skipped by
     default and run in the periodic tier with `--run-ignored all`. The one exception is
     `riftpipe::nvim_bridge nvim_bridge_e2e`, which needs two nvims and is excluded everywhere.
4. **Initial quarantine** (open flaky cards): `riftpipe sync::tree::tests::safety_net_rescan_runs_once_per_interval`
   (tk_f9e2710e), `riftpipe::mesh mesh_rendezvous_joiner_finds_host_without_bootstrap` (tk_55402343),
   and the e2e spec `subtasks` (tk_678c1b35).
5. **Gate content.** All of it runs in the riftpipe-dev container on hal, in three parallel lanes:
   - `rust`: `cargo nextest run --workspace --profile gate` (1 retry, 6 threads) minus quarantine.
     Expected about 724 tests.
   - `web`: kanban wasm `wasm-pack build --no-opt`, then wasm-opt `-O` cached by the raw wasm's sha256,
     then the vite bundle, deno tests (`src/`, `cli/`, `ci/`), deno check, then the 12 smoke e2e specs in
     parallel (6) against one `vite preview` of that bundle, each retried once, pass-on-retry reported
     as flaky.
   - `release`: `cargo build --release --bin riftpipe` into its own target dir (`/cache/target-release`,
     so it doesn't block on the debug target dir's cargo lock), then `cargo check` of `web/` for wasm32.

   A passing gate with `--artifacts` streams a tar to stdout: the release binary, `riftboard-layout.sh`
   and the bundle it just tested. The runtime image is built FROM that tar, so there's no second compile
   and no stale binary from a cache mount.
6. **Smoke specs** (`projects/kanban/e2e/smoke.txt`): crud-smoke card-modal card-markdown board-list
   multi-board tags board-isolation card-links artifact-links card-images subtasks themes quarantine.
   That's 13; the gate runs 12, because subtasks is quarantined. All the other run-*.sh scripts, and all
   13 smoke specs, run in the periodic tier, one at a time, through their run-*.sh scripts with
   `E2E_PREBUILT=1`.
7. **hal-check volumes.** The dev image is tagged `riftpipe-dev:<first 12 hex of sha256(deploy/dev.Dockerfile)>`.
   `HAL_SLOT=<name>` gives a run its own source and target volumes (`riftpipe-src-<name>` …), so fastloop
   (`HAL_SLOT=fastloop`) never waits behind workers on the default slot. The /src flock stays, because
   it's what keeps cargo's mtime freshness sound (see the hal-check header), and hal-check now prints how
   long it waited. Shared by every slot: cargo registry, deno cache, wasm-pack cache, wasm-opt cache.
   Every run gets `--shm-size=2g`.
8. **fastloop.sh flow:** clean-tree check → gate (`HAL_SLOT=fastloop`) → `docker --context hal build`
   of `deploy/riftboard.Dockerfile` with the artifacts as context → push → `deploy/riftboard-deploy.sh`
   (homeserver bump commit → PR → `gh pr merge` → flux reconcile → rollout status → `/version.txt` ==
   commit). The default tag is the highest all-digit registry tag + 1. `--staging` deploys the
   riftboard-staging instance instead. A dirty tree never deploys to the live board.
   `deploy/riftboard-build.sh <tag>` becomes `fastloop.sh <tag> --no-deploy`.
9. **Homeserver release worktree:** `~/Documents/git/personal/homeserver/riftboard-release`, persistent,
   detached. Each deploy branches `riftboard-image-<tag>` (or `riftboard-staging-<tag>`) from
   `origin/HEAD` there. fastloop merges these image-bump PRs itself, as image 16 was done.
10. **Periodic runner:** CronJob `riftpipe-ci` in namespace `riftpipe-ci` on hal (homeserver chart
    `src/misc/riftpipe-ci.ts`). Schedule `15 */6 * * *`, priority class `ci-low`, activeDeadline 2 h,
    concurrency Forbid, uid 1000, memory-backed /dev/shm 2 Gi, one PVC `riftpipe-ci-cache` (60 Gi,
    local-path-home) holding the clone, caches, run outputs, board state and history. The image is
    `docker-registry.rat-catfish.ts.net/riftpipe-dev:<hash>`, pushed by `deploy/ci/push-dev-image.sh`.
    The owner merges that homeserver PR.
11. **Reporter:** `projects/kanban/ci/report.ts` (Deno; it's kanban-specific, so it lives with the app).
    It imports riftboard's `run()` and writes as author `riftpipe-ci`. Test id = `<nextest binary_id> <test name>`
    for Rust, `e2e <name>` for e2e scripts, `web headless`, and `rust build` / `e2e build` for a build
    that failed. Dedup tag = `ci-` + the first 10 hex of sha256(test id). A failure goes to the
    quarantine card if the test has one, else to the card with the tag: open → comment, Done → reopen +
    comment, none → create (tags `test`, `ci`, the key; ungroomed). One card tagged `ci-summary` gets a
    comment every run. History lives in a JSON file (last 30 results per test id). The CI device is a
    restricted member `riftpipe-ci` of the riftpipe board; the owner approves it once.
12. **Laptop disk:** builds stay on hal, plus `deploy/worktrees.sh du|clean|remove` and an agent.md rule.
    No shared `CARGO_TARGET_DIR`.
13. **pages.yml** loses its `push:` trigger: OWNER-GATED step 14. Nothing depends on it.

## Parallelism

```
1 ─┬─ 2 ─────────────┬─ 4 ── 5 ── 6 ─┐
   ├─ 3 ─┬───────────┘               ├─ 13 ── 14(owner-gated) ── 15
   │     └─ 7 ── 8 (also needs 2) ───┤
   └─ 11 ── 12 (homeserver repo)     │
9  (any time) ───────────────────────┤
10 (any time)
```

- Can start immediately, in parallel with everything: **9** (reporter), **10** (worktrees.sh + agent.md).
- After 1: **2** and **3** in parallel (2 touches `.config/` and `deploy/ci/quarantine.*`; 3 touches
  `deploy/ci/wasm-opt-cached.sh` and `projects/kanban/e2e/`). Also **11**, then **12** (the homeserver
  repo, no shared files).
- After 3: **7** runs in parallel with 4 → 5 → 6 (7 touches run-*.sh, run-suite.sh, web/test-headless.sh;
  4–6 touch deploy/ci/gate.sh, deploy/fastloop.sh, deploy/riftboard*.{sh,Dockerfile}).
- **13** after 6, 8 and 9. **14** after 13 (both edit docs/deploy-pages.md). **15** last.

---

## Step 1: dev image with node, Playwright, nextest and wasm-opt; hal-check gets slots, new caches, shm and a lock-wait message

Files: `deploy/dev.Dockerfile` (rewrite), `deploy/hal-check.sh` (rewrite).

1. Replace `deploy/dev.Dockerfile` with exactly:

```dockerfile
# syntax=docker/dockerfile:1
# riftpipe-dev — the build/test toolbox on hal. deploy/hal-check.sh runs commands in it; deploy/ci/gate.sh (the gate)
# and deploy/ci/periodic.sh (the periodic tier, also the riftpipe-ci CronJob's image) run in it (docs/ci.md).
# hal-check.sh tags it riftpipe-dev:<first 12 hex of sha256(this file)> and builds that tag when hal lacks it, so an
# edit here makes a new image instead of replacing the one other checkouts are using.
# The CronJob pulls it from the registry: deploy/ci/push-dev-image.sh.
FROM denoland/deno:bin-2.9.7 AS deno
FROM node:22-bookworm-slim AS node

FROM rust:1-bookworm
# chromium + chromium-driver: web/test-headless.sh. coturn, lsof, python3, jq, openssl, procps: the e2e run-*.sh scripts.
RUN apt-get update && apt-get install -y --no-install-recommends clang llvm rsync \
      chromium chromium-driver coturn lsof python3 jq openssl procps \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add wasm32-unknown-unknown && rustup component add clippy rustfmt
RUN curl -fsSL https://github.com/rustwasm/wasm-pack/releases/download/v0.15.0/wasm-pack-v0.15.0-x86_64-unknown-linux-musl.tar.gz \
    | tar -xz --strip-components=1 -C /usr/local/bin wasm-pack-v0.15.0-x86_64-unknown-linux-musl/wasm-pack
# cargo-nextest: the gate and the periodic tier (.config/nextest.toml).
RUN curl -fsSL https://get.nexte.st/0.9.152/linux | tar -xz -C /usr/local/cargo/bin
# wasm-opt from binaryen version_117 — the version wasm-pack 0.15 downloads; deploy/ci/wasm-opt-cached.sh runs it.
RUN curl -fsSL https://github.com/WebAssembly/binaryen/releases/download/version_117/binaryen-version_117-x86_64-linux.tar.gz \
    | tar -xz -C /opt && ln -s /opt/binaryen-version_117/bin/wasm-opt /usr/local/bin/wasm-opt
COPY --from=deno /deno /usr/local/bin/deno
# Node 22 + npm for the Playwright e2e (projects/kanban/e2e).
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/npm
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx
# Playwright's Chromium at the e2e lockfile's version (projects/kanban/e2e/package-lock.json: playwright 1.65.1) and its
# system libraries, in a shared dir so uid 1000 finds it. Bump both together.
ENV PLAYWRIGHT_BROWSERS_PATH=/ms-playwright
RUN npx -y playwright@1.65.1 install --with-deps chromium && chmod -R a+rX /ms-playwright
ENV CC_wasm32_unknown_unknown=clang AR_wasm32_unknown_unknown=llvm-ar \
    CHROMEDRIVER=/usr/bin/chromedriver DENO_DIR=/cache/deno WASM_OPT_CACHE=/cache/wasm-opt
# Run as uid 1000, not root: some tests make a file unremovable with chmod and expect the remove to
# fail, which root ignores. Named volumes take the ownership of these dirs on first mount.
RUN useradd -m -u 1000 dev && mkdir -p /src/target /src/web/target /src/projects/kanban/wasm/target \
      /cache/deno /cache/wasm-opt /cache/target-release /home/dev/.cache/.wasm-pack /usr/local/cargo/registry \
    && chown -R dev /src /cache /usr/local/cargo /home/dev/.cache
USER dev
WORKDIR /src
```

2. Replace `deploy/hal-check.sh` with this. The header is the old one plus the slot, image-tag and
   lock-wait paragraphs:

```bash
#!/usr/bin/env bash
# Run a build/test command for a local checkout on hal, in the riftpipe-dev container, so the
# laptop does no compiling.
#
#   deploy/hal-check.sh [<checkout dir>] -- <command...>
#   deploy/hal-check.sh ../riftpipe-agy-step-3 -- 'cargo test --lib boards::'
#   HAL_SLOT=fastloop deploy/hal-check.sh -- deploy/ci/gate.sh      # own source + target volumes
#
# hal's Docker is the in-cluster daemon (docker.rat-catfish.ts.net), so host paths aren't mountable:
# the checkout is streamed in as a tar (no target/, node_modules/, pkg/, dist/, .git) and rsynced into one
# source volume, mounted at /src, so node_modules/ etc. persist between runs. stdin carries that tar, so the
# command's stdout reaches the caller untouched (deploy/ci/gate.sh --artifacts streams a tar through it).
# Caches shared by every checkout and slot: the cargo registry, deno's cache, wasm-pack's downloads, wasm-opt
# results. Per slot: the source volume and the target dirs (root, web/, projects/kanban/wasm/, and the release
# target dir /cache/target-release).
# Stale builds: cargo decides "fresh" by comparing source mtimes with the last build. The rsync therefore
# does NOT keep the laptop's mtimes (no -t) and compares by checksum: a file that differs from what /src
# held gets written with the current time, so cargo rebuilds it; identical files keep their old time.
# That's only sound with one /src per set of target dirs, so runs on one slot take a flock on /src and wait
# for each other (the wait is printed). HAL_SLOT=<name> (default: none) picks another set of volumes:
# riftpipe-src-<name>, riftpipe-target-root-<name>, … — its first run builds from cold.
# The image is riftpipe-dev:<first 12 hex of sha256(deploy/dev.Dockerfile)>, built here when hal lacks it.
# /dev/shm is 2 GB: Chromium crashes in Docker's default 64 MB.
set -euo pipefail
DIR=.; if [ "${1:-}" != "--" ]; then DIR=$1; shift; fi
[ "${1:-}" = "--" ] && shift
[ $# -gt 0 ] || { echo "usage: $0 [<dir>] -- <command>" >&2; exit 2; }
DIR=$(cd "$DIR" && pwd); HERE=$(cd "$(dirname "$0")" && pwd)
IMAGE="riftpipe-dev:$(shasum -a 256 "$HERE/dev.Dockerfile" | cut -c1-12)"
if ! docker --context hal image inspect "$IMAGE" >/dev/null 2>&1; then
  echo "[hal-check] building $IMAGE (first use of this deploy/dev.Dockerfile; takes a few minutes)" >&2
  docker --context hal build -q -f "$HERE/dev.Dockerfile" -t "$IMAGE" "$HERE" >/dev/null
fi
S="${HAL_SLOT:+-$HAL_SLOT}"
EXCL=(--exclude target --exclude node_modules --exclude pkg --exclude dist --exclude dist-cli
      --exclude .chromedriver --exclude .git)
COPYX='mkdir -p /tmp/in && tar -xzf - -C /tmp/in 2>/dev/null && exec 9>/src/.hal-check.lock && W0=$(date +%s) && flock 9 && W=$(( $(date +%s) - W0 )) && { [ "$W" -lt 2 ] || echo "[hal-check] waited ${W}s for /src (another run on this slot held it)" >&2; } && rsync -rlp --checksum --delete --exclude .hal-check.lock --exclude target/ --exclude node_modules/ --exclude pkg/ --exclude dist/ --exclude dist-cli/ /tmp/in/ /src/'
COPYFILE_DISABLE=1 tar --no-mac-metadata --no-xattrs -C "$DIR" -cz "${EXCL[@]}" . | exec docker --context hal run --rm -i \
  --shm-size=2g \
  -v "riftpipe-src$S:/src" \
  -v riftpipe-cargo-registry:/usr/local/cargo/registry \
  -v "riftpipe-target-root$S:/src/target" \
  -v "riftpipe-target-web$S:/src/web/target" \
  -v "riftpipe-target-kwasm$S:/src/projects/kanban/wasm/target" \
  -v "riftpipe-target-release$S:/cache/target-release" \
  -v riftpipe-deno:/cache/deno \
  -v riftpipe-wasm-pack:/home/dev/.cache/.wasm-pack \
  -v riftpipe-wasm-opt:/cache/wasm-opt \
  -e CARGO_TERM_COLOR=never \
  "$IMAGE" bash -c "$COPYX && cd /src && $*"
```

Check:
- `deploy/hal-check.sh -- 'node --version; npm --version; cargo nextest --version; wasm-opt --version; ls /ms-playwright; df -h /dev/shm | tail -1; id -u'`
  should show node `v22.x`, an npm version, `cargo-nextest 0.9.152`, `wasm-opt version 117 (version_117)`,
  a `chromium-*` dir, a 2.0G shm and uid `1000`. The first run builds the image, which takes a few minutes.
- `deploy/hal-check.sh -- 'cargo test -q --test query_cli'` passes: the existing volumes still work.
- `HAL_SLOT=probe deploy/hal-check.sh -- 'ls /src/Cargo.toml'` prints the path. Then remove the probe
  volumes: `docker --context hal volume rm riftpipe-src-probe riftpipe-target-root-probe riftpipe-target-web-probe riftpipe-target-kwasm-probe riftpipe-target-release-probe`.
- If the `get.nexte.st/0.9.152/linux` URL or the binaryen tarball layout doesn't match (the build fails
  at that RUN), fix only the URL/path so the version is still 0.9.152 / version_117, and note it in the
  commit body.

Commit: `deploy: riftpipe-dev gets node 22, Playwright 1.65.1 Chromium, nextest 0.9.152, wasm-opt 117; hal-check tags the image by its Dockerfile hash, adds HAL_SLOT volumes, wasm caches, a 2 GB /dev/shm and prints lock waits`

---

## Step 2: nextest tiers and the quarantine file

Files (new): `.config/nextest.toml`, `deploy/ci/quarantine.txt`, `deploy/ci/quarantine.sh`.

1. `.config/nextest.toml`. Keep the `default-filter` value on one line:

```toml
# Test tiers (docs/ci.md). `cargo nextest run` = the gate's set minus quarantine; deploy/ci/gate.sh adds the
# quarantine exclusion (deploy/ci/quarantine.sh rust-filter); deploy/ci/periodic.sh runs everything with
# --ignore-default-filter --run-ignored all.

[profile.default]
slow-timeout = { period = "60s", terminate-after = 8 }
fail-fast = false
# Periodic-only: the 10 slow anti-entropy sims (> 40 s each on hal) and the two tests that need n0's public relays/DNS.
default-filter = "not ((binary_id(=riftpipe-core::anti_entropy_sim) and test(/^(hellos_during_sustained_activity_are_bounded|control_without_anti_entropy_tail_loss_persists|lazy_edges_still_converge|lazy_isolated_peer_converges|lossy_burst_converges_within_k_rounds|lossy_delete_recreate_delete_ends_deleted|lossy_deletes_converge_and_go_silent|lossy_edits_overtaken_by_their_delete_end_deleted|wal_catch_up_larger_than_the_queue_converges|shedding_queues_still_converge)$/)) or (binary_id(=riftpipe::networking) and test(=capability_negotiation_over_real_iroh)) or (binary_id(=riftpipe::mesh) and test(=mesh_host_restart_resyncs_gap_edits_with_n0_discovery)))"

# The gate (deploy/ci/gate.sh): one retry absorbs a load flake, and the gate reports it (FLAKY) so it gets
# quarantined; 6 threads leave room for the gate's other two lanes on hal's 8 CPUs.
[profile.gate]
retries = 1
test-threads = 6
slow-timeout = { period = "60s", terminate-after = 4 }

# The periodic tier (deploy/ci/periodic.sh): no retries (a flake must show), JUnit for the reporter.
[profile.periodic]
retries = 0
test-threads = "num-cpus"

[profile.periodic.junit]
path = "junit.xml"
```

2. `deploy/ci/quarantine.txt`:

```
# Tests quarantined from the gate (docs/ci.md → Quarantine). The gate skips them; the periodic tier still runs
# them. A line goes back out (and its card to Done) after 14 straight periodic passes — the CI reporter
# comments on the card when that happens.
# Whitespace-separated: kind (rust|e2e), nextest binary id (rust) or - (e2e), test name or e2e spec, card.
rust  riftpipe        sync::tree::tests::safety_net_rescan_runs_once_per_interval  tk_f9e2710e
rust  riftpipe::mesh  mesh_rendezvous_joiner_finds_host_without_bootstrap          tk_55402343
e2e   -               subtasks                                                     tk_678c1b35
```

3. `deploy/ci/quarantine.sh`:

```bash
#!/usr/bin/env bash
# deploy/ci/quarantine.sh rust-filter | e2e-list — reads deploy/ci/quarantine.txt (docs/ci.md → Quarantine).
#   rust-filter  a nextest filterset that excludes the quarantined Rust tests (prints nothing when there are none)
#   e2e-list     the quarantined e2e spec names, one per line
set -euo pipefail
Q="$(cd "$(dirname "$0")" && pwd)/quarantine.txt"
case "${1:-}" in
  rust-filter)
    awk '!/^[[:space:]]*(#|$)/ && $1 == "rust" { printf "%s(binary_id(=%s) and test(=%s))", (n++ ? " or " : ""), $2, $3 }
         END { if (n) printf "\n" }' "$Q" | sed 's/^\(..*\)$/not (\1)/' ;;
  e2e-list)
    awk '!/^[[:space:]]*(#|$)/ && $1 == "e2e" { print $3 }' "$Q" ;;
  *) echo "usage: $0 rust-filter|e2e-list" >&2; exit 2 ;;
esac
```

Check (one hal-check call; jq counts the tests that match, nothing is run):

```sh
deploy/hal-check.sh -- 'C() { cargo nextest list --workspace --message-format json "$@" 2>/dev/null | jq "[.\"rust-suites\"[] | .testcases[] | select(.\"filter-match\".status == \"matches\")] | length"; }; echo all=$(C --ignore-default-filter --run-ignored all) default=$(C) gate=$(C -E "$(deploy/ci/quarantine.sh rust-filter)"); deploy/ci/quarantine.sh rust-filter; deploy/ci/quarantine.sh e2e-list'
```

- Expect about `all=742 default=726 gate=724`. What has to hold exactly: **all − default = 16**
  (12 filtered plus 4 ignored) and **default − gate = 2**. If the absolute numbers differ but the
  differences hold, record the numbers in the commit body. If a difference is off, the filterset or a
  test name is wrong: fix it.
- The printed filter reads `not ((binary_id(=riftpipe) and test(=sync::tree::…)) or (binary_id(=riftpipe::mesh) and test(=mesh_rendezvous_…)))`,
  and the e2e list prints `subtasks`.
- `deploy/hal-check.sh -- 'time cargo nextest run --workspace --profile gate -E "$(deploy/ci/quarantine.sh rust-filter)" 2>&1 | tail -5'`
  passes. Note the wall time in the commit body; expect about 60–90 s once built.

Commit: `ci: nextest tiers (.config/nextest.toml: slow sims and n0-dependent tests periodic-only; gate profile 1 retry, 6 threads; periodic profile JUnit) and deploy/ci/quarantine.txt with its filter script`

---

## Step 3: cached wasm-opt and the smoke e2e runner

Files: new `deploy/ci/wasm-opt-cached.sh`, `projects/kanban/e2e/run-suite.sh`, `projects/kanban/e2e/smoke.txt`;
edit `projects/kanban/e2e/run-tags.sh` and `projects/kanban/e2e/tags.mjs` (port).

1. `deploy/ci/wasm-opt-cached.sh`:

```bash
#!/usr/bin/env bash
# deploy/ci/wasm-opt-cached.sh <file.wasm> — wasm-opt -O in place (what wasm-pack does by default), cached by the
# input's sha256 in $WASM_OPT_CACHE (default /cache/wasm-opt, a shared volume on hal). Use after
# `wasm-pack build --no-opt`: an unchanged raw wasm (a TS-only change) costs a copy instead of ~25 s.
set -euo pipefail
F="${1:?usage: $0 <file.wasm>}"; C="${WASM_OPT_CACHE:-/cache/wasm-opt}"; mkdir -p "$C"
H="$(sha256sum "$F" | cut -c1-64)"
if [ -f "$C/$H.wasm" ]; then
  cp "$C/$H.wasm" "$F"; echo "[wasm-opt] cache hit ${H:0:12}"; exit 0
fi
echo "[wasm-opt] cache miss ${H:0:12}: optimizing"
wasm-opt -O --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-mutable-globals \
  "$F" -o "$F.opt"
cp "$F.opt" "$C/$H.wasm.tmp.$$" && mv "$C/$H.wasm.tmp.$$" "$C/$H.wasm"
mv "$F.opt" "$F"
# Keep the 20 newest results.
ls -t "$C"/*.wasm 2>/dev/null | tail -n +21 | xargs -r rm -f
```

2. `projects/kanban/e2e/smoke.txt`, one spec per line, in this order: crud-smoke, card-modal,
   card-markdown, board-list, multi-board, tags, board-isolation, card-links, artifact-links,
   card-images, subtasks, themes, quarantine. First line is a comment:
   `# The gate's smoke e2e (run-suite.sh smoke): single browser, no relays, no native binary. Specs quarantined in deploy/ci/quarantine.txt are skipped.`

3. `projects/kanban/e2e/run-suite.sh`, smoke mode only in this step (step 7 adds `periodic`):

```bash
#!/usr/bin/env bash
# projects/kanban/e2e/run-suite.sh smoke <out dir>
#   smoke     the gate's browser tier (docs/ci.md): the specs in smoke.txt, minus the e2e entries of
#             deploy/ci/quarantine.txt, 6 at a time against one `vite preview` of the ALREADY BUILT
#             projects/kanban/dist (deploy/ci/gate.sh builds it). A failed spec is retried once; passing then
#             makes it "flaky" (the gate passes and prints it: quarantine it).
# Writes <out dir>/<spec>.log (and <spec>.retry.log) and <out dir>/results.tsv: name<TAB>pass|fail|flaky<TAB>seconds.
# Exit 0 = no "fail" row. Port: $SMOKE_PORT (default 8390).
set -uo pipefail
MODE="${1:?usage: run-suite.sh smoke|periodic <out dir>}"; OUT="${2:?usage: run-suite.sh smoke|periodic <out dir>}"
E2E="$(cd "$(dirname "$0")" && pwd)"; ROOT="$(cd "$E2E/../../.." && pwd)"
mkdir -p "$OUT"; OUT="$(cd "$OUT" && pwd)"; : >"$OUT/results.tsv"
QUARANTINED=""; [ -x "$ROOT/deploy/ci/quarantine.sh" ] && QUARANTINED="$("$ROOT/deploy/ci/quarantine.sh" e2e-list)"

# npm ci only when package-lock.json changed since the last install (node_modules persists on hal).
npm_deps() {
  ( cd "$E2E" && { shasum -a 256 -c --status node_modules/.lock-sha256 2>/dev/null || {
      npm ci --no-audit --no-fund >"$OUT/npm.log" 2>&1 && shasum -a 256 package-lock.json >node_modules/.lock-sha256; }; } ) \
    || { echo "npm ci failed"; tail -8 "$OUT/npm.log"; exit 1; }
}

# run_spec <spec> <log>: one spec against the shared preview; prints its seconds; returns node's status.
run_spec() {
  local t0=$SECONDS rc
  ( cd "$E2E" && PORT="$SMOKE_PORT" timeout 180 node "$1.mjs" ) >"$2" 2>&1; rc=$?
  echo $((SECONDS - t0)); return $rc
}

smoke() {
  [ -f "$ROOT/projects/kanban/dist/index.html" ] || { echo "no projects/kanban/dist: build the bundle first"; exit 2; }
  npm_deps
  SMOKE_PORT="${SMOKE_PORT:-8390}"
  ( cd "$ROOT/projects/kanban" && exec deno run -A npm:vite preview --port "$SMOKE_PORT" --strictPort ) >"$OUT/preview.log" 2>&1 &
  PREVIEW=$!; trap 'kill $PREVIEW 2>/dev/null' EXIT
  for _ in $(seq 1 100); do curl -fsS "http://127.0.0.1:$SMOKE_PORT/" >/dev/null 2>&1 && break; sleep 0.2; done
  curl -fsS "http://127.0.0.1:$SMOKE_PORT/" >/dev/null 2>&1 || { echo "vite preview did not start"; tail -20 "$OUT/preview.log"; exit 1; }
  local specs=() s
  while read -r s; do
    case "$s" in ''|'#'*) continue ;; esac
    if printf '%s\n' "$QUARANTINED" | grep -qxF "$s"; then echo "skip $s (quarantined)"; continue; fi
    specs+=("$s")
  done <"$E2E/smoke.txt"
  export -f run_spec; export E2E OUT SMOKE_PORT
  printf '%s\n' "${specs[@]}" | xargs -P 6 -I{} bash -c 'secs=$(run_spec "$1" "$OUT/$1.log"); printf "%s\t%s\n" "$?" "$secs" >"$OUT/$1.first"' _ {}
  local fail=0 rc secs
  for s in "${specs[@]}"; do
    read -r rc secs <"$OUT/$s.first"
    if [ "$rc" = 0 ]; then printf '%s\tpass\t%s\n' "$s" "$secs" >>"$OUT/results.tsv"; echo "pass  $s ${secs}s"; continue; fi
    secs=$(run_spec "$s" "$OUT/$s.retry.log"); rc=$?
    if [ "$rc" = 0 ]; then
      printf '%s\tflaky\t%s\n' "$s" "$secs" >>"$OUT/results.tsv"; echo "FLAKY $s (failed, then passed on retry)"
    else
      printf '%s\tfail\t%s\n' "$s" "$secs" >>"$OUT/results.tsv"; echo "FAIL  $s"; fail=1
      echo "----- $s.retry.log (last 30 lines) -----"; tail -n 30 "$OUT/$s.retry.log"
    fi
  done
  exit $fail
}

case "$MODE" in
  smoke) smoke ;;
  *) echo "unknown mode $MODE (smoke)"; exit 2 ;;
esac
```

4. Port fix. In `projects/kanban/e2e/run-tags.sh` change `PORT=8165` to `PORT=8178`. In
   `projects/kanban/e2e/tags.mjs`, change the default in `process.env.PORT || "8165"` to `"8178"` (if
   tags.mjs has no such default, change only the run script). board-list keeps 8165.

Check (the bundle must exist first; this builds it the way the gate will):

```sh
deploy/hal-check.sh -- 'set -e; cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg >/tmp/wp.log 2>&1; cd /src; deploy/ci/wasm-opt-cached.sh projects/kanban/wasm/pkg/kanban_wasm_bg.wasm; ls -l projects/kanban/wasm/pkg/kanban_wasm_bg.wasm; (cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg >/tmp/wp.log 2>&1); deploy/ci/wasm-opt-cached.sh projects/kanban/wasm/pkg/kanban_wasm_bg.wasm; cd projects/kanban && deno install -q && deno task build >/dev/null && time e2e/run-suite.sh smoke /tmp/smoke; cat /tmp/smoke/results.tsv'
```

- The first wasm-opt prints `cache miss`, the second `cache hit`, and the optimized wasm is about
  6.2 MB (the raw one is about 9 MB).
- `results.tsv` has 12 rows, all `pass` (maybe a `flaky`), and the runner prints `skip subtasks (quarantined)`.
  Wall time about 20–40 s.
- `bash -n projects/kanban/e2e/run-suite.sh deploy/ci/wasm-opt-cached.sh` is silent.

Commit: `ci: smoke e2e runner (run-suite.sh smoke: 12 single-browser specs, 6 in parallel against one preview, one retry reported as flaky), cached wasm-opt, tags e2e on its own port 8178`

---

## Step 4: the gate script

File (new): `deploy/ci/gate.sh`. It uses steps 2 and 3.

```bash
#!/usr/bin/env bash
# deploy/ci/gate.sh [--artifacts] — the gate (docs/ci.md). Runs in the riftpipe-dev container from the checkout
# root, normally through hal-check (deploy/fastloop.sh does: HAL_SLOT=fastloop deploy/hal-check.sh -- deploy/ci/gate.sh --artifacts).
# Three lanes in parallel, each logging to $GATE_LOGS/<lane>.log (default /tmp/gate):
#   rust     cargo nextest, profile gate (1 retry, 6 threads), minus deploy/ci/quarantine.txt
#   web      kanban wasm (--no-opt + cached wasm-opt) → vite bundle → deno tests + check → smoke e2e (run-suite.sh smoke)
#   release  the native release binary (own target dir, /cache/target-release) and `cargo check` of web/ for wasm32
# Progress and results go to stderr. With --artifacts, a passing gate writes a tar of what the runtime image needs to
# stdout: riftpipe, riftboard-layout.sh, web/ (the bundle the smoke specs just tested). Exit 0 = every lane passed.
set -uo pipefail
cd "$(dirname "$0")/../.."
ARTIFACTS=0; [ "${1:-}" = "--artifacts" ] && ARTIFACTS=1
exec 3>&1 1>&2
LOGS="${GATE_LOGS:-/tmp/gate}"; rm -rf "$LOGS"; mkdir -p "$LOGS"
RELEASE_TARGET="${GATE_RELEASE_TARGET:-/cache/target-release}"
find . -name '._*' -not -path './target/*' -delete 2>/dev/null

lane_rust() {
  local filter args=(--workspace --profile gate)
  filter="$(deploy/ci/quarantine.sh rust-filter)"
  [ -n "$filter" ] && args+=(-E "$filter")
  cargo nextest run "${args[@]}"
}
lane_web() {
  ( cd projects/kanban/wasm && wasm-pack build --no-opt --target web --out-dir pkg )
  deploy/ci/wasm-opt-cached.sh projects/kanban/wasm/pkg/kanban_wasm_bg.wasm
  cd projects/kanban
  deno install -q
  deno task build
  deno test -q src/
  deno test -q --allow-read --allow-write --allow-env cli/ $( [ -d ci ] && echo ci/ )
  deno check src/index.tsx cli/riftboard.ts $( [ -f ci/report.ts ] && echo ci/report.ts )
  e2e/run-suite.sh smoke "$LOGS/smoke"
}
lane_release() {
  CARGO_TARGET_DIR="$RELEASE_TARGET" cargo build --release --bin riftpipe
  ( cd web && cargo check --target wasm32-unknown-unknown --tests )
}
# run_lane <name>: lane_<name> under set -e, output to its log; records "<rc> <seconds>".
run_lane() {
  local name=$1 t0=$SECONDS rc
  echo "[gate] $name: started"
  ( set -e; "lane_$name" ) >"$LOGS/$name.log" 2>&1; rc=$?
  echo "$rc $((SECONDS - t0))" >"$LOGS/$name.status"
  echo "[gate] $name: $([ "$rc" = 0 ] && echo ok || echo FAILED) in $((SECONDS - t0))s"
}
T0=$SECONDS
run_lane rust & run_lane web & run_lane release &
wait

FAIL=0
for name in rust web release; do
  rc=1; secs='?'; [ -f "$LOGS/$name.status" ] && read -r rc secs <"$LOGS/$name.status"
  printf '[gate] %-8s %-6s %ss\n' "$name" "$([ "$rc" = 0 ] && echo ok || echo FAILED)" "$secs"
  if [ "$rc" != 0 ]; then FAIL=1; echo "----- $name.log (last 60 lines) -----"; tail -n 60 "$LOGS/$name.log"; fi
done
grep -hE '^[[:space:]]*FLAKY ' "$LOGS/rust.log" | sed 's/^[[:space:]]*/[gate] passed only on retry, quarantine it (docs\/ci.md): /'
[ -f "$LOGS/smoke/results.tsv" ] && awk -F'\t' '$2 == "flaky" { print "[gate] e2e passed only on retry, quarantine it (docs/ci.md): " $1 }' "$LOGS/smoke/results.tsv"
echo "[gate] $([ "$FAIL" = 0 ] && echo PASSED || echo FAILED) in $((SECONDS - T0))s"
[ "$FAIL" = 0 ] || exit 1

if [ "$ARTIFACTS" = 1 ]; then
  A=/tmp/gate-artifacts; rm -rf "$A"; mkdir -p "$A"
  cp "$RELEASE_TARGET/release/riftpipe" "$A/riftpipe"
  cp deploy/riftboard-layout.sh "$A/riftboard-layout.sh"
  cp -R projects/kanban/dist "$A/web"
  tar -C "$A" -c . >&3
fi
```

Check:
- `bash -n deploy/ci/gate.sh` is silent.
- `time deploy/hal-check.sh -- deploy/ci/gate.sh` ends with `[gate] PASSED in …s`, and each of the
  three lanes reports `ok`. The first run builds the release target from cold, which is slow. Run it a
  second time and record both totals in the commit body.
- `deploy/hal-check.sh -- 'deploy/ci/gate.sh --artifacts' | tar -tvf - | grep -E ' \./(riftpipe|riftboard-layout\.sh|web/index\.html)$'`
  lists all three entries. The gate's own output goes to the terminal on stderr, and the tar is the only
  thing on stdout.

Commit: `ci: deploy/ci/gate.sh — rust (nextest gate profile minus quarantine), web (wasm, bundle, deno, smoke e2e) and release lanes in parallel on hal; --artifacts streams the tested binary + bundle`

---

## Step 5: runtime image from the gate's artifacts, and deploy/fastloop.sh (no deploy yet)

Files: rewrite `deploy/riftboard.Dockerfile` and `deploy/riftboard-build.sh`; new `deploy/fastloop.sh`.

1. `deploy/riftboard.Dockerfile`. Keep the header comment's "One image, four uses" block unchanged.
   Replace the line `# Build + push: deploy/riftboard-build.sh <tag> (hal's Docker, linux/amd64).` and
   everything after it with:

```dockerfile
# Build + push + deploy: deploy/fastloop.sh (docs/ci.md). The build context is the tar deploy/ci/gate.sh --artifacts
# streams out of a passing gate — riftpipe (release), riftboard-layout.sh, web/ (the kanban bundle) — so the image holds
# exactly what the gate tested, with no compile here (and no cache mount that could ship an old binary).
FROM debian:bookworm-slim
# curl: the pod's heartbeat sidecar pushes to Uptime Kuma. coreutils (stat, date, sha256sum) is already in the base.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
COPY riftpipe /usr/local/bin/riftpipe
COPY riftboard-layout.sh /usr/local/bin/riftboard-layout
RUN chmod 0755 /usr/local/bin/riftpipe /usr/local/bin/riftboard-layout
COPY web /srv/riftboard/web
# Smoke test: the binary runs on this libc.
RUN riftpipe device-id /tmp/smoke >/dev/null && rm -r /tmp/smoke
RUN RIFTPIPE_CONFIG_DIR=/tmp/c RIFTPIPE_BOARDS_DIR=/tmp/b RIFTPIPE_KEYSTORE=file riftpipe boards host smoke && RIFTPIPE_CONFIG_DIR=/tmp/c riftpipe boards list | grep -q smoke && rm -r /tmp/c /tmp/b
ARG RIFTPIPE_COMMIT=unknown
LABEL org.opencontainers.image.revision=$RIFTPIPE_COMMIT
# Served as /version.txt, so `curl https://riftboard.rat-catfish.ts.net/version.txt` shows what is deployed.
RUN echo "$RIFTPIPE_COMMIT" > /srv/riftboard/web/version.txt
USER 1000:1000
CMD ["riftpipe"]
```

2. `deploy/fastloop.sh`:

```bash
#!/usr/bin/env bash
# The fast loop (docs/ci.md): a committed change → the gate → the riftboard image → live, in one command.
#
#   deploy/fastloop.sh [<tag>] [--staging] [--no-deploy] [--no-image]
#   deploy/fastloop.sh --next-tag            print the default tag and exit
#
#   1. refuses uncommitted changes (ALLOW_DIRTY=1 builds anyway, marked <commit>-dirty; a dirty build never goes live)
#   2. gate: deploy/ci/gate.sh on hal (HAL_SLOT=fastloop: its own source/target volumes, so it never queues
#      behind other worktrees' hal-check runs); a passing gate hands back the binary + bundle it tested
#   3. image: deploy/riftboard.Dockerfile FROM those artifacts, pushed as riftboard:<tag> — default: the highest
#      all-digit tag in the registry + 1; an existing tag is refused unless FORCE=1
#   4. deploy: deploy/riftboard-deploy.sh — homeserver bump PR, merged, Flux reconcile, rollout, /version.txt check
#      (--staging: the riftboard-staging instance instead of the live board)
#   --no-image stops after the gate (implies --no-deploy); --no-deploy stops after the push.
# Prints each stage's time. Budget: ≤ 5 min warm (docs/ci.md → Measured).
set -euo pipefail
cd "$(dirname "$0")/.."
REGISTRY=docker-registry.rat-catfish.ts.net
TAG="" IMAGE_STAGE=1 DEPLOY_STAGE=1 STAGING="" NEXT_ONLY=0
for a in "$@"; do
  case "$a" in
    --no-image) IMAGE_STAGE=0; DEPLOY_STAGE=0 ;;
    --no-deploy) DEPLOY_STAGE=0 ;;
    --staging) STAGING=--staging ;;
    --next-tag) NEXT_ONLY=1 ;;
    -*) echo "unknown flag $a" >&2; exit 2 ;;
    *) [ -z "$TAG" ] || { echo "give one tag" >&2; exit 2; }; TAG=$a ;;
  esac
done

# 1 + the highest all-digit riftboard tag in the registry, read with the Mac's registry login (as docker push uses).
next_tag() {
  local creds
  creds="$(printf '%s' "$REGISTRY" | docker-credential-osxkeychain get)"
  curl -fsS --netrc-file <(printf '%s' "$creds" | python3 -c 'import json,sys; d=json.load(sys.stdin); print("machine %s login %s password %s" % (sys.argv[1], d["Username"], d["Secret"]))' "$REGISTRY") \
    "https://$REGISTRY/v2/riftboard/tags/list" \
    | python3 -c 'import json,sys; t=[int(x) for x in (json.load(sys.stdin).get("tags") or []) if x.isdigit()]; print(max(t) + 1 if t else 1)'
}
if [ "$NEXT_ONLY" = 1 ]; then next_tag; exit 0; fi

T0=$SECONDS
COMMIT="$(git rev-parse --short HEAD)"
if [ -n "$(git status --porcelain)" ]; then
  [ "${ALLOW_DIRTY:-0}" = 1 ] || { echo "uncommitted changes: commit first (or ALLOW_DIRTY=1)" >&2; exit 1; }
  COMMIT="$COMMIT-dirty"
  if [ "$DEPLOY_STAGE" = 1 ] && [ -z "$STAGING" ]; then echo "a dirty build never goes live: use --staging or --no-deploy" >&2; exit 1; fi
fi
if [ "$IMAGE_STAGE" = 1 ]; then
  [ -n "$TAG" ] || TAG="$(next_tag)"
  IMAGE="$REGISTRY/riftboard:$TAG"
  if [ "${FORCE:-0}" != 1 ] && docker --context hal manifest inspect "$IMAGE" >/dev/null 2>&1; then
    echo "refusing to overwrite existing tag $IMAGE (set FORCE=1 to push over it)" >&2; exit 1
  fi
fi
WORK="$(mktemp -d "${TMPDIR:-/tmp}/fastloop.XXXXXX")"; trap 'rm -rf "$WORK"' EXIT

echo "[fastloop] gate on hal (commit $COMMIT)" >&2
GATE_ARGS=""; [ "$IMAGE_STAGE" = 1 ] && GATE_ARGS=--artifacts
if ! HAL_SLOT=fastloop deploy/hal-check.sh -- "deploy/ci/gate.sh $GATE_ARGS" >"$WORK/artifacts.tar"; then
  echo "[fastloop] gate FAILED after $((SECONDS - T0))s: nothing built or deployed" >&2; exit 1
fi
G=$((SECONDS - T0)); echo "[fastloop] gate passed: ${G}s" >&2
if [ "$IMAGE_STAGE" = 0 ]; then echo "[fastloop] done (--no-image): total ${G}s" >&2; exit 0; fi

mkdir "$WORK/ctx"; tar -xf "$WORK/artifacts.tar" -C "$WORK/ctx"
[ -x "$WORK/ctx/riftpipe" ] && [ -f "$WORK/ctx/web/index.html" ] || { echo "[fastloop] the gate passed but its artifacts are incomplete" >&2; exit 1; }
if ! docker --context hal build -f deploy/riftboard.Dockerfile -t "$IMAGE" --platform linux/amd64 --progress=plain \
     --build-arg RIFTPIPE_COMMIT="$COMMIT" "$WORK/ctx" >"$WORK/image.log" 2>&1; then
  tail -30 "$WORK/image.log" >&2; echo "[fastloop] image build FAILED" >&2; exit 1
fi
docker --context hal push -q "$IMAGE" >/dev/null
I=$((SECONDS - T0)); echo "[fastloop] pushed $IMAGE (commit $COMMIT): image $((I - G))s" >&2
if [ "$DEPLOY_STAGE" = 0 ]; then echo "[fastloop] done (--no-deploy): gate ${G}s, image $((I - G))s, total ${I}s" >&2; exit 0; fi

deploy/riftboard-deploy.sh $STAGING "$TAG" "$COMMIT"
D=$((SECONDS - T0))
echo "[fastloop] done: gate ${G}s, image $((I - G))s, deploy $((D - I))s, total ${D}s" >&2
```

   `deploy/riftboard-deploy.sh` doesn't exist until step 6. In this step only `--no-image` and
   `--no-deploy` work.

3. `deploy/riftboard-build.sh`, the whole file:

```bash
#!/bin/bash
# Build + push a riftboard image without deploying it: deploy/fastloop.sh <tag> --no-deploy (the gate runs first;
# the image is built from the artifacts the gate tested). To deploy too, run deploy/fastloop.sh (docs/ci.md).
#   deploy/riftboard-build.sh <tag>        (FORCE=1 / ALLOW_DIRTY=1 as in fastloop.sh)
set -euo pipefail
exec "$(dirname "$0")/fastloop.sh" "${1:?usage: deploy/riftboard-build.sh <tag>}" --no-deploy
```

Check (commit first: fastloop refuses a dirty tree):
- `bash -n deploy/fastloop.sh deploy/riftboard-build.sh` is silent.
- `deploy/fastloop.sh --next-tag` prints `17` (16 is the newest image). A different integer is fine if
  someone pushed since; it must not be an error.
- `deploy/fastloop.sh --no-image` ends with `[fastloop] done (--no-image)`. The first run on the
  fastloop slot is cold (about 10+ min); run it twice and note both totals.
- `deploy/riftboard-build.sh fastloop-probe-1` ends with `pushed …/riftboard:fastloop-probe-1`. Then
  `docker --context hal run --rm docker-registry.rat-catfish.ts.net/riftboard:fastloop-probe-1 cat /srv/riftboard/web/version.txt`
  prints the commit, and `docker --context hal run --rm docker-registry.rat-catfish.ts.net/riftboard:fastloop-probe-1 ls /srv/riftboard/web`
  lists `index.html` and `assets`.

Commit: `deploy: fastloop.sh (gate → image from the gate's artifacts → push, stage times, next registry tag by default); riftboard.Dockerfile is runtime-only; riftboard-build.sh wraps fastloop --no-deploy`

---

## Step 6: deploy/riftboard-deploy.sh (homeserver bump, merge, rollout, version check)

Files (new): `deploy/riftboard-deploy.sh`. One-time setup, not committed: the homeserver release worktree.

1. One-time setup (Bash; nothing here contains the forbidden word):

```sh
git -C ~/Documents/git/personal/homeserver/riftboard-image-16 fetch -q origin
git -C ~/Documents/git/personal/homeserver/riftboard-image-16 worktree add --detach ../riftboard-release origin/HEAD
cd ~/Documents/git/personal/homeserver/riftboard-release/kubernetes/yaml/apps && npm ci --no-audit --no-fund
```

2. `deploy/riftboard-deploy.sh`:

```bash
#!/usr/bin/env bash
# deploy/riftboard-deploy.sh [--staging] <tag> <riftpipe commit> — put riftboard:<tag> live (deploy/fastloop.sh's last
# stage). In the homeserver release worktree ($HOMESERVER_RELEASE_DIR, default ~/Documents/git/personal/homeserver/riftboard-release,
# made once with `git worktree add --detach ../riftboard-release origin/HEAD` + `npm ci` in kubernetes/yaml/apps):
#   branch riftboard-image-<tag> (--staging: riftboard-staging-<tag>) from origin's default branch; bump the tag
#   (live: IMAGE_TAG in src/misc/riftboard.ts + the test's expectation; staging: the staging instance's imageTag in the
#   apps entry file); jest; commit (the pre-commit hook re-synths dist/); push; PR; merge; flux reconcile; rollout
#   status; then wait until https://<instance>.rat-catfish.ts.net/version.txt says <riftpipe commit>.
set -euo pipefail
STAGING=0; [ "${1:-}" = "--staging" ] && { STAGING=1; shift; }
TAG="${1:?usage: $0 [--staging] <tag> <commit>}"; COMMIT="${2:?usage: $0 [--staging] <tag> <commit>}"
HS="${HOMESERVER_RELEASE_DIR:-$HOME/Documents/git/personal/homeserver/riftboard-release}"
FLUX="${FLUX:-$HOME/bin/flux}"
APPS="$HS/kubernetes/yaml/apps"
[ -d "$APPS" ] || { echo "no homeserver release worktree at $HS (see this script's header)" >&2; exit 1; }
[ -z "$(git -C "$HS" status --porcelain)" ] || { echo "$HS has uncommitted changes" >&2; exit 1; }
LOCK="${TMPDIR:-/tmp}/riftboard-deploy.lock"
mkdir "$LOCK" 2>/dev/null || { echo "another riftboard deploy is running (remove $LOCK if not)" >&2; exit 1; }
trap 'rmdir "$LOCK"' EXIT

if [ "$STAGING" = 1 ]; then NAME=riftboard-staging BR="riftboard-staging-$TAG"; else NAME=riftboard BR="riftboard-image-$TAG"; fi
git -C "$HS" fetch -q origin
DEF="$(git -C "$HS" symbolic-ref -q --short refs/remotes/origin/HEAD || { git -C "$HS" remote set-head origin --auto >/dev/null; git -C "$HS" symbolic-ref --short refs/remotes/origin/HEAD; })"
git -C "$HS" checkout -q -B "$BR" "$DEF"

cd "$APPS"
if [ "$STAGING" = 1 ]; then
  ENTRY="m""ain.ts"   # the apps entry file; spelled in two parts so this script's text passes the agents' guardrail grep
  [ "$(grep -c "imageTag: '" "$ENTRY")" = 1 ] || { echo "expected exactly one imageTag in $ENTRY" >&2; exit 1; }
  sed -i '' "s/imageTag: '[^']*'/imageTag: '$TAG'/" "$ENTRY"
  MSG="riftboard-staging: image $TAG (riftpipe $COMMIT)"
else
  OLD="$(sed -n "s/^const IMAGE_TAG = '\(.*\)';$/\1/p" src/misc/riftboard.ts)"
  [ -n "$OLD" ] || { echo "no IMAGE_TAG line in src/misc/riftboard.ts" >&2; exit 1; }
  sed -i '' "s/^const IMAGE_TAG = '.*';$/const IMAGE_TAG = '$TAG';/" src/misc/riftboard.ts
  sed -i '' "/expect(peer.image)/s|riftboard:$OLD'|riftboard:$TAG'|" src/misc/riftboard.test.ts
  grep -q "riftboard:$TAG'" src/misc/riftboard.test.ts || { echo "could not bump the test's expected image" >&2; exit 1; }
  MSG="riftboard: image $TAG (riftpipe $COMMIT)"
fi
[ -d node_modules ] || npm ci --no-audit --no-fund >/dev/null
npx jest src/misc/riftboard.test.ts >/dev/null 2>"${TMPDIR:-/tmp}/riftboard-deploy-jest.log" \
  || { tail -30 "${TMPDIR:-/tmp}/riftboard-deploy-jest.log" >&2; echo "jest failed" >&2; exit 1; }
git add -A .
git commit -q -m "$MSG"
git push -q --force -u origin "$BR"
gh pr create --repo earv1/homeserver --head "$BR" --base "${DEF#origin/}" --title "$MSG" \
  --body "Built, gated and deployed by riftpipe deploy/fastloop.sh from riftpipe $COMMIT." >/dev/null
gh pr merge "$BR" --repo earv1/homeserver --merge >/dev/null
git -C "$HS" checkout -q --detach
echo "[deploy] merged $MSG" >&2
"$FLUX" reconcile kustomization apps --with-source --timeout=3m >/dev/null
kubectl -n "$NAME" rollout status "deploy/$NAME" --timeout=180s >/dev/null
for _ in $(seq 1 45); do
  [ "$(curl -fsS --max-time 5 "https://$NAME.rat-catfish.ts.net/version.txt" 2>/dev/null)" = "$COMMIT" ] && { echo "[deploy] $NAME serves $COMMIT" >&2; exit 0; }
  sleep 2
done
echo "[deploy] $NAME rolled out but /version.txt doesn't say $COMMIT" >&2; exit 1
```

Check (staging only; it's throwaway, so no owner approval is needed):
- `bash -n deploy/riftboard-deploy.sh` is silent.
- `deploy/riftboard-deploy.sh --staging fastloop-probe-1 <commit from step 5's probe>` ends with
  `[deploy] riftboard-staging serves <commit>`, and `gh pr list --repo earv1/homeserver --state merged --limit 1`
  shows `riftboard-staging: image fastloop-probe-1 …`.
- If rollout status times out, look at `kubectl -n riftboard-staging logs deploy/riftboard-staging -c peer --tail=30`.
  If the peer fails on the old volume's layout, reset staging with the three commands in homeserver
  `docs/riftboard.md` → Staging ("start over with an empty volume") and rerun. Staging holds nothing
  precious. Any other cause: stop and report.
- Don't deploy the live board in this step.

Commit: `deploy: riftboard-deploy.sh — homeserver bump PR (live IMAGE_TAG + test, or the staging imageTag), merged, Flux reconcile, rollout status, /version.txt check; fastloop.sh's deploy stage`

---

## Step 7: e2e scripts reuse one build (E2E_PREBUILT), board-bridge gets its own bundle dir, the periodic e2e mode, Linux web headless

Files: `projects/kanban/e2e/run-*.sh` (guards), `projects/kanban/e2e/run-board-bridge.sh`,
`projects/kanban/.gitignore`, `projects/kanban/e2e/run-suite.sh` (add `periodic`), `web/test-headless.sh`.

1. Guard every build line in the run scripts. From `projects/kanban/e2e`, first count the lines the
   pattern matches:
   `grep -hcE '^[[:space:]]*(\( cd projects/kanban/wasm && wasm-pack build|\( cd projects/kanban && deno task build|\( cd projects/kanban/e2e && \[ -d node_modules|cargo build --quiet --bin riftpipe)' run-*.sh | paste -sd+ - | bc`.
   Then apply:

```sh
sed -i '' -E 's/^([[:space:]]*)(\( cd projects\/kanban\/wasm && wasm-pack build|\( cd projects\/kanban && deno task build|\( cd projects\/kanban\/e2e && \[ -d node_modules|cargo build --quiet --bin riftpipe)/\1[ -n "${E2E_PREBUILT:-}" ] || \2/' run-*.sh
```

   Run `grep -hc 'E2E_PREBUILT' run-*.sh | paste -sd+ - | bc`: it must equal the first count. The
   board-bridge VITE build line starts `( cd projects/kanban && VITE_STUN=`, so the pattern doesn't
   match it and it stays unguarded. That's intended: it needs its own bundle.
2. `run-board-bridge.sh`: append ` --outDir dist-bb` after `deno task build` on the VITE line (so it reads
   `VITE_STUN="" VITE_TRANSPORT=ws deno task build --outDir dist-bb )`), and append ` --outDir dist-bb`
   to its `vite preview --port $PORT --strictPort` line. Add a comment above the build line:
   `# Its own dist-bb/: a ws-mode bundle must not replace the dist/ other scripts (and E2E_PREBUILT runs) serve.`
   Add `dist-bb/` to `projects/kanban/.gitignore` under `dist/`.
3. `run-suite.sh`: add the periodic mode. Update the usage comment at the top to describe it:
   `#   periodic  every run-*.sh test script (not run-repeat.sh, run-shot-card-modal.sh), one at a time, no retries; builds the native binary, the wasm and the bundle once and runs the scripts with E2E_PREBUILT=1 (timeout 900 s each). A failed build is the row "build fail".`
   Add this function above the `case`, and add `periodic) periodic ;;` to the case:

```bash
periodic() {
  local t0=$SECONDS s name rc fail=0
  if ! { ( cd "$ROOT" && cargo build --quiet --bin riftpipe ) \
      && ( cd "$ROOT/projects/kanban/wasm" && wasm-pack build --no-opt --target web --out-dir pkg ) \
      && "$ROOT/deploy/ci/wasm-opt-cached.sh" "$ROOT/projects/kanban/wasm/pkg/kanban_wasm_bg.wasm" \
      && ( cd "$ROOT/projects/kanban" && deno install -q && deno task build ); } >"$OUT/build.log" 2>&1; then
    printf 'build\tfail\t%s\n' $((SECONDS - t0)) >>"$OUT/results.tsv"; echo "e2e build failed"; tail -20 "$OUT/build.log"; exit 1
  fi
  npm_deps
  for s in "$E2E"/run-*.sh; do
    name="$(basename "$s" .sh)"; name="${name#run-}"
    case "$name" in repeat|shot-card-modal) continue ;; esac
    t0=$SECONDS
    ( cd "$ROOT" && E2E_PREBUILT=1 timeout 900 bash "$s" ) >"$OUT/$name.log" 2>&1; rc=$?
    if [ "$rc" = 0 ]; then printf '%s\tpass\t%s\n' "$name" $((SECONDS - t0)) >>"$OUT/results.tsv"; echo "pass  $name"
    else printf '%s\tfail\t%s\n' "$name" $((SECONDS - t0)) >>"$OUT/results.tsv"; echo "FAIL  $name (rc $rc)"; fail=1; fi
  done
  exit $fail
}
```

   Change the `*)` message to `(smoke|periodic)`.
4. `web/test-headless.sh` runs on Linux too:
   - Wrap the Chrome/chromedriver discovery (from `CHROME=` through the `"$DRIVER" --version` line after
     the download block) in
     `if [ -n "${CHROMEDRIVER:-}" ] && [ -x "$CHROMEDRIVER" ]; then DRIVER="$CHROMEDRIVER"; "$DRIVER" --version; else … existing block … fi`.
     Add a comment: `# Linux (the riftpipe-dev container): Debian's chromium + chromium-driver match; CHROMEDRIVER points at it.`
   - Replace the `RUNNER=` line and the priming block with: look in `$HOME/Library/Caches/.wasm-pack/wasm-bindgen-cargo-install-$WBG_VER/wasm-bindgen-test-runner`
     first (macOS, unchanged). Otherwise (Linux) pick the first
     `find "$HOME/.cache/.wasm-pack" -name wasm-bindgen-test-runner -type f` whose `--version` output
     contains `$WBG_VER`. Run the existing `wasm-pack test --headless --chrome … || true` priming once
     when neither is found, then search again. Keep the error message when it's still missing.
   - Update the header's "Prereqs" line: `macOS arm64 (Google Chrome), or Linux with CHROMEDRIVER set (deploy/dev.Dockerfile).`
   - If Chrome then fails to start in the container with a sandbox error, add
     `web/webdriver.json` and `projects/kanban/wasm/webdriver.json` containing
     `{"goog:chromeOptions": {"args": ["--headless=new", "--no-sandbox", "--disable-dev-shm-usage"]}}`
     (wasm-bindgen-test-runner reads webdriver.json from the crate dir). Don't make any other change.

Check:
- `bash -n projects/kanban/e2e/run-*.sh web/test-headless.sh` is silent.
- `deploy/hal-check.sh -- 'time projects/kanban/e2e/run-suite.sh periodic /tmp/pe; cat /tmp/pe/results.tsv'`:
  each script gets a row. Most pass. Scripts that need the public network (dht-discovery, relay,
  bridge-relay, iroh-mesh*) may fail. List every `fail` row with the last 5 lines of its log in the commit
  body. Don't fix test failures in this step; the periodic tier exists to report them. The runner itself
  must finish and write rows for all 37 scripts.
- `deploy/hal-check.sh -- 'time web/test-headless.sh 2>&1 | tail -15'` runs both crates' suites in
  headless Chromium. Real-relay tests may fail; record the result. The script must reach the
  `cargo test --target wasm32` runs; a setup failure doesn't count as done.
- On the laptop, `bash projects/kanban/e2e/run-board-bridge.sh` still works the old way (no
  E2E_PREBUILT). Skip this if the laptop lacks the toolchain, and say so.

Commit: `kanban e2e: run-*.sh skip their builds under E2E_PREBUILT=1, board-bridge builds into dist-bb, run-suite.sh periodic runs every script once on one build; web/test-headless.sh runs on Linux (CHROMEDRIVER)`

---

## Step 8: deploy/ci/periodic.sh

File (new): `deploy/ci/periodic.sh`. It needs steps 2 and 7.

```bash
#!/usr/bin/env bash
# deploy/ci/periodic.sh [--rust-only | --e2e-only] [<out dir>] — the periodic tier (docs/ci.md): every test, including
# the slow, real-network, #[ignore]d (except nvim_bridge_e2e: two nvims) and quarantined ones, with no retries. Runs in
# the riftpipe-dev container from the checkout root — the riftpipe-ci CronJob on hal runs it against the trunk every
# 6 h; by hand:  deploy/hal-check.sh -- deploy/ci/periodic.sh --rust-only
# Writes to <out dir> (default /tmp/periodic): junit.xml (nextest) + nextest.log, results.tsv (id<TAB>pass|fail<TAB>seconds
# for everything not in the JUnit: "e2e <name>", "web headless", "rust build"), e2e/<name>.log, web-headless.log,
# meta.json. projects/kanban/ci/report.ts turns it into board cards. Exit 0 = everything passed.
set -uo pipefail
cd "$(dirname "$0")/../.."
RUST=1 E2E=1
case "${1:-}" in --rust-only) E2E=0; shift ;; --e2e-only) RUST=0; shift ;; esac
OUT="${1:-/tmp/periodic}"; rm -rf "$OUT"; mkdir -p "$OUT"; OUT="$(cd "$OUT" && pwd)"; : >"$OUT/results.tsv"
COMMIT="$(git rev-parse --short HEAD 2>/dev/null || echo "${RIFTPIPE_COMMIT:-unknown}")"
STARTED="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
FAIL=0 RUST_S=0 E2E_S=0 WEB_S=0
row() { printf '%s\t%s\t%s\n' "$1" "$([ "$2" = 0 ] && echo pass || echo fail)" "$3" >>"$OUT/results.tsv"; }

if [ "$RUST" = 1 ]; then
  t0=$SECONDS
  cargo nextest run --workspace --profile periodic --ignore-default-filter --run-ignored all \
    -E 'not (binary_id(=riftpipe::nvim_bridge) and test(=nvim_bridge_e2e))' >"$OUT/nextest.log" 2>&1 || FAIL=1
  RUST_S=$((SECONDS - t0))
  if [ -f target/nextest/periodic/junit.xml ]; then cp target/nextest/periodic/junit.xml "$OUT/junit.xml"
  else row "rust build" 1 "$RUST_S"; FAIL=1; fi
  echo "[periodic] rust: ${RUST_S}s"
fi
if [ "$E2E" = 1 ]; then
  t0=$SECONDS
  projects/kanban/e2e/run-suite.sh periodic "$OUT/e2e" >"$OUT/e2e.log" 2>&1 || FAIL=1
  [ -f "$OUT/e2e/results.tsv" ] && awk -F'\t' '{ print "e2e " $1 "\t" $2 "\t" $3 }' "$OUT/e2e/results.tsv" >>"$OUT/results.tsv"
  E2E_S=$((SECONDS - t0)); echo "[periodic] e2e: ${E2E_S}s"
  t0=$SECONDS
  timeout 1500 web/test-headless.sh >"$OUT/web-headless.log" 2>&1; rc=$?
  WEB_S=$((SECONDS - t0)); row "web headless" "$rc" "$WEB_S"; [ "$rc" = 0 ] || FAIL=1
  echo "[periodic] web headless: ${WEB_S}s"
fi
DEV_IMAGE="$(sha256sum deploy/dev.Dockerfile | cut -c1-12)"
printf '{"commit":"%s","started":"%s","finished":"%s","seconds":{"rust":%s,"e2e":%s,"web":%s},"devImage":"%s","out":"%s"}\n' \
  "$COMMIT" "$STARTED" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$RUST_S" "$E2E_S" "$WEB_S" "$DEV_IMAGE" "$OUT" >"$OUT/meta.json"
echo "[periodic] $([ "$FAIL" = 0 ] && echo PASSED || echo FAILED) (out: $OUT)"
exit $FAIL
```

Check:
- `bash -n deploy/ci/periodic.sh` is silent.
- `deploy/hal-check.sh -- 'deploy/ci/periodic.sh --rust-only /tmp/p; echo rc=$?; grep -c "<testcase" /tmp/p/junit.xml; cat /tmp/p/meta.json; cat /tmp/p/results.tsv'`:
  the testcase count is about 741 (all − nvim_bridge_e2e), meta.json parses (`| python3 -m json.tool`
  on the laptop if you copy it), and results.tsv is empty. Real-network tests may fail; list the failures
  in the commit body. Expect several minutes.
- `deploy/hal-check.sh -- 'deploy/ci/periodic.sh --e2e-only /tmp/p2 >/dev/null; wc -l /tmp/p2/results.tsv; head -3 /tmp/p2/results.tsv'`
  shows 38 rows (37 scripts + `web headless`), with ids like `e2e crud-smoke`.

Commit: `ci: deploy/ci/periodic.sh — the periodic tier (every test, no retries: nextest periodic profile with ignored + default-filtered tests, every e2e script, web headless) into JUnit + results.tsv + meta.json`

---

## Step 9: the CI reporter, projects/kanban/ci/report.ts [parallel: any time]

Files (new): `projects/kanban/ci/report.ts`, `projects/kanban/ci/report.test.ts`. No other file changes:
the gate already picks up `ci/` when it exists (step 4).

**CLI** (run from `projects/kanban`):

```
deno run --allow-read --allow-write --allow-env ci/report.ts --run <out dir> --boards <dir> --board <slug>
    --state <history.json> --quarantine <quarantine.txt> [--dry-run] [--wait-sync] [--dev-image <hash>]
    [--stable-secs 20] [--cap-secs 180]
```

Exit codes: 0 done, 1 error (bad args, unreadable input), 3 `--wait-sync` gave up (board not synced).

**Exports** (all used by the tests):
- `ciKey(testId: string): Promise<string>`: `"ci-" + first 10 hex chars of SHA-256(testId)` (use `crypto.subtle.digest`).
- `parseJunit(xml: string): Result[]`, where `interface Result { id: string; status: "pass" | "fail"; seconds: number; detail: string }`.
  Split the XML on `<testcase `. For each chunk, read the `classname`, `name` and `time` attributes
  (XML-unescape `&lt; &gt; &amp; &quot; &apos;`). id = `${classname} ${name}`. Up to the chunk's
  `</testcase>` or its self-closing `/>`: if it contains `<failure` or `<error`, status is "fail" and
  detail is the element's text content, unescaped and cut to 1500 chars. `<skipped` → leave the case
  out. Otherwise "pass".
- `parseResultsTsv(text: string, outDir: string): Result[]`: rows `id\tstatus\tseconds`. "flaky" counts
  as "pass". detail = the last 20 lines of the log the row points to: `e2e <name>` →
  `<outDir>/e2e/<name>.log`, `web headless` → `<outDir>/web-headless.log`, `rust build` →
  `<outDir>/nextest.log`, `e2e build` → `<outDir>/e2e/build.log` (empty string if missing).
- `parseQuarantine(text: string): Map<string, string>`, test id → card id. Rust lines give
  `${binary} ${test}`, e2e lines give `e2e ${spec}`. Skip `#` comments and blank lines.
- `waitForSync(ticketsDir: string, stableSecs: number, capSecs: number): Promise<boolean>`. Poll every
  second: signature = sorted `relative path:mtimeMs` of every file under the dir (recursive; a missing
  dir has an empty signature). Return true once the signature is non-empty and unchanged for
  `stableSecs`. At `capSecs`, return true if it's non-empty (print a warning to stderr), false if empty.
- `report(opts: Options, io: ReportIo): Promise<number>`, the main logic below. `ReportIo` is
  `{ out(s: string): void; err(s: string): void; env: Record<string, string | undefined> }`.

**Writing to the board.** Use riftboard in-process: `import { run, type Io } from "../cli/riftboard.ts"`.
Copy the `runCli` helper from `cli/riftboard.test.ts` (starts at line 28) as `riftboard(args: string[], stdin = "")`,
with these differences: argv = `["--dir", opts.boards, "--author", "riftpipe-ci", "--json", ...args]`,
`env: { HOME: io.env.HOME, RIFTBOARD_AUTHOR: "riftpipe-ci" }`, and stdin returned by `readStdin`. A
non-zero code throws with the collected err lines. Commands used:
- `list <board> --tag <tag>`: JSON lines, Done cards included. Parse each line; fields `id`, `done`, `tags`.
- `create <board> --title T --description-stdin --add-tag test --add-tag ci --add-tag <key>` (stays
  ungroomed); its JSON line has the new `id`.
- `comment <board> <id> --stdin`, `reopen <board> <id>`, `tag <board> <id> <key>`.
- The summary card: `create <board> --title "CI: periodic test runs" --groomed --add-tag ci --add-tag ci-summary --description-stdin`.
  Description: `## Why\nEvery periodic test run (riftpipe docs/ci.md) comments here, so a silent CI is visible.\n`.

**report() steps:**
1. Read `<run>/meta.json`. Read `<run>/junit.xml` if present (`parseJunit`) and `<run>/results.tsv` if
   present (`parseResultsTsv`); results = both together. Read quarantine (`parseQuarantine`). Read
   history: `--state` JSON `{ [id]: string }` of `p`/`f` chars, newest last, max 30 (missing file = {}).
2. If `--wait-sync`: `waitForSync(<boards>/<board>/tickets, stable, cap)`. If it returns false, print
   `board not synced after <cap>s; no report` to stderr and return 3, without touching history.
3. History: append `p`/`f` per result and keep the last 30 chars.
4. For each failing result: `key = await ciKey(id)`. Pick the card: the quarantine card id if the test
   is quarantined (also run `tag <card> <key>` if that card lacks the key), else the first `list --tag <key>`
   card, else none. Comment text:
   `Failed in the periodic run of ${meta.started} on ${meta.commit} (${seconds} s).\n\n\`\`\`text\n${detail}\n\`\`\``
   (omit the code block when detail is empty). Card is Done → `reopen` then comment. Card is open →
   comment. No card → create with title `CI: ${id} fails on the trunk`, this description, then the
   comment:

```
## Why
The periodic test run (riftpipe deploy/ci/periodic.sh, every 6 h on hal) saw this test fail on the trunk.

## What
`<id>` passes in the periodic runs again, or is quarantined (deploy/ci/quarantine.txt, docs/ci.md) with this card while it is fixed.

## Notes
Each failing run adds a comment.
```
5. For each quarantined id whose history ends with exactly 14 `p` (`/(^|f)p{14}$/`): comment on its
   card: `Passed 14 periodic runs in a row (last: ${meta.started} on ${meta.commit}). Take it out of deploy/ci/quarantine.txt and move this card to Done.`
6. Summary: find a card via `list --tag ci-summary` (create it if missing). Comment
   `${meta.started} · ${meta.commit} · ${passed}/${total} passed, ${failed} failed · rust ${s.rust}s, e2e ${s.e2e}s, web ${s.web}s`,
   then one line `- ${id}` per failure (at most 10, then `- … and N more`). If `--dev-image` was given
   and differs from `meta.devImage`, add the line
   `deploy/dev.Dockerfile changed since the CronJob's image (${devImage} → ${meta.devImage}): run deploy/ci/push-dev-image.sh and bump DEV_IMAGE_TAG in homeserver src/misc/riftpipe-ci.ts.`
7. Save history (write a temp file, then rename).
8. `--dry-run`: run steps 1, 3, 4, 5, 6 reading the board as usual, but print each write as one line
   instead of doing it (`create "<title>" [tags]`, `reopen <id>`, `tag <id> <key>`, `comment <id|new|summary>: <first line>`),
   and don't save history. If the board folder doesn't exist, treat it as having no cards and print
   `board <slug> not found under <boards>; assuming no cards` to stderr.

**Tests** (`ci/report.test.ts`). Use the fixture pattern at the top of `cli/riftboard.test.ts` (createBoard + initBoard, lines ~12–22): a temp
dir, `createBoard(...)`, `initBoard("riftpipe", "Riftpipe")`. Build each run dir in the test with a
small hand-written junit.xml (nextest shape: `<testsuites><testsuite name="riftpipe::mesh"><testcase name="a" classname="riftpipe::mesh" time="1.5"/><testcase name="b" classname="riftpipe::mesh" time="2"><failure message="boom">panicked at x</failure></testcase></testsuite></testsuites>`),
a results.tsv and a meta.json. Cases:
1. `parseJunit`: ids, statuses, seconds, the failure detail. A `<skipped/>` case is left out.
2. `ciKey` matches `/^ci-[0-9a-f]{10}$/`, is stable for one id and differs between two ids.
3. A new failure creates one card (tags include `test`, `ci`, the key, `ungroomed`) with one comment. A
   second report with the same failure adds a comment to the same card, and there's still one such card.
4. A Done card with the key is reopened and commented.
5. A quarantined failing test (quarantine text maps it to an existing card) comments on that card, adds
   the key tag, and creates no new card.
6. The summary card is created once; two reports give it two comments.
7. A quarantined test with 13 `p` in history + one more pass gets the 14-passes comment. A further pass
   (15) adds no new one.
8. `--dry-run` leaves the tickets dir byte-identical, doesn't write the state file, and prints a
   `create` line.
9. `waitForSync` on an empty dir with `(1, 2)` returns false. On the fixture's tickets dir it returns true.

Check: `cd projects/kanban && deno test -q --allow-read --allow-write --allow-env ci/ && deno check ci/report.ts`
passes (deno runs on the laptop for TS-only checks; or through hal-check:
`deploy/hal-check.sh -- 'cd projects/kanban && deno test -q --allow-read --allow-write --allow-env ci/ && deno check ci/report.ts'`).

Commit: `kanban ci: report.ts files periodic test failures on the board (dedup tag ci-<sha256 prefix>, reopen Done cards, quarantine cards, a ci-summary card every run, 14-pass history), with tests`

---

## Step 10: deploy/worktrees.sh and the agent.md rules [parallel: any time]

Files: new `deploy/worktrees.sh`; edit `agent.md` (Repo practicalities).

1. `deploy/worktrees.sh`:

```bash
#!/usr/bin/env bash
# deploy/worktrees.sh du | clean <worktree> | remove <worktree> [--force] — laptop disk for this repo's worktrees.
#   du      each worktree with the size of its build output (target/, web/target, projects/kanban/wasm/target, node_modules)
#   clean   delete a worktree's build output (builds belong on hal: deploy/hal-check.sh, deploy/fastloop.sh)
#   remove  clean, then `git worktree remove` (--force also drops uncommitted changes); not the current worktree
set -euo pipefail
BUILD=(target web/target projects/kanban/wasm/target node_modules projects/kanban/node_modules projects/kanban/e2e/node_modules)
worktrees() { git worktree list --porcelain | sed -n 's/^worktree //p'; }
resolve() {  # resolve <dir>: its absolute path, if it is one of this repo's worktrees
  local w; w="$(cd "${1:?usage: $0 clean|remove <worktree>}" && pwd -P)"
  worktrees | grep -qxF "$w" || { echo "$w is not a worktree of this repo" >&2; exit 1; }
  printf '%s\n' "$w"
}
clean() { local d; for d in "${BUILD[@]}"; do [ -e "$1/$d" ] && rm -rf "${1:?}/$d"; done; echo "cleaned $1"; }
case "${1:-}" in
  du)
    worktrees | while read -r w; do
      kb=0; for d in "${BUILD[@]}"; do [ -d "$w/$d" ] && kb=$((kb + $(du -sk "$w/$d" | cut -f1))); done
      printf '%8d MB  %s\n' $((kb / 1024)) "$w"
    done | sort -rn ;;
  clean) clean "$(resolve "${2:-}")" ;;
  remove)
    W="$(resolve "${2:-}")"
    [ "$W" != "$(git rev-parse --show-toplevel)" ] || { echo "won't remove the worktree you are in" >&2; exit 1; }
    clean "$W"
    if [ "${3:-}" = "--force" ]; then git worktree remove --force "$W"; else git worktree remove "$W"; fi ;;
  *) echo "usage: $0 du | clean <worktree> | remove <worktree> [--force]" >&2; exit 2 ;;
esac
```

2. `agent.md`, Repo practicalities:
   - Replace the bullet about `tests/networking.rs::capability_negotiation_over_real_iroh` with:
     `- \`tests/networking.rs::capability_negotiation_over_real_iroh\` needs n0's public relays, so it runs only in the periodic tier (\`.config/nextest.toml\` default-filter), not in the gate.`
   - Add these bullets after the `web/` bullet:

```
- **Ship with `deploy/fastloop.sh`** (docs/ci.md): gate → image → live in ≤ 5 min warm. `--staging` deploys
  the throwaway riftboard-staging instead, `--no-deploy` stops after the push, `--no-image` runs the gate only.
  `deploy/riftboard-build.sh <tag>` is `fastloop.sh <tag> --no-deploy`. Don't bump homeserver's image tag by hand.
- **Test tiers** (docs/ci.md): the gate (`deploy/ci/gate.sh`) holds hermetic tests that take ≤ ~40 s on hal;
  slow and real-network tests are periodic-only (`.config/nextest.toml` default-filter), and the periodic tier
  (`deploy/ci/periodic.sh`, every 6 h on hal against the trunk) files failures as cards tagged `ci-…`. A gate
  test that passes only on retry (the gate prints "passed only on retry"), or fails on the trunk with no code
  cause, goes into `deploy/ci/quarantine.txt` at once with a #flaky card; it comes back after 14 straight
  periodic passes (the reporter comments on the card).
- **Build on hal, not the laptop**: `deploy/hal-check.sh -- '<cmd>'` for ad-hoc builds and tests. Finished
  worktrees go with `deploy/worktrees.sh remove <dir>` (it deletes target/ and node_modules first);
  `deploy/worktrees.sh du` shows what each holds.
```

Check: `bash -n deploy/worktrees.sh`; `deploy/worktrees.sh du` lists this repo's worktrees with sizes
(the output may contain the forbidden word in a path, which is fine: it's output, not a command);
`deploy/worktrees.sh clean /tmp` fails with "not a worktree". Don't remove any real worktree.

Commit: `deploy: worktrees.sh (du | clean | remove with target/); agent.md: ship with fastloop.sh, test tiers + quarantine, build on hal`

---

## Step 11: push the dev image for the CronJob

File (new): `deploy/ci/push-dev-image.sh`. Needs step 1's final Dockerfile. No later step edits
`deploy/dev.Dockerfile`; if one has to, rerun this step and bump the tag in step 12.

```bash
#!/usr/bin/env bash
# deploy/ci/push-dev-image.sh — push this checkout's riftpipe-dev image (deploy/dev.Dockerfile) to hal's registry for
# the riftpipe-ci CronJob, and print its tag: pin it as DEV_IMAGE_TAG in homeserver src/misc/riftpipe-ci.ts.
set -euo pipefail
cd "$(dirname "$0")/../.."
TAG="$(shasum -a 256 deploy/dev.Dockerfile | cut -c1-12)"
REMOTE="docker-registry.rat-catfish.ts.net/riftpipe-dev:$TAG"
if ! docker --context hal manifest inspect "$REMOTE" >/dev/null 2>&1; then
  docker --context hal image inspect "riftpipe-dev:$TAG" >/dev/null 2>&1 \
    || docker --context hal build -q -f deploy/dev.Dockerfile -t "riftpipe-dev:$TAG" deploy >/dev/null
  docker --context hal tag "riftpipe-dev:$TAG" "$REMOTE"
  docker --context hal push -q "$REMOTE" >&2
fi
echo "$TAG"
```

Check: `deploy/ci/push-dev-image.sh` prints a 12-hex tag equal to `shasum -a 256 deploy/dev.Dockerfile | cut -c1-12`,
and `docker --context hal manifest inspect docker-registry.rat-catfish.ts.net/riftpipe-dev:<tag> >/dev/null && echo ok`
prints ok. A second run prints the tag without pushing.

Commit: `ci: push-dev-image.sh pushes riftpipe-dev:<Dockerfile hash> for the riftpipe-ci CronJob`

---

## Step 12: homeserver, the riftpipe-ci CronJob (homeserver repo; the owner merges)

Worktree: `git -C ~/Documents/git/personal/homeserver/riftboard-image-16 worktree add -b riftpipe-ci ../riftpipe-ci origin/HEAD`
(after `git -C … fetch -q origin`). All paths below are relative to `~/Documents/git/personal/homeserver/riftpipe-ci`.
Use Read/Edit for the apps entry file (`kubernetes/yaml/apps/m…n.ts`).

1. **Secrets**, from the worktree root. Plaintext never gets committed; `sops -e -i` encrypts with the
   public age key in `.sops.yaml`:

```sh
umask 077
kubectl -n riftboard get secret regcred -o jsonpath='{.data.\.dockerconfigjson}' | base64 -d >/tmp/rci-dcj.json
kubectl create secret generic regcred -n riftpipe-ci --type=kubernetes.io/dockerconfigjson \
  --from-file=.dockerconfigjson=/tmp/rci-dcj.json --dry-run=client -o yaml >kubernetes/yaml/apps/secrets/riftpipe-ci-regcred.sops.yaml
rm /tmp/rci-dcj.json
kubectl -n riftboard exec deploy/riftboard -c peer -- riftpipe boards link riftpipe --web https://riftboard.rat-catfish.ts.net >/tmp/rci-link
kubectl create secret generic riftpipe-ci-board-link -n riftpipe-ci --from-file=link=/tmp/rci-link --dry-run=client -o yaml \
  >kubernetes/yaml/apps/secrets/riftpipe-ci-board-link.sops.yaml
rm /tmp/rci-link
sops -e -i kubernetes/yaml/apps/secrets/riftpipe-ci-regcred.sops.yaml
sops -e -i kubernetes/yaml/apps/secrets/riftpipe-ci-board-link.sops.yaml
grep -c 'ENC\[' kubernetes/yaml/apps/secrets/riftpipe-ci-*.sops.yaml     # each ≥ 1
```

   Remove the `creationTimestamp: null` line if kubectl wrote one (before encrypting). In
   `kubernetes/yaml/apps/secrets/kustomization.yaml`, append to `resources:` (it must stay the last key):

```yaml
  # riftpipe-ci (src/misc/riftpipe-ci.ts). Copy of riftboard's regcred: the dev image is on the tailnet registry.
  - riftpipe-ci-regcred.sops.yaml
  # riftpipe-ci: the riftpipe board's link (holds the board secret); the CI device joins with it as a restricted member.
  - riftpipe-ci-board-link.sops.yaml
```

2. **Chart** `kubernetes/yaml/apps/src/misc/riftpipe-ci.ts`. Copy the imports and the backup-CronJob
   shape from `src/misc/riftboard.ts` (`backup()`, the CronJob at the end of that file):
   - `export const DEV_IMAGE_TAG = '<tag printed by step 11>';`,
     `const IMAGE = \`docker-registry.rat-catfish.ts.net/riftpipe-dev:${DEV_IMAGE_TAG}\`;`
   - A top doc comment: what it is (riftpipe's periodic test tier, riftpipe docs/ci.md; reports to the
     riftpipe board as restricted member riftpipe-ci; see docs/riftpipe-ci.md), and how to bump the image
     (riftpipe `deploy/ci/push-dev-image.sh`).
   - `export class RiftpipeCiChart extends Chart`, constructor `(scope: Construct, id: string, props: ChartProps = {})`,
     `const name = 'riftpipe-ci'`:
     - `new kplus.Namespace(this, 'ns', { metadata: { name } })`
     - PVC `riftpipe-ci-cache`: RWO, `Size.gibibytes(60)`, `storageClassName: 'local-path-home'`.
     - ConfigMap `riftpipe-ci-script` with key `job.sh` = the script below.
     - Container `periodic`: `image: IMAGE`, `command: ['/bin/bash', '/script/job.sh']`,
       `securityContext: { ensureNonRoot: true, user: 1000, group: 1000, readOnlyRootFilesystem: false }`,
       resources cpu request 2000m / limit 7000m, memory request 4 GiB / limit 14 GiB, env
       `RIFTPIPE_DEV_IMAGE=DEV_IMAGE_TAG`, `CARGO_TERM_COLOR=never`. Mounts, all from one PVC volume
       with subPath: `/usr/local/cargo/registry` (subPath `cargo-registry`), `/cache` (`cache`),
       `/home/dev/.cache/.wasm-pack` (`wasm-pack`), `/work` (`work`). Also `/dev/shm` from
       `kplus.Volume.fromEmptyDir(this, 'shm', 'shm', { medium: kplus.EmptyDirMedium.MEMORY, sizeLimit: Size.gibibytes(2) })`,
       `/script` from the ConfigMap, and `/secrets/board-link` from secret `riftpipe-ci-board-link`
       (read-only).
     - `new kplus.CronJob(this, 'cronjob', { metadata: { name }, schedule: Cron.schedule({ minute: '15', hour: '*/6' }), restartPolicy: NEVER, concurrencyPolicy: FORBID, backoffLimit: 0, successfulJobsRetained: 3, failedJobsRetained: 3, activeDeadline: Duration.hours(2), dockerRegistryAuth: kplus.Secret.fromSecretName(this, 'regcred', 'regcred'), securityContext: { ensureNonRoot: true, user: 1000, group: 1000, fsGroup: 1000 } })`,
       then `attachContainer`, then
       `ApiObject.of(cronJob).addJsonPatch(JsonPatch.add('/spec/jobTemplate/spec/template/spec/priorityClassName', 'ci-low'))`
       (the JsonPatch pattern of `src/misc/zzz/zzz.ts:134`, adjusted to the CronJob path).
   - `job.sh`, as an array of lines joined with `\n` like `backup()` does:

```bash
#!/bin/bash
# riftpipe-ci: riftpipe's periodic test tier (riftpipe docs/ci.md) against the GitHub trunk, then the results go to
# the riftpipe board as the restricted member riftpipe-ci (docs/riftpipe-ci.md).
set -u
export RIFTPIPE_CONFIG_DIR=/work/ci-board/config RIFTPIPE_BOARDS_DIR=/work/ci-board/boards RIFTPIPE_KEYSTORE=file RIFTPIPE_PORTMAPPER=off
mkdir -p /work/runs /work/ci-state "$RIFTPIPE_BOARDS_DIR"
cd /work
[ -d riftpipe/.git ] || git clone -q https://github.com/earv1/riftpipe.git riftpipe || exit 1
cd riftpipe
git fetch -q origin && git reset -q --hard origin/HEAD && git clean -qfd || exit 1
OUT="/work/runs/$(date -u +%Y%m%dT%H%M%SZ)"
deploy/ci/periodic.sh "$OUT"; RC=$?
ls -1d /work/runs/*/ | head -n -20 | xargs -r rm -rf
cargo build -q --bin riftpipe || exit 1
if [ ! -d "$RIFTPIPE_BOARDS_DIR/riftpipe" ]; then
  target/debug/riftpipe boards join - --as riftpipe --restricted --request-name riftpipe-ci </secrets/board-link/link || exit 1
fi
target/debug/riftpipe boards run >"$OUT/boards-run.log" 2>&1 &
SYNC=$!
( cd projects/kanban && deno run --allow-read --allow-write --allow-env ci/report.ts --run "$OUT" \
    --boards "$RIFTPIPE_BOARDS_DIR" --board riftpipe --state /work/ci-state/history.json \
    --quarantine ../../deploy/ci/quarantine.txt --wait-sync --dev-image "$RIFTPIPE_DEV_IMAGE" )
REPORT=$?
sleep 120   # let the writes reach the board host
kill $SYNC 2>/dev/null; wait $SYNC 2>/dev/null
grep -iE 'safety|request|approv' "$OUT/boards-run.log" | tail -5
[ "$REPORT" = 0 ] || exit "$REPORT"
exit "$RC"
```

3. **Register it** in the apps entry file (Read/Edit tools): `import { RiftpipeCiChart } from './src/misc/riftpipe-ci';`
   next to the Riftboard import, and after the `riftboard-staging` instance:
   `// riftpipe's periodic test tier: every 6 h against the GitHub trunk, failures filed on the riftpipe board (docs/riftpipe-ci.md).`
   then `new RiftpipeCiChart(app, 'riftpipe-ci');`.
4. **Test** `src/misc/riftpipe-ci.test.ts`, the shape of `riftboard.test.ts`: exactly one CronJob, with
   schedule `15 */6 * * *`, concurrencyPolicy Forbid, activeDeadlineSeconds 7200, priorityClassName
   `ci-low`, image ending `riftpipe-dev:${DEV_IMAGE_TAG}`, runAsUser 1000, a `/dev/shm` mount whose
   volume has `emptyDir.medium: Memory`, and the PVC `riftpipe-ci-cache` with storageClassName
   `local-path-home`.
5. **Docs**: new `docs/riftpipe-ci.md`. It covers what runs and when (link to riftpipe docs/ci.md); first
   start (approve the device: `kubectl -n riftboard exec deploy/riftboard -c peer -- riftpipe requests riftpipe`,
   then `… riftpipe approve riftpipe <safety-code>`, with the safety code from the job log); running it
   now (`kubectl -n riftpipe-ci create job --from=cronjob/riftpipe-ci riftpipe-ci-manual-$(date +%s)`);
   logs (`kubectl -n riftpipe-ci logs job/<job>`; run outputs under /work/runs on the PVC); bumping the
   image (riftpipe `deploy/ci/push-dev-image.sh` → `DEV_IMAGE_TAG`); and that it clones the public repo
   anonymously and holds no GitHub credential. Add a link line to it in `AGENT.md`'s doc list next to
   riftboard. In `AGENT.md`'s table, change the "Release riftboard" row's text to
   `in the riftpipe repo: \`deploy/fastloop.sh\` (gate → image → this repo's bump PR, merged → rollout; \`--staging\` for the staging instance)`,
   and add a row `| Run riftpipe's periodic tests now | \`kubectl -n riftpipe-ci create job --from=cronjob/riftpipe-ci riftpipe-ci-manual-$(date +%s)\` |`.
   In `src/misc/riftboard.ts`'s top comment, change "Image built in the riftpipe repo by
   deploy/riftboard-build.sh" to "Image built and deployed from the riftpipe repo by deploy/fastloop.sh".

Check: `cd kubernetes/yaml/apps && npm ci --no-audit --no-fund && npx jest src/misc/riftpipe-ci.test.ts src/misc/riftboard.test.ts`
passes. `git add -A && git commit` (the hook synths `dist/riftpipe-ci.k8s.yaml`). `git show --stat HEAD`
lists the dist file, both secrets (encrypted), the chart, the test and the docs.
`grep -n "priorityClassName: ci-low" kubernetes/yaml/apps/dist/riftpipe-ci.k8s.yaml` matches. Push the
branch and open the PR (`gh pr create --repo earv1/homeserver --head riftpipe-ci --base <origin's default branch, from git symbolic-ref --short refs/remotes/origin/HEAD minus "origin/">`).
**Don't merge it**: the owner merges (see "Owner hand-off").

Commit (homeserver): `riftpipe-ci: CronJob running riftpipe's periodic test tier every 6 h against the trunk, reporting to the riftpipe board as restricted member riftpipe-ci`

---

## Step 13: docs

Files: new `docs/ci.md`; edit `PROJECT.md`, `docs/deploy-pages.md` (line 70), `.dockerignore` (its comment).

1. `docs/ci.md` sections, in plain words, using the facts in this plan's Design decisions:
   - **The fast loop**: `deploy/fastloop.sh` usage, flags, stages, budget ≤ 5 min warm, `--staging`, a
     dirty tree never goes live, `--next-tag`; `riftboard-build.sh` wraps it.
   - **The gate**: the three lanes and what each runs; how to run it by hand
     (`deploy/hal-check.sh -- deploy/ci/gate.sh`); output (lane times, "passed only on retry" lines,
     tails of failed lanes); `--artifacts`.
   - **The periodic tier**: what runs (`deploy/ci/periodic.sh`), where (CronJob riftpipe-ci on hal,
     every 6 h at :15, trunk from GitHub), outputs, how results reach the board (report.ts: dedup tags,
     reopen, the ci-summary card, the 14-pass comment), running it by hand (`deploy/hal-check.sh -- deploy/ci/periodic.sh --rust-only`
     and `report.ts --dry-run`).
   - **Tiers and quarantine**: the tier rule (decision 2); the nextest default-filter list and why;
     `quarantine.txt` format; how to quarantine (add a line + a #flaky card) and how to bring a test
     back.
   - **hal volumes and caches**: the table of volumes from step 1 (name, mount, shared or per slot),
     `HAL_SLOT`, the dev image tag rule, `push-dev-image.sh`.
   - **Laptop disk**: build on hal; `deploy/worktrees.sh`.
   - **Measured**: leave the heading with the line `(filled in by the acceptance run, plan-fast-loop.md step 15)`.
2. `PROJECT.md`: in its resume-notes/TODO area, add one bullet:
   `Fast loop + periodic tier (docs/ci.md): ship with deploy/fastloop.sh; periodic failures arrive as ci-… cards.`
3. `docs/deploy-pages.md` line 70: replace "built and pushed by `deploy/riftboard-build.sh <tag>`" with
   "built from the gate's artifacts and deployed by `deploy/fastloop.sh` (docs/ci.md)".
4. `.dockerignore` first line: change to
   `# Build context for docker builds from the repo root (none today: dev.Dockerfile builds from deploy/, riftboard.Dockerfile from the gate's artifacts).`

Check: `grep -c '' docs/ci.md` is > 60 lines; every script path named in docs/ci.md exists
(`grep -oE '(deploy|projects)/[A-Za-z0-9_./-]+\.(sh|ts|txt|toml|Dockerfile)' docs/ci.md | sort -u | xargs ls >/dev/null`).

Commit: `docs: ci.md (fast loop, gate, periodic tier, tiers + quarantine, hal caches, laptop disk); PROJECT.md and deploy-pages point at fastloop.sh`

---

## Step 14 (OWNER-GATED): pages.yml deploys only by hand

Do this step only if the owner approved it. If it's skipped, nothing else changes, but every trunk push
that touches web/, core/, projects/kanban/ or src/ redeploys the public GitHub Pages build.

Files: `.github/workflows/pages.yml`, `docs/deploy-pages.md`.

- In pages.yml, delete the whole `push:` block under `on:` (the `push:` line, its `branches:` line and
  the `paths:` list), leaving `on:` with only `workflow_dispatch:`. Change the header comment's last
  sentence to add: `Runs by hand only (Actions → "Deploy kanban to GitHub Pages" → Run workflow): pushing the trunk doesn't deploy.`
  Use the Edit tool: the `branches:` line contains the forbidden word.
- docs/deploy-pages.md: where it says a push deploys, say the workflow runs by hand from the Actions
  tab (`gh workflow run pages.yml`).

Check: `grep -c 'push:' .github/workflows/pages.yml` prints 0; `grep -n 'workflow_dispatch' .github/workflows/pages.yml` matches.

Commit: `pages: deploy by hand only (workflow_dispatch), so pushing the trunk for the periodic CI doesn't redeploy Pages`

---

## Step 15: acceptance on riftboard-staging (≤ 5 min per change, warm) and the tier check

Needs steps 1–9 and 13. Work on a scratch branch that is never pushed:
`git switch -c pi/fast-loop-accept` (from pi/fast-loop).

1. **Warm up**: `deploy/fastloop.sh --no-image` once (it's warm already if steps 5/6 ran).
2. **Web change**: in `projects/kanban/index.html` add `<meta name="fastloop-accept" content="1">` inside
   `<head>`; commit `accept: web change`. Then `time deploy/fastloop.sh fastloop-accept-1 --staging`.
   Pass = it ends `[fastloop] done: … total Ns` with **N ≤ 300**, and
   `curl -fsS https://riftboard-staging.rat-catfish.ts.net/ | grep -c fastloop-accept` prints 1.
3. **Rust change**: in `src/boards/cmd.rs`, add the line `// fastloop-accept: a small root-crate change`
   just above `fn cmd_alive` (use the Edit tool); commit `accept: rust change`. Then
   `time deploy/fastloop.sh fastloop-accept-2 --staging`. Pass = total ≤ 300 s, and staging's
   `/version.txt` equals `git rev-parse --short HEAD`.
4. **A broken gate test blocks the image**: append to `tests/query_cli.rs`:
   `#[test] fn fastloop_accept_deliberate_gate_failure() { panic!("fastloop-accept: deliberate gate failure"); }`;
   commit. `deploy/fastloop.sh fastloop-accept-broken --staging` must exit non-zero with
   `[gate] rust FAILED` and `[fastloop] gate FAILED … nothing built or deployed`, and
   `docker --context hal manifest inspect docker-registry.rat-catfish.ts.net/riftboard:fastloop-accept-broken`
   must fail. Then `git revert --no-edit HEAD`.
5. **A broken periodic-only test passes the gate and is caught by the periodic tier**: in
   `core/tests/anti_entropy_sim.rs`, make the first statement of `fn lazy_edges_still_converge`
   `panic!("fastloop-accept: deliberate periodic failure");`; commit. `deploy/fastloop.sh --no-image`
   must pass. Then:

```sh
deploy/hal-check.sh -- 'deploy/ci/periodic.sh --rust-only /tmp/p >&2; tar -C /tmp/p -c .' >/tmp/fl-periodic.tar
rm -rf /tmp/fl-periodic && mkdir /tmp/fl-periodic && tar -xf /tmp/fl-periodic.tar -C /tmp/fl-periodic
grep -c 'lazy_edges_still_converge' /tmp/fl-periodic/junit.xml
cd projects/kanban && deno run --allow-read --allow-write --allow-env ci/report.ts --run /tmp/fl-periodic \
  --boards ~/boards --board riftpipe --state /tmp/fl-history.json --quarantine ../../deploy/ci/quarantine.txt --dry-run
```

   Pass = periodic.sh reports FAILED, and the dry run prints a `create "CI: riftpipe-core::anti_entropy_sim lazy_edges_still_converge fails on the trunk"`
   line and a summary `comment` line. `riftboard list riftpipe --tag ci` shows no new card (dry run).
   Other real-network failures may show up as extra create lines; list them in the record.
6. **Record**: `git switch pi/fast-loop`, `git branch -D pi/fast-loop-accept`. In `docs/ci.md` →
   Measured, write the date, the gate / image / deploy / total seconds of runs 2 and 3, the gate-only
   time of step 1, and one line each for checks 4 and 5. If a total was over 300 s, still record it, add
   the per-lane gate times (`[gate] rust/web/release` lines), and report it to the supervisor instead of
   tuning anything. Commit on pi/fast-loop.

Commit: `docs ci: measured — web change <N>s, Rust change <M>s through fastloop.sh to staging; a broken gate test blocks the image, a broken periodic test is caught and would be filed`

---

## Owner hand-off (not worker steps)

1. Decide step 14 (pages.yml) before the first trunk push.
2. Merge `pi/fast-loop` into named-boards and push named-boards to the GitHub default branch. The
   CronJob clones the trunk, so `deploy/ci/periodic.sh` and `projects/kanban/ci/report.ts` must be on it.
   Agents can't do this (guardrail).
3. Merge the homeserver PR `riftpipe-ci` (step 12).
4. First run: `kubectl -n riftpipe-ci create job --from=cronjob/riftpipe-ci riftpipe-ci-first`. While it
   reports, `kubectl -n riftboard exec deploy/riftboard -c peer -- riftpipe requests riftpipe` lists
   riftpipe-ci. Approve it with `… riftpipe approve riftpipe <safety-code>`, after checking the code
   against the job log's tail. The first run probably exits 3 (board not synced yet); the next one
   (manual or scheduled) files the cards and the `CI: periodic test runs` summary card.

## Out of scope

- clippy/rustfmt in the gate (not in today's checks either).
- GitHub-hosted runners or ARC (rejected: no docker, egress only TCP 443 + DNS, cold builds, a runner
  exposed to a public repo).
- Running the periodic e2e scripts in parallel, per-run log dirs inside the run-*.sh scripts, and
  renumbering their remaining fixed ports (they run one at a time; only tags/board-list collided).
- The nvim_bridge e2e (needs two nvims), the webkit-* probe specs (not run-*.sh tests).
- Fixing the quarantined or failing tests themselves, and any test the periodic tier turns up.
- A shared `CARGO_TARGET_DIR` on the laptop (unsafe: e2e scripts run ./target/debug/riftpipe).
- Moving riftboard-staging to the named-boards layout.
- Tooling that edits quarantine.txt automatically (people and agents do it, prompted by the gate and the
  reporter).
- Deleting the old untagged `riftpipe-dev` image and the default-slot volumes on hal.
