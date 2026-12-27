#!/usr/bin/env bash
# `cargo test` with a list of filters, each of which has to match a test.
#
#   bash scripts/test-every-filter.sh <cargo test command> -- <filter>... [--<libtest flag>]...
#
#   bash scripts/test-every-filter.sh cargo test -p roomler-node-core --lib \
#     -- machine_tree::tests config::in_use_tests --nocapture
#
# libtest runs what any of its filters matches and is green for one that matches
# nothing, so a module that was renamed, or a name that was mistyped, takes its
# tests out of a lane without a sign. This lists the suite first, names every
# filter that matches no test, and runs nothing then. A filter matches as
# libtest's does: anywhere in a test's full name. Of the flags, only those
# without a value of their own (`--nocapture`, `--test-threads=1`) can be told
# from filters.
#
# Exit: the run's own code, 1 for a filter that matches no test, 2 for a usage
# error. Bash 3.2 safe.
#
#   bash scripts/test-every-filter.sh --selftest   the cases below, no cargo
set -uo pipefail

usage() { echo "usage: $0 <cargo test command> -- <filter>... [--<libtest flag>]..." >&2; exit 2; }

# Each case runs this script on a stand-in for cargo that lists two tests and a
# benchmark: its exit code, a part of what it says, and whether the tests ran.
selftest() {
  local dir bad=0
  dir=$(mktemp -d) || exit 2
  cat > "$dir/cargo" <<'STANDIN'
case " $* " in
  *" --list "*) printf 'a::tests::one: test\na::tests::two: test\r\nb::speed: benchmark\n'; exit "$LIST_RC" ;;
  *) echo "RAN $*"; exit "$RUN_RC" ;;
esac
STANDIN
  try() { # <name> <exit> <says> <ran: yes|no> <list rc> <run rc> <arguments after the command>...
    local name=$1 want=$2 says=$3 ran=$4 list=$5 run=$6 out rc did=no
    shift 6
    out=$(LIST_RC=$list RUN_RC=$run bash "$0" bash "$dir/cargo" test "$@" 2>&1)
    rc=$?
    case "$out" in *"RAN test -- "*) did=yes ;; esac
    case "$out" in *"$says"*) ;; *) rc="$rc, without \"$says\"" ;; esac
    if [ "$rc" = "$want" ] && [ "$did" = "$ran" ]; then
      echo "ok   $name"
    else
      echo "FAIL $name: exit $rc (want $want), ran: $did (want $ran)"
      bad=1
    fi
  }
  try "every filter matches" 0 "1 test(s): tests::two" yes 0 0 -- a::tests::one tests::two --nocapture
  try "one filter matches no test" 1 "the filter c::tests matches no test" no 0 0 -- a::tests c::tests
  try "a benchmark is no test" 1 "the filter b::speed matches no test" no 0 0 -- b::speed
  try "the run's own code" 7 "RAN" yes 0 7 -- a::tests
  try "the list fails" 101 "listing the tests failed" no 101 0 -- a::tests
  try "no filter" 2 "usage:" no 0 0 -- --nocapture
  try "no list of filters" 2 "usage:" no 0 0
  rm -rf "$dir"
  exit "$bad"
}
[ "${1:-}" != "--selftest" ] || selftest

cmd=()
while [ $# -gt 0 ] && [ "$1" != "--" ]; do cmd+=("$1"); shift; done
[ $# -ge 2 ] && [ ${#cmd[@]} -gt 0 ] || usage
shift

# Cargo builds the test program first; its output stays in the log.
listed=$("${cmd[@]}" -- --list --format terse)
rc=$?
[ "$rc" -eq 0 ] || { echo "::error::listing the tests failed (exit $rc)"; exit "$rc"; }

filters=0
none=0
for filter in "$@"; do
  case "$filter" in --*) continue ;; esac
  filters=$((filters + 1))
  n=$(printf '%s\n' "$listed" | tr -d '\r' | sed -n 's/: test$//p' | grep -cF -- "$filter")
  echo "$n test(s): $filter"
  if [ "$n" -eq 0 ]; then
    echo "::error::the filter $filter matches no test of: ${cmd[*]}"
    none=$((none + 1))
  fi
done
[ "$filters" -gt 0 ] || usage
[ "$none" -eq 0 ] || exit 1

"${cmd[@]}" -- "$@"
