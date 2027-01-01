#!/usr/bin/env bash
# #3834 — the setup wizard opened as root on a Mac, where macOS's sudo leaves
# `HOME` on the person's home: its tunnel role stops before a pairing or a
# token. CI's macOS lane runs the wizard's own test for it here, as the person
# and as root. ROOMLERD_TEST_REQUIRE_ROOT turns the test's skip into a failure,
# and the counts say that it ran.
set -euo pipefail
LOG=$(mktemp -d)
cargo test -p roomler-setup --lib --no-run --message-format=json >"$LOG/build.json"
BIN=$(jq -r 'select(.reason == "compiler-artifact" and .profile.test == true and .executable != null) | .executable' "$LOG/build.json" | head -1)
[ -n "$BIN" ] || { echo "::error::no test binary of the setup wizard in the build output"; exit 1; }
one() { # LOG, then the command that runs the one test
    log=$LOG/$1; shift
    "$@" commands::tests::as_root_the_tunnel_role 2>&1 | tee "$log"
    grep -q "^test result: ok. 1 passed" "$log" || { echo "::error::the test did not run"; exit 1; }
}
one person "$BIN"
one root sudo ROOMLERD_TEST_REQUIRE_ROOT=1 "$BIN"
