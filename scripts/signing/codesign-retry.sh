#!/usr/bin/env bash
# `codesign <arguments>`, asked again when Apple's timestamp service does not
# answer.
#
# `codesign --timestamp` asks that service once for each file, and a release
# signs about ten. On 2026-12-27 one request got no answer ("The timestamp
# service is not available."), the step ended, and with it the release run; the
# same job started again went through (#5340).
#
# Only a missing answer is asked for again, by codesign's last line and in the
# words of Apple's SecBase.h (errSecTimestampServiceNotAvailable, -Missing,
# -TimeNotAvailable, -SystemFailure). Every other failure ends here at once, with
# codesign's own status: no identity, a locked keychain, and an answer that is
# not valid, not trusted or a refusal.
#
# The arguments need --force: a try that failed may have left a signature.
#
# Usage: codesign-retry.sh <codesign arguments>
# (CODESIGN_TRIES, default 5; CODESIGN_RETRY_DELAY_S, default 15: the n-th pause is n
# times it; CODESIGN_LIMIT_S, default 300: no try starts that long after the first.
# It does not cut off a codesign that hangs: the job's own limit does.)
#
# Its own lines name no argument. The test: codesign-retry-test.sh.
set -uo pipefail
[ $# -gt 0 ] || { echo "usage: codesign-retry.sh <codesign arguments>" >&2; exit 2; }
tries="${CODESIGN_TRIES:-5}"
delay="${CODESIGN_RETRY_DELAY_S:-15}"
limit="${CODESIGN_LIMIT_S:-300}"
SECONDS=0
try=1
while :; do
  said=$(codesign "$@" 2>&1)
  rc=$?
  [ -z "$said" ] || printf '%s\n' "$said" >&2
  [ "$rc" -ne 0 ] || exit 0
  case "${said##*$'\n'}" in
    *': The timestamp service is not available.') ;;
    *': A timestamp was expected but was not found.') ;;
    *': The time source for the Timestamp Authority is not available.') ;;
    *': The timestamp request cannot be handled due to '*) ;;
    *) exit "$rc" ;;
  esac
  pause=$((try * delay))
  if [ "$try" -ge "$tries" ] || [ $((SECONDS + pause)) -ge "$limit" ]; then
    echo "::error::codesign got no answer from the timestamp service, $try times in $SECONDS s (last exit $rc)"
    exit "$rc"
  fi
  echo "::warning::codesign got no answer from the timestamp service (exit $rc), try $try of $tries; trying again in $pause s"
  sleep "$pause"
  try=$((try + 1))
done
