#!/usr/bin/env bash
# Subtasks + click-to-edit e2e: task checkboxes, progress, staleness, click to edit (subtasks.mjs)
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"; cd "$ROOT"
PORT=8173
export CC_wasm32_unknown_unknown="${CC_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/clang}"
export AR_wasm32_unknown_unknown="${AR_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/llvm-ar}"
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/wasm && wasm-pack build --target web --out-dir pkg ) >/tmp/rc-wasm.log 2>&1 || { echo "wasm build failed"; tail -8 /tmp/rc-wasm.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban && deno task build ) >/tmp/rc-build.log 2>&1 || { echo "bundle build failed"; tail -10 /tmp/rc-build.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/e2e && [ -d node_modules ] || { npm install --no-audit --no-fund && npx playwright install chromium; } ) >/tmp/rc-npm.log 2>&1 || { echo "npm install failed"; tail -8 /tmp/rc-npm.log; exit 1; }
( cd projects/kanban && exec deno run -A npm:vite preview --port $PORT --strictPort ) >/tmp/rc-preview.log 2>&1 &
PREVIEW=$!; trap 'kill "$PREVIEW" 2>/dev/null; wait "$PREVIEW" 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$PORT/" >/dev/null 2>&1 && break; sleep 0.2; done
curl -fsS "http://127.0.0.1:$PORT/" >/dev/null 2>&1 || { echo "vite preview did not start"; tail -20 /tmp/rc-preview.log; exit 1; }
fail=0
( cd projects/kanban/e2e && PORT=$PORT node subtasks.mjs ) || fail=1
echo "== exit: $fail =="; exit $fail
