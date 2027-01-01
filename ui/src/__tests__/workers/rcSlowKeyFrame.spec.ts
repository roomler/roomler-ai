// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * #5608 — a key frame that is slow to decode must not hold a session at two
 * pictures a second.
 *
 * The real worker (`rc-dc-worker.ts`) in whole sessions, on a made clock: an
 * agent that sends at a fixed rate and answers an ask for a key frame with its
 * next frame, at most one each 500 ms (`media_deadline::MIN_KF_GAP`), a short
 * path, and a decoder that takes one picture at a time for as long as the cell
 * says. Read: what came out of the decoder each second, what the page threw
 * away and when, the asks, and how old the pictures were.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import {
  DecodeBacklog,
  DEFAULT_MAX_BACKLOG_MS,
  DEFAULT_STRUGGLE_BACKLOG_MS,
  DEFAULT_STRUGGLE_WINDOWS,
  isBadDecodeWindow,
  MAX_KEY_DECODE_MS,
  StruggleWindow,
} from '@/workers/rc-hop-stats'

class FakeDecoder {
  static instances: FakeDecoder[] = []
  static isConfigSupported = async () => ({ supported: true })
  state = 'unconfigured'
  decodeQueueSize = 0
  readonly chunks: { type: string; timestamp: number }[] = []
  constructor(readonly init: { output: (frame: unknown) => void }) {
    FakeDecoder.instances.push(this)
  }
  configure(): void {
    this.state = 'configured'
  }
  decode(chunk: { type: string; timestamp: number }): void {
    this.chunks.push(chunk)
  }
  close(): void {
    this.state = 'closed'
  }
}

class FakeChunk {
  type: string
  timestamp: number
  constructor(init: { type: string; timestamp: number }) {
    this.type = init.type
    this.timestamp = init.timestamp
  }
}

const fakeFrame = (timestamp: number) => ({
  timestamp,
  displayWidth: 1920,
  displayHeight: 1080,
  codedWidth: 1920,
  codedHeight: 1080,
  visibleRect: { x: 0, y: 0, width: 1920, height: 1080 },
  colorSpace: { toJSON: () => ({}) },
  close: () => {},
})

/** One frame as the agent frames it: u32 size, u8 flags (bit 0: key), u64
 *  timestamp, payload. */
function bare(key: boolean, timestampUs: number): ArrayBuffer {
  const payload = [0, 0, 0, 1, 0x65]
  const buf = new ArrayBuffer(13 + payload.length)
  const view = new DataView(buf)
  view.setUint32(0, payload.length, true)
  view.setUint8(4, key ? 1 : 0)
  view.setUint32(5, timestampUs, true)
  view.setUint32(9, 0, true)
  new Uint8Array(buf, 13).set(payload)
  return buf
}

type Scope = {
  postMessage: (msg: unknown) => void
  onmessage: ((ev: { data: unknown }) => void) | null
}
const scope = self as unknown as Scope
let originalPost: Scope['postMessage']
let posted: Record<string, unknown>[] = []
let heard: (msg: Record<string, unknown>) => void = () => {}
const START = 100_000
let clock = START

beforeEach(() => {
  vi.resetModules()
  FakeDecoder.instances = []
  vi.stubGlobal('VideoDecoder', FakeDecoder)
  vi.stubGlobal('EncodedVideoChunk', FakeChunk)
  vi.stubGlobal('requestAnimationFrame', undefined)
  clock = START
  vi.spyOn(performance, 'now').mockImplementation(() => clock)
  posted = []
  heard = () => {}
  originalPost = scope.postMessage
  scope.postMessage = (msg) => {
    posted.push(msg as Record<string, unknown>)
    heard(msg as Record<string, unknown>)
  }
})

afterEach(() => {
  scope.postMessage = originalPost
  scope.onmessage = null
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

interface Session {
  /** Frames sent a second. */
  rate: number
  secs: number
  /** How long the decoder is at the frame it starts at `t` ms, ms. */
  decode: (t: number, key: boolean) => number
  /** Spans in which the decoder stands still, ms, in order. */
  pauses?: [number, number][]
  /** The frames that are key frames without an ask, by index. */
  keys?: (index: number) => boolean
  /** From here on nothing comes out of the decoder, ms. */
  wedgedFrom?: number
  /** The screen is still in this span: only an asked key frame is sent, ms. */
  still?: [number, number]
  /** How many asks are lost on their way, from the first. */
  lostAsks?: number
}

interface Reading {
  sent: number[]
  decoded: number[]
  /** When an arriving delta was thrown away, by the shed or at the gate, ms. */
  thrown: number[]
  asks: number[]
  /** The first delta that arrived with the oldest frame in the decoder older
   *  than the limit: where the rule without #5608 sheds, ms. */
  firstLate: number
  /** The oldest picture to come out in each second, ms since it was sent. */
  age: number[]
  /** What the page tells the agent each second. */
  struggling: boolean[]
  stats: { backlogMs: number; backlogMaxMs: number }[]
}

const PATH_MS = 4
const MIN_KF_GAP_MS = 500

async function session(o: Session): Promise<Reading> {
  await import('@/workers/rc-dc-worker')
  const onmessage = scope.onmessage!
  const canvas = { width: 0, height: 0, getContext: () => ({ drawImage: () => {} }) }
  onmessage({ data: { type: 'init-canvas', canvas, codec: 'vp09.01.10.08' } })
  const decoder = FakeDecoder.instances[0]!
  const perSec = () => new Array<number>(o.secs).fill(0)
  const r: Reading = {
    sent: perSec(), decoded: perSec(), thrown: [], asks: [], firstLate: Infinity, age: perSec(), struggling: [], stats: [],
  }
  let wantKeyAt = 0
  let grantedAt = 0
  const windows = new StruggleWindow(DEFAULT_STRUGGLE_WINDOWS)
  let dropsBefore = 0
  heard = (m) => {
    const t = clock - START
    if (m.type === 'request-keyframe') {
      r.asks.push(t)
      if (r.asks.length > (o.lostAsks ?? 0) && t + PATH_MS - grantedAt >= MIN_KF_GAP_MS) {
        grantedAt = t + PATH_MS
        wantKeyAt = grantedAt
      }
    } else if (m.type === 'stats') {
      const s = m as unknown as { framesDroppedBacklog: number; backlogMs: number; backlogMaxMs: number }
      const bad = isBadDecodeWindow(s.framesDroppedBacklog - dropsBefore, s.backlogMs, DEFAULT_STRUGGLE_BACKLOG_MS)
      dropsBefore = s.framesDroppedBacklog
      r.struggling.push(windows.observe(bad))
      r.stats.push({ backlogMs: s.backlogMs, backlogMaxMs: s.backlogMaxMs })
    }
  }
  const period = 1000 / o.rate
  /** What the decoder holds: when each frame went in and when it comes out. */
  const held: { ts: number; at: number; out: number }[] = []
  const pauses = [...(o.pauses ?? [])]
  let free = 0
  const end = o.secs * 1000
  const outputs = (until: number) => {
    while (held.length > 0 && held[0]!.out <= until) {
      const f = held.shift()!
      clock = START + f.out
      const sec = Math.min(o.secs - 1, Math.floor(f.out / 1000))
      r.decoded[sec]!++
      r.age[sec] = Math.max(r.age[sec]!, f.out - f.ts / 1000)
      decoder.init.output(fakeFrame(f.ts))
    }
  }
  for (let i = 0; i * period < end; i++) {
    const sentAt = i * period
    // Everything that comes out while this frame is not yet made can ask.
    outputs(sentAt)
    const asked = sentAt >= wantKeyAt
    if (!asked && o.still && sentAt >= o.still[0] && sentAt < o.still[1]) continue
    const key = asked || (o.keys?.(i) ?? false)
    if (asked) wantKeyAt = Infinity
    r.sent[Math.floor(sentAt / 1000)]!++
    const t = sentAt + PATH_MS
    outputs(t)
    clock = START + t
    if (!key && r.firstLate === Infinity && held.length > 0 && t - held[0]!.at > DEFAULT_MAX_BACKLOG_MS) r.firstLate = t
    const before = decoder.chunks.length
    const ts = Math.round(sentAt * 1000)
    onmessage({ data: { type: 'chunk', bytes: bare(key, ts) } })
    if (decoder.chunks.length === before) {
      r.thrown.push(t)
      continue
    }
    const from = Math.max(free, t)
    let out = from + o.decode(from, key)
    while (pauses.length > 0 && pauses[0]![1] <= from) pauses.shift()
    if (pauses.length > 0 && out > pauses[0]![0]) out = pauses[0]![1] + out - Math.max(from, pauses[0]![0])
    free = out
    held.push({ ts, at: t, out: o.wedgedFrom !== undefined && out > o.wedgedFrom ? Infinity : out })
  }
  outputs(end)
  return r
}

/** A viewer that takes `delta` ms a picture and `key` ms a key frame, and for
 *  two seconds from the 5th on nearly two periods a picture, 40 ms at least. */
const slowOnce = (rate: number, key: number, delta = 10) => (t: number, isKey: boolean) =>
  isKey ? key : t >= 5_000 && t < 7_000 ? Math.max(40, 1_800 / rate) : delta

/** Seconds, from the end of the slow spell, until every picture sent is
 *  decoded in each second to the end; `Infinity` when it never is. */
function backAfter(r: Reading): number {
  for (let s = r.sent.length - 1; s >= 7; s--) {
    // A picture sent at the very end of a second comes out in the next one.
    if (r.decoded[s]! < r.sent[s]! - 1) return s === r.sent.length - 1 ? Infinity : s - 6
  }
  return 0
}

describe('#5608 — a slow key frame does not hold the session at two pictures a second', () => {
  it('120 ms a key frame, 12 sent a second: every picture is decoded again within ten seconds of a slow spell', async () => {
    const r = await session({ rate: 12, secs: 30, decode: slowOnce(12, 120) })
    expect(r.asks.length, 'the slow spell made it ask').toBeGreaterThan(0)
    expect(backAfter(r), `decoded a second: ${r.decoded.join(' ')}`).toBeLessThanOrEqual(10)
  })

  // 120 a second is more than a decoder of 10 ms a picture can take, so there
  // the viewer takes 5.
  for (const [rate, delta] of [[12, 10], [30, 10], [60, 10], [120, 5]] as const) {
    it.each([90, 120, 200, 400])(`${rate} sent a second, ${delta} ms a picture, %i ms a key frame: back within ten seconds`, async (key) => {
      const r = await session({ rate, secs: 30, decode: slowOnce(rate, key, delta) })
      expect(r.asks.length, 'the slow spell made it ask').toBeGreaterThan(0)
      expect(backAfter(r), `decoded a second: ${r.decoded.join(' ')}`).toBeLessThanOrEqual(10)
      // And nothing is left standing: the last pictures are as old as their own decode and the path.
      expect(Math.max(...r.age.slice(20))).toBeLessThanOrEqual(delta + PATH_MS + 1)
    })
  }

  it('a session whose own first key frame takes 200 ms throws nothing away, with nothing slow after it', async () => {
    const r = await session({ rate: 60, secs: 10, decode: (_t, key) => (key ? 200 : 10) })
    expect(r.thrown.length).toBe(0)
    expect(r.asks.length).toBe(0)
  })

  it('one 120 ms key frame in a stream of 120 a second throws nothing away and asks for nothing', async () => {
    const r = await session({ rate: 120, secs: 12, keys: (i) => i === 600, decode: (t, key) => (key && t > 1_000 ? 120 : 5) })
    expect(r.thrown.length).toBe(0)
    expect(r.asks.length).toBe(0)
    expect(r.struggling).not.toContain(true)
  })
})

describe('#5608 — what the change must leave as it was', () => {
  it("FR-119's case: one 40 ms key frame at 120 a second sheds nothing and is no struggle", async () => {
    const r = await session({ rate: 120, secs: 12, keys: (i) => i % 240 === 0, decode: (_t, key) => (key ? 40 : 5) })
    expect(r.thrown.length).toBe(0)
    expect(r.struggling).not.toContain(true)
  })

  // The shed is looked at only when a picture comes. At 60 and 120 a second it
  // comes within the key frame's own time of where it came; at 30 and 12, where
  // pictures are 33 and 83 ms apart, within two pictures more.
  it.each([12, 30, 60, 120])('a viewer behind on every picture sheds at most one key frame later, and its pictures stay bounded in age: %i a second', async (rate) => {
    for (const periods of [1.2, 1.5, 2.4]) {
      for (const key of [120, 200, 400]) {
        const delta = (periods * 1000) / rate
        if (delta > key) continue
        const what = `${delta.toFixed(0)} ms a picture, ${key} ms a key frame`
        vi.resetModules()
        FakeDecoder.instances = []
        clock = START
        const r = await session({ rate, secs: 60, decode: (_t, isKey) => (isKey ? key : delta) })
        expect(r.firstLate, what).toBeLessThan(Infinity)
        expect(r.thrown[0]! - r.firstLate, what).toBeLessThanOrEqual(key + (rate > 30 ? 0 : 2000 / rate) + 0.001)
        expect(r.struggling.slice(3), what).not.toContain(false)
        // No growth: the last twenty seconds are no older than the twenty before.
        const oldest = (from: number, to: number) => Math.max(...r.age.slice(from, to))
        expect(oldest(40, 60), what).toBeLessThanOrEqual(oldest(20, 40) * 1.1)
      }
    }
  })

  it('a viewer behind with a quick key frame sheds at the same picture as without the change', async () => {
    const r = await session({ rate: 60, secs: 5, decode: () => 40 })
    expect(r.thrown[0]).toBe(r.firstLate)
  })

  it('a lost ask is made again each 250 ms while the gate is closed', async () => {
    // Every picture slow from the 2nd second on, for one second; the first three asks are lost.
    const r = await session({ rate: 30, secs: 12, lostAsks: 3, decode: (t, key) => (!key && t > 2_000 && t < 3_000 ? 60 : 5) })
    expect(r.asks.length).toBeGreaterThanOrEqual(4)
    for (let i = 1; i < 4; i++) expect(r.asks[i]! - r.asks[i - 1]!).toBeLessThanOrEqual(250 + 1000 / 30)
    expect(r.decoded.slice(5, 11)).toEqual([30, 30, 30, 30, 30, 30])
  })

  it('a screen that stops while the gate is closed gets its key frame from the ask the shed made', async () => {
    const r = await session({
      rate: 30, secs: 8, still: [2_200, 6_000], decode: (t, key) => (!key && t > 2_000 && t < 3_000 ? 60 : 5),
    })
    const shed = r.thrown[0]!
    expect(shed).toBeLessThan(2_250)
    // One picture more after the shed, with nothing else moving.
    expect(r.asks[0]).toBeCloseTo(shed, 6)
    expect(r.sent[2]! + r.sent[3]!).toBeGreaterThan(0)
    expect(r.decoded.slice(6)).toEqual([30, 30])
  })

  it.each([
    ['a delta', (t: number) => t > 3_000],
    ['a key frame', (t: number) => t > 3_000],
  ])('a decoder that stops for good on %s is shed, asked for and reported', async (what) => {
    const onKey = what === 'a key frame'
    const r = await session({
      rate: 60, secs: 8, wedgedFrom: 3_000, keys: (i) => onKey && i === 180, decode: (_t, key) => (key ? 20 : 5),
    })
    // Shed before the page reports the stall, 1500 ms after the last picture.
    expect(r.thrown[0]! - r.firstLate).toBeLessThanOrEqual(500)
    const stall = posted.find((m) => m.type === 'decode-stall')
    expect(stall).toMatchObject({ gated: true })
    expect(r.asks.length).toBeGreaterThan(10)
    expect(r.struggling.slice(5)).not.toContain(false)
  })

  it('a decoder that stands still in bursts throws no more away, asks no more often and shows no older picture than without the change', async () => {
    // About an eighth of a second at a time, now and then a third or a half,
    // five in two or three seconds and then some seconds of none, on deltas and
    // key frames alike: a made schedule, the same in both readings.
    let seed = 5608
    const draw = () => (seed = (seed * 48_271) % 2_147_483_647) / 2_147_483_647
    const pauses: [number, number][] = []
    for (let burst = 0; burst < 30; burst++) {
      let at = 3_000 + burst * 6_000
      for (let i = 0; i < 5; i++) {
        const long = draw()
        const ms = long < 0.05 ? 480 : long < 0.2 ? 330 : 90 + 60 * draw()
        pauses.push([at, at + ms])
        at += ms + 10 + 500 * draw()
      }
    }
    const r = await session({ rate: 30, secs: 185, pauses, decode: () => 1 })
    // What the rule without the change gives on this schedule.
    expect(r.thrown.length).toBeLessThanOrEqual(713)
    expect(r.asks.length).toBeLessThanOrEqual(167)
    expect(Math.max(...r.age)).toBeLessThanOrEqual(483)
  })
})

describe('#5608 — the limit the shed compares the backlog with (`DecodeBacklog.limitMs`)', () => {
  const MAX = 67

  it('is the knob alone while no key frame is slow', () => {
    const b = new DecodeBacklog()
    expect(b.limitMs(0, MAX)).toBe(MAX)
    b.submitted(1, 0)
    expect(b.limitMs(300, MAX), 'a delta lends nothing while it is in the decoder').toBe(MAX)
    b.output(1, 300)
    b.submitted(2, 300)
    expect(b.limitMs(301, MAX), 'nor once it is out').toBe(MAX)
  })

  it('leaves the key frame’s own time out while it is in the decoder, up to the agent’s gap between two', () => {
    const b = new DecodeBacklog()
    b.submitted(1, 1_000, true)
    b.submitted(2, 1_010)
    expect(b.limitMs(1_000, MAX)).toBe(MAX)
    expect(b.limitMs(1_120, MAX)).toBe(MAX + 120)
    expect(b.limitMs(1_000 + MAX_KEY_DECODE_MS, MAX)).toBe(MAX + MAX_KEY_DECODE_MS)
    expect(b.limitMs(9_000, MAX), 'a decoder that stopped is shed').toBe(MAX + MAX_KEY_DECODE_MS)
  })

  it('counts what the key frame waited before the decoder came to it', () => {
    const b = new DecodeBacklog()
    b.submitted(1, 0)
    b.submitted(2, 10, true)
    b.submitted(3, 20)
    // A delta is at the front: the key frame behind it lends nothing yet.
    expect(b.limitMs(150, MAX)).toBe(MAX)
    b.output(1, 150)
    // The key frame has waited 140 of its 200 ms, and been decoded for 60.
    expect(b.ageMs(210)).toBe(200)
    expect(b.limitMs(210, MAX)).toBe(MAX + 60)
    b.output(2, 250)
    // 100 ms of decode, and not the 240 from its submission.
    expect(b.limitMs(250, MAX)).toBe(100 + MAX / 2)
  })

  it('starts at the key frame’s own time once it is out, and comes down by half a ms each ms', () => {
    const b = new DecodeBacklog()
    b.submitted(1, 0, true)
    b.submitted(2, 17)
    b.output(1, 400)
    expect(b.limitMs(400, MAX)).toBe(400 + MAX / 2)
    expect(b.limitMs(600, MAX)).toBe(300 + MAX / 2)
    expect(b.limitMs(1_133, MAX)).toBe(MAX)
    expect(b.limitMs(5_000, MAX)).toBe(MAX)
  })

  it('keeps the larger of two key frames’ loans, and forgets both with the decoder', () => {
    const b = new DecodeBacklog()
    b.submitted(1, 0, true)
    b.submitted(2, 300, true)
    b.output(1, 400)
    b.output(2, 410)
    expect(b.limitMs(410, MAX), 'the 10 ms one does not end the 400 ms one’s').toBe(395 + MAX / 2)
    b.clear()
    expect(b.limitMs(410, MAX)).toBe(MAX)
  })

  it('does not change what the page reports: the backlog is still the age of the oldest frame', () => {
    const b = new DecodeBacklog()
    b.submitted(1, 0, true)
    expect(b.sample(120)).toBe(120)
    b.output(1, 120)
    b.submitted(2, 120)
    expect(b.sample(130)).toBe(10)
    expect(b.takeWindow()).toEqual({ meanMs: 65, maxMs: 120 })
  })
})
