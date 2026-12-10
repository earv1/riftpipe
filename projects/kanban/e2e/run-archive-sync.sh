#!/usr/bin/env bash
# Archive vs a late edit over the real mesh: browser A hosts, the CLI joins; the CLI goes offline, edits the
# Done card's card.md and adds a comment; A archives; the CLI comes back. See archive-sync.mjs.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT"
PORT="${PORT:-8180}"
NDIR="$(mktemp -d)"
export CC_wasm32_unknown_unknown="${CC_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/clang}"
export AR_wasm32_unknown_unknown="${AR_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/llvm-ar}"

echo "== build wasm + bundle + native =="
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/wasm && wasm-pack build --target web --out-dir pkg ) >/tmp/arch-wasm.log 2>&1 || { echo "wasm build failed"; tail -8 /tmp/arch-wasm.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban && deno task build ) >/tmp/arch-build.log 2>&1 || { echo "bundle build failed"; tail -10 /tmp/arch-build.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/e2e && [ -d node_modules ] || { npm install --no-audit --no-fund && npx playwright install chromium; } ) >/tmp/arch-npm.log 2>&1 || { echo "npm install failed"; tail -8 /tmp/arch-npm.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || cargo build --quiet --bin riftpipe || exit 1

echo "== serve dist on $PORT =="
# Another checkout's preview on this port would silently serve ITS bundle.
if curl -fsS "http://127.0.0.1:$PORT/" >/dev/null 2>&1; then echo "port $PORT is already serving — rerun with PORT=<free port>"; exit 1; fi
( cd projects/kanban && deno run -A npm:vite preview --port $PORT --strictPort ) >/tmp/arch-preview.log 2>&1 &
PREVIEW=$!
trap 'kill $PREVIEW 2>/dev/null; rm -rf "$NDIR"' EXIT
for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$PORT/" >/dev/null 2>&1 && break; sleep 0.2; done

echo "== browser A hosts, the CLI joins; archive vs a late edit =="
( cd projects/kanban/e2e && PORT=$PORT NDIR="$NDIR" BIN="$ROOT/target/debug/riftpipe" node archive-sync.mjs )
RESULT=$?
echo "== exit: $RESULT =="
exit $RESULT
