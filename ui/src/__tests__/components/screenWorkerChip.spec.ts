// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-157 P3 — the devices list says of a connected Mac whose screen worker is
// not attached exactly that, with the reason its daemon gives, and says
// nothing of any other device. What it says is `screenWorkerChip`, tested on
// its own; AgentsSection is too large to mount, so its template is parsed and
// the wiring is locked, as agentsPushDeadline.spec.ts does.
import { beforeEach, describe, expect, it } from 'vitest'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { createPinia, setActivePinia } from 'pinia'
import { createI18n } from 'vue-i18n'
import { parse as parseSfc } from '@vue/compiler-sfc'
import { NodeTypes, type ElementNode, type TemplateChildNode } from '@vue/compiler-dom'
import { permissionWarnings, screenWorkerChip } from '@/components/admin/agentCodecChips'
import { useAgentStore, type Agent, type GuiWorkerBrief } from '@/stores/agents'

type Messages = Record<string, unknown>
/** Every language file the UI has, by its name (`en`). */
const LOCALES = Object.fromEntries(
  Object.entries(import.meta.glob<{ default: Messages }>('@/locales/*.json', { eager: true })).map(
    ([path, file]) => [path.replace(/^.*\/|\.json$/g, ''), file.default],
  ),
)
/** The real `t` in one language, with no fallback: a text it lacks reads as its key. */
function translator(locale: string) {
  const i18n = createI18n({
    legacy: false,
    locale,
    fallbackLocale: [],
    missingWarn: false,
    messages: { [locale]: LOCALES[locale] } as Record<string, never>,
  })
  return (key: string, named: Record<string, unknown>) => i18n.global.t(key, named)
}
const t = translator('en')

/** A Mac's row as the device list serves it. */
function mac(gui_worker?: GuiWorkerBrief, row: Partial<Agent> = {}): Agent {
  return {
    id: 'a1',
    os: 'macos',
    presence: 'online',
    is_online: true,
    capabilities: { permissions: ['no-gui-session'], ...(gui_worker ? { gui_worker } : {}) },
    ...row,
  } as unknown as Agent
}
const off = (reason?: string, one_row?: boolean): GuiWorkerBrief => ({
  state: 'not-attached',
  ...(reason ? { reason } : {}),
  ...(one_row ? { one_row } : {}),
})

/** `GuiWorkerBrief::REASONS` (crates/remote_control/src/models.rs), with what
 *  the chip says, whether a person has to act, and what the help names. */
const SAID: Array<[reason: string, one_row: boolean, why: string, color: string, help: RegExp]> = [
  ['no-console-user', true, 'nobody signed in', 'default', /starts by itself when somebody signs in there/],
  ['no-console-user', false, 'nobody signed in', 'default', /starts by itself when somebody signs in there/],
  ['launchd-owns', true, 'left to macOS', 'warning', /com\.roomler\.agent.*installer on the Mac again/],
  ['launchd-owns', false, 'left to macOS', 'default', /device of its own.*Nothing needs fixing here/],
  ['starting', true, 'starting', 'default', /normally takes a few seconds/],
  ['gave-up', true, 'gave up', 'warning', /“macOS supervisor”.*\/var\/root\/Library.*restart the Mac/],
  ['gave-up', false, 'gave up', 'warning', /“macOS supervisor”.*\/var\/root\/Library.*restart the Mac/],
  ['supervisor-off', true, 'switched off', 'warning', /macos_supervise_gui_worker = true in \/etc\/roomler\/config\.toml/],
]

describe('screenWorkerChip (FR-157 P3)', () => {
  it.each(SAID)('%s (one row: %s) says "%s" and why', (reason, one_row, why, color, help) => {
    const chip = screenWorkerChip(mac(off(reason, one_row)), t)
    expect(chip?.label).toBe(`screen worker not attached: ${why}`)
    expect(chip?.color).toBe(color)
    expect(chip?.tooltip).toMatch(/^This Mac is connected, but its screen worker.* shows no picture\. /)
    expect(chip?.tooltip).toMatch(help)
  })

  it('shows a reason it does not know as the state alone, and quotes the word', () => {
    // `constructor` and `launchd-owns-one-row`: neither a word of the wire, so
    // neither may find a text.
    for (const reason of ['a-later-reason', 'constructor', 'launchd-owns-one-row']) {
      const chip = screenWorkerChip(mac(off(reason, true)), t)
      expect(chip?.label).toBe('screen worker not attached')
      expect(chip?.color).toBe('default')
      expect(chip?.tooltip).toMatch(new RegExp(`shows no picture\\. .*does not know: ${reason}\\.$`))
    }
  })

  it('shows the state alone when the device gives no reason', () => {
    const chip = screenWorkerChip(mac(off()), t)
    expect(chip?.label).toBe('screen worker not attached')
    expect(chip?.tooltip).toMatch(/shows no picture\.$/)
  })

  it('says nothing for unsupervised, attached, or a state it does not know', () => {
    for (const state of ['unsupervised', 'attached', 'a-later-state', '']) {
      for (const one_row of [true, false]) {
        expect(screenWorkerChip(mac({ state, one_row }), t), state).toBeNull()
      }
    }
  })

  // An older agent, another OS, and every device while the server's switch is
  // off (`caps_as_served`, crates/modules/fleet/src/agent.rs): the same row.
  it('says nothing with no word', () => {
    expect(screenWorkerChip(mac(), t)).toBeNull()
    expect(screenWorkerChip(mac(undefined, { capabilities: undefined }), t)).toBeNull()
  })

  it('says nothing of a device that is not online: its row keeps the last word', () => {
    for (const presence of ['offline', 'stale'] as const) {
      expect(screenWorkerChip(mac(off('gave-up', true), { presence, is_online: false }), t)).toBeNull()
    }
  })

  it('says nothing of another OS: every text here is about a Mac', () => {
    for (const os of ['linux', 'windows'] as const) {
      expect(screenWorkerChip(mac(off('starting'), { os }), t)).toBeNull()
    }
  })

  it('stands alone: a Mac with no worker gets no permission warning beside it', () => {
    expect(permissionWarnings(mac(off('gave-up', true)))).toEqual([])
  })

  it('has every text in every language file', () => {
    expect(Object.keys(LOCALES)).toContain('en')
    for (const locale of Object.keys(LOCALES)) {
      const words = [...SAID.map(([reason, one_row]) => off(reason, one_row)), off('a-later-reason'), off()]
      for (const word of words) {
        const chip = screenWorkerChip(mac(word), translator(locale))
        expect(`${chip?.label} ${chip?.tooltip}`, `${locale}: ${word.reason}`).not.toContain('devices.screenWorker')
      }
    }
  })
})

describe('a word from before the device came back online (FR-157 P3)', () => {
  beforeEach(() => setActivePinia(createPinia()))

  const wordAfter = (row: Partial<Agent>, presence: 'online' | 'stale' | 'offline') => {
    const s = useAgentStore()
    s.agents = [mac(off('no-console-user', true), row)]
    s.applyPresence([{ agent_id: 'a1', presence }])
    return s.agents[0]!.capabilities
  }

  it('is not shown as the new connection\'s', () => {
    const caps = wordAfter({ presence: 'offline', is_online: false }, 'online')
    expect(caps?.gui_worker).toBeUndefined()
    // The rest of what the row says stays.
    expect(caps?.permissions).toEqual(['no-gui-session'])
  })

  it('stays while the device stays online', () => {
    expect(wordAfter({}, 'online')?.gui_worker?.reason).toBe('no-console-user')
  })
})

describe('AgentsSection shows the chip (FR-157 P3)', () => {
  const source = readFileSync(resolve(process.cwd(), 'src/components/admin/AgentsSection.vue'), 'utf8')
  const root = parseSfc(source, { filename: 'AgentsSection.vue' }).descriptor.template!.ast as unknown as ElementNode
  const chips: Array<{ el: ElementNode; inCard: boolean }> = []
  const attr = (el: ElementNode, name: string): string | null => {
    for (const p of el.props) {
      if (p.type === NodeTypes.ATTRIBUTE && p.name === name) return p.value?.content ?? ''
      if (p.type !== NodeTypes.DIRECTIVE) continue
      const arg = p.arg && 'content' in p.arg ? p.arg.content : null
      if ((p.name === 'bind' && arg === name) || `v-${p.name}` === name) {
        return p.exp && 'content' in p.exp ? p.exp.content : ''
      }
    }
    return null
  }
  const walk = (node: ElementNode | TemplateChildNode, inCard: boolean): void => {
    if (!('children' in node) || !Array.isArray(node.children)) return
    let card = inCard
    if (node.type === NodeTypes.ELEMENT) {
      card ||= (attr(node, 'data-testid') ?? '').includes('device-card-')
      if (attr(node, 'data-testid') === 'agent-screen-worker-chip') chips.push({ el: node, inCard: card })
    }
    for (const c of node.children as TemplateChildNode[]) walk(c, card)
  }
  walk(root, false)

  it('once in the table and once on the card, with its explanation a tap away', () => {
    expect(chips.map((c) => c.inCard).sort()).toEqual([false, true])
    for (const { el } of chips) {
      expect(el.tag).toBe('FactChip')
      expect(attr(el, 'v-if')).toBe('screenWorkerChipFor(agentFor(item)!)')
      expect(attr(el, 'color')).toBe('screenWorkerChipFor(agentFor(item)!)!.color')
      expect(attr(el, 'explain')).toBe('screenWorkerChipFor(agentFor(item)!)!.tooltip')
      expect(el.loc.source).toContain('screenWorkerChipFor(agentFor(item)!)!.label')
    }
  })

  it('opens the card\'s chip row for a device that has no other chip', () => {
    expect(source).toMatch(/function cardHasChips[\s\S]*?screenWorkerChipFor\(a\)\s*\)/)
  })
})
