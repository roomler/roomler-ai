#!/usr/bin/env bash
# What a run of release-agent.yml, release-setup.yml or release-tunnel.yml may
# sign, decided here and nowhere else. The validate-version job of each calls
# this and hands the answer on as outputs; the build jobs only read them.
#
#   bash scripts/signing/signing-decision.sh <github.ref> [signing_mode] [sign_macos]
#
# The last two are the dispatch's own inputs, empty on a push and on the weekly
# run. It prints three lines for $GITHUB_OUTPUT:
#
#   windows_signing  sign-windows' mode: auto | azure | local | off
#   macos_signing    auto: every Mac key that is configured, and Apple's notary
#                    off:  no key at all, and nothing is sent to Apple
#   seed_reuse       auto: compiled files of the same tree may be taken over
#                    off:  they are built again. Signing is done in place, so a
#                          reused file can carry an earlier run's signature.
#
# A tag, master and bump-* sign as they are asked to, `auto` when nobody says:
# they are releases and the rehearsals of releases. Any other branch is a test
# build and signs only what its dispatch names: signing_mode=azure (or local)
# for Windows, sign_macos=true for the Mac. Any other kind of ref signs nothing,
# whatever the inputs say. signing-decision-test.sh has the whole table.
set -euo pipefail

ref=${1:-}
mode=${2:-}
mac=${3:-}

case "$mode" in
  ''|auto|azure|local|off) ;;
  *) echo "::error::signing_mode is '$mode', not auto, azure, local or off" >&2; exit 1 ;;
esac
case "$mac" in
  ''|true|false) ;;
  *) echo "::error::sign_macos is '$mac', not true or false" >&2; exit 1 ;;
esac

# What no branch below changes: nothing is signed.
windows=off
macos=off
reuse=off

case "$ref" in
  refs/tags/?*|refs/heads/master|refs/heads/bump-*)
    windows=${mode:-auto}
    macos=auto
    reuse=auto
    ;;
  refs/heads/?*)
    case "$mode" in azure|local) windows=$mode ;; esac
    if [ "$mac" = true ]; then macos=auto; fi
    ;;
esac

echo "windows_signing=$windows"
echo "macos_signing=$macos"
echo "seed_reuse=$reuse"
