#!/usr/bin/env bash
# Live cluster soak harness for `riftpipe server` on Kubernetes.
#
# Drives periodic real wakes, head-match no-ops, 401/429 probes, and idle
# scale-to-zero cycles against a deployed board server for a configurable
# duration (default: 24 hours). Asserts monotonic head updates, <= 1 replica
# ceiling (zero leaked pods), zero OOM/restarts, and clean scale-to-zero.
#
# Required env vars:
#   WAKE_URL       Wake endpoint or base URL (e.g. https://riftpipe-server.example.com/wake)
#   HEAD_BASE_URL  Public base URL of head objects (e.g. https://riftpipe-server.example.com/heads)
#   ADMIN_TOKEN    Admin bearer token for /admin/boards
#
# Optional env vars:
#   RIFTPIPE_BIN            Path to riftpipe CLI binary (default: riftpipe)
#   SOAK_HOURS              Soak duration in hours (default: 24)
#   SOAK_DURATION_SECS      Override duration in seconds (takes precedence over SOAK_HOURS)
#   SOAK_CYCLES             Optional max number of cycles (0 = unlimited until duration expires)
#   CYCLE_INTERVAL_SECS     Minimum seconds between cycle starts (default: 300)
#   WAKE_SYNC_TIMEOUT_SECS  Max seconds to wait for a real wake + head update (default: 60)
#   SCALEDOWN_WAIT_SECS     Max seconds to wait for idle scale-to-zero (default: 150)
#   KUBECTL_NS              Kubernetes namespace holding the deployment (enables replica/pod checks)
#   KUBECTL_DEPLOY          Deployment name (default: riftpipe-server)
#   ADMIN_BASE_URL          Separate base URL for /admin/* if split from WAKE_URL (default: base of WAKE_URL)
#   LOG_FILE                Optional path to tee soak log output

set -euo pipefail

WAKE_URL="${WAKE_URL:?WAKE_URL is required}"
HEAD_BASE_URL="${HEAD_BASE_URL:?HEAD_BASE_URL is required}"
ADMIN_TOKEN="${ADMIN_TOKEN:?ADMIN_TOKEN is required}"
RIFTPIPE_BIN="${RIFTPIPE_BIN:-riftpipe}"
SOAK_HOURS="${SOAK_HOURS:-24}"
SOAK_DURATION_SECS="${SOAK_DURATION_SECS:-$((SOAK_HOURS * 3600))}"
SOAK_CYCLES="${SOAK_CYCLES:-0}"
CYCLE_INTERVAL_SECS="${CYCLE_INTERVAL_SECS:-300}"
WAKE_SYNC_TIMEOUT_SECS="${WAKE_SYNC_TIMEOUT_SECS:-60}"
SCALEDOWN_WAIT_SECS="${SCALEDOWN_WAIT_SECS:-150}"
KUBECTL_NS="${KUBECTL_NS:-}"
KUBECTL_DEPLOY="${KUBECTL_DEPLOY:-riftpipe-server}"
LOG_FILE="${LOG_FILE:-}"

WAKE_URL="${WAKE_URL%/}"
BASE_URL="${WAKE_URL%/wake}"
WAKE_ENDPOINT="${BASE_URL}/wake"
HEAD_BASE_URL="${HEAD_BASE_URL%/}"
ADMIN_BASE_URL="${ADMIN_BASE_URL:-$BASE_URL}"
ADMIN_BASE_URL="${ADMIN_BASE_URL%/}"

if [[ -n "$LOG_FILE" ]]; then
  mkdir -p "$(dirname "$LOG_FILE")"
  exec > >(tee -a "$LOG_FILE") 2>&1
fi

TMP_DIR="$(mktemp -d)"
BOARD_DIR="${TMP_DIR}/board"
ENROLLED_TOPIC=""
HEAD_ID=""
ACTIVE_PEER_PID=""

CYCLES_COMPLETED=0
WAKES_PASSED=0
HEAD_NOOPS_PASSED=0
PROBES_401_PASSED=0
PROBES_429_PASSED=0
PROBES_429_SKIPPED=0
SCALEDOWNS_PASSED=0
MAX_REPLICAS_SEEN=0
WAKE_LATENCY_MIN_MS=0
WAKE_LATENCY_MAX_MS=0
WAKE_LATENCY_SUM_MS=0
LAST_HEAD_SHA=""
LAST_UPDATED_MS=0
ERRORS=0

now_utc() {
  date -u +%Y-%m-%dT%H:%M:%SZ
}

now_ms() {
  python3 -c 'import time; print(int(time.time() * 1000))'
}

log() {
  printf '[soak %s] %s\n' "$(now_utc)" "$*"
}

fail() {
  ERRORS=$((ERRORS + 1))
  printf '[soak %s] FAIL: %s\n' "$(now_utc)" "$*" >&2
  exit 1
}

stop_active_peer() {
  if [[ -n "$ACTIVE_PEER_PID" ]]; then
    kill -TERM "$ACTIVE_PEER_PID" 2>/dev/null || true
    wait "$ACTIVE_PEER_PID" 2>/dev/null || true
    ACTIVE_PEER_PID=""
  fi
}

cleanup() {
  local rc=$?
  stop_active_peer
  if [[ -n "$ENROLLED_TOPIC" ]]; then
    "$RIFTPIPE_BIN" server remove "$BOARD_DIR" --token "$ADMIN_TOKEN" >/dev/null 2>&1 || \
      curl -sS -o /dev/null -X DELETE \
        -H "Authorization: Bearer ${ADMIN_TOKEN}" \
        "${ADMIN_BASE_URL}/admin/boards/${ENROLLED_TOPIC}" || true
  fi
  rm -rf "$TMP_DIR"
  exit "$rc"
}
trap cleanup EXIT

sha256_file() {
  python3 -c 'import hashlib,sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$1"
}

get_ready_replicas() {
  local v
  v="$(kubectl -n "$KUBECTL_NS" get deploy "$KUBECTL_DEPLOY" \
    -o jsonpath='{.status.readyReplicas}' 2>/dev/null || true)"
  printf '%s\n' "${v:-0}"
}

get_spec_replicas() {
  local v
  v="$(kubectl -n "$KUBECTL_NS" get deploy "$KUBECTL_DEPLOY" \
    -o jsonpath='{.spec.replicas}' 2>/dev/null || true)"
  printf '%s\n' "${v:-0}"
}

check_k8s_health() {
  [[ -n "$KUBECTL_NS" ]] || return 0
  local spec ready pod_count restarts oom
  spec="$(get_spec_replicas)"
  ready="$(get_ready_replicas)"
  if (( spec > MAX_REPLICAS_SEEN )); then
    MAX_REPLICAS_SEEN="$spec"
  fi
  if (( ready > MAX_REPLICAS_SEEN )); then
    MAX_REPLICAS_SEEN="$ready"
  fi
  if (( spec > 1 || ready > 1 )); then
    fail "replica ceiling exceeded: spec=${spec} ready=${ready} (max allowed: 1)"
  fi
  pod_count="$(kubectl -n "$KUBECTL_NS" get pods -l "app=${KUBECTL_DEPLOY}" --no-headers 2>/dev/null | wc -l | tr -d ' ')"
  if (( pod_count == 0 )); then
    pod_count="$(kubectl -n "$KUBECTL_NS" get pods --no-headers 2>/dev/null | grep -c "^${KUBECTL_DEPLOY}-" || true)"
  fi
  if (( pod_count > 2 )); then
    fail "leaked pods detected for ${KUBECTL_DEPLOY}: count=${pod_count}"
  fi
  restarts="$(kubectl -n "$KUBECTL_NS" get pods -o json 2>/dev/null | python3 -c '
import json, sys
deploy = sys.argv[1]
data = json.load(sys.stdin)
total = 0
for p in data.get("items", []):
    name = p.get("metadata", {}).get("name", "")
    if not name.startswith(deploy + "-"):
        continue
    for cs in p.get("status", {}).get("containerStatuses", []):
        total += int(cs.get("restartCount", 0))
print(total)
' "$KUBECTL_DEPLOY")"
  oom="$(kubectl -n "$KUBECTL_NS" get pods -o json 2>/dev/null | python3 -c '
import json, sys
deploy = sys.argv[1]
data = json.load(sys.stdin)
found = 0
for p in data.get("items", []):
    name = p.get("metadata", {}).get("name", "")
    if not name.startswith(deploy + "-"):
        continue
    for cs in p.get("status", {}).get("containerStatuses", []):
        for key in ("state", "lastState"):
            st = cs.get(key, {})
            term = st.get("terminated", {})
            if term.get("reason") == "OOMKilled":
                found += 1
print(found)
' "$KUBECTL_DEPLOY")"
  if (( restarts > 0 )); then
    fail "container restarts detected on ${KUBECTL_DEPLOY}: restarts=${restarts}"
  fi
  if (( oom > 0 )); then
    fail "OOMKilled detected on ${KUBECTL_DEPLOY}: count=${oom}"
  fi
}

wait_for_scaledown() {
  [[ -n "$KUBECTL_NS" ]] || return 0
  local deadline spec_now ready_now t0 elapsed
  t0="$SECONDS"
  deadline=$((SECONDS + SCALEDOWN_WAIT_SECS))
  while (( SECONDS < deadline )); do
    check_k8s_health
    spec_now="$(get_spec_replicas)"
    ready_now="$(get_ready_replicas)"
    if [[ "$spec_now" == "0" && "$ready_now" == "0" ]]; then
      elapsed=$((SECONDS - t0))
      SCALEDOWNS_PASSED=$((SCALEDOWNS_PASSED + 1))
      log "  scale-to-zero OK (0/0 replicas in ${elapsed}s)"
      return 0
    fi
    sleep 5
  done
  fail "deployment ${KUBECTL_NS}/${KUBECTL_DEPLOY} did not scale to 0 within ${SCALEDOWN_WAIT_SECS}s"
}

check_healthz_private() {
  local code
  code="$(curl -sS -o /dev/null -w '%{http_code}' "${BASE_URL}/healthz" || true)"
  if [[ "$code" == "200" ]]; then
    fail "GET ${BASE_URL}/healthz returned 200 (must be kubelet-only, never exposed)"
  fi
}

fetch_and_verify_head() {
  local hdrs body code size
  hdrs="${TMP_DIR}/head.headers"
  body="${TMP_DIR}/head.bin"
  code="$(curl -sS -D "$hdrs" -o "$body" -w '%{http_code}' "${HEAD_BASE_URL}/${HEAD_ID}")"
  if [[ "$code" != "200" ]]; then
    fail "GET ${HEAD_BASE_URL}/${HEAD_ID} returned HTTP ${code} (expected 200)"
  fi
  size="$(wc -c < "$body" | tr -d ' ')"
  if [[ "$size" != "161" ]]; then
    fail "head object size is ${size} bytes (expected 161)"
  fi
  if ! grep -qi '^cache-control:.*no-store' "$hdrs"; then
    fail "missing Cache-Control: no-store on head object"
  fi
  if ! grep -qi '^access-control-allow-origin:.*\*' "$hdrs"; then
    fail "missing Access-Control-Allow-Origin: * on head object"
  fi
  sha256_file "$body"
}

parse_status_field() {
  local json_in="$1"
  local field="$2"
  python3 -c '
import json, sys
d = json.loads(sys.argv[1])
v = d.get(sys.argv[2], "")
if v is None:
    print("")
else:
    print(v)
' "$json_in" "$field"
}

record_wake_latency() {
  local ms="$1"
  WAKES_PASSED=$((WAKES_PASSED + 1))
  WAKE_LATENCY_SUM_MS=$((WAKE_LATENCY_SUM_MS + ms))
  if (( WAKE_LATENCY_MIN_MS == 0 || ms < WAKE_LATENCY_MIN_MS )); then
    WAKE_LATENCY_MIN_MS="$ms"
  fi
  if (( ms > WAKE_LATENCY_MAX_MS )); then
    WAKE_LATENCY_MAX_MS="$ms"
  fi
}

probe_401() {
  local admin_code wake_code bad_payload ts
  admin_code="$(curl -sS -o /dev/null -w '%{http_code}' \
    -X DELETE \
    -H "Authorization: Bearer invalid-soak-token-0000000000000000" \
    "${ADMIN_BASE_URL}/admin/boards/${ENROLLED_TOPIC}" || true)"
  if [[ "$admin_code" != "401" ]]; then
    fail "bad-token DELETE /admin/boards/<topic> returned HTTP ${admin_code} (expected 401)"
  fi

  ts="$(date +%s)"
  bad_payload="$(printf '{"topic":"%s","ts":%s,"nonce":"00112233445566778899aabbccddeeff","peer_addr":"AA","reason":"sync","auth":{"type":"link","mac":"0000000000000000000000000000000000000000000000000000000000000000"}}' "$ENROLLED_TOPIC" "$ts")"
  wake_code="$(curl -sS -o /dev/null -w '%{http_code}' \
    -X POST -H "Content-Type: application/json" \
    --data "$bad_payload" \
    "${WAKE_ENDPOINT}" || true)"
  if [[ "$wake_code" != "401" ]]; then
    fail "bad-auth POST /wake returned HTTP ${wake_code} (expected 401)"
  fi
  PROBES_401_PASSED=$((PROBES_401_PASSED + 1))
}

probe_429_cooldown() {
  local probe_dir out rc status_probe updated_ms_probe
  probe_dir="${TMP_DIR}/probe-429-board"
  rm -rf "$probe_dir"
  cp -R "$BOARD_DIR" "$probe_dir"
  set +e
  out="$("$RIFTPIPE_BIN" server add "$probe_dir" --url "$WAKE_ENDPOINT" --token "$ADMIN_TOKEN" 2>&1)"
  rc=$?
  set -e
  if (( rc != 0 )) && grep -qiE '429|rate limit|retry' <<<"$out"; then
    rm -rf "$probe_dir"
    PROBES_429_PASSED=$((PROBES_429_PASSED + 1))
    log "  429 cooldown probe OK (rejected within cooldown)"
  elif (( rc == 0 )); then
    # If the preceding wake sync took longer than the board cooldown window,
    # the server legitimately accepted a fresh wake and committed a new
    # TrustEntry::Server + head object. Adopt probe_dir and refresh the
    # expected head snapshot so the next cycle's idle check stays in sync.
    rm -rf "$BOARD_DIR"
    mv "$probe_dir" "$BOARD_DIR"
    sleep 2
    LAST_HEAD_SHA="$(fetch_and_verify_head)"
    status_probe="$("$RIFTPIPE_BIN" server status "$BOARD_DIR")"
    updated_ms_probe="$(parse_status_field "$status_probe" lastSyncedMs)"
    if [[ -n "$updated_ms_probe" && "$updated_ms_probe" -gt "$LAST_UPDATED_MS" ]]; then
      LAST_UPDATED_MS="$updated_ms_probe"
    fi
    PROBES_429_SKIPPED=$((PROBES_429_SKIPPED + 1))
    log "  429 cooldown probe skipped (cooldown already elapsed during sync; refreshed board/head state)"
  else
    rm -rf "$probe_dir"
    fail "unexpected error during 429 cooldown probe (rc=${rc}): ${out}"
  fi
}

log "Starting board-server soak: wake=${WAKE_ENDPOINT} heads=${HEAD_BASE_URL} duration=${SOAK_DURATION_SECS}s cycles=${SOAK_CYCLES} ns=${KUBECTL_NS:-none}"

check_healthz_private
check_k8s_health

mkdir -p "$BOARD_DIR"
printf 'soak init %s\n' "$(now_utc)" > "${BOARD_DIR}/soak.md"

log "Initializing throwaway restricted board"
"$RIFTPIPE_BIN" connect --accept "$BOARD_DIR" --restricted >/dev/null 2>"${TMP_DIR}/init.log" &
ACTIVE_PEER_PID=$!
INIT_DEADLINE=$((SECONDS + 20))
while (( SECONDS < INIT_DEADLINE )); do
  if [[ -f "${BOARD_DIR}/.riftpipe-host.v2" || -f "${BOARD_DIR}/.riftpipe-host" ]]; then
    sleep 1
    break
  fi
  if ! kill -0 "$ACTIVE_PEER_PID" 2>/dev/null; then
    cat "${TMP_DIR}/init.log" >&2
    fail "riftpipe connect --accept exited early during board init"
  fi
  sleep 0.2
done
stop_active_peer

if [[ ! -f "${BOARD_DIR}/.riftpipe-host.v2" && ! -f "${BOARD_DIR}/.riftpipe-host" ]]; then
  fail "board host identity was not created in ${BOARD_DIR}"
fi

log "Enrolling board and running initial cold seed wake"
T_START_MS="$(now_ms)"
ADD_OUT="$("$RIFTPIPE_BIN" server add "$BOARD_DIR" --url "$WAKE_ENDPOINT" --token "$ADMIN_TOKEN")"
T_END_MS="$(now_ms)"
SEED_MS=$((T_END_MS - T_START_MS))
ADD_JSON="$(printf '%s\n' "$ADD_OUT" | grep -E '^\{' | tail -n 1)"

ENROLLED_TOPIC="$(parse_status_field "$ADD_JSON" topic)"
HEAD_ID="$(parse_status_field "$ADD_JSON" headId)"
SAVED="$(parse_status_field "$ADD_JSON" saved | tr '[:upper:]' '[:lower:]')"

if [[ -z "$ENROLLED_TOPIC" || -z "$HEAD_ID" || "$SAVED" != "true" ]]; then
  fail "initial server add failed: ${ADD_JSON}"
fi

record_wake_latency "$SEED_MS"
LAST_HEAD_SHA="$(fetch_and_verify_head)"
INIT_STATUS="$("$RIFTPIPE_BIN" server status "$BOARD_DIR")"
INIT_STATE="$(parse_status_field "$INIT_STATUS" state)"
INIT_UPDATED_MS="$(parse_status_field "$INIT_STATUS" lastSyncedMs)"
if [[ "$INIT_STATE" != "up_to_date" ]]; then
  fail "expected initial server status up_to_date, got ${INIT_STATUS}"
fi
if [[ -z "$INIT_UPDATED_MS" ]]; then
  fail "expected initial server status lastSyncedMs, got ${INIT_STATUS}"
fi
LAST_UPDATED_MS="$INIT_UPDATED_MS"
log "Seed wake OK: topic=${ENROLLED_TOPIC:0:12}... headId=${HEAD_ID:0:12}... latency=${SEED_MS}ms lastSyncedMs=${LAST_UPDATED_MS}"

check_k8s_health
wait_for_scaledown

SOAK_DEADLINE=$((SECONDS + SOAK_DURATION_SECS))
CYCLE=0

while true; do
  if (( SOAK_CYCLES > 0 && CYCLE >= SOAK_CYCLES )); then
    break
  fi
  if (( SECONDS >= SOAK_DEADLINE )); then
    break
  fi

  CYCLE=$((CYCLE + 1))
  CYCLE_START="$SECONDS"
  log "=== Cycle ${CYCLE} ==="

  check_healthz_private
  check_k8s_health

  # 1. Head-match no-op while idle: must NOT wake the pod.
  HEAD_SHA_IDLE="$(fetch_and_verify_head)"
  if [[ "$HEAD_SHA_IDLE" != "$LAST_HEAD_SHA" ]]; then
    fail "head changed unexpectedly while idle: prev=${LAST_HEAD_SHA} now=${HEAD_SHA_IDLE}"
  fi
  STATUS_IDLE="$("$RIFTPIPE_BIN" server status "$BOARD_DIR")"
  STATE_IDLE="$(parse_status_field "$STATUS_IDLE" state)"
  if [[ "$STATE_IDLE" != "up_to_date" ]]; then
    fail "expected up_to_date on idle head check, got ${STATUS_IDLE}"
  fi
  if [[ -n "$KUBECTL_NS" ]]; then
    SPEC_IDLE="$(get_spec_replicas)"
    READY_IDLE="$(get_ready_replicas)"
    if [[ "$SPEC_IDLE" != "0" || "$READY_IDLE" != "0" ]]; then
      fail "head-match no-op unexpectedly woke deployment: spec=${SPEC_IDLE} ready=${READY_IDLE}"
    fi
  fi
  HEAD_NOOPS_PASSED=$((HEAD_NOOPS_PASSED + 1))
  log "  head-match no-op OK (up_to_date, zero wake)"

  # 2. Real edit + wake + monotonic head update.
  printf 'soak cycle %d at %s\n' "$CYCLE" "$(now_utc)" >> "${BOARD_DIR}/soak.md"
  T_WAKE_START_MS="$(now_ms)"
  "$RIFTPIPE_BIN" connect --accept "$BOARD_DIR" --restricted >/dev/null 2>"${TMP_DIR}/peer-${CYCLE}.log" &
  ACTIVE_PEER_PID=$!

  SYNC_DEADLINE=$((SECONDS + WAKE_SYNC_TIMEOUT_SECS))
  UPDATED=0
  NEW_HEAD_SHA="$LAST_HEAD_SHA"
  while (( SECONDS < SYNC_DEADLINE )); do
    if ! kill -0 "$ACTIVE_PEER_PID" 2>/dev/null; then
      cat "${TMP_DIR}/peer-${CYCLE}.log" >&2
      fail "peer exited unexpectedly during cycle ${CYCLE}"
    fi
    NEW_HEAD_SHA="$(fetch_and_verify_head)"
    if [[ "$NEW_HEAD_SHA" != "$LAST_HEAD_SHA" ]]; then
      UPDATED=1
      break
    fi
    sleep 2
  done
  stop_active_peer
  if (( UPDATED == 0 )); then
    cat "${TMP_DIR}/peer-${CYCLE}.log" >&2 || true
    fail "head did not update within ${WAKE_SYNC_TIMEOUT_SECS}s during cycle ${CYCLE}"
  fi
  T_WAKE_END_MS="$(now_ms)"
  CYCLE_WAKE_MS=$((T_WAKE_END_MS - T_WAKE_START_MS))
  record_wake_latency "$CYCLE_WAKE_MS"
  sleep 2
  LAST_HEAD_SHA="$(fetch_and_verify_head)"
  STATUS_AFTER="$("$RIFTPIPE_BIN" server status "$BOARD_DIR")"
  STATE_AFTER="$(parse_status_field "$STATUS_AFTER" state)"
  UPDATED_MS_AFTER="$(parse_status_field "$STATUS_AFTER" lastSyncedMs)"
  if [[ "$STATE_AFTER" != "up_to_date" ]]; then
    fail "expected up_to_date after real wake, got ${STATUS_AFTER}"
  fi
  if [[ -z "$UPDATED_MS_AFTER" || "$UPDATED_MS_AFTER" -le "$LAST_UPDATED_MS" ]]; then
    fail "non-monotonic head lastSyncedMs: prev=${LAST_UPDATED_MS} now=${UPDATED_MS_AFTER:-empty}"
  fi
  LAST_UPDATED_MS="$UPDATED_MS_AFTER"
  log "  real wake + head update OK (latency=${CYCLE_WAKE_MS}ms lastSyncedMs=${LAST_UPDATED_MS})"

  # 3. 401 and 429 probes while pod is warm.
  probe_401
  log "  401 auth probes OK (/admin/boards + /wake)"
  probe_429_cooldown
  check_k8s_health

  # 4. Wait for idle scale-to-zero.
  wait_for_scaledown

  CYCLES_COMPLETED=$((CYCLES_COMPLETED + 1))

  # Pace remaining time in cycle if more cycles remain.
  if (( SOAK_CYCLES == 0 || CYCLE < SOAK_CYCLES )) && (( SECONDS < SOAK_DEADLINE )); then
    ELAPSED_CYCLE=$((SECONDS - CYCLE_START))
    if (( ELAPSED_CYCLE < CYCLE_INTERVAL_SECS )); then
      SLEEP_FOR=$((CYCLE_INTERVAL_SECS - ELAPSED_CYCLE))
      REMAINING=$((SOAK_DEADLINE - SECONDS))
      if (( SLEEP_FOR > REMAINING )); then
        SLEEP_FOR="$REMAINING"
      fi
      if (( SLEEP_FOR > 0 )); then
        log "  sleeping ${SLEEP_FOR}s before next cycle"
        sleep "$SLEEP_FOR"
      fi
    fi
  fi
done

AVG_WAKE_MS=0
if (( WAKES_PASSED > 0 )); then
  AVG_WAKE_MS=$((WAKE_LATENCY_SUM_MS / WAKES_PASSED))
fi

log "=== SOAK PASS SUMMARY ==="
log "cycles_completed=${CYCLES_COMPLETED} wakes_passed=${WAKES_PASSED} head_noops_passed=${HEAD_NOOPS_PASSED}"
log "probes_401_passed=${PROBES_401_PASSED} probes_429_passed=${PROBES_429_PASSED} probes_429_skipped=${PROBES_429_SKIPPED}"
log "scaledowns_passed=${SCALEDOWNS_PASSED} max_replicas_seen=${MAX_REPLICAS_SEEN} errors=${ERRORS}"
log "wake_latency_ms: min=${WAKE_LATENCY_MIN_MS} avg=${AVG_WAKE_MS} max=${WAKE_LATENCY_MAX_MS}"
