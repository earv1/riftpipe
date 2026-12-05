#!/usr/bin/env bash
# deploy/ci/wasm-opt-cached.sh <file.wasm> — wasm-opt -O in place (what wasm-pack does by default), cached by the
# input's sha256 in $WASM_OPT_CACHE (default /cache/wasm-opt, a shared volume on hal). Use after
# `wasm-pack build --no-opt`: an unchanged raw wasm (a TS-only change) costs a copy instead of ~25 s.
set -euo pipefail
F="${1:?usage: $0 <file.wasm>}"; C="${WASM_OPT_CACHE:-/cache/wasm-opt}"; mkdir -p "$C"
H="$(sha256sum "$F" | cut -c1-64)"
if [ -f "$C/$H.wasm" ]; then
  cp "$C/$H.wasm" "$F"; echo "[wasm-opt] cache hit ${H:0:12}"; exit 0
fi
echo "[wasm-opt] cache miss ${H:0:12}: optimizing"
wasm-opt -O --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext --enable-mutable-globals \
  "$F" -o "$F.opt"
cp "$F.opt" "$C/$H.wasm.tmp.$$" && mv "$C/$H.wasm.tmp.$$" "$C/$H.wasm"
mv "$F.opt" "$F"
# Keep the 20 newest results.
ls -t "$C"/*.wasm 2>/dev/null | tail -n +21 | xargs -r rm -f
