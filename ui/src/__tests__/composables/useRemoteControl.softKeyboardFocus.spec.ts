// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// #5277 — the pointer entering the picture took the focus from the soft
// keyboard's own field too, and the keyboard closed: at every touch on the
// picture, and under a mouse at rest where the opening keyboard moved it. The
// page's real listeners and the real keyboard. That no key comes twice while
// both are there is `e2e-harness/softkbd.spec.ts`, "pointer inside the stage".
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { nextTick, ref } from 'vue'
import { mount } from '@vue/test-utils'
import { createPinia, setActivePinia } from 'pinia'
import MobileKeyboard from '@/components/remote/MobileKeyboard.vue'
import { useRemoteControl } from '@/composables/useRemoteControl'

let stage: HTMLElement
const cleanup: (() => void)[] = []
beforeEach(() => {
  setActivePinia(createPinia())
  stage = document.createElement('div')
  stage.tabIndex = 0
  document.body.appendChild(stage)
  cleanup.push(() => stage.remove())
})
afterEach(() => cleanup.splice(0).forEach((f) => f()))

/** The viewer's listeners on the picture, with the page's anchor or without. */
const attach = (options?: { focusAnchor: HTMLElement }) =>
  cleanup.push(useRemoteControl(ref(null), { userId: () => null }).attachInput(stage, options))
const enters = (pointerType: string) =>
  stage.dispatchEvent(Object.defineProperty(new MouseEvent('pointerenter'), 'pointerType', { value: pointerType }))

/** The soft keyboard, open as the button opens it. */
async function keyboard() {
  const kbd = mount(MobileKeyboard, { props: { open: false }, attachTo: document.body })
  cleanup.push(() => kbd.unmount())
  await kbd.setProps({ open: true } as object)
  await nextTick()
  const field = kbd.get('textarea').element
  expect(document.activeElement).toBe(field)
  return { field, closed: () => kbd.emitted('close')?.length ?? 0 }
}

describe('#5277 — the pointer enters the picture', () => {
  for (const pointerType of ['touch', 'mouse']) {
    it(`the soft keyboard stays open (${pointerType})`, async () => {
      attach({ focusAnchor: stage })
      const kbd = await keyboard()
      enters(pointerType)
      expect(kbd.closed()).toBe(0)
      expect(document.activeElement).toBe(kbd.field)
    })
  }

  it('and stays open where the page names no anchor', async () => {
    attach()
    const kbd = await keyboard()
    enters('touch')
    expect(kbd.closed()).toBe(0)
  })

  it('a button of the page still loses the focus to the picture, and so does a field', () => {
    attach({ focusAnchor: stage })
    for (const tag of ['button', 'input']) {
      const el = document.body.appendChild(document.createElement(tag))
      cleanup.push(() => el.remove())
      el.focus()
      expect(document.activeElement).toBe(el)
      enters('mouse')
      expect(document.activeElement).toBe(stage)
    }
  })
})
