// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// #5275 — a browser refuses its WHOLE list of ICE servers over one address it
// does not like: `new RTCPeerConnection` and `setConfiguration` throw. The
// viewer leaves that address out and goes on, and where no peer can be made at
// all it says so and offers the next try. The real composable over a fake
// peer; WebKit's "26.5" test build refused every `?transport=` address so.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'
import { api } from '@/api/client'
import { useWsStore } from '@/stores/ws'
import { useRemoteControl } from '@/composables/useRemoteControl'
import { withUsableIceServers } from '@/utils/iceServers'

vi.mock('@/api/client', () => ({ api: { get: vi.fn() } }))

type Msg = Record<string, unknown>
const TENANT = 'a00000000000000000000001'
const AGENT = 'b00000000000000000000002'
const S1 = 'c00000000000000000000001'
const SECRET = 'not-for-a-log'
const turn = (...urls: string[]): RTCIceServer => ({ urls, username: 'u', credential: SECRET })
/** What the server names: each relay plain, over UDP, over TCP and over TLS. */
const SERVERS = [
  { urls: ['stun:relay.example:3478'] },
  turn('turn:relay.example:3478?transport=udp', 'turn:relay.example:3478?transport=tcp', 'turns:relay.example:5349?transport=tcp'),
  turn('turn:other.example:3478', 'turn:other.example:3478?transport=udp'),
]
const PLAIN = ['stun:relay.example:3478', 'turn:other.example:3478']

/** The browser: what it refuses, and every peer it made. */
const browser = { refuses: (_url: string): boolean => false, none: false }
const urlsOf = (cfg?: RTCConfiguration) => (cfg?.iceServers ?? []).flatMap((s) => s.urls)
function check(cfg?: RTCConfiguration) {
  if (browser.none) throw new Error('no peer today')
  if (urlsOf(cfg).some(browser.refuses)) throw new SyntaxError('Invalid TURN URL query string')
}
class FakePc {
  static all: FakePc[] = []
  connectionState = 'new'
  onicecandidate: unknown = null
  constructor(public config: RTCConfiguration) {
    check(config)
    FakePc.all.push(this)
  }
  createDataChannel(label: string) {
    return { label, readyState: 'connecting', send() {}, close() {}, addEventListener() {}, removeEventListener() {} }
  }
  addTransceiver() {
    return {}
  }
  getConfiguration() {
    return this.config
  }
  setConfiguration(config: RTCConfiguration) {
    check(config)
    this.config = config
  }
  async getStats() {
    return new Map()
  }
  async createOffer() {
    return { type: 'offer', sdp: 'v=0\r\n' }
  }
  async setLocalDescription() {}
  async setRemoteDescription() {}
  close() {
    this.connectionState = 'closed'
  }
  addEventListener() {}
  removeEventListener() {}
  getReceivers() {
    return []
  }
  getTransceivers() {
    return []
  }
  getSenders() {
    return []
  }
}

function viewer() {
  setActivePinia(createPinia())
  const ws = useWsStore()
  const sent: Msg[] = []
  const on = new Set<(m: Msg) => void>()
  ws.sendRaw = ((m: Msg) => void sent.push(m)) as typeof ws.sendRaw
  ws.onRcMessage = ((t: string, h: (m: Msg) => void) => {
    const own = (m: Msg) => {
      if (m.t === t) h(m)
    }
    on.add(own)
    return () => on.delete(own)
  }) as unknown as typeof ws.onRcMessage
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  const rc = useRemoteControl(ref(null), { userId: () => null })
  return {
    rc,
    /** As the page calls it: nobody waits for the answer or catches it. */
    dial: async () => {
      const threw: unknown[] = []
      void rc.connect(AGENT, 'VIEW | INPUT', false, TENANT).catch((e: unknown) => threw.push(e))
      await vi.advanceTimersByTimeAsync(0)
      return threw
    },
    requests: () => sent.filter((m) => m.t === 'rc:session.request').length,
    deliver: (m: Msg) => [...on].forEach((h) => h(m)),
  }
}

const live = () => FakePc.all.filter((pc) => pc.connectionState !== 'closed')
let warned: string[] = []
/** The records the page posted of its attempts. */
const records = () =>
  vi.mocked(globalThis.fetch).mock.calls.map(([, init]) => JSON.parse(String(init?.body)).lines[0].fields as Msg)

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  localStorage.clear()
  localStorage.setItem('roomler-rc-local-relay', '0')
  FakePc.all = []
  Object.assign(browser, { refuses: () => false, none: false })
  vi.mocked(api.get).mockImplementation(async () => ({ ice_servers: SERVERS }))
  vi.stubGlobal('RTCPeerConnection', FakePc)
  vi.stubGlobal('fetch', vi.fn(async () => ({})))
  vi.spyOn(console, 'info').mockImplementation(() => {})
  warned = []
  vi.spyOn(console, 'warn').mockImplementation((...a: unknown[]) => void warned.push(a.map(String).join(' ')))
})
afterEach(() => {
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  localStorage.clear()
})

describe('#5275 — an ICE server the browser refuses', () => {
  it('is left out, and the session goes on with the others', async () => {
    browser.refuses = (url) => url.includes('?transport=')
    const v = viewer()
    expect(await v.dial()).toEqual([])
    expect(v.requests()).toBe(1)
    expect(live().map((pc) => urlsOf(pc.config))).toEqual([PLAIN])
    // Its credentials stayed with the address that was kept.
    expect(live()[0].config).toMatchObject({ bundlePolicy: 'max-bundle', iceServers: [{}, { username: 'u', credential: SECRET }] })
  })

  it('is named by its form in the console and in the record, never by its host or its credentials', async () => {
    browser.refuses = (url) => url.includes('?transport=')
    const v = viewer()
    await v.dial()
    v.rc.disconnect()
    const forms = 'turn?transport=udp,turn?transport=tcp,turns?transport=tcp'
    expect(warned.filter((w) => w.includes(forms))).toHaveLength(1)
    expect(records()).toMatchObject([{ outcome: 'closed', ice_refused: forms }])
    expect(warned.join() + JSON.stringify(records())).not.toMatch(/example|not-for-a-log/)
  })

  it('does not take the others with it where the server hands a relay over', async () => {
    const v = viewer()
    await v.dial()
    browser.refuses = (url) => url.endsWith('=tcp')
    v.deliver({
      t: 'rc:session.created',
      session_id: S1,
      agent_id: AGENT,
      local_relay: { overlay_ip: '100.64.0.7', turn_port: 3479, username: 'u', credential: SECRET },
    })
    const urls = urlsOf(live()[0].config)
    expect(urls[0]).toBe('turn:127.0.0.1:3479')
    expect(urls.slice(1)).toEqual(['stun:relay.example:3478', 'turn:relay.example:3478?transport=udp', 'turn:other.example:3478', 'turn:other.example:3478?transport=udp'])
  })

  it('the record keeps what was left out at the start when a relay handed over adds to it', async () => {
    browser.refuses = (url) => url.startsWith('turns:')
    const v = viewer()
    await v.dial()
    browser.refuses = (url) => url.startsWith('turns:') || url.endsWith('=tcp')
    v.deliver({
      t: 'rc:session.created',
      session_id: S1,
      agent_id: AGENT,
      local_relay: { overlay_ip: '100.64.0.7', turn_port: 3479, username: 'u', credential: SECRET },
    })
    v.rc.disconnect()
    expect(records()).toMatchObject([{ ice_refused: 'turns?transport=tcp,turn?transport=tcp' }])
  })

  it('and the next attempt starts its record anew', async () => {
    browser.refuses = (url) => url.startsWith('turns:')
    const v = viewer()
    await v.dial()
    v.rc.disconnect()
    browser.refuses = () => false
    await v.dial()
    v.rc.disconnect()
    expect(records().map((f) => f.ice_refused)).toEqual(['turns?transport=tcp', undefined])
  })

  it('a list that is refused for another reason than its addresses is not tried without them', () => {
    const use = vi.fn(() => {
      throw new Error('not about an address')
    })
    const refused = vi.fn()
    expect(() => withUsableIceServers(SERVERS, use, refused)).toThrow('not about an address')
    expect([use.mock.calls.length, refused.mock.calls.length]).toEqual([1, 0])
  })

  it('costs a browser that takes them all no peer more', async () => {
    const v = viewer()
    await v.dial()
    expect(FakePc.all.map((pc) => urlsOf(pc.config))).toEqual([SERVERS.flatMap((s) => s.urls)])
    expect(warned.filter((w) => w.includes('refuse'))).toEqual([])
  })
})

describe('#5275 — no connection can be made at all', () => {
  it('ends in words the person reads, not in "Requesting session"', async () => {
    browser.none = true
    const v = viewer()
    expect(await v.dial()).toEqual([])
    expect(v.rc.phase.value).toBe('error')
    expect(v.rc.error.value).toMatch(/^This browser could not/)
    expect(records()).toMatchObject([{ outcome: 'closed', error_code: 'connect_failed' }])
  })

  it('and the next try starts a session', async () => {
    browser.none = true
    const v = viewer()
    await v.dial()
    browser.none = false
    await v.dial()
    expect([v.rc.phase.value, v.rc.error.value, v.requests()]).toEqual(['requesting', null, 1])
  })

  it('a redial goes on by itself, as after any other failure', async () => {
    const v = viewer()
    await v.dial()
    browser.none = true
    // Nobody answers the request, so the page redials.
    await vi.advanceTimersByTimeAsync(8_000)
    expect([v.rc.phase.value, v.rc.error.value]).toEqual(['reconnecting', null])
    browser.none = false
    await vi.advanceTimersByTimeAsync(30_000)
    expect(v.requests()).toBeGreaterThan(1)
  })
})
