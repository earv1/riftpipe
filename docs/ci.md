# CI: the fast loop, the gate, and the periodic tier

> **Maintainer CI.** This page describes the maintainer's own CI on a private home server (hal, nas-worker).
> Contributors don't need any of it: see [CONTRIBUTING.md](../CONTRIBUTING.md); GitHub Actions
> (`.github/workflows/ci.yml`) runs the same hermetic test set on every pull request. Private hostnames come from
> `~/.config/riftpipe/maintainer.env` (`deploy/README.md`) and are written `<tailnet>` here.

Everything here builds and tests on **hal** (`deploy/hal-check.sh`), never on the laptop — the
laptop only sends a tar of the checkout over Docker's remote context and waits.

## The fast loop

`deploy/fastloop.sh` is the one command that takes a committed change to the live riftboard:

```
deploy/fastloop.sh [<tag>] [--staging] [--no-deploy] [--no-image]
deploy/fastloop.sh --next-tag            # print the default tag and exit
```

Stages, in order, each printed with its own elapsed time:

1. **Clean-tree check.** A dirty working tree is refused (`ALLOW_DIRTY=1` builds anyway, tagged
   `<commit>-dirty`); a dirty build can never go live — only `--staging` or `--no-deploy` accept it.
2. **Gate** — `deploy/ci/gate.sh` through hal-check (normal tier: on nas-worker when its slot is free,
   else hal), under `HAL_SLOT=fastloop` so it gets its own source and target volumes on each daemon and
   never queues behind another worktree's `hal-check` runs. A passing gate hands back the exact binary and
   bundle it just tested (`--artifacts`).
3. **Image** — `deploy/riftboard.Dockerfile` built `FROM` those artifacts (no second compile, no
   cache-mount staleness) and pushed as `riftboard:<tag>`. The default tag is the highest all-digit
   tag already in the registry, plus one; pushing over an existing tag needs `FORCE=1`.
4. **Deploy** — `deploy/riftboard-deploy.sh`: a homeserver image-bump PR, merged, a Flux reconcile, a
   rollout, and a wait until `/version.txt` on the running instance matches the commit. `--staging`
   points this at the throwaway `riftboard-staging` instance instead of the live board.

`--no-image` stops after the gate (and implies `--no-deploy`); `--no-deploy` stops after the image is
pushed. `deploy/riftboard-build.sh <tag>` is `fastloop.sh <tag> --no-deploy`.

**Budget:** ≤ 5 min warm, end to end, for a one-file change. See **Measured** below for the numbers
from the acceptance run.

## The gate

`deploy/ci/gate.sh` is what `fastloop.sh` runs on every change. By hand:

```
deploy/hal-check.sh -- deploy/ci/gate.sh
deploy/hal-check.sh -- 'deploy/ci/gate.sh --artifacts' | tar -tvf -   # also lists the artifact tar
```

Four lanes, each logging to `$GATE_LOGS/<lane>.log` (default `/tmp/gate`), with start/end times in
`$GATE_LOGS/timeline`. rust, web and release run in parallel; smoke starts once web has passed and release and
rust are done, so the browsers share the container's CPUs with neither the release compile nor the rust lane's
test run (both timed specs out on their first try; see "Smoke first tries" under **Measured**):

- **rust** — `cargo nextest run --workspace --profile gate` (1 retry, 4 threads), minus
  `deploy/ci/quarantine.txt`, under `deploy/ci/hermetic-net.sh` (below); it compiles first (`--no-run`,
  marked `rust-built` in the timeline).
- **web** — the kanban wasm crate (`wasm-pack build --no-opt`, then `deploy/ci/wasm-opt-cached.sh`,
  cached by the raw wasm's sha256), the vite bundle, `deno test`/`deno check`.
- **release** — the release binary (`cargo build --release --bin riftpipe`, its own target dir
  `/cache/target-release` so it never blocks on the debug target dir's cargo lock) and
  `cargo check` of `web/` for `wasm32-unknown-unknown`.
- **smoke** — the smoke e2e specs in `projects/kanban/e2e/smoke.txt` (`run-suite.sh smoke`) against one
  `vite preview` of the web lane's bundle, 6 in parallel, each retried once on failure, under
  `deploy/ci/hermetic-net.sh` with the release binary's pkarr relay.

Measurement knobs: `GATE_SMOKE_AFTER=release|rust-built|rust` (what smoke waits for besides web; default `rust`,
and always at least `release`: the smoke lane's pkarr relay is the release binary), `GATE_NICE=1` (the cargo
compiles under `nice -n 10`), `SMOKE_JOBS` (spec parallelism, default 6).

Network knobs: `GATE_NETLOG=1` (`deploy/hal-check.sh -- 'GATE_NETLOG=1 deploy/ci/gate.sh'`) samples the gate
container's off-machine TCP connections every 0.5 s for the whole run (`deploy/ci/netlog.py`) and prints them at
the end, one line per remote address with its connection count, then a total. `HAL_NETWORK=none
deploy/hal-check.sh …` runs the container with no network but loopback.

The gate's container gets at most **4 CPUs**, not hal's 8: hal-check's containers run inside the in-cluster
docker pod (namespace `docker`), which has `limits.cpu: 4` (cgroup `cpu.max` 400000/100000; `nproc` still says 8)
and `requests.cpu: 100m`, so when hal is busy the gate gets a small share of even those. Those 4 CPUs are shared
by **every** hal-check container running at once, which is the per-build cap for hal-checks in hal's build queue
(homeserver `docs/build-queue.md` → Slots). `docker run --cpus` doesn't cap anything there: the daemon is rootless
dind without cgroups (`docker info`: `Cgroup Driver: none`), so it records the limit and enforces none.

Output: each lane's `ok`/`FAILED` and seconds, the tail of any failed lane's log, a line for every
e2e spec or rust test that failed then passed on retry (`passed only on retry, quarantine it`) — for an e2e spec
followed by its first try's exit code and seconds and the first lines of its first-try log that aren't a passed
step (the logs themselves go with the hal-check container) — and
`[gate] PASSED|FAILED in <N>s`. `--artifacts` makes a passing gate write a tar to stdout — the release
binary, `deploy/riftboard-layout.sh`, and the bundle the smoke specs just tested — so the runtime
image is built from exactly what the gate ran, with no second compile.

### Hermetic network

The gate makes no connection to n0's relays or DNS (riftpipe tk_336cdce2). `deploy/ci/hermetic-net.sh
<riftpipe binary> <command…>` starts `iroh-relay --dev` (plain HTTP on 127.0.0.1, a free port, no metrics, no
QUIC address discovery; the binary is in the dev image) and `<riftpipe binary> pkarr-relay`. It exports their URLs
as `RIFTPIPE_IROH_RELAY` and `RIFTPIPE_IROH_PKARR`, runs the command, and stops both servers.

- Native endpoints (`net::transport::IrohNet`) then use that relay only, and publish and resolve EndpointIds
  at that pkarr relay instead of n0's DNS. Every test in the process and every `riftpipe` it spawns inherits
  this. A relay set without a pkarr relay turns EndpointId lookup off, rather than falling back to n0.
- The rust lane runs nextest under it with `target/debug/riftpipe`.
- The smoke lane runs `run-suite.sh smoke` under it with the release binary. Each spec launches Chromium with
  `launchBrowser()` (`projects/kanban/e2e/boards.mjs`). Its contexts get the two URLs through an init script
  (`globalThis.riftpipeIrohNet`, which the app's `connectPeer` passes to the wasm's `setIrohNet`). Every
  request or WebSocket to a host other than 127.0.0.1/localhost is aborted and logged as
  `[hermetic] blocked <url>` in the spec's log.
- By hand, run networking tests, and above all any loop that repeats them, the same way:
  `deploy/hal-check.sh -- 'cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test mesh'`.
- Still on n0: the periodic tier (the real-network nextest tests, the `run-*.sh` e2e scripts,
  `web/test-headless.sh`).

To check it, use the network knobs above. `GATE_NETLOG=1` lists the off-machine connections of one gate;
`HAL_NETWORK=none` runs a gate with no network at all.

## The build queue

Every heavy `docker --context hal` run queues instead of competing unbounded for hal's CPU: hal-check.sh
takes a `buildq` lease (homeserver `docs/build-queue.md`) before its first `docker --context hal` command,
**riftpipe is a low-priority project** (owner, 2026-12-14), so its runs wait behind the owner's other projects:
hal-check is **low** tier by default (and the periodic CronJob is low); the deploy gate (`fastloop.sh`) and a
live-regression fix someone is waiting on (`BUILDQ_TIER=normal deploy/hal-check.sh …`) are **normal**; riftpipe
never uses **high**. Lean builds (*Lean builds* under **Measured**) keep the low tier's waits short. An A/B rerun
that wants a quiet hal uses `BUILDQ_TIER=idle` (spare slots only, 15 min lease). Light commands (`deno`, `cargo fmt`, the kanban `deno` task) skip the queue entirely, and `BUILDQ=0`
bypasses it for anything. A lease lasts at most 1 h (900 s for idle); the command is killed if it runs over.
`buildq status` shows the queue and flags anything stuck.

**Image builds** take their own lease: `deploy/riftboard-image.sh` (fastloop's image stage, kind
`riftboard-image`, normal tier from fastloop) and `deploy/ci/push-dev-image.sh` (kind `push-dev-image`, low tier)
run `buildq run --target auto` through `deploy/image-node.sh`. They build on nas-worker when its slot and daemon
are free and on hal otherwise. The docker context comes from the lease's `BUILDQ_NODE`, so the lease and the
daemon always agree. On nas-worker they push to the registry's in-cluster name
`docker-registry.docker-registry.svc.cluster.local:5000`, because the VM has no tailnet. That is the same
registry storage, so the tag can be pulled as `docker-registry.<tailnet>/...` (homeserver
`docs/build-queue.md` → Pushing from nas-worker, which also has the one-time Mac credential step).
`HAL_TARGET=hal|nas` pins them, and without a `nas` docker context they stay on hal. `deploy/ci/test-image-routing.sh`
checks the routing without a lease.

`HAL_TARGET=hal|nas|auto` (homeserver `docs/build-queue.md` → nas-worker's hal-check slot) picks which
daemon runs the command: `hal`, or `nas` (nas-worker's own dind, reached through the Mac's `nas` docker
context). Default by tier: **normal** (the deploy gate) and **high** use `auto` (nas when `build-nas` has a free
slot, nobody's waiting, nas-worker is Ready and `docker-nas` is up; otherwise hal, without waiting for nas);
**low**/**idle** default to `nas`. High was pinned to hal until 2026-12-14; a warm gate now takes about half
as long on nas as on the loaded hal (below). `HAL_TARGET=hal` forces hal regardless of tier (also the fallback with
no `nas` context on the machine running hal-check.sh). Slots (the `HAL_SLOT` volumes below) are per daemon,
so a slot's first run on nas-worker builds from cold. On the 14 GiB VM, hal-check uses the usual
parallelism inside the 8 GiB NAS dind. It passes `CARGO_BUILD_JOBS`, `NEXTEST_TEST_THREADS`, and
`SMOKE_JOBS` to that daemon's container only if set by the caller.

**Browser, gate and periodic runs go to nas under `auto` too** (tk_4c4c9788). From 2026-12-10 to 2026-12-14
`auto` kept them on hal (tk_4e7b17b4): the kernel on nas-worker OOM-killed `wasm-bindgen-test-runner` and
`dockerd` together when the shared dind cgroup was 4 GiB. Since homeserver #376 the NAS dind is 8 GiB, and the
headless WASM tests, the gate and the periodic script run there; the numbers are under *NAS browser and gate
runs, 2026-12-14* below. `auto` doesn't wait for nas: buildq moves an `auto` lease that nas doesn't admit
within 15 s to hal, and if nas-worker admits it but doesn't start it within 120 s (buildq exit 69),
hal-check reruns the command on hal; with an explicit `HAL_TARGET=nas` both waits stand. `deploy/ci/test-hal-check-routing.sh` covers
the routing.

## The periodic tier

`deploy/ci/periodic.sh` runs *everything*: the gate's tests plus the slow anti-entropy sims, the
real-network and DNS-dependent tests, `#[ignore]`d tests (except `nvim_bridge_e2e`, which needs two
nvims and is excluded everywhere), and the quarantined tests — with no retries, so a flake shows.

It runs as the CronJob `riftpipe-ci` in namespace `riftpipe-ci` on nas-worker (homeserver chart
`src/misc/riftpipe-ci.ts`), schedule `15 3 * * *` (daily), against the GitHub trunk, in the
`riftpipe-dev` image pushed by `deploy/ci/push-dev-image.sh`. It writes `junit.xml` (nextest),
`results.tsv` (everything else: `e2e <name>`, `web headless`, `rust build`/`e2e build` for a build
that failed), per-test logs, and `meta.json` to its out dir (default `/tmp/periodic`).

By hand:

```
deploy/hal-check.sh -- deploy/ci/periodic.sh --rust-only    # or --e2e-only; default runs both
```

The periodic tier **only records results**; it writes to no board. The CronJob keeps the last 20 runs on
its PVC (`riftpipe-ci-cache-nas`, `work/runs/<UTC stamp>/`), and `deploy/ci/periodic-status.sh` reads them
over kubectl (a short-lived busybox pod that tolerates the NAS CI taint and mounts the PVC read-only;
the PV pins it to the right node). Set `PERIODIC_PVC` to read a different claim.

```
deploy/ci/periodic-status.sh             # latest run + quarantine streaks
deploy/ci/periodic-status.sh --runs 10   # also one line per run for the last 10
deploy/ci/periodic-status.sh --json      # the same as JSON
```

It prints the latest finished run (date, commit, PASSED/FAILED, stage seconds, and each failing test —
nextest binary + test name, or the `results.tsv` id such as `e2e <script>` — with the tail of its
output), any newer run that is still running or was killed before writing `meta.json` (with its failures
so far), and each `quarantine.txt` entry's streak of straight periodic passes, `READY` at 14. The streak
counts only runs that started after the commit that added the entry (`git log -S` on `quarantine.txt`, printed
as `quarantined <time>`; an uncommitted entry counts none): a periodic pass from before the quarantine was
already there when the test was quarantined, so it isn't evidence (tk_ff5f47ea). A run with
no result for a test (killed before reaching it) neither extends nor breaks its streak. `--from <dir>`
reads `<UTC stamp>/` run dirs from a local directory instead; for a run by hand:

```
d=/tmp/runs/$(date -u +%Y%m%dT%H%M%SZ); mkdir -p "$d"
deploy/hal-check.sh -- 'deploy/ci/periodic.sh --rust-only /tmp/p >&2; tar -C /tmp/p -c .' | tar -xf - -C "$d"
deploy/ci/periodic-status.sh --from /tmp/runs
```

**Agents act on it**: run `periodic-status.sh` before starting riftpipe work and before any release. A
failing periodic test with no card gets a full ticket, written by the agent: what failed, the failure
output, the commit, the agent's diagnosis, tagged `test` and/or `flaky` as fits.

## Tiers and quarantine

A **gate** test is hermetic, takes ≤ ~40 s on hal, and hasn't failed in the last 14 periodic runs. A
gate test that passes only on retry, or fails on the trunk with no code cause, goes into quarantine
at once with a `#flaky` card. It comes back — line deleted, card Done — after 14 straight periodic
passes, which `deploy/ci/periodic-status.sh` marks `READY`.

**Periodic-only** (the nextest `default-filter` in `.config/nextest.toml`):

- the 10 slow `riftpipe-core::anti_entropy_sim` tests (`hellos_during_sustained_activity_are_bounded`,
  `control_without_anti_entropy_tail_loss_persists`, `lazy_edges_still_converge`,
  `lazy_isolated_peer_converges`, `lossy_burst_converges_within_k_rounds`,
  `lossy_delete_recreate_delete_ends_deleted`, `lossy_deletes_converge_and_go_silent`,
  `lossy_edits_overtaken_by_their_delete_end_deleted`, `wal_catch_up_larger_than_the_queue_converges`,
  `shedding_queues_still_converge`) — the other 8 sim tests are quick and stay in the gate;
- the real-network tests `riftpipe::networking capability_negotiation_over_real_iroh` (needs n0's
  public relays) and `riftpipe::mesh mesh_host_restart_resyncs_gap_edits_with_n0_discovery` (needs n0
  DNS);
- `#[ignore]`d tests (`dht_real`, `rendezvous_real`, `boards_cli run_syncs_every_board`), run in the
  periodic tier with `--run-ignored all`. The one exception is `riftpipe::nvim_bridge
  nvim_bridge_e2e`, excluded everywhere (it needs two nvims).
- the periodic tier also runs every e2e `run-*.sh` script, over n0's public relays (board-isolation,
  board-list, card-links and card-images included), which is the real-network coverage the hermetic smoke
  lane gives up. A `run-*.sh` that is a harness or tool, not a test (`run-repeat.sh`, `run-under-load.sh`,
  `run-shot-card-modal.sh`, `run-suite.sh`), says so with a `# e2e-harness: <what it is>` line at the top,
  and `run-suite.sh periodic` skips it. Give a new harness that line: one without it runs with no
  arguments, and if it fails on its usage line, the suite's FAIL line (and the end of its log) says so.

`deploy/ci/quarantine.txt` holds the currently quarantined tests: whitespace-separated kind
(`rust`|`e2e`), nextest binary id (rust) or `-` (e2e), test name or e2e spec, card id.
`deploy/ci/quarantine.sh rust-filter` prints a nextest filterset excluding them (the gate adds it with
`-E`); `deploy/ci/quarantine.sh e2e-list` prints the quarantined spec names, one per line
(`projects/kanban/e2e/run-suite.sh smoke` skips them).

**To quarantine a test:** add a line to `quarantine.txt` and file (or point at) a `#flaky` card. **To
bring one back:** once `deploy/ci/periodic-status.sh` shows it `READY` (14 straight periodic passes from
runs that started after its quarantine commit), delete its line and move the card to Done.
`deploy/ci/test-periodic-status.sh` covers the streak.

## hal volumes and caches

`deploy/hal-check.sh [<dir>] -- <command>` runs a command for a local checkout on hal, in the
`riftpipe-dev` container, streamed in as a tar (no `target/`, `node_modules/`, `pkg/`, `dist/`,
`.git`) and rsynced into a source volume. The image is tagged
`riftpipe-dev:<first 12 hex of sha256(deploy/dev.Dockerfile)>`, built here when hal lacks it — so
editing the Dockerfile makes a new image instead of replacing the one other checkouts are using.

`HAL_SLOT=<name>` gives a run its own source and target volumes, so (for example) `fastloop.sh`
(`HAL_SLOT=fastloop`) never waits behind other workers on the default slot. Runs on one slot take a
flock on `/src` (needed because cargo's "fresh" check compares source mtimes) and `hal-check.sh`
prints how long a run waited for it.

The same set of volumes (`riftpipe-src<slot>`, the target volumes, the shared caches) exists separately on
nas-worker's dind when `HAL_TARGET`/`BUILDQ_NODE` route a run there (homeserver docs/nas-worker.md): the two
daemons share no volumes, so a slot's first run on nas-worker always builds from cold.

| volume | mounted at | shared across slots? |
| --- | --- | --- |
| `riftpipe-src<slot>` | `/src` | no (per slot) |
| `riftpipe-target-root<slot>` | `/src/target` | no |
| `riftpipe-target-web<slot>` | `/src/web/target` | no |
| `riftpipe-target-kwasm<slot>` | `/src/projects/kanban/wasm/target` | no |
| `riftpipe-target-release<slot>` | `/cache/target-release` | no |
| `riftpipe-cargo-registry` | `/usr/local/cargo/registry` | yes |
| `riftpipe-deno` | `/cache/deno` | yes |
| `riftpipe-wasm-pack` | `/home/dev/.cache/.wasm-pack` | yes |
| `riftpipe-wasm-opt` | `/cache/wasm-opt` | yes |

Every run gets `--shm-size=2g` (Chromium crashes in Docker's default 64 MB).

### Merged branches' slot volumes

A slot's volumes can take tens of GB each, and stale ones once filled hal's `/home` (unseen tk_59b21b36). So
`hal-check.sh` creates a `HAL_SLOT` run's five volumes with two labels: `riftpipe.hal-check.slot=<slot>` and
`riftpipe.hal-check.branch=<the checkout's branch>`. Docker fixes labels when it creates a volume, so every run on
the slot then records use inside the volumes, under the `/src` flock (`deploy/hal-check-mark.sh`). It writes
`.hal-check-used` (epoch seconds) into each of the five volumes and adds its branch to the source volume's
`.hal-check-branches`. The default slot gets neither labels nor marks.

`deploy/hal-volumes.sh cleanup-merged <branch>` removes that branch's labelled volumes, on hal and on nas-worker
(if this machine has the `nas` context), only when all of these hold:

- gh shows a merged PR from the branch;
- every one of the slot's five volumes is dangling (no container, running or stopped, references it);
- `.hal-check-branches` lists no other branch, and the slot isn't `fastloop` (every branch uses it);
- the slot's last use came before the merge.

Removal is `docker volume rm` without `-f`: targets first, the source last. Unlabelled volumes are never
touched: the default slot, the shared caches, and slots from before the labels. Homeserver's age-based prune
handles those. `deploy/worktrees.sh remove` runs it for the worktree's branch. **After a merge, or a batch of
them**, run `deploy/hal-volumes.sh cleanup-merged --all`: it checks every branch named by a label on either daemon.
`deploy/ci/test-hal-volumes.sh` tests the labels, marks and cleanup against a mock Docker.

The CronJob doesn't build the dev image itself — `deploy/ci/push-dev-image.sh` pushes this checkout's
`riftpipe-dev:<Dockerfile hash>` to hal's registry, building on hal or nas-worker (see The build queue); pin that tag as `DEV_IMAGE_TAG` in homeserver
`src/misc/riftpipe-ci.ts` after bumping `deploy/dev.Dockerfile`.

## Laptop disk

Nothing compiles on the laptop: everything above runs through `deploy/hal-check.sh` or
`deploy/fastloop.sh` on hal. What still piles up locally is finished worktrees' build output.
`deploy/worktrees.sh du` lists every worktree of this repo with the size of its `target/`,
`web/target`, `projects/kanban/wasm/target` and `node_modules`; `deploy/worktrees.sh clean <dir>`
deletes just that; `deploy/worktrees.sh remove <dir>` cleans then `git worktree remove`s it
(`--force` also drops uncommitted changes; it refuses the worktree you're standing in). If the worktree's branch
has merged, `remove` also deletes that branch's slot volumes (`deploy/hal-volumes.sh`, above).

## Measured

Numbers from building out the gate and periodic tier (steps 1–12). The `fastloop.sh`-to-staging
acceptance numbers (maintainer/plans/plan-fast-loop.md step 15) are appended below once that run has happened.

- **Warm gate** (`deploy/hal-check.sh -- deploy/ci/gate.sh`, second run on a warm `fastloop` slot):
  70–72 s total — `rust` ~70 s, `web` (wasm/bundle/deno/smoke e2e) ~62 s, `release` ~1 s (nothing
  changed).
- **Cold gate** (cold release target dir and cold wasm-opt cache): ~13 min. One lane failure seen
  cold: the `board-list` smoke spec timed out (even on its retry) while all three lanes saturated
  hal's 8 CPUs at once during the cold release/wasm-pack compiles — a load effect, not a code bug.
- **Periodic, rust** (`deploy/ci/periodic.sh --rust-only`): 741 tests in 324 s.
- **Periodic, e2e + web headless** (`deploy/ci/periodic.sh --e2e-only`, 37 e2e scripts one at a time
  plus the headless wasm suite): ~14 min.
- **Step 7 finding:** `history.mjs` was flaky once during the periodic e2e conversion — a single
  failure that didn't reproduce, not chased further (the periodic tier exists to catch and report
  exactly this kind of thing; quarantine it if it recurs).

### Acceptance run, 2026-12-06 (maintainer/plans/plan-fast-loop.md step 15, scratch branch `pi/fast-loop-accept`, staging)

- **Warm-up** (`deploy/fastloop.sh --no-image`): gate-only, 94 s total.
- **Web change** (`<meta name="fastloop-accept">` in `projects/kanban/index.html`,
  `fastloop.sh fastloop-accept-1 --staging`): gate 74 s, image 11 s, deploy 85 s, **total 170 s**.
  `riftboard-staging`'s page served the new meta tag.
- **Rust change** (one comment line above `cmd_alive` in `src/boards/cmd.rs`,
  `fastloop.sh fastloop-accept-2 --staging`): gate 77 s, image 12 s, deploy 86 s, **total 175 s**.
  `riftboard-staging`'s `/version.txt` matched the commit. (First attempt on this change failed the
  web lane's smoke e2e — `board-isolation` and `card-links` timed out even on retry — while the
  heavier rust/release recompile the comment triggered left less CPU for the browser lane, the same
  hal-saturation effect the cold-gate run below hits harder; an unmodified retry passed clean at the
  numbers above.)

### Image stage on nas-worker, 2026-12-14 (homeserver tk_5bdbd382)

- `HAL_TARGET=nas deploy/riftboard-image.sh` with riftboard:30's artifacts held the nas slot for 20 s (build +
  push over the LAN to the in-cluster registry name), against 11–12 s on hal above. Peak dind working set was
  2.8 GiB of 8 GiB, with no OOM. The tag pulled under the tailnet name.
- **Broken gate test** (`tests/query_cli.rs::fastloop_accept_deliberate_gate_failure`, a bare
  `panic!`): `fastloop.sh fastloop-accept-broken --staging` printed `[gate] rust FAILED` and
  `[fastloop] gate FAILED after 73s: nothing built or deployed`; the tag was never pushed
  (`docker manifest inspect riftboard:fastloop-accept-broken` failed). Reverted immediately after.
- **Broken periodic-only test** (`core/tests/anti_entropy_sim.rs::lazy_edges_still_converge`, a bare
  `panic!` as its first statement): `fastloop.sh --no-image` still passed the gate clean (82 s) — the
  test is periodic-only, so the gate never runs it. `deploy/ci/periodic.sh --rust-only` then failed
  (741 tests, 740 passed; rust 299 s) with that test's failure in `junit.xml` (the board reporter of the
  time, since removed, printed the card it would have filed). Both deliberate-failure commits lived only
  on the scratch branch, which was never merged into `pi/fast-loop`.

### Gate serialization, 2026-12-06 (branch `pi/gate-serialize`; smoke moved out of the web lane)

Through `HAL_SLOT=fastloop deploy/hal-check.sh -- deploy/ci/gate.sh`. The Rust change was a scratch
`const GATE_SCRATCH: u32 = N` in `src/boards/cmd.rs`, its value bumped before each run so the release build
recompiled the riftpipe crate (a bare touch doesn't: hal-check's rsync compares checksums).

- **Quiet-ish hal (node load not recorded):** new gate, warm: 98 s (rust 98, web 14, release 1, smoke 68 from
  +14 s), all specs passed first time. New gate, Rust change: 150 s and 149 s (release 114/106, rust 120/113,
  smoke 36/43 from +114/+106 s), all specs passed first time.
- **hal at 99–102 % node CPU** (frigate ~2 cores, ARC runners, a periodic run, another worker's hal-check
  containers): every run took 5–15× longer and both gates flaked, so these numbers are noise. Old gate, warm:
  480 s, 7 specs only on retry. New gate, warm: 569 s, 10 specs only on retry. Old gate, Rust change: ~510 s,
  FAILED (crud-smoke failed its retry, 10 specs only on retry). New gate, Rust change: 1097 s gate time, FAILED
  (crud-smoke failed its retry, 2 specs only on retry).

The fair old-vs-new A/B is to be rerun once heavy hal runs no longer overlap (`BUILDQ_TIER=idle`, the build queue's idle tier — see "The build queue" above).

### Smoke first tries, 2026-12-09 (card tk_e7d27001; smoke now waits for the rust lane)

fastloop image 17 (1790b4f, the card archive, `GATE_NICE=1`) passed in 564 s with 12 of 13 smoke specs passing only
on retry (smoke 494 s); fastloop c8036b2 had 9 of 14. Every run below was hal-check `HAL_SLOT=smoke` under
`nice -n 19`, `CARGO_BUILD_JOBS=2`, with node load averages of 18–50 on hal's 8 CPUs.

- **smoke lane alone** (`run-suite.sh smoke`): 1790b4f 13/13 first try in 42 s (specs 9–31 s); bc66420 (before the
  archive) on a busier hal 11/12 first try (specs 35–96 s; card-images failed step 6, its own race: tk_ad6d9c40).
- **smoke lane pinned to one CPU** (`taskset -c 0`, 6 specs at once), standing in for the starved gate: 1790b4f 5 of
  13 only on retry, bc66420 2 of 12, the same failures on both, all on fixed waits: crud-smoke `card not marked
  done` (`wait(600)` after the drag), card-links step 7 and board-list step 5 (20 s `waitForFunction`), tags (8 s),
  card-images step 1 (20 s first load). The failed first tries took 19–114 s; the retries, one at a time, 12–54 s. So it was
  load, not the archive change.
- **old gate** (smoke after release, `GATE_NICE=1`, 1790b4f): PASSED in 164 s, 13/13 first try, but smoke (from +50 s)
  overlapped the rust lane's test run (to +159 s) and its first wave ran 51–78 s against 9–14 s alone — the margin
  that a busier hal (fastloop 17) used up. `GATE_NICE` makes no difference here: it nices only the compiles, which
  were done before smoke started (rust-built +4 s, release +3 s).
- **new gate** (smoke after rust, `GATE_NICE=1`, 0b1aa55 + this change, with a periodic run and ARC runners on
  hal): PASSED in 207 s (rust 88, web 32, release 3, smoke 119 from +88 s), 14/14 first try.

Smoke after rust costs the gate the smoke lane's time on top of rust's (~+40 s on a quiet hal) and saves the retries
(fastloop 17's smoke lane took 494 s; failed one-CPU first tries ran 19–114 s against 12–54 s for their retries).

### Hermetic gate, 2026-12-10 (branch `pi/hermetic-relay`, tk_336cdce2)

One gate on hal with `GATE_NETLOG=1`, before (step 1, the trunk) and after (local iroh relay + pkarr relay):

| | off-machine TCP connections | to n0's relays + dns.iroh.link | smoke lane |
|---|---|---|---|
| before | 6483 | 348 | 13 specs (seconds not recorded; `/tmp/gate-before.log` was gone, step 1's card comment didn't keep the smoke timing) |
| after  | 1 | 0 | 113 s, 17 specs |

The connections left after are one line, `151.101.66.137:443` — a Fastly IP from the web lane's npm/deno fetch, not n0.
With `HAL_NETWORK=none` (no network, warm caches): smoke ok (69s), rust failed (65s) — 8 tests, all with the same
cause, a WebRTC/ICE socket call returning `io error: No such device (os error 19)` once the container has no
non-loopback network device: `net::webrtc::tests::channel_not_open_by_the_deadline_after_ice_fails_with_the_transport_states`,
`net::webrtc::tests::channel_opens_within_a_keepalive_interval_of_ice_connecting`,
`net::webrtc::tests::closing_the_channel_ends_recv_on_both_ends`,
`net::webrtc::tests::connection_failed_before_the_channel_opens_fails_instead_of_hanging`,
`net::webrtc::tests::establishes_and_carries_a_message`, `net::webrtc::tests::signaling_connect_records_its_phases_in_order`,
`riftpipe::networking native_peers_bridge_via_signaling_server`, `riftpipe::networking full_stack_upgrades_to_webrtc_and_carries_data`.
web ok (17s), release ok (2s). No code change made for this (plan step 11): the WebRTC path is out of this plan's
scope (native_peers_bridge_via_signaling_server is already quarantined, tk_16d1e086; the other 7 are periodic-only
or exercise the same signaling-server bridge).

### NAS browser and gate runs, 2026-12-14 (branch `pi/nas-first`, tk_4c4c9788)

`HAL_TARGET=nas HAL_SLOT=nasprobe`, one run at a time, on the 8 GiB `docker-nas` dind. Memory from the kubelet's
stats summary for the dind pod every 10 s (so short peaks are missed) and the pod cgroup's `memory.events`:

| run | result | wall | dind RSS peak | working set peak |
|---|---|---|---|---|
| tk_4e7b17b4 repro: `web/test-headless.sh recovery_web`, first build on the slot | ok | 306 s | 4.66 GiB | 7.40 GiB |
| `deploy/ci/gate.sh` | ok (`assignee` passed only on retry, tk_17aad7f5) | 177 s | 2.16 GiB | 5.23 GiB |
| `web/test-headless.sh recovery_web` | ok | 53 s | 3.71 GiB | 4.25 GiB |
| `deploy/ci/gate.sh` | ok | 169 s | 2.09 GiB | 2.77 GiB |
| `web/test-headless.sh recovery_web` | ok | 55 s | 4.83 GiB | 5.61 GiB |
| `deploy/ci/gate.sh` | ok | 157 s | 1.99 GiB | 3.04 GiB |
| `deploy/ci/periodic.sh` (full) | 882/882 nextest, web headless ok, e2e all but `history` (fails every run, tk_e4498de4) | 1170 s | 4.76 GiB | 6.66 GiB |

The cgroup reached its 8 GiB limit (page cache included) and reclaimed: `memory.events` `max` rose by 6315 over
the first six runs. `oom`, `oom_kill` and `oom_group_kill` stayed 0, the kernel logged no OOM, and the dind never
restarted (a homeserver deploy replaced the pod between the gates and the periodic run; its counters stayed 0 too).

High tier back to back (warm `nasprobe` slot on each daemon; hal at load ~32, CPU PSI `some avg300` ~65 %):

| | waited for the lease | gate (`PASSED in`) | rust / web / release / smoke |
|---|---|---|---|
| hal | 57 s | 262 s | 103 / 23 / 2 / 159 s |
| nas | 32 s | 140 s | 84 / 12 / 5 / 56 s |

nas took 0.53× hal's time, so high defaults to `auto` too.

### Lean builds, 2026-12-14 (tk_f3c5ff0f)

The repo's `[profile.dev]`/`[profile.test]` keep line tables only (`debug = "line-tables-only"`), and dependencies
get no debug info. The gate compiles each cargo lane with `CARGO_BUILD_JOBS=2` (gate.sh's default) and runs nextest
with 4 threads (`[profile.gate]`). All runs: `deploy/ci/gate.sh` on nas-worker (cgroup 5 CPUs), low tier, one at a
time, `CARGO_BUILD_JOBS=2` in **every** run, the "before" runs included. The trunk's gate set no job cap (cargo then
runs one job per CPU of the cgroup quota: 5 per lane on nas, 4 on hal), so the real before was heavier than shown. Peak RSS is the sum over each lane's processes, sampled
every 0.5 s (shared pages count once per process, which inflates the smoke lane's Chromium most). Every run passed
the same 867 nextest tests (16 skipped) and 24/24 smoke specs on the first try.

| run | gate | rust / web / release / smoke | peak RSS: rust build / rust tests / release / before smoke / whole gate | `target/` |
|---|---|---|---|---|
| cold, before (trunk f2e4b28) | 690 s | 503 / 314 / 615 / 75 s | 3521 (build and tests together) / — / 1191 / — / 5722 MiB | 8269 MiB |
| cold, debug-info profile | 658 s | 425 / 313 / 589 / 69 s | 1914 / 474 / 1268 / — / 5777 MiB | 2649 MiB |
| Rust change, before (trunk, 6 threads) | 278 s | 211 / 21 / 151 / 67 s | 4039 / 455 / 962 / 4440 / 5752 MiB | 8257 MiB |
| Rust change, after (profile, 4 threads) | 254 s | 197 / 31 / 122 / 57 s | 2052 / 334 / 953 / 3017 / 5724 MiB | 2637 MiB |

The other target dirs didn't change size: `projects/kanban/wasm/target` 641 MiB (wasm-pack builds release),
`/cache/target-release` 968 MiB, `web/target` 1026 MiB. The Rust change was one scratch `const` in `src/boards/cmd.rs`,
on a warm slot.

nextest threads, on a warm slot with nothing to compile (debug-info profile):

| `test-threads` | nextest run | rust-test peak RSS | gate |
|---|---|---|---|
| 6 (before) | 83 s | 470 MiB | 150 s |
| 4 (chosen) | 115 s | 335 MiB | 179 s |
| 3 | 149 s | 283 MiB | 215 s |

4 threads match the gate container's 4 CPUs on hal. 3 threads would save 50 MiB more and cost another 34 s.

The release lane stays parallel. The gate's peak is the smoke lane's Chromium (about 5.7 GiB RSS-summed), which runs
after every compile. The compile phase now peaks at 3.0 GiB, so moving release after rust and web would lower nothing
and would add release's 122 s to the critical path.

The toolchain was already current: the gate's `riftpipe-dev:f1afc347d9dc` (hal and nas) and the CronJob's
`dc657e435473` run rustc 1.100.1 (2026-11-25, LLVM 23.1.5), current stable on 2026-12-14. There was nothing to pin or
measure.
