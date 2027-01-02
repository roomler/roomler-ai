// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5632 — the notice over a computer whose display is off. Only input wakes
// it, so the notice lies inside the stage that listens for the mouse, stops no
// event, and tells only a viewer who may send input to move the mouse.
//
// RemoteControl.vue is too large to mount, so the overlay's own template is
// cut out of it and rendered with what a device sends.
import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { defineComponent, ref } from 'vue'
import { mount } from '@vue/test-utils'
import { parse as parseSfc } from '@vue/compiler-sfc'
import { NodeTypes, type ElementNode, type TemplateChildNode } from '@vue/compiler-dom'
import { mediaWaitingCopy, mediaWaitingHint, type RcMediaWaiting } from '@/composables/useRemoteControl'

const source = readFileSync(resolve(process.cwd(), 'src/views/remote/RemoteControl.vue'), 'utf8')
const { descriptor } = parseSfc(source, { filename: 'RemoteControl.vue' })

/** Each `rc-media-waiting` element, with the elements around it, outermost first. */
function overlays(node: TemplateChildNode, around: ElementNode[] = [], out: ElementNode[][] = []): ElementNode[][] {
  if (node.type !== NodeTypes.ELEMENT) return out
  const own = [...around, node]
  const id = node.props.find((p) => p.type === NodeTypes.ATTRIBUTE && p.name === 'data-testid')
  if (id?.type === NodeTypes.ATTRIBUTE && id.value?.content === 'rc-media-waiting') out.push(own)
  for (const child of node.children) overlays(child, own, out)
  return out
}

const found = (descriptor.template?.ast?.children ?? []).flatMap((c) => overlays(c))
const overlay = found[0].at(-1)!

/** Word for word what the daemon sends (`MEDIA_WAITING_HINT_WAKE`). */
const DARK: RcMediaWaiting = {
  for: 'display_wake',
  deadlineMs: 60_000,
  hint:
    "This computer's display is off: it went to sleep. Moving the mouse or pressing a key wakes it, from this " +
    'viewer when it controls the computer, or at the computer itself; the picture comes back by itself.',
}

/** The same over a picture (`MEDIA_WAITING_HINT_OLD`, with `shown`). */
const OLD: RcMediaWaiting = {
  for: 'display_wake',
  deadlineMs: 60_000,
  shown: true,
  hint:
    "This computer's display is off, so the picture may be old. Moving the mouse or pressing a key wakes it, from " +
    'this viewer when it controls the computer, or at the computer itself. A change on its screen shows by itself.',
}

function mounted(waiting: RcMediaWaiting, inputGranted: boolean) {
  const Overlay = defineComponent({
    template: overlay.loc.source.replace('v-else-if=', 'v-if='),
    setup: () => ({
      rc: { mediaWaiting: ref<RcMediaWaiting | null>(waiting), inputGranted: ref(inputGranted) },
      mediaWaitingCopy,
      mediaWaitingHint,
      mediaWaitingEnds: '12:00',
    }),
  })
  return mount(Overlay, { global: { stubs: { VIcon: true } } })
}

function render(waiting: RcMediaWaiting, inputGranted: boolean): string {
  const wrapper = mounted(waiting, inputGranted)
  const text = wrapper.text().replace(/\s+/g, ' ').trim()
  wrapper.unmount()
  return text
}

describe('#5632: the notice over a display that is off', () => {
  it('tells a viewer who may send input how to wake it', () => {
    const text = render(DARK, true)
    expect(text).toContain("This computer's display is asleep.")
    expect(text).toContain(DARK.hint)
  })

  it('tells a viewer who may not that the picture comes back, and nothing of a mouse', () => {
    const text = render(DARK, false)
    expect(text).toContain("This computer's display is asleep.")
    expect(text).toContain('comes back by itself')
    expect(text).not.toMatch(/mouse|key/i)
  })

  // The picture of an unlocked computer stays on the stage. It may be the live
  // one or not, so the notice says just that, first, and covers little of it.
  it('over a picture says first that it may be old, in two short sentences', () => {
    for (const [granted, then] of [
      [true, 'Move the mouse or press a key to wake it.'],
      [false, 'This session only views the computer. A change on its screen shows by itself.'],
    ] as const) {
      const wrapper = mounted(OLD, granted)
      const said = wrapper.findAll('p').map((p) => p.text())
      wrapper.unmount()
      expect(said).toEqual(['This picture may be old: the display is asleep.', then])
      // A phone shows some 45 letters in a line: four lines at most.
      expect(said.join(' ').length).toBeLessThan(45 * 4)
    }
    expect(render(OLD, false)).not.toMatch(/mouse|key/i)
    expect(mediaWaitingCopy('display_wake', true).status).toMatch(/may be old/)
    expect(mediaWaitingCopy('display_wake').title).not.toMatch(/picture/)
  })

  it('over a picture is a band at its top, and covers the stage only where there is none', () => {
    const rule = (name: string) => {
      const css = descriptor.styles.map((s) => s.content).join('\n')
      const at = css.indexOf(`\n${name} {`)
      expect(at, name).toBeGreaterThan(-1)
      return css.slice(at, css.indexOf('}', at))
    }
    for (const [waiting, band] of [
      [OLD, true],
      [DARK, false],
      [{ ...DARK, shown: false }, false],
    ] as const) {
      const wrapper = mounted(waiting, true)
      expect(wrapper.classes()).toContain('no-media-overlay')
      expect(wrapper.classes('no-media-band')).toBe(band)
      expect(wrapper.find('v-icon-stub').exists()).toBe(!band)
      wrapper.unmount()
    }
    expect(rule('.no-media-overlay')).toMatch(/inset: 0;/)
    // Later in the sheet, so it wins; no bottom edge, no width and no height.
    expect(source.indexOf('.no-media-band {')).toBeGreaterThan(source.indexOf('.no-media-overlay {'))
    expect(rule('.no-media-band')).toMatch(/inset: 0 0 auto 0;/)
    expect(rule('.no-media-band')).not.toMatch(/width|height/)
  })

  it("leaves every other wait's sentence to the device, whoever reads it", () => {
    for (const f of ['person_at_screen', 'screen_unlock', 'session_away', 'host_sleep', 'something_newer']) {
      for (const granted of [true, false]) {
        expect(mediaWaitingHint({ for: f, hint: 'the device says this' }, granted)).toBe('the device says this')
      }
    }
  })

  it('is one element, inside the stage whose listeners send the input, and holds no event back', () => {
    expect(found).toHaveLength(1)
    const stage = found[0].find((e) =>
      e.props.some((p) => p.type === NodeTypes.ATTRIBUTE && p.name === 'ref' && p.value?.content === 'stageEl'),
    )
    expect(stage, 'the notice is a child of the stage').toBeDefined()
    const between = found[0].slice(found[0].indexOf(stage!) + 1)
    const handlers = (e: ElementNode): string[] => [
      ...e.props.filter((p) => p.type === NodeTypes.DIRECTIVE && p.name === 'on').map((p) => p.loc.source),
      ...e.children.flatMap((c) => (c.type === NodeTypes.ELEMENT ? handlers(c) : [])),
    ]
    expect(between.flatMap(handlers)).toEqual([])
  })
})
