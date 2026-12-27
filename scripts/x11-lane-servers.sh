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
  for id in $(loginctl list-sessions --no-legend --no-pager | awk '{ print $1 }'); do
    loginctl show-session "$id" --no-pager || true
  done
  sudo systemctl --no-pager status 'x11-lane-*' || true
  sudo journalctl --no-pager --lines=20 --unit='x11-lane-*' || true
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

# Opens a login session as a login screen does: through PAM, whose PAM_TTY and
# PAM_XDISPLAY name the display. It stands until this program is told to end.
SESSION='
import ctypes as C, signal, sys
signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGTERM])
CONV = C.CFUNCTYPE(C.c_int, C.c_int, C.c_void_p, C.c_void_p, C.c_void_p)
class Conv(C.Structure):
    _fields_ = [("conv", CONV), ("data", C.c_void_p)]
def must(what, rc):
    if rc != 0:
        sys.exit(f"{what}: PAM says {rc}")
pam, handle = C.CDLL("libpam.so.0"), C.c_void_p()
conv, display = Conv(CONV(lambda *_: 19), None), C.create_string_buffer(sys.argv[2].encode())
must("start", pam.pam_start(b"login", sys.argv[1].encode(), C.byref(conv), C.byref(handle)))
for item in (3, 11):
    must("the display", pam.pam_set_item(handle, item, display))
must("the type", pam.pam_putenv(handle, b"XDG_SESSION_TYPE=x11"))
must("the session", pam.pam_open_session(handle, 0))
signal.sigwait([signal.SIGTERM])
pam.pam_close_session(handle, 0)
'

# An active X11 session of the account $2 on `:$1`.
login() {
  sudo systemd-run --quiet --collect --unit="x11-lane-$1" python3 -c "$SESSION" "$2" ":$1"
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
