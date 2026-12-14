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
