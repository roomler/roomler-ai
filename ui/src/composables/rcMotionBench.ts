// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-167 R12 (N4) — input to photon under continuous motion: the hand.
 *
 * `target` writes one move every ~250 ms straight to the input channel, past
 * the coalescer, so it cannot read the gap between moves (FR-98 §4.3). With
 * `roomler-rc-bench=motion` the page moves the pointer at a chosen rate over
 * the pad of the same `roomlerd probe-target` window, through the coalescer a
 * person's moves go through. Four times a second a move lands on the next
 * cell; that move is the probe, timed from when it was made. What the
 * coalescer held it for is then inside the round trip.
 *
 * ⚠️ A probe is one of the motion's own moves, never one more: an extra move
 * between two of a slow mouse's would wait in the coalescer where that mouse's
 * own never do. So the prober's timer runs on the motion (`setTimer`).
 *
 * ⚠️ The rate decides what is read. Below one move a gap (125 a second at 8 ms,
 * 250 at 4, 333 at 3) the coalescer never waits, and every gap reads the same.
 */

/** Moves a second without a rate in the knob: more than one a gap in every tier. */
export const MOTION_HZ = 500
/** A slow pointer, and the fastest a page's timers can make. */
export const MOTION_HZ_MIN = 30
export const MOTION_HZ_MAX = 1_000
/** Rows the pointer goes through in a cell, centred in the 32 px pad. */
export const MOTION_ROWS = 25

/** The rate `roomler-rc-bench` asks for: `motion`, or `motion:<moves a second>`.
 *  Null for any other value. */
export function motionHzOf(knob: string | null | undefined): number | null {
  const m = /^motion(?::(\d{1,4}))?$/.exec(knob ?? '')
  if (!m) return null
  return m[1] === undefined ? MOTION_HZ : Math.min(MOTION_HZ_MAX, Math.max(MOTION_HZ_MIN, Number(m[1])))
}

/** What a batch's motion was, for its record. */
export interface MotionRates {
  /** The rate asked for. */
  hz: number
  /** Moves the page made a second. Well under `hz`, the page was too busy, and
   *  the batch does not say what `hz` says. */
  madeHz: number
  /** Moves that went out a second: one a gap, where the motion is faster. */
  sentHz: number
}

export interface PointerMotion {
  start(): void
  stop(): void
  /** The pointer is on `cell` from the move being made. */
  aim(cell: number): void
  /** The coalescer let a move out. */
  sent(): void
  /** The rates since the last read. */
  rates(): MotionRates
  /** The prober's timer: it runs in the first move made at least `ms` from
   *  now, ahead of that move. One at a time. */
  setTimer(fn: () => void, ms: number): unknown
  clearTimer(handle: unknown): void
}

export interface PointerMotionDeps {
  hz: number
  /** The cell to begin on: not the one the first probe takes. */
  cell: number
  /** One move of the pointer: `row` counts from the cell's centre. */
  move: (cell: number, row: number) => void
  now?: () => number
}

/** Moves are armed this far ahead, several timers at once: a browser holds a
 *  timer set from a timer to 4 ms, so a chain of them makes 250 moves a second
 *  at most. */
const ARMED_AHEAD_MS = 8

export function createPointerMotion(deps: PointerMotionDeps): PointerMotion {
  const now = deps.now ?? (() => performance.now())
  const period = 1_000 / deps.hz
  const ahead = Math.max(1, Math.ceil(ARMED_AHEAD_MS / period))
  const half = (MOTION_ROWS - 1) / 2
  const armed = new Set<ReturnType<typeof setTimeout>>()
  let startedAt: number | null = null
  let cell = deps.cell
  let row = -half
  let timer: { at: number; fn: () => void } | null = null
  let made = 0
  let sent = 0
  let ratesAt = 0

  function makeMove() {
    made += 1
    if (timer && now() >= timer.at) {
      const { fn } = timer
      timer = null
      fn()
    }
    deps.move(cell, row)
    // Up the rows and back to the first: two moves near each other are never
    // the same place, so the host moves its pointer for each one it gets.
    row = row >= half ? -half : row + 1
  }

  function arm(n: number, from: number) {
    const handle = setTimeout(() => {
      armed.delete(handle)
      let next = n + ahead
      // The page stood still: what it missed is not made up in a burst.
      while (from + next * period <= now()) next += ahead
      arm(next, from)
      makeMove()
    }, Math.max(0, from + n * period - now()))
    armed.add(handle)
  }

  return {
    start() {
      if (startedAt !== null) return
      startedAt = ratesAt = now()
      for (let n = 1; n <= ahead; n++) arm(n, startedAt)
    },
    stop() {
      for (const handle of armed) clearTimeout(handle)
      armed.clear()
      startedAt = null
      timer = null
    },
    aim(to) {
      cell = to
    },
    sent() {
      sent += 1
    },
    rates() {
      const at = now()
      const seconds = (at - ratesAt) / 1_000
      const per = (count: number) => (seconds > 0 ? count / seconds : 0)
      const out = { hz: deps.hz, madeHz: per(made), sentHz: per(sent) }
      made = 0
      sent = 0
      ratesAt = at
      return out
    },
    setTimer(fn, ms) {
      timer = { at: now() + ms, fn }
      return timer
    },
    clearTimer(handle) {
      if (timer === handle) timer = null
    },
  }
}
