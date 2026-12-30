// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #3962 — nothing on the device could show the consent question. The page says
// so under its waiting line, which stays: the question still stands, and
// someone at the device can answer it in a terminal. RemoteControl.vue is too
// large to mount, so its template is parsed, as rcNoPath.spec.ts does.
import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { parse as parseSfc } from '@vue/compiler-sfc'
import { NodeTypes, type ElementNode, type TemplateChildNode } from '@vue/compiler-dom'
import en from '@/locales/en.json'

const source = readFileSync(resolve(process.cwd(), 'src/views/remote/RemoteControl.vue'), 'utf8')
const root = parseSfc(source, { filename: 'RemoteControl.vue' }).descriptor.template!.ast as unknown as ElementNode

function elements(node: ElementNode | TemplateChildNode, out: ElementNode[] = []): ElementNode[] {
  if (node.type === NodeTypes.ELEMENT) out.push(node as ElementNode)
  if ('children' in node && Array.isArray(node.children)) {
    for (const c of node.children as TemplateChildNode[]) elements(c, out)
  }
  return out
}
function directive(el: ElementNode, name: string): string | null {
  for (const p of el.props) {
    if (p.type === NodeTypes.DIRECTIVE && p.name === name) {
      return p.exp && 'content' in p.exp ? p.exp.content.trim() : ''
    }
  }
  return null
}
const testid = (el: ElementNode) =>
  el.props.flatMap((p) => (p.type === NodeTypes.ATTRIBUTE && p.name === 'data-testid' ? [p.value?.content] : []))[0]

describe('#3962: the waiting page of a question nothing on the device could show', () => {
  it('says so under the waiting line, which stays', () => {
    const waiting = elements(root).filter(
      (el) => directive(el, 'else-if') === "['requesting', 'awaiting_consent', 'negotiating'].includes(rc.phase.value)",
    )
    expect(waiting).toHaveLength(1)
    const inside = elements(waiting[0])
    const note = inside.filter((el) => testid(el) === 'rc-consent-no-surface')
    expect(note).toHaveLength(1)
    expect(directive(note[0], 'if')).toBe('rc.consentNoSurface.value')
    expect(note[0].loc.source).toContain("t('remote.session.consentNoSurface')")
    const line = inside.find((el) => el.tag === 'p' && el.loc.source.includes('phaseLabel'))!
    expect(directive(line, 'if')).toBeNull()
    expect(inside.indexOf(line)).toBeLessThan(inside.indexOf(note[0]))
  })

  it('names the command that works as it is written', () => {
    const text = (en.remote.session as unknown as Record<string, string>).consentNoSurface
    // Bare `roomlerd consent` is a usage error; `--list` prints each open
    // question with the line that approves it.
    expect(text).toContain('roomlerd consent --list')
    expect(text).toMatch(/administrator or with sudo/)
  })
})
