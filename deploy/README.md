# deploy/

Most of this folder is the maintainer's own CI and deploy tooling for a private home server. You don't need it to
build, test or use riftpipe (see [CONTRIBUTING.md](../CONTRIBUTING.md)).

Useful to anyone:
- `ci/hermetic-net.sh`: runs a command with a local iroh relay and a local pkarr relay, so tests never use public
  relays. GitHub Actions runs the test suite through it.
- `ci/quarantine.sh`, `ci/quarantine.txt`: the tests skipped as flaky.
- `signal.Dockerfile`, `fly.toml`: host `riftpipe signal` (docs/deploy-pages.md).

riftboard's fast loop and deploy tooling moved to the riftboard repo (github.com/earv1/riftboard).

Maintainer-only ([docs/ci.md](../docs/ci.md)): `hal-*.sh`, `image-node.sh`, `maintainer-env.sh`,
`worktrees.sh`, `dev.Dockerfile`, `ci/gate.sh`, `ci/periodic*.sh`,
`ci/push-dev-image.sh`, `ci/test-*.sh`, `ci/netlog.py`, `ci/wasm-opt-cached.sh`.

## Private settings

The maintainer scripts never read hostnames from the repo. `maintainer-env.sh` loads
`~/.config/riftpipe/maintainer.env` (or the file named by `RIFTPIPE_MAINTAINER_ENV`) unless `RIFTPIPE_TAILNET` is
already set:

    RIFTPIPE_TAILNET=<tailnet>     # the tailnet's DNS suffix, like example.ts.net
    # RIFTPIPE_REGISTRY=<host>     # optional; default docker-registry.$RIFTPIPE_TAILNET

The docs write the suffix as `<tailnet>`.
