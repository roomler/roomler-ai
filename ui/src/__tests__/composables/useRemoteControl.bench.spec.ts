// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #4664 — the L4 bench's last batch reaches the server whatever ends its run,
// filed under the org, the device and the session it measured. Every way a
// session ends clears some of that before `teardown()` stops the bench:
// Disconnect, a failure, a final `rc:terminate` and a final `rc:ended` drop the
// replay arguments (the device), the ladder drops the session id, and a view
// that unmounts on its way off the org's routes no longer has the org in its
// URL. A record without the device is missed by every read by device, and one
// without its tenant is never posted at all. And a run that ends right after a
// minute's sixth full batch must not lose its last one to the per-minute cap.
//
// Through the real composable, on a data-channel session: the peer is a fake
// `RTCPeerConnection`, the socket the WS store with its I/O stubbed, and the
// decode worker a fake that paints each probe the page arms 40 ms after it went
// out. The prober, the record and the uploader are in `rcBench.spec.ts`.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import { BENCH_STORAGE_KEY, BENCH_UPLOAD_EVERY, BENCH_UPLOAD_MAX_PER_MIN, PROBE_CURSOR } from '@/composables/rcBench'
import { useRemoteControl } from '@/composables/useRemoteControl'
import type { Agent, AgentCapabilities } from '@/stores/agents'
import { useWsStore } from '@/stores/ws'
import { word } from '@/workers/rc-bench-marker'

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const S1 = '69f0000000000000000000d1'
const S2 = '69f0000000000000000000d2'
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES | RECORD'
const DC = 'data-channel-vp9-444'
/** The viewer's route, as `plugins/router.ts` nests it under the org. */
const VIEWER_PATH = `/tenant/${TENANT}/agent/${AGENT}/remote`

/** A bench device that sends VP9 over the data channel: `bench` in its video
 *  caps is what turns `roomler-rc-bench=1` into probes. */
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
    video: ['chunk-framing', 'bench'],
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

/** The data-channel decode worker: it configures, it paints, and once a
 *  second it says how many frames came out, so the media watchdog sees a
 *  session that works. */
class FakeWorker {
  static all: FakeWorker[] = []
  onmessage: ((ev: MessageEvent) => void) | null = null
  terminated = false
  frames = 1
  bytes = 0
  constructor() {
    FakeWorker.all.push(this)
  }
  postMessage(msg: Msg) {
    const later = (m: Msg) => setTimeout(() => this.say(m), 0)
    if (msg.type === 'init-canvas') later({ type: 'decoder-configured', codec: msg.codec, pref: 'no-preference', colorSpace: null })
    if (msg.type === 'video-channel') later({ type: 'video-channel-attached' })
  }
  say(data: Msg) {
    if (!this.terminated) this.onmessage?.({ data } as MessageEvent)
  }
  terminate() {
    this.terminated = true
  }
  /** A second of painting: frames out, bytes in. */
  second() {
    this.frames += 30
    this.bytes += 10_000
    this.say({ type: 'stats', fps: 30, bytesReceivedTotal: this.bytes, framesDecodedTotal: this.frames, kf: [1, 0] })
  }
}

class FakeOffscreenCanvas {
  constructor(
    public width: number,
    public height: number,
  ) {}
}

function makeRig() {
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
  const posts: Msg[] = []
  globalThis.fetch = vi.fn(async (_url: unknown, init?: RequestInit) => {
    posts.push(JSON.parse(String(init?.body)))
    return {}
  }) as unknown as typeof fetch
  const agent = ref({ id: AGENT, capabilities: caps() } as unknown as Agent)
  const rc = useRemoteControl(agent, { userId: () => null })
  const pc = () => FakePc.all[FakePc.all.length - 1]!
  const ch = (label: string) => pc().channels.find((c) => c.label === label)!
  return {
    rc,
    deliver(m: Msg) {
      for (const h of [...(handlers.get(m.t) ?? [])]) h(m)
    },
    pc,
    ch,
    w: () => FakeWorker.all[FakeWorker.all.length - 1]!,
    sentOf: (t: string) => sent.filter((m) => m.t === t),
    /** Every `rc.l4` line posted, with the body's tenant and session beside its fields. */
    l4: (): Msg[] =>
      posts.flatMap((b) =>
        (b.lines as Msg[])
          .filter((l) => l.target === 'rc.l4')
          .map((l): Msg => ({ tenant_id: b.tenant_id, session_id: b.session_id, ...(l.fields as Msg) })),
      ),
  }
}
type Rig = ReturnType<typeof makeRig>

async function flush(ms = 0) {
  await vi.advanceTimersByTimeAsync(ms)
}

/** The current request answered as session `sid`: created, offered,
 *  answered, connected, its control channel open, a first frame out, and
 *  then its input channel open, which starts the bench. */
async function answerAs(r: Rig, sid: string) {
  r.deliver({ t: 'rc:session.created', session_id: sid, agent_id: AGENT })
  r.deliver({ t: 'rc:ready', session_id: sid })
  await flush()
  r.deliver({ t: 'rc:sdp.answer', session_id: sid, sdp: 'v=0\r\n' })
  await flush()
  r.pc().setState('connected')
  r.ch('control').open()
  await flush(1_000)
  r.w().say({ type: 'first-frame', width: 1920, height: 1080 })
  r.w().second()
  await flush(1_000)
  expect(r.rc.phase.value).toBe('connected')
  expect(r.rc.dcActive.value).toBe(true)
  r.ch('input').open()
}

/** A live session `sid`, connected from the viewer's route, probing. */
async function live(r: Rig, sid = S1) {
  await r.rc.connect(AGENT, PERMS, false, TENANT)
  await answerAs(r, sid)
}

/** `n` probes, each painted 40 ms after it went out, as the worker armed for
 *  it answers; a second of the worker's painting goes with every fourth. */
async function probes(r: Rig, n: number) {
  const input = r.ch('input')
  const probeSends = () => input.sent.filter((d) => JSON.parse(String(d)).t === 'probe')
  for (let i = 0; i < n; i++) {
    const before = probeSends().length
    for (let k = 0; k < 20 && probeSends().length === before; k++) await flush(50)
    const all = probeSends()
    expect(all.length).toBe(before + 1)
    const { seq } = JSON.parse(String(all[before])) as { seq: number }
    r.w().say({ type: 'bench-probe', seq, paintedAt: performance.timeOrigin + performance.now() + 40 })
    if (i % 4 === 3) r.w().second()
  }
}

/** The next redial's request, once the ladder has fired it. */
async function nextRequest(r: Rig): Promise<Msg> {
  const before = r.sentOf('rc:session.request').length
  for (let i = 0; i < 40 && r.sentOf('rc:session.request').length === before; i += 1) await flush(250)
  const all = r.sentOf('rc:session.request')
  expect(all.length).toBeGreaterThan(before)
  return all[all.length - 1]!
}

/** What a record names: the org it is filed under, the device and the session. */
const names = (rec: Msg) => ({ tenant_id: rec.tenant_id, agent_id: rec.agent_id, session_id: rec.session_id })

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
  localStorage.setItem(BENCH_STORAGE_KEY, '1')
  window.history.replaceState(null, '', VIEWER_PATH)
  vi.stubGlobal('RTCPeerConnection', FakePc)
  vi.stubGlobal('Worker', FakeWorker)
  vi.stubGlobal('OffscreenCanvas', FakeOffscreenCanvas)
  FakePc.all = []
  FakeWorker.all = []
  vi.spyOn(console, 'warn').mockImplementation(() => {})
  vi.spyOn(console, 'info').mockImplementation(() => {})
  vi.spyOn(console, 'log').mockImplementation(() => {})
})
afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  localStorage.clear()
  window.history.replaceState(null, '', '/')
})

describe('#4664 — the L4 bench files its last batch under the session it measured', () => {
  const ENDS: Array<[string, (r: Rig) => void]> = [
    ['Disconnect', (r) => r.rc.disconnect()],
    [
      'Disconnect from a view that unmounts on its way off the org (the URL already says /)',
      (r) => {
        window.history.replaceState(null, '', '/')
        r.rc.disconnect()
      },
    ],
    ['a failure (rc:error)', (r) => r.deliver({ t: 'rc:error', session_id: S1, code: 'internal', message: 'boom' })],
    [
      'the person at the device (rc:terminate host_disconnect)',
      (r) => r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'host_disconnect' }),
    ],
    [
      'the device, peer to peer (rc:ended on the control channel)',
      (r) => r.ch('control').onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'host_disconnect' }) }),
    ],
    [
      'the ladder (rc:terminate agent_disconnect)',
      (r) => r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'agent_disconnect' }),
    ],
  ]

  it.each(ENDS)('a run ended by %s uploads its partial batch with its org, device and session', async (_how, end) => {
    const r = makeRig()
    await live(r)
    await probes(r, 5)
    expect(r.l4()).toEqual([])
    end(r)
    const recs = r.l4()
    expect(recs).toHaveLength(1)
    expect(recs[0]!.n).toBe(5)
    expect(names(recs[0]!)).toEqual({ tenant_id: TENANT, agent_id: AGENT, session_id: S1 })
  })

  it('a run that ends right after its minute\'s sixth full batch still uploads its last one (its input channel closed)', async () => {
    const r = makeRig()
    await live(r)
    await probes(r, BENCH_UPLOAD_MAX_PER_MIN * BENCH_UPLOAD_EVERY + 3)
    expect(r.l4().map((rec) => rec.n)).toEqual(Array(BENCH_UPLOAD_MAX_PER_MIN).fill(BENCH_UPLOAD_EVERY))
    r.ch('input').close()
    const recs = r.l4()
    expect(recs.map((rec) => rec.n)).toEqual([...Array(BENCH_UPLOAD_MAX_PER_MIN).fill(BENCH_UPLOAD_EVERY), 3])
    for (const rec of recs) expect(names(rec)).toEqual({ tenant_id: TENANT, agent_id: AGENT, session_id: S1 })
  })

  it('after a redial, each run\'s last batch names its own session', async () => {
    const r = makeRig()
    await live(r, S1)
    await probes(r, 5)
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'agent_disconnect' })
    await nextRequest(r)
    await answerAs(r, S2)
    await probes(r, 3)
    r.rc.disconnect()
    expect(r.l4().map((rec) => ({ n: rec.n, ...names(rec) }))).toEqual([
      { n: 5, tenant_id: TENANT, agent_id: AGENT, session_id: S1 },
      { n: 3, tenant_id: TENANT, agent_id: AGENT, session_id: S2 },
    ])
  })
})

/** FR-167 R12 part 3 (N5) — `probe_target::cell_cursor` as the host's
 *  cursor channel sends it: BGRA, base64. */
function cellCursorB64(cell: number): string {
  const { side, grid } = PROBE_CURSOR
  const block = side / grid
  let bin = ''
  for (let y = 0; y < side; y++) {
    for (let x = 0; x < side; x++) {
      const bit = Math.floor(y / block) * grid + Math.floor(x / block)
      const v = (word(cell) >> (15 - bit)) & 1 ? 0 : 255
      bin += String.fromCharCode(v, v, v, 255)
    }
  }
  return btoa(bin)
}

describe('FR-167 R12 part 3 (N5) — target mode times the cursor message beside the paint', () => {
  it("a cell's cursor on the cursor channel answers the move sent to that cell, and the record carries it", async () => {
    localStorage.setItem(BENCH_STORAGE_KEY, 'target')
    const r = makeRig()
    await live(r)
    const moves = () =>
      r
        .ch('input')
        .sent.map((d) => JSON.parse(String(d)) as Msg)
        .filter((m) => m.t === 'mouse_move')
    const cursor = r.ch('cursor')
    for (let cell = 1; cell <= 3; cell++) {
      for (let i = 0; i < 20 && moves().length < cell; i++) await flush(50)
      expect(moves()).toHaveLength(cell)
      // The shape first, as the device sends a new image before its place;
      // then the place again, which must not count twice.
      const id = 900 + cell
      cursor.onmessage?.({
        data: JSON.stringify({ t: 'cursor:shape', id, w: 32, h: 32, hx: 16, hy: 16, bgra: cellCursorB64(cell), css: null }),
      })
      cursor.onmessage?.({ data: JSON.stringify({ t: 'cursor:pos', id, x: 1800, y: 1016 }) })
      r.w().say({ type: 'bench-probe', seq: cell, paintedAt: performance.timeOrigin + performance.now() + 30 })
    }
    // A cursor that is not a cell's (the arrow, say) answers nothing.
    cursor.onmessage?.({
      data: JSON.stringify({ t: 'cursor:shape', id: 5, w: 32, h: 32, hx: 0, hy: 0, bgra: btoa('\xff'.repeat(4096)), css: null }),
    })
    r.rc.disconnect()
    const recs = r.l4()
    expect(recs).toHaveLength(1)
    expect(recs[0]).toMatchObject({ n: 3, cursor_n: 3, cursor_lost: 0 })
    for (const ms of recs[0]!.cursor_rtt_ms as number[]) expect(ms).toBeGreaterThanOrEqual(0)
  })
})

describe('#4678 — the pointer is scaled over the picture the worker painted', () => {
  /** A session whose worker painted `w` by `h`, on a stage where one CSS pixel
   *  is one painted pixel, and where a 1600 by 900 device puts the pointer. */
  async function pointAt(w: number, h: number) {
    const r = makeRig()
    await live(r)
    r.w().say({ type: 'first-frame', width: w, height: h })
    const stage = document.createElement('div')
    stage.getBoundingClientRect = () => ({ left: 0, top: 0, width: w, height: h, right: w, bottom: h, x: 0, y: 0 }) as DOMRect
    document.body.appendChild(stage)
    const detach = r.rc.attachInput(stage)
    const at = async (column: number, row: number) => {
      const ev = new MouseEvent('pointermove', { bubbles: true, cancelable: true, clientX: column + 0.5, clientY: row + 0.5 })
      Object.defineProperty(ev, 'pointerId', { value: 1 })
      Object.defineProperty(ev, 'pointerType', { value: 'mouse' })
      stage.dispatchEvent(ev)
      await flush(50)
      const m = r.ch('input').sent.map((d) => JSON.parse(String(d)) as Msg).filter((f) => f.t === 'mouse_move').at(-1)!
      // As the agent does it: `map_normalised_to_virtual`, `input/enigo_backend.rs`.
      return [Math.round(m.x * 1599), Math.round(m.y * 899)]
    }
    return {
      at,
      end: () => {
        detach()
        stage.remove()
        r.rc.disconnect()
      },
    }
  }

  it('900 painted rows of a 900-row desktop: every point is the one that was aimed at', async () => {
    const v = await pointAt(1600, 900)
    for (const [column, row] of [[0, 0], [799, 449], [3, 891], [1200, 898], [1599, 899]] as const) {
      expect(await v.at(column, row)).toEqual([column, row])
    }
    v.end()
  })

  it('908 painted rows, 8 of them padding: a point near the bottom lands 8 rows too high', async () => {
    // What a `hevc_vaapi` stream made the page paint before the agent's repair.
    // The page is right to trust it: the header said 908 rows were picture.
    const v = await pointAt(1600, 908)
    expect(await v.at(1200, 0)).toEqual([1200, 0])
    expect(await v.at(1200, 899)).toEqual([1200, 891])
    v.end()
  })
})
