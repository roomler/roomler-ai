// tap.mjs: stands between the devices and the two servers. Port 8101 leads to pod1, 8102 to pod2. It writes down each control message with its time,
// can hold a device's join (and what follows it on that socket), can end a device's socket, and asks each database four times a second whether it takes writes.
import net from 'node:net'
import http from 'node:http'
import fs from 'node:fs'
const DIR = process.env.LABDIR || '/lab', OUT = DIR + '/tap.jsonl', ON = process.env.ON, PORT = +(process.env.PORT || 80), DBS = (process.env.DBS || '').split(',').filter(Boolean)
const w = fs.createWriteStream(OUT, { flags: 'a' }), log = (o) => w.write(JSON.stringify({ t: Date.now(), ...o }) + '\n')
const names = () => { try { return JSON.parse(fs.readFileSync(DIR + '/names.json', 'utf8')) } catch { return {} } }
let N = names(); const who = (ip) => { ip = String(ip).replace('::ffff:', ''); return N[ip] || (N = names())[ip] || ip }
export class Frames {
  constructor(on) { this.b = Buffer.alloc(0); this.on = on; this.parts = []; this.op = 0 }
  push(d) {
    this.b = this.b.length ? Buffer.concat([this.b, d]) : d
    for (;;) {
      const b = this.b; if (b.length < 2) return
      const op = b[0] & 15, m = b[1] & 128; let n = b[1] & 127, h = 2
      if (n === 126) { if (b.length < 4) return; n = b.readUInt16BE(2); h = 4 } else if (n === 127) { if (b.length < 10) return; n = Number(b.readBigUInt64BE(2)); h = 10 }
      const k = h; if (m) h += 4; if (b.length < h + n) return
      let p = b.subarray(h, h + n); if (m) { p = Buffer.from(p); for (let i = 0; i < n; i++) p[i] ^= b[k + (i & 3)] }
      const raw = b.subarray(0, h + n); this.b = b.subarray(h + n); let whole = null
      if (op >= 8) whole = { op, p }; else { if (op) { this.op = op; this.parts = [] } this.parts.push(p); if (b[0] & 128) whole = { op: this.op, p: Buffer.concat(this.parts) } }
      this.on(whole, raw, b[0] & 0x70)
    }
  }
}
const oid = (x) => (x && x.$oid) || x, rows = (l) => (l || []).map((p) => [oid(p.node_id), p.name, p.reachable])
export function what(f) {
  if (!f) return { type: 'part' }
  if (f.op === 9) return { type: 'ping' }; if (f.op === 10) return { type: 'pong' }
  if (f.op === 8) return { type: 'close', code: f.p.length > 1 ? f.p.readUInt16BE(0) : null, reason: f.p.subarray(2).toString().slice(0, 120) }
  if (f.op !== 1) return { type: 'binary', size: f.p.length }
  let j; try { j = JSON.parse(f.p.toString()) } catch { return { type: 'text', size: f.p.length } }
  const o = { type: j.t || '?', size: f.p.length }
  if (j.t === 'rc:overlay.netmap') return { ...o, ip: j.self_ip, rows: rows(j.peers) }
  if (j.t === 'rc:overlay.netmap_delta') return { ...o, rows: rows(j.upserts), gone: (j.removes || []).map(oid) }
  if (j.t === 'rc:overlay.join_refused') return { ...o, reason: j.reason, detail: j.detail }
  return o
}
const armed = new Set(), live = new Map(); let ids = 0
function serve(port, pod) {
  net.createServer((c) => {
    const id = ++ids, dev = who(c.remoteAddress); c.setNoDelay(true); c.on('error', () => {})
    let head = Buffer.alloc(0)
    const first = (d) => {
      head = Buffer.concat([head, d]); const e = head.indexOf('\r\n\r\n'); if (e < 0) return
      c.off('data', first); c.pause()
      const line = head.subarray(0, head.indexOf('\r\n')).toString(), path = (line.split(' ')[1] || '').split('?')[0], ws = /\r\nupgrade:\s*websocket/i.test(head.subarray(0, e + 2).toString()), ctl = ws && path === '/ws'
      const u = net.connect(PORT, process.env[pod.toUpperCase()] || pod); u.setNoDelay(true); let by = null, held = null, up = false
      const end = (x) => { if (!by) by = x }
      const s = { id, dev, pod, joins: 0, heldAt: 0,
        drop() { end('lab'); c.destroy(); u.destroy() },
        release() { if (!held) return 0; const l = held; held = null; for (const r of l) u.write(r); log({ ev: 'released', c: id, dev, pod, frames: l.length }); return l.length } }
      if (ctl) { live.set(id, s); log({ ev: 'open', c: id, dev, pod }) } else if (ws) log({ ev: 'other', c: id, dev, pod, path })
      let any = false; u.once('data', () => (any = true)); u.on('error', () => { if (!any && !by && ws) { log({ ev: 'answer', c: id, dev, pod, path, code: 502 }); c.end('HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n') } end('server') }); u.on('end', () => end('server')); c.on('end', () => end('device'))
      const over = () => { c.destroy(); u.destroy(); if (live.delete(id)) log({ ev: 'close', c: id, dev, pod, by: by || '?', held: held ? held.length : 0, up }) }
      u.on('close', () => { end('server'); c.end(); setTimeout(over, 50) }); c.on('close', () => { end('device'); u.end(); setTimeout(over, 50) })
      u.write(head)
      if (!ctl) { c.pipe(u); u.pipe(c); return }
      const a = new Frames((f, raw) => {
        const o = what(f); log({ ev: 'msg', c: id, dev, pod, dir: 'up', ...o })
        if (o.type === 'rc:overlay.join') { s.joins++; if (armed.delete(dev)) { held = []; s.heldAt = Date.now(); log({ ev: 'held', c: id, dev, pod }) } }
        if (held) held.push(Buffer.from(raw)); else u.write(raw)
      })
      const b = new Frames((f) => log({ ev: 'msg', c: id, dev, pod, dir: 'down', ...what(f) }))
      let rh = Buffer.alloc(0)
      c.on('data', (d) => a.push(d)); c.resume()
      u.on('data', (d) => {
        c.write(d); if (up) return b.push(d)
        rh = Buffer.concat([rh, d]); const e2 = rh.indexOf('\r\n\r\n'); if (e2 < 0) return
        const code = +rh.toString('latin1', 9, 12); log({ ev: 'answer', c: id, dev, pod, code, ext: /sec-websocket-extensions/i.test(rh.toString('latin1', 0, e2)) || undefined })
        if (code === 101) { up = true; b.push(rh.subarray(e2 + 4)) }
      })
    }
    c.on('data', first)
  }).listen(port, ON)
}
// The database, asked with its own protocol and with no driver between: {hello:1,$db:"admin"}.
const cstr = (s) => Buffer.concat([Buffer.from(s), Buffer.from([0])]), i32 = (n) => { const b = Buffer.alloc(4); b.writeInt32LE(n); return b }
const inner = Buffer.concat([Buffer.from([16]), cstr('hello'), i32(1), Buffer.from([2]), cstr('$db'), i32(6), cstr('admin'), Buffer.from([0])])
export const HELLO = (() => { const doc = Buffer.concat([i32(inner.length + 4), inner]), body = Buffer.concat([i32(0), Buffer.from([0]), doc]); return Buffer.concat([i32(16 + body.length), i32(7), i32(0), i32(2013), body]) })()
export const writable = (b) => { const k = cstr('isWritablePrimary'), i = b.indexOf(k); return i > 0 && b[i - 1] === 8 ? b[i + k.length] === 1 : null }
const ask = (h) => new Promise((done) => {
  const s = net.connect(27017, h); let b = Buffer.alloc(0); const end = (r) => { clearTimeout(k); s.destroy(); done(r) }, k = setTimeout(() => end('silent'), 1000)
  s.on('error', (e) => end(e.code || 'error')); s.on('connect', () => s.write(HELLO)); s.on('data', (d) => { b = Buffer.concat([b, d]); if (b.length > 16 && b.length >= b.readInt32LE(0)) end(writable(b) ? 'writable' : 'reads') })
})
// What the servers tell each other over Redis: the channel, the kind of the message and the names of its fields, no contents.
const fields = (o, p = '', out = []) => { if (o && typeof o === 'object' && !Array.isArray(o)) for (const [k, v] of Object.entries(o)) { const q = /^[0-9a-f]{24}$|^[0-9a-f-]{36}$/.test(k) ? '<id>' : k; out.push(p + q); if (out.length < 60) fields(v, p + q + '.', out) } return out }
export class Resp { // *n, then $len and that many bytes, n times
  constructor(on) { this.b = Buffer.alloc(0); this.on = on }
  push(d) { this.b = Buffer.concat([this.b, d]); for (;;) { let i = 0; const line = () => { const e = this.b.indexOf('\r\n', i); if (e < 0) return null; const l = this.b.toString('latin1', i, e); i = e + 2; return l }, h = line(); if (h === null) return; if (h[0] !== '*') { this.b = this.b.subarray(i); continue }
    const a = []; for (let k = 0; k < +h.slice(1); k++) { const l = line(); if (l === null) return; if (l[0] === '$') { const n = +l.slice(1); if (this.b.length < i + n + 2) return; a.push(this.b.toString('utf8', i, i + n)); i += n + 2 } else a.push(l.slice(1)) } this.b = this.b.subarray(i); this.on(a) } }
}
const bus = (host) => { const s = net.connect(6379, host), r = new Resp((a) => { if (a[0] !== 'pmessage') return; let j = null; try { j = JSON.parse(a[3]) } catch {} const f = [...new Set(fields(j))].sort(); log({ ev: 'bus', ch: a[2].replace(/[0-9a-f]{24}|[0-9a-f-]{36}/g, '<id>'), kind: j && ((j.ctrl && j.ctrl.evt) || j.kind || (j.message && j.message.type) || j.type || j.t) || '?', size: a[3].length, fields: f }) }); s.on('data', (d) => r.push(d)); s.on('error', () => {}); s.on('close', () => setTimeout(() => bus(host), 1000)); s.on('connect', () => s.write('PSUBSCRIBE *\r\n')) }
if (process.argv[2] === 'run') {
  if (process.env.BUS) bus(process.env.BUS)
  serve(8101, 'pod1'); serve(8102, 'pod2')
  for (const h of DBS) (async () => { let was = null; for (;;) { const t = Date.now(), r = await ask(h); if (r !== was) log({ ev: 'db', h, is: r, asked: t }); was = r; await new Promise((x) => setTimeout(x, 250)) } })()
  http.createServer((q, r) => {
    const u = new URL(q.url, 'http://x'), d = u.searchParams.get('dev'), mine = [...live.values()].filter((s) => s.dev === d); let a = {}
    if (u.pathname === '/hold') armed.add(d); if (u.pathname === '/unhold') armed.delete(d)
    if (u.pathname === '/drop') { a.ended = mine.length; mine.forEach((s) => s.drop()) }
    if (u.pathname === '/release') a.frames = mine.reduce((n, s) => n + s.release(), 0)
    a.live = [...live.values()].filter((s) => !d || s.dev === d).map((s) => ({ dev: s.dev, pod: s.pod, joins: s.joins, heldAt: s.heldAt })); r.end(JSON.stringify(a))
  }).listen(8100, ON, () => log({ ev: 'tap', ready: true }))
}
