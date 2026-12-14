#!/usr/bin/env bash
# Verify that deploy/ci/periodic-status.sh counts a quarantined test's periodic passes only from runs that started
# after the commit that added its quarantine.txt line. Runs a copy of the script in a temp git repo whose
# quarantine.txt history has known commit times, against run dirs in a temp --from dir; no kubectl, PVC or network.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
REPO="$T/repo" RUNS="$T/runs"
mkdir -p "$REPO/deploy/ci" "$RUNS"
cp "$ROOT/deploy/ci/periodic-status.sh" "$REPO/deploy/ci/"
git -C "$REPO" init -q
# commit_at <ISO time> <message>: commit quarantine.txt with that author and committer time.
commit_at() {
  git -C "$REPO" add deploy/ci/quarantine.txt
  GIT_AUTHOR_DATE="$1" GIT_COMMITTER_DATE="$1" git -C "$REPO" -c user.name=test -c user.email=test@example.com -c commit.gpgsign=false \
    commit -q -m "$2"
}
# run <stamp> <result for e2e assignee> <result for e2e tags>: a finished run dir started at <stamp>.
run() {
  local d="$RUNS/$1" started
  started=$(sed -E 's/(....)(..)(..)T(..)(..)(..)Z/\1-\2-\3T\4:\5:\6Z/' <<<"$1")
  mkdir -p "$d"
  printf '{"commit":"abc1234","started":"%s","seconds":{"rust":1,"e2e":2,"web":3}}\n' "$started" >"$d/meta.json"
  printf 'e2e assignee\t%s\t2\ne2e tags\t%s\t2\n' "$2" "$3" >"$d/results.tsv"
}
fail() { echo "FAIL: $*" >&2; exit 1; }
# streak <test>: "<quarantined> <streak> <runsWithResult> <ready>" for that quarantine entry.
streak() {
  "$REPO/deploy/ci/periodic-status.sh" --json --from "$RUNS" |
    jq -r --arg t "$1" '.quarantine[] | select(.test == $t) | "\(.quarantined) \(.streak) \(.runsWithResult) \(.ready)"'
}
expect() {
  local actual; actual=$(streak "$1")
  [ "$actual" = "$2" ] || fail "$1: expected '$2', got '$actual'"
  echo "PASS: $1 -> $2"
}

# tags: quarantined on 2026-12-01, un-quarantined on 2026-12-02 (so the line's re-add, not its first add, counts),
# quarantined again on 2026-12-14 12:29Z. assignee: quarantined on 2026-12-10.
printf 'e2e - tags tk_tags\n' >"$REPO/deploy/ci/quarantine.txt"
commit_at 2026-12-01T00:00:00Z 'quarantine tags'
: >"$REPO/deploy/ci/quarantine.txt"
commit_at 2026-12-02T00:00:00Z 'un-quarantine tags'
printf 'e2e - assignee tk_assignee\n' >"$REPO/deploy/ci/quarantine.txt"
commit_at 2026-12-10T00:00:00Z 'quarantine assignee'
printf 'e2e - assignee tk_assignee\ne2e - tags tk_tags\n' >"$REPO/deploy/ci/quarantine.txt"
commit_at 2026-12-14T12:29:00Z 'quarantine tags again'

# 16 daily passes for both, from 2026-11-29 to 2026-12-14 03:15Z, all before tags' second quarantine.
for day in $(seq 29 30) $(seq -w 1 14); do
  month=12; [ "$day" -ge 29 ] && month=11
  run "2026${month}${day}T031500Z" pass pass
done
# Started before the quarantine commit, by a minute: doesn't count.
run 20261214T122800Z pass pass
expect tags '2026-12-14T12:29:00Z 0 0 false'
# assignee's passes since its quarantine on 2026-12-10: runs from 12-10 03:15Z on (5 daily + the 12:28 run).
expect assignee '2026-12-10T00:00:00Z 6 6 false'

# After the quarantine: a failure, then passes, count; a run with no result for it neither extends nor breaks.
run 20261214T123000Z pass fail
run 20261215T031500Z pass pass
mkdir -p "$RUNS/20261216T031500Z"
printf '{"commit":"abc1234","started":"2026-12-16T03:15:00Z","seconds":{}}\n' >"$RUNS/20261216T031500Z/meta.json"
printf 'e2e assignee\tpass\t2\n' >"$RUNS/20261216T031500Z/results.tsv"
expect tags '2026-12-14T12:29:00Z 1 2 false'
expect assignee '2026-12-10T00:00:00Z 9 9 false'

# 14 straight passes after the quarantine: READY.
for day in $(seq 17 29); do run "202612${day}T031500Z" pass pass; done
expect tags '2026-12-14T12:29:00Z 14 15 true'

# An entry not committed yet has no runs since its quarantine, however many passes the kept runs show.
printf 'e2e - assignee tk_assignee\ne2e - tags tk_tags\ne2e - board-list tk_new\n' >"$REPO/deploy/ci/quarantine.txt"
for d in "$RUNS"/*/; do printf 'e2e board-list\tpass\t2\n' >>"$d/results.tsv"; done
expect board-list 'null 0 0 false'

# The text output names the quarantine time and counts the same.
out=$("$REPO/deploy/ci/periodic-status.sh" --from "$RUNS")
grep -qxF '  e2e tags  (tk_tags, quarantined 2026-12-14T12:29:00Z): 14 straight passes (a result in 15 kept run(s) since) — READY to un-quarantine' <<<"$out" ||
  fail "text output: $out"
grep -qxF '  e2e board-list  (tk_new, quarantine not committed yet): 0 straight passes (a result in 0 kept run(s) since) — 0/14' <<<"$out" ||
  fail "text output: $out"
echo 'PASS: text output'
