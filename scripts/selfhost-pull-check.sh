#!/usr/bin/env bash
# #2034 — the documented self-host path, as a stranger runs it, on this machine's
# own architecture: no registry login, an empty image cache, `pull` then `up -d`.
#
# `scripts/selfhost-smoke.sh` proves the same document through a source build,
# which takes 20 minutes and pulls none of the published images. This one takes
# about two, and it fails when an image the compose file names can no longer be
# pulled, the failure nothing noticed on #2034 because no lane pulled it. Then two
# real browsers make a call, directly and over the relay (#3287), because "the
# containers are up" says nothing about media on this architecture.
#
#   bash scripts/selfhost-pull-check.sh
#
# Run it on a throwaway machine: it finishes with `down -v`.
set -uo pipefail

FILE=docker-compose.selfhost.yml
ENVF=.env.selfhost.check
FAIL=0

say() { echo "[$(date -u +%H:%M:%SZ)] $*"; }
bad() {
  echo "::error::$*"
  FAIL=1
}

# The ports the compose file publishes that lie where Linux takes an outgoing
# connection's port from (32768-60999): the media ports and the relay's.
MEDIA=40000-40031
RELAY=49152-49252
SUDO=""
[ "$(id -u)" = 0 ] || SUDO=sudo
CROWD=()
trap '[ ${#CROWD[@]} = 0 ] || kill "${CROWD[@]}" 2>/dev/null' EXIT

# The document's lines for a host whose connections could take one of them ("Ports a
# connection of the host can take"). First, because a connection that already has one
# keeps it.
RESERVED=/proc/sys/net/ipv4/ip_local_reserved_ports
SYSCTL_FILE=/etc/sysctl.d/90-roomler.conf
say "reserved ports before this run: '$(cat "$RESERVED")'"
echo "net.ipv4.ip_local_reserved_ports = $MEDIA,$RELAY" | $SUDO tee "$SYSCTL_FILE" >/dev/null
$SUDO sysctl -p "$SYSCTL_FILE" || bad "the published ports could not be reserved"

# holders: every socket of this machine that sits on one of those ports.
holders() {
  $SUDO ss -Htuanp "( sport >= :${MEDIA%-*} and sport <= :${MEDIA#*-} ) or ( sport >= :${RELAY%-*} and sport <= :${RELAY#*-} )"
}

# crowd <tcp|udp> <first> <last>: 30 outgoing connections, held until the end, that
# took their ports from first-last. A busy host's connections land on a published port by
# chance; 30 out of 64 ports, half of them published, do every time, unless the
# reservation keeps them off.
crowd() {
  local was out ports hit p
  was="$(cat /proc/sys/net/ipv4/ip_local_port_range)"
  out="$(mktemp)"
  $SUDO sysctl -qw "net.ipv4.ip_local_port_range=$2 $3"
  python3 -c '
import socket, sys, time
kind = socket.SOCK_STREAM if sys.argv[1] == "tcp" else socket.SOCK_DGRAM
far = socket.socket(socket.AF_INET, kind)
far.bind(("127.0.0.1", 20999))
if sys.argv[1] == "tcp":
    far.listen(64)
near = []
for _ in range(30):
    s = socket.socket(socket.AF_INET, kind)
    s.connect(("127.0.0.1", 20999))
    near.append(s)
print(*sorted(s.getsockname()[1] for s in near), flush=True)
time.sleep(3600)' "$1" > "$out" &
  CROWD+=($!)
  for _ in $(seq 1 50); do
    [ -s "$out" ] && break
    sleep 0.2
  done
  $SUDO sysctl -qw "net.ipv4.ip_local_port_range=$was"
  ports="$(cat "$out")"
  rm -f "$out"
  [ -n "$ports" ] || { bad "the $1 connections that make this host a busy one did not open"; return; }
  hit=""
  for p in $ports; do
    { [ "$p" -ge "${MEDIA%-*}" ] && [ "$p" -le "${MEDIA#*-}" ]; } ||
      { [ "$p" -ge "${RELAY%-*}" ] && [ "$p" -le "${RELAY#*-}" ]; } || continue
    hit+=" $p"
  done
  if [ -n "$hit" ]; then
    bad "outgoing $1 connections took ports the compose file publishes:$hit"
  else
    say "30 outgoing $1 connections, none on a published port: $ports"
  fi
}

# ── every image is pinned ────────────────────────────────────────────────────
# A digest, in both compose files. The one exception is the Roomler image, whose
# default is a tag we publish ourselves: a digest there breaks `up -d --build`,
# which cannot tag a build with one, and the source build is the AGPL promise. It
# still has to be an exact tag, or `git pull` stops being what moves it.
for f in docker-compose.selfhost.yml docker-compose.yml; do
  while IFS= read -r ref; do
    case "$ref" in
      '${ROOMLER_IMAGE:-'*':v'[0-9]*'}') ;;
      '${ROOMLER_IMAGE:-'*) bad "$f defaults the Roomler image to '$ref', not an exact v* tag" ;;
      *@sha256:*) ;;
      *) bad "$f names '$ref' with no digest: the next upstream push reaches every fresh install" ;;
    esac
  done < <(grep -E '^[[:space:]]*image:' "$f" | sed -E 's/^[[:space:]]*image:[[:space:]]*//; s/[[:space:]]+$//; s/\r$//')
done
[ "$FAIL" = 0 ] && say "every image in both compose files is pinned"

# The volumes that were here before this run: what `down -v` leaves beyond them
# is the stack's (#3405).
VOLS_BEFORE="$(mktemp)"
docker volume ls -q | sort > "$VOLS_BEFORE"

# ── a stranger's machine: no login, nothing cached ───────────────────────────
DOCKER_CONFIG="$(mktemp -d)"
export DOCKER_CONFIG
echo '{}' > "$DOCKER_CONFIG/config.json"
docker image prune -af >/dev/null 2>&1 || true
say "docker $(docker version --format '{{.Server.Version}}'), $(docker compose version --short), $(uname -m)"

# ── the document's cp + fill ─────────────────────────────────────────────────
cp .env.selfhost.example "$ENVF"
sed -i "s|^ROOMLER_JWT_SECRET=.*|ROOMLER_JWT_SECRET=$(openssl rand -hex 32)|" "$ENVF"
sed -i "s|^ROOMLER_TURN_SECRET=.*|ROOMLER_TURN_SECRET=$(openssl rand -hex 32)|" "$ENVF"
sed -i "s|^MONGO_ROOT_PASSWORD=.*|MONGO_ROOT_PASSWORD=$(openssl rand -hex 24)|" "$ENVF"
sed -i "s|^MINIO_ROOT_PASSWORD=.*|MINIO_ROOT_PASSWORD=$(openssl rand -hex 24)|" "$ENVF"
DC=(docker compose -f "$FILE" --env-file "$ENVF")

# ── one line gives more people in calls ─────────────────────────────────────
# ROOMLER_MEDIA_MAX_PORT has to move three things together (#3399): the ports over UDP, the
# ports over TCP, and the range the server hands out. A port only one side knows is a
# participant without media.
WIDE="$(ROOMLER_MEDIA_MAX_PORT=40127 "${DC[@]}" config 2>&1)"
for p in 40000 40127; do
  [ "$(grep -c "published: \"$p\"" <<< "$WIDE")" = 2 ] || bad "ROOMLER_MEDIA_MAX_PORT=40127 does not publish $p over UDP and TCP"
done
grep -q 'ROOMLER__MEDIASOUP__RTC_MAX_PORT: "40127"' <<< "$WIDE" || bad "ROOMLER_MEDIA_MAX_PORT=40127 does not reach the server"

# ── the document's pull + up ─────────────────────────────────────────────────
T0=$(date +%s)
if ! bash scripts/three-tries.sh "${DC[@]}" pull --quiet; then
  bad "docker compose pull failed: an image the compose file names cannot be pulled anonymously"
  exit 1
fi
say "pull took $(($(date +%s) - T0)) s"
crowd tcp 40000 40063
crowd udp 49221 49284
if ! "${DC[@]}" up -d; then
  bad "docker compose up -d failed"
  echo "who holds a published port:"
  holders
  "${DC[@]}" ps -a
  "${DC[@]}" logs --tail 40
  exit 1
fi

healthy=""
for _ in $(seq 1 90); do
  if curl -fsS -m 3 -o /dev/null http://localhost:8080/health 2>/dev/null; then
    healthy=1
    break
  fi
  sleep 2
done
if [ -n "$healthy" ]; then
  say "/health answered $(($(date +%s) - T0)) s after the first command: $(curl -fsS -m 3 http://localhost:8080/health)"
else
  bad "/health never answered within 3 min"
fi
code="$(curl -s -o /dev/null -w '%{http_code}' -m 5 http://localhost:8080/)"
[ "$code" = 200 ] || bad "GET / answered $code: the web app is not being served"

# ── ROOMLER_RELAY reaches both services, and only a line of its own turns it off ─
for want in on off; do
  [ "$want" = on ] && cfg="$("${DC[@]}" config)" || cfg="$(ROOMLER_RELAY=off "${DC[@]}" config)"
  [ "$(grep -cE "COTURN_RELAY: \"?$want\"?$" <<< "$cfg")" = 2 ] || bad "ROOMLER_RELAY=$want does not reach coturn and roomler"
done

# ── every service is what it should be, after a crash loop has had time to show ──
sleep 30
say "services:"
"${DC[@]}" ps -a --format '  {{.Service}}  {{.State}}  {{.Status}}'
for svc in $("${DC[@]}" config --services); do
  [ "$svc" = minio-init ] && continue
  cid="$("${DC[@]}" ps -a -q "$svc")"
  state="$(docker inspect "$cid" --format '{{.State.Status}}')"
  restarts="$(docker inspect "$cid" --format '{{.RestartCount}}')"
  # coturn's service lays the relay's files down and ends; the relay is in the server's container.
  [ "$svc" = coturn ] && [ "$(docker inspect "$cid" --format '{{.State.Status}} {{.State.ExitCode}}')" = "exited 0" ] && state=running
  [ "$state" = running ] || bad "$svc is '$state' (restarts: $restarts): $(docker logs --tail 3 "$cid" 2>&1 | tr '\n' ' ')"
  [ "$restarts" = 0 ] || bad "$svc has restarted $restarts times: $(docker logs --tail 3 "$cid" 2>&1 | tr '\n' ' ')"
  # A path the image declares a VOLUME and the file does not name gets an anonymous
  # volume, and a later recreation can strand it where `down -v` never looks (#3405).
  ANON="$(docker volume ls -q --filter label=com.docker.volume.anonymous)"
  while read -r name path; do
    [ -n "$name" ] || continue
    grep -qx "$name" <<< "$ANON" || continue
    bad "$svc keeps $path on an anonymous volume: name one for it in $FILE"
  done < <(docker inspect "$cid" --format '{{range .Mounts}}{{if eq .Type "volume"}}{{.Name}} {{.Destination}}{{"\n"}}{{end}}{{end}}')
done
init="$("${DC[@]}" ps -a -q minio-init)"
[ "$(docker inspect "$init" --format '{{.State.ExitCode}}')" = 0 ] || bad "minio-init failed, so uploads have no bucket"

# ── a call, then a call over the relay ───────────────────────────────────────
# The browser runs on this machine, in the Playwright image pinned to the repo's
# runner, on the host network: the only way http://localhost:8080 is both the
# server's Origin and a secure context, and the address the SFU announces.
PW_VER="$(sed -nE 's/.*"@playwright\/test": "([0-9.]+)".*/\1/p' ui/package.json)"
PW_DIR="$(mktemp -d)"
cp -r ui/e2e ui/playwright.config.ts "$PW_DIR/"
printf '{"name":"selfhost-e2e","private":true,"devDependencies":{"@playwright/test":"%s"}}\n' "$PW_VER" > "$PW_DIR/package.json"
OVR=.selfhost-check.override.yml

# server_settings [environment line]: the server on the given settings. The rate
# limits are the profile matrix's one deviation: a Playwright run is one IP doing a
# whole team's work. It is a plain `up -d`, which is also what a release does: the
# server's container is replaced, with coturn inside it.
server_settings() {
  local out
  {
    printf 'services:\n  roomler:\n    environment:\n'
    printf '      ROOMLER__APP__RATE_LIMIT_PER_SEC: "200"\n      ROOMLER__APP__RATE_LIMIT_BURST: "5000"\n'
    printf '      ROOMLER__APP__AUTH_RATE_LIMIT_PER_MIN: "600"\n      ROOMLER__APP__AUTH_RATE_LIMIT_BURST: "600"\n'
    [ -n "${1:-}" ] && printf '      %s\n' "$1"
  } > "$OVR"
  if ! out="$("${DC[@]}" -f "$OVR" up -d 2>&1)"; then
    echo "$out" | tail -8
    return 1
  fi
  for _ in $(seq 1 60); do
    curl -fsS -m 3 -o /dev/null http://localhost:8080/health 2>/dev/null && return 0
    sleep 2
  done
  return 1
}

# browser_spec <spec> [docker run arguments]
browser_spec() {
  local spec="$1"
  shift
  docker run --rm --network host -v "$PW_DIR:/work" -w /work -e CI=1 \
    -e E2E_BASE_URL=http://localhost:8080 -e E2E_API_URL=http://localhost:8080 "$@" \
    "$PW_IMAGE" bash -lc \
    "npm i --no-audit --no-fund >/tmp/npm.log 2>&1 || { tail -20 /tmp/npm.log; exit 1; }
     npx playwright test $spec --reporter=line --retries=0"
}

PW_IMAGE="mcr.microsoft.com/playwright:v${PW_VER}-jammy"
bash scripts/three-tries.sh docker pull -q "$PW_IMAGE" || bad "the browser image cannot be pulled"

say "a two-party call on the direct path"
server_settings || bad "the server did not come back with the browser rate limits"
browser_spec e2e/selfhost-collab.spec.ts || bad "the direct-path call failed on $(uname -m)"

say "a two-party call with the relay forced"
server_settings 'ROOMLER__TURN__FORCE_RELAY: "true"' || bad "the server did not come back with the relay forced"
# A stopped relay reaches the browser as peers stuck at `new`, which names nothing.
"${DC[@]}" exec -T roomler bash -c 'cat /proc/[0-9]*/comm 2>/dev/null | grep -qx turnserver' || bad "coturn does not run after the server was recreated, so no call can reach the relay"
if ! browser_spec e2e/selfhost-turn-relay.spec.ts -e E2E_EXPECT_TURN_RELAY=1; then
  bad "the call over the relay failed on $(uname -m)"
  "${DC[@]}" ps -a --format '  {{.Service}}  {{.State}}  {{.Status}}'
fi
"${DC[@]}" logs --no-log-prefix roomler 2>&1 | grep -a '^coturn |' | grep -E 'denied|403' | tail -8

if [ "$FAIL" != 0 ] && [ -d "$PW_DIR/test-results" ]; then
  mkdir -p selfhost-artifacts && cp -r "$PW_DIR/test-results" selfhost-artifacts/ 2>/dev/null
fi

"${DC[@]}" -f "$OVR" down -v >/dev/null 2>&1
# The server was recreated twice above, as every release does.
for v in $(docker volume ls -q | sort | comm -13 "$VOLS_BEFORE" -); do
  bad "down -v left a volume this run created: $v $(docker volume inspect "$v" --format '{{json .Labels}} {{.CreatedAt}}')"
done
rm -f "$ENVF" "$OVR"

# ── the reservation at boot, and the document's way back from it ─────────────
$SUDO sysctl -qw net.ipv4.ip_local_reserved_ports=
$SUDO systemctl restart systemd-sysctl # what reads the file at boot
[ "$(cat "$RESERVED")" = "$MEDIA,$RELAY" ] || bad "$SYSCTL_FILE does not bring the reservation back: '$(cat "$RESERVED")'"
$SUDO rm -f "$SYSCTL_FILE"
$SUDO sysctl -qw net.ipv4.ip_local_reserved_ports=
[ -z "$(cat "$RESERVED")" ] || bad "the document's way back leaves ports reserved: '$(cat "$RESERVED")'"

[ "$FAIL" = 0 ] && say "the documented path works on $(uname -m)"
exit "$FAIL"
