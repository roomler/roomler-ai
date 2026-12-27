#!/usr/bin/env bash
# `codesign <arguments>`, once: what every step does today. The next commit
# makes it try again when Apple's timestamp service does not answer (#5340).
set -uo pipefail
[ $# -gt 0 ] || { echo "usage: codesign-retry.sh <codesign arguments>" >&2; exit 2; }
codesign "$@"
