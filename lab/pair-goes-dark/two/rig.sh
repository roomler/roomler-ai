#!/usr/bin/env bash
# rig.sh: ten pairs of devices on one server, each pair with a router of its own rules between its ends. See bars.txt.
# Every link, address, route and rule is made inside the namespace of a container, from the first one on. The addresses are those
# kept for documentation. No UDP relay is there, so a pair's relay is the server's /derp. (The wires and the front are those of #5578's rig.)
set -uo pipefail
HERE=$(cd "$(dirname "$0")" && pwd); O=$PWD/out; mkdir -p "$O"
RUN=${RUN:-3480}; HEAL=${HEAL:-1440}; W=5; D=20   # seconds from the first packets; ms one way: UDP, and the server's TCP
IMAGE=ghcr.io/roomler/roomler-ai:hosted-20270101-9dc0c7d; FRONT=nginx:1.28-alpine
PUB=198.51.100.1; SN=roomler.example.com; CFG=/etc/roomler/config.toml; B=http://localhost
# name, program at A, program at B, the path, N, the switch
WORLDS=("t1-old old old time 1 1" "t4-old old old time 4 1" "t1-off new new time 1 0" "t1-new new new time 1 1" "t4-new new new time 4 1"
  "k-old old old kind 0 1" "k-new new new kind 0 1" "h-new new new none 0 1" "t8-new new new time 8 1" "mix old new time 1 1")
say() { echo "[$(date -u +%H:%M:%S.%3N)] $*"; }
void() { say "VOID: $*"; echo "VOID $*" >> "$O/void.txt"; exit 1; }
pid_of() { docker inspect -f '{{.State.Pid}}' "$1"; }
ns() { local n; n=$(pid_of "$1"); shift; sudo nsenter -t "$n" -n "$@"; }
g() { docker exec "$1" bash -c "$2" </dev/null; }

middle() {
  local i
  for i in "$IMAGE" "$FRONT" mongo:7 redis:7; do docker pull -q "$i" >/dev/null & done; wait
  for i in "$IMAGE" "$FRONT" mongo:7 redis:7; do docker image inspect "$i" >/dev/null 2>&1 || docker pull -q "$i" >/dev/null || void "no image $i"; done
  say "server $(docker image inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$IMAGE")"
  for i in tun nf_tables sch_netem sch_prio cls_u32; do sudo modprobe $i 2>/dev/null; done
  sudo sysctl -qw fs.inotify.max_user_instances=8192 fs.inotify.max_user_watches=1048576  # twenty systemds on one machine
  modinfo sch_netem >/dev/null 2>&1 || { sudo apt-get install -y -qq "linux-modules-extra-$(uname -r)" >/dev/null 2>&1; sudo modprobe sch_netem || void "no netem in this kernel"; }
  docker build -q -t guest -f "$HERE/guest.Dockerfile" "$HERE" >/dev/null || { docker build -t guest -f "$HERE/guest.Dockerfile" "$HERE" 2>&1 | tail -20; void "no guest image"; }
  mkdir -p c; (cd c && openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 3 -subj "/CN=Lab authority" -keyout ca.key -out ca.pem -addext basicConstraints=critical,CA:TRUE -addext keyUsage=critical,keyCertSign,cRLSign &&
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$SN" -keyout server.key -out server.csr &&
    openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 3 -out server.pem -extfile <(printf 'subjectAltName=DNS:%s\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n' "$SN") && chmod 644 ./*.key) > cert.log 2>&1 || { tail -5 cert.log; void "no certificates"; }
  docker run -d --name core --network none --cap-add NET_ADMIN --sysctl net.ipv4.ip_forward=1 --entrypoint sleep guest infinity >/dev/null || void "no core"
  ns core sh -e -c "ip link set lo up; ip link add pub type dummy; ip addr add $PUB/32 dev pub; ip link set pub up" || void "no address in the middle"
  # "dark": the A whose UDP to its B is dropped, all of it. "data": only its data packets, whose first byte is 4
  docker exec -i core nft -f - <<'NFT' || void "no rules in the router"
table ip lab {
  set dark { type ipv4_addr; }
  set data { type ipv4_addr; }
  counter c_dark { packets 0 bytes 0 }
  counter c_data { packets 0 bytes 0 }
  chain forward { type filter hook forward priority 0; policy accept;
    ip protocol udp ip saddr @dark counter name c_dark drop
    ip protocol udp ip daddr @dark counter name c_dark drop
    ip protocol udp ip saddr @data @th,64,8 4 counter name c_data drop
    ip protocol udp ip daddr @data @th,64,8 4 counter name c_data drop
  }
}
NFT
  docker run -d --name mongo --network container:core mongo:7 --bind_ip localhost --wiredTigerCacheSizeGB 0.5 >/dev/null
  docker run -d --name redis --network container:core redis:7 >/dev/null
  docker run -d --name server --network container:core -e ROOMLER__APP__POD_ID=server -e ROOMLER__APP__ENVIRONMENT=production -e ROOMLER__APP__FRONTEND_URL=https://$SN -e ROOMLER__OAUTH__BASE_URL=https://$SN \
    -e ROOMLER__APP__RATE_LIMIT_PER_SEC=200 -e ROOMLER__APP__RATE_LIMIT_BURST=4000 -e ROOMLER__JWT__SECRET="$(openssl rand -hex 32)" -e ROOMLER__AUTH__AUTO_VERIFY=true \
    -e ROOMLER__DATABASE__URL=mongodb://localhost:27017 -e ROOMLER__DATABASE__NAME=roomler -e ROOMLER__REDIS__URL=redis://localhost:6379 \
    -e ROOMLER__MEDIASOUP__ANNOUNCED_IP=$PUB -e ROOMLER__MEDIASOUP__RTC_MIN_PORT=40000 -e ROOMLER__MEDIASOUP__RTC_MAX_PORT=40031 -e ROOMLER__MEDIASOUP__NUM_WORKERS=1 \
    -e RUST_LOG=info,roomler_ai_mod_network=debug "$IMAGE" >/dev/null || void "no server"
  for _ in $(seq 1 90); do ns core curl -fsS -m 2 $B/health >/dev/null 2>&1 && break; sleep 1; done
  sed "s/FRONT/$PUB/" "$HERE/front.conf" > front.conf
  docker run -d --name front --network container:core -v "$PWD/c:/c:ro" -v "$PWD/front.conf:/etc/nginx/nginx.conf:ro" "$FRONT" >/dev/null; sleep 2
  ns core curl -fsS -m 5 --cacert c/ca.pem --resolve $SN:443:$PUB https://$SN/health >/dev/null || { docker logs server 2>&1 | tail -15; docker logs front 2>&1 | tail -5; void "the server is not healthy behind its TLS front"; }
  docker cp -q "$HERE/way.py" core:/way.py; mkdir -p "$O/way"
}
# wire <guest> <its address> <the middle's>: what the middle sends comes late as on a real line, the server's TCP by D ms, UDP by W ms
wire() {
  ns core ip link add "l-$1" type veth peer name wan0 netns "$(pid_of "$1")" || void "no wire to $1"
  ns core sh -e -c "ip addr add $3/30 dev l-$1; ip link set l-$1 up
    tc qdisc add dev l-$1 root handle 1: prio bands 3 priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0
    tc qdisc add dev l-$1 parent 1:2 handle 20: netem delay ${W}ms limit 20000
    tc qdisc add dev l-$1 parent 1:3 handle 30: netem delay ${D}ms limit 20000
    tc filter add dev l-$1 parent 1: protocol ip prio 1 u32 match ip protocol 6 0xff match ip sport 443 0xffff flowid 1:3
    tc filter add dev l-$1 parent 1: protocol ip prio 3 u32 match ip protocol 17 0xff flowid 1:2" || void "no wire to $1"
  ns "$1" sh -e -c "ip link set lo up; ip addr add $2/30 dev wan0; ip link set wan0 up; ip route add default via $3" || void "no wire to $1"
}
api() { ns core curl -sS -m 20 -H 'content-type: application/json' ${TOK:+-H "authorization: Bearer $TOK"} "$@"; }
runs() { g "$1" 'sha256sum < /proc/$(systemctl show -p MainPID --value roomlerd)/exe | cut -c1-64' | tr -d '\r\n'; }
# world <number> <name> <program A> <program B> <path> <N> <switch>: made, started and watched to the end. In a shell of its own
world() {
  local k=$1 w=$2 x h ip E TOK= TID MAIL PW P; shift 2; P=([0]=$1 [1]=$2); local path=$3 n=$4 sw=$5 i=0
  local a=203.0.113.$((4*k+2)) ga=203.0.113.$((4*k+1)) b=192.0.2.$((4*k+2)) gb=192.0.2.$((4*k+1)); mkdir -p "$O/$w"
  for x in a b; do docker run -d --name "$w-$x" --hostname "$w-$x" --network none --privileged --cgroupns=private --tmpfs /run --tmpfs /run/lock guest >/dev/null || void "no $w-$x"; done; sleep 6
  wire "$w-a" $a $ga; wire "$w-b" $b $gb
  docker exec -d core python3 -I /way.py "l-$w-a" $a "l-$w-b" $b $path $n "/way-$w.txt"
  PW=$(openssl rand -hex 12)Aa1; MAIL="u$(openssl rand -hex 4)@example.com"
  api $B/api/auth/register -d "{\"email\":\"$MAIL\",\"username\":\"lab$k\",\"display_name\":\"Lab\",\"password\":\"$PW\",\"tenant_name\":\"Lab $k\",\"tenant_slug\":\"lab$k\"}" -o /dev/null
  TOK=$(api $B/api/auth/login -d "{\"email\":\"$MAIL\",\"password\":\"$PW\"}" | jq -r .access_token); [ -n "$TOK" ] && [ "$TOK" != null ] || void "$w: no login"
  TID=$(api $B/api/tenant | jq -r '(if type=="array" then . else .items end)[0].id'); [ -n "$TID" ] && [ "$TID" != null ] || void "$w: no organization"
  for x in a b; do h=$w-$x
    docker cp -q c/ca.pem $h:/usr/local/share/ca-certificates/lab.crt; g $h "echo '$PUB $SN' >> /etc/hosts; update-ca-certificates >/dev/null 2>&1; curl -fsS -m 8 https://$SN/health >/dev/null" || void "$h does not reach the server"
    E=$(api -X POST $B/api/tenant/$TID/agent/enroll-token -d '{}' | jq -r .enrollment_token)
    g $h "install -m 755 /root/roomlerd-${P[$i]} /usr/bin/roomlerd; roomlerd --config $CFG enroll --server https://$SN --token '$E' --name $h" > "$O/$w/enroll-$x.txt" 2>&1 || void "$h did not enrol"
    g $h "for k in overlay_enabled auto_update; do sed -i \"/^\$k *=/d\" $CFG; done; sed -i '1i overlay_enabled = true\nauto_update = false' $CFG; mkdir -p /etc/systemd/system/roomlerd.service.d
      printf '[Service]\nEnvironment=ROOMLERD_AUTO_UPDATE=0\nEnvironment=ROOMLERD_OVERLAY_DATA_PROOF=$sw\nEnvironment=RUST_LOG=info\nLogRateLimitIntervalSec=0\n' > /etc/systemd/system/roomlerd.service.d/lab.conf; systemctl daemon-reload"
    i=$((i+1)); done
  for x in a b; do g $w-$x "systemctl enable --now roomlerd >/dev/null 2>&1" & done; wait
  declare -A IP
  for x in a b; do for _ in $(seq 1 240); do ip=$(g $w-$x 'roomler status --json 2>/dev/null | jq -r ".overlay_ip // empty"'); [ -z "$ip" ] || break; sleep 0.5; done; [ -n "$ip" ] || void "$w-$x is not on the mesh"; IP[$x]=${ip%%/*}; done
  i=0; for x in a b; do [ "$(runs $w-$x)" = "$(sha256sum < ${P[$i]}.bin | cut -c1-64)" ] || void "$w-$x runs another program"; i=$((i+1)); g $w-$x 'systemctl show -p MainPID --value roomlerd' > "$O/$w/pid-$x.txt"; done
  docker exec -d $w-a python3 -I /root/flow.py ${IP[b]} $RUN /root; docker exec -d $w-b python3 -I /root/flow.py ${IP[a]} $RUN /root
  say "$w: both ends on the mesh, A $1 and B $2, $path $n"
  [ $path != time ] || { sleep $HEAL; docker exec core touch "/way-$w.txt.heal"; say "$w: the router drops nothing more"; sleep $((RUN - HEAL)); exit 0; }
  sleep $RUN
}
save() {
  local w x
  for w in "${WORLDS[@]}"; do w=${w%% *}; docker cp -q "core:/way-$w.txt" "$O/$w/way.txt" 2>/dev/null
    for x in a b; do docker cp -q "$w-$x:/root/sent.txt" "$O/$w/sent-$x.txt"; docker cp -q "$w-$x:/root/got.txt" "$O/$w/got-$x.txt"
      [ "$(g $w-$x 'systemctl show -p MainPID --value roomlerd')" = "$(cat "$O/$w/pid-$x.txt")" ] || echo "VOID $w: $x started again" >> "$O/void.txt"
      g $w-$x 'journalctl -u roomlerd -o short-unix --no-pager' | sed 's/\x1b\[[0-9;]*m//g' > "$O/$w/daemon-$x.log"; done; done 2>/dev/null
  docker logs server 2>&1 | tail -20000 > "$O/server.log"; docker exec core nft list ruleset > "$O/router.txt"
  [ "$(docker inspect -f '{{.RestartCount}} {{.State.Running}}' server)" = "0 true" ] || echo "VOID the server started again" >> "$O/void.txt"
}
cat "$HERE/bars.txt"; [ -s old.bin ] && [ -s new.bin ] || void "no programs"; cmp -s old.bin new.bin && void "old and new are one program"
echo "programs: old $(sha256sum < old.bin | cut -c1-16), new $(sha256sum < new.bin | cut -c1-16); $(nproc) processors"
middle; say "the middle stands"
trap save EXIT
k=0; for w in "${WORLDS[@]}"; do world $k $w & k=$((k+1)); sleep 3; done; wait
free -m | head -2; uptime
