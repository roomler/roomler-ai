// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// #3316 — a session's input on two data channels, both labelled `input`: keys,
// text and buttons on a reliable, ordered one, so a key's release cannot get
// lost, and the pointer's motion and the wheel on the one that loses and
// reorders, where a late move is worth nothing. The pieces that need no
// WebRTC; `useRemoteControl.ts` opens the channels and sends.

/** The agent's word for "I take a session's keys and buttons on a channel of
 *  their own" in `AgentCaps.input`. Matched by equality. Without it everything
 *  stays on the one channel: an agent before 0.3.0-rc.305 takes only one, and
 *  the others would not keep a click and the motion around it in order. */
export const RELIABLE_KEYS_CAP = 'reliable-keys'

export function agentTakesReliableKeys(input: readonly string[] | null | undefined): boolean {
  return Array.isArray(input) && input.includes(RELIABLE_KEYS_CAP)
}

type Frame = Record<string, unknown>

const MOTION = new Set<unknown>(['mouse_move', 'mouse_rel', 'mouse_wheel'])
const BUTTON = new Set<unknown>(['mouse_button', 'mouse_press', 'mouse_release'])

/** How old a `mouse_rel` may be for the press or release behind it to name it.
 *  ⚠️ Shorter than a person needs to see the pointer and correct it. What was
 *  lost earlier they have made up for by hand: put in at the press, it would
 *  throw the pointer off what they aim at. */
export const COUNTS_NAMED_MS = 100

/** Says for each frame which channel it goes on, and numbers it. Every press
 *  and release of a button has the next number, `edge`, and motion and the
 *  wheel that of the last one before them: the two channels do not keep each
 *  other's order, and by that number the agent keeps a click where it was made.
 *
 *  In relative mode a press has no position, so it also names the counts sent
 *  right before it, `counts: [n, dx, dy][]`: the agent puts in the ones that
 *  did not come, and by `n` it moves the pointer by none of them twice. One a
 *  session. */
export interface InputNumbers {
  route(msg: Frame): { keys: boolean; frame: Frame }
  /** The frame `route` gave went out. */
  sent(frame: Frame): void
}

export function createInputNumbers(): InputNumbers {
  let edge = 0
  let n = 0
  /** The counts sent since the last edge, as it would name them now. */
  let counts: { at: number; count: [n: number, dx: unknown, dy: unknown] }[] = []
  const recent = () => {
    const now = performance.now()
    counts = counts.filter((c) => now - c.at < COUNTS_NAMED_MS)
    return counts
  }
  return {
    route(msg) {
      if (BUTTON.has(msg.t)) {
        const named = recent().map((c) => c.count)
        return { keys: true, frame: { ...msg, edge: edge + 1, ...(named.length > 0 && { counts: named }) } }
      }
      if (!MOTION.has(msg.t)) return { keys: true, frame: msg }
      return { keys: false, frame: msg.t === 'mouse_rel' ? { ...msg, edge, n: n + 1 } : { ...msg, edge } }
    },
    sent(frame) {
      if (BUTTON.has(frame.t)) {
        edge += 1
        counts = []
      } else if (frame.t === 'mouse_rel') {
        n += 1
        recent().push({ at: performance.now(), count: [n, frame.dx, frame.dy] })
      }
    },
  }
}
