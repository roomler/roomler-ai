// viewer.mjs: a browser on the remote-control page of one device for each pod, held open. Once a second: the connection's state, the pictures decoded, whether the picture changed, and what the page says.
import { createRequire } from 'node:module'
import fs from 'node:fs'
const { chromium } = createRequire('/tmp/pw/package.json')('playwright'), LAB = process.env.LAB || '/tmp/lab', W = JSON.parse(fs.readFileSync(`${LAB}/viewer.json`, 'utf8')), sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const clean = (t) => String(t).replace(/(eyJ|token)\S*/gi, '<cut>').replace(/[^\s@]+@[^\s@]+/g, '<address>').replace(/\s+/g, ' ').trim()
const WRAP = () => { window.__pcs = []; const N = window.RTCPeerConnection; window.RTCPeerConnection = class extends N { constructor(...a) { super(...a); window.__pcs.push(this) } } }
const LOOK = async () => {
  const pc = window.__pcs.at(-1), o = { peers: window.__pcs.length, pc: pc ? pc.connectionState : 'none', frames: 0 }
  if (pc) (await pc.getStats()).forEach((x) => { if (x.type === 'inbound-rtp' && x.kind === 'video') o.frames += x.framesDecoded || 0 })
  const v = [...document.querySelectorAll('video')].find((x) => x.videoWidth > 0), s = v || [...document.querySelectorAll('canvas')].sort((a, b) => b.width * b.height - a.width * a.height)[0]
  if (s) try { const z = document.createElement('canvas'); z.width = 96; z.height = 60; const g = z.getContext('2d', { willReadFrequently: true }); g.drawImage(s, 0, 0, 96, 60); let h = 0, lit = 0; for (const x of g.getImageData(0, 0, 96, 60).data) { h = (h * 31 + x) | 0; lit += x > 40 } o.pic = h; o.lit = lit } catch (e) { o.pic = 'not read' }
  o.words = [...document.querySelectorAll('[data-testid="rc-media-waiting"], .no-media-overlay, .empty-state, .v-alert, .v-snackbar__content')].filter((x) => x.getClientRects().length).map((x) => x.innerText).join(' / ').slice(0, 200)
  o.on = [...document.querySelectorAll('button')].some((b) => /^disconnect$/i.test(b.getAttribute('aria-label') || b.innerText || '')); return o
}
const b = await chromium.launch({ args: ['--autoplay-policy=no-user-gesture-required'] })
async function hold(d) {
  const ctx = await b.newContext({ viewport: { width: 1100, height: 750 }, locale: 'en-US' }), f = `${LAB}/session-${d.name}.jsonl`, log = (o) => fs.appendFileSync(f, JSON.stringify({ t: Date.now(), ...o }) + '\n')
  await ctx.route('https://purestat.ai/**', (r) => r.abort()); await ctx.addInitScript(WRAP); await ctx.addInitScript((u) => { try { localStorage.setItem('roomler-tour-seen:' + u, new Date().toISOString()); localStorage.setItem('roomler-signed-in', '1') } catch {} }, d.uid)
  const l = await ctx.request.post(`${d.base}/api/auth/login`, { data: { email: d.email, password: d.password } }); if (!l.ok()) { log({ ev: 'login', status: l.status() }); return }
  let p = null, seen = 0
  for (;;) {
    const want = +(fs.existsSync(`${LAB}/open-session`) ? fs.readFileSync(`${LAB}/open-session`, 'utf8') : 0)
    if (want > seen) {
      seen = want; const now = p ? await p.evaluate(LOOK).catch(() => null) : null
      if (!now || now.pc !== 'connected') {
        if (p) await p.close().catch(() => {}); p = await ctx.newPage()
        try { await p.goto(`${d.base}/tenant/${d.tid}/agent/${d.id}/remote`); await p.getByRole('button', { name: /^connect$/i }).first().click({ timeout: 40000 }); log({ ev: 'connect clicked' }) } catch (e) { log({ ev: 'not opened', why: clean(e.message).slice(0, 200) }); await p.screenshot({ path: `${LAB}/session-${d.name}.png` }).catch(() => {}) }
      }
    }
    if (p) { const o = await Promise.race([p.evaluate(LOOK).catch((e) => ({ ev: 'no look', why: clean(e.message).slice(0, 120) })), sleep(4000).then(() => ({ ev: 'no look', why: 'no answer in 4 s' }))]); if (o.words) o.words = clean(o.words); log(o) }
    await sleep(1000)
  }
}
await Promise.all(W.devices.map((d) => hold(d).catch((e) => fs.appendFileSync(`${LAB}/session-${d.name}.jsonl`, JSON.stringify({ t: Date.now(), ev: 'viewer ended', why: clean(e.message).slice(0, 300) }) + '\n'))))
