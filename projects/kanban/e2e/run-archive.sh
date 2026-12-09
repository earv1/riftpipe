#!/usr/bin/env bash
# Archive e2e: Archive done cards, the archive page (search, reload), the read-only card and its links, Reopen (archive.mjs)
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"; cd "$ROOT"
PORT=8179
export CC_wasm32_unknown_unknown="${CC_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/clang}"
export AR_wasm32_unknown_unknown="${AR_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/llvm-ar}"
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/wasm && wasm-pack build --target web --out-dir pkg ) >/tmp/ar-wasm.log 2>&1 || { echo "wasm build failed"; tail -8 /tmp/ar-wasm.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban && deno task build ) >/tmp/ar-build.log 2>&1 || { echo "bundle build failed"; tail -10 /tmp/ar-build.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/e2e && [ -d node_modules ] || { npm install --no-audit --no-fund && npx playwright install chromium; } ) >/tmp/ar-npm.log 2>&1 || { echo "npm install failed"; tail -8 /tmp/ar-npm.log; exit 1; }
( cd projects/kanban && deno run -A npm:vite preview --port $PORT --strictPort ) >/tmp/ar-preview.log 2>&1 &
PREVIEW=$!; trap 'kill $PREVIEW 2>/dev/null' EXIT
for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$PORT/" >/dev/null 2>&1 && break; sleep 0.2; done
fail=0
( cd projects/kanban/e2e && PORT=$PORT node archive.mjs ) || fail=1
echo "== exit: $fail =="; exit $fail
