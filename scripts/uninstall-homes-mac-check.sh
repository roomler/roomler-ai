#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# #5556 — `install.sh --uninstall` on a Mac: who removes what is in each
# account's home, what is gone afterwards, and what is said where something stays?
#
# It runs the REAL script with the Mac's own sudo and account database, over
# accounts it makes for this and removes again: one that may use sudo, one that
# never signed in and has no login shell, and two with a space or a dash in their
# names. The person at the console, whose login items are loaded, is the runner's.
# Every home gets the login items, the settings folders and things that are not
# ours. Each case lists every home with owner, mode and kind before and after.
#
# `rm` is a program made here that writes down as whom it was started, then starts
# the Mac's own. The script's text is changed for that in the two places that name
# rm, and nowhere else.
#
# ⚠️ It makes an account that may use sudo, and removes /etc/roomler. It runs on a
# runner of GitHub's, and refuses anywhere else.
#
# Usage: scripts/uninstall-homes-mac-check.sh [SCRIPT]
#   SCRIPT  the install script to run. Default: the repo's. The one of before
#           shows the fault: git show <commit>:scripts/install.sh > /tmp/old.sh
#
# What it cannot show: a question of macOS's that waits for an answer (a stand-in
# waits), a home on a server, and what a release's own package left.
set -u
if [ "${RUNNER_ENVIRONMENT:-}" != github-hosted ] || [ "$(uname -s)" != Darwin ]; then
    echo "refused: this makes an account that may use sudo, so it runs on GitHub's macOS runner" >&2
    exit 2
fi
HERE=$(cd "$(dirname "$0")" && pwd)
SCRIPT=${1:-$HERE/install.sh}
ME=$(id -un)
A=person5556 B=other5556 C="space 5556" D=-dash5556
W=$(mktemp -d /private/tmp/homes-check.XXXXXX)
chmod 755 "$W"
FAILED=0
TOTAL=0
OS=Darwin
# The folders an account's settings are in, as the script names them.
eval "$(sed -n '/^account_config_paths() {/,/^}/p' "$HERE/install.sh")"

home_of() { if [ "$1" = root ]; then echo /var/root; else echo "/Users/$1"; fi; }
accounts() { printf '%s\n' "$ME" "$A" "$B" "$C" "$D" root; }
items_of() { printf '%s\n' "$(home_of "$1")/Library/LaunchAgents/com.roomler."{agent,desktop}.plist; }
ours_of() { items_of "$1"; account_config_paths "$(home_of "$1")"; }
as() { # ACCOUNT COMMAND [ARGUMENT ...]: as that account, in its home
    local who=$1; shift
    sudo -H -u "#$(id -u -- "$who")" /bin/sh -c "$1" sh "${@:2}"
}

cleanup() {
    launchctl bootout "gui/$(id -u)/com.roomler.agent" 2>/dev/null
    accounts | while IFS= read -r who; do
        ours_of "$who" | while IFS= read -r p; do sudo rm -rf "$p"; done
    done
    for who in "$A" "$B" "$C" "$D"; do
        sudo dscl . -delete "/Users/$who"
        sudo rm -rf "/Users/$who" "/Users/$who.away"
    done
    rm -rf "$HOME/Library/Application Support/check5556" "$HOME/Library/LaunchAgents/com.example.check5556.plist"
    sudo rm -rf "/etc/sudoers.d/$A" /etc/roomler /Users/Shared/disk5556 "$W"
}
[ ! -e /etc/roomler ] || { echo "refused: Roomler is on this Mac" >&2; exit 2; }
while IFS= read -r p; do
    [ ! -e "$p" ] || { echo "refused: $p is here already" >&2; exit 2; }
done <<<"$(ours_of "$ME")"
trap cleanup EXIT

n=5550
for who in "$A" "$B" "$C" "$D"; do
    n=$((n + 1))
    shell=/usr/bin/false; [ "$who" != "$A" ] || shell=/bin/zsh
    sudo dscl . -create "/Users/$who"
    for kv in "UniqueID $n" "PrimaryGroupID 20" "UserShell $shell"; do
        # shellcheck disable=SC2086 # a key and its value
        sudo dscl . -create "/Users/$who" $kv
    done
    sudo dscl . -create "/Users/$who" NFSHomeDirectory "/Users/$who"
    sudo install -d -m 750 -o "$n" -g 20 "/Users/$who"
    [ "$(id -u -- "$who" 2>/dev/null)" = "$n" ] || { echo "VOID: the account $who could not be made" >&2; exit 2; }
done
sudo dseditgroup -o edit -a "$A" -t user admin
echo "$A ALL=(ALL) NOPASSWD: ALL" | sudo tee "/etc/sudoers.d/$A" >/dev/null
sudo chmod 440 "/etc/sudoers.d/$A"

# The rm: "uid euid gid egid [the kernel's group list] folder terminal files|variables|path".
cat >"$W/rm.c" <<'C'
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <unistd.h>
extern char **environ;
int main(int argc, char **argv) {
    gid_t g[64]; char d[1024], *at = getcwd(d, sizeof d); int fds = 0, held = 0, uid = -1;
    for (int i = 3; i < 256; i++) if (fcntl(i, F_GETFD) != -1) fds++;
    int n = syscall(SYS_getgroups, 64, g), tty = open("/dev/tty", O_RDWR);
    FILE *f = fopen(W "/removals", "a");
    if (!f) return 9;
    fprintf(f, "%d %d %d %d [", getuid(), geteuid(), getgid(), getegid());
    for (int i = 0; i < n; i++) fprintf(f, i ? " %d" : "%d", g[i]);
    fprintf(f, "] %s %s %d|", at ? at : "?", tty < 0 ? "none" : "one", fds);
    for (char **e = environ; *e; e++) { for (char *c = *e; *c && *c != '='; c++) fputc(*c, f); fputc(' ', f); }
    fprintf(f, "|%s\n", argv[argc - 1]);
    fclose(f);
    if ((f = fopen(W "/waits", "r"))) { held = fscanf(f, "%d", &uid) == 1 && uid == (int)getuid(); fclose(f); }
    if (held) sleep(600);
    if (tty >= 0) close(tty);
    execv("/bin/rm", argv);
    return 9;
}
C
cc -Wno-deprecated-declarations -DW="\"$W\"" -o "$W/rm" "$W/rm.c" || exit 2
sed -e "s#if rm -rf -- #if $W/rm -rf -- #" -e "s#\"/bin/rm\", \"-rf\"#\"$W/rm\", \"-rf\"#" "$SCRIPT" >"$W/install.sh"
CHANGED=$(diff "$SCRIPT" "$W/install.sh" | grep -c '^>')
[ "$CHANGED" -ge 1 ] || { echo "VOID: no rm of the script's was found" >&2; exit 2; }
chmod 644 "$W/install.sh"
# Nobody at the console: at the login window it is root's. A stand-in for `stat` says so.
mkdir "$W/console"
# shellcheck disable=SC2016 # expanded by the stand-in
printf '#!/bin/sh\n[ "$*" != "-f %%Su /dev/console" ] || { echo root; exit 0; }\nexec /usr/bin/stat "$@"\n' >"$W/console/stat"
chmod 755 "$W/console/stat"

fill() {
    launchctl bootout "gui/$(id -u)/com.roomler.agent" 2>/dev/null
    sudo rm -rf /Users/Shared/disk5556 "$W/waits" "/Users/$A/Library" "/Users/$B/Library" "/Users/$C/Library" "/Users/$D/Library"
    sudo mkdir -p /etc/roomler; echo 'x = 1' | sudo tee /etc/roomler/config.toml >/dev/null
    accounts | while IFS= read -r who; do
        # shellcheck disable=SC2016 # expanded by the account's shell
        as "$who" '
            items="$HOME/Library/LaunchAgents"; other="$HOME/Library/Application Support/check5556"
            mkdir -p "$items" "$other"; echo kept >"$other/a file"; echo kept >"$items/com.example.check5556.plist"
            for p do
                case "$p" in *.plist) echo "<plist/>" >"$p"; continue ;; esac
                mkdir -p "$p/logs/a folder"; (umask 077; echo "x = 1" >"$p/config.toml"); echo x >"$p/logs/a folder/day.log"
            done' "$(items_of "$who" | head -1)" "$(items_of "$who" | tail -1)" \
            "$(account_config_paths "$(home_of "$who")" | sed -n 1p)" \
            "$(account_config_paths "$(home_of "$who")" | sed -n 2p)" \
            "$(account_config_paths "$(home_of "$who")" | sed -n 3p)" </dev/null
    done
    # The person at the console has theirs loaded.
    item=$(items_of "$ME" | head -1)
    cat >"$item" <<L
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>Label</key><string>com.roomler.agent</string>
<key>ProgramArguments</key><array><string>/bin/sleep</string><string>3600</string></array><key>RunAtLoad</key><true/></dict></plist>
L
    launchctl bootstrap "gui/$(id -u)" "$item" || { echo "VOID: the login item does not load" >&2; touch "$W/void"; }
}
# Every entry of the homes; the console person's is in use, so only the folders ours are in.
list() {
    sudo find "/Users/$A" "/Users/$B" "/Users/$C" "/Users/$D" "$HOME/Library/LaunchAgents" \
        "$HOME/Library/Application Support/check5556" /var/root/Library/LaunchAgents \
        "/var/root/Library/Application Support/check5556" /Users/Shared/disk5556 \
        -exec stat -f '%Su:%Sg %Sp %N' {} + 2>/dev/null | sort -k3
}
{
    accounts | while IFS= read -r who; do ours_of "$who"; done
    account_config_paths "$HOME" | sed 's|.*/|/Users/Shared/disk5556/|'
} >"$W/ours"
not_ours() { grep -v -F -f "$W/ours" "$1"; }
# How many login items and settings folders each account still has: "name:2+3".
state() {
    accounts | while IFS= read -r who; do
        i=0; c=0
        while IFS= read -r p; do
            sudo test -e "$p" || sudo test -L "$p" || continue
            case "$p" in *.plist) i=$((i + 1)) ;; *) c=$((c + 1)) ;; esac
        done <<<"$(ours_of "$who")"
        [ "$who" != "$ME" ] || who=console
        printf '%s:%s+%s ' "$who" "$i" "$c"
    done
}
# As whom each removal in a home ran: "root 0, the account 9, somebody else 0".
by_whom() {
    local r=0 own=0 else_=0 ids vars p who u g
    while IFS='|' read -r ids vars p; do
        case "$p" in /Users/*) ;; *) continue ;; esac
        who=${p#/Users/}; who=${who%%/*}; u=$(id -u -- "$who"); g=$(id -g -- "$who")
        case "$ids" in
            "0 "*) r=$((r + 1)) ;;
            "$u $u $g $g [$g] / none 0")
                case " $vars" in *" HOME "*|*" SUDO_"*|*" PATH "*) else_=$((else_ + 1)) ;; *) own=$((own + 1)) ;; esac ;;
            *) else_=$((else_ + 1)) ;;
        esac
    done <"$W/removals"
    echo "root $r, the account $own, somebody else $else_"
}

is() { [ "$2" = "$3" ] || WHY="$WHY"$'\n'"    $1: $2; want $3"; }
says() { grep -Fq -- "$1" "$W/out" || WHY="$WHY"$'\n'"    it does not say: $1"; }
# uninstall ACCOUNT COMMAND: with the homes listed before and after.
uninstall() {
    WHY=""
    : >"$W/removals"; chmod 666 "$W/removals"
    list >"$W/before"; [ -s "$W/before" ] || touch "$W/void"
    T0=$(date +%s)
    as "$1" "cd /; $2" >"$W/out" 2>&1 </dev/null
    RC=$?
    TOOK=$(($(date +%s) - T0))
    list >"$W/after"
    WHOM=$(by_whom)
    is "what is not ours, changed" "$(diff <(not_ours "$W/before") <(not_ours "$W/after") | grep -c '^[<>]')" 0
    is "/etc/roomler" "$([ -e /etc/roomler ] && echo there || echo gone)" "${MACHINE:-gone}"
}
check() { # NAME, then the case's own tests have set WHY
    TOTAL=$((TOTAL + 1))
    if [ -z "$WHY" ]; then echo "PASS $1 (exit $RC, $TOOK s; removals in the homes: $WHOM)"; return; fi
    FAILED=$((FAILED + 1))
    echo "FAIL $1 (exit $RC, $TOOK s; removals in the homes: $WHOM):$WHY"
    sed 's/^/    | /' "$W/out"
}
none_by_root() { case "$WHOM" in "root 0, the account "*", somebody else 0") ;; *) is "removals in the homes" "$WHOM" "root 0, the account <all>, somebody else 0" ;; esac; }

GO="sh $W/install.sh --uninstall"
echo "$(sw_vers -productVersion), $(basename "$SCRIPT"), $CHANGED place(s) of rm. Accounts: the person at the console and"
echo "$A (may use sudo), $B (no login shell), \"$C\", \"$D\"; nobody has signed in to the four."
fill
FULL="console:2+3 $A:2+3 $B:2+3 $C:2+3 $D:2+3 root:2+3 "
[ "$(state)" = "$FULL" ] || { echo "VOID: the homes are not filled: $(state)" >&2; exit 2; }
echo "One home, filled:"; list | grep -F "/Users/$A" | sed 's/^/    /'

for with in sudo ""; do
    fill
    uninstall "$A" "$with $GO"
    is "exit code" "$RC" 0; says "==> done."; none_by_root
    is "left" "$(state)" "console:0+0 $A:0+0 $B:0+3 $C:0+3 $D:0+3 root:0+0 "
    is "the login item, loaded" "$(launchctl print "gui/$(id -u)/com.roomler.agent" >/dev/null 2>&1 && echo yes || echo no)" no
    stop=$(grep -n "stopping gui/$(id -u)/com.roomler.agent" "$W/out" | cut -d: -f1)
    gone=$(grep -n "removed $(items_of "$ME" | head -1)" "$W/out" | cut -d: -f1)
    is "stopped before its file went" "$([ "${stop:-9999}" -lt "${gone:-0}" ] && echo yes || echo no)" yes
    check "typed by a person who may use sudo, ${with:-and without it}"
done
echo "What was removed in the homes, and as whom:"; grep '/Users/' "$W/removals" | sed 's/^/    /'

uninstall "$A" "sudo $GO"
is "exit code" "$RC" 0; is "removals in the homes" "$WHOM" "root 0, the account 0, somebody else 0"
check "a second time, with nothing left to remove"

fill
MACHINE=there uninstall "$A" "sudo $GO --keep-config"
is "exit code" "$RC" 0; none_by_root
is "left" "$(state)" "console:0+3 $A:0+3 $B:0+3 $C:0+3 $D:0+3 root:0+3 "
check "--keep-config: the login items alone"

# As root with nobody at the console: whose settings go is SUDO_USER's to say.
for who in "" "$B" "$C" "$D"; do
    fill
    uninstall root "env -i PATH=$W/console:/usr/bin:/bin:/usr/sbin:/sbin ${who:+SUDO_USER='$who'} $GO"
    is "exit code" "$RC" 0; none_by_root
    want=""
    for of in console "$A" "$B" "$C" "$D"; do
        left=3; [ "$of" != "$who" ] || left=0
        want="$want$of:0+$left "
    done
    is "left" "$(state)" "${want}root:0+0 "
    check "nobody signed in, root for ${who:-nobody}"
done

fill
sudo mv "/Users/$B" "/Users/$B.away"
uninstall "$A" "sudo $GO"
sudo mv "/Users/$B.away" "/Users/$B"
is "exit code" "$RC" 0; none_by_root; says "NOTE: the home of $B (/Users/$B) is not there now."
is "left" "$(state)" "console:0+0 $A:0+0 $B:2+3 $C:0+3 $D:0+3 root:0+0 "
check "a home that is not there"

on_another_disk() {
    # shellcheck disable=SC2016 # expanded by the account's shell
    as "$A" 'mv "$HOME/Library/Application Support" "$1" && ln -s "$1" "$HOME/Library/Application Support"' /Users/Shared/disk5556
}
fill; on_another_disk
uninstall "$A" "sudo $GO"
is "exit code" "$RC" 0; none_by_root
is "left" "$(state)" "console:0+0 $A:0+0 $B:0+3 $C:0+3 $D:0+3 root:0+0 "
check "an account that keeps its settings on another disk"

# What a run with sudo of an earlier release left as root's in the person's home.
names() { # ACCOUNT, REASON: named, with a command, and the rest went on
    is "exit code" "$RC" 1; none_by_root
    # #5558 — and on this way out too, how the credential is revoked.
    says "==> Now remove the device in the dashboard (Devices → remove): that revokes its"
    is "says it is done" "$(grep -c '^==> done' "$W/out")" 0
    says "error: the uninstall did not complete:"
    says "could not remove what Roomler left in the home of $1: $2"
    is "accounts named" "$(grep -c '^WARNING: could not remove what' "$W/out")" 1
    CMD=$(sed -n "s/^WARNING: could not remove what .* As $1, run: //p" "$W/out")
    case "$CMD" in "rm -rf -- '/Users/$1/"*) ;; *) WHY="$WHY"$'\n'"    the command: $CMD" ;; esac
}
stays() { # the folder whose credential stays, or nothing
    is "the credential that stays" "$(sed -n 's/^==> \(.*\) holds a credential of this device\. It works until the device is removed in the dashboard\.$/\1/p' "$W/out")" "$1"
}
hands_back() { # what the command that hands root's folder back is, or nothing; it comes twice, as the failure does
    BACK=$(sed -n 's/^ *\(sudo chown .*\)/\1/p' "$W/out" | sort -u)
    is "the command that hands the folder back" "$BACK" "$1"
    [ -z "$1" ] || is "times it is printed" "$(grep -c "^    $A is an administrator of this Mac and can run this first:$" "$W/out")" 2
}
then_goes() { # NAME: the command that was printed does the rest
    WHY=""; WHOM=-; T0=$(date +%s)
    as "$A" "$CMD" >"$W/out" 2>&1; RC=$?; TOOK=$(($(date +%s) - T0))
    is "exit code" "$RC" 0
    is "left" "$(state)" "console:0+0 $A:0+0 $B:0+3 $C:0+3 $D:0+3 root:0+0 "
    check "$1"
}
THEIRS="belongs to another account, probably to root from an earlier install or run with sudo, and an administrator of this Mac"
AN="console:0+0 $A:0+1 $B:0+3 $C:0+3 $D:0+3 root:0+0 "
FIRST=$(account_config_paths "/Users/$A" | head -1)

# Typed with sudo, and without it under the Mac's other shell.
for GO_AS in "sudo $GO" "dash ${GO#sh }"; do
    S=${GO_AS%% /*}
    fill; sudo chown -R root "$FIRST"
    uninstall "$A" "$GO_AS"
    names "$A" "something in $FIRST $THEIRS"; is "left" "$(state)" "$AN"
    stays "$FIRST"; hands_back "sudo chown -RP $A \"$FIRST\""
    check "a settings folder that is root's: named, and the rest goes on ($S)"
    as "$A" "$BACK"
    then_goes "and once the person handed it back, the command does it ($S)"

    fill; sudo chown -R root "$FIRST/logs"
    uninstall "$A" "$GO_AS"
    names "$A" "something in $FIRST $THEIRS"; is "left" "$(state)" "$AN"
    is "the settings file" "$(sudo test -e "$FIRST/config.toml" && echo there || echo gone)" gone
    stays ""; hands_back "sudo chown -RP $A \"$FIRST/logs\""
    check "only the logs in it are root's: the settings file goes, the logs are named ($S)"
    as "$A" "$BACK"
    then_goes "and then the logs ($S)"

    # The person is in the group admin that may write there, and the process that removes is not.
    fill; sudo chown root:admin "/Users/$A/Library/LaunchAgents"; sudo chmod 775 "/Users/$A/Library/LaunchAgents"
    uninstall "$A" "$GO_AS"
    names "$A" "/Users/$A/Library/LaunchAgents $THEIRS"; is "left" "$(state)" "console:0+0 $A:2+0 $B:0+3 $C:0+3 $D:0+3 root:0+0 "
    stays ""; hands_back "sudo chown $A \"/Users/$A/Library/LaunchAgents\""
    check "the folder of the login items is root's, and only its group may write there ($S)"
    as "$A" "$BACK"
    then_goes "and there too ($S)"
done

# The command is for who typed this and their own home alone.
MINE=$(account_config_paths "$HOME" | head -1)
fill; sudo chown -R root "$MINE"
uninstall "$A" "sudo $GO"
names "$ME" "something in $MINE $THEIRS"; stays "$MINE"; hands_back ""
is "left" "$(state)" "console:0+1 $A:0+0 $B:0+3 $C:0+3 $D:0+3 root:0+0 "
check "the same in the home of the person at the console, who did not type it: no such command"
sudo chown -R "$ME" "$MINE"
fill; sudo dseditgroup -o edit -d "$A" -t user admin; sudo chown -R root "$FIRST"
uninstall "$A" "sudo $GO"
sudo dseditgroup -o edit -a "$A" -t user admin
names "$A" "something in $FIRST $THEIRS"; stays "$FIRST"; hands_back ""
check "nor for a person who is no administrator"

fill; on_another_disk; sudo chown -R root "/Users/Shared/disk5556/${FIRST##*/}"
uninstall "$A" "sudo $GO"
names "$A" "something in $FIRST $THEIRS"; is "left" "$(state)" "$AN"
stays "$FIRST"; hands_back ""
check "the same for an account that keeps its settings on another disk: no such command"

fill; sudo chown root "$FIRST/config.toml" "/Users/$A/Library/LaunchAgents/com.roomler.agent.plist"
uninstall "$A" "sudo $GO"
is "exit code" "$RC" 0; none_by_root
is "left" "$(state)" "console:0+0 $A:0+0 $B:0+3 $C:0+3 $D:0+3 root:0+0 "
check "files of root's in the person's own folders"

fill; id -u -- "$B" >"$W/waits"; chmod 644 "$W/waits"
uninstall "$A" "sudo $GO"
names "$B" "it did not end within 30 seconds"; stays ""; hands_back ""
is "left" "$(state)" "console:0+0 $A:0+0 $B:2+3 $C:0+3 $D:0+3 root:0+0 "
is "ended within 30 to 60 s" "$([ "$TOOK" -ge 30 ] && [ "$TOOK" -le 60 ] && echo yes || echo "no, $TOOK s")" yes
is "processes of $B's still there" "$(pgrep -U "$(id -u -- "$B")" | wc -l | tr -d ' ')" 0
check "a step that waits for an answer nobody gives"

[ ! -e "$W/void" ] || { echo "VOID: something above could not be set up or listed" >&2; exit 2; }
echo "$((TOTAL - FAILED)) of $TOTAL cases passed"
[ "$FAILED" = 0 ]
