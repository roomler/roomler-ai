// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-167 R12 part 3 (N5) — the cursor's path in target mode. `roomlerd
// probe-target` shows a cursor per cell (`probe_target::cell_cursor`), the
// host's cursor channel sends it as a `cursor:shape`, and the viewer reads the
// cell back out of it and times move sent → cursor message received. The
// reader mirrors `probe_target::cursor_cell`; both pin the same vectors (cell
// 7's word is 0x0079), and the Rust side reads `PROBE_CURSOR` from rcBench.ts.
import { describe, expect, it } from 'vitest'
import {
  BENCH_PROBE_TTL_MS,
  PROBE_CURSOR,
  buildL4Upload,
  createBenchProber,
  probeCursorCell,
  type BenchBatch,
} from '@/composables/rcBench'
import { word } from '@/workers/rc-bench-marker'

/** A cell's cursor as the contract draws it: `side` px square, a 4 × 4 grid
 *  of blocks carrying `word(cell)` MSB first, row by row; black is 1. BGRA. */
function cellCursor(cell: number, side: number = PROBE_CURSOR.side): Uint8Array {
  const g = PROBE_CURSOR.grid
  const block = side / g
  const w = word(cell)
  const px = new Uint8Array(side * side * 4)
  for (let y = 0; y < side; y++) {
    for (let x = 0; x < side; x++) {
      const bit = Math.floor(y / block) * g + Math.floor(x / block)
      const v = (w >> (15 - bit)) & 1 ? 0x00 : 0xff
      px.set([v, v, v, 0xff], (y * side + x) * 4)
    }
  }
  return px
}

/** A hand-cranked timer, as rcBench.spec.ts's. */
function manualTimers() {
  const pending: Array<() => void> = []
  return {
    setTimer: (fn: () => void) => {
      pending.push(fn)
      return fn
    },
    clearTimer: (h: unknown) => {
      const i = pending.indexOf(h as () => void)
      if (i >= 0) pending.splice(i, 1)
    },
    fire: () => pending.shift()?.(),
  }
}

describe('rcBench — N5, the cell a probe-target cursor carries', () => {
  it('has the cursor geometry probe_target.rs draws', () => {
    expect(PROBE_CURSOR).toEqual({ side: 32, grid: 4 })
    expect(word(7)).toBe(0x0079)
  })

  it('reads each cell back from its cursor, at its own size and drawn twice as large', () => {
    for (let cell = 1; cell <= 16; cell++) {
      expect(probeCursorCell(cellCursor(cell), 32, 32)).toBe(cell)
      expect(probeCursorCell(cellCursor(cell, 64), 64, 64)).toBe(cell)
    }
  })

  it('reads nothing from any other cursor', () => {
    const seven = cellCursor(7)
    expect(probeCursorCell(seven, 32, 16), 'not square').toBeNull()
    expect(probeCursorCell(seven, 30, 30), 'not a multiple of the grid').toBeNull()
    expect(probeCursorCell(seven.subarray(0, 100), 32, 32), 'short').toBeNull()
    expect(probeCursorCell(new Uint8Array(32 * 32 * 4).fill(0xff), 32, 32), 'all white').toBeNull()
    const grey = seven.slice()
    grey.set([128, 128, 128], (4 * 32 + 4) * 4)
    expect(probeCursorCell(grey, 32, 32), 'a grey block').toBeNull()
    const clear = seven.slice()
    clear[(4 * 32 + 4) * 4 + 3] = 0
    expect(probeCursorCell(clear, 32, 32), 'a transparent block').toBeNull()
    const flipped = seven.slice()
    const i = (28 * 32 + 28) * 4
    const v = 0xff - flipped[i]!
    flipped.set([v, v, v], i)
    expect(probeCursorCell(flipped, 32, 32), 'a flipped CRC bit').toBeNull()
    // Cell 0 and cells past 16 carry a valid CRC and are still no cell.
    expect(probeCursorCell(cellCursor(0), 32, 32)).toBeNull()
    expect(probeCursorCell(cellCursor(17), 32, 32)).toBeNull()
  })
})

describe('rcBench — N5, the prober times move sent → cursor message', () => {
  function rig() {
    const t = manualTimers()
    let now = 1_000
    const batches: Array<{ batch: BenchBatch; final: boolean }> = []
    const p = createBenchProber({
      send: () => true,
      arm: () => {},
      flush: (batch, final) => batches.push({ batch, final }),
      now: () => now,
      random: () => 0,
      setTimer: t.setTimer,
      clearTimer: t.clearTimer,
      maxSeq: 16,
    })
    p.start()
    return { p, t, batches, at: (ms: number) => (now = ms) }
  }

  it('answers a move once, from its own cell, apart from the paint', () => {
    const r = rig()
    r.t.fire() // move to cell 1 at 1000
    expect(r.p.onCursor(1, 1_012.5)).toBe(12.5)
    expect(r.p.onCursor(1, 1_020), 'a cursor:pos restating it').toBeNull()
    expect(r.p.onCursor(5, 1_020), 'a cell no move went to').toBeNull()
    // The paint is timed on its own clock, from the same send.
    expect(r.p.onPainted(1, 1_040, 'webcodecs')).toBe(40)
    r.at(1_300)
    r.t.fire() // cell 2
    expect(r.p.onCursor(2, 1_290), 'before the send').toBeNull()
    expect(r.p.onCursor(2, 1_309)).toBe(9)
    expect(r.p.cursorStats()).toMatchObject({ n: 2, lost: 0, min: 9, max: 12.5 })
    expect(r.p.stats()).toMatchObject({ n: 1 })
  })

  it('counts nothing on a host whose cursor never answers: no cursor in the batch, not every move lost', () => {
    const r = rig()
    r.t.fire() // cell 1, painted, no cursor
    r.p.onPainted(1, 1_040, 'webcodecs')
    r.at(1_000 + BENCH_PROBE_TTL_MS + 1)
    r.t.fire() // cell 2; cell 1's cursor expires unseen
    r.p.stop()
    expect(r.p.cursorStats()).toBeNull()
    expect(r.batches).toHaveLength(1)
    expect(r.batches[0]!.batch.cursor).toBeUndefined()
  })

  it('once a cursor answered, a move whose cursor never came is lost, and the batch carries both', () => {
    const r = rig()
    r.t.fire() // cell 1 at 1000
    r.p.onPainted(1, 1_040, 'webcodecs')
    r.p.onCursor(1, 1_010)
    r.at(1_300)
    r.t.fire() // cell 2 at 1300: painted, cursor never arrives
    r.p.onPainted(2, 1_340, 'webcodecs')
    r.at(1_300 + BENCH_PROBE_TTL_MS + 1)
    r.t.fire() // cell 3; cell 2's cursor expires
    r.p.stop()
    expect(r.p.cursorStats()).toMatchObject({ n: 1, lost: 1 })
    expect(r.batches).toEqual([
      { batch: { rtts: [40, 40], lost: 0, paths: ['webcodecs'], cursor: { rtts: [10], lost: 1 } }, final: true },
    ])
  })
})

describe('rcBench — N5 on the rc.l4 record', () => {
  const ctx = {
    tenantId: '69f0000000000000000000a1',
    agentId: '69f0000000000000000000c3',
    sessionId: '69f0000000000000000000b2',
  }

  it('carries the cursor path beside the paint, and says it in the line', () => {
    const body = buildL4Upload(
      { rtts: [45.6, 38], lost: 0, paths: ['webcodecs'], cursor: { rtts: [9.04, 12.55], lost: 1 } },
      ctx,
      1_760_364_000_000,
    )
    const line = body!.lines[0]
    expect(line.fields).toMatchObject({
      n: 2,
      cursor_n: 2,
      cursor_lost: 1,
      cursor_p50_ms: 12.6,
      cursor_p95_ms: 12.6,
      cursor_rtt_ms: [9, 12.6],
    })
    expect(line.msg).toBe('L4 n=2 lost=0 p50=45.6ms p95=45.6ms max=45.6ms path=webcodecs cursor n=2 lost=1 p50=12.6ms p95=12.6ms')
  })

  it('leaves every cursor field out of a batch with no cursor', () => {
    const body = buildL4Upload({ rtts: [45.6], lost: 0, paths: ['video'] }, ctx, 1_760_364_000_000)
    const fields = body!.lines[0].fields as unknown as Record<string, unknown>
    expect(Object.keys(fields).filter((k) => k.startsWith('cursor'))).toEqual([])
    expect(body!.lines[0].msg).not.toContain('cursor')
  })
})
