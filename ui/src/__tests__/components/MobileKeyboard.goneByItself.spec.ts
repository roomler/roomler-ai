// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// #5277 — the phone's Back key, or the soft keyboard's own arrow, puts the
// keyboard away and tells the page nothing: the field keeps the focus, and the
// button went on saying "Hide". What the page can see is how much of its layout
// the keyboard covers (`visualViewport`), so that is what is played here, in
// CSS px: 412 x 700 is a phone held upright, 892 x 330 the same phone sideways.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { mount, type VueWrapper } from '@vue/test-utils'
import { nextTick } from 'vue'
import MobileKeyboard from '@/components/remote/MobileKeyboard.vue'

class View extends EventTarget {
  width = 412
  height = 700
  scale = 1
}
let view: View
let wrapper: VueWrapper
const layout = { width: 412, height: 700 }

/** The page as the browser lays it out, and the part of it nothing covers. */
function shows(next: { covered: number; width?: number; height?: number; scale?: number }) {
  layout.width = next.width ?? layout.width
  layout.height = next.height ?? layout.height
  view.scale = next.scale ?? 1
  view.width = layout.width / view.scale
  view.height = (layout.height - next.covered) / view.scale
  view.dispatchEvent(new Event('resize'))
}
const later = async (ms: number) => {
  vi.advanceTimersByTime(ms)
  await nextTick()
}
const closed = () => wrapper.emitted('close')?.length ?? 0

beforeEach(async () => {
  vi.useFakeTimers()
  Object.assign(layout, { width: 412, height: 700 })
  view = new View()
  vi.stubGlobal('visualViewport', view)
  vi.spyOn(document.documentElement, 'clientWidth', 'get').mockImplementation(() => layout.width)
  vi.spyOn(document.documentElement, 'clientHeight', 'get').mockImplementation(() => layout.height)
  wrapper = mount(MobileKeyboard, { props: { open: false }, attachTo: document.body })
  await wrapper.setProps({ open: true })
  await nextTick()
})
afterEach(() => {
  wrapper.unmount()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

describe('#5277: the soft keyboard goes away by itself', () => {
  it('and the page says so: the viewer closes it too', async () => {
    shows({ covered: 312 })
    await later(2_000)
    expect(closed(), 'it is up').toBe(0)
    shows({ covered: 0 })
    await later(1_000)
    expect(closed(), 'it is gone').toBe(1)
  })

  it('a smaller keyboard in its place is still a keyboard', async () => {
    shows({ covered: 312 })
    shows({ covered: 90 })
    await later(2_000)
    expect(closed()).toBe(0)
    shows({ covered: 0 })
    await later(1_000)
    expect(closed()).toBe(1)
  })

  it('a moment without one, as the phone changes keyboards, is not its end', async () => {
    shows({ covered: 312 })
    shows({ covered: 0 })
    await later(100)
    shows({ covered: 280 })
    await later(2_000)
    expect(closed()).toBe(0)
  })

  it('turning the phone is not its end, and it is noticed sideways too', async () => {
    shows({ covered: 312 })
    shows({ width: 892, height: 330, covered: 0 })
    await later(2_000)
    expect(closed(), 'the phone was turned').toBe(0)
    shows({ covered: 190 })
    await later(2_000)
    expect(closed()).toBe(0)
    shows({ covered: 0 })
    await later(1_000)
    expect(closed(), 'put away sideways').toBe(1)
  })

  it('a phone turned within the moment is not its end', async () => {
    shows({ covered: 312 })
    shows({ covered: 0 })
    await later(100)
    shows({ width: 892, height: 330, covered: 0 })
    await later(2_000)
    expect(closed()).toBe(0)
  })
})

describe('#5277: with a hardware keyboard no soft keyboard ever comes, and the key row stays', () => {
  it("the browser's own bar comes and goes", async () => {
    for (const height of [756, 700, 756, 700]) {
      shows({ height, covered: 0 })
      await later(1_000)
    }
    // The bar slides over the page before the layout follows it.
    shows({ covered: 56 })
    await later(1_000)
    shows({ covered: 0 })
    await later(1_000)
    expect(closed()).toBe(0)
  })

  it('a bar of suggestions at the bottom comes and goes', async () => {
    shows({ covered: 70 })
    await later(1_000)
    shows({ covered: 0 })
    await later(1_000)
    expect(closed()).toBe(0)
  })

  it('a soft keyboard that leaves for a hardware one leaves the row to it', async () => {
    const press = (code: string, key: string) =>
      wrapper.find('textarea').element.dispatchEvent(new KeyboardEvent('keydown', { code, key, bubbles: true }))
    shows({ covered: 312 })
    press('KeyA', 'a')
    shows({ covered: 0 })
    await later(1_000)
    expect(closed()).toBe(0)
  })

  it("a soft keyboard's own key, which names no place on a keyboard, is no hardware key", async () => {
    shows({ covered: 312 })
    wrapper.find('textarea').element.dispatchEvent(new KeyboardEvent('keydown', { code: '', key: 'Unidentified', bubbles: true }))
    shows({ covered: 0 })
    await later(1_000)
    expect(closed()).toBe(1)
  })

  it('the person zooms in and out', async () => {
    shows({ covered: 0, scale: 2.5 })
    await later(1_000)
    shows({ covered: 0 })
    await later(1_000)
    expect(closed()).toBe(0)
  })
})

describe('#5277: once it is closed', () => {
  it('nothing is read any more', async () => {
    shows({ covered: 312 })
    shows({ covered: 0 })
    await wrapper.setProps({ open: false })
    await later(1_000)
    const before = closed()
    shows({ covered: 312 })
    shows({ covered: 0 })
    await later(1_000)
    expect(closed()).toBe(before)
  })

  it('and opened again, it starts anew', async () => {
    shows({ covered: 312 })
    await wrapper.setProps({ open: false })
    await later(1_000)
    const before = closed()
    await wrapper.setProps({ open: true })
    await nextTick()
    shows({ covered: 0 })
    await later(1_000)
    expect(closed(), 'the keyboard of before is no sign of this one').toBe(before)
  })

  it('a browser that cannot say how much is covered keeps the key row', async () => {
    wrapper.unmount()
    vi.stubGlobal('visualViewport', undefined)
    wrapper = mount(MobileKeyboard, { props: { open: false }, attachTo: document.body })
    await wrapper.setProps({ open: true })
    await later(1_000)
    expect(wrapper.find('[data-testid="mobile-keyboard"]').exists()).toBe(true)
    expect(closed()).toBe(0)
  })
})
