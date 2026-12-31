#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# #3834 — `install.sh --role tunnel` under sudo on a Mac: whose tunnel client
# does it make, and what is root's in the person's home afterwards?
#
# It runs the REAL script with the Mac's own sudo, account database and shell,
# as an account it makes for this and removes again. A small server on loopback
# stands in for ours: it serves the script, a CLI and the enrollment, and takes
# made-up tokens only. The CLI is a stand-in that writes its config where ours
# does, or with --cli a published one. Each case lists the whole home of the
# account before and after.
#
# ⚠️ It makes an account that may use sudo, and installs /usr/local/bin/roomler.
# It runs on a runner of GitHub's, and refuses anywhere else.
#
# Usage: scripts/install-sh-tunnel-mac-check.sh [--cli TARBALL] [SCRIPT]
#   SCRIPT  the install script to run. Default: the repo's. The one of before
#           shows the fault: git show <commit>:scripts/install.sh > /tmp/old.sh
#   --cli   the CLI's macOS archive, in place of the stand-in.
#
# What it cannot show: our real server, and a sudo that asks for a password.
set -u
if [ "${RUNNER_ENVIRONMENT:-}" != github-hosted ] || [ "$(uname -s)" != Darwin ]; then
    echo "refused: this makes an account that may use sudo, so it runs on GitHub's macOS runner" >&2
    exit 2
fi
HERE=$(cd "$(dirname "$0")" && pwd)
CLI=""
if [ "${1:-}" = --cli ]; then CLI=$2; shift 2; fi
SCRIPT=${1:-$HERE/install.sh}
WHO=person3834
H=/Users/$WHO
# RETIRED-NAME-ANCHOR(1): the folder the CLI keeps its config in.
FOLDER="$H/Library/Application Support/ai.roomler.roomler-tunnel"
ROOTS="/var/root/Library/Application Support/${FOLDER##*/}"
MINE="$HOME/Library/Application Support/${FOLDER##*/}"
W=$(mktemp -d /private/tmp/tunnel-check.XXXXXX)
chmod 755 "$W"
BINS=/usr/local/bin
# RETIRED-NAME-ANCHOR(1): the alias install.sh keeps beside the CLI.
ALIAS=$BINS/roomler-tunnel
FAILED=0
TOTAL=0

cleanup() {
    [ -z "${SRV:-}" ] || kill "$SRV" 2>/dev/null
    sudo rm -f "/etc/sudoers.d/$WHO"
    sudo sysadminctl -deleteUser "$WHO" >/dev/null 2>&1
    sudo rm -rf "$H" "$ROOTS" "$MINE" "$W" "$BINS/roomler" "$ALIAS"
}
trap cleanup EXIT

if id "$WHO" >/dev/null 2>&1 || [ -e "$H" ] || [ -e "$BINS/roomler" ] || [ -e "$MINE" ]; then
    echo "refused: $WHO, its home, a roomler CLI or its config is on this Mac already" >&2
    trap - EXIT
    exit 2
fi
sudo sysadminctl -addUser "$WHO" -password "$(uuidgen)" -home "$H" >/dev/null 2>&1
sudo createhomedir -c -u "$WHO" >/dev/null 2>&1
UID_OF=$(id -u "$WHO") || { echo "VOID: the account could not be made" >&2; exit 2; }
[ -d "$H/Library" ] || sudo mkdir -p "$H/Library/Application Support"
sudo chown -R "$WHO" "$H"
echo "$WHO ALL=(ALL) NOPASSWD: ALL" | sudo tee "/etc/sudoers.d/$WHO" >/dev/null
sudo chmod 440 "/etc/sudoers.d/$WHO"

if [ -z "$CLI" ]; then
    # What the CLI does of the enrollment: ask the server, then write the config
    # as a private file that is renamed into place.
    mkdir "$W/cli"
    cat >"$W/cli/roomler" <<'STANDIN'
#!/bin/sh
[ "${1:-}" != --version ] || { echo "roomler 0.0.1"; exit 0; }
while [ $# -gt 0 ]; do
    case "$1" in --server) server=$2 ;; --token) token=$2 ;; --name) name=$2 ;; esac
    shift
done
# RETIRED-NAME-ANCHOR(1): the folder the CLI keeps its config in.
d="$HOME/Library/Application Support/ai.roomler.roomler-tunnel"
curl -fsS -o /dev/null --data "{\"enrollment_token\":\"$token\"}" "$server/api/tunnel-client/enroll" || exit 1
mkdir -p "$d" && umask 077 && printf 'machine_name = "%s"\n' "$name" >"$d/config.tmp" &&
    mv -f "$d/config.tmp" "$d/config.toml" || exit 1
echo "Enrolled. Config written to $d/config.toml"
STANDIN
    chmod 755 "$W/cli/roomler"
    CLI=$W/cli.tar.gz
    tar -czf "$CLI" -C "$W/cli" roomler
fi

cat >"$W/server.py" <<'PY'
import hashlib, http.server, json, socketserver, sys
script, cli = (open(p, "rb").read() for p in sys.argv[1:3])
log = sys.argv[3]
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def say(self, code, body):
        self.send_response(code)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def road(self):
        # A proxy is asked for the whole address, a server for its path.
        if self.path.startswith("http://"):
            return "proxy", "/" + self.path.split("/", 3)[3]
        return "direct", self.path
    def do_GET(self):
        path = self.road()[1].split("?")[0]
        if path == "/install.sh": return self.say(200, script)
        if path == "/api/tunnel/installer/macos": return self.say(200, cli)
        if path == "/api/tunnel/installer/macos/health":
            return self.say(200, json.dumps({"tag": "tunnel-v0.0.1", "platform": "macos",
                "filename": "roomler-cli.tar.gz", "size": len(cli),
                "digest": "sha256:" + hashlib.sha256(cli).hexdigest()}, separators=(",", ":")).encode())
        self.say(404, b"")
    def do_POST(self):
        road, path = self.road()
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        good = path == "/api/tunnel-client/enroll" and body.get("enrollment_token") == "a-made-up-token"
        with open(log, "a") as f: f.write("enroll %s %s\n" % (road, "taken" if good else "refused"))
        if good: self.say(200, b'{"tunnel_client_token":"a-made-up-client-token","tunnel_client_id":"row-1"}')
        else: self.say(403, b'{"error":"this token is not known"}')
# Not http.server's own server class: it asks for this host's name first, and
# on a runner that can take longer than every case together.
socketserver.ThreadingTCPServer.daemon_threads = True
s = socketserver.ThreadingTCPServer(("127.0.0.1", 0), H)
print(s.server_address[1], flush=True)
s.serve_forever()
PY
: >"$W/asked"
python3 -I "$W/server.py" "$SCRIPT" "$CLI" "$W/asked" >"$W/port" 2>"$W/server.err" &
SRV=$!
disown "$SRV"
n=0
while [ ! -s "$W/port" ] && [ "$n" -lt 60 ]; do sleep 0.5; n=$((n + 1)); done
PORT=$(cat "$W/port")
[ -n "$PORT" ] || { echo "VOID: the stand-in server did not start" >&2; cat "$W/server.err" >&2; exit 2; }
URL=http://127.0.0.1:$PORT

# Every entry of the account's home with its owner and mode.
home() { sudo find "$H" -exec stat -f '%u %Sp %N' {} + 2>>"$W/unread" | sort -k3; }
owner() { sudo stat -f '%u %Lp' "$1" 2>/dev/null || echo none; }
fresh() {
    sudo rm -rf "$FOLDER" "$ROOTS" "$MINE" "$BINS/roomler" "$ALIAS"
    : >"$W/asked"
}
# as_person COMMAND: a login of the account's, in its home, as its Terminal is.
as_person() { sudo -H -u "$WHO" /bin/sh -c "cd && $1"; }
GO="--role tunnel --server $URL --name check"
check() { # NAME, then the case's own tests have set WHY
    TOTAL=$((TOTAL + 1))
    if [ -z "$WHY" ]; then echo "PASS $1"; return; fi
    FAILED=$((FAILED + 1))
    echo "FAIL $1:$WHY"
    sed 's/^/    | /' "$W/out"
}
is() { [ "$2" = "$3" ] || WHY="$WHY"$'\n'"    $1: $2, want $3"; }
says() { grep -Fq -- "$1" "$W/out" || WHY="$WHY"$'\n'"    it does not say: $1"; }
# run COMMAND: as the person, with the home listed before and after.
run() {
    WHY=""
    home >"$W/before"
    as_person "$1" >"$W/out" 2>&1
    RC=$?
    home >"$W/after"
    NEW_ROOTS=$(diff "$W/before" "$W/after" | grep -c '^> 0 ')
}

echo "The account: uid $UID_OF. Each case wants, besides its own words: no new entry of root's in"
echo "the person's home, and the config theirs with mode 600 where there is one."
CFG=$FOLDER/config.toml

fresh
run "curl -fsSL $URL/install.sh | sudo sh -s -- $GO --token a-made-up-token"
is "exit code" "$RC" 0; is "the config's owner and mode" "$(owner "$CFG")" "$UID_OF 600"
is "new entries of root's in the home" "$NEW_ROOTS" 0; is "the server" "$(cat "$W/asked")" "enroll direct taken"
says "==> done."
check "piped into sudo"

fresh
as_person "curl -fsSL $URL/install.sh -o install.sh"
run "sudo sh install.sh $GO --token a-made-up-token"
is "exit code" "$RC" 0; is "the config's owner and mode" "$(owner "$CFG")" "$UID_OF 600"
is "new entries of root's in the home" "$NEW_ROOTS" 0; says "==> done."
check "as a file, under sudo"

fresh
run "sh install.sh $GO --token a-made-up-token"
is "exit code" "$RC" 0; is "the config's owner and mode" "$(owner "$CFG")" "$UID_OF 600"
is "new entries of root's in the home" "$NEW_ROOTS" 0; says "==> done."
check "without sudo, as before"

fresh
run "curl -fsSL $URL/install.sh | sudo sh -s -- $GO --token another-token"
[ "$RC" != 0 ] || WHY="$WHY"$'\n'"    exit code 0 for a refused enrollment"
is "the config" "$(owner "$CFG")" none; is "new entries of root's in the home" "$NEW_ROOTS" 0
is "the server" "$(cat "$W/asked")" "enroll direct refused"
if grep -Fq '==> done.' "$W/out"; then WHY="$WHY"$'\n'"    it says done"; fi
check "a refused token ends the script"

fresh
run "sudo sh install.sh $GO"
is "exit code" "$RC" 0; is "the config" "$(owner "$CFG")" none
is "new entries of root's in the home" "$NEW_ROOTS" 0; says "enroll later as $WHO, without sudo, with:"
check "without a token"

fresh
run "sudo env http_proxy=$URL sh install.sh $GO --token a-made-up-token"
is "exit code" "$RC" 0; is "the server" "$(cat "$W/asked")" "enroll proxy taken"
is "the config's owner and mode" "$(owner "$CFG")" "$UID_OF 600"
check "a proxy the run was given reaches the enrollment"

# HOME names another account than the one behind sudo: the account counts.
fresh
run "sudo env HOME=/Users/$(id -un) sh install.sh $GO --token a-made-up-token"
is "exit code" "$RC" 0; is "the config's owner and mode" "$(owner "$CFG")" "$UID_OF 600"
is "the config in the home HOME names" "$(owner "$MINE/config.toml")" none
check "HOME names another account"

# Nobody behind sudo: root enrolls for itself, in its own home.
for none in "env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin HOME=/var/root" \
    "env HOME=/var/root SUDO_UID=0" "env HOME=/var/root SUDO_UID=99999" "env HOME=/var/root SUDO_UID=$WHO"; do
    fresh
    run "sudo $none sh $H/install.sh $GO --token a-made-up-token"
    is "exit code" "$RC" 0; is "the config in the person's home" "$(owner "$CFG")" none
    is "the config in root's home" "$(owner "$ROOTS/config.toml")" "0 600"
    is "new entries of root's in the home" "$NEW_ROOTS" 0
    check "nobody behind sudo (${none##* })"
done

# A Mac where sudo enrolled before #3834: root's folder, the client's id in it.
# Made by hand here, so that it stands whether or not the CLI would make it.
stopped() { # what every stop before the download has in common
    is "exit code" "$RC" 1; is "the server's enrollments" "$(cat "$W/asked")" "${1:-}"
    says "error: not enrolled"; is "the CLI" "$(owner "$BINS/roomler")" "${2:-none}"
    is "changes in the home" "$(diff "$W/before" "$W/after" | grep -c '^[<>]')" 0
}
fresh
run "sudo sh install.sh --role tunnel --server $URL --no-enroll"
as_person "$BINS/roomler enroll --server $URL --token a-made-up-token --name check" >"$W/out" 2>&1
sudo chown -R root "$FOLDER"
is "root's folder" "$(owner "$FOLDER")" "0 755"; is "root's config" "$(owner "$CFG")" "0 600"
check "the state of before: root's folder in the person's home"
KEPT=$(sudo cat "$CFG.instance-id" 2>/dev/null | shasum)
sudo rm -f "$BINS/roomler"; : >"$W/asked"
run "sudo sh install.sh $GO --token a-made-up-token"
stopped; says "         $FOLDER"; says "It belongs to root, probably from an earlier run with sudo."
says "has to make it $WHO's, with everything in it."; says "second tunnel client"
check "root's folder is in the way: stopped before the download, nothing changed"
run "sudo sh install.sh $GO"
is "exit code" "$RC" 0; is "the CLI" "$(owner "$BINS/roomler")" "0 755"
check "and without a token the CLI is still updated there"
sudo chown -R "$WHO" "$FOLDER"
run "sudo sh install.sh $GO --token a-made-up-token"
is "exit code" "$RC" 0; is "the config's owner and mode" "$(owner "$CFG")" "$UID_OF 600"
is "new entries of root's in the home" "$NEW_ROOTS" 0
is "the client's id" "$(sudo cat "$CFG.instance-id" 2>/dev/null | shasum)" "$KEPT"
check "and once an administrator made it the person's, it enrolls and keeps its id"

fresh
sudo chown root "$H/Library/Application Support"
run "sudo sh install.sh $GO --token a-made-up-token"
sudo chown "$WHO" "$H/Library/Application Support"
stopped; grep -Fxq "         $H/Library/Application Support" "$W/out" || WHY="$WHY"$'\n'"    it does not name the folder above"
check "no folder yet, and the one above it is root's: stopped, nothing changed"

fresh
mkdir -p "$W/nosudo"
printf '#!/bin/sh\ncase "$*" in *" -u "*) echo "sudo: no" >&2; exit 1 ;; esac\nexec /usr/bin/sudo "$@"\n' >"$W/nosudo/sudo"
chmod 755 "$W/nosudo/sudo"
run "sudo env PATH=$W/nosudo:/usr/bin:/bin:/usr/sbin:/sbin sh install.sh $GO --token a-made-up-token"
stopped
check "the check itself cannot run as the person: stopped, nothing changed"

fresh
as_person "mkdir -p \"$FOLDER\""; sudo sh -c 'umask 077; echo old >"$1"' sh "$CFG"
run "sudo sh install.sh $GO --token a-made-up-token"
is "exit code" "$RC" 0; is "the config's owner and mode" "$(owner "$CFG")" "$UID_OF 600"
is "new entries of root's in the home" "$NEW_ROOTS" 0
check "only the file is root's: the enrollment replaces it"

# Nobody at the console: at the login window the console is root's. Here a
# stand-in for `stat` says so, and hands every other question on.
mkdir -p "$W/console"
# shellcheck disable=SC2016 # expanded by the stand-in
printf '#!/bin/sh\n[ "$*" != "-f %%Su /dev/console" ] || { echo root; exit 0; }\nexec /usr/bin/stat "$@"\n' >"$W/console/stat"
chmod 755 "$W/console/stat"
NOBODY="env PATH=$W/console:/usr/bin:/bin:/usr/sbin:/sbin:/usr/local/bin"
for as in "under sudo" "without sudo"; do
    fresh
    who=sudo; [ "$as" = "under sudo" ] || who=
    run "$who $NOBODY sh install.sh $GO --token a-made-up-token"
    is "exit code" "$RC" 0; is "the config's owner and mode" "$(owner "$CFG")" "$UID_OF 600"
    is "new entries of root's in the home" "$NEW_ROOTS" 0; is "the server" "$(cat "$W/asked")" "enroll direct taken"
    check "nobody at the console, $as: the tunnel role goes on"
done
fresh
run "$NOBODY sh install.sh --role daemon --server $URL --name check --token a-made-up-token"
is "exit code" "$RC" 1; says "error: no GUI session is logged in (console user is 'root')."
is "the server's enrollments" "$(cat "$W/asked")" ""
is "changes in the home" "$(diff "$W/before" "$W/after" | grep -c '^[<>]')" 0
check "nobody at the console: the daemon role stops there, as before"

echo "entries of the home listed: $(wc -l <"$W/after" | tr -d ' '), not readable: $(sort -u "$W/unread" | wc -l | tr -d ' ')"
echo "$((TOTAL - FAILED)) of $TOTAL cases passed"
[ "$FAILED" = 0 ]
