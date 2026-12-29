#!/usr/bin/env bash
# LOOP #5459 (temporary, never merged): the last flight of the handshake lost,
# under a real forward over webrtc-dc-v1, without and with the answer to a
# repeat. Every run dials twice, and each dial loses the packets named.
set -u
BIN=$1
T=tunnel::client_mgr::tests::a_forward_whose_data_path_ended_dials_again_once_and_a_killed_one_never
OUT=$RUNNER_TEMP/loop; mkdir -p "$OUT"
export T5450_SHORT=1 T5450_WAIT=1 T5450_REPAIR=1
nproc
one() { # <log>: one run; red when it fails or takes over 20 s; its time in <log>.ms
  local b e r; b=$(date +%s%3N)
  "$BIN" --exact "$T" --nocapture > "$1" 2>&1; r=$?
  e=$(( $(date +%s%3N) - b )); echo "$e" > "$1.ms"
  [ $r = 0 ] || return 1
  [ $e -le 20000 ] || { echo "SLOW $e ms" >> "$1"; return 1; }
}
export BIN T OUT; export -f one
case_() { # <name> <runs> <old|new> <lose>
  local name=$1 runs=$2 i
  for i in $(seq "$runs"); do
    ( [ "$3" = old ] && export T5459_OLD=1; export T5450_LOSE=$4; f="$OUT/$name.$i"; one "$f"; echo $? > "$f.rc" ) &
  done
  wait
  cat "$OUT/$name".*.ms | sort -n | awk -v n="$name" -v l="$4" -v red="$(cat "$OUT/$name".*.rc | grep -vc '^0$')" -v lost="$(cat "$OUT/$name".? "$OUT/$name".?? 2>/dev/null | grep -c ' LOST ')" -v again="$(cat "$OUT/$name".? "$OUT/$name".?? 2>/dev/null | grep -c 'T5459 the last flight')" \
    '{a[NR]=$1} END {printf "CASE %s, lost %s: %d red of %d; %d packets lost, the last flight sent again %d times; a run took %d ms, median %d, up to %d\n", n, l, red, NR, lost, again, a[1], a[int((NR+1)/2)], a[NR]}'
  grep -h -oE "^(SLOW .*|.*(reset by peer|no echo within).*)$" "$OUT/$name".? "$OUT/$name".?? 2>/dev/null | cut -c1-120 | sort | uniq -c
}
echo "== the last packet of each handshake lost"
case_ last-old 24 old server:3
case_ last-new 24 new server:3
case_ last-three-new 24 new server:3,4,5
for l in server:1 server:2 client:1 client:2 client:3; do
  case_ "$(echo $l | tr : -)-old" 8 old $l
  case_ "$(echo $l | tr : -)-new" 8 new $l
done
case_ none-new 24 new server:99
f=$OUT/last-new.1; echo "--- one run with the answer"; grep -E "server\[|client\[|T5459" "$f" | head -40 | cut -c1-200
natural() { # <name> <seconds> <parallel>
  local name=$1 secs=$2 par=$3 w
  export NAME=$name END=$(( $(date +%s) + secs ))
  for w in $(seq "$par"); do
    W=$w bash -c '
      n=0; bad=0; met=0; again=0
      while [ "$(date +%s)" -lt "$END" ]; do
        n=$((n+1)); f="$OUT/$NAME.$W.$n"
        if one "$f"; then m=0; else m=1; bad=$((bad+1)); fi
        if grep -q "met and repaired" "$f"; then met=$((met+1)); fi
        if grep -q "T5459 the last flight" "$f"; then again=$((again+1)); fi
        if [ $m = 0 ]; then rm -f "$f" "$f.ms"; else mv "$f" "$f.red"; fi
      done
      echo "$n $bad $met $again" > "$OUT/$NAME.$W.count"' &
  done
  wait
  cat "$OUT/$name".*.count | awk -v n="$name" '{r+=$1; b+=$2; m+=$3; g+=$4} END {printf "NATURAL %s: %d runs, %d red, the race met and repaired in %d, the last flight sent again in %d\n", n, r, b, m, g}'
  local shown=0 f
  for f in $(command ls "$OUT/$name".*.red 2>/dev/null); do
    shown=$((shown+1)); [ $shown -le 6 ] || break
    echo "--- red $f"; grep -v '^$' "$f" | grep -vE "^(note|failures|test )" | head -300 | cut -c1-260
  done
}
echo "== 48 at once, with both repairs, nothing lost on purpose"; natural both 660 48
