// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * #3765 — the Devices view after the device service was away: the list and
 * the graph ask again as soon as the service answers, and once more when it
 * has its server again. Before, a card whose one try fell inside a restart
 * kept its stale-data line until its own timer, for a minute and longer,
 * beside a sidebar that read Connected.
 *
 * Driven by the REAL `app.js` (its 2 s device view, its sidebar) and the REAL
 * Devices scripts and section, in jsdom with a clock of its own, against a
 * device service that is up or down, connected or not.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const FRONT = join(HERE, '..', '..', '..', '..', 'agents', 'roomler-desktop', 'src', 'front')
const read = (name: string) => readFileSync(join(FRONT, name), 'utf8')
const HTML = read('index.html')
const SCRIPTS = ['app.js', 'mesh-util.js', 'grid.js', 'mesh.js', 'devices.js'].map(read)

// app.js polls the device view this often; devices.js the list and the graph.
const DEVICE_VIEW_MS = 2_000
const LIST_MS = 30_000

type Win = Record<string, unknown>

// app.js and devices.js listen on the document and the window: what a test
// adds goes with it, or an earlier page would answer the next one's events.
const added: Array<[EventTarget, string, EventListenerOrEventListenerObject]> = []
const originals: Array<[EventTarget, EventTarget['addEventListener']]> = []
function trackListeners(target: EventTarget) {
  const orig = target.addEventListener
  originals.push([target, orig])
  target.addEventListener = function (
    this: EventTarget,
    type: string,
    listener: EventListenerOrEventListenerObject | null,
    options?: boolean | AddEventListenerOptions,
  ) {
    if (listener) added.push([target, type, listener])
    return orig.call(this, type, listener, options)
  } as EventTarget['addEventListener']
}

/** The device service, as the page sees it. */
const service = {
  up: true,
  connected: true,
  /** The next list asks that find every instance of its pipe taken. */
  busy: 0,
  /** Up, and it never answers an ask; or its server refuses this device. */
  hangs: false,
  refuses: false,
  /** How often the list, and the graph, were asked for. */
  list: 0,
  graph: 0,
}

const failure = (code: string, message: string) => JSON.stringify({ code, message })

async function invoke(name: string): Promise<unknown> {
  if (name === 'cmd_launch_intent') return { view: null }
  if (name === 'cmd_status') return { agent_version: '0.4.0', enrolled: true }
  if (name === 'cmd_device_view') {
    if (!service.up) return { available: false, reason: 'daemon_unreachable' }
    const orgs = [{ label: 'primary', primary: true, enabled: true, connected: service.connected }]
    return { available: true, status: { connected: service.connected, orgs }, peers: [] }
  }
  if (name === 'cmd_devices' || name === 'cmd_mesh') {
    service[name === 'cmd_mesh' ? 'graph' : 'list'] += 1
    if (!service.up) throw failure('daemon_unreachable', 'device service not running')
    if (name === 'cmd_devices' && service.busy > 0) {
      service.busy -= 1
      throw failure('daemon_error', 'connect: All pipe instances are busy. (os error 231)')
    }
    if (service.hangs) return new Promise(() => {})
    if (service.refuses) throw failure('forbidden', 'this device may not list devices')
    if (!service.connected) throw failure('server_unreachable', 'the server did not answer')
    return name === 'cmd_mesh'
      ? { nodes: [], edges: [] }
      : { items: [], total: 0, total_pages: 1, page: 1, per_page: 25 }
  }
  throw new Error('not mocked: ' + name)
}

const $ = (id: string) => document.getElementById(id) as HTMLElement
const pass = (ms: number) => vi.advanceTimersByTimeAsync(ms)
const stale = () => ($('dv-grid-error').hidden ? '' : $('dv-grid-error').textContent)

/** The Devices page, open, with a good list on it. */
async function open() {
  const parsed = new DOMParser().parseFromString(HTML, 'text/html')
  document.body.innerHTML = '<span id="conn-dot"></span><span id="conn-label"></span>'
  document.body.appendChild(document.importNode(parsed.getElementById('view-devices')!, true))
  window.location.hash = '#/devices'
  ;(window as unknown as Win).__TAURI__ = { core: { invoke } }
  for (const script of SCRIPTS) window.eval(script)
  document.dispatchEvent(new Event('DOMContentLoaded'))
  await pass(0)
  expect($('conn-label').textContent).toBe('Connected')
  expect(service.list).toBeGreaterThan(0)
  expect(stale()).toBe('')
}

/** The list's one try falls inside a restart of the service. */
async function askedDuringTheRestart() {
  await pass(LIST_MS - 1_000)
  const before = service.list
  service.up = false
  await pass(DEVICE_VIEW_MS)
  expect(service.list).toBe(before + 1)
  expect($('conn-label').textContent).toBe('Service offline')
  expect($('devices-unavailable').hidden).toBe(false)
}

beforeEach(() => {
  vi.useFakeTimers()
  Object.assign(service, { up: true, connected: true, busy: 0, hangs: false, refuses: false, list: 0, graph: 0 })
  trackListeners(window)
  trackListeners(document)
})

afterEach(() => {
  vi.clearAllTimers()
  vi.useRealTimers()
  for (const [target, type, listener] of added.splice(0)) target.removeEventListener(type, listener)
  for (const [target, orig] of originals.splice(0)) target.addEventListener = orig
  document.body.innerHTML = ''
  window.location.hash = ''
})

describe('companion Devices view: the device service is back (#3765)', () => {
  it('asks for the list and the graph as soon as the service answers', async () => {
    await open()
    await askedDuringTheRestart()
    const graph = service.graph
    service.up = true
    await pass(DEVICE_VIEW_MS)
    expect($('conn-label').textContent).toBe('Connected')
    expect(stale()).toBe('')
    expect(service.graph).toBe(graph + 1)
  })

  it('asks again once the service has its server, and not each time it says it has none', async () => {
    await open()
    await askedDuringTheRestart()
    Object.assign(service, { up: true, connected: false })
    const before = service.list
    await pass(DEVICE_VIEW_MS * 5)
    expect($('conn-label').textContent).toBe('Server unreachable')
    expect(stale()).toContain('the server did not answer')
    expect(service.list - before).toBe(2)
    service.connected = true
    await pass(DEVICE_VIEW_MS)
    expect($('conn-label').textContent).toBe('Connected')
    expect(stale()).toBe('')
  })

  it('asks once more after a try the restarted service was too busy for', async () => {
    await open()
    await askedDuringTheRestart()
    Object.assign(service, { up: true, busy: 1 })
    await pass(DEVICE_VIEW_MS * 2)
    expect(stale()).toBe('')
  })

  it('does not ask a second time after a refusal, which no restart gives', async () => {
    await open()
    await askedDuringTheRestart()
    Object.assign(service, { up: true, refuses: true })
    const { list, graph } = service
    await pass(DEVICE_VIEW_MS * 5)
    expect(stale()).toContain('this device may not list devices')
    expect([service.list - list, service.graph - graph]).toEqual([1, 1])
  })

  it('does not ask again while an ask is still out', async () => {
    await open()
    await askedDuringTheRestart()
    Object.assign(service, { up: true, connected: false, hangs: true })
    const { list, graph } = service
    await pass(DEVICE_VIEW_MS * 2)
    service.connected = true
    await pass(DEVICE_VIEW_MS * 3)
    expect([service.list - list, service.graph - graph]).toEqual([1, 1])
  })

  it('leaves the timer alone while nothing went away', async () => {
    await open()
    const before = service.list
    await pass(LIST_MS - DEVICE_VIEW_MS)
    expect(service.list).toBe(before)
    await pass(DEVICE_VIEW_MS * 2)
    expect(service.list).toBe(before + 1)
  })
})
