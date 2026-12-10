#!/usr/bin/env bash
# deploy/ci/quarantine.sh rust-filter | e2e-list — reads deploy/ci/quarantine.txt (docs/ci.md → Quarantine).
#   rust-filter  a nextest filterset that excludes the quarantined Rust tests (prints nothing when there are none)
#   e2e-list     the quarantined e2e spec names, one per line
set -euo pipefail
Q="$(cd "$(dirname "$0")" && pwd)/quarantine.txt"
case "${1:-}" in
  rust-filter)
    awk '!/^[[:space:]]*(#|$)/ && $1 == "rust" { printf "%s(binary_id(=%s) and test(=%s))", (n++ ? " or " : ""), $2, $3 }
         END { if (n) printf "\n" }' "$Q" | sed 's/^\(..*\)$/not (\1)/' ;;
  e2e-list)
    awk '!/^[[:space:]]*(#|$)/ && $1 == "e2e" { print $3 }' "$Q" ;;
  *) echo "usage: $0 rust-filter|e2e-list" >&2; exit 2 ;;
esac
