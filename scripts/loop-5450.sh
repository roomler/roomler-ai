#!/usr/bin/env bash
# LOOP #5450 (temporary, never merged).
set -u
BIN=$1
T=tunnel::client_mgr::tests::a_forward_whose_data_path_ended_dials_again_once_and_a_killed_one_never
OUT=$RUNNER_TEMP/loop; mkdir -p "$OUT"
export T5450_SHORT=1 T5450_WAIT=1
nproc
one() { # <log>: one run; red when it fails or takes over 15 s
  local b=$SECONDS
  "$BIN" --exact "$T" --nocapture > "$1" 2>&1 || return 1
  [ $((SECONDS - b)) -le 15 ] || { echo "SLOW $((SECONDS - b)) s" >> "$1"; return 1; }
}
export BIN T OUT; export -f one
echo "== the state task held for 3 s"
for r in without with; do
  for i in 1 2 3; do
    ( export T5450_STATE_LATE_MS=3000; [ $r = with ] && export T5450_REPAIR=1; one "$OUT/held-$r.$i"; echo "$?" > "$OUT/held-$r.$i.rc" ) &
  done
  wait
  echo "CASE held, $r the repair: $(cat "$OUT/held-$r".*.rc | grep -vc '^0$') of 3 red; refused in $(grep -l ErrICEConnectionNotStarted "$OUT/held-$r".? | wc -l)"
  grep -h -oE "^(SLOW .*|.*(reset by peer|no echo within).*)$" "$OUT/held-$r".? | cut -c1-120 | sort | uniq -c
done
natural() { # <name> <seconds> <parallel>
  local name=$1 secs=$2 par=$3 w
  export NAME=$name END=$(( $(date +%s) + secs ))
  for w in $(seq "$par"); do
    W=$w bash -c '
      n=0; bad=0; met=0
      while [ "$(date +%s)" -lt "$END" ]; do
        n=$((n+1)); f="$OUT/$NAME.$W.$n"
        if one "$f"; then m=0; else m=1; bad=$((bad+1)); fi
        if grep -q "met and repaired" "$f"; then met=$((met+1)); fi
        if [ $m = 0 ]; then rm -f "$f"; else mv "$f" "$f.red"; fi
      done
      echo "$n $bad $met" > "$OUT/$NAME.$W.count"' &
  done
  wait
  cat "$OUT/$name".*.count | awk -v n="$name" '{r+=$1; b+=$2; m+=$3} END {printf "NATURAL %s: %d runs, %d red, the race met and repaired in %d\n", n, r, b, m}'
  echo "  red with the refusal: $(grep -l ErrICEConnectionNotStarted "$OUT/$name".*.red 2>/dev/null | wc -l)"
  grep -h -oE "^(SLOW .*|.*(reset by peer|no echo within).*)$" "$OUT/$name".*.red 2>/dev/null | cut -c1-120 | sort | uniq -c
  local shown=0 f
  for f in $(grep -L ErrICEConnectionNotStarted "$OUT/$name".*.red 2>/dev/null); do
    shown=$((shown+1)); [ $shown -le 6 ] || break
    echo "--- red without the refusal $f"; grep -v '^$' "$f" | grep -vE "^(note|failures|test )" | head -300 | cut -c1-260
  done
}
echo "== 48 at once, without the repair"; natural crowd 200 48
echo "== 48 at once, with the repair"; T5450_REPAIR=1 natural repaired 780 48
