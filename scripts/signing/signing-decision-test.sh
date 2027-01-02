#!/usr/bin/env bash
# Tests for signing-decision.sh: the whole table of ref and inputs, and that
# release-agent.yml takes its answer from nowhere else. No key, no network.
#
#   bash scripts/signing/signing-decision-test.sh [a copy of release-agent.yml]
set -uo pipefail

here=$(cd "$(dirname "$0")" && pwd)
decide=$here/signing-decision.sh
workflow=${1:-$here/../../.github/workflows/release-agent.yml}
bad=0
n=0

# REF | signing_mode | sign_macos | windows_signing macos_signing seed_reuse
# `-` is an input nobody gave: a tag push and the weekly run have none.
while IFS='|' read -r ref mode mac want; do
  ref=${ref//[[:space:]]/}; mode=${mode//[[:space:]]/}; mac=${mac//[[:space:]]/}
  want=$(echo $want)
  [ -n "$ref$mode$want" ] || continue
  n=$((n + 1))
  [ "$ref" != - ] || ref=''
  [ "$mode" != - ] || mode=''
  [ "$mac" != - ] || mac=''
  if out=$(bash "$decide" "$ref" "$mode" "$mac" 2>/dev/null); then
    got=$(printf '%s\n' "$out" | sed 's/^[a-z_]*=//' | tr '\n' ' ')
    got=${got% }
    names=$(printf '%s\n' "$out" | sed 's/=.*//' | tr '\n' ' ')
    [ "$names" = 'windows_signing macos_signing seed_reuse ' ] || got="wrong names: $names"
  else
    got=refused
  fi
  if [ "$got" = "$want" ]; then
    printf 'ok   %-28s %-6s %-6s %s\n' "${ref:-(none)}" "${mode:--}" "${mac:--}" "$got"
  else
    printf 'FAIL %-28s %-6s %-6s got "%s", want "%s"\n' "${ref:-(none)}" "${mode:--}" "${mac:--}" "$got" "$want"
    bad=1
  fi
done <<'TABLE'
refs/tags/agent-v0.4.1      | -     | -     | auto  auto auto
refs/tags/agent-v0.4.1      | auto  | false | auto  auto auto
refs/tags/agent-v0.4.1      | azure | false | azure auto auto
refs/tags/agent-v0.4.1      | local | false | local auto auto
refs/tags/agent-v0.4.1      | off   | false | off   auto auto
refs/heads/master           | -     | -     | auto  auto auto
refs/heads/master           | auto  | false | auto  auto auto
refs/heads/master           | auto  | true  | auto  auto auto
refs/heads/master           | azure | false | azure auto auto
refs/heads/master           | local | false | local auto auto
refs/heads/master           | off   | false | off   auto auto
refs/heads/bump-0.4.1       | auto  | false | auto  auto auto
refs/heads/bump-0.4.1       | auto  | true  | auto  auto auto
refs/heads/bump-0.4.1       | azure | false | azure auto auto
refs/heads/bump-0.4.1       | local | false | local auto auto
refs/heads/bump-0.4.1       | off   | false | off   auto auto
refs/heads/lab/one          | -     | -     | off   off  off
refs/heads/lab/one          | auto  | false | off   off  off
refs/heads/lab/one          | off   | false | off   off  off
refs/heads/lab/one          | azure | false | azure off  off
refs/heads/lab/one          | local | false | local off  off
refs/heads/lab/one          | auto  | true  | off   auto off
refs/heads/lab/one          | azure | true  | azure auto off
refs/heads/master-2         | auto  | false | off   off  off
refs/heads/lab/master       | auto  | false | off   off  off
refs/heads/lab/bump-0.4.1   | auto  | false | off   off  off
refs/heads/bump             | auto  | false | off   off  off
refs/heads/refs/tags/v1     | auto  | false | off   off  off
refs/pull/1/merge           | azure | true  | off   off  off
refs/tags/                  | azure | true  | off   off  off
master                      | azure | true  | off   off  off
-                           | azure | true  | off   off  off
refs/heads/master           | Azure | false | refused
refs/heads/lab/one          | auto  | yes   | refused
TABLE
[ "$n" -eq 34 ] || { echo "FAIL the table gave $n rows, want 34"; bad=1; }

# The workflow reads the decision and asks nobody else. `mode:` and the keys
# are the only two ways to a signature in it.
say() { echo "FAIL $*"; bad=1; }
lines() { grep -cF -- "$1" "$workflow"; }
[ -s "$workflow" ] || say "no $workflow"
signers=$(lines 'uses: ./.github/actions/sign-windows')
# shellcheck disable=SC2016  # the text of an expression, not a variable
modes=$(grep -cE "^ +mode: +\\$\{\{ needs\.validate-version\.outputs\.windows_signing \|\| 'off' \}\}" "$workflow")
[ "$signers" -gt 0 ] && [ "$signers" -eq "$modes" ] || say "$signers sign-windows steps, $modes of them with the decision's mode"
[ "$(lines 'inputs.signing_mode')" -eq 1 ] || say "signing_mode is read in $(lines 'inputs.signing_mode') places, want the decision's one"
[ "$(lines 'inputs.sign_macos')" -eq 1 ] || say "sign_macos is read in $(lines 'inputs.sign_macos') places, want the decision's one"
mac=0
while IFS= read -r line; do
  case "$line" in
    *secrets.APPLE_*|*secrets.MACOS_*)
      mac=$((mac + 1))
      case "$line" in
        *"{{ needs.validate-version.outputs.macos_signing == 'auto' && secrets."*" || '' }}"*) ;;
        *) say "a Mac key that does not ask the decision: $line" ;;
      esac ;;
    # The test certificate: sign-windows uses it in its local mode alone.
    *secrets.WIN_TEST_PFX_*) ;;
    # The publish job's, which no artifacts-only run reaches.
    *secrets.GPG_*|*secrets.ROOMLER_RELEASE_REFRESH_TOKEN*) ;;
    *) say "a secret this test does not know: $line" ;;
  esac
done < <(grep -E '\$\{\{.*secrets\.' "$workflow")
[ "$mac" -eq 8 ] || say "$mac Mac keys in the workflow, want 8"

[ "$bad" -eq 0 ] || exit 1
echo "every case holds, and $signers signing steps and $mac Mac keys read the decision"
