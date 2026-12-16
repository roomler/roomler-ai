// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-148 P4b-6 step 6b — a decode stall, or a decoder failing past R1's budget,
// restarts the viewer's decode path in place, keeping the peer, the consent and
// the input channel, and the media watchdog tells it from a dead transport,
// which still re-creates the session.
//
// Through the real composable, on a data-channel session: the peer is a fake
// `RTCPeerConnection`, the socket the WS store with its I/O stubbed, and the
// decode worker a fake that answers as the real one does: `decoder-configured`
// at its start, the moved channels' arrival, and to `restart-decode` one
// `request-keyframe` and `decode-restarted` with its whole key frame counts.
// Each second of a stall is one `stats` window from it (bytes on, no frame
// out), then the watchdog's tick. Every cell runs both ways the page delivers
// the video channels (R-13). The pure rules are in `rcDecodeRestart.spec.ts`,
// the worker's half in `workers/rcDcWorkerDeadline.spec.ts`.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import { decodeErrorStage, decodeErrorWireMessage, useRemoteControl } from '@/composables/useRemoteControl'
import { rememberCellFailure, rememberedCellFailures } from '@/composables/videoCells'
import type { Agent, AgentCapabilities } from '@/stores/agents'
import { useWsStore } from '@/stores/ws'

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const S1 = '69f0000000000000000000d1'
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES | RECORD'
const DC = 'data-channel-vp9-444'
/** Today's line when the watchdog re-creates a stalled session. */
const RECREATE = 'keyframe probe unanswered — re-creating session'

/** A device that sends VP9 over the data channel with chunk framing: the auto
 *  rank's pick on the default dial (`useRemoteControl.videoDeadline.spec.ts`). */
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
    video: ['chunk-framing'],
  } as unknown as AgentCapabilities
}

class FakeChannel {
  readyState: 'connecting' | 'open' | 'closing' | 'closed' = 'connecting'
  binaryType = 'blob'
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onmessage: ((ev: { data: unknown }) => void) | null = null
  readonly sent: unknown[] = []
  constructor(readonly label: string) {}
  send(d: unknown) {
    this.sent.push(d)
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
  closed = false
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
  /** No RTP: on a data-channel session the picture is the worker's alone. */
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
    this.closed = true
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

type Msg = Record<string, any>

/** The decode worker, answering as `rc-dc-worker.ts` does. */
class FakeWorker {
  static all: FakeWorker[] = []
  readonly posts: Msg[] = []
  onmessage: ((ev: MessageEvent) => void) | null = null
  terminated = false
  /** Its whole key frame counts, `[video-bytes, video-deadline]`. */
  kf: [number, number] = [0, 0]
  /** Frames out of its decoder, from the session's start. */
  frames = 1
  bytes = 0
  /** Restarts since its last frame out. */
  restarts = 0
  constructor() {
    FakeWorker.all.push(this)
  }
  postMessage(msg: Msg) {
    this.posts.push(msg)
    const later = (m: Msg) => setTimeout(() => this.say(m), 0)
    if (msg.type === 'init-canvas') later({ type: 'decoder-configured', codec: msg.codec, pref: 'no-preference', colorSpace: null })
    if (msg.type === 'video-channel') later({ type: 'video-channel-attached' })
    // #5043 (`rc.connect` v4) — the page's ask for the counts, answered as they stand.
    if (msg.type === 'counts') later({ type: 'dc-counts', bytes: this.bytes, kf: [...this.kf] })
    if (msg.type === 'restart-decode') {
      this.restarts++
      later({ type: 'request-keyframe' })
      later({ type: 'decode-restarted', attempt: this.restarts, framesDecoded: this.frames, kfWhole: [...this.kf] })
    }
  }
  say(data: Msg) {
    if (!this.terminated) this.onmessage?.({ data } as MessageEvent)
  }
  terminate() {
    this.terminated = true
  }
  of(type: string) {
    return this.posts.filter((p) => p.type === type)
  }
  /** One stats window: bytes on (unless `bytes` is false), and its counts as they stand. */
  stats(bytes = true) {
    if (bytes) this.bytes += 10_000
    this.say({ type: 'stats', fps: 0, bytesReceivedTotal: this.bytes, framesDecodedTotal: this.frames, kf: [...this.kf] })
  }
  /** A frame out of the decoder. */
  paint() {
    this.frames++
    this.restarts = 0
  }
}

class FakeOffscreenCanvas {
  constructor(
    public width: number,
    public height: number,
  ) {}
}

function makeRig(c: AgentCapabilities = caps()) {
  setActivePinia(createPinia())
  const ws = useWsStore()
  const sent: Msg[] = []
  const handlers = new Map<string, Set<(m: any) => void>>()
  ws.sendRaw = (m: unknown) => {
    sent.push(m as Msg)
  }
  ws.onRcMessage = (t: string, h: (m: any) => void) => {
    let s = handlers.get(t)
    if (!s) {
      s = new Set()
      handlers.set(t, s)
    }
    s.add(h)
    return () => {
      handlers.get(t)?.delete(h)
    }
  }
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  globalThis.fetch = vi.fn(async () => ({})) as unknown as typeof fetch
  const agent = ref({ id: AGENT, capabilities: c } as unknown as Agent)
  const rc = useRemoteControl(agent, { userId: () => null })
  const pc = () => FakePc.all[FakePc.all.length - 1]!
  const ch = (label: string) => pc().channels.find((c) => c.label === label)!
  return {
    rc,
    sent,
    deliver(m: Msg) {
      for (const h of [...(handlers.get(m.t) ?? [])]) h(m)
    },
    pc,
    ch,
    w: () => FakeWorker.all[FakeWorker.all.length - 1]!,
    sentOf: (t: string) => sent.filter((m) => m.t === t),
    /** What the page sent the agent on this session's `control` channel, by `t`. */
    controlOf: (t: string) =>
      ch('control')
        .sent.map((s) => JSON.parse(s as string) as Msg)
        .filter((m) => m.t === t),
  }
}
type Rig = ReturnType<typeof makeRig>

async function flush(ms = 0) {
  await vi.advanceTimersByTimeAsync(ms)
}

/** A live data-channel session, its control and input channels open; with
 *  `painted`, its first frame out and a tick that counted it, so the next
 *  frameless tick is the stall's first. */
async function live(painted = true): Promise<Rig> {
  const r = makeRig()
  await r.rc.connect(AGENT, PERMS, false, TENANT)
  r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
  r.deliver({ t: 'rc:ready', session_id: S1 })
  await flush()
  r.deliver({ t: 'rc:sdp.answer', session_id: S1, sdp: 'v=0\r\n' })
  await flush()
  r.pc().setState('connected')
  r.ch('control').open()
  r.ch('input').open()
  await flush(1_000)
  expect(r.rc.phase.value).toBe('connected')
  expect(r.rc.dcActive.value).toBe(true)
  if (painted) {
    r.w().say({ type: 'first-frame', width: 1920, height: 1080 })
    r.w().stats()
    await flush(1_000)
  }
  return r
}

/** `n` seconds of a stall: a stats window (bytes on unless `bytes` is false,
 *  no frame out), then the watchdog's tick. */
async function stall(r: Rig, n: number, bytes = true) {
  for (let i = 0; i < n; i++) {
    r.w().stats(bytes)
    await flush(1_000)
  }
}

/** The worker's answer to a restart the last tick asked for. The fake answers
 *  in a 0 ms timer, which fake timers put 1 ms on when it is set while they
 *  run a timer, as the tick is: past the end of the stall second it came in. */
async function answer() {
  await flush(1)
}

let warn: { mock: { calls: unknown[][] } }
/** Every console.warn line, its arguments joined as the console shows them. */
const lines = () => warn.mock.calls.map((args) => args.map(String).join(' '))
const cellOf = () => [...rememberedCellFailures(AGENT, navigator.userAgent)]

beforeAll(() => {
  ;(globalThis as unknown as { VideoDecoder: unknown }).VideoDecoder = {
    isConfigSupported: async (config: { codec: string }) => ({ supported: true, config }),
  }
  Object.defineProperty(navigator, 'mediaCapabilities', {
    configurable: true,
    value: { decodingInfo: async () => ({ supported: true, smooth: true, powerEfficient: true }) },
  })
})
beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  localStorage.clear()
  // No loopback probe: the page would fetch 127.0.0.1 for a relay.
  localStorage.setItem('roomler-rc-local-relay', '0')
  vi.stubGlobal('RTCPeerConnection', FakePc)
  vi.stubGlobal('Worker', FakeWorker)
  vi.stubGlobal('OffscreenCanvas', FakeOffscreenCanvas)
  FakePc.all = []
  FakeWorker.all = []
  warn = vi.spyOn(console, 'warn').mockImplementation(() => {})
  vi.spyOn(console, 'info').mockImplementation(() => {})
})
afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  localStorage.clear()
})

describe('FR-148 P4b-6 step 6b — rc:decode-error names the restart', () => {
  it('a restart in place is stage restart on the wire, which an agent of today reads as other', () => {
    expect(decodeErrorStage('decode-restarted')).toBe('restart')
    expect(decodeErrorWireMessage('vp9-444', 'decode-restarted', 'attempt 2, why stall', 'vp09.01.10.08')).toEqual({
      t: 'rc:decode-error',
      stage: 'restart',
      path: 'vp9-444',
      codec: 'vp09.01.10.08',
      error: 'attempt 2, why stall',
    })
    // Every other spelling is as before.
    expect(decodeErrorStage('decoder-configure-error')).toBe('configure')
    expect(decodeErrorStage('decode-recovering')).toBe('decode')
  })
})

const RELAYED = 'the channels relayed by the page'
const MOVED = 'the channels moved into the worker'

describe.each([RELAYED, MOVED])('FR-148 P4b-6 step 6b — the decode path restarts in place, %s', (mode) => {
  beforeEach(() => {
    if (mode === MOVED) localStorage.setItem('roomler-rc-dc-worker', '1')
  })

  /** The session as the restart must leave it: the same peer, worker and
   *  channels, all open, and nothing said to the server. */
  function kept(r: Rig, w: FakeWorker) {
    expect(r.sentOf('rc:terminate')).toEqual([])
    expect(r.pc().closed).toBe(false)
    expect(FakePc.all).toHaveLength(1)
    expect(r.ch('input').readyState).toBe('open')
    expect(r.ch('control').readyState).toBe('open')
    expect(r.rc.phase.value).toBe('connected')
    expect(r.rc.dcActive.value).toBe(true)
    expect(r.w()).toBe(w)
    expect(w.terminated).toBe(false)
    expect(w.of('close')).toEqual([])
  }

  it('cell 2: tick 10 of a decode stall restarts the decode path and sends no rc:terminate', async () => {
    const r = await live()
    const w = r.w()
    await stall(r, 9)
    // Tick 6's probe, as before.
    expect(r.controlOf('rc:keyframe')).toHaveLength(1)
    expect(w.of('restart-decode')).toEqual([])
    await stall(r, 1)
    expect(r.sentOf('rc:terminate')).toEqual([])
    expect(w.of('restart-decode')).toEqual([{ type: 'restart-decode', why: 'stall' }])
    kept(r, w)
    await answer()
    expect(lines()).toContain('[rc] vp9-444 decode path restarted in place - attempt 1, why stall, bytes moving, pc connected')
    expect(r.controlOf('rc:decode-error')).toEqual([
      { t: 'rc:decode-error', stage: 'restart', path: 'vp9-444', codec: w.of('init-canvas')[0]!.codec, error: 'attempt 1, why stall' },
    ])
    // The worker's key-frame ask went to the agent.
    expect(r.controlOf('rc:keyframe')).toHaveLength(2)
    // Ticks past 10 no longer re-create on their own while the ladder runs.
    await stall(r, 1)
    kept(r, w)
    expect(lines().filter((l) => l.includes(RECREATE))).toEqual([])
    if (mode === RELAYED) {
      // The page relays the channel to the same worker as before the restart.
      const buf = new ArrayBuffer(16)
      r.ch('video-bytes').onmessage!({ data: buf })
      expect(w.of('chunk').at(-1)).toMatchObject({ type: 'chunk', bytes: buf })
    }
  })

  it("cell 3: a decoder failing past R1's budget on a data-channel session keeps the path and restarts it in place", async () => {
    const r = await live()
    const w = r.w()
    w.say({ type: 'decoder-error', error: 'Decoding error.' })
    await flush()
    expect(lines().filter((l) => l.includes('auto-fallback to <video>'))).toEqual([])
    kept(r, w)
    expect(w.of('restart-decode')).toEqual([{ type: 'restart-decode', why: 'error' }])
    // FR-132 — the error is counted on the agent once, and the restart after it.
    expect(r.controlOf('rc:decode-error').map((m) => [m.stage, m.error])).toEqual([
      ['decode', 'Decoding error.'],
      ['restart', 'attempt 1, why error'],
    ])
    expect(lines()).toContain('[rc] vp9-444 decode path restarted in place - attempt 1, why error, bytes moving, pc connected')
    // A decode() that throws on the restarted decoder waits for the ladder's next step, 2 s on.
    w.say({ type: 'decode-error', error: 'A key frame is required' })
    await stall(r, 1)
    expect(w.of('restart-decode')).toHaveLength(1)
    await stall(r, 1)
    expect(w.of('restart-decode').map((m) => m.why)).toEqual(['error', 'error'])
    kept(r, w)
  })

  it('cell 4: decoder-configure-error after the first frame joins the ladder', async () => {
    const r = await live()
    const w = r.w()
    const configureError = { type: 'decoder-configure-error', codec: w.of('init-canvas')[0]!.codec, error: 'Unsupported configuration' }
    w.say(configureError)
    await flush()
    kept(r, w)
    expect(w.of('restart-decode')).toEqual([{ type: 'restart-decode', why: 'error' }])
    expect(r.controlOf('rc:decode-error').map((m) => m.stage)).toEqual(['configure', 'restart'])
    // The new decoder's configure() fails too: each restart on the ladder,
    // and the three, each fed a key frame, are the codec verdict (R-12).
    for (const wait of [2, 4]) {
      w.kf[0]++
      w.say(configureError)
      await stall(r, wait)
    }
    expect(w.of('restart-decode').map((m) => m.why)).toEqual(['error', 'error', 'error'])
    w.kf[0]++
    await stall(r, 7)
    expect(cellOf()).toEqual([])
    await stall(r, 1)
    expect(cellOf()).toHaveLength(1)
    expect(lines().filter((l) => l.includes('decoder cannot take this stream'))).toHaveLength(1)
  })

  it('cell 6: three restarts each fed a whole key frame with no frame out take the ban path', async () => {
    const r = await live()
    const w = r.w()
    const codec = w.of('init-canvas')[0]!.codec
    await stall(r, 10)
    // A whole key frame lands after each restart, on either channel; no frame comes out.
    w.kf[0]++
    await stall(r, 2)
    w.kf[1]++
    await stall(r, 4)
    w.kf[0]++
    expect(w.of('restart-decode')).toHaveLength(3)
    await stall(r, 7)
    kept(r, w)
    expect(cellOf()).toEqual([])
    await stall(r, 1)
    // Tick 24: the verdict, which bans the cell as a failure before the first frame does.
    const [cell] = cellOf()
    expect(cell).toMatch(/^vp9:yuv4(20|44)$/)
    expect(lines()).toContain(
      `[rc] vp9-444 decoder cannot take this stream (${cell}, ${codec}) - ${cell} banned for this page, renegotiating`,
    )
    expect(lines().filter((l) => l.includes(RECREATE))).toEqual([])
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
    expect(FakePc.all[0]!.closed).toBe(true)
    expect(w.terminated).toBe(true)
    // And renegotiates: every request after the verdict asks for another
    // cell (with no answer from a server, the page asks again at 4 s). The
    // verdict covers its own cell only (#5043): the codec's other chroma is
    // another decoder path, so the redial runs it.
    await flush(5_000)
    const requests = r.sentOf('rc:session.request')
    expect(requests.length).toBeGreaterThanOrEqual(2)
    expect([requests[0]!.preferred_transport, requests[0]!.chroma_pref]).toEqual([DC, 'yuv444'])
    expect(cell).toBe('vp9:yuv444')
    for (const q of requests.slice(1)) expect([q.preferred_transport, q.chroma_pref]).toEqual([DC, 'yuv420'])
  })

  it('cell 7: restarts whose key frames never land whole hand over to the re-create after 3', async () => {
    const r = await live()
    const w = r.w()
    await stall(r, 23)
    expect(w.of('restart-decode')).toHaveLength(3)
    kept(r, w)
    await stall(r, 1)
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
    expect(FakePc.all[0]!.closed).toBe(true)
    expect(lines()).toContain('[rc] media stalled 24 s, 3 restarts in place, 0 fed a whole key frame — re-creating session')
    expect(cellOf()).toEqual([])
  })

  it('cell 8: a mixed run of three restarts hands over to the re-create', async () => {
    const r = await live()
    const w = r.w()
    await stall(r, 10)
    w.kf[1]++
    await stall(r, 13)
    kept(r, w)
    await stall(r, 1)
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
    expect(lines()).toContain('[rc] media stalled 24 s, 3 restarts in place, 1 fed a whole key frame — re-creating session')
    expect(cellOf()).toEqual([])
  })

  it('cell 9: a frame out resets the ladder and both counts', async () => {
    const r = await live()
    const w = r.w()
    await stall(r, 12)
    expect(w.of('restart-decode')).toHaveLength(2)
    // A frame out, after two restarts that were fed nothing.
    w.paint()
    await stall(r, 1)
    // A new stall: nothing at what was the old ladder's step, its restart at its own tick 10.
    await stall(r, 9)
    expect(w.of('restart-decode')).toHaveLength(2)
    await stall(r, 1)
    expect(w.of('restart-decode')).toHaveLength(3)
    await answer()
    expect(lines().filter((l) => l.includes('decode path restarted in place - attempt 1, why stall'))).toHaveLength(2)
    // Three restarts, each fed: the verdict, which the two before the frame would have made a mixed run.
    w.kf[0]++
    await stall(r, 2)
    w.kf[0]++
    await stall(r, 4)
    w.kf[0]++
    await stall(r, 7)
    kept(r, w)
    await stall(r, 1)
    expect(cellOf()).toHaveLength(1)
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
  })

  // Bytes read as stopped once the worker's count has not grown for 3 s, at
  // tick 13; the peer and `control` at the next tick, 11.
  it.each([
    ['bytes stop', 13, 2, (_r: Rig): void => {}, false],
    ['pc leaves connected', 11, 1, (r: Rig): void => r.pc().setState('disconnected'), true],
    ['control closes', 11, 1, (r: Rig): void => void (r.ch('control').readyState = 'closing'), true],
  ] as const)(
    'cell 10: a stall that turns transport mid-ladder re-creates at once (%s)',
    async (_what, at, restarts, turn, bytes) => {
      const r = await live()
      const w = r.w()
      await stall(r, 10)
      expect(w.of('restart-decode')).toHaveLength(1)
      turn(r)
      await stall(r, at - 11, bytes)
      expect(r.sentOf('rc:terminate')).toEqual([])
      await stall(r, 1, bytes)
      expect(r.sentOf('rc:terminate')).toHaveLength(1)
      expect(w.of('restart-decode')).toHaveLength(restarts)
      expect(FakePc.all[0]!.closed).toBe(true)
      expect(lines().filter((l) => l.includes('re-creating session'))).toHaveLength(1)
      expect(cellOf()).toEqual([])
    },
  )

  // ── Guard cells: green on 6a and after ──────────────────────────────────

  // The state as the watchdog reads it, its event not yet come: the peer's own
  // `disconnected` fuse, and `control`'s close handler, re-create on their own.
  it.each([
    ['no bytes', (_r: Rig): void => {}, false],
    ['pc not connected', (r: Rig): void => void (r.pc().connectionState = 'connecting'), true],
    ['control closed', (r: Rig): void => void (r.ch('control').readyState = 'closing'), true],
  ] as const)(
    'guard: a stall with %s re-creates at tick 10 through teardown, pc closed and input closed (R15, R21)',
    async (_what, turn, bytes) => {
      const r = await live()
      const w = r.w()
      turn(r)
      await stall(r, 9, bytes)
      expect(r.sentOf('rc:terminate')).toEqual([])
      await stall(r, 1, bytes)
      expect(r.sentOf('rc:terminate')).toHaveLength(1)
      expect(w.of('restart-decode')).toEqual([])
      expect(lines().filter((l) => l.includes(RECREATE))).toHaveLength(1)
      expect(FakePc.all[0]!.closed).toBe(true)
      expect(FakePc.all[0]!.channels.find((c) => c.label === 'input')!.readyState).toBe('closed')
      expect(w.terminated).toBe(true)
    },
  )

  it.each([
    ['rc:media-unavailable', { t: 'rc:media-unavailable', code: 'no_display', hint: '' }],
    ['a consent wait', { t: 'rc:media-waiting', for: 'person_at_screen', waits_ms: 60_000, hint: '' }],
  ] as const)('guard: %s holds the count at 0: no probe, no restart, no re-create', async (_what, said) => {
    const r = await live()
    const w = r.w()
    r.ch('control').onmessage!({ data: JSON.stringify(said) })
    await stall(r, 30)
    expect(r.controlOf('rc:keyframe')).toEqual([])
    expect(w.of('restart-decode')).toEqual([])
    expect(r.sentOf('rc:terminate')).toEqual([])
  })

  it('guard: a failure before the first frame bans the cell and renegotiates', async () => {
    const r = await live(false)
    const w = r.w()
    w.say({ type: 'decoder-error', error: 'Unsupported configuration' })
    await flush()
    expect(w.of('restart-decode')).toEqual([])
    expect(w.terminated).toBe(true)
    // The one rank bans the cell, not its codec (#5043).
    expect(cellOf()).toEqual(['vp9:yuv444'])
    expect(lines()).toContain('[rc] vp9:yuv444 banned for this page (decoder failed before first frame) - reconnecting on the next-best transport')
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
  })

  it('guard: with roomler-rc-decode-recover=0 the watchdog re-creates at tick 10 whatever moves', async () => {
    localStorage.setItem('roomler-rc-decode-recover', '0')
    const r = await live()
    const w = r.w()
    await stall(r, 9)
    expect(r.sentOf('rc:terminate')).toEqual([])
    await stall(r, 1)
    expect(r.sentOf('rc:terminate')).toHaveLength(1)
    expect(lines().filter((l) => l.includes(RECREATE))).toHaveLength(1)
    expect(w.of('restart-decode')).toEqual([])
  })

  it('guard: with roomler-rc-decode-recover=0 an error after the first frame stops the path, as before', async () => {
    localStorage.setItem('roomler-rc-decode-recover', '0')
    const r = await live()
    const w = r.w()
    w.say({ type: 'decoder-error', error: 'Decoding error.' })
    await flush()
    expect(lines().filter((l) => l.includes('auto-fallback to <video>'))).toHaveLength(1)
    expect(w.of('restart-decode')).toEqual([])
    expect(w.terminated).toBe(true)
    expect(r.rc.dcActive.value).toBe(false)
    expect(r.sentOf('rc:terminate')).toEqual([])
  })
})

// #5043 — `rc.connect` v4: an attempt that never painted says why it ended,
// how the watchdog classed its stall, and what its data channel delivered to
// the decode worker. #5043's attempts 4 and 5 were re-created at the 10th
// second with nothing in their records to tell a decoder that held frames
// from bytes that never came.
describe('#5043 — rc.connect v4 says why an attempt that never painted ended', () => {
  /** Every `rc.connect` record the page posted, oldest first. */
  const records = () =>
    (globalThis.fetch as unknown as { mock: { calls: unknown[][] } }).mock.calls
      .filter((c) => c[0] === '/api/log/browser')
      .map((c) => JSON.parse(String((c[1] as RequestInit).body)).lines[0].fields as Msg)

  it('bytes that stop: tick 10 re-creates it as a transport stall, and the record says so and what came', async () => {
    const r = await live(false)
    // Nothing out of the decoder: the session never painted.
    r.w().frames = 0
    r.w().stats()
    await flush(1_000)
    for (let i = 0; i < 14 && records().length === 0; i++) await stall(r, 1, false)
    const [f] = records()
    expect(f).toBeDefined()
    expect([f!.v, f!.outcome, f!.stall, f!.recreate, f!.dc_bytes, f!.dc_kf]).toEqual([
      4,
      'retried',
      'transport',
      'stall',
      10_000,
      0,
    ])
  })

  it('a decoder that fails before its first frame: the record says decoder_failed, and what came', async () => {
    const r = await live(false)
    r.w().frames = 0
    r.w().stats()
    await flush(1)
    r.w().say({ type: 'decoder-error', error: 'Unsupported configuration' })
    await flush()
    const [f] = records()
    expect(f).toBeDefined()
    // Its stall, if the watchdog had counted a second of one, is that second's class.
    expect([f!.outcome, f!.recreate, f!.dc_bytes]).toEqual(['retried', 'decoder_failed', 10_000])
  })

  it('bytes that move with no frame out, each restart fed a whole key frame: the verdict, a decode stall', async () => {
    const r = await live(false)
    const w = r.w()
    w.frames = 0
    for (let i = 0; i < 40 && records().length === 0; i++) {
      const asked = w.of('restart-decode').length
      await stall(r, 1)
      if (w.of('restart-decode').length > asked) {
        await answer()
        w.kf[0]++
      }
    }
    const [f] = records()
    expect(f).toBeDefined()
    expect([f!.outcome, f!.stall, f!.recreate, f!.dc_kf]).toEqual(['retried', 'decode', 'codec_verdict', 3])
    expect(f!.dc_bytes).toBeGreaterThan(0)
  })
  // #5045's review, M1: the counts come from more than the worker's stats,
  // which go out at most once a second and only on a chunk or a frame.
  it('a painted attempt: the record carries the counts its first frame says, a whole key frame among them', async () => {
    const r = await live(false)
    r.w().say({ type: 'first-frame', width: 1920, height: 1080, bytes: 52_000, kf: [1, 0] })
    await flush()
    const [f] = records()
    expect(f).toBeDefined()
    expect([f!.outcome, f!.dc_bytes, f!.dc_kf]).toEqual(['first_frame', 52_000, 1])
  })

  it("bytes that stop between two stats windows: the record carries the burst's tail, by the page's ask", async () => {
    const r = await live(false)
    const w = r.w()
    w.frames = 0
    // The worker's one stats window, then the rest of the burst, a key frame
    // whole among it, and nothing after it: the real worker posts no stats
    // without a chunk or a frame, so only the page's ask can hear the tail.
    w.stats()
    await flush(1)
    w.bytes += 6_500
    w.kf = [1, 0]
    for (let i = 0; i < 14 && records().length === 0; i++) await flush(1_000)
    const [f] = records()
    expect(f).toBeDefined()
    expect([f!.outcome, f!.stall, f!.recreate, f!.dc_bytes, f!.dc_kf]).toEqual(['retried', 'transport', 'stall', 16_500, 1])
  })

  it('a data-channel path that counted nothing reads 0; absent is an attempt with no such path', async () => {
    const r = await live(false)
    r.w().frames = 0
    for (let i = 0; i < 14 && records().length === 0; i++) await flush(1_000)
    const [f] = records()
    expect(f).toBeDefined()
    expect([f!.outcome, f!.recreate, f!.dc_bytes, f!.dc_kf]).toEqual(['retried', 'stall', 0, 0])
  })

  // #5045's review, m2: each attempt says its own, and a painted one says no class.
  it('each attempt says its own: a stalled one with bytes, then one its signalling bound abandons', async () => {
    const r = await live(false)
    r.w().frames = 0
    r.w().stats()
    for (let i = 0; i < 14 && records().length === 0; i++) await stall(r, 1, false)
    expect(records()[0]).toMatchObject({ outcome: 'retried', recreate: 'stall', stall: 'transport', dc_bytes: 10_000 })
    // The redial's request goes out, and nothing answers it.
    for (let i = 0; i < 180 && records().length < 2; i++) await flush(1_000)
    const f = records()[1]
    expect(f).toBeDefined()
    expect(f).toMatchObject({ outcome: 'abandoned', recreate: 'signalling_bound', dc_bytes: 0 })
    expect(f).not.toHaveProperty('stall')
  })

  it('an attempt that paints after stalled ticks records neither a class nor a reason', async () => {
    const r = await live(false)
    r.w().frames = 0
    await stall(r, 2)
    r.w().say({ type: 'first-frame', width: 1920, height: 1080 })
    await flush()
    const [f] = records()
    expect(f).toBeDefined()
    expect(f!.outcome).toBe('first_frame')
    expect(f).not.toHaveProperty('stall')
    expect(f).not.toHaveProperty('recreate')
  })

  // #5045's review, n8: where the classifier stops running mid-attempt, its
  // last class goes with it, so the re-create cannot carry an earlier tick's.
  it("a data-channel path stopped mid-attempt by the device's plan: the re-create at tick 10 carries no class", async () => {
    const r = await live(false)
    r.w().frames = 0
    r.w().stats()
    // Bytes that stop, so the classifier has a class by the fourth second.
    await stall(r, 4, false)
    // The device sends over the track: the page shows `<video>` and stops the path.
    r.ch('control').onmessage!({
      data: JSON.stringify({ t: 'rc:media-plan', epoch: 1, transport: 'webrtc', codec: 'h264', ladder: [] }),
    })
    expect(r.rc.dcActive.value).toBe(false)
    for (let i = 0; i < 20 && records().length === 0; i++) await flush(1_000)
    const [f] = records()
    expect(f).toBeDefined()
    expect(f).toMatchObject({ outcome: 'retried', recreate: 'stall' })
    expect(f).not.toHaveProperty('stall')
  })

  // #5045's review, n7: a path whose setup fails returns no worker, so the
  // attempt has no data-channel path and its record carries no count.
  it('a data-channel path whose channel cannot be made is no path: the record carries no count, not 0', async () => {
    const make = FakePc.prototype.createDataChannel
    vi.spyOn(FakePc.prototype, 'createDataChannel').mockImplementation(function (this: FakePc, label: string) {
      if (label === 'video-bytes') throw new Error('no channel')
      return make.call(this, label)
    })
    const r = makeRig()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id: S1 })
    await flush()
    r.deliver({ t: 'rc:sdp.answer', session_id: S1, sdp: 'v=0\r\n' })
    await flush()
    r.pc().setState('connected')
    r.ch('control').open()
    r.ch('input').open()
    await flush(1_000)
    expect(r.rc.phase.value).toBe('connected')
    expect(r.rc.dcActive.value).toBe(false)
    for (let i = 0; i < 20 && records().length === 0; i++) await flush(1_000)
    const [f] = records()
    expect(f).toBeDefined()
    expect(f).toMatchObject({ outcome: 'retried', recreate: 'stall' })
    expect(f).not.toHaveProperty('dc_bytes')
    expect(f).not.toHaveProperty('dc_kf')
  })
})

// #5043 — a failed cell is that cell, on this page and across page loads. The
// device above is the issue's host class: VP9 (libvpx, both chromas) is its
// only data-channel codec, and OpenH264 serves the RTP track. Each chroma of a
// codec is its own decoder path (Android's Chrome: VP9 profile 0 on the
// platform's decoder, profile 1 in software), so a 4:2:0 failure must not take
// 4:4:4 with it, and a 4:4:4 failure must not take 4:2:0 (cell 6 above).
describe('#5043 — a failure covers its own cell, remembered or banned on this page', () => {
  /** Connect and bring the session up to its data channel, before any frame. */
  async function upTo(r: Rig) {
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id: S1 })
    await flush()
    r.deliver({ t: 'rc:sdp.answer', session_id: S1, sdp: 'v=0\r\n' })
    await flush()
    r.pc().setState('connected')
    r.ch('control').open()
    r.ch('input').open()
    await flush(1_000)
    expect(r.rc.dcActive.value).toBe(true)
  }

  it('a VP9 4:2:0 failure remembered on an earlier visit: connect runs VP9 4:4:4, and the picker greys 4:2:0 only', async () => {
    rememberCellFailure(AGENT, 'vp9', 'yuv420', navigator.userAgent)
    const r = makeRig()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    const [q] = r.sentOf('rc:session.request')
    expect([q!.preferred_transport, q!.chroma_pref]).toEqual([DC, 'yuv444'])
    expect(r.rc.cellVerdicts.value.vp9.yuv420).toMatchObject({ ok: false, reason: 'failedBefore' })
    expect(r.rc.cellVerdicts.value.vp9.yuv444.ok).toBe(true)
  })

  it('a VP9 4:2:0 decoder that fails before its first frame: the redial runs VP9 4:4:4, and says why', async () => {
    const r = makeRig()
    r.rc.codecChoice.value = 'vp9-420'
    await upTo(r)
    const first = r.sentOf('rc:session.request')
    expect(first.map((q) => [q.preferred_transport, q.chroma_pref])).toEqual([[DC, 'yuv420']])
    r.w().say({ type: 'decoder-error', error: 'Unsupported configuration' })
    await flush(5_000)
    expect(cellOf()).toEqual(['vp9:yuv420'])
    const later = r.sentOf('rc:session.request').slice(1)
    expect(later.length).toBeGreaterThanOrEqual(1)
    for (const q of later) expect([q.preferred_transport, q.chroma_pref]).toEqual([DC, 'yuv444'])
    expect(r.rc.rankNote.value).toMatchObject({ codec: 'vp9', chroma: 'yuv444', reason: 'failedBefore' })
    expect(r.rc.cellVerdicts.value.vp9.yuv420).toMatchObject({ ok: false, reason: 'failedBefore' })
    expect(r.rc.cellVerdicts.value.vp9.yuv444.ok).toBe(true)
  })
})

describe('#5043 — a ban-driven redial is not dead air; the legacy rank still bans the transport', () => {
  /** A host with every data-channel cell an NVENC box and libvpx give: HEVC
   *  4:2:0 and 4:4:4, AV1, H.264 and VP9 4:2:0 and 4:4:4, beside the RTP track. */
  function everyCell(): AgentCapabilities {
    return {
      codecs: ['h264', 'hevc', 'av1', 'vp9'],
      has_input_permission: true,
      supports_clipboard: true,
      supports_file_transfer: true,
      max_simultaneous_sessions: 2,
      hw_encoders: ['openh264-sw', 'ffmpeg-h264_nvenc', 'ffmpeg-hevc_nvenc', 'ffmpeg-av1_nvenc', 'libvpx-vp9-444-sw'],
      transports: ['webrtc', 'data-channel-h264', 'data-channel-hevc', 'data-channel-av1', DC],
      video_cells: [
        { codec: 'h264', backend: 'openh264', chroma: ['yuv420'], hw: false },
        { codec: 'h264', backend: 'nvenc', chroma: ['yuv420'], hw: true },
        { codec: 'hevc', backend: 'nvenc', chroma: ['yuv420', 'yuv444'], hw: true },
        { codec: 'av1', backend: 'nvenc', chroma: ['yuv420'], hw: true },
        { codec: 'vp9', backend: 'libvpx', chroma: ['yuv420', 'yuv444'], hw: false },
      ],
      video: ['chunk-framing'],
    } as unknown as AgentCapabilities
  }
  const sid = (i: number) => (i === 0 ? S1 : `69f00000000000000000${(0xe0 + i).toString(16)}00`)
  /** Bring the session the last request asked for up to its data channel, before any frame. */
  async function up(r: Rig, id: string) {
    r.deliver({ t: 'rc:session.created', session_id: id, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id: id })
    await flush()
    r.deliver({ t: 'rc:sdp.answer', session_id: id, sdp: 'v=0\r\n' })
    await flush()
    r.pc().setState('connected')
    r.ch('control').open()
    r.ch('input').open()
    await flush(1_000)
  }
  /** Wait, in 250 ms steps up to `maxMs`, for the next session request. */
  async function nextRequest(r: Rig, maxMs = 600_000) {
    const before = r.sentOf('rc:session.request').length
    let waited = 0
    while (r.sentOf('rc:session.request').length === before && waited < maxMs) {
      await flush(250)
      waited += 250
    }
    expect(r.sentOf('rc:session.request').length, `a request within ${maxMs} ms`).toBe(before + 1)
    return { q: r.sentOf('rc:session.request').at(-1)!, waited }
  }
  /** Fail each data-channel session before its first frame, from the request
   *  in flight, until the page asks for the RTP track. The rows it ran, in order. */
  async function failEveryDcRow(r: Rig, first = 0) {
    const ran: string[] = []
    let q = r.sentOf('rc:session.request').at(-1)!
    for (let i = first; i < first + 12 && q.preferred_transport; i++) {
      ran.push(`${q.preferred_transport}/${q.chroma_pref ?? '-'}`)
      await up(r, sid(i))
      r.w().say({ type: 'decoder-error', error: 'Unsupported configuration' })
      await flush()
      q = (await nextRequest(r)).q
    }
    expect(q.preferred_transport, 'the last request is the RTP track').toBeUndefined()
    return ran
  }
  const backingOff = () => lines().filter((l) => l.includes('backing off'))

  // Master's transport bans on this host, read on a1733ddf4a: four rows (HEVC
  // 4:4:4, AV1, H.264, VP9 4:4:4), their redials on the dead-air ladder's floors
  // 0, 0, 30 and 60 s, and the RTP request 94.75 s after connect. The one rank's
  // six rows at the head before this fix waited 510 s of floors.
  const MASTER_MS = 94_750

  it('every data-channel cell fails before its first frame: the RTP attempt comes no later than on master, and no ban waits on the dead-air ladder', async () => {
    const r = makeRig(everyCell())
    const t0 = Date.now()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    const ran = await failEveryDcRow(r)
    const elapsed = Date.now() - t0
    expect(ran).toEqual([
      'data-channel-hevc/yuv444',
      'data-channel-av1/-',
      'data-channel-hevc/-',
      'data-channel-h264/-',
      `${DC}/yuv444`,
      `${DC}/yuv420`,
    ])
    expect(backingOff()).toEqual([])
    expect(elapsed).toBeLessThanOrEqual(MASTER_MS)
  })

  it("#5043's host class: after a frameless re-create, VP9 4:2:0 and then 4:4:4 fail before their first frames, and the RTP redial waits on no floor", async () => {
    const r = makeRig()
    r.rc.codecChoice.value = 'vp9-420'
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    await up(r, S1)
    // No frame out and no bytes: the watchdog re-creates it, one cycle of dead
    // air. The fake worker starts with one frame out, which would read as
    // media and reset the streak, so this session has none.
    r.w().frames = 0
    await stall(r, 12, false)
    await nextRequest(r)
    const ran = await failEveryDcRow(r, 1)
    expect(ran).toEqual([`${DC}/yuv420`, `${DC}/yuv444`])
    expect(backingOff()).toEqual([])
  })

  it('the legacy rank (roomler-rc-rank-legacy=1): a VP9 decoder that fails before its first frame bans the transport, and every later request is the RTP track', async () => {
    localStorage.setItem('roomler-rc-rank-legacy', '1')
    const r = makeRig()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    expect(r.sentOf('rc:session.request')[0]!.preferred_transport).toBe(DC)
    await up(r, S1)
    r.w().say({ type: 'decoder-error', error: 'Unsupported configuration' })
    await flush(5_000)
    expect(lines()).toContain(
      `[rc] ${DC} banned for this page (decoder failed before first frame) - reconnecting on the next-best transport`,
    )
    const later = r.sentOf('rc:session.request').slice(1)
    expect(later.length).toBeGreaterThanOrEqual(1)
    for (const q of later) expect(q.preferred_transport).toBeUndefined()
  })
})
