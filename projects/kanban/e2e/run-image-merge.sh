#!/usr/bin/env bash
# A kanban PNG attachment merges tiles between a browser and the CLI over the real
# iroh mesh: browser A hosts, the CLI joins the share link; the CLI's copy and A's
# re-upload edit different 64×64 tiles concurrently and both edits survive on both.
# See image-merge.mjs. SHOTS=<dir> saves screenshots.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
cd "$ROOT"
PORT="${PORT:-8163}"
NDIR="$(mktemp -d)"
export CC_wasm32_unknown_unknown="${CC_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/clang}"
export AR_wasm32_unknown_unknown="${AR_wasm32_unknown_unknown:-$(brew --prefix llvm)/bin/llvm-ar}"

echo "== build wasm + bundle + native =="
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/wasm && wasm-pack build --target web --out-dir pkg ) >/tmp/imgmerge-wasm.log 2>&1 || { echo "wasm build failed"; tail -8 /tmp/imgmerge-wasm.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban && deno task build ) >/tmp/imgmerge-build.log 2>&1 || { echo "bundle build failed"; tail -10 /tmp/imgmerge-build.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || ( cd projects/kanban/e2e && [ -d node_modules ] || { npm install --no-audit --no-fund && npx playwright install chromium; } ) >/tmp/imgmerge-npm.log 2>&1 || { echo "npm install failed"; tail -8 /tmp/imgmerge-npm.log; exit 1; }
[ -n "${E2E_PREBUILT:-}" ] || cargo build --quiet --bin riftpipe || exit 1

echo "== serve dist on $PORT =="
# Another checkout's preview on this port would silently serve ITS bundle.
if curl -fsS "http://127.0.0.1:$PORT/" >/dev/null 2>&1; then echo "port $PORT is already serving — rerun with PORT=<free port>"; exit 1; fi
( cd projects/kanban && deno run -A npm:vite preview --port $PORT --strictPort ) >/tmp/imgmerge-preview.log 2>&1 &
PREVIEW=$!
trap 'kill $PREVIEW 2>/dev/null; rm -rf "$NDIR"' EXIT
for _ in $(seq 1 50); do curl -fsS "http://127.0.0.1:$PORT/" >/dev/null 2>&1 && break; sleep 0.2; done

echo "== browser A hosts, the CLI joins; concurrent PNG tile edits =="
( cd projects/kanban/e2e && PORT=$PORT NDIR="$NDIR" BIN="$ROOT/target/debug/riftpipe" SHOTS="${SHOTS:-}" node image-merge.mjs )
RESULT=$?
echo "== exit: $RESULT =="
exit $RESULT
