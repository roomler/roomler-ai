// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-167 R12 — the viewer's half of 120 and 144 frames a second, which follows
// the device's switch: `rc:media-plan`'s `new` names `high_refresh`.
//   1. The pointer-move gap is 8 ms, and half a period of the granted rate
//      above 60, only on such a session.
//   2. The page asks MediaCapabilities about the stream that session runs, and
//      nothing it runs follows the answer (FR-167 D35b: "not now").
//   3. N4: `roomler-rc-bench=motion` times input to photon under continuous
//      motion through the coalescer, which `target` writes past.
//
// Through the real composable, on a data-channel session: the peer is a fake
// `RTCPeerConnection`, the socket the WS store with its I/O stubbed, and the
// decode worker a fake. Time is vitest's.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import { useRemoteControl } from '@/composables/useRemoteControl'
import { askDecodeClaim } from '@/composables/videoCells'
import type { Agent, AgentCapabilities } from '@/stores/agents'
import { useWsStore } from '@/stores/ws'

type Msg = Record<string, any>

const AGENT = 'c3'.repeat(12)
const TENANT = 'a1'.repeat(12)
const S1 = 'd1'.repeat(12)
const S2 = 'd2'.repeat(12)
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES | RECORD'
const DC = 'data-channel-vp9-444'
/** What a session of R12's canary names: the paths `high_refresh` stands on,
 *  then the path itself. */
const R12 = ['stats', 'media_plan', 'capture_wait', 'capture_stage', 'one_clock', 'dc_sink', 'high_refresh']
/** A session of today: the defaults alone. */
const TODAY = ['stats', 'media_plan', 'dc_packet']
/** The host's screen, as `rc:video-info` names it. */
const HOST = { w: 2560, h: 1600 }

function caps(): AgentCapabilities {
  return {
    codecs: ['h264', 'vp9'],
    has_input_permission: true,
    supports_clipboard: true,
    supports_file_transfer: true,
    max_simultaneous_sessions: 2,
    hw_encoders: ['openh264-sw', 'libvpx-vp9-444-sw'],
    transports: ['webrtc', DC],
    video_cells: [
      { codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false },
      { codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false },
    ],
    video: ['chunk-framing', 'fps-high'],
    rpc: ['media-plan'],
  } as unknown as AgentCapabilities
}

class FakeChannel {
  readyState: 'connecting' | 'open' | 'closing' | 'closed' = 'connecting'
  binaryType = 'blob'
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onmessage: ((ev: { data: unknown }) => void) | null = null
  /** What went out, each with the page's time. */
  readonly sent: { at: number; m: Msg }[] = []
  constructor(readonly label: string) {}
  send(d: unknown) {
    if (typeof d === 'string') this.sent.push({ at: performance.now(), m: JSON.parse(d) as Msg })
  }
  open() {
    this.readyState = 'open'
    this.onopen?.()
  }
  close() {
    if (this.readyState === 'closed') return
    this.readyState = 'closed'
    this.onclose?.()
  }
  addEventListener() {}
  removeEventListener() {}
}

class FakePc {
  static all: FakePc[] = []
  connectionState = 'new'
  readonly channels: FakeChannel[] = []
  onconnectionstatechange: (() => void) | null = null
  ontrack: unknown = null
  onicecandidate: unknown = null
  constructor(public config: unknown) {
    FakePc.all.push(this)
  }
  createDataChannel(label: string) {
    const c = new FakeChannel(label)
    this.channels.push(c)
    return c
  }
  addTransceiver() {
    return {}
  }
  getConfiguration() {
    return this.config
  }
  setConfiguration(c: unknown) {
    this.config = c
  }
  async getStats() {
    return new Map()
  }
  async createOffer() {
    return { type: 'offer', sdp: 'v=0\r\n' }
  }
  async setLocalDescription() {}
  async setRemoteDescription() {}
  async addIceCandidate() {}
  close() {
    this.connectionState = 'closed'
  }
  setState(s: string) {
    this.connectionState = s
    this.onconnectionstatechange?.()
  }
  addEventListener() {}
  removeEventListener() {}
  getReceivers() {
    return []
  }
  getTransceivers() {
    return []
  }
  getSenders() {
    return []
  }
}

/** The data-channel decode worker: it configures, and it paints. */
class FakeWorker {
  static all: FakeWorker[] = []
  onmessage: ((ev: MessageEvent) => void) | null = null
  terminated = false
  codec = ''
  frames = 1
  readonly got: Msg[] = []
  constructor() {
    FakeWorker.all.push(this)
  }
  postMessage(msg: Msg) {
    this.got.push(msg)
    const later = (m: Msg) => setTimeout(() => this.say(m), 0)
    if (msg.type === 'init-canvas') {
      this.codec = msg.codec
      later({ type: 'decoder-configured', codec: msg.codec, pref: 'no-preference', colorSpace: null })
    }
    if (msg.type === 'video-channel') later({ type: 'video-channel-attached' })
  }
  say(data: Msg) {
    if (!this.terminated) this.onmessage?.({ data } as MessageEvent)
  }
  terminate() {
    this.terminated = true
  }
  second() {
    this.frames += 30
    this.say({ type: 'stats', fps: 30, bytesReceivedTotal: this.frames * 300, framesDecodedTotal: this.frames, kf: [1, 0] })
  }
}

class FakeOffscreenCanvas {
  constructor(
    public width: number,
    public height: number,
  ) {}
}

/** What this browser says about the stream a session runs above 60. */
let aboveSixty = { supported: true, smooth: true, powerEfficient: true }
const decodingInfo = vi.fn(async (cfg: Msg) =>
  cfg.video.framerate > 60 ? aboveSixty : { supported: true, smooth: true, powerEfficient: true },
)
/** Every question but the pick's fixed one (1920x1200 at 60). */
const askedOfTheSession = () => decodingInfo.mock.calls.map((c) => c[0]).filter((c) => c.video.framerate !== 60 || c.video.width !== 1920)

function makeRig() {
  setActivePinia(createPinia())
  const ws = useWsStore()
  const sent: Msg[] = []
  const handlers = new Map<string, Set<(m: any) => void>>()
  ws.sendRaw = (m: unknown) => {
    sent.push(m as Msg)
  }
  ws.onRcMessage = (t: string, h: (m: any) => void) => {
    const s = handlers.get(t) ?? new Set()
    handlers.set(t, s)
    s.add(h)
    return () => {
      s.delete(h)
    }
  }
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  const posts: Msg[] = []
  globalThis.fetch = vi.fn(async (_url: unknown, init?: RequestInit) => {
    posts.push(JSON.parse(String(init?.body)))
    return {}
  }) as unknown as typeof fetch
  const agent = ref({ id: AGENT, capabilities: caps() } as unknown as Agent)
  const rc = useRemoteControl(agent, { userId: () => null })
  const pc = () => FakePc.all[FakePc.all.length - 1]!
  const ch = (label: string) => pc().channels.find((c) => c.label === label)!
  const control = (m: Msg) => ch('control').onmessage?.({ data: JSON.stringify(m) })
  return {
    rc,
    deliver(m: Msg) {
      for (const h of [...(handlers.get(m.t) ?? [])]) h(m)
    },
    pc,
    ch,
    w: () => FakeWorker.all[FakeWorker.all.length - 1]!,
    sentOf: (t: string) => sent.filter((m) => m.t === t),
    /** The device's plan: the media paths it runs on new code, and its grant. */
    plan(epoch: number, paths: string[], granted: number, more: Msg = {}) {
      control({ t: 'rc:media-plan', epoch, transport: DC, codec: 'vp9', cell: 'libvpx:yuv420', fps: { granted }, ladder: [], new: paths, ...more })
    },
    /** What the stream runs at, as `rc:video-info` says it. */
    info(fps: number) {
      control({
        t: 'rc:video-info', codec: 'vp9', encoder: 'libvpx', hardware: false, chroma: 'yuv420', transport: 'direct',
        native_w: HOST.w, native_h: HOST.h, fps,
      })
    },
    moves: () => ch('input').sent.filter((s) => s.m.t === 'mouse_move'),
    l4: (): Msg[] =>
      posts.flatMap((b) => (b.lines as Msg[]).filter((l) => l.target === 'rc.l4').map((l) => l.fields as Msg)),
  }
}
type Rig = ReturnType<typeof makeRig>

async function flush(ms = 0) {
  await vi.advanceTimersByTimeAsync(ms)
}

/** The current request answered as session `sid`, its first frame out, its
 *  input open. The plan is the test's to send. */
async function answerAs(r: Rig, sid: string) {
  r.deliver({ t: 'rc:session.created', session_id: sid, agent_id: AGENT })
  r.deliver({ t: 'rc:ready', session_id: sid })
  await flush()
  r.deliver({ t: 'rc:sdp.answer', session_id: sid, sdp: 'v=0\r\n' })
  await flush()
  r.pc().setState('connected')
  r.ch('control').open()
  await flush(1_000)
  r.w().say({ type: 'first-frame', width: HOST.w, height: HOST.h })
  r.w().second()
  await flush(1_000)
  expect(r.rc.phase.value).toBe('connected')
  expect(r.rc.dcActive.value).toBe(true)
  r.ch('input').open()
}

async function live(r: Rig, sid = S1) {
  await r.rc.connect(AGENT, PERMS, false, TENANT)
  await answerAs(r, sid)
}

const cleanups: (() => void)[] = []

/** The page's own stage, and a mouse that reports every millisecond on it. */
function mouse(r: Rig) {
  const stage = document.createElement('div')
  stage.getBoundingClientRect = () =>
    ({ left: 0, top: 0, width: HOST.w, height: HOST.h, right: HOST.w, bottom: HOST.h, x: 0, y: 0 }) as DOMRect
  document.body.appendChild(stage)
  const detach = r.rc.attachInput(stage)
  cleanups.push(() => {
    detach()
    stage.remove()
  })
  let x = 0
  return async (ms: number) => {
    const from = r.moves().length
    for (let i = 0; i < ms; i++) {
      x = (x + 1) % HOST.w
      const ev = new MouseEvent('pointermove', { bubbles: true, cancelable: true, clientX: x, clientY: 10 })
      Object.defineProperty(ev, 'pointerId', { value: 1 })
      Object.defineProperty(ev, 'pointerType', { value: 'mouse' })
      stage.dispatchEvent(ev)
      await flush(1)
    }
    const at = r.moves().slice(from).map((s) => s.at)
    await flush(50) // the last one out, and the gap passed again
    /** Every time between two moves that went out. */
    return [...new Set(at.slice(1).map((t, i) => Math.round((t - at[i]!) * 100) / 100))]
  }
}

beforeAll(() => {
  ;(globalThis as unknown as { VideoDecoder: unknown }).VideoDecoder = {
    isConfigSupported: async (config: { codec: string }) => ({ supported: true, config }),
  }
  Object.defineProperty(navigator, 'mediaCapabilities', { configurable: true, value: { decodingInfo } })
})
beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  localStorage.clear()
  // No probe for a relay on this computer: the page would fetch from it.
  localStorage.setItem('roomler-rc-local-relay', '0')
  window.history.replaceState(null, '', `/tenant/${TENANT}/agent/${AGENT}/remote`)
  vi.stubGlobal('RTCPeerConnection', FakePc)
  vi.stubGlobal('Worker', FakeWorker)
  vi.stubGlobal('OffscreenCanvas', FakeOffscreenCanvas)
  FakePc.all = []
  FakeWorker.all = []
  aboveSixty = { supported: true, smooth: true, powerEfficient: true }
  decodingInfo.mockClear()
  vi.spyOn(console, 'warn').mockImplementation(() => {})
  vi.spyOn(console, 'info').mockImplementation(() => {})
  vi.spyOn(console, 'log').mockImplementation(() => {})
})
afterEach(() => {
  for (const f of cleanups.splice(0)) f()
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  localStorage.clear()
  window.history.replaceState(null, '', '/')
})

describe('R12 — the pointer-move gap follows the tier, where the plan names high_refresh', () => {
  it.each([
    [120, 4],
    [144, 3],
  ])('at %i the moves of a 1000 Hz mouse go out %i ms apart: half a period', async (fps, gap) => {
    const r = makeRig()
    await live(r)
    const move = mouse(r)
    r.plan(1, R12, fps)
    r.info(fps)
    expect(await move(120)).toEqual([gap])
  })

  it.each([
    ['60 on the switch', R12, 60],
    ['120 without the switch', TODAY, 120],
    ['144 without the switch', TODAY, 144],
  ])('%s: 8 ms apart, as before', async (_what, paths, fps) => {
    const r = makeRig()
    await live(r)
    const move = mouse(r)
    r.plan(1, paths, fps)
    r.info(fps)
    expect(await move(120)).toEqual([8])
  })

  it('a device that sends no plan, and one whose plan names no new path: 8 ms apart', async () => {
    const r = makeRig()
    await live(r)
    const move = mouse(r)
    r.info(144)
    expect(await move(120)).toEqual([8])
    r.plan(1, [], 144, { new: undefined })
    expect(await move(120)).toEqual([8])
  })

  it.each([
    ['8', 8],
    ['2', 2],
    ['16', 16],
  ])('a gap a person stored (%s) is the gap, whatever the tier', async (stored, gap) => {
    localStorage.setItem('roomler-rc-input-gap', stored)
    const r = makeRig()
    await live(r)
    const move = mouse(r)
    r.plan(1, R12, 144)
    r.info(144)
    expect(await move(120)).toEqual([gap])
  })

  it('a grant that steps down takes the gap with it, and one that comes back brings it', async () => {
    const r = makeRig()
    await live(r)
    const move = mouse(r)
    r.plan(1, R12, 120)
    r.info(120)
    expect(await move(120)).toEqual([4])
    r.plan(2, R12, 60)
    r.info(60)
    expect(await move(120)).toEqual([8])
    r.plan(3, R12, 144)
    r.info(144)
    expect(await move(120)).toEqual([3])
  })

  it("the next session waits for its own plan: the last one's, kept for the page's words, moves nothing", async () => {
    const r = makeRig()
    await live(r)
    r.plan(1, R12, 144, { stopped: { why: 'encoder_fault', detail: 'gone' } })
    r.info(144)
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'agent_disconnect' })
    for (let i = 0; i < 40 && r.sentOf('rc:session.request').length < 2; i++) await flush(250)
    expect(r.sentOf('rc:session.request')).toHaveLength(2)
    await answerAs(r, S2)
    const move = mouse(r)
    r.info(144)
    expect(await move(120)).toEqual([8])
    r.plan(1, TODAY, 144)
    expect(await move(120)).toEqual([8])
    r.plan(2, R12, 144)
    expect(await move(120)).toEqual([3])
  })
})

describe("R12 — the page asks this browser about the session's own stream (view:S33)", () => {
  it('asks once at the granted rate and the decoded size, for the string the decoder runs', async () => {
    const r = makeRig()
    await live(r)
    expect(askedOfTheSession()).toEqual([])
    r.plan(1, R12, 144)
    r.info(144)
    r.info(144)
    await flush(10)
    expect(askedOfTheSession()).toEqual([
      {
        type: 'file',
        video: {
          contentType: `video/mp4; codecs="${r.w().codec}"`,
          width: HOST.w,
          height: HOST.h,
          // The fixed question's bits a pixel: 8 Mbit/s at 1920x1200 and 60.
          bitrate: Math.round((8_000_000 * HOST.w * HOST.h * 144) / (1920 * 1200 * 60)),
          framerate: 144,
        },
      },
    ])
    // Another size is another question; the size it had is not asked again.
    r.w().say({ type: 'first-frame', width: 1280, height: 800 })
    await flush(10)
    r.w().say({ type: 'first-frame', width: HOST.w, height: HOST.h })
    await flush(10)
    expect(askedOfTheSession().map((c) => [c.video.width, c.video.framerate])).toEqual([
      [HOST.w, 144],
      [1280, 144],
    ])
  })

  it.each([
    ['60 on the switch', R12, 60],
    ['144 without the switch', TODAY, 144],
  ])('%s: nothing more is asked', async (_what, paths, fps) => {
    const r = makeRig()
    await live(r)
    r.plan(1, paths, fps)
    r.info(fps)
    await flush(100)
    expect(askedOfTheSession()).toEqual([])
  })

  it('a browser that cannot say, or whose answer fails, has made no claim', async () => {
    const target = { codec: 'hev1.1.6.L153.B0', width: 1920, height: 1080, fps: 120 }
    decodingInfo.mockRejectedValueOnce(new TypeError('no such type'))
    expect(await askDecodeClaim(target)).toBeNull()
    decodingInfo.mockResolvedValueOnce(undefined as never)
    expect(await askDecodeClaim(target)).toBeNull()
    expect(await askDecodeClaim(target)).toEqual(aboveSixty)
    vi.stubGlobal('navigator', {})
    expect(await askDecodeClaim(target)).toBeNull()
  })

  it('a browser that says "not smooth" runs on as it was: no cell greyed, nothing sent, no new request (D35b: not now)', async () => {
    aboveSixty = { supported: false, smooth: false, powerEfficient: false }
    const r = makeRig()
    await live(r)
    const page = () => ({
      cells: JSON.stringify(r.rc.cellVerdicts.value),
      hw: r.rc.viewerDecodeHw.value,
      asked: r.sentOf('rc:session.request').length,
      // The clock's own ticks go on, plan or no plan.
      told: r.ch('control').sent.filter((s) => s.m.t !== 'rc:clock').length,
      workers: FakeWorker.all.length,
      active: r.rc.dcActive.value,
    })
    const before = page()
    r.plan(1, R12, 144)
    r.info(144)
    await flush(3_000)
    expect(askedOfTheSession()).toHaveLength(1)
    expect(page()).toEqual(before)
    expect(r.w().terminated).toBe(false)
  })
})

describe('R12 (N4) — input to photon under continuous motion, through the coalescer', () => {
  /** `roomlerd probe-target`'s pad, in the host's pixels: which cell a move
   *  lands on, or null off the pad. */
  const cellOf = (m: Msg): number | null => {
    const x = Math.round(m.x * (HOST.w - 1))
    const y = Math.round(m.y * (HOST.h - 1))
    if (x < HOST.w - 144 || x >= HOST.w || y < HOST.h - 80 || y >= HOST.h - 48) return null
    return Math.floor((x - (HOST.w - 144)) / 9) + 1
  }

  /** Runs `ms` of the bench. Every frame shows the cell of the newest move
   *  that reached the host, and is painted `paint` ms after it. */
  async function run(r: Rig, ms: number, paint: number) {
    let read = 0
    let shown = 0
    for (let t = 0; t < ms; t++) {
      await flush(1)
      const all = r.moves()
      for (; read < all.length; read++) {
        const cell = cellOf(all[read]!.m)
        expect(cell, 'a move off the pad').not.toBeNull()
        if (cell === shown) continue
        shown = cell!
        r.w().say({ type: 'bench-probe', seq: shown, paintedAt: performance.timeOrigin + all[read]!.at + paint })
      }
      if (t % 1_000 === 999) r.w().second()
    }
  }

  it.each([
    [120, 4],
    [144, 3],
    [60, 8],
  ])('at %i a 500 Hz motion goes out %i ms apart, and a move is timed from when it was made', async (fps, gap) => {
    localStorage.setItem('roomler-rc-bench', 'motion:500')
    const r = makeRig()
    await live(r)
    r.plan(1, R12, fps)
    r.info(fps)
    await flush(100)
    const from = r.moves().length
    await run(r, 4_000, 40)
    const at = r.moves().slice(from).map((s) => s.at)
    // Continuous: a move every gap, four seconds long.
    expect(at.length).toBeGreaterThan((4_000 / gap) * 0.95)
    expect(new Set(at.slice(1).map((t, i) => Math.round((t - at[i]!) * 100) / 100))).toEqual(new Set([gap]))
    r.rc.disconnect()
    const [rec] = r.l4()
    expect(rec!.n).toBeGreaterThanOrEqual(12)
    expect(rec!.lost).toBe(0)
    // The paint came 40 ms after the move went out. What is on top is the
    // coalescer's wait, which `target` never pays: under the gap, and not nothing.
    const waits = (rec!.rtt_ms as number[]).map((v) => v - 40)
    expect(Math.min(...waits)).toBeGreaterThanOrEqual(-0.01)
    expect(Math.max(...waits)).toBeGreaterThan(0)
    expect(Math.max(...waits)).toBeLessThanOrEqual(gap)
    expect(rec).toMatchObject({ motion_hz: 500, input_gap_ms: gap })
    expect(rec!.motion_made_hz).toBeGreaterThanOrEqual(490)
    expect(Math.abs(rec!.moves_hz - 1_000 / gap)).toBeLessThan(10)
  })

  it('no two moves in a row are the same place, so the host moves its pointer each time', async () => {
    localStorage.setItem('roomler-rc-bench', 'motion:500')
    const r = makeRig()
    await live(r)
    r.plan(1, R12, 120)
    r.info(120)
    await run(r, 1_000, 40)
    const places = r.moves().map((s) => `${s.m.x},${s.m.y}`)
    expect(places.length).toBeGreaterThan(100)
    expect(places.filter((p, i) => i > 0 && p === places[i - 1])).toEqual([])
  })

  it("the record says what this browser claims of the stream it timed", async () => {
    aboveSixty = { supported: true, smooth: false, powerEfficient: true }
    localStorage.setItem('roomler-rc-bench', 'motion:500')
    const r = makeRig()
    await live(r)
    r.plan(1, R12, 120)
    r.info(120)
    await run(r, 1_000, 40)
    r.rc.disconnect()
    expect(r.l4()[0]).toMatchObject({ target_fps: 120, mc_smooth: false, mc_efficient: true })
  })

  it('ends with its input channel, and a session with no INPUT sends none', async () => {
    localStorage.setItem('roomler-rc-bench', 'motion:500')
    const r = makeRig()
    await live(r)
    r.plan(1, R12, 120)
    r.info(120)
    await run(r, 500, 40)
    expect(r.moves().length).toBeGreaterThan(50)
    r.rc.inputGranted.value = false
    const granted = r.moves().length
    await flush(500)
    expect(r.moves()).toHaveLength(granted)
    r.rc.inputGranted.value = true
    await flush(100)
    expect(r.moves().length).toBeGreaterThan(granted)
    r.ch('input').close()
    const n = r.moves().length
    await flush(500)
    expect(r.moves()).toHaveLength(n)
  })

  it('`target` still writes past the coalescer, one move a probe', async () => {
    localStorage.setItem('roomler-rc-bench', 'target')
    const r = makeRig()
    await live(r)
    r.plan(1, R12, 120)
    r.info(120)
    await run(r, 2_000, 40)
    r.rc.disconnect()
    const [rec] = r.l4()
    expect(rec!.n).toBeLessThanOrEqual(8)
    expect(new Set(rec!.rtt_ms)).toEqual(new Set([40]))
    expect(rec).not.toHaveProperty('motion_hz')
    expect(rec).not.toHaveProperty('input_gap_ms')
  })
})
