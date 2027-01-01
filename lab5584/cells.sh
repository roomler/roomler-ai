#!/usr/bin/env bash
# cells.sh <crate> <crate dir> <features or -> <rounds> <filters...> ; $MUTATIONS: names of mut.mjs, applied one at a time after the green rounds
set -uo pipefail
crate=$1; dir=$2; feat=$3; rounds=$4; shift 4
here=$PWD
fa=(); [ "$feat" = - ] || fa=(--features "$feat")
pre=(); [ -z "${AS_ROOT:-}" ] || pre=(sudo ROOMLER_TUN_KERNEL_TEST=1)
one=(); [ -z "${AS_ROOT:-}" ] || one=(--test-threads=1)
build() { cargo test --locked -p "$crate" --lib "${fa[@]}" --no-run --message-format=json > build.json || { echo "BUILD FAILED"; node -e 'for(const l of require("fs").readFileSync("build.json","utf8").split("\n")){try{const j=JSON.parse(l);if(j.message&&j.message.level==="error")console.log(j.message.rendered)}catch{}}' | head -150; return 1; }; bin=$(node -e 'const l=require("fs").readFileSync("build.json","utf8").split("\n").filter(Boolean).map(x=>{try{return JSON.parse(x)}catch{return {}}}).filter(x=>x.executable&&x.profile&&x.profile.test);console.log(l.at(-1).executable.replace(/\\/g,"/"))'); echo "binary $(basename "$bin")"; }
once() { (cd "$here/$dir" && RUST_BACKTRACE=0 timeout 300 "${pre[@]}" "$bin" "${one[@]}" "$@" 2>&1); }
git log -1 --format='product %H'
build || exit 1
echo "== the cells"; "$bin" --list "$@" | grep ': test$'
ok=0; for i in $(seq 1 "$rounds"); do t=$SECONDS; o=$(once "$@"); rc=$?; r=$(echo "$o" | grep '^test result' | cut -c1-90); s=$(echo "$o" | grep -c SKIPPED); echo "round $i exit $rc $r skipped $s, $((SECONDS - t)) s"; if [ $rc = 0 ] && [ "$s" = 0 ]; then ok=$((ok + 1)); else echo "$o" | grep -v '^test .*ok$' | tail -40; fi; done
echo "GREEN $ok of $rounds rounds"
[ -z "${SHOW:-}" ] || { echo "== what they print"; once --nocapture "$@" | grep -E "$SHOW" | cut -c1-260; }
for v in ${MUTATIONS:-}; do echo "== mutation $v"
  git checkout -q -- . ; node labkit/lab3473/mut.mjs "$v" || { echo "VOID $v: not applied"; continue; }
  git diff -U0 | grep '^[+-]' | cut -c1-200
  build || { echo "VOID $v: no build"; continue; }
  o=$(once "$@"); rc=$?; echo "mutation $v exit $rc: $([ $rc = 0 ] && echo 'STAYS GREEN' || echo red)"; echo "$o" | grep -E '^test .*(FAILED|failed)|panicked at|^  *(left|right)|^test result' | cut -c1-260
done
git checkout -q -- .
[ "$ok" = "$rounds" ]
