#!/usr/bin/env bash
# Verify hal-check's slot volume labels and marks (deploy/hal-check.sh, deploy/hal-check-mark.sh) and the merged-branch
# cleanup (deploy/hal-volumes.sh) against a mock Docker that keeps volumes in a temp dir; no daemon, lease or network.
set -euo pipefail
DEPLOY="$(cd "$(dirname "$0")/.." && pwd)"
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
mkdir -p "$T/bin" "$T/store"
# The mock daemon: $T/store/<context>/<volume>/{labels,refs,data/}. labels: k=v lines; refs: containers referencing it.
cat >"$T/bin/docker" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$1 $2" == 'context inspect' ]]; then [[ "$2 $3" == 'inspect nas' && "${NO_NAS_CONTEXT:-0}" == 0 ]]; exit; fi
[[ "$1" == --context ]]; S="$MOCK_STORE/$2"; shift 2; mkdir -p "$S"
label() { sed -n "s/^$2=//p" "$S/$1/labels"; }
case "$1 ${2:-}" in
  'volume ls')
    shift 2; filters=() format='{{.Name}}'
    while [ $# -gt 0 ]; do
      case "$1" in -q) ;; --filter) filters+=("$2"); shift ;; --format) format=$2; shift ;; esac; shift
    done
    for dir in "$S"/*/; do
      [ -d "$dir" ] || continue; v=$(basename "$dir") ok=1
      for f in ${filters[@]+"${filters[@]}"}; do
        case "$f" in
          dangling=true) [ "$(cat "$dir/refs")" = 0 ] || ok=0 ;;
          label=*=*) kv=${f#label=}; grep -qxF -- "$kv" "$dir/labels" || ok=0 ;;
          label=*) grep -q "^${f#label=}=" "$dir/labels" || ok=0 ;;
        esac
      done
      [ "$ok" = 1 ] || continue
      case "$format" in
        '{{.Name}}') echo "$v" ;;
        '{{.Label "'*'"}}') k=${format#'{{.Label "'}; label "$v" "${k%'"}}'}" ;;
      esac
    done ;;
  'volume inspect') shift 2; for v; do [ -d "$S/$v" ]; done ;;
  'volume create')
    shift 2; labels=()
    while [ $# -gt 1 ]; do [ "$1" = --label ] && labels+=("$2") && shift; shift; done
    [ -d "$S/$1" ] && exit 0   # Docker keeps an existing volume, labels and all
    mkdir -p "$S/$1/data"; echo 0 >"$S/$1/refs"; printf '%s\n' ${labels[@]+"${labels[@]}"} >"$S/$1/labels"
    echo "create $1" >>"$MOCK_STORE/log" ;;
  'volume rm')
    [ "$(cat "$S/$3/refs")" = 0 ] && [ "$3" != "${MOCK_RM_REFUSE:-}" ] || { echo "volume is in use" >&2; exit 1; }
    rm -rf "${S:?}/$3"; echo "rm $3" >>"$MOCK_STORE/log" ;;
  'image ls') [ "${MOCK_NO_IMAGE:-0}" = 1 ] || echo riftpipe-dev:abc ;;
  'image inspect'*|'rm -f') ;;
  'run --rm')
    if [ "$3" = --network ]; then   # hal-volumes.sh reading a source volume's marks: -v <volume>:/v:ro <image> sh -c <script>
      src=${6%%:*}; script=${10}; sh -c "${script//\/v\//$S/$src/data/}"; exit
    fi
    # hal-check.sh's run: mount its volumes under $S/root as -v says, then run only the mark command of its script.
    cat >/dev/null; root="$MOCK_STORE-root"; rm -rf "$root"; mkdir -p "$root"
    for a; do
      case "$a" in riftpipe-*:/*)
        v=${a%%:*} p=${a#*:}
        [ -d "$S/$v" ] || { mkdir -p "$S/$v/data"; echo 0 >"$S/$v/refs"; : >"$S/$v/labels"; }   # docker run creates it, unlabelled
        mkdir -p "$(dirname "$root$p")"; ln -sfn "$S/$v/data" "$root$p" ;;
      esac
    done
    inner=${!#}
    case "$inner" in *hal-check-mark*) ;; *) exit 0 ;; esac
    mark=${inner#*/tmp/in/ /src/ >\&2 && }; mark=${mark%% && cd /src && *}
    eval "$(sed -e "s# /src# $root/src#g" -e "s# /cache# $root/cache#g" <<<"$mark")" ;;
  *) echo "mock docker: unexpected: $*" >&2; exit 1 ;;
esac
EOF
# gh pr list --head <branch> --state merged …: prints the epoch in $MOCK_MERGED ("<branch> <epoch>" lines), if any.
cat >"$T/bin/gh" <<'EOF'
#!/usr/bin/env bash
[ "${MOCK_GH_FAIL:-0}" = 0 ] || exit 1
[[ "$1 $2 $3" == 'pr list --head' ]] && awk -v b="$4" '$1 == b { print $2 }' "$MOCK_MERGED"
EOF
chmod +x "$T/bin/docker" "$T/bin/gh"
export PATH="$T/bin:$PATH" MOCK_STORE="$T/store" MOCK_MERGED="$T/merged" BUILDQ=0 HAL_TARGET=hal
unset HAL_SLOT HAL_NETWORK BUILDQ_LEASE BUILDQ_NODE BUILDQ_DEADLINE NO_NAS_CONTEXT MOCK_RM_REFUSE MOCK_NO_IMAGE MOCK_GH_FAIL
: >"$T/merged"

fail() { echo "FAIL: $*" >&2; exit 1; }
SLOT_VOLUMES=(src target-root target-web target-kwasm target-release)
vol() { echo "$T/store/$1/$2"; }   # vol <context> <volume>: its mock dir

# ---- hal-check: labels at creation, marks on every run ----
for b in feat/one feat/two; do
  mkdir -p "$T/co-${b#feat/}"; git -C "$T/co-${b#feat/}" init -q -b "$b"; echo x >"$T/co-${b#feat/}/f"
done
now=$(date +%s)
HAL_SLOT=s1 "$DEPLOY/hal-check.sh" "$T/co-one" -- true
for v in "${SLOT_VOLUMES[@]}"; do
  d=$(vol hal "riftpipe-$v-s1")
  [ "$(sort "$d/labels")" = $'riftpipe.hal-check.branch=feat/one\nriftpipe.hal-check.slot=s1' ] || fail "labels of $v: $(cat "$d/labels")"
  [ "$(cat "$d/data/.hal-check-used")" -ge "$now" ] || fail "no last-used mark in $v"
done
[ "$(cat "$(vol hal riftpipe-src-s1)/data/.hal-check-branches")" = feat/one ] || fail 'branches after the first run'
[ "$(sort "$T/store/log")" = "$(printf 'create riftpipe-%s-s1\n' "${SLOT_VOLUMES[@]}" | sort)" ] || fail "created: $(cat "$T/store/log")"
echo 'PASS: a HAL_SLOT run creates its five volumes labelled with slot and branch, and marks them used'

for v in "${SLOT_VOLUMES[@]}"; do echo 1000 >"$(vol hal "riftpipe-$v-s1")/data/.hal-check-used"; done
: >"$T/store/log"
HAL_SLOT=s1 "$DEPLOY/hal-check.sh" "$T/co-one" -- true
for v in "${SLOT_VOLUMES[@]}"; do
  [ "$(cat "$(vol hal "riftpipe-$v-s1")/data/.hal-check-used")" -ge "$now" ] || fail "reuse didn't refresh $v's last-used mark"
done
[ "$(cat "$(vol hal riftpipe-src-s1)/data/.hal-check-branches")" = feat/one ] || fail 'reuse by the same branch changed the branches'
[ ! -s "$T/store/log" ] || fail "reuse created volumes: $(cat "$T/store/log")"
echo 'PASS: reusing a slot refreshes every last-used mark and creates nothing'

HAL_SLOT=s1 "$DEPLOY/hal-check.sh" "$T/co-two" -- true
[ "$(cat "$(vol hal riftpipe-src-s1)/data/.hal-check-branches")" = $'feat/one\nfeat/two' ] || fail 'second branch not recorded'
grep -qxF riftpipe.hal-check.branch=feat/one "$(vol hal riftpipe-src-s1)/labels" || fail 'labels changed on reuse'
"$DEPLOY/hal-check.sh" "$T/co-one" -- true
for v in riftpipe-src riftpipe-target-root; do
  [ ! -s "$(vol hal "$v")/labels" ] && [ ! -e "$(vol hal "$v")/data/.hal-check-used" ] || fail "the default slot got labels or marks"
done
echo 'PASS: another branch on the slot is added to its branches; labels stay; the default slot gets no labels or marks'

# ---- hal-volumes.sh cleanup-merged ----
# make_slot <context> <slot> <label branch> <last used> <branch>...: a slot as hal-check leaves it.
make_slot() {
  local ctx=$1 slot=$2 label=$3 used=$4 v; shift 4
  for v in "${SLOT_VOLUMES[@]}"; do
    d=$(vol "$ctx" "riftpipe-$v-$slot"); mkdir -p "$d/data"; echo 0 >"$d/refs"; echo "$used" >"$d/data/.hal-check-used"
    printf '%s\n' "riftpipe.hal-check.slot=$slot" "riftpipe.hal-check.branch=$label" >"$d/labels"
  done
  printf '%s\n' "$@" >"$(vol "$ctx" "riftpipe-src-$slot")/data/.hal-check-branches"
}
# plain <context> <volume>...: unlabelled volumes (the default slot, shared caches, slots from before the labels)
plain() { local ctx=$1 v; shift; for v; do mkdir -p "$(vol "$ctx" "$v")/data"; echo 0 >"$(vol "$ctx" "$v")/refs"; : >"$(vol "$ctx" "$v")/labels"; done; }
reset() {
  rm -rf "$T/store"; mkdir -p "$T/store"; : >"$T/store/log"; : >"$T/merged"
  plain hal riftpipe-src riftpipe-target-{root,web,kwasm,release} riftpipe-cargo-registry riftpipe-deno riftpipe-wasm-pack \
    riftpipe-wasm-opt riftpipe-src-fastloop riftpipe-target-root-fastloop
}
slot_gone() { local v; for v in "${SLOT_VOLUMES[@]}"; do [ ! -e "$(vol "$1" "riftpipe-$v-$2")" ] || fail "$1: riftpipe-$v-$2 still there"; done; }
slot_kept() { local v; for v in "${SLOT_VOLUMES[@]}"; do [ -e "$(vol "$1" "riftpipe-$v-$2")" ] || fail "$1: riftpipe-$v-$2 removed"; done; }
unlabelled_kept() {
  local v
  for v in riftpipe-src riftpipe-target-{root,web,kwasm,release} riftpipe-cargo-registry riftpipe-deno riftpipe-wasm-pack \
    riftpipe-wasm-opt riftpipe-src-fastloop riftpipe-target-root-fastloop; do
    [ -e "$(vol hal "$v")" ] || fail "removed unlabelled $v"
  done
}

reset; make_slot hal a feat/a 2000 feat/a; make_slot nas a feat/a 2000 feat/a; make_slot hal b feat/b 2000 feat/b
echo 'feat/a 3000' >"$T/merged"
out=$("$DEPLOY/hal-volumes.sh" cleanup-merged feat/a)
slot_gone hal a; slot_gone nas a; slot_kept hal b; unlabelled_kept
[ "$(grep -c '^rm ' "$T/store/log")" = 10 ] || fail "expected 10 removals: $(cat "$T/store/log")"
[ "$(grep '^rm ' "$T/store/log" | awk 'NR % 5 == 0')" = $'rm riftpipe-src-a\nrm riftpipe-src-a' ] || fail "source not removed last: $(cat "$T/store/log")"
echo 'PASS: a merged branch loses its slot on both daemons, source last; other branches and unlabelled volumes stay'
echo "$out" | sed 's/^/  /'

reset; make_slot hal a feat/a 2000 feat/a
out=$("$DEPLOY/hal-volumes.sh" cleanup-merged feat/a)
slot_kept hal a; [[ "$out" == *'feat/a: no merged PR; nothing removed'* ]] || fail "unmerged: $out"
echo 'PASS: an unmerged branch keeps its slot'

reset; make_slot hal a feat/a 2000 feat/a; echo 1 >"$(vol hal riftpipe-target-web-a)/refs"; echo 'feat/a 3000' >"$T/merged"
out=$("$DEPLOY/hal-volumes.sh" cleanup-merged feat/a)
slot_kept hal a; [[ "$out" == *'riftpipe-target-web-a is in use'* ]] || fail "in use: $out"
echo 'PASS: a slot with any volume in use (a container references it) is kept whole'

reset; make_slot hal a feat/a 2000 feat/a feat/b; echo 'feat/a 3000' >"$T/merged"
out=$("$DEPLOY/hal-volumes.sh" cleanup-merged feat/a)
slot_kept hal a; [[ "$out" == *'also used by feat/b'* ]] || fail "shared: $out"
reset; make_slot hal fastloop feat/a 2000 feat/a; echo 'feat/a 3000' >"$T/merged"
"$DEPLOY/hal-volumes.sh" cleanup-merged feat/a >/dev/null; slot_kept hal fastloop
echo 'PASS: a slot another branch used too is kept, and so is fastloop even before a second branch uses it'

reset; make_slot hal a feat/a 4000 feat/a; echo 'feat/a 3000' >"$T/merged"
out=$("$DEPLOY/hal-volumes.sh" cleanup-merged feat/a)
slot_kept hal a; [[ "$out" == *'used after the PR merged'* ]] || fail "reused: $out"
echo 'PASS: a slot used after the merge (the branch name reused) is kept'

reset; make_slot hal a feat/a 2000 feat/a; echo 'feat/a 3000' >"$T/merged"
d=$(vol hal riftpipe-deno); printf '%s\n' riftpipe.hal-check.slot=a riftpipe.hal-check.branch=feat/a >"$d/labels"
"$DEPLOY/hal-volumes.sh" cleanup-merged feat/a >/dev/null
slot_gone hal a; [ -e "$(vol hal riftpipe-deno)" ] || fail 'removed a shared cache that carried the labels'
reset; make_slot hal a feat/a 2000 feat/a; echo 'feat/a 3000' >"$T/merged"
MOCK_RM_REFUSE=riftpipe-target-kwasm-a "$DEPLOY/hal-volumes.sh" cleanup-merged feat/a >/dev/null 2>&1
[ -e "$(vol hal riftpipe-target-kwasm-a)" ] && [ -e "$(vol hal riftpipe-src-a)" ] || fail 'kept going after Docker refused a removal'
echo 'PASS: only the five slot volume names are removed, and a refused removal stops the slot with its source kept'

reset; make_slot hal a feat/a 2000 feat/a; echo 'feat/a 3000' >"$T/merged"
MOCK_NO_IMAGE=1 "$DEPLOY/hal-volumes.sh" cleanup-merged feat/a >/dev/null 2>&1; slot_kept hal a
rm "$(vol hal riftpipe-src-a)/data/.hal-check-branches"
"$DEPLOY/hal-volumes.sh" cleanup-merged feat/a >/dev/null 2>&1; slot_kept hal a
rc=0; MOCK_GH_FAIL=1 "$DEPLOY/hal-volumes.sh" cleanup-merged feat/a >/dev/null 2>&1 || rc=$?; slot_kept hal a; [ "$rc" = 1 ] || fail "gh failure exit $rc"
echo 'PASS: no image to read the marks, missing marks or no answer from gh: the slot is kept'

reset; make_slot hal a feat/a 2000 feat/a; make_slot hal b feat/b 2000 feat/b; make_slot nas c feat/c 2000 feat/c
make_slot nas d feat/d 2000 feat/d
printf '%s\n' 'feat/a 3000' 'feat/c 3000' >"$T/merged"
"$DEPLOY/hal-volumes.sh" cleanup-merged --all >/dev/null
slot_gone hal a; slot_kept hal b; slot_gone nas c; slot_kept nas d; unlabelled_kept
reset; make_slot hal a feat/a 2000 feat/a; make_slot nas c feat/c 2000 feat/c; printf '%s\n' 'feat/a 3000' 'feat/c 3000' >"$T/merged"
NO_NAS_CONTEXT=1 "$DEPLOY/hal-volumes.sh" cleanup-merged --all >/dev/null
slot_gone hal a; slot_kept nas c
echo 'PASS: --all cleans every merged labelled branch on both daemons (hal only without a nas context)'
