#!/usr/bin/env bash
# Picked up by run-suite.sh periodic. The offline-host case needs a reliable
# board-record relay so the second joiner can discover the first.
set -euo pipefail
cd "$(dirname "$0")/../../.."
runner=(bash projects/kanban/e2e/run-iroh-mesh-n.sh --two-joiners)
if [[ -n "${RIFTPIPE_IROH_RELAY:-}" && -n "${RIFTPIPE_IROH_PKARR:-}" ]]; then
  exec "${runner[@]}"
fi
[[ -n "${E2E_PREBUILT:-}" ]] || cargo build --quiet --bin riftpipe
exec deploy/ci/hermetic-net.sh target/debug/riftpipe "${runner[@]}"
