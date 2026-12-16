// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-167 R12 part 3 (N15) — text in motion, read at 1:1. The scroll page
// (`scripts/rc-bench/scroll.html`) and its model here must draw the same
// pixels, so the page's own model script is evaluated and pinned against this
// one. Then the score on fixed vectors: block-luma SSIM, and a whole decoded
// frame read back to its frame number, its speed and its score.
import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import {
  SCROLL_MAX_SPEED,
  SCROLL_PAGE,
  SCROLL_PERIOD,
  SCROLL_REGION,
  blockLumaSsim,
  docLuma,
  mix,
  paintMarkerLuma,
  readScrollFrame,
  referenceLuma,
  scrollOffset,
} from '@/workers/rc-scroll-page'
import { decodeLumaAt } from '@/workers/rc-bench-marker'

const HERE = dirname(fileURLToPath(import.meta.url))
const PAGE = readFileSync(join(HERE, '..', '..', '..', '..', 'scripts', 'rc-bench', 'scroll.html'), 'utf8')

interface PageModel {
  SCROLL_PAGE: typeof SCROLL_PAGE
  SCROLL_PERIOD: number
  SCROLL_MAX_SPEED: number
  docLuma: typeof docLuma
  scrollOffset: typeof scrollOffset
  paintMarkerLuma: typeof paintMarkerLuma
  fillRefusal: (innerW: number, innerH: number, screenW: number, screenH: number) => string | null
}

/** The page's `<script id="scroll-model">`, run on its own: it touches nothing
 *  but its own functions. */
function pageModel(): PageModel {
  const m = PAGE.match(/<script id="scroll-model">([\s\S]*?)<\/script>/)
  expect(m, 'scroll.html keeps its model in <script id="scroll-model">').not.toBeNull()
  return new Function(
    `${m![1]}; return { SCROLL_PAGE, SCROLL_PERIOD, SCROLL_MAX_SPEED, docLuma, scrollOffset, paintMarkerLuma, fillRefusal }`,
  )() as PageModel
}

/** A decoded frame of the page: its pixels at 1:1, both markers painted. */
function pageFrame(frame: number, speed: number, w = 640, h = 400): Uint8Array {
  const luma = referenceLuma(frame, speed, 0, 0, w, h)
  paintMarkerLuma(luma, w, h, w, 'bottom-left', frame)
  paintMarkerLuma(luma, w, h, w, 'bottom-right', speed)
  return luma
}

describe('N15 — the page draws what its model says', () => {
  it('has the same layout and period as the page', () => {
    const page = pageModel()
    expect(page.SCROLL_PAGE).toEqual(SCROLL_PAGE)
    expect(page.SCROLL_PERIOD).toBe(SCROLL_PERIOD)
    expect(page.SCROLL_MAX_SPEED).toBe(SCROLL_MAX_SPEED)
    expect(SCROLL_PERIOD).toBe(10_240)
  })

  it('draws every sampled pixel, offset and marker exactly as the model', () => {
    const page = pageModel()
    for (let y = -40; y < SCROLL_PERIOD + 40; y += 13) {
      for (let x = 0; x < 1_320; x += 5) expect(page.docLuma(x, y), `(${x}, ${y})`).toBe(docLuma(x, y))
    }
    for (const [f, s] of [[0, 1], [77, 4], [4_095, 64], [4_096, 4], [9_999, 7]] as const) {
      expect(page.scrollOffset(f, s)).toBe(scrollOffset(f, s))
    }
    for (const corner of ['bottom-left', 'bottom-right'] as const) {
      const a = new Uint8Array(400 * 60)
      const b = new Uint8Array(400 * 60)
      expect(page.paintMarkerLuma(a, 400, 60, 400, corner, 1_234)).toBe(true)
      expect(paintMarkerLuma(b, 400, 60, 400, corner, 1_234)).toBe(true)
      expect(Array.from(a)).toEqual(Array.from(b))
    }
  })

  // #5017's review, m1: the read assumes the page's (0, 0) is the frame's.
  // A page that starts lower still reads both bottom markers, and would
  // file a wrong, low score, so the page refuses unless it is the screen.
  it('starts only when it is the whole screen, and says why it does not', () => {
    const { fillRefusal } = pageModel()
    expect(fillRefusal(1920, 1080, 1920, 1080)).toBeNull()
    expect(fillRefusal(1512, 982, 1512, 982), 'a Mac without a notch band').toBeNull()
    // Full screen on a MacBook with a camera notch: the system puts the
    // window below the band, so the page is short at the top.
    const notch = fillRefusal(1512, 945, 1512, 982)!
    expect(notch).toContain('Not started')
    expect(notch).toContain('1512 x 945')
    expect(notch).toContain('1512 x 982')
    expect(notch).toContain('notch')
    // A maximised window with its tab strip, and the full-screen-refused
    // fallback, which leaves the page windowed.
    expect(fillRefusal(1920, 960, 1920, 1080)).toContain('notch band, a tab strip')
    const windowed = fillRefusal(1280, 720, 1920, 1080)!
    expect(windowed).toContain('not full screen')
    expect(windowed).toContain('press again')
    // Zoomed in: the page counts fewer CSS pixels than the screen.
    expect(fillRefusal(1536, 864, 1920, 1080)).toContain('100 % zoom')
  })

  it('is text: small glyphs on paper, about one pixel in eight inked, and a whole-pixel scroll', () => {
    const ref = referenceLuma(77, 4, SCROLL_REGION.x, SCROLL_REGION.y, SCROLL_REGION.w, SCROLL_REGION.h)
    const ink = ref.filter((v) => v === SCROLL_PAGE.ink).length / ref.length
    expect(ink).toBeGreaterThan(0.08)
    expect(ink).toBeLessThan(0.2)
    expect(new Set(ref)).toEqual(new Set([SCROLL_PAGE.ink, SCROLL_PAGE.paper]))
    // Frame 78 at 4 px a frame is frame 77 moved up by exactly 4 rows.
    const next = referenceLuma(78, 4, 0, 0, 64, 64)
    const moved = referenceLuma(77, 4, 0, 4, 64, 64)
    expect(Array.from(next)).toEqual(Array.from(moved))
    expect(mix(0)).toBe(0)
  })
})

describe('N15 — block-luma SSIM on fixed vectors', () => {
  it('scores a plane against itself 1, every block', () => {
    const ref = referenceLuma(5, 4, 32, 32, 16, 16)
    expect(blockLumaSsim(ref, 16, ref, 16, 16, 16)).toEqual({ mean: 1, p5: 1, blocks: 4 })
  })

  it('scores two flat blocks by their means alone, and a checker against its inverse below zero', () => {
    const a = new Array(64).fill(100)
    const b = new Array(64).fill(110)
    // ((2·100·110 + C1)(C2)) / ((100² + 110² + C1)(C2)), C1 = 6.5025
    expect(blockLumaSsim(a, 8, b, 8, 8, 8)!.mean).toBeCloseTo(0.9954764440915066, 12)
    const checker: number[] = []
    const inverse: number[] = []
    for (let i = 0; i < 64; i++) {
      const v = (Math.floor(i / 8) + (i % 8)) % 2 ? 200 : 50
      checker.push(v)
      inverse.push(250 - v)
    }
    expect(blockLumaSsim(checker, 8, inverse, 8, 8, 8)!.mean).toBeCloseTo(-0.9896498415243903, 12)
  })

  it('reads each plane with its own stride, and scores no region without a whole block', () => {
    const ref = referenceLuma(9, 2, 32, 32, 16, 16)
    const wide = new Uint8Array(40 * 16)
    for (let y = 0; y < 16; y++) wide.set(ref.subarray(y * 16, y * 16 + 16), y * 40 + 3)
    expect(blockLumaSsim(wide.subarray(3), 40, ref, 16, 16, 16)!.mean).toBe(1)
    expect(blockLumaSsim(ref, 16, ref, 16, 7, 16)).toBeNull()
  })

  it('tells text from the next frame of the same text, and holds through light noise', () => {
    const { x, y, w, h } = SCROLL_REGION
    const a = referenceLuma(77, 4, x, y, w, h)
    const next = blockLumaSsim(a, w, referenceLuma(78, 4, x, y, w, h), w, w, h)!
    expect(next.blocks).toBe(1_024)
    expect(next.mean).toBeCloseTo(0.09455979205925232, 9)
    expect(next.p5).toBeLessThan(0)
    const noisy = a.map((v, i) => Math.max(0, Math.min(255, v + ((mix(i) % 7) - 3))))
    const n = blockLumaSsim(a, w, noisy, w, w, h)!
    expect(n.mean).toBeCloseTo(0.9928011480246236, 9)
    expect(n.p5).toBeGreaterThan(0.9)
  })
})

describe('N15 — a decoded frame read at 1:1', () => {
  it('reads its frame number and speed from the two markers, and scores 1 when nothing was lost', () => {
    const luma = pageFrame(77, 4)
    expect(decodeLumaAt('bottom-left', luma, 640, 400, 640)).toBe(77)
    const r = readScrollFrame(luma, 640, 400, 640)
    expect(r).toEqual({ frame: 77, speed: 4, ssim: { mean: 1, p5: 1, blocks: 1_024 } })
  })

  it('scores the frame the marker names: a picture one frame stale reads low', () => {
    const stale = pageFrame(76, 4)
    paintMarkerLuma(stale, 640, 400, 640, 'bottom-left', 77)
    const r = readScrollFrame(stale, 640, 400, 640)!
    expect(r.frame).toBe(77)
    expect(r.ssim.mean).toBeLessThan(0.3)
  })

  it('reads a limited-range Y plane against a limited-range reference', () => {
    const full = pageFrame(300, 8)
    const y = full.map((v) => Math.round(16 + (v * 219) / 255))
    expect(readScrollFrame(y, 640, 400, 640, { limited: true })!.ssim.mean).toBe(1)
    expect(readScrollFrame(y, 640, 400, 640)!.ssim.mean).toBeLessThan(1)
  })

  it('reads nothing without both markers, at a speed the page does not offer, or with no room above the markers', () => {
    const blank = new Uint8Array(640 * 400).fill(SCROLL_PAGE.paper)
    expect(readScrollFrame(blank, 640, 400, 640)).toBeNull()
    const fast = pageFrame(10, 4)
    paintMarkerLuma(fast, 640, 400, 640, 'bottom-right', SCROLL_MAX_SPEED + 1)
    expect(readScrollFrame(fast, 640, 400, 640)).toBeNull()
    expect(readScrollFrame(pageFrame(10, 4, 640, 300), 640, 300, 640)).toBeNull()
  })
})
