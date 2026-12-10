#!/usr/bin/env bash
# The general-access dial in browsers + the CLI over the real mesh: a viewer board
# is read-only for link-holders (UI and lib), "Ask to edit" + approve makes one a
# writer, Restricted rotates and blinds them, Editor lets them write; a CLI
# link-holder on a browser board and a browser link-holder on a CLI board.
# See access-dial.mjs. SHOTS=<dir> saves screenshots of each mode.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT"
PORT=8144
WORK="$(mktemp -d)"
export CC_wasm32_unknown_unknown="${CC_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/clang}"
export AR_wasm32_unknown_unknown="${AR_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/llvm-ar}"

echo "== build wasm + bundle + native =="
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/wasm && wasm-pack build --target web --out-dir pkg ) >/tmp/rad-wasm.log 2>&1 || { echo "wasm build failed"; tail -8 /tmp/rad-wasm.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban && deno task build ) >/tmp/rad-build.log 2>&1 || { echo "bundle build failed"; tail -10 /tmp/rad-build.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/e2e && [ -d node_modules ] || { npm install --no-audit --no-fund && npx playwright install chromium; } ) >/tmp/rad-npm.log 2>&1 || { echo "npm install failed"; tail -8 /tmp/rad-npm.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || cargo build --quiet --bin riftpipe || exit 1

echo "== serve dist on $PORT =="
( cd projects/kanban && deno run -A npm:vite preview --port $PORT --strictPort ) >/tmp/rad-preview.log 2>&1 &
PREVIEW=$!
trap 'kill $PREVIEW 2>/dev/null; rm -rf "$WORK"' EXIT
for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$PORT/" >/dev/null 2>&1 && break; sleep 0.2; done

echo "== access dial: browser owner + browser/CLI link-holders, CLI owner + browser link-holder =="
( cd projects/kanban/e2e && PORT=$PORT WORK="$WORK" BIN="$ROOT/target/debug/riftpipe" SHOTS="${SHOTS:-}" node access-dial.mjs )
RESULT=$?
echo "== exit: $RESULT =="
exit $RESULT
