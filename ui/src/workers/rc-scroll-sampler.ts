// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-167 R12 part 3 (N15) — the decode worker's half of the scroll read.
 *
 * With `roomler-rc-bench=scroll`, the host shows `scripts/rc-bench/scroll.html`
 * (text scrolled by whole pixels, its frame number and speed in the two bench
 * markers). Every `SCROLL_READ_EVERY_MS` this sampler clones the frame about
 * to be painted, copies it out after the paint, lays the scored region and
 * both markers into a small plane (`composeScrollLuma`), and scores the text
 * against what the page showed for that frame (`readScrollPieces`). It posts
 * `bench-ssim` with the read, or with `read: null` where the frame did not
 * read as the page, and the page files the reads as `rc.ssim` records.
 *
 * ⚠️ It exists only in scroll mode. A worker makes one only when its
 * `init-canvas` says `scroll: true`, so with the mode off the paint path holds
 * a null and calls nothing (`rcScrollWorkers.spec.ts` pins that), and no
 * frame is ever cloned or read for it.
 *
 * ⚠️ One frame at a time, two a second at most: a GPU-backed frame reads back
 * whole, about 1–2 ms at 1080p, so this taxes the path it watches by that
 * much twice a second, and never more.
 */
import { SCROLL_READ_EVERY_MS, composeScrollLuma, readScrollPieces, type ScrollSample } from './rc-scroll-page'

export interface ScrollSsimMessage extends ScrollSample {
  type: 'bench-ssim'
}

export interface ScrollSampler {
  /** Before paint: a clone of `frame` when a read is due and none is in
   *  flight, else null. The caller paints `frame` as usual and hands the
   *  clone back to `settle`. */
  take(frame: VideoFrame, nowMs: number): VideoFrame | null
  /** After paint: read the clone (which this closes) and post the sample. */
  settle(clone: VideoFrame): void
}

export interface ScrollSamplerDeps {
  post: (msg: ScrollSsimMessage) => void
  /** Injected for tests; defaults to reading the frame. */
  read?: (frame: VideoFrame) => Promise<ScrollSample | null>
}

export function createScrollSampler(deps: ScrollSamplerDeps): ScrollSampler {
  const read = deps.read ?? readScrollVideoFrame
  let nextAt = -Infinity
  let busy = false
  return {
    take(frame, nowMs) {
      if (busy || nowMs < nextAt) return null
      try {
        const clone = frame.clone()
        busy = true
        nextAt = nowMs + SCROLL_READ_EVERY_MS
        return clone
      } catch {
        return null
      }
    },
    settle(clone) {
      void read(clone)
        .then(
          (sample) => {
            if (sample) deps.post({ type: 'bench-ssim', ...sample })
          },
          () => undefined,
        )
        .finally(() => {
          busy = false
          try {
            clone.close()
          } catch {
            /* already closed */
          }
        })
    },
  }
}

const YUV_FORMATS = new Set(['I420', 'I420A', 'I422', 'I444', 'NV12'])
const RGB_ORDER: Record<string, 'rgba' | 'bgra'> = {
  RGBA: 'rgba',
  RGBX: 'rgba',
  BGRA: 'bgra',
  BGRX: 'bgra',
}

/** Copy a frame's visible area out and read it as the scroll page. A sample
 *  with `read: null` for a frame that is not the page, too small for it, or
 *  in a format with no 8-bit luma to read (10-bit, unknown, a GPU frame with
 *  no format), so such a run counts as `unread` rather than as nothing
 *  (#5017's review, n1). */
export async function readScrollVideoFrame(frame: VideoFrame): Promise<ScrollSample | null> {
  const vr = frame.visibleRect
  const w = vr?.width ?? frame.displayWidth
  const h = vr?.height ?? frame.displayHeight
  const fmt = frame.format
  const yuv = !!fmt && YUV_FORMATS.has(fmt)
  const rgb = fmt ? RGB_ORDER[fmt] : undefined
  if (!vr || (!yuv && !rgb)) return { read: null, w, h }
  const buf = new Uint8Array(frame.allocationSize())
  const layout = await frame.copyTo(buf)
  const plane0 = layout[0]
  if (!plane0) return { read: null, w, h }
  const small = composeScrollLuma(buf.subarray(plane0.offset), w, h, plane0.stride, yuv ? 'luma' : rgb!)
  // n2: a full-range stream is scored against a full-range reference.
  const limited = yuv && frame.colorSpace?.fullRange !== true
  return { read: small ? readScrollPieces(small, limited) : null, w, h }
}
