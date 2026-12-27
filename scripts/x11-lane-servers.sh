#!/usr/bin/env bash
# The X servers that CI's X11 step asks about beside its own (#2029, the cells of
# roomlerd's `indicator::x11`), and the login sessions on them.
#
#   scripts/x11-lane-servers.sh start         start both, and check them
#   scripts/x11-lane-servers.sh end-sessions  end the sessions; the servers stay
#
# | Display | The server runs as | An active X11 session on it, by logind |
# |---------|--------------------|----------------------------------------|
# | :7077   | nobody             | none                                   |
# | :7078   | root               | this account's                         |
# | :7079   | root               | the account x11-lane's                 |
# | :7080   | root               | none                                   |
#
# For a throwaway host alone, as a CI runner is: it adds an account, starts
# servers as root and opens login sessions. It needs systemd and sudo.
set -euo pipefail
[ "${CI:-}" = true ] || { echo "this is for a CI runner alone (CI=true)"; exit 9; }

fail() {
  echo "::error::$*"
  tail -n 5 /tmp/x70??.log 2>/dev/null || true
  loginctl list-sessions --no-pager || true
  sudo systemctl --no-pager status 'x11-lane-*' || true
  exit 1
}

# An X server on `:$1`, run by the account $2.
serve() {
  sudo -b -u "$2" Xvfb ":$1" -screen 0 1280x1024x24 -noreset -nolisten tcp -ac > "/tmp/x$1.log" 2>&1
  for _ in $(seq 100); do [ -S "/tmp/.X11-unix/X$1" ] && break; sleep 0.1; done
  [ "$(stat -c %U "/tmp/.X11-unix/X$1" 2>/dev/null)" = "$2" ] || fail "no X server of $2 on :$1"
}

# Whether logind names an active X11 session of the account $2 on `:$1`.
has_session() {
  local id
  for id in $(loginctl show-user "$2" --property=Sessions --value 2>/dev/null); do
    [ "$(loginctl show-session "$id" --property=Type --property=State --property=Display 2>/dev/null | sort | tr '\n' ' ')" \
      = "Display=:$1 State=active Type=x11 " ] && return 0
  done
  return 1
}

# A login session of the account $2 on `:$1`, through PAM as a login screen's.
login() {
  sudo systemd-run --quiet --collect --unit="x11-lane-$1" --uid="$2" --property=PAMName=login \
    --setenv=DISPLAY=":$1" --setenv=XDG_SESSION_TYPE=x11 --setenv=XDG_SESSION_CLASS=user \
    sleep infinity
  for _ in $(seq 100); do has_session "$1" "$2" && return 0; sleep 0.1; done
  fail "logind names no active X11 session of $2 on :$1"
}

case "${1:-}" in
  start)
    me=$(id -un)
    [ "$me" != root ] || fail "run it as the account that runs the tests, not as root"
    serve 7077 nobody
    for n in 7078 7079 7080; do serve "$n" root; done
    id x11-lane > /dev/null 2>&1 || sudo useradd --create-home x11-lane
    login 7078 "$me"
    login 7079 x11-lane
    for n in 7079 7080; do ! has_session "$n" "$me" || fail "$me has a session on :$n"; done
    echo "X servers and sessions are up: $me on :7078, x11-lane on :7079, none on :7077 and :7080"
    ;;
  end-sessions)
    sudo systemctl stop x11-lane-7078 x11-lane-7079
    ;;
  *)
    echo "usage: $0 start|end-sessions"
    exit 2
    ;;
esac
