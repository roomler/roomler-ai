#!/usr/bin/env bash
# Runs a command, and runs it again after 15 s when it fails: three tries in all.
# For image pulls. `docker run` asks the registry once, so one 502 from it ends a
# job in which no test ran.
#
#   bash scripts/three-tries.sh docker pull -q mongo:7
#
# Exits with the last try's status. THREE_TRIES_WAIT sets another wait, in seconds.
set -uo pipefail

[ $# -gt 0 ] || { echo "usage: three-tries.sh <command> [arguments]" >&2; exit 2; }
wait="${THREE_TRIES_WAIT:-15}"
for try in 1 2 3; do
  "$@" && exit 0
  rc=$?
  echo "try $try of 3 failed (exit $rc): $*" >&2
  [ "$try" = 3 ] || sleep "$wait"
done
exit "$rc"
