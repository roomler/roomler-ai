// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// #2947 — on a phone the red notice about clipboard auto-sync lay over the
// on-screen controls at each connect, and named an icon Android's Chrome does
// not have. There the Settings panel says it, under the switch it is about.
// RemoteControl.vue is too large to mount: its own callback is run and its
// template parsed, as in rcNoPath.spec.ts.
import { describe, expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { parse as parseSfc } from '@vue/compiler-sfc'
import { NodeTypes, type ElementNode, type TemplateChildNode } from '@vue/compiler-dom'

const source = readFileSync(resolve(process.cwd(), 'src/views/remote/RemoteControl.vue'), 'utf8').replace(/\r\n/g, '\n')
const { descriptor } = parseSfc(source, { filename: 'RemoteControl.vue' })

function elements(node: ElementNode | TemplateChildNode, out: ElementNode[] = []): ElementNode[] {
  if (node.type === NodeTypes.ELEMENT) out.push(node as ElementNode)
  if ('children' in node && Array.isArray(node.children)) {
    for (const c of node.children as TemplateChildNode[]) elements(c, out)
  }
  return out
}
const all = elements(descriptor.template!.ast as unknown as ElementNode)
const byTestId = (id: string) =>
  all.find((el) => el.props.some((p) => p.type === NodeTypes.ATTRIBUTE && p.name === 'data-testid' && p.value?.content === id))

/** What the page puts up by itself when the browser denies the clipboard. */
function floats(coarsePointer: boolean): string[] {
  const watch = /watch\(\n {2}\(\) => rc\.clipboardSyncBlocked\.value,\n {2}(\(blocked\) => \{\n[\s\S]*?\n {2}\}),\n\)/.exec(descriptor.scriptSetup!.content)
  expect(watch, 'the page watches the denial').not.toBeNull()
  const showError = vi.fn()
  new Function('showError', 'coarsePointer', `return ${watch![1]}`)(showError, coarsePointer)(true)
  return showError.mock.calls.map(([text]) => String(text))
}

/** Is the caption under the switch shown in this state? */
function captioned(state: { coarsePointer: boolean; blocked: boolean; on?: boolean }): boolean {
  const el = byTestId('rc-clipboard-autosync-blocked')
  if (!el) return false
  const cond = el.props.find((p) => p.type === NodeTypes.DIRECTIVE && p.name === 'if')
  const exp = cond?.type === NodeTypes.DIRECTIVE && cond.exp && 'content' in cond.exp ? cond.exp.content : 'true'
  const scope = {
    coarsePointer: state.coarsePointer,
    clipboardAutoSyncOn: state.on ?? true,
    clipboardRefusal: null,
    rc: { clipboardGranted: { value: true }, clipboardSyncBlocked: { value: state.blocked } },
  }
  return !!new Function('scope', `with (scope) { return (${exp}) }`)(scope)
}

describe('#2947: a browser that does not let the page read the clipboard', () => {
  it('on a phone, nothing is laid over the picture and its controls', () => {
    expect(floats(true)).toEqual([])
  })

  it('on a phone, Settings says so under the switch, and where to allow it', () => {
    expect(captioned({ coarsePointer: true, blocked: true })).toBe(true)
    expect(captioned({ coarsePointer: true, blocked: false })).toBe(false)
    expect(captioned({ coarsePointer: true, blocked: true, on: false })).toBe(false)
    const text = byTestId('rc-clipboard-autosync-blocked')!.loc.source
    // The words of Chrome for Android 149's own menu (read in the emulator).
    expect(text.replace(/\s+/g, ' ')).toContain('menu, Page info, Permissions, Clipboard')
    expect(text).not.toMatch(/Site controls/)
    expect(text).not.toMatch(/address bar/)
  })

  it('on a desktop, the notice stays as it was', () => {
    expect(floats(false)).toEqual([expect.stringMatching(/^Clipboard auto-sync needs clipboard permission — click the clipboard icon/)])
    expect(captioned({ coarsePointer: false, blocked: true })).toBe(false)
  })
})
