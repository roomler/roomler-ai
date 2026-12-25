// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * #5214 — where Windows did not say which service this device has, the
 * companion's commands write nothing and say so. The Welcome, the settings
 * page and the enroll form show that sentence, and a second try works.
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

// What the app answers (`SERVICE_NOT_KNOWN`, commands.rs).
const SAID = 'Windows did not say which service this device has. Please try again.'
const WRITERS = ['cmd_enroll', 'cmd_re_enroll', 'cmd_config_set', 'cmd_set_device_name']

type Args = Record<string, unknown>
const row = (key: string, kind: string, value: string) => ({
  key,
  kind,
  value,
  default: value,
  group: 'General',
  description: '',
  restart_required: false,
})
const config = [
  row('auto_grant_session', 'bool', 'true'),
  row('overlay_enabled', 'bool', 'false'),
  row('log_level', 'enum:info|debug', 'info'),
]

let known = true
let enrolled = true
let written: Array<[string, Args]> = []
// While it is a list, each save of a setting waits in it for its answer: a refusal, or null.
let held: Array<(refusal: string | null) => void> | null = null
const status = () => ({ agent_version: '0', service_kind: 'unknown', enrolled, device_name: 'old' })

async function invoke(name: string, args: Args) {
  if (WRITERS.includes(name)) {
    if (!known) throw SAID
    written.push([name, args])
  }
  if (name === 'cmd_config_set' && held) {
    const refusal = await new Promise<string | null>((answer) => held!.push(answer))
    if (refusal) throw refusal
  }
  if (name === 'cmd_config_set') return { ...config.find((e) => e.key === args.key), ...args }
  if (name === 'cmd_config_entries') return { entries: config, machine_merged: false }
  if (name === 'cmd_device_view') return { available: false, peers: [] }
  if (name === 'cmd_restart_daemon') return { started: false, message: 'by hand' }
  return name.startsWith('cmd_') && !name.includes('enroll') && name !== 'cmd_status' ? {} : status()
}

const at = (id: string) => document.getElementById(id) as HTMLInputElement
const settled = () => new Promise((resolve) => setTimeout(resolve, 20))
async function show(view: string) {
  window.location.hash = '#/' + view
  document.dispatchEvent(new CustomEvent('roomler:view', { detail: view }))
  await settled()
}
async function submit(form: string) {
  at(form).dispatchEvent(new Event('submit', { cancelable: true }))
  await settled()
}
async function change(control: HTMLInputElement | HTMLSelectElement) {
  control.dispatchEvent(new Event('change'))
  await settled()
}

beforeAll(async () => {
  const page = new DOMParser().parseFromString(read('index.html'), 'text/html')
  page.querySelectorAll('script').forEach((script) => script.remove())
  document.body.innerHTML = page.body.innerHTML
  vi.spyOn(console, 'warn').mockImplementation(() => {})
  ;(window as unknown as Args).__TAURI__ = { core: { invoke } }
  window.eval(['app.js', 'settings.js', 'onboarding.js', 'welcome.js'].map(read).join('\n;\n'))
  document.dispatchEvent(new Event('DOMContentLoaded'))
  await settled()
})

beforeEach(async () => {
  known = false
  enrolled = true
  written = []
  await (window as unknown as { Roomler: { refreshStatus(): Promise<void> } }).Roomler.refreshStatus()
})

describe('Windows did not say which service this device has', () => {
  it('the settings page says so for a setting, shows what is in force, and saves at the next try', async () => {
    await show('settings')
    const setting = document.querySelector<HTMLElement>('.cfg-row[data-key="log_level"]')!
    const select = setting.querySelector('select')!
    select.value = 'debug'
    await change(select)
    expect(setting.textContent).toContain(SAID)
    // Were `debug` still chosen, choosing it again would change nothing and save nothing.
    expect(select.value).toBe('info')
    expect(written).toEqual([])

    known = true
    select.value = 'debug'
    await change(select)
    expect(setting.textContent).not.toContain(SAID)
    expect(select.value).toBe('debug')
    expect(written).toEqual([['cmd_config_set', { key: 'log_level', value: 'debug', group: 'General' }]])
  })

  /* Saves answered in `order`, by the place of the change they came from: the page then
   * shows the value of the last one that saved. */
  it.each([
    ['a refused one before the last', ['debug', 'info', 'debug'], [1, 0, 2], [0], 'debug'],
    ['a refused one at the end', ['debug', 'info', 'debug'], [1, 2, 0], [0], 'debug'],
    ['a saved one after a refused later one', ['debug', 'info'], [1, 0], [1], 'debug'],
    ['all refused', ['debug', 'info', 'debug'], [1, 0, 2], [0, 1, 2], 'info'],
  ])('quick changes of one setting end on the value in force: %s', async (_, values, order, refused, inForce) => {
    known = true
    await show('settings')
    const select = document.querySelector<HTMLSelectElement>('.cfg-row[data-key="log_level"] select')!
    // The page is the same one through all cases: each starts with `info` in force.
    select.value = 'info'
    await change(select)
    held = []
    for (const value of values) {
      select.value = value
      await change(select)
    }
    const saves = held
    held = null
    expect(saves).toHaveLength(values.length)
    for (const at of order) {
      saves[at]!(refused.includes(at) ? SAID : null)
      await settled()
    }
    expect(select.value).toBe(inForce)
  })

  it('the settings page says so for the name, and saves it at the next try', async () => {
    await show('settings')
    at('rename-input').value = 'new'
    await submit('rename-form')
    expect(at('settings-result').textContent).toBe('Rename failed: ' + SAID)
    expect(at('settings-result').hidden).toBe(false)
    expect(written).toEqual([])

    known = true
    await submit('rename-form')
    expect(at('settings-result').textContent).toContain('updated to “new”')
    expect(written).toEqual([['cmd_set_device_name', { name: 'new' }]])
  })

  it('the Welcome says so for the private network and for who may view, and a next try saves', async () => {
    await show('welcome')
    at('wl-btn-net-enable').disabled = false
    at('wl-btn-net-enable').click()
    await settled()
    expect(at('wl-net-result').textContent).toBe('Could not turn it on: ' + SAID)
    const trust = at('wl-consent-trust')
    trust.checked = false
    await change(trust)
    expect(at('wl-consent-result').textContent).toBe('Could not save: ' + SAID)
    expect(trust.checked).toBe(true)
    expect(written).toEqual([])

    known = true
    at('wl-btn-net-enable').click()
    await settled()
    expect(at('wl-net-result').textContent).not.toContain(SAID)
    trust.checked = false
    await change(trust)
    expect(at('wl-consent-result').textContent).toContain('Saved')
    expect(written.map(([, args]) => args.key)).toEqual(['overlay_enabled', 'auto_grant_session'])
  })

  it.each([
    [false, 'Enrollment failed: ', 'cmd_enroll'],
    [true, 'Re-enrollment failed: ', 'cmd_re_enroll'],
  ])('the enroll form says so and keeps the token for the next try (enrolled: %s)', async (is, says, command) => {
    enrolled = is
    await show('onboarding')
    await (window as unknown as { Roomler: { refreshStatus(): Promise<void> } }).Roomler.refreshStatus()
    at('server').value = 'https://example.test'
    at('device-name').value = 'a device'
    at('token').value = 'a token'
    await submit('enroll-form')
    expect(at('enroll-result').textContent).toBe(says + SAID)
    expect(at('token').value).toBe('a token')
    expect(at('btn-enroll').disabled).toBe(false)
    expect(written).toEqual([])

    known = true
    await submit('enroll-form')
    expect(written.map(([name, args]) => [name, args.token])).toEqual([[command, 'a token']])
    expect(at('enroll-result').className).toContain('banner-ok')
  })
})
