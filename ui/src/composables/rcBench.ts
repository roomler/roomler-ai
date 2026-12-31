// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-16 L4 — input to photon in the real viewer: the main thread's half.
 *
 * In bench mode the viewer sends `{"t":"probe","seq":N}` on the input
 * channel. A bench agent (the synthetic source, `ROOMLERD_BENCH=1`) paints
 * the last probe it saw into a marker in the bottom-right of every frame
 * that follows. Whatever paints frames reads that marker back: a decode
 * worker (`rc-bench-sampler.ts`) or, on the plain `<video>` path, the
 * sampler here. The first painted frame carrying `N` ends the round trip,
 * and `paint − send` is input to photon minus the display's own latency.
 *
 * ⚠️ Both stamps must be on the page's clock, and `timeOrigin + now()` is
 * not one clock across contexts: each fixes its `timeOrigin` from the wall
 * clock when it starts, so a decode worker made after its page reads a
 * constant apart from it (#3566). The send is stamped here; a worker hands
 * its paint stamp back through the skew the page measured when it started
 * the worker (`rc-clock-cal.ts`), and the `<video>` sampler stamps on the
 * page's own clock. Without a measured skew (`roomler-rc-clock-cal=0`, or no
 * round trip fast enough to trust) a worker's stamp is its own, as before.
 *
 * Gated at every entry point. The knob `roomler-rc-bench` is honoured only
 * when the agent advertised `bench` in `AgentCaps.video`; the agent paints
 * only in a test-only build with bench mode on; the workers sample only
 * when their init says so; and probes ride `sendInput`'s channel, so a
 * session without INPUT sends none.
 *
 * ⚠️ Probes go out at a JITTERED interval. 250 ms is exactly 15 frames at
 * 60 fps: without jitter every probe lands on the same phase of the capture
 * clock, and a run reports one arbitrary point of the wait for the next
 * capture instead of its distribution. That follows from the arithmetic;
 * the agent's in-process harness (`agents/roomlerd/tests/l4_latency.rs`)
 * jitters for the same reason.
 */
import * as benchMarker from '../workers/rc-bench-marker'
import { RC_CONNECT_UPLOAD_PATH } from './rcConnectTimingUpload'
import { motionHzOf, type MotionRates } from './rcMotionBench'

export const BENCH_STORAGE_KEY = 'roomler-rc-bench'
/** The capability an agent advertises in `AgentCaps.video` when a frame
 *  will answer a probe. */
export const BENCH_CAP = 'bench'
export const BENCH_PROBE_EVERY_MS = 250
/** At least one frame interval at 30 fps, so probes land on every phase. */
export const BENCH_PROBE_JITTER_MS = 34
/** A probe not answered by then is counted lost: the input channel is
 *  unreliable by design, and a lost probe must not hold a slot forever. */
export const BENCH_PROBE_TTL_MS = 2_000
/** Round trips per uploaded record (about ten seconds of probing). */
export const BENCH_UPLOAD_EVERY = 40
/** At most this many full batches a minute; one per ~10 s is the steady state. */
export const BENCH_UPLOAD_MAX_PER_MIN = 6
/** #4664 — a run's last batch (the flush at its stop) is capped apart from
 *  the full batches. Under their cap, a stop within ~6.5 s of a run's last
 *  full batch made it the seventh record of a minute and lost it, in any run
 *  that probed for longer than one. A run ends once, so more than this many a
 *  minute is a session that flaps, and the bench must not add a post to each
 *  of its attempts. Both caps together: at most 12 records a minute, FR-22's
 *  ceiling (`RC_CONNECT_UPLOAD_MAX_PER_MIN`). */
export const BENCH_UPLOAD_FINAL_MAX_PER_MIN = 6
export const RC_L4_LOG_TARGET = 'rc.l4'
/** Bump when `fields` changes shape. */
export const RC_L4_RECORD_VERSION = 1

/** Where a frame was painted, so a record says which path it measured.
 *  Records from pages before FR-135 R13's second PR may also say
 *  `webcodecs`, the RTP transform worker that PR deleted. */
export type BenchPath = 'video' | 'hevc' | 'vp9-444'

/** How a session times input to photon.
 *  - `probe`: the agent paints the probe itself. Only a synthetic-source
 *    build with bench mode on can, and it advertises `bench`.
 *  - `target`: `roomlerd probe-target` paints it, a window on the host whose
 *    marker changes when a real pointer move reaches one of its cells. Any
 *    build; Windows, macOS and X11 hosts (N17). The probe is a pointer move,
 *    so the round trip also counts injection and the host's compositor.
 *  - `motion`: FR-167 R12 (N4). `target`'s window under a pointer that never
 *    stops, through the coalescer (`rcMotionBench.ts`), so the round trip
 *    counts what the coalescer held the move for as well.
 *  - `scroll`: FR-167 R12 part 3 (N15). The host shows
 *    `scripts/rc-bench/scroll.html`; no probe and no input is sent, and the
 *    decode worker (or the `<video>` reader) scores the text twice a second
 *    (`rcScrollBench.ts`). Any build, like `target`. */
export type BenchMode = 'probe' | 'target' | 'motion' | 'scroll'

/** `roomler-rc-bench`: `1` → `probe`, `target` → `target`, `motion` or
 *  `motion:<moves a second>` → `motion`, `scroll` → `scroll`, anything else off.
 *  Read once per session, like every other `roomler-rc-*` knob. */
export function storedBenchMode(): BenchMode | null {
  try {
    const v = globalThis.localStorage?.getItem(BENCH_STORAGE_KEY)
    if (motionHzOf(v) !== null) return 'motion'
    return v === '1' ? 'probe' : v === 'target' ? 'target' : v === 'scroll' ? 'scroll' : null
  } catch {
    return null
  }
}

/** N4 — the moves a second `motion` mode makes; null in any other mode. */
export function storedMotionHz(): number | null {
  try {
    return motionHzOf(globalThis.localStorage?.getItem(BENCH_STORAGE_KEY))
  } catch {
    return null
  }
}

/** `roomler-rc-bench=1` in localStorage: probe mode asked for. */
export function storedBench(): boolean {
  return storedBenchMode() === 'probe'
}

/** The mode a session runs. `probe` only when the agent advertised `bench`:
 *  a probe sent to anything else is noise on the input channel and a number
 *  nobody can read. `target`, `motion` and `scroll` whenever asked: the window
 *  or the page answers them, not the agent, and the operator who set the knob
 *  started it. */
export function benchSessionMode(
  mode: BenchMode | null,
  videoCaps: readonly string[] | null | undefined,
): BenchMode | null {
  if (mode === 'probe') return (videoCaps ?? []).includes(BENCH_CAP) ? 'probe' : null
  return mode
}

/** Probe mode is on for a session: asked for AND advertised. */
export function benchSessionActive(knob: boolean, videoCaps: readonly string[] | null | undefined): boolean {
  return benchSessionMode(knob ? 'probe' : null, videoCaps) === 'probe'
}

/** `roomlerd probe-target`'s layout (`agents/roomlerd/src/probe_target.rs`),
 *  in the host monitor's physical pixels: 144 wide, a 32 px pad of 16 cells
 *  × 9 px above the 48 px marker area, flush in the bottom-right corner. */
export const PROBE_TARGET = { width: 144, height: 80, padH: 32, cells: 16, cellW: 9 } as const

/** A cell's centre in a `monW × monH` monitor's own pixels, or null outside
 *  1..16 or on a monitor too small for the window. Mirrors
 *  `probe_target::cell_centre`; both suites pin the same vectors. */
export function probeTargetCellCentre(monW: number, monH: number, cell: number): { x: number; y: number } | null {
  const t = PROBE_TARGET
  if (!Number.isInteger(cell) || cell < 1 || cell > t.cells || monW < t.width || monH < t.height) return null
  return {
    x: monW - t.width + (cell - 1) * t.cellW + Math.floor(t.cellW / 2),
    y: monH - t.height + t.padH / 2,
  }
}

/** The same point as the normalised coordinates a `mouse_move` carries, `row`
 *  pixels under the centre (N4's motion stays in its cell that way). The agent
 *  maps `round(x · (w − 1))` (`map_normalised_to_virtual`), so dividing by
 *  `w − 1` lands on the pixel exactly. */
export function probeTargetPointer(monW: number, monH: number, cell: number, row = 0): { x: number; y: number } | null {
  const c = probeTargetCellCentre(monW, monH, cell)
  if (!c) return null
  return { x: c.x / (monW - 1), y: (c.y + row) / (monH - 1) }
}

/** FR-167 R12 part 3 (N5) — `probe_target::cell_cursor`: the cursor
 *  `roomlerd probe-target` shows while the pointer is in a cell, `side` px
 *  square, a `grid × grid` of blocks carrying `word(cell)` (the cell and its
 *  CRC-4) most significant bit first, row by row; black is 1, white 0. Its
 *  Rust side reads this line (`the_viewers_mirror_carries_this_geometry`). */
export const PROBE_CURSOR = { side: 32, grid: 4 } as const

/** The cell a `cursor:shape` image carries (BGRA, top-down, `w × h`), read
 *  at each block's centre, or null for any other cursor: not square, a block
 *  neither clearly black nor clearly white or not opaque, or a CRC that does
 *  not match. Any square whose side is a multiple of the grid reads, so a
 *  cursor an OS drew larger still does. Mirrors `probe_target::cursor_cell`. */
export function probeCursorCell(bgra: ArrayLike<number>, w: number, h: number): number | null {
  const g = PROBE_CURSOR.grid
  if (!Number.isInteger(w) || w !== h || w < g || w % g !== 0 || bgra.length < w * h * 4) return null
  const block = w / g
  let word = 0
  for (let by = 0; by < g; by++) {
    for (let bx = 0; bx < g; bx++) {
      const x = bx * block + Math.floor(block / 2)
      const y = by * block + Math.floor(block / 2)
      const i = (y * w + x) * 4
      if ((bgra[i + 3] ?? 0) < 0xc0) return null
      const luma = Math.floor((299 * (bgra[i + 2] ?? 0) + 587 * (bgra[i + 1] ?? 0) + 114 * (bgra[i] ?? 0)) / 1000)
      if (luma > 63 && luma < 193) return null
      word = (word << 1) | (luma <= 63 ? 1 : 0)
    }
  }
  const cell = word >> 4
  return cell >= 1 && cell <= PROBE_TARGET.cells && benchMarker.word(cell) === word ? cell : null
}

export interface BenchStats {
  n: number
  lost: number
  p50: number | null
  p95: number | null
  min: number | null
  max: number | null
}

export function quantile(sorted: readonly number[], p: number): number | null {
  if (sorted.length === 0) return null
  return sorted[Math.round((sorted.length - 1) * p)] ?? null
}

export function benchStats(rtts: readonly number[], lost: number): BenchStats {
  const s = [...rtts].sort((a, b) => a - b)
  return {
    n: s.length,
    lost,
    p50: quantile(s, 0.5),
    p95: quantile(s, 0.95),
    min: s[0] ?? null,
    max: s[s.length - 1] ?? null,
  }
}

export interface BenchProberDeps {
  /** Send one probe; false when the channel could not take it. */
  send: (probe: { t: 'probe'; seq: number }) => boolean
  /** Tell every sampler that probe `seq` is outstanding. */
  arm: (seq: number) => void
  /** A batch of round trips is ready: every BENCH_UPLOAD_EVERY, and on stop.
   *  `final` is true for the batch that stop() flushes, the run's last. */
  flush?: (batch: BenchBatch, final: boolean) => void
  now?: () => number
  random?: () => number
  setTimer?: (fn: () => void, ms: number) => unknown
  clearTimer?: (handle: unknown) => void
  /** Probe numbers run 1..maxSeq. 4095 for the agent's 12-bit probe; 16 for
   *  `probe-target`, whose cells are the numbers. */
  maxSeq?: number
}

export interface BenchBatch {
  rtts: number[]
  lost: number
  paths: BenchPath[]
  /** FR-167 R12 part 3 (N5), target mode: each move sent → the host's
   *  cursor message showing its cell's cursor. Absent until a cursor answered
   *  in this run: a host whose cursor channel sends no shape (a Mac draws the
   *  pointer into its frames) counts nothing, not every move lost. */
  cursor?: { rtts: number[]; lost: number }
}

export interface BenchProber {
  start(): void
  /** Stop probing and flush what was measured. */
  stop(): void
  /** A frame carrying `seq` was painted at `paintedAt` (the page's epoch ms). Returns
   *  the round trip, or null for a probe this prober did not send, sent
   *  already answered, or expired. */
  onPainted(seq: number, paintedAt: number, path: BenchPath): number | null
  /** N5 — a cursor message showing cell `seq`'s cursor arrived at
   *  `arrivedAt` (the page's epoch ms). Returns the round trip, or null for a
   *  move this prober did not send, already answered, or expired. */
  onCursor(seq: number, arrivedAt: number): number | null
  stats(): BenchStats
  /** N5 — the cursor's round trips so far; null until one answered. */
  cursorStats(): BenchStats | null
  running(): boolean
}

export function createBenchProber(deps: BenchProberDeps): BenchProber {
  const now = deps.now ?? (() => performance.timeOrigin + performance.now())
  const random = deps.random ?? Math.random
  const setTimer = deps.setTimer ?? ((fn: () => void, ms: number) => setTimeout(fn, ms))
  const clearTimer = deps.clearTimer ?? ((h: unknown) => clearTimeout(h as ReturnType<typeof setTimeout>))
  const maxSeq = Math.max(1, Math.min(deps.maxSeq ?? 0x0fff, 0x0fff))
  const sent = new Map<number, number>()
  let seq = 0
  let timer: unknown = null
  let lost = 0
  let batch: number[] = []
  let batchLost = 0
  let batchPaths = new Set<BenchPath>()
  const all: number[] = []
  // N5 — the same moves, timed to the cursor message instead of the paint.
  // Lost ones count only once a cursor answered in this run.
  const cursorSent = new Map<number, number>()
  let cursorSeen = false
  let cursorLost = 0
  let cursorBatch: number[] = []
  let cursorBatchLost = 0
  const cursorAll: number[] = []

  function expire(nowMs: number) {
    for (const [s, at] of sent) {
      if (nowMs - at > BENCH_PROBE_TTL_MS) {
        sent.delete(s)
        lost++
        batchLost++
      }
    }
    for (const [s, at] of cursorSent) {
      if (nowMs - at > BENCH_PROBE_TTL_MS) {
        cursorSent.delete(s)
        if (cursorSeen) {
          cursorLost++
          cursorBatchLost++
        }
      }
    }
  }

  function flush(final: boolean) {
    if (batch.length === 0 && batchLost === 0 && cursorBatch.length === 0 && cursorBatchLost === 0) return
    const out: BenchBatch = { rtts: batch, lost: batchLost, paths: [...batchPaths] }
    if (cursorSeen) out.cursor = { rtts: cursorBatch, lost: cursorBatchLost }
    deps.flush?.(out, final)
    batch = []
    batchLost = 0
    batchPaths = new Set()
    cursorBatch = []
    cursorBatchLost = 0
  }

  function tick() {
    timer = null
    const nowMs = now()
    expire(nowMs)
    // 1..maxSeq: the agent keeps 12 bits, an all-zero word paints a black
    // grid, and probe-target's cells are numbered from 1, so 0 is never used.
    // With 16 numbers and a 2 s expiry at ~4 probes a second, a number is
    // never reused while its last probe could still be in flight.
    seq = (seq % maxSeq) + 1
    if (deps.send({ t: 'probe', seq })) {
      sent.set(seq, nowMs)
      cursorSent.set(seq, nowMs)
      deps.arm(seq)
    }
    schedule()
  }

  function schedule() {
    timer = setTimer(tick, BENCH_PROBE_EVERY_MS + Math.floor(random() * BENCH_PROBE_JITTER_MS))
  }

  return {
    start() {
      if (timer === null) schedule()
    },
    stop() {
      if (timer !== null) clearTimer(timer)
      timer = null
      // What is still in flight never had its full TTL: dropped, not lost.
      expire(now())
      sent.clear()
      cursorSent.clear()
      flush(true)
    },
    onPainted(s, paintedAt, path) {
      const at = sent.get(s)
      if (at === undefined) return null
      sent.delete(s)
      const rtt = paintedAt - at
      if (!Number.isFinite(rtt) || rtt < 0) return null
      all.push(rtt)
      batch.push(rtt)
      batchPaths.add(path)
      if (batch.length >= BENCH_UPLOAD_EVERY) flush(false)
      return rtt
    },
    onCursor(s, arrivedAt) {
      const at = cursorSent.get(s)
      if (at === undefined) return null
      const rtt = arrivedAt - at
      if (!Number.isFinite(rtt) || rtt < 0) return null
      cursorSent.delete(s)
      cursorSeen = true
      cursorAll.push(rtt)
      cursorBatch.push(rtt)
      return rtt
    },
    stats() {
      return benchStats(all, lost)
    },
    cursorStats() {
      return cursorSeen ? benchStats(cursorAll, cursorLost) : null
    },
    running() {
      return timer !== null
    },
  }
}

/** The `<video>` path's sampler. While a probe is outstanding it reads the
 *  bottom-right marker of each presented frame through a small canvas,
 *  stamped with `requestVideoFrameCallback`'s `presentationTime` (when the
 *  frame was submitted for composition, the `<video>` analogue of a worker's
 *  paint call). */
export interface VideoBenchSampler {
  arm(seq: number): void
  stop(): void
}

export interface VideoBenchSamplerDeps {
  findVideo: () => HTMLVideoElement | null
  onProbe: (seq: number, paintedAt: number) => void
  /** Reads the probe from the presented frame; injected for tests. */
  read?: (video: HTMLVideoElement) => number | null
  now?: () => number
}

type RvfcVideo = HTMLVideoElement & {
  requestVideoFrameCallback?: (cb: (now: number, md: { presentationTime?: number }) => void) => number
  cancelVideoFrameCallback?: (handle: number) => void
}

export function createVideoBenchSampler(deps: VideoBenchSamplerDeps): VideoBenchSampler {
  const now = deps.now ?? (() => performance.now())
  const read = deps.read ?? readVideoProbe
  const armed = new Map<number, number>()
  let handle: number | null = null
  let video: RvfcVideo | null = null

  function prune(nowMs: number) {
    for (const [s, at] of armed) if (nowMs - at > BENCH_PROBE_TTL_MS) armed.delete(s)
  }

  function onFrame(_now: number, md: { presentationTime?: number }) {
    handle = null
    const v = video
    if (!v) return
    prune(now())
    if (armed.size === 0) return
    const presented = typeof md.presentationTime === 'number' ? md.presentationTime : performance.now()
    let s: number | null = null
    try {
      s = read(v)
    } catch {
      s = null
    }
    if (s !== null && armed.delete(s)) deps.onProbe(s, performance.timeOrigin + presented)
    if (armed.size > 0) request()
  }

  function request() {
    const v = video
    if (!v || handle !== null || typeof v.requestVideoFrameCallback !== 'function') return
    handle = v.requestVideoFrameCallback(onFrame)
  }

  return {
    arm(s) {
      video = deps.findVideo() as RvfcVideo | null
      if (!video) return
      // On a data-channel path a `<video>` may exist and never present a
      // frame, so expiry cannot wait for a frame callback.
      const nowMs = now()
      prune(nowMs)
      armed.set(s & 0x0fff, nowMs)
      request()
    },
    stop() {
      if (handle !== null && video?.cancelVideoFrameCallback) video.cancelVideoFrameCallback(handle)
      handle = null
      armed.clear()
      video = null
    },
  }
}

let probeCanvas: HTMLCanvasElement | null = null

/** Draw the presented frame's bottom-right region into a small canvas and
 *  read the probe marker from it. */
export function readVideoProbe(video: HTMLVideoElement): number | null {
  const region = benchMarker.probeRegion(video.videoWidth, video.videoHeight)
  if (!region) return null
  probeCanvas ??= document.createElement('canvas')
  const c = probeCanvas
  if (c.width !== region.width) c.width = region.width
  if (c.height !== region.height) c.height = region.height
  const ctx = c.getContext('2d', { willReadFrequently: true })
  if (!ctx) return null
  ctx.drawImage(video, region.x, region.y, region.width, region.height, 0, 0, region.width, region.height)
  const px = ctx.getImageData(0, 0, region.width, region.height).data
  const luma = benchMarker.lumaFromRgba(px, region.width, region.height, region.width * 4, 'rgba')
  return benchMarker.decodeLumaAt('bottom-right', luma, region.width, region.height, region.width)
}

// ── the `rc.l4` record ──────────────────────────────────────────────────────

/** FR-135 R0 (N2) — what a batch measured, on the record itself: the agent's
 *  logs keep seven days, so a record that needs a join to say which cell it
 *  timed soon says nothing. Each is absent when the viewer did not know it. */
export interface RcL4Join {
  /** The rate the stream runs at: `rc:video-info`'s `fps`, else the grant in
   *  the media plan. */
  targetFps?: number | null
  /** The decoded frame's size. */
  width?: number | null
  height?: number | null
  /** `rc:video-info`'s `codec` (`h265`, `vp9`, `av1`, `h264`) and `chroma`. */
  codec?: string | null
  chroma?: string | null
  /** `direct` or `relay`: `rc:video-info`'s `transport`, the agent's verdict on
   *  whether the path is constrained. Coarser than the session row's carrier. */
  carrier?: string | null
  /** A decode worker's renderer: `2d`, `fsr` or `rcas`. */
  render?: string | null
  /** Whether the browser says the decode worker's decoder is hardware. */
  decoderHw?: boolean | null
  /** FR-167 R12 — what MediaCapabilities says of the stream the session runs,
   *  asked only on R12's path above 60 (`askDecodeClaim`). */
  claim?: { smooth: boolean; powerEfficient: boolean } | null
  /** N4 — `motion` mode's rates and the gap its moves went out at. */
  motion?: (MotionRates & { gapMs: number }) | null
}

export interface RcL4UploadContext {
  tenantId: string | null
  agentOrgId?: string | null
  agentId: string | null
  sessionId: string | null
  join?: RcL4Join | null
}

export interface RcL4RecordFields {
  v: typeof RC_L4_RECORD_VERSION
  paths: BenchPath[]
  n: number
  lost: number
  p50_ms: number | null
  p95_ms: number | null
  min_ms: number | null
  max_ms: number | null
  /** Every round trip in the batch, 0.1 ms resolution, in arrival order. */
  rtt_ms: number[]
  agent_id: string | null
  agent_org_id?: string
  /** FR-135 R0 (N2) — the join (`RcL4Join`), each absent when not known. */
  target_fps?: number
  width?: number
  height?: number
  codec?: string
  chroma?: string
  carrier?: string
  render?: string
  decoder_hw?: boolean
  /** FR-167 R12 part 3 (N5) — move sent → cursor message received, in
   *  target mode once a cursor answered (`BenchBatch.cursor`); absent means
   *  not counted, never zero. */
  cursor_n?: number
  cursor_lost?: number
  cursor_p50_ms?: number | null
  cursor_p95_ms?: number | null
  cursor_rtt_ms?: number[]
  /** FR-167 R12 — the browser's claim about this stream (`RcL4Join.claim`). */
  mc_smooth?: boolean
  mc_efficient?: boolean
  /** N4 — in `motion` mode alone: moves a second asked for, made and sent, and
   *  the coalescer's gap. A record without them timed no coalescer. */
  motion_hz?: number
  motion_made_hz?: number
  moves_hz?: number
  input_gap_ms?: number
}

export interface RcL4UploadBody {
  tenant_id: string
  source: 'browser'
  session_id?: string
  lines: [
    {
      ts: { $date: { $numberLong: string } }
      level: 'INFO'
      target: typeof RC_L4_LOG_TARGET
      msg: string
      fields: RcL4RecordFields
    },
  ]
}

const OBJECT_ID_HEX = /^[0-9a-f]{24}$/
const hexOrNull = (v: string | null | undefined) => (v && OBJECT_ID_HEX.test(v) ? v : null)
/** A name the record may carry: the agent's and the worker's own words. */
const RECORD_NAME = /^[a-z0-9][a-z0-9_.-]{0,31}$/
const tenth = (v: number | null) => (v === null ? null : Math.round(v * 10) / 10)

export function formatBenchLine(
  s: BenchStats,
  paths: readonly BenchPath[],
  cursor?: BenchStats | null,
  motion?: RcL4Join['motion'],
): string {
  const ms = (v: number | null) => (v === null ? '—' : `${v.toFixed(1)}ms`)
  const moved = motion
    ? ` motion=${motion.hz}/s made=${Math.round(motion.madeHz)}/s sent=${Math.round(motion.sentHz)}/s gap=${motion.gapMs}ms`
    : ''
  const line = `L4 n=${s.n} lost=${s.lost} p50=${ms(s.p50)} p95=${ms(s.p95)} max=${ms(s.max)} path=${paths.join('+') || '—'}${moved}`
  return cursor ? `${line} cursor n=${cursor.n} lost=${cursor.lost} p50=${ms(cursor.p50)} p95=${ms(cursor.p95)}` : line
}

/** One batch → one `rc.l4` line. Pure; null without a tenant to file it
 *  under. Timing metadata only: numbers, ids and the paint path. */
export function buildL4Upload(
  batch: BenchBatch,
  ctx: RcL4UploadContext,
  nowMs: number = Date.now(),
): RcL4UploadBody | null {
  const tenantId = hexOrNull(ctx.tenantId)
  if (!tenantId) return null
  const s = benchStats(batch.rtts, batch.lost)
  const fields: RcL4RecordFields = {
    v: RC_L4_RECORD_VERSION,
    paths: batch.paths,
    n: s.n,
    lost: s.lost,
    p50_ms: tenth(s.p50),
    p95_ms: tenth(s.p95),
    min_ms: tenth(s.min),
    max_ms: tenth(s.max),
    rtt_ms: batch.rtts.map((v) => Math.round(v * 10) / 10),
    agent_id: hexOrNull(ctx.agentId),
  }
  // N5 — the cursor's path, only where a cursor answered in the run.
  const c = batch.cursor ? benchStats(batch.cursor.rtts, batch.cursor.lost) : null
  if (c && batch.cursor) {
    fields.cursor_n = c.n
    fields.cursor_lost = c.lost
    fields.cursor_p50_ms = tenth(c.p50)
    fields.cursor_p95_ms = tenth(c.p95)
    fields.cursor_rtt_ms = batch.cursor.rtts.map((v) => Math.round(v * 10) / 10)
  }
  const agentOrg = hexOrNull(ctx.agentOrgId)
  if (agentOrg && agentOrg !== tenantId) fields.agent_org_id = agentOrg
  // FR-135 R0 (N2) — the join. Still timing metadata only: whole numbers and
  // short lowercase names, and anything else is left out.
  const j = ctx.join
  if (j) {
    const whole = (v: unknown) =>
      typeof v === 'number' && Number.isFinite(v) && v > 0 && v < 100_000 ? Math.round(v) : null
    const name = (v: unknown) => (typeof v === 'string' && RECORD_NAME.test(v) ? v : null)
    const targetFps = whole(j.targetFps)
    if (targetFps !== null) fields.target_fps = targetFps
    const width = whole(j.width)
    const height = whole(j.height)
    if (width !== null && height !== null) {
      fields.width = width
      fields.height = height
    }
    const codec = name(j.codec)
    if (codec) fields.codec = codec
    const chroma = name(j.chroma)
    if (chroma) fields.chroma = chroma
    const carrier = name(j.carrier)
    if (carrier) fields.carrier = carrier
    const render = name(j.render)
    if (render) fields.render = render
    if (typeof j.decoderHw === 'boolean') fields.decoder_hw = j.decoderHw
    if (j.claim) {
      fields.mc_smooth = j.claim.smooth
      fields.mc_efficient = j.claim.powerEfficient
    }
    if (j.motion) {
      fields.motion_hz = j.motion.hz
      fields.motion_made_hz = Math.round(j.motion.madeHz)
      fields.moves_hz = Math.round(j.motion.sentHz)
      fields.input_gap_ms = j.motion.gapMs
    }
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
        target: RC_L4_LOG_TARGET,
        msg: formatBenchLine(s, batch.paths, c, j?.motion),
        fields,
      },
    ],
  }
}

export interface RcL4Uploader {
  /** `final`: the batch is a run's last, the one its stop flushes (#4664). */
  send(batch: BenchBatch, ctx: RcL4UploadContext, opts?: { final?: boolean }): void
  sentCount(): number
}

/** Fire-and-forget, rate-capped, never throws: the FR-22 uploader's rules,
 *  for the same reasons (`rcConnectTimingUpload.ts`). A diagnostic must
 *  never become the incident. Full batches and a run's last batch are capped
 *  apart (#4664): the full batches before a stop can never take its batch's
 *  place, and a flapping session still posts a bounded number. */
export function createL4Uploader(
  deps: {
    fetch?: (input: string, init: RequestInit) => Promise<unknown>
    now?: () => number
    maxPerMinute?: number
    finalMaxPerMinute?: number
  } = {},
): RcL4Uploader {
  const now = deps.now ?? (() => Date.now())
  // What each kind sent in the last minute, under its own cap.
  const fulls = { cap: deps.maxPerMinute ?? BENCH_UPLOAD_MAX_PER_MIN, at: [] as number[] }
  const finals = { cap: deps.finalMaxPerMinute ?? BENCH_UPLOAD_FINAL_MAX_PER_MIN, at: [] as number[] }
  let sent = 0
  return {
    send(batch, ctx, opts) {
      try {
        const nowMs = now()
        const body = buildL4Upload(batch, ctx, nowMs)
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
