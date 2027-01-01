// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * #2092 — the companion's "Browsers" card: the list of browsers this device
 * has met, taking one off it, and its reset.
 *
 * Driven by the REAL `index.html` and scripts, `app.js` included, in jsdom,
 * against a mocked Tauri `invoke`.
 */
import { beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const FRONT = join(HERE, '..', '..', '..', '..', 'agents', 'roomler-desktop', 'src', 'front')
const read = (file: string) => readFileSync(join(FRONT, file), 'utf8')

type Args = Record<string, unknown>
const browser = (key: string, more: Args = {}) => ({
  key,
  fingerprint: '3f2a 9c01',
  user_id: '66f0c0ffee00000000000a01',
  first_seen: '2026-11-02T08:00:00Z',
  ...more,
})
const ana = browser('ana-key', {
  person: 'Ana',
  browser: 'Chrome on <b>Windows</b>',
  org: 'acme',
  last_used: '2026-12-30T08:00:00Z',
})

let answers: Record<string, unknown> = {}
let asked: Array<[string, Args | undefined]> = []
async function invoke(name: string, args?: Args) {
  if (!name.startsWith('cmd_browser')) return {}
  asked.push([name, args])
  const answer = answers[name]
  if (typeof answer === 'string') throw answer
  return answer
}

const at = (id: string) => document.getElementById(id) as HTMLButtonElement
const settled = () => new Promise((resolve) => setTimeout(resolve, 5))
const rows = () => [...document.querySelectorAll<HTMLElement>('.br-row')]
const removeButton = (row: HTMLElement) => row.querySelector('button')!
async function click(button: () => HTMLButtonElement) {
  button().click()
  await settled()
}
async function visit() {
  document.dispatchEvent(new CustomEvent('roomler:view', { detail: 'settings' }))
  await settled()
}

beforeAll(() => {
  const page = new DOMParser().parseFromString(read('index.html'), 'text/html')
  const scripts = [...page.querySelectorAll('script')].map((s) => s.getAttribute('src'))
  expect(scripts).toContain('browsers.js')
  page.querySelectorAll('script').forEach((script) => script.remove())
  document.body.innerHTML = page.body.innerHTML
  vi.spyOn(console, 'warn').mockImplementation(() => {})
  ;(window as unknown as Args).__TAURI__ = { core: { invoke } }
  window.eval(['app.js', 'browsers.js'].map(read).join('\n;\n'))
  document.dispatchEvent(new Event('DOMContentLoaded'))
})

beforeEach(async () => {
  answers = {
    cmd_browsers: { policy: 'audit', browsers: [ana, browser('bare-key')] },
    cmd_browser_remove: { policy: 'audit', browsers: [browser('bare-key')], removed: 1 },
    cmd_browser_trust: { policy: 'enforce', browsers: [ana], added: 1 },
    cmd_browsers_reset: { policy: 'audit', removed: 2 },
  }
  await visit()
  asked = []
})

describe('the Browsers card', () => {
  it('lists whose browser each one is, and shows what a browser says as text', () => {
    expect(rows().map((r) => r.dataset.key)).toEqual(['ana-key', 'bare-key'])
    const [first, bare] = rows()
    expect(first!.textContent).toContain('Chrome on <b>Windows</b> Ana · acme')
    expect(first!.querySelector('b')).toBeNull()
    expect(first!.textContent).toContain('Last used 2026-12-30, first seen 2026-11-02')
    expect(bare!.textContent).toContain('A browser 66f0c0ffee00000000000a01')
    expect(bare!.textContent).toContain('First seen 2026-11-02')
    expect(at('br-policy').textContent).toContain('Every browser can open a session')
  })

  it('takes a browser off at the second click and shows the list after it', async () => {
    await click(() => removeButton(rows()[0]!))
    expect(asked).toEqual([])
    expect(removeButton(rows()[0]!).textContent).toBe('Confirm remove')
    expect(removeButton(rows()[1]!).textContent).toBe('Remove')
    await click(() => removeButton(rows()[0]!))
    expect(asked).toEqual([['cmd_browser_remove', { key: 'ana-key' }]])
    expect(rows().map((r) => r.dataset.key)).toEqual(['bare-key'])
    expect(at('br-result').textContent).toContain('Removed')
  })

  it('shows the refused browsers apart, and lets one in at the second click', async () => {
    expect(at('br-refused').hidden).toBe(true)
    const theirs = browser('new-key', { person: 'Ana', at: '2026-12-30T22:10:41Z' })
    answers.cmd_browsers = {
      policy: 'enforce',
      browsers: [ana],
      refused: [theirs, { ...ana, at: '' }],
      notes: ['Only one browser is on the list.'],
    }
    document.dispatchEvent(new CustomEvent('roomler:browsers'))
    await settled()
    asked = []
    expect(at('br-policy').textContent).toContain('Only the browsers on this list')
    expect(at('br-notes').textContent).toBe('Only one browser is on the list.')
    expect(at('br-refused').hidden).toBe(false)
    const refused = () => [...at('br-refused-rows').querySelectorAll<HTMLElement>('.br-row')]
    expect(refused().map((r) => r.dataset.key)).toEqual(['new-key', 'ana-key'])
    expect(refused()[0]!.textContent).toContain('Refused ')

    // The same key is on both lists (another person's): one button is armed.
    await click(() => refused()[1]!.querySelector('button')!)
    expect(refused()[1]!.textContent).toContain('Confirm trust')
    expect(removeButton(rows()[0]!).textContent).toBe('Remove')
    await click(() => refused()[0]!.querySelector('button')!)
    expect(asked).toEqual([])
    await click(() => refused()[0]!.querySelector('button')!)
    expect(asked).toEqual([['cmd_browser_trust', { key: 'new-key' }]])
    expect(at('br-refused').hidden).toBe(true)
    expect(at('br-notes').hidden).toBe(true)
    expect(at('br-result').textContent).toContain('Trusted')
  })

  it('a click on another button arms that one and does nothing', async () => {
    await click(() => removeButton(rows()[0]!))
    await click(() => at('btn-br-reset'))
    expect(asked).toEqual([])
    expect(removeButton(rows()[0]!).textContent).toBe('Remove')
    expect(at('btn-br-reset').textContent).toContain('Confirm')
    await click(() => at('btn-br-reset'))
    expect(asked).toEqual([['cmd_browsers_reset', {}]])
    expect(rows()).toEqual([])
    expect(at('br-rows').textContent).toBe('No browser is on the list.')
    expect(at('br-result').className).toContain('banner-ok')
    expect(at('btn-br-reset').textContent).toBe('Reset the list')
  })

  it('says it when a reset did not reach every list', async () => {
    answers.cmd_browsers_reset = { policy: 'audit', removed: 1, problems: ['a half was not reached'] }
    await click(() => at('btn-br-reset'))
    await click(() => at('btn-br-reset'))
    expect(at('br-result').className).toContain('banner-error')
    expect(at('br-problems').textContent).toBe('a half was not reached')
    expect(at('br-problems').hidden).toBe(false)
    expect(at('br-rows').textContent).toBe('No browser to show.')
  })

  it("keeps the list and shows the service's words when it refuses a change", async () => {
    answers.cmd_browsers_reset = 'Nothing was read or changed: not at the screen'
    await click(() => at('btn-br-reset'))
    await click(() => at('btn-br-reset'))
    expect(at('br-result').textContent).toBe('Nothing was read or changed: not at the screen')
    expect(rows()).toHaveLength(2)
    expect(at('btn-br-reset').disabled).toBe(false)
  })

  it('shows no buttons when the list cannot be read, and reads it at the next visit', async () => {
    const readable = answers.cmd_browsers
    answers.cmd_browsers = 'device service not running'
    await visit()
    expect(at('br-rows').textContent).toBe('device service not running')
    expect(at('br-actions').hidden).toBe(true)
    answers.cmd_browsers = readable
    await visit()
    expect(rows()).toHaveLength(2)
    expect(at('br-actions').hidden).toBe(false)
  })
})
