#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# #5457 — `install.sh --uninstall`, started inside a session of the daemon that it
# stops first: does it finish? The stop ends the session, so the script has to go on
# outside of it, or say no before it has stopped anything.
#
# It runs the REAL script. A stand-in is the daemon: it bears its name, sits in its
# unit (Linux) or job (macOS), and runs one command as the daemon runs a session's: a
# process group of its own, the output on a pipe. On a SIGTERM it ends as the daemon
# does, and where no systemd unit ends what it leaves it ends the command's group
# first, politely and then hard.
#
# ⚠️ It installs and removes a system service and /etc/roomler. It runs on a runner of
# GitHub's or in a throwaway container, and refuses anywhere else.
#
# Usage: scripts/uninstall-in-session-check.sh [SCRIPT]
#   SCRIPT  the install script to run. Default: the repo's. The one of before shows the
#           cut: git show <commit>:scripts/install.sh > /tmp/old.sh
#   With no systemd and no launchd (a container) the daemon is started by hand.
#
# What it cannot show: the real daemon and its real session, a password that sudo asks
# for, a removed package (the stand-in has none). The labs read those.
#
# A script from a pipe is refused in a session: its text is gone by then.
set -u
if [ "${RUNNER_ENVIRONMENT:-}" != github-hosted ] && [ ! -f /.dockerenv ]; then
    echo "refused: this removes a system service, so it runs on GitHub's runner or in a container" >&2
    exit 2
fi
HERE=$(cd "$(dirname "$0")" && pwd)
SCRIPT=${1:-$HERE/install.sh}
W=/var/tmp/uninstall-check
LOG=/var/log/roomler-uninstall.log
UNIT=/etc/systemd/system/roomlerd.service
JOB=/Library/LaunchDaemons/com.roomler.daemon.plist
BIN=/usr/local/bin/roomlerd
FAILED=0

if [ "$(uname -s)" = Darwin ]; then MANAGER=launchd
elif [ -d /run/systemd/system ]; then MANAGER=systemd
else MANAGER=none; fi
root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo -n "$@"; fi; }

root rm -rf "$W"
root mkdir -p "$W"
root chmod 755 "$W"
MINE=$(mktemp -d)
trap 'root rm -rf "$W" "$MINE"' EXIT

# The stand-in's work: one command from $W/cmd, its output into $W/out.
cat > "$MINE/daemon.pl" <<'P'
use strict; use POSIX; use IO::Handle;
my ($W, $ends_the_group) = @ARGV; my $k;
$SIG{TERM} = sub {
    # Who runs at the end, for the check that the copy of the script is out.
    system("ps -axo pid=,ppid=,stat=,args= > $W/at-the-end 2>/dev/null");
    if ($k && $ends_the_group) { kill 15, -$k; select undef, undef, undef, 1; kill 9, -$k }
    elsif ($k) { kill 9, $k }
    POSIX::_exit(0);
};
select undef, undef, undef, 0.1 until -e "$W/cmd";
pipe R, C; $k = fork();
if (!$k) {
    setpgid(0, 0); $SIG{TERM} = "DEFAULT";
    open STDIN, "<", "/dev/null"; open STDOUT, ">&C"; open STDERR, ">&C"; close R; close C;
    exec "sh", "$W/cmd";
}
close C; open L, ">", "$W/out"; L->autoflush(1);
print L $_ while sysread R, $_, 4096;
print L "(the command has ended)\n"; sleep 1 while 1;
P
# A program with the daemon's name: a script's name is its interpreter's on macOS.
cat > "$MINE/roomlerd.c" <<'C'
#include <signal.h>
#include <sys/wait.h>
#include <unistd.h>
static pid_t child;
static void ends(int s) { if (child > 0) kill(child, s); }
int main(int argc, char **argv) {
    (void)argc;
    signal(SIGTERM, ends);
    child = fork();
    if (child == 0) { signal(SIGTERM, SIG_DFL); execv("/usr/bin/perl", argv); _exit(127); }
    while (waitpid(child, 0, 0) < 0) {}
    return 0;
}
C
if [ $MANAGER = launchd ]; then
    cc -o "$MINE/roomlerd" "$MINE/roomlerd.c" || exit 2
else
    # A script bears its own name on Linux, and a bare image has no compiler.
    { echo '#!/usr/bin/perl'; cat "$MINE/daemon.pl"; } > "$MINE/roomlerd"
fi
root cp "$MINE/daemon.pl" "$W/daemon.pl"

root cp "$SCRIPT" "$W/install.sh"
root chmod 644 "$W/install.sh" "$W/daemon.pl"

# The pid of the stand-in, empty when it does not run.
daemon() { pgrep -x roomlerd 2>/dev/null | head -n 1; }
[ -n "$(command -v pgrep)" ] || daemon() {
    for d in /proc/[0-9]*; do [ "$(cat "$d/comm" 2>/dev/null)" = roomlerd ] && { echo "${d#/proc/}"; return; }; done
}

installs() {
    root rm -rf "$W/cmd" "$W/out" "$W/log" "$W/at-the-end" "$LOG"
    root mkdir -p /etc/roomler /usr/local/bin
    echo 'x = 1' | root tee /etc/roomler/config.toml >/dev/null
    root install -m 755 "$MINE/roomlerd" "$BIN"
    case $MANAGER in
        systemd)
            printf '%s\n' '[Service]' "ExecStart=$BIN $W" 'Restart=always' 'RestartSec=5' '[Install]' 'WantedBy=multi-user.target' |
                root tee "$UNIT" >/dev/null
            root systemctl daemon-reload
            root systemctl enable --now roomlerd.service 2>/dev/null ;;
        launchd)
            root tee "$JOB" >/dev/null <<L
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Label</key><string>com.roomler.daemon</string>
<key>ProgramArguments</key><array><string>$BIN</string><string>$W/daemon.pl</string><string>$W</string><string>1</string></array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/></dict></plist>
L
            root chown root:wheel "$JOB"
            root launchctl bootstrap system "$JOB" ;;
        none) ( "$BIN" "$W" 1 </dev/null >/dev/null 2>&1 & ) ;;
    esac
    for _ in $(seq 1 50); do [ -n "$(daemon)" ] && return 0; sleep 0.2; done
    echo "the stand-in does not run" >&2; exit 2
}

# Whether what an uninstall removes is gone, and the service with it.
removed() {
    root test ! -e /etc/roomler && [ -z "$(daemon)" ] && case $MANAGER in
        systemd) [ "$(systemctl is-enabled roomlerd.service 2>/dev/null)" != enabled ] ;;
        launchd) [ ! -e "$JOB" ] && [ ! -e "$BIN" ] && ! root launchctl print system/com.roomler.daemon >/dev/null 2>&1 ;;
        none) : ;;
    esac
}

red() { echo "RED  $1: $2"; FAILED=1; }

# session <seconds> <line>: the line, run in a session. Returns once the script has
# ended, for the session's reader, for the script's own log, or for neither in time.
session() {
    installs; BEFORE=$(daemon)
    echo "$2" | root tee "$W/cmd.new" >/dev/null
    root mv "$W/cmd.new" "$W/cmd"
    n=0
    while [ "$n" -lt "$1" ]; do
        root grep -q '^(the command has ended)' "$W/out" 2>/dev/null && break
        root grep -q '^==> done\.' "$LOG" 2>/dev/null && break
        n=$((n + 1)); sleep 1
    done
    sleep 2
}
said() {
    for f in "$W/out" "$W/log" "$LOG"; do
        root test -e "$f" && { echo "     -- $f"; root tail -n 8 "$f" | sed 's/^/     /'; }
    done
}

finishes() { # name, line
    session 45 "$2"
    if ! removed; then
        red "$1" "the uninstall was cut: something of it is still here"
    elif ! root grep -q '^==> done\.' "$LOG" 2>/dev/null; then
        red "$1" "nothing says that it is done"
    elif ! root grep -q "$LOG" "$W/out" "$W/log" 2>/dev/null; then
        red "$1" "the session was not told where the log is"
    elif root sh -c "ls -d /var/tmp/roomler-uninstall.*" >/dev/null 2>&1; then
        red "$1" "the script's copy is still here"
    elif [ $MANAGER != systemd ] && root test -s "$W/at-the-end" &&
        ! root awk '$3 ~ /s/ && /roomler-uninstall[.]/ { n = 1 } END { exit !n }' "$W/at-the-end"; then
        # The daemon ends a terminal by its session, so a group of its own is not enough.
        red "$1" "the script's copy did not lead a session of its own"
    else echo "ok   $1"; return; fi
    said
}
refuses() { # name, line
    session 45 "$2"
    if [ "$(daemon)" != "$BEFORE" ] || ! root test -e /etc/roomler/config.toml || [ ! -e "$BIN" ]; then
        red "$1" "something was stopped or removed"
    elif ! root grep -q 'nothing was stopped' "$W/out" || ! root grep -q '^RC=1$' "$W/out"; then
        red "$1" "it does not say so, or its exit code is not 1"
    elif root sh -c "ls -d /var/tmp/roomler-uninstall.*" >/dev/null 2>&1; then
        red "$1" "the script's copy is still here"
    else echo "ok   $1"; return; fi
    said
}
# What a cell left, away again: from outside every session.
clears() {
    root sh "$W/install.sh" --uninstall >/dev/null 2>&1
    root rm -f "$UNIT" "$BIN"
}

echo "# $MANAGER, $(uname -sr), $(basename "$SCRIPT")"
installs
if root sh "$W/install.sh" --uninstall > "$MINE/control" 2>&1 && removed && root test ! -e "$LOG"; then
    echo "ok   control: from outside every session, as ever"
else
    red control "from outside every session"; tail -n 8 "$MINE/control"
fi
clears

# #5558 — a settings folder that will not go: a stand-in for rm refuses it. The end says
# that the credential in it still works, and how it is revoked, on every way out.
root mkdir -p "$W/no"
# shellcheck disable=SC2016 # expanded by the stand-in
printf '%s\n' '#!/bin/sh' 'case "$*" in *" /etc/roomler") exit 1 ;; esac' 'exec /bin/rm "$@"' >"$MINE/rm"
root install -m 755 "$MINE/rm" "$W/no/rm"
for s in sh dash bash; do
    installs
    root env "PATH=$W/no:$PATH" "$s" "$W/install.sh" --uninstall >"$MINE/kept" 2>&1; RC=$?
    WHY=""
    [ "$RC" = 1 ] || WHY="exit code $RC"
    root test -e /etc/roomler/config.toml || WHY="$WHY, the settings are gone"
    for line in "  - could not remove /etc/roomler" "==> done." \
        "==> /etc/roomler holds a credential of this device. It works until the device is removed in the dashboard." \
        "==> Now remove the device in the dashboard (Devices → remove): that revokes its"; do
        n=1; [ "$line" != "==> done." ] || n=0
        [ "$(grep -cFx -- "$line" "$MINE/kept")" = "$n" ] || WHY="$WHY, not $n time(s): $line"
    done
    if [ -z "$WHY" ]; then echo "ok   a settings folder that stays ($s)"
    else red "a settings folder that stays ($s)" "$WHY"; sed 's/^/     /' "$MINE/kept"; fi
    clears
done

finishes "the script a file" "sh $W/install.sh --uninstall"; clears
finishes "the script a file, its output too" "sh $W/install.sh --uninstall > $W/log 2>&1"; clears
finishes "started in the background" \
    "(trap '' HUP; exec sh $W/install.sh --uninstall) > $W/log 2>&1 & sleep 60"; clears
refuses "the script on a pipe" "cat $W/install.sh | sh -s -- --uninstall; echo RC=\$?"; clears
# A shell that reads a pipe is called "sh", and so may a file be in the folder it runs in.
root mkdir -p "$W/ways" "$W/beside"
printf '%s\n' 'echo "a file that is not the script ran"' 'main "$@"' | root tee "$W/beside/sh" >/dev/null
refuses "on a pipe, beside a file with the shell's name" "cd $W/beside && cat $W/install.sh | sh -s -- --uninstall; echo RC=\$?"; clears
# Nor can a saved script be told from such a file when its name does not end in .sh.
root cp "$W/install.sh" "$W/beside/roomler-install"
refuses "a saved copy without .sh in its name" "sh $W/beside/roomler-install --uninstall; echo RC=\$?"; clears
way() { printf '%s\n' '#!/bin/sh' "$2" > "$MINE/way"; root install -m 755 "$MINE/way" "$W/ways/$1"; }
IN_A_WAY="PATH=$W/ways:\$PATH; export PATH; sh $W/install.sh --uninstall; echo RC=\$?"
if [ $MANAGER = systemd ]; then
    # One that runs the copy where it stands, still in the daemon's cgroup.
    way systemd-run 'while :; do case "$1" in -*) shift ;; *) break ;; esac; done; "$@"'
    refuses "the way out leads nowhere" "$IN_A_WAY"; clears
fi
if [ $MANAGER != launchd ]; then
    way systemd-run 'exit 0'; way setsid 'exit 1'
    refuses "the copy never starts" "$IN_A_WAY"; clears
fi
if [ $MANAGER != none ]; then
    refuses "a person who cannot become root" \
        "perl -MPOSIX -e 'my @u = getpwnam(q(nobody)); setgid(\$u[3]); setuid(\$u[2]); exec @ARGV' sh $W/install.sh --uninstall; echo RC=\$?"; clears
fi
[ "$FAILED" = 0 ] && echo "every case holds"
exit "$FAILED"
