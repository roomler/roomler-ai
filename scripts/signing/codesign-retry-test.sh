#!/usr/bin/env bash
# Tests for codesign-retry.sh, against a stand-in for `codesign` that this file
# writes itself: no signer, no key and no network. ci.yml's codesign-retry job
# runs it on Linux and on the Mac image that signs a release.
#
#   bash scripts/signing/codesign-retry-test.sh
#
# The stand-in reads one line of $work/plan for each call and says what
# `codesign` says: "path: replacing existing signature", then the line's own
# message after "path: ". A line is STATUS|MESSAGE; the last one is used again
# for every later call.
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
helper=$here/codesign-retry.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
bad=0

mkdir "$work/bin"
cat > "$work/bin/codesign" <<'EOF'
#!/bin/sh
# The stand-in. Its own folder holds the plan and the calls.
dir=$(dirname "$0")/..
for path; do :; done
echo "$path" >> "$dir/calls"
n=$(wc -l < "$dir/calls")
[ "$n" -le "$(wc -l < "$dir/plan")" ] || n=$(wc -l < "$dir/plan")
line=$(sed -n "$((n))p" "$dir/plan")
printf '%s\n' "$*" >> "$dir/arguments"
echo "$path: replacing existing signature" >&2
[ -z "${line#*|}" ] || echo "$path: ${line#*|}" >&2
exit "${line%%|*}"
EOF
chmod +x "$work/bin/codesign"
PATH="$work/bin:$PATH"
export PATH
# A test never reaches a real signer: the stand-in is the only `codesign` it can call.
[ "$(command -v codesign)" = "$work/bin/codesign" ] || { echo "the stand-in is not the first codesign on PATH"; exit 1; }

echo "bash $BASH_VERSION"

none='The timestamp service is not available.'
OK='0|'

wrong() { echo "FAIL $name: $*"; bad=1; }

# run NAME TRIES DELAY LIMIT PLAN-LINE... : one call of the helper.
run() {
  name=$1
  export CODESIGN_TRIES=$2 CODESIGN_RETRY_DELAY_S=$3 CODESIGN_LIMIT_S=$4
  shift 4
  rm -f "$work/calls" "$work/arguments"
  printf '%s\n' "$@" > "$work/plan"
  local from=$SECONDS
  bash "$helper" --force --sign "Some Identity" --options runtime --timestamp "a folder/lib one.dylib" > "$work/out" 2>&1
  rc=$?
  took=$((SECONDS - from))
  calls=$(($(wc -l < "$work/calls")))
}
want() { # STATUS CALLS
  if [ "$rc" != "$1" ] || [ "$calls" != "$2" ]; then
    wrong "exit $rc after $calls calls of codesign, want exit $1 after $2"
    sed 's/^/    /' "$work/out"
  fi
  echo "done $name: exit $rc, $calls calls, $took s"
}

# --- What the release needs -------------------------------------------------
run 'it works at once' 5 0 60 "$OK"
want 0 1

run 'two silences, then it works' 5 0 60 "1|$none" "1|$none" "$OK"
want 0 3
grep -q 'try 2 of 5' "$work/out" || wrong 'the log does not count the tries'
[ "$(sort -u "$work/arguments")" = '--force --sign Some Identity --options runtime --timestamp a folder/lib one.dylib' ] \
  || wrong "the arguments changed on the way: $(sort -u "$work/arguments")"

run 'silence for good ends with the count' 4 0 60 "1|$none"
want 1 4
grep -q '::error::' "$work/out" || wrong 'no error line'

run 'silence for good ends with the time' 100 1 3 "1|$none"
[ "$rc" = 1 ] || wrong "exit $rc, want 1"
if [ "$calls" -lt 2 ] || [ "$calls" -gt 4 ]; then wrong "$calls calls in 3 s with a pause that grows by 1 s"; fi
[ "$took" -le 4 ] || wrong "it took $took s with a limit of 3 s"
echo "done $name: exit $rc, $calls calls, $took s"

# --- Only a missing answer is asked for again -------------------------------
for message in \
  'A timestamp was expected but was not found.' \
  'The time source for the Timestamp Authority is not available.' \
  'The timestamp request cannot be handled due to system failure.' \
  'The timestamp request cannot be handled due to a system failure.'
do
  run "again: $message" 5 0 60 "1|$message" "$OK"
  want 0 2
done
for message in \
  'no identity found' \
  'errSecInternalComponent' \
  'User interaction is not allowed.' \
  'The specified item could not be found in the keychain.' \
  'code object is not signed at all' \
  'The timestamp was not valid.' \
  'The timestamp was not trusted.' \
  'A timestamp transaction was rejected.' \
  'timestamps differ by 190 seconds - check your system clock' \
  "a file named $none is not there"
do
  run "at once: $message" 5 0 60 "3|$message" "$OK"
  want 3 1
done

run 'a silence, then another failure' 5 0 60 "1|$none" '3|no identity found' "$OK"
want 3 2

# The helper's own lines name neither what it was asked to sign with nor a path.
run 'its own lines' 2 0 60 "1|$none"
if grep '^::' "$work/out" | grep -Eq 'Identity|dylib'; then wrong "its own lines repeat an argument"; fi
grep -q '^::' "$work/out" || wrong 'it has no line of its own'

# --- The form the release steps use: a loop, under -e and pipefail ----------
steps() { # PLAN-LINE...
  rm -f "$work/calls" "$work/arguments"
  printf '%s\n' "$@" > "$work/plan"
  # shellcheck disable=SC2016 # the inner shell expands these
  CODESIGN_TRIES=5 CODESIGN_RETRY_DELAY_S=0 CODESIGN_LIMIT_S=60 HELPER=$helper bash -c '
    set -euo pipefail
    printf "%s\0" one two three | while IFS= read -r -d "" lib; do
      bash "$HELPER" --force --sign x --timestamp "$lib"
    done
    echo "the step went on"' > "$work/out" 2>&1
  rc=$?
  calls=$(tr '\n' ' ' < "$work/calls")
}
name='a loop goes on after a silence'
steps "$OK" "1|$none" "1|$none" "$OK"
[ "$rc" = 0 ] && [ "$calls" = 'one two two two three ' ] && grep -q 'the step went on' "$work/out" \
  || wrong "exit $rc, calls: $calls"
echo "done $name: exit $rc, calls: $calls"
name='a loop ends at another failure'
steps "$OK" '3|no identity found' "$OK"
[ "$rc" = 3 ] && [ "$calls" = 'one two ' ] && ! grep -q 'the step went on' "$work/out" \
  || wrong "exit $rc, calls: $calls"
echo "done $name: exit $rc, calls: $calls"

# --- Every timestamped call of the workflows goes through the helper --------
# Prints FILE:LINE of each direct `codesign` that may ask the timestamp service:
# all but --timestamp=none, an ad-hoc signature (--sign -), --verify and -d.
direct() {
  awk '
    FNR == 1 { open = 0 }
    !open && /^[ \t]*#/ { next }
    {
      if (!open) { text = ""; at = FNR }
      line = $0
      open = sub(/[ \t]*\\$/, "", line)
      text = text " " line
      if (open) next
      if (text !~ /(^|[^\/A-Za-z0-9_-])codesign[ \t]+["$-]/) next
      if (text ~ /--timestamp=none|--sign - |--verify|codesign[ \t]+-d/) next
      print FILENAME ":" at
    }' "$@"
}
name='the check of the workflows sees a direct call'
cat > "$work/planted.yml" <<'EOF'
          # codesign --force --sign "x" --timestamp "a comment"
          codesign --force --timestamp=none --sign "$SIGN_ID" "$APP"
          codesign --verify --strict "$APP"
          codesign --force --sign - "$APP"
            -T /usr/bin/codesign -T /usr/bin/security
          bash scripts/signing/codesign-retry.sh --force --sign "x" --timestamp "$APP"
          codesign --force --sign "x" \
                   --options runtime --timestamp \
                   "$APP"
          codesign "${args[@]}" "$APP"
EOF
found=$(direct "$work/planted.yml" | sed 's/.*://' | tr '\n' ' ')
[ "$found" = '7 10 ' ] || wrong "it names the lines '$found', want 7 and 10"
echo "done $name: lines $found"

name='every timestamped call goes through the helper'
found=$(direct "$root"/.github/workflows/*.yml "$root"/.github/actions/*/action.yml)
[ -z "$found" ] || wrong "these call codesign themselves:
$found"
for file in .github/workflows/release-agent.yml .github/actions/sign-macos/action.yml; do
  grep -q '^[^#]*scripts/signing/codesign-retry\.sh' "$root/$file" || wrong "$file never calls the helper"
done
echo "done $name"

[ "$bad" = 0 ] && echo 'all cases pass'
exit "$bad"
