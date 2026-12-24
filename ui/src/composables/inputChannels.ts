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

/** Says for each frame which channel it goes on, and numbers it. Every press
 *  and release of a button has the next number, `edge`, and a move that of the
 *  last one before it: the two channels do not keep each other's order, and by
 *  that number the agent keeps a click where it was made. One a session. */
export interface InputNumbers {
  /** `withKeys`: motion that belongs to the edge right behind it. A relative
   *  press has no position of its own, so the counts gathered before it go
   *  ahead of it on its channel, where nothing passes them. */
  route(msg: Frame, withKeys?: boolean): { keys: boolean; frame: Frame }
  /** The frame `route` gave went out. */
  sent(frame: Frame): void
}

export function createInputNumbers(): InputNumbers {
  let edge = 0
  return {
    route(msg, withKeys = false) {
      if (BUTTON.has(msg.t)) return { keys: true, frame: { ...msg, edge: edge + 1 } }
      if (!MOTION.has(msg.t) || withKeys) return { keys: true, frame: msg }
      return { keys: false, frame: msg.t === 'mouse_wheel' ? msg : { ...msg, edge } }
    },
    sent(frame) {
      if (BUTTON.has(frame.t)) edge += 1
    },
  }
}
