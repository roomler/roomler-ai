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

function render(waiting: RcMediaWaiting, inputGranted: boolean): string {
  const Overlay = defineComponent({
    template: overlay.loc.source.replace('v-else-if=', 'v-if='),
    setup: () => ({
      rc: { mediaWaiting: ref<RcMediaWaiting | null>(waiting), inputGranted: ref(inputGranted) },
      mediaWaitingCopy,
      mediaWaitingHint,
      mediaWaitingEnds: '12:00',
    }),
  })
  const wrapper = mount(Overlay, { global: { stubs: { VIcon: true } } })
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
