// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// FR-167 R12 (N4) — the hand of the continuous-motion bench. Its run through
// the real composable is in `useRemoteControl.highRefresh.spec.ts`.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { BENCH_STORAGE_KEY, PROBE_TARGET, buildL4Upload, formatBenchLine, benchStats, probeTargetPointer, storedBenchMode, storedMotionHz } from '@/composables/rcBench'
import { MOTION_HZ, MOTION_ROWS, createPointerMotion, motionHzOf } from '@/composables/rcMotionBench'

describe('roomler-rc-bench: motion and its rate', () => {
  afterEach(() => localStorage.clear())

  it.each([
    ['motion', MOTION_HZ],
    ['motion:125', 125],
    ['motion:1000', 1000],
    ['motion:5', 30],
    ['motion:9999', 1000],
  ])('%s is a motion of %i moves a second', (knob, hz) => {
    expect(motionHzOf(knob)).toBe(hz)
    localStorage.setItem(BENCH_STORAGE_KEY, knob)
    expect(storedBenchMode()).toBe('motion')
    expect(storedMotionHz()).toBe(hz)
  })

  it.each([null, '', '1', 'target', 'scroll', 'motion:', 'motion:fast', 'motion:-5', 'motion:12345', 'slow-motion'])(
    '%s is no motion',
    (knob) => {
      expect(motionHzOf(knob)).toBeNull()
      if (knob !== null) localStorage.setItem(BENCH_STORAGE_KEY, knob)
      expect(storedBenchMode()).not.toBe('motion')
      expect(storedMotionHz()).toBeNull()
    },
  )
})

describe('the motion', () => {
  beforeEach(() => {
    vi.useFakeTimers()
  })
  afterEach(() => {
    vi.useRealTimers()
  })

  function hand(hz: number, now?: () => number) {
    const moves: { at: number; cell: number; row: number }[] = []
    const motion = createPointerMotion({
      hz,
      cell: 16,
      now,
      move: (cell, row) => {
        moves.push({ at: performance.now(), cell, row })
      },
    })
    return { moves, motion }
  }

  it.each([125, 250, 500, 1000])('makes %i moves a second, evenly, with no timer under 4 ms', async (hz) => {
    const { moves, motion } = hand(hz)
    motion.start()
    await vi.advanceTimersByTimeAsync(100) // the first ones are armed from no timer
    const asked = vi.spyOn(globalThis, 'setTimeout')
    const from = moves.length
    await vi.advanceTimersByTimeAsync(1_000)
    expect(moves.length - from).toBe(hz)
    const at = moves.slice(from).map((m) => m.at)
    for (let i = 1; i < at.length; i++) expect(at[i]! - at[i - 1]!).toBeCloseTo(1_000 / hz, 5)
    // A browser holds a timer set from a timer to 4 ms.
    for (const [, ms] of asked.mock.calls) expect(ms).toBeGreaterThanOrEqual(4)
    motion.stop()
  })

  it('stays in the pad, and is never twice in one place', async () => {
    const { moves, motion } = hand(1000)
    motion.start()
    await vi.advanceTimersByTimeAsync(200)
    motion.stop()
    const rows = moves.map((m) => m.row)
    expect(new Set(rows).size).toBe(MOTION_ROWS)
    expect(rows.every((r, i) => i === 0 || r !== rows[i - 1])).toBe(true)
    const centre = probeTargetPointer(1920, 1080, 7)!
    for (const row of rows) {
      const p = probeTargetPointer(1920, 1080, 7, row)!
      expect(p.x).toBe(centre.x)
      const y = Math.round(p.y * 1079)
      expect(y).toBeGreaterThanOrEqual(1080 - PROBE_TARGET.height)
      expect(y).toBeLessThan(1080 - PROBE_TARGET.height + PROBE_TARGET.padH)
    }
  })

  it("the prober's timer runs in the motion's own next move, ahead of it", async () => {
    const { moves, motion } = hand(125)
    motion.start()
    const ran: number[] = []
    motion.setTimer(() => {
      ran.push(performance.now())
      motion.aim(3)
    }, 20)
    await vi.advanceTimersByTimeAsync(100)
    motion.stop()
    // 125 a second: moves at 8, 16, 24. The one at 24 is the first past 20.
    expect(moves.map((m) => m.cell)).toEqual([16, 16, ...Array(moves.length - 2).fill(3)])
    expect(ran).toEqual([moves[2]!.at])
    expect(moves).toHaveLength(12)
  })

  it('a cleared timer does not run, and a stop ends everything', async () => {
    const { moves, motion } = hand(500)
    motion.start()
    const fn = vi.fn()
    motion.clearTimer(motion.setTimer(fn, 10))
    await vi.advanceTimersByTimeAsync(50)
    expect(fn).not.toHaveBeenCalled()
    motion.setTimer(fn, 10)
    motion.stop()
    const n = moves.length
    await vi.advanceTimersByTimeAsync(500)
    expect(moves).toHaveLength(n)
    expect(fn).not.toHaveBeenCalled()
    expect(vi.getTimerCount()).toBe(0)
  })

  it('does not make up in a burst what a busy page missed, and says how many it made', async () => {
    let stood = 0
    const { moves, motion } = hand(500, () => performance.now() + stood)
    motion.start()
    await vi.advanceTimersByTimeAsync(1_000)
    expect(motion.rates()).toEqual({ hz: 500, madeHz: 500, sentHz: 0 })
    const from = moves.length
    // The page stands still for 200 ms: the clock goes on, its timers do not.
    stood = 200
    await vi.advanceTimersByTimeAsync(50)
    // 25 moves in those 50 ms, and the four that were armed: not the 100 missed.
    expect(moves.length - from).toBeLessThanOrEqual(30)
    motion.sent()
    const { madeHz, sentHz } = motion.rates()
    expect(madeHz).toBeLessThan(130)
    expect(sentHz).toBe(4)
    motion.stop()
  })
})

describe('the record of a motion run', () => {
  const batch = { rtts: [41, 43.26, 44], lost: 0, paths: ['hevc' as const] }
  const ctx = { tenantId: 'a1'.repeat(12), agentId: 'c3'.repeat(12), sessionId: null }

  it('carries the rates, the gap and the claim, and a run of another mode none of them', () => {
    const motion = { hz: 500, madeHz: 498.4, sentHz: 249.7, gapMs: 4 }
    const line = buildL4Upload(batch, { ...ctx, join: { targetFps: 120, claim: { smooth: false, powerEfficient: true }, motion } })!.lines[0]
    expect(line.fields).toMatchObject({
      target_fps: 120, motion_hz: 500, motion_made_hz: 498, moves_hz: 250, input_gap_ms: 4, mc_smooth: false, mc_efficient: true,
    })
    expect(line.msg).toContain('path=hevc motion=500/s made=498/s sent=250/s gap=4ms')
    const other = buildL4Upload(batch, { ...ctx, join: { targetFps: 120, claim: null, motion: null } })!.lines[0]
    for (const f of ['motion_hz', 'motion_made_hz', 'moves_hz', 'input_gap_ms', 'mc_smooth', 'mc_efficient']) {
      expect(other.fields).not.toHaveProperty(f)
    }
    expect(formatBenchLine(benchStats([41], 0), ['hevc'])).not.toContain('motion')
  })

  it('a gap of 0, a stored one, is a gap', () => {
    const motion = { hz: 1000, madeHz: 1000, sentHz: 1000, gapMs: 0 }
    expect(buildL4Upload(batch, { ...ctx, join: { motion } })!.lines[0].fields.input_gap_ms).toBe(0)
  })
})
