// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-167 R12 part 3 (N15) — the live scroll read: the mode, the read through
// a frame's three pieces, the batches, the `rc.ssim` record and its caps, and
// the `<video>` path's reader.
import { afterEach, describe, expect, it, vi } from 'vitest'
import { BENCH_STORAGE_KEY, benchSessionMode, storedBenchMode } from '@/composables/rcBench'
import {
  RC_SSIM_LOG_TARGET,
  SCROLL_UPLOAD_EVERY,
  buildSsimUpload,
  createScrollCollector,
  createSsimUploader,
  createVideoScrollSampler,
  formatScrollLine,
  scrollStats,
  type ScrollBatch,
} from '@/composables/rcScrollBench'
import {
  SCROLL_PIECES,
  SCROLL_READ_EVERY_MS,
  composeScrollLuma,
  paintMarkerLuma,
  readScrollFrame,
  readScrollPieces,
  referenceLuma,
  scrollPieces,
  type ScrollSample,
} from '@/workers/rc-scroll-page'

const ctx = {
  tenantId: '69f0000000000000000000a1',
  agentId: '69f0000000000000000000c3',
  sessionId: '69f0000000000000000000b2',
}

/** The page's frame `n` at `speed`, full range, both markers painted. */
function page(n: number, speed: number, w: number, h: number): Uint8Array {
  const y = referenceLuma(n, speed, 0, 0, w, h)
  paintMarkerLuma(y, w, h, w, 'bottom-left', n)
  paintMarkerLuma(y, w, h, w, 'bottom-right', speed)
  return y
}

afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe('N15 — the scroll mode', () => {
  it('is `roomler-rc-bench=scroll`, honoured on any agent like target', () => {
    const store = new Map<string, string>([[BENCH_STORAGE_KEY, 'scroll']])
    vi.stubGlobal('localStorage', { getItem: (k: string) => store.get(k) ?? null })
    expect(storedBenchMode()).toBe('scroll')
    expect(benchSessionMode('scroll', [])).toBe('scroll')
    expect(benchSessionMode('scroll', null)).toBe('scroll')
    // The probe modes are unchanged.
    expect(benchSessionMode('probe', [])).toBeNull()
    expect(benchSessionMode('target', [])).toBe('target')
    store.set(BENCH_STORAGE_KEY, 'Scroll')
    expect(storedBenchMode(), 'exact spelling only').toBeNull()
  })
})

describe('N15 — a frame read through its three pieces', () => {
  it('lays the region and both markers out so the small plane reads as the frame does', () => {
    const [w, h] = [1280, 720]
    const full = page(77, 8, w, h)
    const small = composeScrollLuma(full, w, h, w, 'luma')!
    expect(small).toHaveLength(SCROLL_PIECES.w * SCROLL_PIECES.h)
    const direct = readScrollFrame(full, w, h, w)
    const viaPieces = readScrollPieces(small, false)
    expect(direct).toMatchObject({ frame: 77, speed: 8 })
    expect(viaPieces).toEqual(direct)
    expect(viaPieces!.ssim.mean).toBeCloseTo(1, 9)
  })

  it('reads RGBA and BGRA the way it reads luma', () => {
    const [w, h] = [640, 400]
    const y = page(5, 3, w, h)
    const rgba = new Uint8Array(w * h * 4)
    const bgra = new Uint8Array(w * h * 4)
    for (let i = 0; i < w * h; i++) {
      rgba.set([y[i]!, y[i]!, y[i]!, 255], i * 4)
      bgra.set([y[i]!, y[i]!, y[i]!, 255], i * 4)
    }
    for (const [px, kind] of [
      [rgba, 'rgba'],
      [bgra, 'bgra'],
    ] as const) {
      const read = readScrollPieces(composeScrollLuma(px, w, h, w * 4, kind)!, false)
      expect(read, kind).toMatchObject({ frame: 5, speed: 3 })
      expect(read!.ssim.mean, kind).toBeGreaterThan(0.999)
    }
  })

  it('every piece is even-aligned on an even frame, and a frame too small has none', () => {
    for (const p of scrollPieces(1920, 1080)!) {
      for (const v of [p.sx, p.sy, p.dx, p.dy, p.w, p.h]) expect(v % 2).toBe(0)
    }
    expect(scrollPieces(SCROLL_PIECES.w - 2, 1080)).toBeNull()
    expect(scrollPieces(1920, SCROLL_PIECES.h - 2)).toBeNull()
    expect(composeScrollLuma(new Uint8Array(4), 2, 2, 2, 'luma')).toBeNull()
  })

  it('text that is not what the marker says scores low, and a frame with no marker does not read', () => {
    const [w, h] = [640, 400]
    const y = page(10, 8, w, h)
    // Frame 10's markers over another frame's text, 2400 rows further down.
    y.set(referenceLuma(310, 8, 0, 0, w, 300))
    const read = readScrollPieces(composeScrollLuma(y, w, h, w, 'luma')!, false)
    expect(read).toMatchObject({ frame: 10, speed: 8 })
    expect(read!.ssim.mean).toBeLessThan(0.6)
    // Mid-grey where the markers would be: not the page.
    const grey = new Uint8Array(w * h).fill(0x80)
    expect(readScrollPieces(composeScrollLuma(grey, w, h, w, 'luma')!, false)).toBeNull()
  })
})

describe('N15 — batches and the rc.ssim record', () => {
  const sample = (frame: number, mean: number, p5: number): ScrollSample => ({
    read: { frame, speed: 8, ssim: { mean, p5, blocks: 1024 } },
    w: 1920,
    h: 1080,
  })

  it('flushes every SCROLL_UPLOAD_EVERY samples, read or not, and the rest at stop', () => {
    const out: { batch: ScrollBatch; final: boolean }[] = []
    const c = createScrollCollector({ flush: (batch, final) => out.push({ batch, final }) })
    for (let i = 0; i < SCROLL_UPLOAD_EVERY - 1; i++) c.add(sample(i, 0.98, 0.9), 'webcodecs')
    c.add({ read: null, w: 1920, h: 1080 }, 'webcodecs')
    expect(out).toHaveLength(1)
    expect(out[0]!.batch).toMatchObject({ unread: 1, paths: ['webcodecs'], w: 1920, h: 1080 })
    expect(out[0]!.batch.reads).toHaveLength(SCROLL_UPLOAD_EVERY - 1)
    expect(out[0]!.final).toBe(false)
    c.add(sample(40, 0.97, 0.8), 'video')
    c.stop()
    expect(out).toHaveLength(2)
    expect(out[1]).toMatchObject({ final: true, batch: { paths: ['video'], unread: 0 } })
    c.stop()
    expect(out, 'nothing held: nothing flushed').toHaveLength(2)
  })

  it('a batch reads as the mean of means, the median p5, the worst p5 and the commonest speed', () => {
    const batch: ScrollBatch = {
      reads: [
        { frame: 1, speed: 8, mean: 0.99, p5: 0.95 },
        { frame: 2, speed: 8, mean: 0.97, p5: 0.9 },
        { frame: 3, speed: 4, mean: 0.95, p5: 0.7 },
      ],
      unread: 2,
      paths: ['webcodecs'],
      w: 1920,
      h: 1080,
    }
    const s = scrollStats(batch)
    expect(s).toMatchObject({ n: 3, unread: 2, speed: 8, p5: 0.9, worst: 0.7 })
    expect(s.mean).toBeCloseTo(0.97, 9)
    expect(formatScrollLine(s, batch.paths, 1920, 1080)).toBe(
      'N15 n=3 unread=2 ssim mean=0.970 p5=0.900 worst=0.700 speed=8 path=webcodecs 1920x1080',
    )
    const body = buildSsimUpload(batch, { ...ctx, join: { codec: 'h265', chroma: '444', targetFps: 120, carrier: 'direct' } }, 1_760_364_000_000)!
    expect(body.session_id).toBe(ctx.sessionId)
    const line = body.lines[0]
    expect(line.target).toBe(RC_SSIM_LOG_TARGET)
    expect(line.fields).toEqual({
      v: 1,
      paths: ['webcodecs'],
      n: 3,
      unread: 2,
      ssim_mean: 0.97,
      ssim_p5: 0.9,
      ssim_worst: 0.7,
      speed: 8,
      reads: [
        [1, 0.99, 0.95],
        [2, 0.97, 0.9],
        [3, 0.95, 0.7],
      ],
      agent_id: ctx.agentId,
      width: 1920,
      height: 1080,
      target_fps: 120,
      codec: 'h265',
      chroma: '444',
      carrier: 'direct',
    })
    expect(line.msg).toBe('N15 n=3 unread=2 ssim mean=0.970 p5=0.900 worst=0.700 speed=8 path=webcodecs 1920x1080')
  })

  it('files nothing without a tenant, and nothing but scores, ids and short names', () => {
    const batch: ScrollBatch = { reads: [], unread: 3, paths: ['video'], w: 960, h: 540 }
    expect(buildSsimUpload(batch, { ...ctx, tenantId: null })).toBeNull()
    const body = buildSsimUpload(batch, { ...ctx, agentId: 'not-an-id', join: { codec: 'H.265 <b>' } })!
    expect(body.lines[0].fields).toMatchObject({ n: 0, unread: 3, ssim_mean: null, agent_id: null, width: 960, height: 540 })
    expect(body.lines[0].fields).not.toHaveProperty('codec')
  })

  it('posts under rc.l4 caps, full batches and a run last batch apart, and never throws', () => {
    let now = 0
    const fetch = vi.fn(async () => undefined)
    const up = createSsimUploader({ fetch, now: () => now })
    const batch: ScrollBatch = { reads: [{ frame: 1, speed: 8, mean: 1, p5: 1 }], unread: 0, paths: ['video'], w: 1, h: 1 }
    for (let i = 0; i < 10; i++) up.send(batch, ctx)
    expect(fetch).toHaveBeenCalledTimes(6)
    up.send(batch, ctx, { final: true })
    expect(fetch).toHaveBeenCalledTimes(7)
    now = 60_000
    up.send(batch, ctx)
    expect(fetch).toHaveBeenCalledTimes(8)
    const throwing = createSsimUploader({
      fetch: () => {
        throw new Error('offline')
      },
    })
    expect(() => throwing.send(batch, ctx)).not.toThrow()
  })
})

describe('N15 — the <video> path reader', () => {
  function rig(present: boolean) {
    const timers: Array<() => void> = []
    const frameCbs: Array<() => void> = []
    const video = {
      requestVideoFrameCallback: present
        ? (cb: () => void) => {
            frameCbs.push(cb)
            return frameCbs.length
          }
        : undefined,
      cancelVideoFrameCallback: vi.fn(),
    } as unknown as HTMLVideoElement
    const samples: ScrollSample[] = []
    const read = vi.fn((): ScrollSample => ({ read: null, w: 1920, h: 1080 }))
    const s = createVideoScrollSampler({
      findVideo: () => video,
      onSample: (x) => samples.push(x),
      read,
      setTimer: (fn, ms) => {
        expect(ms).toBe(SCROLL_READ_EVERY_MS)
        timers.push(fn)
        return fn
      },
      clearTimer: (h) => {
        const i = timers.indexOf(h as () => void)
        if (i >= 0) timers.splice(i, 1)
      },
    })
    return { s, timers, frameCbs, samples, read }
  }

  it('reads one presented frame per interval, and nothing once stopped', () => {
    const r = rig(true)
    expect(r.read).not.toHaveBeenCalled()
    r.timers.shift()!()
    expect(r.frameCbs).toHaveLength(1)
    r.frameCbs.shift()!()
    expect(r.samples).toHaveLength(1)
    r.timers.shift()!()
    r.frameCbs.shift()!()
    expect(r.samples).toHaveLength(2)
    r.timers.shift()!()
    r.s.stop()
    expect(r.timers).toHaveLength(0)
    r.frameCbs.shift()?.()
    expect(r.samples).toHaveLength(2)
  })

  it('a <video> that never presents (a data channel session) reads nothing', () => {
    const r = rig(false)
    for (let i = 0; i < 5; i++) r.timers.shift()!()
    expect(r.read).not.toHaveBeenCalled()
    r.s.stop()
  })
})
