#!/usr/bin/env bash
# LOOP #5450 (temporary, never merged): the redial cell, many times.
set -u
BIN=$1
T=tunnel::client_mgr::tests::a_forward_whose_data_path_ended_dials_again_once_and_a_killed_one_never
OUT=$RUNNER_TEMP/loop; mkdir -p "$OUT"
one() { # <log>: one run of the cell
  "$BIN" --exact "$T" --nocapture > "$1" 2>&1
}
export BIN T OUT; export -f one
case_() { # <name> <env...>: three runs at once, each told
  local name=$1; shift
  echo "::group::$name"
  local i pids=() n=0
  for i in 1 2 3; do env "$@" bash -c 'one "$OUT/'"$name.$i"'"' & pids+=($!); done
  for i in "${pids[@]}"; do wait "$i" || n=$((n+1)); done
  echo "CASE $name: $n of 3 red"
  grep -v '^$' "$OUT/$name.1" | cut -c1-400
  echo "::endgroup::"
  echo "CASE $name: $n of 3 red"
}
case_ plain T5450_SHORT=1
case_ open-delay-50 T5450_EXIT_OPEN_DELAY_MS=50
case_ open-delay-50-wait T5450_SHORT=1 T5450_EXIT_OPEN_DELAY_MS=50 T5450_WAIT=1
case_ close-delay-35 T5450_CLOSE_DELAY_S=35
case_ no-second-accept T5450_NO_SECOND_ACCEPT=1

natural() { # <name> <seconds> <parallel> <env...>
  local name=$1 secs=$2 par=$3; shift 3
  local end=$(( $(date +%s) + secs )) w
  export NAME=$name END=$end
  for w in $(seq "$par"); do
    env "$@" W=$w bash -c '
      n=0; bad=0
      while [ "$(date +%s)" -lt "$END" ]; do
        n=$((n+1)); f="$OUT/$NAME.$W.$n"
        if one "$f"; then rm -f "$f"; else bad=$((bad+1)); mv "$f" "$f.red"; fi
      done
      echo "$n $bad" > "$OUT/$NAME.$W.count"' &
    done
  wait
  cat "$OUT/$name".*.count | awk -v n="$name" '{r+=$1; b+=$2} END {printf "NATURAL %s: %d runs, %d red\n", n, r, b}'
  local shown=0 f
  for f in "$OUT/$name".*.red; do
    [ -e "$f" ] || break
    shown=$((shown+1)); [ $shown -le 6 ] || break
    echo "--- red $f"; grep -v '^$' "$f" | cut -c1-400
  done
}
echo "== alone"; natural idle 180 8 T5450_SHORT=1
echo "== crowded"; natural crowd 360 48 T5450_SHORT=1
echo "== crowded, the exit waits for its pool"; natural crowd-wait 360 48 T5450_SHORT=1 T5450_WAIT=1
