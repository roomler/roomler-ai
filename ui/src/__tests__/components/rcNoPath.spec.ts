// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #2781 — a session the device ended because no network path can carry it is
// not retried by the page, so the ended page must offer the next try as a
// button. RemoteControl.vue is too large to mount, so its template is parsed,
// as rcBreakGlassOffer.spec.ts does.
import { describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { parse as parseSfc } from '@vue/compiler-sfc'
import { NodeTypes, type ElementNode, type TemplateChildNode } from '@vue/compiler-dom'
import en from '@/locales/en.json'

const source = readFileSync(resolve(process.cwd(), 'src/views/remote/RemoteControl.vue'), 'utf8')
const { descriptor } = parseSfc(source, { filename: 'RemoteControl.vue' })
const root = descriptor.template!.ast as unknown as ElementNode

function elements(node: ElementNode | TemplateChildNode, out: ElementNode[] = []): ElementNode[] {
  if (node.type === NodeTypes.ELEMENT) out.push(node as ElementNode)
  if ('children' in node && Array.isArray(node.children)) {
    for (const c of node.children as TemplateChildNode[]) elements(c, out)
  }
  return out
}

function directive(el: ElementNode, name: string, arg?: string): string | null {
  for (const p of el.props) {
    if (p.type !== NodeTypes.DIRECTIVE || p.name !== name) continue
    if (arg && !(p.arg && 'content' in p.arg && p.arg.content === arg)) continue
    return p.exp && 'content' in p.exp ? p.exp.content.trim() : ''
  }
  return null
}

/** The page's stages: the branches of the one v-if chain that holds `NO_PATH`. */
const NO_PATH = "rc.phase.value === 'reconnecting' && rc.noPathRetrying.value"
const condition = (el: ElementNode) => directive(el, 'if') ?? directive(el, 'else-if')
const stages = (() => {
  const siblings = elements(root)
    .map((el) => el.children.filter((c) => c.type === NodeTypes.ELEMENT) as ElementNode[])
    .find((all) => all.some((el) => condition(el) === NO_PATH))!
  const at = siblings.findIndex((el) => condition(el) === NO_PATH)
  let first = at
  while (directive(siblings[first], 'if') === null) first -= 1
  let last = at
  while (siblings[last + 1] && directive(siblings[last + 1], 'else-if') !== null) last += 1
  return siblings.slice(first, last + 1)
})()
/** The condition of the stage Vue shows for `state`: the first that holds. */
function stageShown(state: Record<string, unknown>): string | null {
  const shown = stages.find((el) => new Function('state', `with (state) { return (${condition(el)}) }`)(state))
  return shown ? condition(shown) : null
}

const testid = (el: ElementNode) =>
  el.props.flatMap((p) => (p.type === NodeTypes.ATTRIBUTE && p.name === 'data-testid' ? [p.value?.content] : []))[0]

describe('#2781: the ended page of a device with no network path', () => {
  it('offers one Try again button, only there, that starts a session', () => {
    const panels = elements(root).filter((el) => directive(el, 'else-if') === "rc.endedBy.value === 'no_path'")
    expect(panels).toHaveLength(1)
    const retries = (el: ElementNode) => elements(el).filter((e) => testid(e) === 'rc-no-path-retry')
    expect(retries(root)).toHaveLength(1)
    const [button] = retries(panels[0])
    expect(directive(button, 'on', 'click')).toBe('startSession')
    expect(directive(button, 'bind', 'disabled')).toBe('!canConnect')
  })

  it('offers it while the page still tries by itself too, so nobody has to wait for the next try', () => {
    const waiting = elements(root).filter((el) => condition(el) === NO_PATH)
    expect(waiting).toHaveLength(1)
    const inside = elements(waiting[0])
    const click = (id: string) => inside.filter((el) => testid(el) === id).map((el) => directive(el, 'on', 'click'))
    expect(click('rc-no-path-retry-now')).toEqual(['rc.retryNow()'])
    expect(click('rc-no-path-cancel')).toEqual(['leave()'])
  })

  // What a redial keeps on the page: the sleep notice of the session before, and
  // why it had no picture. Neither may hide the button: a laptop that wakes on a
  // network that blocks everything has said both.
  it('shows that stage whatever else the redial still says, and each of the others without a verdict', () => {
    const at = (phase: string, noPath: boolean, kept: { asleep?: boolean; noPicture?: boolean }) =>
      stageShown({
        rc: { phase: { value: phase }, noPathRetrying: { value: noPath } },
        asleepWhileRedialling: kept.asleep ? { hint: '' } : null,
        noPictureWhileRedialling: kept.noPicture ? { title: '' } : null,
      })
    expect(at('reconnecting', true, {})).toBe(NO_PATH)
    expect(at('reconnecting', true, { asleep: true })).toBe(NO_PATH)
    expect(at('reconnecting', true, { noPicture: true })).toBe(NO_PATH)
    expect(at('reconnecting', true, { asleep: true, noPicture: true })).toBe(NO_PATH)
    expect(at('reconnecting', false, { asleep: true })).toBe('asleepWhileRedialling')
    expect(at('reconnecting', false, { noPicture: true })).toBe('noPictureWhileRedialling')
    expect(at('reconnecting', false, {})).toBe("rc.phase.value === 'reconnecting'")
    // A try in flight has no next one to ask for.
    expect(at('negotiating', true, {})).toContain("'negotiating'")
    expect(at('closed', false, { asleep: true })).toContain("rc.phase.value === 'closed'")
  })

  it('has its words', () => {
    expect(en.remote.session.noPath).toEqual({
      title: 'No network path to this device.',
      waiting: 'This page tries again by itself.',
      retry: 'Try again',
    })
  })
})
