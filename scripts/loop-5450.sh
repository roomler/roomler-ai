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
  ${PIN:-} "$BIN" --exact "$T" --nocapture > "$1" 2>&1 || return 1
  [ $((SECONDS - b)) -le 15 ] || { echo "SLOW $((SECONDS - b)) s" >> "$1"; return 1; }
}
export BIN T OUT; export -f one
echo "== lose one datagram"
pids=()
for r in none:0 client:1 client:2 client:3 client:4 server:1 server:2 server:3 server:4; do
  T5450_LOSE=$r one "$OUT/lose-$r" & pids+=($!)
done
wait "${pids[@]}"
for r in none:0 client:1 client:2 client:3 client:4 server:1 server:2 server:3 server:4; do
  f="$OUT/lose-$r"
  echo "CASE lose $r: $(grep -o 'finished in .*' "$f"; grep -c '^test .*FAILED' "$f") failed"
done
for r in none:0 client:1 client:3 server:1 server:2 server:3; do echo "::group::lose $r"; grep -v '^$' "$OUT/lose-$r" | head -90 | cut -c1-240; echo "::endgroup::"; done

natural() { # <name> <seconds> <parallel>
  local name=$1 secs=$2 par=$3 w
  export NAME=$name END=$(( $(date +%s) + secs ))
  for w in $(seq "$par"); do
    W=$w bash -c '
      n=0; bad=0
      while [ "$(date +%s)" -lt "$END" ]; do
        n=$((n+1)); f="$OUT/$NAME.$W.$n"
        if one "$f"; then rm -f "$f"; else bad=$((bad+1)); mv "$f" "$f.red"; fi
      done
      echo "$n $bad" > "$OUT/$NAME.$W.count"' &
  done
  wait
  cat "$OUT/$name".*.count | awk -v n="$name" '{r+=$1; b+=$2} END {printf "NATURAL %s: %d runs, %d red\n", n, r, b}'
  grep -h -oE "^(SLOW .*|.*(reset by peer|no echo within).*)$" "$OUT/$name".*.red 2>/dev/null | cut -c1-120 | sort | uniq -c
  local shown=0 f
  for f in "$OUT/$name".*.red; do
    [ -e "$f" ] || break
    shown=$((shown+1)); [ $shown -le 5 ] || break
    echo "--- red $f"; grep -v '^$' "$f" | grep -vE "^(note|failures|test )" | head -420 | cut -c1-260
  done
}
export T5450_LONG=110 T5450_LOG=1 RUST_LOG=webrtc_dtls=trace,webrtc=info,webrtc_ice=warn
echo "== one core, 12 at once"; PIN="taskset -c 0"; export PIN; natural onecore 150 12
PIN=; export PIN
echo "== all cores, 48 at once"; natural crowd 330 48
