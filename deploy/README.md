# deploy/

Most of this folder is the maintainer's own CI and deploy tooling for a private home server. You don't need it to
build, test or use riftpipe (see [CONTRIBUTING.md](../CONTRIBUTING.md)).

Useful to anyone:
- `ci/hermetic-net.sh`: runs a command with a local iroh relay and a local pkarr relay, so tests never use public
  relays. GitHub Actions runs the test suite through it.
- `ci/quarantine.sh`, `ci/quarantine.txt`: the tests skipped as flaky.
- `fly.toml`: legacy Fly.io config for `riftpipe signal` (docs/deploy-pages.md). `server.Dockerfile`, `signal.Dockerfile`, and `docker-compose.server.yml` live in [`earv1/riftpipe-cli`](https://github.com/earv1/riftpipe-cli).
- `k8s/`: Kubernetes scale-to-zero Kustomize package for `riftpipe server` (KEDA HTTP Add-on).
- `cloud-run/`: Google Cloud Run scale-to-zero template (`minScale: 0`, `maxScale: 1`) with budget guard.
- `lambda/`: AWS Lambda container image (Lambda Web Adapter + `RESPONSE_STREAM`), ECR mirror script, SAM/CloudFormation template, and AWS Budgets guard.
- `fly/`: Fly.io Machines scale-to-zero template (`fly.server.toml`, separate from legacy `fly.toml` for `riftpipe signal`) with spend guard.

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
