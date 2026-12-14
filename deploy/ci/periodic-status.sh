#!/usr/bin/env bash
# deploy/ci/periodic-status.sh [--runs N] [--json] [--from <runs dir>] — what the periodic tier (docs/ci.md) found.
# Reads the runs the riftpipe-ci CronJob keeps on nas-worker (work/runs/<UTC stamp>/: results.tsv, junit.xml,
# meta.json, logs; the last 20) through a short-lived busybox pod that mounts the PVC read-only and is
# deleted on exit. PERIODIC_PVC overrides the default claim, riftpipe-ci-cache-nas. Prints:
#   - the latest finished run: date, commit, PASSED/FAILED, stage seconds, and every failing test (nextest binary +
#     test name, or the results.tsv id: "e2e <script>", "web headless", "rust build", "e2e build") with the tail of
#     its output; a newer run without meta.json is listed as running or unfinished (killed), with its failures so far;
#   - each deploy/ci/quarantine.txt entry's streak of straight periodic passes (newest first; a run with no result
#     for it, e.g. one killed before reaching it, is skipped), READY at >= 14. Only runs that started after the
#     commit that added the entry (git log -S on quarantine.txt) count; an uncommitted entry has none.
#   --runs N        also a one-line-each table of the last N runs
#   --json          the same as JSON (runs = the last N, default all kept)
#   --from <dir>    read run dirs from a local directory instead of the PVC
set -euo pipefail
cd "$(dirname "$0")/../.."
usage() { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//' >&2; exit 2; }
RUNS="" JSON=0 FROM=""
while [ $# -gt 0 ]; do
  case "$1" in
    --runs) RUNS="${2:-}"; [[ "$RUNS" =~ ^[0-9]+$ ]] || usage; shift 2 ;;
    --json) JSON=1; shift ;;
    --from) FROM="${2:-}"; [ -d "$FROM" ] || usage; shift 2 ;;
    *) usage ;;
  esac
done

NS=riftpipe-ci RUNNING=0
if [ -z "$FROM" ]; then
  FROM="$(mktemp -d)" POD="periodic-status-$$"
  trap 'kubectl -n "$NS" delete pod "$POD" --wait=false >/dev/null 2>&1; rm -rf "$FROM"' EXIT
  overrides=$(jq -cn --arg claim "${PERIODIC_PVC:-riftpipe-ci-cache-nas}" '{spec:{terminationGracePeriodSeconds:0,
    tolerations:[{key:"homeserver/pool",operator:"Equal",value:"ci",effect:"NoSchedule"}],
    volumes:[{name:"ci",persistentVolumeClaim:{claimName:$claim,readOnly:true}}],
    containers:[{name:"status",image:"busybox:1.36",command:["sleep","300"],
      volumeMounts:[{name:"ci",mountPath:"/ci",subPath:"work",readOnly:true}]}]}}')
  kubectl -n "$NS" run "$POD" --image=busybox:1.36 --restart=Never --overrides="$overrides" >/dev/null
  kubectl -n "$NS" wait --for=condition=Ready "pod/$POD" --timeout=120s >/dev/null
  # Every run's meta.json/results.tsv/junit.xml/e2e/results.tsv; logs only from the newest finished run on.
  kubectl -n "$NS" exec "$POD" -- sh -c '
    cd /ci/runs 2>/dev/null || exit 0
    dirs=$(ls -1 | grep -E "^[0-9]{8}T[0-9]{6}Z$" | sort); last=""; files=""; seen=""
    for d in $dirs; do [ -f "$d/meta.json" ] && last=$d; done
    for d in $dirs; do
      for f in meta.json results.tsv junit.xml e2e/results.tsv KILLED; do [ -f "$d/$f" ] && files="$files $d/$f"; done
      [ "$d" = "$last" ] && seen=1
      if [ -z "$last" ] || [ -n "$seen" ]; then files="$files $(ls "$d"/*.log "$d"/e2e/*.log 2>/dev/null)"; fi
    done
    [ -n "$files" ] && tar -czf - $files' | tar -xzf - -C "$FROM"
  [ -n "$(kubectl -n "$NS" get pods -l job-name --field-selector=status.phase=Running -o name)" ] && RUNNING=1
fi

python3 - "$FROM" "${RUNS:-0}" "$JSON" deploy/ci/quarantine.txt "$RUNNING" <<'PY'
import json, os, re, subprocess, sys
from datetime import datetime, timezone
import xml.etree.ElementTree as ET

root, want_runs, as_json, qfile, running = sys.argv[1], int(sys.argv[2]), sys.argv[3] == "1", sys.argv[4], sys.argv[5] == "1"
TAIL, READY = 15, 14
LOGS = {"web headless": "web-headless.log", "rust build": "nextest.log", "e2e build": "e2e/build.log"}

def tail(text, n=TAIL):
    lines = [l.rstrip() for l in text.rstrip().splitlines()]
    return lines[-n:]

def read(path):
    try:
        with open(path, errors="replace") as f: return f.read()
    except OSError: return None

def load(stamp):
    d = os.path.join(root, stamp)
    meta = json.loads(read(os.path.join(d, "meta.json")) or "null")
    results, failures, rust_s = {}, [], None
    junit = read(os.path.join(d, "junit.xml"))
    if junit:
        top = ET.fromstring(junit)
        rust_s = round(float(top.get("time", 0)))
        for suite in top.iter("testsuite"):
            for tc in suite.iter("testcase"):
                tid = f'{suite.get("name")} {tc.get("name")}'
                bad = tc.find("failure") if tc.find("failure") is not None else tc.find("error")
                if bad is None:
                    if tc.find("skipped") is None: results[tid] = "pass"
                    continue
                results[tid] = "fail"
                out = "\n".join(x.text or "" for x in (tc.find("system-out"), tc.find("system-err")) if x is not None)
                lines = ([bad.get("message")] if bad.get("message") else []) + tail(out or bad.text or "")
                failures.append({"id": tid, "binary": suite.get("name"), "test": tc.get("name"), "output": lines})
    rows = [l.split("\t") for l in (read(os.path.join(d, "results.tsv")) or "").splitlines() if l.count("\t") >= 2]
    if not any(r[0].startswith("e2e ") for r in rows):  # killed mid-e2e: periodic.sh never copied e2e/results.tsv up
        rows += [["e2e " + r[0]] + r[1:] for r in
                 (l.split("\t") for l in (read(os.path.join(d, "e2e/results.tsv")) or "").splitlines() if l.count("\t") >= 2)]
    secs = {"rust": rust_s, "e2e": 0, "web": None}
    for tid, status, s, *_ in rows:
        results[tid] = "pass" if status == "pass" else "fail"
        if tid.startswith("e2e "): secs["e2e"] += int(s or 0)
        if tid == "web headless": secs["web"] = int(s or 0)
        if results[tid] == "fail":
            log = LOGS.get(tid) or "e2e/" + tid[4:] + ".log"
            text = read(os.path.join(d, log))
            failures.append({"id": tid, "binary": None, "test": tid,
                             "output": tail(text) if text is not None else [f"({log} not kept)"]})
    if meta: secs = meta.get("seconds", secs)
    nfail = sum(1 for v in results.values() if v == "fail")
    state = ("FAILED" if nfail else "PASSED") if meta else "unfinished"
    when = meta["started"] if meta else re.sub(r"(\d{4})(\d\d)(\d\d)T(\d\d)(\d\d)(\d\d)Z", r"\1-\2-\3T\4:\5:\6Z", stamp)
    killed = (read(os.path.join(d, "KILLED")) or "").strip() or None  # the CronJob's SIGTERM marker
    return {"run": stamp, "started": when, "commit": meta.get("commit") if meta else None, "state": state, "killed": killed,
            "passed": len(results) - nfail, "failed": nfail, "seconds": secs, "results": results, "failures": failures}

stamps = sorted(s for s in os.listdir(root) if re.fullmatch(r"\d{8}T\d{6}Z", s)) if os.path.isdir(root) else []
runs = [load(s) for s in reversed(stamps)]  # newest first
if runs and runs[0]["state"] == "unfinished" and running: runs[0]["state"] = "running"
finished = [r for r in runs if r["state"] in ("PASSED", "FAILED")]
latest = finished[0] if finished else (runs[0] if runs else None)
newer = [r for r in runs if latest and r["run"] > latest["run"]]

def quarantined_at(entry):
    # The commit that added the entry: the newest one that changed how often its line appears in qfile. None if the
    # line isn't committed yet.
    out = subprocess.run(["git", "log", "-1", "--format=%ct", "-S", entry, "--", qfile],
                         capture_output=True, text=True).stdout.strip()
    return int(out) if out else None

def started_at(r):
    return datetime.strptime(r["started"], "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc).timestamp()

quarantine = []
for line in open(qfile):
    f = line.split()
    if not f or f[0].startswith("#"): continue
    kind, binary, test, card = (f + ["", "", "", ""])[:4]
    tid = f"{binary} {test}" if kind == "rust" else f"e2e {test}"
    since = quarantined_at(line.strip())
    after = [r for r in runs if since is not None and started_at(r) > since]  # only evidence from after the quarantine
    results = [r["results"][tid] for r in after if tid in r["results"]]  # newest first
    streak = next((i for i, res in enumerate(results) if res != "pass"), len(results))
    seen = len(results)
    quarantined = datetime.fromtimestamp(since, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ") if since is not None else None
    quarantine.append({"kind": kind, "binary": binary if kind == "rust" else None, "test": test, "card": card,
                       "quarantined": quarantined, "streak": streak, "runsWithResult": seen, "ready": streak >= READY})

table = runs[:want_runs] if want_runs else runs
strip = lambda r: {k: v for k, v in r.items() if k != "results"}
if as_json:
    print(json.dumps({"keptRuns": len(runs), "latest": strip(latest) if latest else None,
                      "newerUnfinished": [strip(r) for r in newer], "runs": [strip(r) for r in table],
                      "quarantine": quarantine, "readyAfter": READY}, indent=2))
    sys.exit(0)

def secs(r):
    s = r["seconds"]
    return " · ".join(f"{k} {s[k]}s" for k in ("rust", "e2e", "web") if s.get(k) is not None)

def show_failures(r):
    for f in r["failures"]:
        print(f"  FAIL {f['id']}")
        for l in f["output"]: print(f"       | {l}")

if not runs:
    print("periodic tier: no runs yet")
else:
    print(f"periodic tier: {len(runs)} run(s) kept, {len(finished)} finished")
    for r in newer:
        what = "running now" if r["state"] == "running" else ("KILLED, " + r["killed"] if r.get("killed")
                                                               else "unfinished: no meta.json (killed or crashed)")
        print(f"newer run {r['run']}: {what}; {r['passed'] + r['failed']} results so far, {r['failed']} failed")
        show_failures(r)
    label = "latest run" if latest["state"] != "unfinished" else "latest run (none finished yet)"
    print(f"{label} {latest['run']}: started {latest['started']}, commit {latest['commit'] or 'unknown'}, "
          f"{latest['state']} ({latest['passed']} passed, {latest['failed']} failed); {secs(latest)}")
    show_failures(latest)
if want_runs and runs:
    print(f"\nlast {len(table)} run(s):")
    print(f"  {'run':<17} {'commit':<9} {'state':<10} {'pass':>5} {'fail':>5}  seconds")
    for r in table:
        print(f"  {r['run']:<17} {(r['commit'] or '?'):<9} {r['state']:<10} {r['passed']:>5} {r['failed']:>5}  {secs(r)}")
print(f"\nquarantine ({qfile}; back out after {READY} straight periodic passes):")
for q in quarantine:
    name = f"{q['kind']} {q['binary'] + ' ' if q['binary'] else ''}{q['test']}"
    mark = "READY to un-quarantine" if q["ready"] else f"{q['streak']}/{READY}"
    when = f"quarantined {q['quarantined']}" if q["quarantined"] else "quarantine not committed yet"
    print(f"  {name}  ({q['card']}, {when}): {q['streak']} straight passes "
          f"(a result in {q['runsWithResult']} kept run(s) since) — {mark}")
PY
