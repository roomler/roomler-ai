// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// FR-109 — relative mouse: the pieces of Pointer Lock mode that need no DOM,
// so they can be tested as plain functions. The wiring (requestPointerLock,
// the input pump) lives in useRemoteControl.ts.

/** The agent's word for "I inject relative motion" in `AgentCaps.input`.
 *  Matched by equality, never as a prefix: an unknown word is ignored. */
export const MOUSE_REL_CAP = 'mouse-rel'

/** Viewer-side kill switch: `localStorage['roomler-rc-relative-mouse'] = 'off'`
 *  hides the relative-mouse control, whatever the agent advertises. */
export const RELATIVE_MOUSE_STORAGE_KEY = 'roomler-rc-relative-mouse'

/** Does this agent take `mouse_rel` / `mouse_press`? Only one that says so:
 *  an older agent cannot parse either frame. */
export function agentSupportsRelativeMouse(input: readonly string[] | null | undefined): boolean {
  return Array.isArray(input) && input.includes(MOUSE_REL_CAP)
}

/** The viewer's kill switch, read where the control is offered. Storage that
 *  throws (a private window, blocked site data) reads as "not switched off". */
export function relativeMouseSwitchedOff(storage: Pick<Storage, 'getItem'> | null | undefined): boolean {
  try {
    return storage?.getItem(RELATIVE_MOUSE_STORAGE_KEY) === 'off'
  } catch {
    return false
  }
}

/** Sums Pointer Lock deltas between sends. `take()` hands out whole counts
 *  and keeps the fraction for the next send, so slow motion (a high-DPI
 *  mouse reports fractional `movementX`) is never rounded away. */
export interface RelAccumulator {
  add(dx: number, dy: number): void
  /** The whole counts gathered so far, or `null` when there is nothing to
   *  send yet. */
  take(): { dx: number; dy: number } | null
  reset(): void
}

export function createRelAccumulator(): RelAccumulator {
  let x = 0
  let y = 0
  return {
    add(dx, dy) {
      if (Number.isFinite(dx)) x += dx
      if (Number.isFinite(dy)) y += dy
    },
    take() {
      const dx = Math.trunc(x)
      const dy = Math.trunc(y)
      if (dx === 0 && dy === 0) return null
      x -= dx
      y -= dy
      return { dx, dy }
    },
    reset() {
      x = 0
      y = 0
    },
  }
}

/** FR-109 P3 — viewer-side kill switch for the auto-switch alone:
 *  `localStorage['roomler-rc-relative-auto'] = 'off'` keeps relative mode
 *  manual (the toolbar control still works). */
export const RELATIVE_AUTO_STORAGE_KEY = 'roomler-rc-relative-auto'

export function relativeAutoSwitchedOff(storage: Pick<Storage, 'getItem'> | null | undefined): boolean {
  try {
    return storage?.getItem(RELATIVE_AUTO_STORAGE_KEY) === 'off'
  } catch {
    return false
  }
}

/** #5219 — how soon after our own motion or typing a `cursor:hide` is taken for
 *  its doing, and how long the host has to show its cursor again after a move. */
export const OWN_DOING_MS = 500

/** #5219 — did an app take the host's pointer, or is its cursor only out of
 *  sight? A desktop hides it too: a text field while a person types, and any
 *  spot that shows no cursor when the pointer lands on it. There the next move
 *  brings it back; an app that holds the pointer keeps it hidden through every
 *  move. Times are `performance.now()`. */
export interface HiddenCursorReader {
  /** This viewer sent the host motion or a key. */
  acted(now: number): void
  /** The host's cursor went out of sight. */
  hid(now: number): void
  /** The pointer went to another place with no button held. A drag says
   *  nothing: many apps hide the cursor for as long as one lasts. */
  moved(now: number): void
  /** The cursor is back, or the channel that tells is a new one. */
  shown(): void
  /** An app holds the pointer. The hide came by itself, not on the heels of what
   *  we sent; or a move after it had its time, and brought nothing back. */
  captured(now: number): boolean
}

export function createHiddenCursorReader(): HiddenCursorReader {
  let actedAt = Number.NEGATIVE_INFINITY
  let hidden = false
  let ownDoing = false
  let movedAt: number | null = null
  return {
    acted(now) {
      actedAt = now
    },
    hid(now) {
      if (hidden) return
      hidden = true
      ownDoing = now - actedAt < OWN_DOING_MS
      movedAt = null
    },
    moved(now) {
      if (hidden) movedAt ??= now
    },
    shown() {
      hidden = false
    },
    captured(now) {
      return hidden && (!ownDoing || (movedAt !== null && now - movedAt >= OWN_DOING_MS))
    },
  }
}

/** What the auto-switch decides on, read at the moment of a click inside the
 *  picture. */
export interface AutoEnterState {
  /** The agent advertises `mouse-rel` and the viewer has not switched it off. */
  allowed: boolean
  /** `roomler-rc-relative-auto` is `off`. */
  autoOff: boolean
  /** The agent said `cursor:hide`, no `cursor:pos` has come since, and the hide
   *  is an app's hold on the pointer (`HiddenCursorReader.captured`). */
  pointerCaptured: boolean
  /** The agent has reported the host's pointer on this channel (a `cursor:pos`
   *  or `cursor:shape`). A tracker that cannot see the pointer (Linux without
   *  DRM capture, macOS) sends one `cursor:hide` at the start and nothing
   *  after it, so a hide means "an app hid the cursor" only after this. */
  cursorTracked: boolean
  /** The host's input desktop is the lock screen (`rc:host_locked`). */
  hostLocked: boolean
  /** The person left relative mode while the cursor stayed hidden: no
   *  re-entry until the cursor shows again. */
  suppressed: boolean
  relativeActive: boolean
  inputGranted: boolean
}

/** FR-109 P3 — should this click enter relative mode by itself? Only when an app
 *  on the host captured the pointer and every other gate agrees. ⚠️ A hidden
 *  cursor alone is not that (#5219). ⚠️ The lock screen hides the cursor too, so a locked host never
 *  switches; once the person has left with Esc, a still-hidden cursor does not
 *  pull them back in on the next click; and a host that never reported a
 *  pointer (whose only cursor message is that first `cursor:hide`) never
 *  switches, or its first click would take the pointer. */
export function shouldAutoEnterRelative(s: AutoEnterState): boolean {
  return s.allowed && !s.autoOff && s.pointerCaptured && s.cursorTracked && !s.hostLocked
    && !s.suppressed && !s.relativeActive && s.inputGranted
}

/** A button in relative mode presses and lets go WHERE THE POINTER IS:
 *  `mouse_button` carries a position every backend moves to first, and in
 *  Pointer Lock the viewer has none to send (the host app owns the cursor). */
export function relativeButtonMessage(btn: string, down: boolean): Record<string, unknown> {
  return down ? { t: 'mouse_press', btn } : { t: 'mouse_release', btn }
}

/** How many moves in a row may be newer than every raw event before the raw
 *  events count as silent. Chrome sends one now and then. */
const RAW_SILENT_MOVES = 3

/** #5272 — how much of each event is motion not told yet, so that each count of
 *  the mouse goes out once. A browser tells the same motion twice, at once as
 *  `pointerrawupdate` and with the next frame as `pointermove`. Give it every
 *  event of the surface, outside relative mode too: the lock can come between
 *  the two that tell one motion.
 *
 *  The raw events tell it where they carry a movement, the moves elsewhere.
 *  ⚠️ That a browser has the raw event is not enough: Firefox 140 to 147 fires
 *  it with no movement.
 *  ⚠️ Don't correct the sum at each move by the raw events since the last one.
 *  Chrome can send a raw event after the move that already holds its motion, so
 *  only the totals agree, and the pointer would jump ahead and come back. */
export function createMotionOnce(): (
  ev: Pick<PointerEvent, 'type' | 'pointerType' | 'movementX' | 'movementY' | 'timeStamp'>,
) => { dx: number; dy: number } {
  let byRaw = false
  /** How new the newest motion is that the raw events told, and the moves. */
  let rawAt = Number.NEGATIVE_INFINITY
  let movesAt = Number.NEGATIVE_INFINITY
  /** What the moves hold beyond the raw events, and for how many moves now no
   *  raw event came. */
  let openX = 0
  let openY = 0
  let silent = 0
  /** How far the raw events moved since the last move. */
  let since = 0
  const none = { dx: 0, dy: 0 }
  return ({ type, pointerType, movementX: dx, movementY: dy, timeStamp: at }) => {
    if (!dx && !dy) return none
    const raw = type === 'pointerrawupdate'
    // No raw event tells the first step of a finger.
    if (pointerType !== 'mouse') return raw ? none : { dx, dy }
    if (raw) {
      if (!byRaw) {
        // A move that went out holds this motion.
        if (at <= movesAt) return none
        byRaw = true
        openX = openY = 0
      }
      rawAt = at
      silent = 0
      since += Math.abs(dx) + Math.abs(dy)
      openX -= dx
      openY -= dy
      return { dx, dy }
    }
    if (!byRaw) {
      movesAt = at
      return { dx, dy }
    }
    openX += dx
    openY += dy
    // At the same moment both have told everything. Else one is ahead, by a
    // frame at most: without that limit, two that differ in size and never
    // carry the same time would pile up a jump, for a silence to let out.
    if (at === rawAt) openX = openY = 0
    else if (since) {
      const most = since + Math.abs(dx) + Math.abs(dy)
      openX = Math.min(most, Math.max(-most, openX))
      openY = Math.min(most, Math.max(-most, openY))
    }
    since = 0
    if (at <= rawAt) {
      silent = 0
      return none
    }
    silent += 1
    if (silent < RAW_SILENT_MOVES) return none
    byRaw = false
    movesAt = at
    return { dx: openX, dy: openY }
  }
}
