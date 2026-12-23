// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-167 R12 part 3 (N15) — the decode workers' scroll read, black-box as
 * `rcPaintGapWorkers.spec.ts` drives them: the real worker module, the
 * messages the composable sends it, WebCodecs and the canvas faked.
 *
 * The OFF path is the point of the first two cases: a worker whose
 * `init-canvas` does not say `scroll: true` never clones a frame for it and
 * never posts `bench-ssim`, however long it paints. The ON path reads the
 * scroll page off a painted frame, at most once per SCROLL_READ_EVERY_MS.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { SCROLL_READ_EVERY_MS, paintMarkerLuma, referenceLuma } from '@/workers/rc-scroll-page'

type DecoderInit = { output: (frame: unknown) => void; error: (err: unknown) => void }

class FakeDecoder {
  static instances: FakeDecoder[] = []
  static isConfigSupported = vi.fn(async (config: VideoDecoderConfig) => ({ supported: true, config }))
  state: 'unconfigured' | 'configured' | 'closed' = 'unconfigured'
  decodeQueueSize = 0
  constructor(readonly init: DecoderInit) {
    FakeDecoder.instances.push(this)
  }
  configure(): void {
    this.state = 'configured'
  }
  decode(): void {}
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

const W = 640
const H = 400

/** The scroll page's frame `n` at speed 8, as a limited-range Y plane, both
 *  markers painted: what a decoder hands out for the host's screen. */
function pageLuma(n: number): Uint8Array {
  const y = referenceLuma(n, 8, 0, 0, W, H, true)
  paintMarkerLuma(y, W, H, W, 'bottom-left', n)
  paintMarkerLuma(y, W, H, W, 'bottom-right', 8)
  return y
}

let clones = 0

/** An I420 frame of the page; every clone is counted. */
function frame(timestamp: number) {
  const luma = pageLuma(timestamp)
  const f = {
    timestamp,
    format: 'I420',
    displayWidth: W,
    displayHeight: H,
    codedWidth: W,
    codedHeight: H,
    visibleRect: { x: 0, y: 0, width: W, height: H },
    colorSpace: { toJSON: () => ({}) },
    allocationSize: () => W * H * 1.5,
    copyTo: async (buf: Uint8Array) => {
      buf.set(luma, 0)
      return [
        { offset: 0, stride: W },
        { offset: W * H, stride: W / 2 },
        { offset: W * H * 1.25, stride: W / 2 },
      ]
    },
    clone() {
      clones++
      return frame(timestamp)
    },
    close: () => {},
  }
  return f
}

function fakeCanvas() {
  return { width: 0, height: 0, getContext: () => ({ drawImage: () => {} }) }
}

/** One frame on the data channel: u32 size, u8 flags (bit 0: key), u64 timestamp, payload. */
function dcFrame(key: boolean, timestampUs: number): ArrayBuffer {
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
  onrtctransform: ((ev: unknown) => Promise<void>) | null
}
const scope = self as unknown as Scope
let originalPost: Scope['postMessage']
let posted: Record<string, unknown>[] = []
let clock = 0
const ssims = () => posted.filter((m) => m.type === 'bench-ssim')
const settle = () => new Promise((r) => setTimeout(r, 0))

beforeEach(() => {
  vi.resetModules()
  FakeDecoder.instances = []
  clones = 0
  vi.stubGlobal('VideoDecoder', FakeDecoder)
  vi.stubGlobal('EncodedVideoChunk', FakeChunk)
  vi.stubGlobal('requestAnimationFrame', undefined)
  clock = 100_000
  vi.spyOn(performance, 'now').mockImplementation(() => clock)
  posted = []
  originalPost = scope.postMessage
  scope.postMessage = (msg) => {
    posted.push(msg as Record<string, unknown>)
  }
})

afterEach(() => {
  scope.postMessage = originalPost
  scope.onmessage = null
  scope.onrtctransform = null
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

async function bootDc(init: Record<string, unknown>) {
  await import('@/workers/rc-dc-worker')
  const onmessage = scope.onmessage!
  onmessage({ data: { type: 'init-canvas', canvas: fakeCanvas(), ...init } })
  let ts = 0
  return () => {
    ts += 1
    onmessage({ data: { type: 'chunk', bytes: dcFrame(ts === 1, ts) } })
    FakeDecoder.instances[0]!.init.output(frame(ts))
  }
}

async function bootWebcodecs(init: Record<string, unknown>) {
  await import('@/workers/rc-webcodecs-worker')
  const onmessage = scope.onmessage!
  onmessage({ data: { type: 'init-canvas', canvas: fakeCanvas(), ...init } })
  let ctl!: ReadableStreamDefaultController<unknown>
  const readable = new ReadableStream<unknown>({
    start(c) {
      ctl = c
    },
  })
  const writable = new WritableStream<unknown>({ write() {} })
  await scope.onrtctransform!({ transformer: { readable, writable, options: { codec: 'h264' } } })
  // One encoded frame through the transform: it clears the worker's 3 s
  // watchdog, which would otherwise outlive the test (#5119).
  ctl.enqueue({ type: 'key', timestamp: 0, data: new ArrayBuffer(8) })
  await vi.waitFor(() => expect(posted.some((m) => m.type === 'first-encoded-frame')).toBe(true))
  let ts = 0
  return () => {
    ts += 1
    FakeDecoder.instances[0]!.init.output(frame(ts))
  }
}

describe.each([
  ['rc-dc-worker', bootDc],
  ['rc-webcodecs-worker', bootWebcodecs],
])('N15 — %s', (_name, boot) => {
  it.each([
    ['no scroll key (every session that is not in scroll mode)', {}],
    ['scroll: false, a probe mode on', { scroll: false, bench: true }],
  ])('OFF with %s: clones nothing for it and posts no bench-ssim, however long it paints', async (_case, init) => {
    const paintOne = await boot(init)
    // Ten seconds of a 60 fps stream.
    for (let i = 0; i < 600; i++) {
      clock += 1000 / 60
      paintOne()
    }
    await settle()
    expect(clones).toBe(0)
    expect(ssims()).toEqual([])
  })

  it('ON: reads the page off a painted frame, at most once per SCROLL_READ_EVERY_MS', async () => {
    const paintOne = await boot({ scroll: true })
    // Two seconds at 60 fps: a read is due every 500 ms and one is ever in flight.
    for (let i = 0; i < 120; i++) {
      clock += 1000 / 60
      paintOne()
      await settle()
    }
    const got = ssims()
    expect(clones).toBe(got.length)
    expect(got.length).toBeGreaterThanOrEqual(3)
    expect(got.length).toBeLessThanOrEqual(Math.ceil(2000 / SCROLL_READ_EVERY_MS) + 1)
    for (const m of got) {
      const read = m.read as { frame: number; speed: number; ssim: { mean: number; p5: number } }
      expect(m).toMatchObject({ w: W, h: H })
      expect(read.speed).toBe(8)
      expect(read.frame).toBeGreaterThan(0)
      // The decoded frame IS the page here, so the score is perfect.
      expect(read.ssim.mean).toBeCloseTo(1, 6)
      expect(read.ssim.p5).toBeCloseTo(1, 6)
    }
  })
})

describe('N15 — the rc-webcodecs-worker boot above', () => {
  it('leaves no timer of the worker behind: its 3 s watchdog would fire after the test (#5119)', async () => {
    await import('@/workers/rc-webcodecs-worker')
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] })
    try {
      await bootWebcodecs({})
      expect(vi.getTimerCount()).toBe(0)
    } finally {
      vi.useRealTimers()
    }
  })
})
