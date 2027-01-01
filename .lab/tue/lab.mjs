// lab.mjs: two server processes, one database, one Redis, ten devices with the published daemon, and the database away for a while.
// SIDE=with|today (the server), AWAY=seconds, ROUNDS. FAULT: stop = the database's process ends and starts again; service = the same as a pod's restart does it: another
// address, and the name leads to nothing until the new process is ready; pause = it stands still; primary = one of three is killed and another one takes over.
import { execFileSync, spawn as spawn0 } from 'node:child_process'
import fs from 'node:fs'
const { SIDE, FAULT } = process.env, AWAY = +process.env.AWAY, ROUNDS = +process.env.ROUNDS, FROM = process.env.FROM, TO = process.env.TO || FROM, MIX = +(process.env.MIX || 60), ROLL = FAULT === 'roll', MIXED = FAULT === 'mix', AFTER = +(process.env.AFTER || 240)
const LAB = process.env.LAB || '/tmp/lab', OUT = process.env.OUT || '/tmp/out', CFG = '/etc/roomler/config.toml', sleep = (ms) => new Promise((r) => setTimeout(r, ms / (process.env.SCALE || 1)))
const FAKE = process.env.FAKE, cmd = (c, a) => (FAKE ? [process.execPath, [FAKE, c, ...a]] : [c, a]) // FAKE: to try this script where there is no Docker
const events = []
const say = (...a) => console.log(`[${new Date().toISOString().slice(11, 23)}]`, ...a)
const mark = (ev, o = {}) => { const e = { t: Date.now(), ev, ...o }; events.push(e); fs.writeFileSync(`${OUT}/events.json`, JSON.stringify(events, null, 1)); say(ev, JSON.stringify(o)); return e.t }
for (const e of ['uncaughtException', 'unhandledRejection']) process.on(e, (x) => { console.log('ERROR', x?.stack || x); for (const p of ['pod1', 'pod2']) { console.log('--- ' + p); try { console.log(execFileSync('sh', ['-c', `docker logs --tail 40 ${p} 2>&1`], { encoding: 'utf8' }).replace(/\x1b\[[0-9;]*m/g, '').replace(/eyJ\S+/g, '<cut>')) } catch {} } try { mark('VOID', { why: 'the script ended early' }); save() } catch {} process.exit(3) })
const stop = (why) => { mark('VOID', { why }); try { save() } catch (e) { say('no logs: ' + e.message) } process.exit(3) }
const spawn = (c, a, o = {}) => spawn0(...cmd(c, a), { stdio: 'ignore', ...o })
const sh = (c, a, o = {}) => execFileSync(...cmd(c, a), { encoding: 'utf8', timeout: 90000, maxBuffer: 1 << 28, stdio: ['ignore', 'pipe', 'pipe'], ...o }).trim()
const tr = (c, a, o) => { try { return sh(c, a, o) } catch (e) { return 'ERR ' + String(e.stderr || e.message).slice(0, 400) } }
const d = (...a) => sh('docker', a), dx = (c, ...a) => tr('docker', ['exec', c, ...a]), addr = (c) => d('inspect', '-f', '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}', c)
const RS = FAULT === 'primary', DBH = RS ? ['mongo1', 'mongo2', 'mongo3'] : ['mongo'], URL = `mongodb://${DBH.map((h) => h + ':27017').join(',')}/` + (RS ? '?replicaSet=rs0' : ''), LONG = URL + (RS ? '&' : '?')
// Which device is on which server, in which network, and what happens to it in a round. All devices of network one are on pod1 and all of network two on pod2,
// as a front that sends each network to one server has it; network three is spread over both.
const DEV = { a1: ['pod1', 'one', 'left alone'], a2: ['pod1', 'one', 'join under way'], a3: ['pod1', 'one', 'daemon restarted'], b1: ['pod1', 'one', 'left alone'], b2: ['pod1', 'one', 'join under way'], b3: ['pod1', 'one', 'daemon restarted'],
  c1: ['pod2', 'two', 'left alone'], c2: ['pod2', 'two', 'left alone'], d1: ['pod2', 'two', 'left alone'], d2: ['pod2', 'two', 'left alone'],
  e1: ['pod1', 'three', 'left alone'], e2: ['pod1', 'three', 'join under way'], f1: ['pod2', 'three', 'left alone'], f2: ['pod2', 'three', 'daemon restarted'] }
if (ROLL || MIXED) for (const x in DEV) DEV[x][2] = 'left alone'
// A device that joins for the first time in each round; in a roll one through each server, in the time in which the two differ.
const FIRST = Array.from({ length: ROLL ? 2 * ROUNDS : MIXED ? 0 : ROUNDS }, (_, i) => 'n' + (i + 1)); FIRST.forEach((n, i) => (DEV[n] = ROLL ? [i % 2 ? 'pod2' : 'pod1', 'three', 'first join'] : ['pod1', 'one', 'first join']))
const SCREEN = ['a1', 'c1'], FLOW = [['a1', 'b1'], ['c1', 'd1'], ['e1', 'f1']]
const all = Object.keys(DEV), running = new Set()
fs.mkdirSync(OUT, { recursive: true }); fs.mkdirSync(LAB, { recursive: true }); fs.writeFileSync(`${OUT}/plan.json`, JSON.stringify({ SIDE, FAULT, AWAY, ROUNDS, AFTER, FROM, TO, MIX, SCREEN, FLOW, DEV }))
console.log(fs.readFileSync('.lab/tue/bars.txt', 'utf8'))
say(`row=${SIDE} fault=${FAULT} away=${AWAY}s rounds=${ROUNDS} from=${FROM} to=${TO}`)

// ---- the servers
d('network', 'create', 'lab')
const DBSIZE = ['--cpus', '0.5', '--memory', '2g']; let db = FAULT === 'service' ? 'mongo-0' : 'mongo'; const DBC = RS ? [...DBH] : [db]
if (FAULT === 'service') d('run', '-d', '--name', db, ...DBSIZE, '--network', 'lab', '--network-alias', 'mongo', '-v', 'dbdata:/data/db', 'mongo:7')
else for (const h of DBH) d('run', '-d', '--name', h, ...(RS ? [] : DBSIZE), '--hostname', h, '--network', 'lab', 'mongo:7', ...(RS ? ['--replSet', 'rs0', '--bind_ip_all'] : []))
d('run', '-d', '--name', 'redis', '--network', 'lab', 'redis:7'); d('run', '-d', '--name', 'mq', '--network', 'lab', '-v', `${LAB}:/lab`, 'mongo:7', 'sleep', 'infinity')
const mq = (js, u = URL) => tr('docker', ['exec', 'mq', 'mongosh', '--quiet', u, '--eval', js])
for (let i = 0; ; i++) { if (dx('mq', 'mongosh', '--quiet', `mongodb://${DBH[0]}:27017/`, '--eval', 'db.adminCommand({ping:1}).ok') === '1') break; if (i > 40) stop('the database does not start'); await sleep(1000) }
if (RS) {
  for (let i = 0; ; i++) { const s = mq(`rs.initiate({_id:'rs0',members:[${DBH.map((h, k) => `{_id:${k},host:'${h}:27017'}`)}]}).ok`, 'mongodb://mongo1:27017/?directConnection=true'); if (s === '1' || /already initialized/.test(s)) break; if (i > 20) stop('no replica set: ' + s); await sleep(1500) }
  for (let i = 0; ; i++) { if (mq('db.hello().isWritablePrimary') === 'true') break; if (i > 40) stop('no primary'); await sleep(1000) }
}
d('run', '-d', '--name', 'tap', '--network', 'lab', '-v', `${LAB}:/lab`, '-v', `${process.cwd()}/.lab/tue/tap.mjs:/tap.mjs:ro`, '-e', `DBS=${DBH}`, '-e', 'BUS=redis', 'node:22-alpine', 'node', '/tap.mjs', 'run')
const PORT = { pod1: 8081, pod2: 8082 }, JWT = tr('openssl', ['rand', '-hex', '32'])
let ADMINS = ''; const serve = (p, image) => d('run', '-d', '--name', p, '--hostname', p, '--cpus', '2', '--memory', '2g', '--network', 'lab', '-p', `${PORT[p]}:80`, ...Object.entries({
  ROOMLER__APP__POD_ID: p, ROOMLER__APP__ENVIRONMENT: 'production', ROOMLER__APP__FRONTEND_URL: `http://localhost:${PORT[p]}`, ROOMLER__OAUTH__BASE_URL: `http://localhost:${PORT[p]}`, ROOMLER__JWT__SECRET: JWT,
  ROOMLER__DATABASE__URL: URL, ROOMLER__DATABASE__NAME: 'roomler', ROOMLER__REDIS__URL: 'redis://redis:6379', ROOMLER__MEDIASOUP__RTC_MIN_PORT: 40000, ROOMLER__MEDIASOUP__RTC_MAX_PORT: 40099, ROOMLER__MEDIASOUP__NUM_WORKERS: 1,
  ROOMLER__APP__RATE_LIMIT_PER_SEC: 500, ROOMLER__APP__RATE_LIMIT_BURST: 2000, ROOMLER__AUTH__AUTO_VERIFY: true, ROOMLER__STATS__ENABLED: true, ROOMLER__OVERLAY__BLOCKS_ENABLED: true, ROOMLER__RC__CONTROL_WS_HANDOVER: 'act', ROOMLER__WS__SOCKET_BUDGET: 'act',
  ROOMLER__WS__SOCKET_BUDGET_PERSON: 12, ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT: 8, ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_SECS: 30, ROOMLER__WS__SOCKET_BUDGET_RELAY: 4, ROOMLER__WS__SOCKET_BUDGET_RELAY_WAIT_SECS: 30,
  ROOMLER__RC__SESSION_RESUME_SECS: 60, ROOMLER__RC__SESSION_SLOTS: true, ROOMLER__RC__EPHEMERAL_REAPER_ENABLED: true, ROOMLER__RC__UPDATE_REQUEST: true, ROOMLER__RC__GUI_WORKER_READ: true,
  ROOMLER__RELAY_ALLOWANCE__ENABLED: true, ROOMLER__RELAY_ALLOWANCE__TURN_ATTRIBUTION: true, ROOMLER__RELAY_ALLOWANCE__COUNT_TURN: true, ROOMLER__RELAY_ALLOWANCE__TURN: true,
  ROOMLER__JWT__ACCESS_TOKEN_TTL_SECS: 604800, ROOMLER__JWT__REFRESH_TOKEN_TTL_SECS: 2592000, ...(ADMINS ? { ROOMLER__STATS__PLATFORM_ADMINS: ADMINS } : {}),
  RUST_LOG: 'info,roomler_ai_mod_network=debug' }).flatMap(([k, v]) => ['-e', `${k}=${v}`]), image)
const POD = {}, program = (p) => dx(p, 'sha256sum', '/usr/local/bin/roomler-ai-api').slice(0, 16), ready = async (p, path = '/health') => { POD[p] = addr(p); for (let i = 0; ; i++) { let r; try { const h = await fetch(`http://${POD[p]}${path}`, { signal: AbortSignal.timeout(2000) }); if (h.ok) r = await h.text() } catch {} if (r) { say(p, r.slice(0, 200)); break } if (i > 240) { console.log(d('logs', '--tail', '30', p)); stop(p + ' is not healthy') } await sleep(500) } }
const podlog = (p) => { try { fs.appendFileSync(`${OUT}/${p}.log`, execFileSync('sh', ['-c', `docker logs ${p} 2>&1`], { encoding: 'utf8', maxBuffer: 1 << 29 }).replace(/\x1b\[[0-9;]*m/g, '')) } catch (e) { fs.appendFileSync(`${OUT}/${p}.log`, 'ERR ' + e.message + '\n') } }
for (const p of ['pod1', 'pod2']) serve(p, FROM); for (const p of ['pod1', 'pod2']) await ready(p)
const TAP = addr('tap'), tap = async (what, q = '') => (await fetch(`http://${TAP}:8100/${what}${q}`)).json()

// ---- the devices
const api = async (m, p, tok, body, pod = 'pod1') => { const r = await fetch(`http://${POD[pod]}${p}`, { method: m, headers: { 'content-type': 'application/json', ...(tok ? { authorization: `Bearer ${tok}` } : {}) }, body: body === undefined ? undefined : JSON.stringify(body) }); const t = await r.text(); if (r.status >= 300) throw new Error(`${m} ${p} ${r.status} ${t.slice(0, 300)}`); return t ? JSON.parse(t) : {} }
const NET = {}
for (const n of ['one', 'two', 'three']) { const me = { email: `${n}@lab.example.com`, username: `lab-${n}`, password: `Lab-${Math.random().toString(36).slice(2)}!9`, display_name: 'Lab' }, tok = (await api('POST', '/api/auth/register', null, me)).access_token; NET[n] = { me, tok, uid: JSON.parse(Buffer.from(tok.split('.')[1] || 'e30', 'base64url')).sub, id: (await api('POST', '/api/tenant', tok, { name: `Lab ${n}`, slug: `lab-${n}` })).id } }
// The servers start again with the one who may set how long a session is kept, and it is set for all.
ADMINS = NET.one.uid; for (const p of ['pod1', 'pod2']) { d('rm', '-f', p); serve(p, FROM) } for (const p of ['pod1', 'pod2']) await ready(p)
say('sessions are kept', JSON.stringify(await api('PUT', '/api/admin/rc-resume-scope', NET.one.tok, { entries: [{ kind: 'all' }] })).slice(0, 200)); mark('programs', Object.fromEntries(['pod1', 'pod2'].map((p) => [p, program(p)])))
say('plans', mq("db.getSiblingDB('roomler').tenants.updateMany({},{$set:{plan:'business'}}).modifiedCount"))
for (const x of all) { fs.mkdirSync(`${LAB}/${x}`, { recursive: true }); d('run', '-d', '--init', '--name', x, '--hostname', x, '--network', 'lab', '--cap-add', 'NET_ADMIN', '--device', '/dev/net/tun', '-v', `${LAB}/${x}:/lab`, 'device') }
fs.writeFileSync(`${LAB}/names.json`, JSON.stringify(Object.fromEntries(all.map((x) => [addr(x), x]))))
fs.writeFileSync(`${LAB}/peers.sh`, `while :; do t=$(date +%s%3N); o=$(timeout 3 roomler peers --json 2>&1 | tr -d '\\n' | head -c 60000); echo "$t $o"; sleep 1.5; done >> /lab/peers.log\n`)
for (const x of all) {
  const [pod, net] = DEV[x], port = pod === 'pod1' ? 8101 : 8102, { tok, id } = NET[net]
  // A token travels over TLS or over loopback only: enrol through loopback, then dial the server as it is.
  spawn('docker', ['exec', '-d', x, 'socat', 'TCP4-LISTEN:8080,bind=localhost,fork,reuseaddr', `TCP4:tap:${port}`]); await sleep(500)
  const t = (await api('POST', `/api/tenant/${id}/agent/enroll-token`, tok, {}, pod)).enrollment_token
  const said = dx(x, 'sh', '-c', `mkdir -p /etc/roomler; roomlerd --config ${CFG} enroll --server http://localhost:8080 --token '${t}' --name ${x} 2>&1 | tail -3`)
  let toml = dx(x, 'cat', CFG); if (toml.startsWith('ERR')) stop('enrol ' + x + ' ' + said.replace(t, '<token>'))
  for (const [k, v] of Object.entries({ auto_update: false, overlay_enabled: true, allow_plaintext_server: true, auto_grant_session: true, server_url: `"http://tap:${port}"`, ws_url: `"ws://tap:${port}/ws"` })) { const re = new RegExp(`^${k}\\s*=.*$`, 'm'), top = toml.split(/^\[/m)[0]; toml = re.test(top) ? toml.replace(re, `${k} = ${v}`) : `${k} = ${v}\n` + toml }
  fs.writeFileSync(`/tmp/${x}.toml`, toml, { mode: 0o600 }); d('cp', `/tmp/${x}.toml`, `${x}:${CFG}`); fs.rmSync(`/tmp/${x}.toml`)
  dx(x, 'sh', '-c', `chown root:root ${CFG}; chmod 600 ${CFG}; pkill socat`)
  fs.copyFileSync(`${LAB}/peers.sh`, `${LAB}/${x}/peers.sh`)
}
say('devices run', dx('a1', 'roomlerd', '--version'))
// Two devices are watched over a remote session: they have a screen with something that moves on it.
for (const x of SCREEN) say(x, dx(x, 'sh', '-c', `Xvfb :99 -screen 0 800x600x24 -nolisten tcp -noreset >/dev/null 2>&1 & i=0; while [ ! -S /tmp/.X11-unix/X99 ] && [ $i -lt 60 ]; do sleep .5; i=$((i+1)); done; sleep 1; export DISPLAY=:99; (openbox >/dev/null 2>&1 &); (while :; do xclock -update 1 -geometry 300x300+20+20; sleep 1; done >/dev/null 2>&1 &); (while :; do xterm -geometry 60x12+20+340 -e 'while :; do date +%T.%N; sleep .5; done'; sleep 1; done >/dev/null 2>&1 &); sleep 3; echo "screen: $(pgrep -c xclock) clock, $(pgrep -c xterm) terminal"`))
const start = (x) => { running.add(x); d('exec', '-d', ...(SCREEN.includes(x) ? ['-e', 'DISPLAY=:99'] : []), '-e', 'ROOMLERD_AUTO_UPDATE=0', '-e', 'NO_COLOR=1', '-e', 'RUST_LOG=info,roomler_ai_tunnel_core::overlay=info', x, 'sh', '-c', `exec roomlerd --config ${CFG} run >> /lab/daemon.log 2>&1`) }
// The devices start apart from each other, so that their heartbeats do not come together.
for (const x of Object.keys(DEV).filter((x) => !FIRST.includes(x))) { start(x); await sleep(2700) }
for (const x of all) spawn('docker', ['exec', '-d', x, 'sh', '/lab/peers.sh'])
const sampler = () => spawn('docker', ['exec', '-d', 'mq', 'sh', '-c', `exec mongosh --quiet '${LONG}serverSelectionTimeoutMS=1500&connectTimeoutMS=1500&socketTimeoutMS=3000' /lab/sample.js >> /lab/sample.jsonl 2>&1`]); fs.copyFileSync('.lab/tue/sample.js', `${LAB}/sample.js`); sampler()
const last = (f, n = 1 << 17) => { try { const s = fs.statSync(f).size, h = fs.openSync(f), b = Buffer.alloc(Math.min(n, s)); fs.readSync(h, b, 0, b.length, s - b.length); fs.closeSync(h); return b.toString().trimEnd().split('\n').pop() } catch { return '' } }
const view = (x) => { const l = last(`${LAB}/${x}/peers.log`), i = l.indexOf(' '); try { return { t: +l.slice(0, i), peers: JSON.parse(l.slice(i + 1)) } } catch { return { t: 0, peers: [] } } }
const missing = () => { const out = []; for (const x of running) { const v = view(x); for (const y of running) if (x !== y && DEV[x][1] === DEV[y][1]) { const p = v.peers.find((p) => p.name === y); if (!p || !p.online || !['direct', 'relay'].includes(p.connection) || Date.now() - v.t > 8000) out.push(`${x}>${y}:${p ? (p.online ? '' : 'away/') + p.connection : 'none'}`) } } return out }
const settle = async (secs) => { const t = Date.now(); let m; do { await sleep(1500); m = missing() } while (m.length && Date.now() - t < secs * 1000); return { secs: Math.round((Date.now() - t) / 1000), missing: m } }
const nodes = () => { try { return JSON.parse(last(`${LAB}/sample.jsonl`)).nodes || [] } catch { return [] } }, pinged = new Set()
const pings = () => { const ip = Object.fromEntries(nodes().filter((n) => !n[4]).map((n) => [n[1], n[2]])); for (const x of running) for (const y of running) if (x !== y && DEV[x][1] === DEV[y][1] && !pinged.has(x + y) && ip[y]) { pinged.add(x + y); spawn('docker', ['exec', '-d', x, 'sh', '-c', `exec ping -D -O -i 1 ${ip[y]} > /lab/ping-${y}.log 2>&1`]) } }
const flows = () => { const ip = Object.fromEntries(nodes().filter((n) => !n[4]).map((n) => [n[1], n[2]])); for (const [x, y] of FLOW) { spawn('docker', ['exec', '-d', y, 'python3', '/opt/flow.py', 'serve']); spawn('docker', ['exec', '-d', x, 'sh', '-c', `sleep 2; exec python3 -u /opt/flow.py ${ip[y]} > /lab/flow-${y}.log 2>&1`]) } }
const session = (x) => { try { return JSON.parse(last(`${LAB}/session-${x}.jsonl`)) } catch { return {} } }
const watch = async () => { fs.writeFileSync(`${LAB}/open-session`, String(Date.now())); let l; for (let i = 0; i < 45; i++) { await sleep(2000); const was = l; l = SCREEN.map(session); if (was && l.every((o, k) => o.pc === 'connected' && o.pic !== undefined && o.pic !== was[k].pic && Date.now() - o.t < 5000)) break } mark('remote sessions', Object.fromEntries(SCREEN.map((x, i) => [x, l[i].pc === 'connected' ? 'live, ' + (l[i].lit === 5760 ? 'its picture is black' : 'its picture moves') : l[i].ev || l[i].pc || 'none']))) }
const s0 = await settle(180); mark('settled', s0); if (s0.missing.length) stop('not every pair is there before the first round')
flows()
const ids = {}; for (const n of ['one', 'two', 'three']) { const b = await api('GET', `/api/tenant/${NET[n].id}/agent`, NET[n].tok); for (const a of b.items || b) ids[a.name || a.machine_name] = a.id }
for (const x of SCREEN) try { await api('PUT', `/api/tenant/${NET[DEV[x][1]].id}/agent/${ids[x]}`, NET[DEV[x][1]].tok, { access_policy: { consent_mode: 'auto', allowed_role_ids: [], allowed_user_ids: [] } }) } catch (e) { say(e.message) }
fs.writeFileSync(`${LAB}/viewer.json`, JSON.stringify({ devices: SCREEN.map((x) => ({ email: NET[DEV[x][1]].me.email, password: NET[DEV[x][1]].me.password, uid: NET[DEV[x][1]].uid, tid: NET[DEV[x][1]].id, name: x, id: ids[x], base: `http://localhost:${PORT[DEV[x][0]]}` })) }))
if (!FAKE) spawn0(process.execPath, ['.lab/tue/viewer.mjs'], { stdio: ['ignore', fs.openSync(`${LAB}/viewer.log`, 'a'), fs.openSync(`${LAB}/viewer.log`, 'a')], env: { ...process.env, LAB }, detached: true }).unref()

// ---- the fault
const PODS = ['pod1', 'pod2', 'tap', 'mq'].map(addr), rule = (h, op) => { const pid = d('inspect', '-f', '{{.State.Pid}}', h); for (const s of PODS) sh('sudo', ['nsenter', '-t', pid, '-n', 'iptables', '-w', op, 'INPUT', '-p', 'tcp', '-s', s, '--dport', '27017', '-j', 'REJECT', '--reject-with', 'tcp-reset']) }
let old = null
const named = () => dx('pod1', 'getent', 'ahostsv4', 'mongo').startsWith('ERR') ? 'nothing' : 'an address'
const away = () => { if (FAULT === 'pause') d('pause', 'mongo'); else if (FAULT === 'stop') d('stop', '-t', '30', 'mongo'); else if (FAULT === 'service') d('stop', '-t', '30', db); else { old = mq("db.hello().primary").split(':')[0]; if (!DBH.includes(old)) stop('no primary to take away: ' + old); DBH.forEach((h) => rule(h, '-I')); d('kill', '-s', 'KILL', old) } }
const back = () => { if (FAULT === 'pause') d('unpause', 'mongo'); else if (FAULT === 'stop') d('start', 'mongo'); else if (FAULT === 'service') d('network', 'connect', '--alias', 'mongo', 'lab', db); else DBH.filter((h) => h !== old).forEach((h) => rule(h, '-D')) }

const restart = async (x) => { mark('restart', { dev: x }); const k = await new Promise((done) => { const p = spawn('docker', ['exec', x, 'sh', '-c', 'pkill -TERM -x roomlerd; for i in $(seq 1 150); do pgrep -x roomlerd >/dev/null || exit 0; sleep .1; done; pkill -KILL -x roomlerd; exit 9']); p.on('close', done) }); start(x); mark('restarted', { dev: x, killed: k === 9 }) }
// Who is told as away at the end of the watch, and what brings it back: its own next connection, then one of those who see it so, then a restart of its daemon.
const awayPairs = () => missing().filter((m) => /:away|:none/.test(m)), ends = (l, k) => [...new Set(l.map((m) => m.split(/[>:]/)[k]))].filter((x) => running.has(x))
const heal = async () => { let l = awayPairs(); for (const [step, k, f] of [['the one that is away connects again', 1, (x) => tap('drop', `?dev=${x}`)], ['those who see it away connect again', 0, (x) => tap('drop', `?dev=${x}`)], ['the daemon of the one that is away is restarted', 1, restart]]) { if (!l.length) break; const who = ends(l, k), before = l, t = Date.now(); await Promise.all(who.map(f)); do { await sleep(1500); l = awayPairs() } while (l.length && Date.now() - t < 60000); mark('heal', { step, who, before, left: l, secs: Math.round((Date.now() - t) / 1000) }) } return l }
const shape = (at) => { fs.copyFileSync('.lab/tue/shape.js', `${LAB}/shape.js`); const l = tr('docker', ['exec', 'mq', 'mongosh', '--quiet', URL, '/lab/shape.js']); fs.appendFileSync(`${LAB}/shape.jsonl`, JSON.stringify({ t: Date.now(), at }) + '\n' + l.split('\n').pop() + '\n') }

// ---- the roll: one server after the other gets the other image, and for MIX seconds the two differ. Then the way back, and forward again.
for (let r = 1; ROLL && r <= ROUNDS; r++) {
  const [from, to] = r % 2 ? [FROM, TO] : [TO, FROM], firsts = FIRST.slice(2 * r - 2, 2 * r); pings(); await watch(); await sleep(15000); shape(`round ${r} before`)
  mark('round', { r, firsts, nodes: nodes(), from, to }); mark('away')
  for (const p of ['pod1', 'pod2']) {
    const t = mark('the server stops', { p }); d('stop', '-t', '30', p); mark('the server has stopped', { p }); podlog(p); d('rm', p); await sleep(Math.max(0, 2000 - (Date.now() - t))); serve(p, to); const s = Date.now(); mark('the server starts', { p, image: to }); await ready(p, '/health/ready'); mark('the server answers', { p, program: program(p) })
    await sleep(Math.max(0, 12000 - (Date.now() - s))); mark('the server counts as ready', { p })
    if (p === 'pod1') { await sleep(MIX * 250); for (const n of firsts) { start(n); mark('first join', { dev: n, through: DEV[n][0] }) } await sleep(MIX * 750); shape(`round ${r} the servers differ`) }
  }
  const t1 = mark('back'); while (Date.now() - t1 < AFTER * 1000) { await sleep(10000); pings() } mark('watched', { missing: missing(), nodes: nodes() }); shape(`round ${r} after`)
  const left = await heal(); mark('settled', { secs: 0, missing: left }); if (left.length && r < ROUNDS) { mark('no further round', { missing: left }); break }
}

// ---- the two servers differ and stay so: one rule for a network and one removed device through each of them, and who hears of it.
if (MIXED) {
  const N = NET.three, seen = () => Object.fromEntries([...running].filter((x) => DEV[x][1] === 'three').map((x) => [x + '@' + DEV[x][0], view(x).peers.filter((p) => p.online).map((p) => p.name).sort().join(' ') || 'nobody']))
  d('stop', '-t', '30', 'pod1'); podlog('pod1'); d('rm', 'pod1'); serve('pod1', TO); await ready('pod1', '/health/ready'); await sleep(20000); mark('programs', Object.fromEntries(['pod1', 'pod2'].map((p) => [p, program(p)]))); mark('settled', await settle(60)); mark('before', seen())
  const step = async (what, p, f) => { mark('step', { what, through: p }); try { await f() } catch (e) { mark('refused', { what, why: e.message.slice(0, 200) }) } await sleep(12000); mark('12 s later', seen()) }
  for (const p of ['pod1', 'pod2']) { for (const mode of ['enforce', 'off']) await step('the rules are ' + mode, p, () => api('PUT', `/api/tenant/${N.id}/overlay-acl/mode`, N.tok, { mode }, p))
    for (const x of ['e1', 'e2', 'f1', 'f2']) await tap('drop', `?dev=${x}`); await sleep(15000); mark('each device connects again', await settle(60)) }
  for (const [x, p] of [['e2', 'pod1'], ['f2', 'pod2']]) await step('remove ' + x, p, async () => { await api('DELETE', `/api/tenant/${N.id}/agent/${ids[x]}`, N.tok, undefined, p); running.delete(x) })
  shape('at the end')
}

for (let r = 1; !ROLL && !MIXED && r <= ROUNDS; r++) {
  pings(); await watch(); await sleep(15000)
  const n = FIRST[r - 1], held = ['a2', 'b2', 'e2', n], again = ['a3', 'b3', 'f2']; mark('round', { r, first: n, nodes: nodes(), from: FROM })
  // Three joins are on their way when the database goes: the hello of each is through, the join waits at the tap.
  for (const x of held) await tap('hold', `?dev=${x}`)
  for (const x of held.filter((x) => x !== n)) await tap('drop', `?dev=${x}`)
  start(n)
  for (let i = 0; ; i++) { const l = (await tap('live')).live; if (held.every((x) => l.some((s) => s.dev === x && s.heldAt))) break; if (i > 200) stop('a join was not held'); await sleep(200) }
  mark('held', { devices: held }); await sleep(3000)
  const t0 = mark('away'); away(); mark('gone')
  await sleep(2000); for (const x of held) mark('let through', { dev: x, ...(await tap('release', `?dev=${x}`)) })
  await sleep(3000); await Promise.all(again.map(restart))
  if (FAULT === 'service') {
    // The old one's address goes to somebody else, and the new one starts out of the servers' sight: it gets the name when it is ready.
    d('rm', db); d('run', '-d', '--name', 'instead-' + r, '--network', 'lab', '--entrypoint', 'sleep', 'redis:7', 'infinity'); db = 'mongo-' + r; DBC.push(db); d('run', '-d', '--name', db, ...DBSIZE, '-v', 'dbdata:/data/db', 'mongo:7')
    for (let i = 0; ; i++) { if (dx(db, 'mongosh', '--quiet', '--eval', 'db.adminCommand({ping:1}).ok') === '1') break; if (i > 30) stop('the new database does not start'); await sleep(1000) }
    mark('the new database is ready, without a name')
  }
  mark('the name leads to', { what: named() })
  await sleep(Math.max(0, t0 + AWAY * 1000 - Date.now()) * (process.env.SCALE || 1)); back(); const t1 = mark('back'); mark('the name leads to', { what: named() })
  while (Date.now() - t1 < AFTER * 1000) { await sleep(10000); pings() } mark('watched', { missing: missing(), nodes: nodes() })
  // Whoever is still out by itself: its next connection, and what that changes for the others.
  await tap('drop', `?dev=${n}`); mark('next connection', { dev: n }); await sleep(40000); mark('after the next connection', { missing: missing(), nodes: nodes() })
  if (RS) { d('start', old); await sleep(3000) }
  const left = await heal(); mark('settled', { secs: 0, missing: left }); if (left.length && r < ROUNDS) { mark('no further round', { missing: left }); break }
}
save(); say('done'); process.exit(0)
function save() {
  podlog('pod1'); podlog('pod2'); for (const p of [...DBC, 'redis']) fs.writeFileSync(`${OUT}/${p}.log`, (() => { try { return execFileSync('sh', ['-c', `docker logs ${p} 2>&1`], { encoding: 'utf8', maxBuffer: 1 << 29 }).replace(/\x1b\[[0-9;]*m/g, '') } catch (e) { return 'ERR ' + e.message } })())
  for (const x of all) { fs.mkdirSync(`${OUT}/${x}`, { recursive: true }); for (const f of fs.readdirSync(`${LAB}/${x}`)) if (/\.log$/.test(f)) tr('sudo', ['cp', `${LAB}/${x}/${f}`, `${OUT}/${x}/${f}`]) }
  for (const f of ['tap.jsonl', 'sample.jsonl', 'shape.jsonl', 'names.json', ...SCREEN.map((x) => `session-${x}.jsonl`), ...SCREEN.map((x) => `session-${x}.png`), 'viewer.log'].filter((f) => fs.existsSync(`${LAB}/${f}`))) tr('sudo', ['cp', `${LAB}/${f}`, `${OUT}/${f}`]); tr('sudo', ['chown', '-R', String(process.getuid?.() ?? 0), OUT])
}
