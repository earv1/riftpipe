# agent.md — durable working rules for AI agents in this repo

## Project principles (locked)

- **Generic core, kanban as showcase.** The riftpipe binary and crates contain
  **no app-specific (kanban) code**. Apps live under `projects/<app>/` (their
  own crate if Rust, depending on `riftpipe-core` by path) and compose with
  riftpipe through the filesystem / the core sync protocol. The binary exposes
  only generic verbs (`share`, `join`, `connect`, `signal`). Known violations
  to burn down are tracked in the planning docs.
- **No homegrown editor.** Never build an editor into riftpipe or its apps;
  integrate with existing ones (Neovim `--pipe` bridge, `$EDITOR`, any program
  speaking the JSON-lines pipe protocol).
- **Snapshot is the interface.** "Pipe me bytes, I converge" is the thesis.
  Don't add per-producer op protocols; invest in the one diff path
  (snapshot → Myers diff → eg-walker ops).
- **DB rows as documents.** Future DB sync = each row an id-keyed document
  with per-row conflict resolution; one local writer, so locking is moot —
  the kanban file-per-entity pattern generalized.
- **Domain folder placement.** `core/`, `src/`, and `web/` organize by domain
  (`file_types/` with per-type folders, `security/`, `network/`/`net/`, `sync/`,
  `storage/`). New code goes in the matching domain folder; platform-independent
  protocol/policy logic belongs in `core/`, not duplicated across `src/` and `web/`.
- **Consumer duplication litmus test** (owner, 2026-12-18): duplicated logic
  between the `riftpipe` CLI and `riftboard` is an indicator that a shared
  primitive is missing from `riftpipe` (`core/`) — add the primitive to `core/`
  rather than copying it into both consumers.
- **Thin CLI layer (`cli/`).** `cli/` (`riftpipe-cli` → the `riftpipe` binary)
  owns only CLI argument parsing, stdio/terminal formatting, signal handling,
  and process wiring. It depends only on the public `riftpipe` and
  `riftpipe-core` APIs (zero `pub(crate)` backdoors, no protocol/sync/storage
  logic in `cli/`). Reusable native state/helpers belong in `src/` (`riftpipe`),
  and platform-independent protocol/policy logic belongs in `core/`
  (`riftpipe-core`).

## Repo practicalities

- **Never commit or push to the default branch**; a hook also blocks any shell
  command containing the word for that branch — reference files like
  `src/<entrypoint>.rs` via Read/Edit tools, never in Bash command strings,
  and use `HEAD~N` style git refs.
- Work lands on feature branches and PRs. Agents push, squash-merge on a green gate and CI, tag releases and
  deploy without waiting for the owner (standing rule, 2026-12-04/06). Protocol, crypto or security changes get an
  independent review before merge; production data, secrets, spending and outreach still need the owner's OK.
- **Pushing a `v*` tag publishes the release**: `.github/workflows/release.yml` builds all four archives, but
  `release-linux` publishes the release (non-draft) as soon as both Linux archives are attached, without waiting
  for macOS; `release-macos` attaches the macOS archives and marks the release Latest only once all four are
  there (docs/ci.md → Release). riftboard's pin bump (its `deploy/riftpipe.sh bin`, Linux-only downloads) needs
  only the publish, so check that, not the whole run (which stays open until macOS lands, possibly through
  release-retry.yml's auto-reruns of a macOS runner-acquisition failure): `gh release view <tag> --json
  isDraft --jq .isDraft` is `false` once it's ready.
- `tests/networking.rs::capability_negotiation_over_real_iroh` needs n0's public relays, so it runs only in the periodic tier (`.config/nextest.toml` default-filter), not in the gate.
- **No n0 from the gate or from test loops**: the gate's rust and smoke lanes run under `deploy/ci/hermetic-net.sh`
  (a local iroh relay + pkarr relay; `RIFTPIPE_IROH_RELAY`/`RIFTPIPE_IROH_PKARR`). Run networking tests by hand,
  and above all any loop that repeats them, under it too (docs/ci.md → Hermetic network).
- `web/` is a separate wasm crate excluded from the workspace; verify it with
  `web/test-headless.sh`, not `cargo test`.
- **Test tiers** (docs/ci.md): the gate (`deploy/ci/gate.sh`) holds hermetic tests that take ≤ ~40 s on hal;
  slow and real-network tests are periodic-only (`.config/nextest.toml` default-filter), and the periodic tier
  (`deploy/ci/periodic.sh`, daily on nas-worker against the trunk) only records results; it writes to no board.
  A gate test that passes only on retry (the gate prints "passed only on retry"), or fails on the trunk with no
  code cause, goes into `deploy/ci/quarantine.txt` at once with a #flaky card.
- **Check the periodic tier first**: run `deploy/ci/periodic-status.sh` before starting riftpipe work and before
  any release. A failing periodic test with no card gets a full ticket, written by you: what failed, the failure
  output, the commit, your diagnosis, tagged `test` and/or `flaky` as fits. Quarantine and un-quarantine by the
  streaks it prints: a quarantined test marked READY (14 straight periodic passes) loses its `quarantine.txt`
  line and its card goes to Done.
- **One worker, low tier** (owner, 2026-12-14: riftpipe is a low-priority project): run one riftpipe build or
  test worker at a time. Builds are low tier (`deploy/hal-check.sh`'s default); normal only for the deploy gate
  (`fastloop.sh`) and a live-regression fix someone is waiting on (`BUILDQ_TIER=normal`); never high.
- **Build on hal, not the laptop**: `deploy/hal-check.sh -- '<cmd>'` for ad-hoc builds and tests. Finished
  worktrees go with `deploy/worktrees.sh remove <dir>` (it deletes target/ and node_modules first);
  `deploy/worktrees.sh du` shows what each holds. After merging (one PR or a batch), run
  `deploy/hal-volumes.sh cleanup-merged --all`: it deletes merged branches' `HAL_SLOT` volumes on hal and nas (docs/ci.md).
- hal-check queues for a build slot (it prints its position); don't run builds with a bare
  `docker --context hal` — wrap them in `buildq run -- …`, and take the context from `BUILDQ_NODE`
  (`nas-worker` → `nas`, `hal` → `hal`) so the lease and the daemon agree. The image scripts
  (`deploy/ci/push-dev-image.sh`) do this through `deploy/image-node.sh`.
- **No private hostnames or home paths in the tree.** The deploy scripts get the tailnet from `RIFTPIPE_TAILNET` in
  `~/.config/riftpipe/maintainer.env` (deploy/README.md); docs write it as `<tailnet>`. Plans, investigation notes
  and runbooks go under `maintainer/` (plans as `maintainer/plans/plan-<topic>.md`), not at the repo root.
- Status/tracking docs to keep current when work lands:
  `docs/planned/roadmap.md` (core roadmap), `PROJECT.md` (resume notes + TODO),
  riftboard's `docs/planned.md` (kanban app plans, in the riftboard repo),
  `docs/architecture.md` (diagrams — validate mermaid with `mmdc`).
- **Background agents get a 10-minute timer, max.** When spawning a background
  subagent, also start a ~600 s background timer; when it fires and the agent
  is still running, ping it to wrap up and report partial state — and stop it
  (TaskStop) rather than letting it run unbounded. Prefer scoping tasks so
  they fit inside 10 minutes (split big jobs into phases).
- Record new durable rules in **this file**, not in session memory.
