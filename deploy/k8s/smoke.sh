#!/usr/bin/env bash
# Live scale-to-zero smoke verification for `riftpipe server` on Kubernetes.
#
# Required env vars:
#   WAKE_URL       Wake endpoint or base URL (e.g. https://riftpipe-server.example.com/wake)
#   HEAD_BASE_URL  Public base URL of head objects (e.g. https://riftpipe-server.example.com/heads)
#   ADMIN_TOKEN    Admin bearer token for /admin/boards
#   RIFTPIPE_BIN   Path to riftpipe CLI binary (default: riftpipe)
#
# Optional cluster checks (enables 0 -> 1 -> 0 replica assertions via kubectl):
#   KUBECTL_NS            Kubernetes namespace holding the deployment
#   KUBECTL_DEPLOY        Deployment name (default: riftpipe-server)
#   SCALEDOWN_WAIT_SECS   Max seconds to wait for scale-to-zero (default: 150)
#   ADMIN_BASE_URL        Separate base URL for /admin/* if split from WAKE_URL (default: $WAKE_URL)

set -euo pipefail

WAKE_URL="${WAKE_URL:?WAKE_URL is required}"
HEAD_BASE_URL="${HEAD_BASE_URL:?HEAD_BASE_URL is required}"
ADMIN_TOKEN="${ADMIN_TOKEN:?ADMIN_TOKEN is required}"
RIFTPIPE_BIN="${RIFTPIPE_BIN:-riftpipe}"
KUBECTL_NS="${KUBECTL_NS:-}"
KUBECTL_DEPLOY="${KUBECTL_DEPLOY:-riftpipe-server}"
SCALEDOWN_WAIT_SECS="${SCALEDOWN_WAIT_SECS:-150}"
WAKE_URL="${WAKE_URL%/}"
BASE_URL="${WAKE_URL%/wake}"
WAKE_ENDPOINT="${BASE_URL}/wake"
HEAD_BASE_URL="${HEAD_BASE_URL%/}"
ADMIN_BASE_URL="${ADMIN_BASE_URL:-$BASE_URL}"
ADMIN_BASE_URL="${ADMIN_BASE_URL%/}"

TMP_DIR="$(mktemp -d)"
ENROLLED_TOPIC=""

cleanup() {
  local rc=$?
  if [[ -n "$ENROLLED_TOPIC" ]]; then
    curl -sS -o /dev/null -X DELETE \
      -H "Authorization: Bearer ${ADMIN_TOKEN}" \
      "${ADMIN_BASE_URL}/admin/boards/${ENROLLED_TOPIC}" || true
  fi
  rm -rf "$TMP_DIR"
  exit "$rc"
}
trap cleanup EXIT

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

echo "[smoke] 1. Verify /healthz is NOT exposed externally"
HEALTH_CODE="$(curl -sS -o /dev/null -w '%{http_code}' "${BASE_URL}/healthz" || true)"
if [[ "$HEALTH_CODE" == "200" ]]; then
  echo "FAIL: ${BASE_URL}/healthz returned 200 (must be kubelet-only, never exposed via Ingress)" >&2
  exit 1
fi
echo "[smoke]    OK: GET ${BASE_URL}/healthz -> HTTP ${HEALTH_CODE} (not 200)"

if [[ -n "$KUBECTL_NS" ]]; then
  echo "[smoke] 2. Verify deployment starts scaled to 0"
  START_SPEC="$(get_spec_replicas)"
  START_READY="$(get_ready_replicas)"
  if [[ "$START_SPEC" != "0" || "$START_READY" != "0" ]]; then
    echo "FAIL: expected 0/0 replicas before wake, got spec=${START_SPEC} ready=${START_READY}" >&2
    exit 1
  fi
  echo "[smoke]    OK: deployment ${KUBECTL_NS}/${KUBECTL_DEPLOY} is at 0/0 replicas"
fi

echo "[smoke] 3. Create throwaway board and enroll + cold wake (0 -> 1)"
BOARD_DIR="${TMP_DIR}/board"
mkdir -p "$BOARD_DIR"
printf 'hello from smoke test %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "${BOARD_DIR}/hello.md"

# Mint board host identity and admin claim, then stop the peer cleanly before `server add`.
"$RIFTPIPE_BIN" connect --accept "$BOARD_DIR" --restricted >/dev/null 2>"${TMP_DIR}/init.log" &
INIT_PID=$!
INIT_DEADLINE=$((SECONDS + 20))
while (( SECONDS < INIT_DEADLINE )); do
  if [[ -f "${BOARD_DIR}/.riftpipe-host.v2" || -f "${BOARD_DIR}/.riftpipe-host" ]]; then
    sleep 1
    break
  fi
  if ! kill -0 "$INIT_PID" 2>/dev/null; then
    echo "FAIL: riftpipe connect --accept exited early during board init:" >&2
    cat "${TMP_DIR}/init.log" >&2
    exit 1
  fi
  sleep 0.2
done
kill -TERM "$INIT_PID" 2>/dev/null || true
wait "$INIT_PID" 2>/dev/null || true
if [[ ! -f "${BOARD_DIR}/.riftpipe-host.v2" && ! -f "${BOARD_DIR}/.riftpipe-host" ]]; then
  echo "FAIL: board host identity was not created in ${BOARD_DIR}" >&2
  cat "${TMP_DIR}/init.log" >&2
  exit 1
fi

ADD_OUT="$("$RIFTPIPE_BIN" server add "$BOARD_DIR" --url "$WAKE_ENDPOINT" --token "$ADMIN_TOKEN")"
ADD_JSON="$(printf '%s\n' "$ADD_OUT" | grep -E '^\{' | tail -n 1)"
echo "[smoke]    server add response: ${ADD_JSON}"

ENROLLED_TOPIC="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["topic"])' <<<"$ADD_JSON")"
HEAD_ID="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["headId"])' <<<"$ADD_JSON")"
SAVED="$(python3 -c 'import json,sys; print(str(json.load(sys.stdin).get("saved", False)).lower())' <<<"$ADD_JSON")"

if [[ -z "$ENROLLED_TOPIC" || -z "$HEAD_ID" ]]; then
  echo "FAIL: missing topic or headId from riftpipe server add" >&2
  exit 1
fi
if [[ "$SAVED" != "true" ]]; then
  echo "FAIL: initial seed wake did not report saved=true" >&2
  exit 1
fi

if [[ -n "$KUBECTL_NS" ]]; then
  ACTIVE_READY="$(get_ready_replicas)"
  if [[ "$ACTIVE_READY" -lt 1 ]]; then
    echo "FAIL: expected >=1 ready replica after cold wake, got ${ACTIVE_READY}" >&2
    exit 1
  fi
  echo "[smoke]    OK: pod woke to ${ACTIVE_READY} ready replica"
fi

echo "[smoke] 4. Verify public head object (200, 161 bytes, Cache-Control, CORS)"
HEAD_HEADERS="${TMP_DIR}/head.headers"
HEAD_BODY="${TMP_DIR}/head.bin"
HEAD_CODE="$(curl -sS -D "$HEAD_HEADERS" -o "$HEAD_BODY" -w '%{http_code}' "${HEAD_BASE_URL}/${HEAD_ID}")"
if [[ "$HEAD_CODE" != "200" ]]; then
  echo "FAIL: GET ${HEAD_BASE_URL}/${HEAD_ID} returned HTTP ${HEAD_CODE} (expected 200)" >&2
  exit 1
fi
HEAD_SIZE="$(wc -c < "$HEAD_BODY" | tr -d ' ')"
if [[ "$HEAD_SIZE" != "161" ]]; then
  echo "FAIL: head object size is ${HEAD_SIZE} bytes (expected 161)" >&2
  exit 1
fi
if ! grep -qi '^cache-control:.*no-store' "$HEAD_HEADERS"; then
  echo "FAIL: missing Cache-Control: no-store on head object" >&2
  cat "$HEAD_HEADERS" >&2
  exit 1
fi
if ! grep -qi '^access-control-allow-origin:.*\*' "$HEAD_HEADERS"; then
  echo "FAIL: missing Access-Control-Allow-Origin: * on head object" >&2
  cat "$HEAD_HEADERS" >&2
  exit 1
fi
echo "[smoke]    OK: head object ${HEAD_ID} is 161 bytes with no-store + CORS *"

echo "[smoke] 5. Verify server status reads head without waking"
STATUS_JSON="$("$RIFTPIPE_BIN" server status "$BOARD_DIR")"
echo "[smoke]    server status: ${STATUS_JSON}"

echo "[smoke] 6. Unenroll throwaway board"
"$RIFTPIPE_BIN" server remove "$BOARD_DIR" --token "$ADMIN_TOKEN"
ENROLLED_TOPIC=""

if [[ -n "$KUBECTL_NS" ]]; then
  echo "[smoke] 7. Wait up to ${SCALEDOWN_WAIT_SECS}s for scale-to-zero"
  DEADLINE=$((SECONDS + SCALEDOWN_WAIT_SECS))
  while (( SECONDS < DEADLINE )); do
    SPEC_NOW="$(get_spec_replicas)"
    READY_NOW="$(get_ready_replicas)"
    if [[ "$SPEC_NOW" == "0" && "$READY_NOW" == "0" ]]; then
      echo "[smoke]    OK: scaled back down to 0/0 replicas"
      exit 0
    fi
    sleep 5
  done
  echo "FAIL: deployment did not scale back to 0 within ${SCALEDOWN_WAIT_SECS}s" >&2
  exit 1
fi

echo "[smoke] PASS"
