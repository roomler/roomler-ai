// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-167 R12 part 3 (N15) — text in motion, read live: the page's half.
 *
 * With `roomler-rc-bench=scroll` (`rcBench.ts`'s `BenchMode`) the host shows
 * `scripts/rc-bench/scroll.html`. Whatever paints the session's frames reads
 * one twice a second: the decode worker (`rc-scroll-sampler.ts`, posting
 * `bench-ssim`), or on the plain `<video>` path the reader here. Each read is
 * the page's frame number and speed and the block-luma SSIM of its text
 * against what the page showed (`rc-scroll-page.ts`). This collects them, logs
 * a line per batch and files it as an `rc.ssim` record, under the same caps as
 * `rc.l4`'s.
 *
 * ⚠️ Off unless the knob says `scroll`: nothing here is made, and no worker
 * is told to read (`useRemoteControl.ts`, `sessionScroll`). No probe and no
 * input is sent in this mode.
 *
 * ⚠️ 1:1 only. A scaled stream scores low (its markers may still read), or
 * not at all (`unread`), and the record carries the frame's size to say why.
 */
import { lumaFromRgba } from '../workers/rc-bench-marker'
import {
  SCROLL_PIECES,
  SCROLL_READ_EVERY_MS,
  readScrollPieces,
  scrollPieces,
  type ScrollSample,
} from '../workers/rc-scroll-page'
import { RC_CONNECT_UPLOAD_PATH } from './rcConnectTimingUpload'
import { BENCH_UPLOAD_FINAL_MAX_PER_MIN, BENCH_UPLOAD_MAX_PER_MIN, quantile, type BenchPath, type RcL4Join } from './rcBench'

export const RC_SSIM_LOG_TARGET = 'rc.ssim'
/** Bump when `fields` changes shape. */
export const RC_SSIM_RECORD_VERSION = 1
/** Samples per record: about ten seconds at two a second. */
export const SCROLL_UPLOAD_EVERY = 20

export interface ScrollBatch {
  /** The samples that read, in arrival order. */
  reads: { frame: number; speed: number; mean: number; p5: number }[]
  /** Samples whose frame did not read as the page. */
  unread: number
  paths: BenchPath[]
  /** The last sample's frame size. */
  w: number | null
  h: number | null
}

export interface ScrollCollector {
  /** One sample, from the path that painted its frame. */
  add(sample: ScrollSample, path: BenchPath): void
  /** Flush what is held as the run's last batch. */
  stop(): void
}

export function createScrollCollector(deps: { flush: (batch: ScrollBatch, final: boolean) => void }): ScrollCollector {
  let batch: ScrollBatch = { reads: [], unread: 0, paths: [], w: null, h: null }
  const flush = (final: boolean) => {
    if (batch.reads.length === 0 && batch.unread === 0) return
    deps.flush(batch, final)
    batch = { reads: [], unread: 0, paths: [], w: null, h: null }
  }
  return {
    add(sample, path) {
      if (!batch.paths.includes(path)) batch.paths.push(path)
      batch.w = sample.w
      batch.h = sample.h
      const r = sample.read
      if (r) batch.reads.push({ frame: r.frame, speed: r.speed, mean: r.ssim.mean, p5: r.ssim.p5 })
      else batch.unread++
      if (batch.reads.length + batch.unread >= SCROLL_UPLOAD_EVERY) flush(false)
    },
    stop() {
      flush(true)
    },
  }
}

export interface ScrollStats {
  n: number
  unread: number
  /** The mean of the reads' block means. */
  mean: number | null
  /** The median of the reads' 5th percentiles: the worst text a frame
   *  typically shows. */
  p5: number | null
  /** The lowest 5th percentile of the batch: its worst frame's worst text. */
  worst: number | null
  /** The speed most reads carried, in px a frame. */
  speed: number | null
}

export function scrollStats(batch: ScrollBatch): ScrollStats {
  const n = batch.reads.length
  const p5s = batch.reads.map((r) => r.p5).sort((a, b) => a - b)
  const speeds = new Map<number, number>()
  for (const r of batch.reads) speeds.set(r.speed, (speeds.get(r.speed) ?? 0) + 1)
  let speed: number | null = null
  for (const [s, c] of speeds) if (speed === null || c > speeds.get(speed)!) speed = s
  return {
    n,
    unread: batch.unread,
    mean: n ? batch.reads.reduce((s, r) => s + r.mean, 0) / n : null,
    p5: quantile(p5s, 0.5),
    worst: p5s[0] ?? null,
    speed,
  }
}

const thousandth = (v: number | null) => (v === null ? null : Math.round(v * 1000) / 1000)

export function formatScrollLine(s: ScrollStats, paths: readonly BenchPath[], w: number | null, h: number | null): string {
  const v = (x: number | null) => (x === null ? '—' : x.toFixed(3))
  const size = w && h ? ` ${w}x${h}` : ''
  return `N15 n=${s.n} unread=${s.unread} ssim mean=${v(s.mean)} p5=${v(s.p5)} worst=${v(s.worst)} speed=${s.speed ?? '—'} path=${paths.join('+') || '—'}${size}`
}

export interface RcSsimRecordFields {
  v: typeof RC_SSIM_RECORD_VERSION
  paths: BenchPath[]
  n: number
  unread: number
  ssim_mean: number | null
  ssim_p5: number | null
  ssim_worst: number | null
  speed: number | null
  /** Every read: `[frame, mean, p5]`, SSIM to 0.001, in arrival order. */
  reads: [number, number, number][]
  agent_id: string | null
  agent_org_id?: string
  target_fps?: number
  width?: number
  height?: number
  codec?: string
  chroma?: string
  carrier?: string
  render?: string
  decoder_hw?: boolean
}

export interface RcSsimUploadContext {
  tenantId: string | null
  agentOrgId?: string | null
  agentId: string | null
  sessionId: string | null
  join?: RcL4Join | null
}

export interface RcSsimUploadBody {
  tenant_id: string
  source: 'browser'
  session_id?: string
  lines: [
    {
      ts: { $date: { $numberLong: string } }
      level: 'INFO'
      target: typeof RC_SSIM_LOG_TARGET
      msg: string
      fields: RcSsimRecordFields
    },
  ]
}

const OBJECT_ID_HEX = /^[0-9a-f]{24}$/
const hexOrNull = (v: string | null | undefined) => (v && OBJECT_ID_HEX.test(v) ? v : null)
const RECORD_NAME = /^[a-z0-9][a-z0-9_.-]{0,31}$/

/** One batch → one `rc.ssim` line. Pure; null without a tenant to file it
 *  under. Scores, frame numbers, ids and the session's join, as `rc.l4`'s:
 *  never a pixel. */
export function buildSsimUpload(
  batch: ScrollBatch,
  ctx: RcSsimUploadContext,
  nowMs: number = Date.now(),
): RcSsimUploadBody | null {
  const tenantId = hexOrNull(ctx.tenantId)
  if (!tenantId) return null
  const s = scrollStats(batch)
  const fields: RcSsimRecordFields = {
    v: RC_SSIM_RECORD_VERSION,
    paths: batch.paths,
    n: s.n,
    unread: s.unread,
    ssim_mean: thousandth(s.mean),
    ssim_p5: thousandth(s.p5),
    ssim_worst: thousandth(s.worst),
    speed: s.speed,
    reads: batch.reads.map((r) => [r.frame, thousandth(r.mean)!, thousandth(r.p5)!]),
    agent_id: hexOrNull(ctx.agentId),
  }
  const agentOrg = hexOrNull(ctx.agentOrgId)
  if (agentOrg && agentOrg !== tenantId) fields.agent_org_id = agentOrg
  const whole = (v: unknown) => (typeof v === 'number' && Number.isFinite(v) && v > 0 && v < 100_000 ? Math.round(v) : null)
  const name = (v: unknown) => (typeof v === 'string' && RECORD_NAME.test(v) ? v : null)
  // The frame's own size first: a scaled stream is why a batch reads low.
  const width = whole(batch.w) ?? whole(ctx.join?.width)
  const height = whole(batch.h) ?? whole(ctx.join?.height)
  if (width !== null && height !== null) {
    fields.width = width
    fields.height = height
  }
  const j = ctx.join
  if (j) {
    const targetFps = whole(j.targetFps)
    if (targetFps !== null) fields.target_fps = targetFps
    const codec = name(j.codec)
    if (codec) fields.codec = codec
    const chroma = name(j.chroma)
    if (chroma) fields.chroma = chroma
    const carrier = name(j.carrier)
    if (carrier) fields.carrier = carrier
    const render = name(j.render)
    if (render) fields.render = render
    if (typeof j.decoderHw === 'boolean') fields.decoder_hw = j.decoderHw
  }
  const sessionId = hexOrNull(ctx.sessionId)
  return {
    tenant_id: tenantId,
    source: 'browser',
    ...(sessionId ? { session_id: sessionId } : {}),
    lines: [
      {
        ts: { $date: { $numberLong: String(Math.round(nowMs)) } },
        level: 'INFO',
        target: RC_SSIM_LOG_TARGET,
        msg: formatScrollLine(s, batch.paths, fields.width ?? null, fields.height ?? null),
        fields,
      },
    ],
  }
}

export interface RcSsimUploader {
  send(batch: ScrollBatch, ctx: RcSsimUploadContext, opts?: { final?: boolean }): void
  sentCount(): number
}

/** Fire-and-forget, rate-capped, never throws: `createL4Uploader`'s rules and
 *  caps (full batches and a run's last capped apart), for an `rc.ssim` line. */
export function createSsimUploader(
  deps: {
    fetch?: (input: string, init: RequestInit) => Promise<unknown>
    now?: () => number
  } = {},
): RcSsimUploader {
  const now = deps.now ?? (() => Date.now())
  const fulls = { cap: BENCH_UPLOAD_MAX_PER_MIN, at: [] as number[] }
  const finals = { cap: BENCH_UPLOAD_FINAL_MAX_PER_MIN, at: [] as number[] }
  let sent = 0
  return {
    send(batch, ctx, opts) {
      try {
        const nowMs = now()
        const body = buildSsimUpload(batch, ctx, nowMs)
        if (!body) return
        const recent = opts?.final ? finals : fulls
        while (recent.at.length > 0 && nowMs - recent.at[0]! >= 60_000) recent.at.shift()
        if (recent.at.length >= recent.cap) return
        recent.at.push(nowMs)
        const init: RequestInit = {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body),
          keepalive: true,
          credentials: 'same-origin',
        }
        const p = deps.fetch
          ? deps.fetch(RC_CONNECT_UPLOAD_PATH, init)
          : typeof globalThis.fetch === 'function'
            ? globalThis.fetch(RC_CONNECT_UPLOAD_PATH, init)
            : null
        if (!p) return
        sent += 1
        void Promise.resolve(p).then(
          () => undefined,
          () => undefined,
        )
      } catch {
        /* never let a diagnostic reach the session */
      }
    },
    sentCount() {
      return sent
    },
  }
}

/** The `<video>` path's reader: every `SCROLL_READ_EVERY_MS`, the presented
 *  frame's three pieces through a small canvas (`readVideoScroll`). */
export interface VideoScrollSampler {
  stop(): void
}

type RvfcVideo = HTMLVideoElement & {
  requestVideoFrameCallback?: (cb: (now: number) => void) => number
  cancelVideoFrameCallback?: (handle: number) => void
}

export function createVideoScrollSampler(deps: {
  findVideo: () => HTMLVideoElement | null
  onSample: (sample: ScrollSample) => void
  read?: (video: HTMLVideoElement) => ScrollSample | null
  setTimer?: (fn: () => void, ms: number) => unknown
  clearTimer?: (handle: unknown) => void
}): VideoScrollSampler {
  const read = deps.read ?? readVideoScroll
  const setTimer = deps.setTimer ?? ((fn: () => void, ms: number) => setTimeout(fn, ms))
  const clearTimer = deps.clearTimer ?? ((h: unknown) => clearTimeout(h as ReturnType<typeof setTimeout>))
  let timer: unknown = null
  let handle: number | null = null
  let video: RvfcVideo | null = null
  let stopped = false

  // One read on the next presented frame, then wait out the interval. A data
  // channel session has a `<video>` that never presents: then nothing reads.
  function tick() {
    timer = null
    if (stopped) return
    video = deps.findVideo() as RvfcVideo | null
    if (video && typeof video.requestVideoFrameCallback === 'function') {
      const v = video
      handle = v.requestVideoFrameCallback(() => {
        handle = null
        if (stopped) return
        let sample: ScrollSample | null = null
        try {
          sample = read(v)
        } catch {
          sample = null
        }
        if (sample) deps.onSample(sample)
        timer = setTimer(tick, SCROLL_READ_EVERY_MS)
      })
      return
    }
    timer = setTimer(tick, SCROLL_READ_EVERY_MS)
  }

  timer = setTimer(tick, SCROLL_READ_EVERY_MS)
  return {
    stop() {
      stopped = true
      if (timer !== null) clearTimer(timer)
      timer = null
      if (handle !== null && video?.cancelVideoFrameCallback) video.cancelVideoFrameCallback(handle)
      handle = null
      video = null
    },
  }
}

let scrollCanvas: HTMLCanvasElement | null = null

/** Draw the presented frame's three pieces into a small canvas, laid out as
 *  `scrollPieces` says, and read it as the scroll page. Null with no frame. */
export function readVideoScroll(video: HTMLVideoElement): ScrollSample | null {
  const w = video.videoWidth
  const h = video.videoHeight
  if (!w || !h) return null
  const pieces = scrollPieces(w, h)
  if (!pieces) return { read: null, w, h }
  scrollCanvas ??= document.createElement('canvas')
  const c = scrollCanvas
  if (c.width !== SCROLL_PIECES.w) c.width = SCROLL_PIECES.w
  if (c.height !== SCROLL_PIECES.h) c.height = SCROLL_PIECES.h
  const ctx = c.getContext('2d', { willReadFrequently: true })
  if (!ctx) return null
  ctx.fillStyle = '#808080'
  ctx.fillRect(0, 0, c.width, c.height)
  for (const p of pieces) ctx.drawImage(video, p.sx, p.sy, p.w, p.h, p.dx, p.dy, p.w, p.h)
  const px = ctx.getImageData(0, 0, c.width, c.height).data
  const luma = lumaFromRgba(px, c.width, c.height, c.width * 4, 'rgba')
  return { read: readScrollPieces(luma, false), w, h }
}
