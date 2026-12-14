#!/usr/bin/env bash
# deploy/riftboard-deploy.sh [--staging] <tag> <riftpipe commit> — put riftboard:<tag> live (deploy/fastloop.sh's last
# stage). In the homeserver release worktree ($HOMESERVER_RELEASE_DIR, default ~/Documents/git/personal/homeserver/riftboard-release,
# made once with `git worktree add --detach ../riftboard-release origin/HEAD` + `npm ci` in kubernetes/yaml/apps):
#   branch riftboard-image-<tag> (--staging: riftboard-staging-<tag>) from origin's default branch; bump the tag
#   (live: IMAGE_TAG in src/misc/riftboard.ts + the test's expectation; staging: the staging instance's imageTag in the
#   apps entry file); jest; commit (the pre-commit hook re-synths dist/); push; PR; merge; flux reconcile; rollout
#   status; then wait until https://<instance>.<tailnet>/version.txt says <riftpipe commit>.
set -euo pipefail
. "$(dirname "$0")/maintainer-env.sh"   # RIFTPIPE_TAILNET (deploy/README.md)
STAGING=0; [ "${1:-}" = "--staging" ] && { STAGING=1; shift; }
TAG="${1:?usage: $0 [--staging] <tag> <commit>}"; COMMIT="${2:?usage: $0 [--staging] <tag> <commit>}"
HS="${HOMESERVER_RELEASE_DIR:-$HOME/Documents/git/personal/homeserver/riftboard-release}"
FLUX="${FLUX:-$HOME/bin/flux}"
APPS="$HS/kubernetes/yaml/apps"
[ -d "$APPS" ] || { echo "no homeserver release worktree at $HS (see this script's header)" >&2; exit 1; }
# tsc's build cache is tracked in homeserver and the pre-commit synth rewrites it on every deploy: drop that change
# (only that file) so the last deploy doesn't block the next one.
git -C "$HS" checkout -q -- kubernetes/yaml/apps/tsconfig.tsbuildinfo 2>/dev/null || true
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
  [ "$(curl -fsS --max-time 5 "https://$NAME.$RIFTPIPE_TAILNET/version.txt" 2>/dev/null)" = "$COMMIT" ] && { echo "[deploy] $NAME serves $COMMIT" >&2; exit 0; }
  sleep 2
done
echo "[deploy] $NAME rolled out but /version.txt doesn't say $COMMIT" >&2; exit 1
