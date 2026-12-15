// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-167 R12 part 3 (N15) — text in motion, read at 1:1.
 *
 * `scripts/rc-bench/scroll.html` scrolls a page of small text by a whole
 * number of pixels a frame, full screen at the display's own pixels, and
 * paints its frame number into the bottom-left bench marker and its speed
 * into the bottom-right one (`capture::bench_marker`'s layout). Its text is
 * drawn from a font of its own (a hash, not the browser's rasterizer), so
 * every pixel of every frame follows from the frame number alone, and a viewer
 * can rebuild what the host showed and score what it decoded against it.
 *
 * This module is that page's model, mirrored by the page's
 * `<script id="scroll-model">` (`rc-scroll-page.spec.ts` evaluates the page's
 * copy and pins it against this one), plus the score: SSIM over 8 × 8 blocks
 * of luma, its mean and its 5th percentile, the worst text on screen.
 *
 * ⚠️ 1:1 or nothing. The score compares frame pixels with page pixels, so the
 * stream must carry the host's own size (no downscale) and the page must fill
 * the screen at a whole device-pixel ratio. A scaled stream reads as a low
 * score, not as an error: the record says the frame's size beside it.
 */
import { decodeLumaAt } from './rc-bench-marker'

/** The page's layout, in device pixels: 6 × 10 px character cells holding
 *  5 × 7 px glyphs, a left margin, and 1024 lines before the page repeats. */
export const SCROLL_PAGE = {
  cellW: 6,
  lineH: 10,
  glyphW: 5,
  glyphH: 7,
  glyphTop: 2,
  margin: 24,
  lines: 1024,
  glyphs: 32,
  /** Grey levels inside video range, so neither end clips in a limited-range
   *  encode. */
  ink: 16,
  paper: 235,
} as const

/** The page repeats every this many rows. */
export const SCROLL_PERIOD = SCROLL_PAGE.lines * SCROLL_PAGE.lineH
/** The fastest scroll the page offers, in px a frame. */
export const SCROLL_MAX_SPEED = 64

/** murmur3's 32-bit finaliser: the page's only source of "text". */
export function mix(n: number): number {
  let h = n >>> 0
  h ^= h >>> 16
  h = Math.imul(h, 0x85ebca6b)
  h ^= h >>> 13
  h = Math.imul(h, 0xc2b2ae35)
  h ^= h >>> 16
  return h >>> 0
}

/** Glyph `g`'s pixel `(gx, gy)` is ink about three times in ten. */
export function glyphBit(g: number, gx: number, gy: number): boolean {
  return mix(0x9e3779b9 ^ (g * 64 + gy * 8 + gx)) % 10 < 3
}

/** How many characters line `line` holds. */
export function lineLen(line: number): number {
  return 12 + (mix(line * 2654435761 + 7) % 200)
}

/** Line `line`'s character `col`: a glyph number, or -1 for a space. */
export function charAt(line: number, col: number): number {
  const h = mix((line << 12) ^ col ^ 0x5bd1e995)
  return h % 6 === 0 ? -1 : (h >>> 3) % SCROLL_PAGE.glyphs
}

/** The page's luma at document pixel `(x, y)`. */
export function docLuma(x: number, y: number): number {
  const p = SCROLL_PAGE
  const yy = ((y % SCROLL_PERIOD) + SCROLL_PERIOD) % SCROLL_PERIOD
  const line = Math.floor(yy / p.lineH)
  const ry = yy % p.lineH
  if (x < p.margin) return p.paper
  const col = Math.floor((x - p.margin) / p.cellW)
  const rx = (x - p.margin) % p.cellW
  if (col >= lineLen(line) || rx >= p.glyphW || ry < p.glyphTop || ry >= p.glyphTop + p.glyphH) return p.paper
  const ch = charAt(line, col)
  if (ch < 0) return p.paper
  return glyphBit(ch, rx, ry - p.glyphTop) ? p.ink : p.paper
}

/** The document row a frame's screen row 0 shows. The frame number is the
 *  marker's 12 bits, so the page jumps back to the top every 4096 frames. */
export function scrollOffset(frame: number, speed: number): number {
  return ((frame & 0x0fff) * speed) % SCROLL_PERIOD
}

/** The page's luma for frame `frame` at `speed`, in the screen region
 *  `(x0, y0, w, h)`, row-major. `limited`: as a limited-range Y plane holds
 *  it (16 + v · 219 / 255), the form a YUV frame's luma is in. */
export function referenceLuma(
  frame: number,
  speed: number,
  x0: number,
  y0: number,
  w: number,
  h: number,
  limited = false,
): Uint8Array {
  const out = new Uint8Array(w * h)
  const off = scrollOffset(frame, speed)
  for (let y = 0; y < h; y++) {
    for (let x = 0; x < w; x++) {
      const v = docLuma(x0 + x, y0 + y + off)
      out[y * w + x] = limited ? Math.round(16 + (v * 219) / 255) : v
    }
  }
  return out
}

const C1 = (0.01 * 255) ** 2
const C2 = (0.03 * 255) ** 2

export interface BlockSsim {
  /** Mean SSIM over the blocks. */
  mean: number
  /** The 5th percentile: the worst text on screen. */
  p5: number
  blocks: number
}

/** SSIM of two luma planes over non-overlapping `block × block` squares (the
 *  standard constants, K1 0.01 and K2 0.03 at 8 bits), each plane read with
 *  its own stride. Null for a region with no whole block. */
export function blockLumaSsim(
  a: ArrayLike<number>,
  strideA: number,
  b: ArrayLike<number>,
  strideB: number,
  w: number,
  h: number,
  block = 8,
): BlockSsim | null {
  const scores: number[] = []
  const n = block * block
  for (let by = 0; by + block <= h; by += block) {
    for (let bx = 0; bx + block <= w; bx += block) {
      let sa = 0
      let sb = 0
      let saa = 0
      let sbb = 0
      let sab = 0
      for (let y = by; y < by + block; y++) {
        for (let x = bx; x < bx + block; x++) {
          const va = a[y * strideA + x] ?? 0
          const vb = b[y * strideB + x] ?? 0
          sa += va
          sb += vb
          saa += va * va
          sbb += vb * vb
          sab += va * vb
        }
      }
      const ma = sa / n
      const mb = sb / n
      const va = saa / n - ma * ma
      const vb = sbb / n - mb * mb
      const cov = sab / n - ma * mb
      scores.push(((2 * ma * mb + C1) * (2 * cov + C2)) / ((ma * ma + mb * mb + C1) * (va + vb + C2)))
    }
  }
  if (scores.length === 0) return null
  const sorted = [...scores].sort((x, y) => x - y)
  return {
    mean: scores.reduce((s, v) => s + v, 0) / scores.length,
    p5: sorted[Math.floor((sorted.length - 1) * 0.05)]!,
    blocks: scores.length,
  }
}

/** Paint `seq` as the bench marker into a luma plane's `corner`, the quiet
 *  margin mid-grey: `bench_marker::paint_bgra_at`'s layout (16 px blocks,
 *  2 × 8, an 8 px margin; a 1 bit white). The page paints its two markers
 *  with the same function. False when the plane is too small. */
export function paintMarkerLuma(
  luma: Uint8Array,
  w: number,
  h: number,
  stride: number,
  corner: 'bottom-left' | 'bottom-right',
  seq: number,
): boolean {
  const BLOCK = 16
  const COLS = 8
  const GW = BLOCK * COLS
  const GH = BLOCK * 2
  const M = 8
  const needW = corner === 'bottom-left' ? GW + 2 * M : 2 * (GW + 2 * M)
  if (w < needW || h < GH + 2 * M) return false
  const ox = corner === 'bottom-left' ? M : w - M - GW
  const oy = h - M - GH
  const s = seq & 0x0fff
  let crc = 0
  for (let i = 11; i >= 0; i--) {
    const top = (crc >> 3) & 1
    crc = (crc << 1) & 0x0f
    if ((top ^ ((s >> i) & 1)) === 1) crc ^= 0x03
  }
  const word = (s << 4) | crc
  for (let y = oy - M; y < oy + GH + M; y++) {
    for (let x = ox - M; x < ox + GW + M; x++) {
      const inside = x >= ox && x < ox + GW && y >= oy && y < oy + GH
      const bit = Math.floor((y - oy) / BLOCK) * COLS + Math.floor((x - ox) / BLOCK)
      luma[y * stride + x] = inside ? ((word >> (15 - bit)) & 1 ? 0xff : 0x00) : 0x80
    }
  }
  return true
}

/** Where a frame is scored by default: a square of text clear of the left
 *  margin and of both markers. */
export const SCROLL_REGION = { x: 32, y: 32, w: 256, h: 256 } as const

export interface ScrollRead {
  frame: number
  speed: number
  ssim: BlockSsim
}

/** Read one decoded frame of the scroll page: its frame number (bottom-left
 *  marker) and speed (bottom-right), then the SSIM of `region` against what
 *  the page showed. Null when either marker does not read, the speed is not
 *  the page's, or the region does not fit above the markers. */
export function readScrollFrame(
  luma: ArrayLike<number>,
  w: number,
  h: number,
  stride: number,
  opts: { limited?: boolean; region?: { x: number; y: number; w: number; h: number } } = {},
): ScrollRead | null {
  const frame = decodeLumaAt('bottom-left', luma, w, h, stride)
  const speed = decodeLumaAt('bottom-right', luma, w, h, stride)
  if (frame === null || speed === null || speed < 1 || speed > SCROLL_MAX_SPEED) return null
  const r = opts.region ?? SCROLL_REGION
  // The markers' rows, margin included, are not text.
  if (r.x < 0 || r.y < 0 || r.x + r.w > w || r.y + r.h > h - 48) return null
  const ref = referenceLuma(frame, speed, r.x, r.y, r.w, r.h, opts.limited ?? false)
  const at = Array.from({ length: r.w * r.h }, (_, i) => luma[(r.y + Math.floor(i / r.w)) * stride + r.x + (i % r.w)] ?? 0)
  const ssim = blockLumaSsim(at, r.w, ref, r.w, r.w, r.h)
  return ssim ? { frame, speed, ssim } : null
}

// ── the live read (roomler-rc-bench=scroll) ─────────────────────────────────

/** How often a viewer in scroll mode reads a painted frame. */
export const SCROLL_READ_EVERY_MS = 500

/** A live read never scores a whole frame: it lays the three pieces it needs
 *  into a small plane shaped like the frame's corner and top-left, and reads
 *  that. The scored region keeps its own place (its reference depends on
 *  where it is on the screen), and each marker sits in its own corner. */
export const SCROLL_PIECES = {
  w: SCROLL_REGION.x + SCROLL_REGION.w + 32,
  h: SCROLL_REGION.y + SCROLL_REGION.h + 48,
} as const

/** One piece: `w × h` from the frame at `(sx, sy)` to the small plane at
 *  `(dx, dy)`. */
export interface ScrollPiece {
  sx: number
  sy: number
  dx: number
  dy: number
  w: number
  h: number
}

/** The pieces of a `w × h` frame a read needs: the scored region, and the
 *  bottom-left and bottom-right 144 × 48 marker areas. Null for a frame too
 *  small to hold them apart. Every coordinate is even when `w` and `h` are,
 *  as a 4:2:0 copy needs. */
export function scrollPieces(w: number, h: number): ScrollPiece[] | null {
  const r = SCROLL_REGION
  const mw = 144
  const mh = 48
  if (w < SCROLL_PIECES.w || h < SCROLL_PIECES.h) return null
  return [
    { sx: r.x, sy: r.y, dx: r.x, dy: r.y, w: r.w, h: r.h },
    { sx: 0, sy: h - mh, dx: 0, dy: SCROLL_PIECES.h - mh, w: mw, h: mh },
    { sx: w - mw, sy: h - mh, dx: SCROLL_PIECES.w - mw, dy: SCROLL_PIECES.h - mh, w: mw, h: mh },
  ]
}

/** Lay a frame's pieces into the small plane, from its luma (`stride` bytes
 *  a row) or its RGBA/BGRA pixels (`stride` bytes a row, 4 a pixel, BT.601
 *  luma as `lumaFromRgba`). Null for a frame too small. */
export function composeScrollLuma(
  src: ArrayLike<number>,
  w: number,
  h: number,
  stride: number,
  kind: 'luma' | 'rgba' | 'bgra',
): Uint8Array | null {
  const pieces = scrollPieces(w, h)
  if (!pieces) return null
  const out = new Uint8Array(SCROLL_PIECES.w * SCROLL_PIECES.h).fill(0x80)
  const [ri, bi] = kind === 'bgra' ? [2, 0] : [0, 2]
  for (const p of pieces) {
    for (let y = 0; y < p.h; y++) {
      for (let x = 0; x < p.w; x++) {
        const at = (p.sy + y) * stride
        const v =
          kind === 'luma'
            ? (src[at + p.sx + x] ?? 0)
            : (77 * (src[at + (p.sx + x) * 4 + ri] ?? 0)
                + 150 * (src[at + (p.sx + x) * 4 + 1] ?? 0)
                + 29 * (src[at + (p.sx + x) * 4 + bi] ?? 0))
              >> 8
        out[(p.dy + y) * SCROLL_PIECES.w + p.dx + x] = v
      }
    }
  }
  return out
}

/** What one live read found: the scroll page's frame and speed and the score,
 *  or `null` where the frame did not read as the page (`unread`), and the
 *  frame's size either way, since a scaled stream reads low or not at all. */
export interface ScrollSample {
  read: ScrollRead | null
  w: number
  h: number
}

/** Read a frame through its pieces. `limited`: a YUV frame's luma. */
export function readScrollPieces(small: Uint8Array, limited: boolean): ScrollRead | null {
  return readScrollFrame(small, SCROLL_PIECES.w, SCROLL_PIECES.h, SCROLL_PIECES.w, { limited })
}
