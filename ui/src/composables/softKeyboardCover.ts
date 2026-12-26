// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// #5277 — has the OS's soft keyboard gone away by itself? No event says so: the
// phone's Back key and the keyboard's own arrow leave the page's field focused.
// A page can only see how much of its layout something covers.

/** Something covers at least this much (CSS px) when it is a soft keyboard. A
 *  browser's own bar, or a bar of suggestions under a hardware keyboard, is
 *  lower. */
const KEYBOARD_COVERS_PX = 120
/** Nothing covers the page any more: rounding, at a fractional scale. */
const NOTHING_COVERS_PX = 8
/** For so long nothing covers it before the keyboard counts as gone. Phones take
 *  one keyboard away to bring another. */
export const KEYBOARD_GONE_AFTER_MS = 400

export interface PageView {
  /** The layout viewport, which a soft keyboard does not resize. */
  width: number
  height: number
  /** What is visible of its height, in the same px whatever the zoom. */
  visible: number
}

/** The page as it is now, or null where the browser cannot say. */
export function readPageView(): PageView | null {
  const view = globalThis.visualViewport
  const root = globalThis.document?.documentElement
  if (!view || !root) return null
  return { width: root.clientWidth, height: root.clientHeight, visible: view.height * view.scale }
}

/** Reads one view after the other: true while a soft keyboard that was up is
 *  not there. With a hardware keyboard none ever comes, so it never says so. A
 *  turned phone starts anew: its keyboard goes and comes back at another height.
 *  Where the browser resizes the layout with the keyboard, nothing is ever seen
 *  covered, and it never says so either. */
export function createKeyboardCoverReader(): (view: PageView) => boolean {
  let width: number | null = null
  let wasUp = false
  return ({ width: now, height, visible }) => {
    if (now !== width) {
      width = now
      wasUp = false
    }
    const covered = height - visible
    if (covered >= KEYBOARD_COVERS_PX) wasUp = true
    return wasUp && covered <= NOTHING_COVERS_PX
  }
}

/** Calls `gone` once the soft keyboard went away by itself. Returns the end of
 *  the watch. Not after a hardware key (one with a `code`: the soft ones have
 *  none): a phone may take its soft keyboard away for a hardware one, and that one
 *  types through the same field. */
export function watchKeyboardGone(gone: () => void): () => void {
  const view = globalThis.visualViewport
  if (!view) return () => {}
  const isGone = createKeyboardCoverReader()
  let timer: ReturnType<typeof setTimeout> | null = null
  let hardwareKey = false
  const onKey = (ev: KeyboardEvent) => {
    if (ev.code) hardwareKey = true
  }
  const read = () => {
    const now = readPageView()
    if (timer) clearTimeout(timer)
    timer = null
    if (now && isGone(now)) {
      timer = setTimeout(() => {
        if (!hardwareKey) gone()
      }, KEYBOARD_GONE_AFTER_MS)
    }
  }
  // Not read now: what covers the page at the opening may be the keyboard of a
  // moment ago, on its way out.
  view.addEventListener('resize', read)
  globalThis.addEventListener('keydown', onKey, { capture: true })
  return () => {
    view.removeEventListener('resize', read)
    globalThis.removeEventListener('keydown', onKey, { capture: true })
    if (timer) clearTimeout(timer)
  }
}
