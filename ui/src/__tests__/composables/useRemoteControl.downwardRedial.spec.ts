// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5041 × #5043 (`rc.connect` v4) — a socket that delivers nothing to the page,
// as the viewer's record sees it.
//
// #5041's rule is the WS store's: a ping someone waits on must be followed by a
// frame within one period, or the page ends the socket and dials again
// (`wsDownwardLiveness.spec.ts`). The viewer asks for that check when its 4 s
// request bound fires (`useRemoteControl.unansweredRequest.spec.ts`). #5043's
// record says why an attempt that never painted ended (`recreate`) and how the
// media watchdog classed its stall (`stall`). The two meet on the attempts the
// dead socket costs: each is ended by its own signalling bound, and none ever
// reached the media watchdog, so no record may carry a stall class, and the
// store's redial is no record of its own. Its why is the store's own line,
// `[WS] no frame from the server …`, which tells a dead socket apart from an
// agent that never answered (#5041's field tell).
//
// #5049 — the same viewer on a socket that opened and never brought the
// server's `connected` frame down. The page pings only once it has that frame,
// so the store holds the socket to the frame itself: one period from the open,
// then the same end and jittered redial as #5041's. The viewer's request
// bound asks nothing of a socket that is not connected (`checkDownward`), so
// the store's own deadline is the only one that runs, and the viewer's request
// rides the next socket.
//
// #5052 — the same viewer on a dial whose upgrade is never answered: the socket
// stays `CONNECTING`. The pre-flight waits its 5 s for a connected socket and
// sends into the dial, which drops the request; the ladder then finds no
// connected socket and waits for one (`ws_down`). The store ends the dial one
// period after it went out and dials again, so that wait ends on the next
// socket.
//
// The socket is a fake WebSocket under the real WS store, the peer a fake
// `RTCPeerConnection`; everything between them is the store and the composable
// as they ship.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({
  api: { get: vi.fn(async () => ({ ice_servers: [] })), post: vi.fn(), put: vi.fn(), delete: vi.fn() },
}))
vi.mock('@/plugins/router', () => ({ default: { push: vi.fn() } }))
vi.mock('@/composables/usePush', () => ({
  subscribePush: vi.fn(() => Promise.resolve()),
  unsubscribePush: vi.fn(() => Promise.resolve()),
}))
vi.mock('@/stores/conference', () => ({
  useConferenceStore: vi.fn(() => ({ isInCall: false, roomId: null, leaveRoom: vi.fn() })),
}))

/** Every socket the store made, oldest first. */
const dials: FakeSocket[] = []

/** A browser WebSocket whose upward leg works and whose downward leg delivers
 *  only what the test says. */
class FakeSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3

  readyState = FakeSocket.CONNECTING
  onopen: ((ev: Event) => void) | null = null
  onmessage: ((ev: { data: string }) => void) | null = null
  onclose: ((ev: { code: number; reason: string; wasClean: boolean }) => void) | null = null
  onerror: ((ev: Event) => void) | null = null
  readonly sent: string[] = []
  closedByPage = false

  constructor(readonly url: string) {
    dials.push(this)
  }

  send(data: string) {
    this.sent.push(data)
  }

  close() {
    this.closedByPage = true
    if (this.readyState < FakeSocket.CLOSING) this.readyState = FakeSocket.CLOSING
  }

  opens() {
    this.readyState = FakeSocket.OPEN
    this.onopen?.(new Event('open'))
  }

  says(frame: unknown) {
    if (this.readyState !== FakeSocket.OPEN) return
    this.onmessage?.({ data: JSON.stringify(frame) })
  }
}

vi.stubGlobal('WebSocket', FakeSocket)

import { useRemoteControl } from '@/composables/useRemoteControl'
import { useWsStore, WS_DOWNWARD_ASKED_DEADLINE_MS, WS_DOWNWARD_DEADLINE_MS } from '@/stores/ws'

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES'

class FakeChannel {
  readyState: 'connecting' | 'open' | 'closed' = 'connecting'
  binaryType = 'blob'
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onmessage: ((ev: { data: unknown }) => void) | null = null
  constructor(readonly label: string) {}
  send() {}
  close() {
    if (this.readyState === 'closed') return
    this.readyState = 'closed'
    this.onclose?.()
  }
  addEventListener() {}
  removeEventListener() {}
}

class FakePc {
  connectionState = 'new'
  onconnectionstatechange: (() => void) | null = null
  ontrack: unknown = null
  onicecandidate: unknown = null
  constructor(public config: unknown) {}
  createDataChannel(label: string) {
    return new FakeChannel(label)
  }
  addTransceiver() {
    return {}
  }
  getConfiguration() {
    return this.config
  }
  setConfiguration(c: unknown) {
    this.config = c
  }
  async getStats() {
    return new Map()
  }
  async createOffer() {
    return { type: 'offer', sdp: 'v=0\r\n' }
  }
  async setLocalDescription() {}
  async setRemoteDescription() {}
  async addIceCandidate() {}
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

type Msg = Record<string, any>

function memoryStorage() {
  const items = new Map<string, string>()
  return {
    get length() {
      return items.size
    },
    key: (i: number) => [...items.keys()][i] ?? null,
    getItem: (k: string) => items.get(k) ?? null,
    setItem: (k: string, v: string) => {
      items.set(k, String(v))
    },
    removeItem: (k: string) => {
      items.delete(k)
    },
    clear: () => items.clear(),
  }
}

function connectedFrame(connectionId: string) {
  return { type: 'connected', user_id: '65aaaaaaaaaaaaaaaaaaaaaa', connection_id: connectionId }
}

function last(): FakeSocket {
  const s = dials[dials.length - 1]
  if (!s) throw new Error('no dial was made')
  return s
}

/** The remote-control requests that went up a socket. */
function requests(s: FakeSocket): Msg[] {
  return s.sent.map((m) => JSON.parse(m) as Msg).filter((m) => m.t === 'rc:session.request')
}

/** The page's own pings that went up a socket. */
function pings(s: FakeSocket): number {
  return s.sent.filter((m) => (JSON.parse(m) as Msg).type === 'ping').length
}

/** The store's warnings that begin with `prefix`. */
function warned(warn: { mock: { calls: unknown[][] } }, prefix: string): string[] {
  return warn.mock.calls.map((c) => String(c[0])).filter((line) => line.startsWith(prefix))
}

/** Every `rc.connect` record the page posted, oldest first. */
function records(): Msg[] {
  return (globalThis.fetch as unknown as { mock: { calls: unknown[][] } }).mock.calls
    .filter((c) => c[0] === '/api/log/browser')
    .map((c) => JSON.parse(String((c[1] as RequestInit).body)).lines[0].fields as Msg)
}

async function flush(ms = 0) {
  await vi.advanceTimersByTimeAsync(ms)
}

/** The real WS store, connected on its first socket, and a viewer on it. */
function rig() {
  setActivePinia(createPinia())
  const ws = useWsStore()
  ws.connect()
  const s1 = last()
  s1.opens()
  s1.says(connectedFrame('c-1'))
  // The org the viewer asks for is the one this socket dialed: no org switch.
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.forceRedial = vi.fn()
  const rc = useRemoteControl(ref(null), { userId: () => null })
  return { ws, rc, s1 }
}

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  dials.length = 0
  vi.stubGlobal('localStorage', memoryStorage())
  vi.stubGlobal('sessionStorage', memoryStorage())
  vi.stubGlobal('location', { protocol: 'http:', host: 'localhost:5000', pathname: '/' })
  // No loopback probe: the page would fetch 127.0.0.1 for a relay.
  localStorage.setItem('roomler-rc-local-relay', '0')
  ;(globalThis as unknown as { RTCPeerConnection: unknown }).RTCPeerConnection = FakePc
  globalThis.fetch = vi.fn(async () => ({})) as unknown as typeof fetch
  // The redial lands in the middle of its jitter.
  vi.spyOn(Math, 'random').mockImplementation(() => 0.5)
})

afterEach(() => {
  useWsStore().disconnect()
  vi.restoreAllMocks()
  vi.useRealTimers()
})

describe('#5041 × #5043 — a socket that delivers nothing, in the viewer\'s record', () => {
  it('each attempt it costs says its signalling bound and no stall class; the redial says its own why and the next request rides the new socket', async () => {
    const warn = vi.spyOn(console, 'warn')
    const { ws, rc, s1 } = rig()
    await rc.connect(AGENT, PERMS, false, TENANT)
    expect(requests(s1)).toHaveLength(1)

    // The socket takes every request up and brings nothing down. The first
    // request bound asks the store, whose question is due one period later:
    // the socket ends well before the periodic ping's own deadline would end it.
    const askedBy = 2 * WS_DOWNWARD_ASKED_DEADLINE_MS
    expect(askedBy).toBeLessThan(WS_DOWNWARD_DEADLINE_MS + WS_DOWNWARD_ASKED_DEADLINE_MS)
    for (let t = 0; t < askedBy && dials.length < 2; t += 1_000) await flush(1_000)
    expect(s1.closedByPage).toBe(true)
    expect(dials).toHaveLength(2)
    const deadLine = warn.mock.calls.filter((c) => String(c[0]).startsWith('[WS] no frame from the server within 30 s'))
    expect(deadLine).toHaveLength(1)
    const fromDeadSocket = requests(s1).length
    expect(fromDeadSocket).toBeGreaterThanOrEqual(2)

    // The new socket opens and the server's `connected` frame comes down it.
    const s2 = last()
    s2.opens()
    s2.says(connectedFrame('c-2'))
    expect(ws.status).toBe('connected')
    for (let t = 0; t < 20_000 && requests(s2).length === 0; t += 250) await flush(250)
    expect(requests(s2)).toHaveLength(1)
    expect(requests(s1)).toHaveLength(fromDeadSocket)

    // Every attempt the dead socket cost has its record, and each says the
    // bound that ended it: none reached the media watchdog, so none carries a
    // stall class, and the redial wrote no record of its own (`ws_down`).
    const rs = records()
    expect(rs).toHaveLength(fromDeadSocket)
    for (const f of rs) {
      expect(f).toMatchObject({ outcome: 'abandoned', recreate: 'signalling_bound' })
      expect(f).not.toHaveProperty('stall')
    }
  })

  it('a socket that ends while an attempt is in flight, and a new socket that opens late: the ladder\'s wait for the socket and the drop write no record', async () => {
    const warn = vi.spyOn(console, 'warn')
    const { ws, rc, s1 } = rig()
    // The periodic ping goes out 30 s after the socket opened, due 60 s later
    // (ws T90). Start the viewer at ws T61: its first ask (rc T4 = ws T65)
    // finds that question due first and sends nothing, so the socket ends at
    // ws T90 = rc T29, inside an attempt's 4 s request window.
    await flush(61_000)
    await rc.connect(AGENT, PERMS, false, TENANT)
    for (let t = 0; t < 60_000 && dials.length < 2; t += 250) await flush(250)
    expect(s1.closedByPage).toBe(true)
    expect(dials).toHaveLength(2)
    expect(warned(warn, '[WS] no frame from the server within 60 s')).toHaveLength(1)
    const fromDeadSocket = requests(s1).length

    // The new socket stays CONNECTING past the ladder's next fire, which finds
    // no socket to ask on and waits for one (`ws_down`).
    await flush(15_000)
    expect(dials).toHaveLength(2)
    const s2 = last()
    s2.opens()
    s2.says(connectedFrame('c-2'))
    expect(ws.status).toBe('connected')
    for (let t = 0; t < 20_000 && requests(s2).length === 0; t += 250) await flush(250)
    expect(requests(s2)).toHaveLength(1)

    // The attempt in flight when the socket ended is recorded at its own
    // bound, as the others are; neither the drop nor the wait for a socket
    // adds a record.
    const rs = records()
    expect(rs).toHaveLength(fromDeadSocket)
    for (const f of rs) {
      expect(f).toMatchObject({ outcome: 'abandoned', recreate: 'signalling_bound' })
      expect(f).not.toHaveProperty('stall')
    }
  })
})

describe('#5049 — a socket that opens and never brings its `connected` frame, under a viewer', () => {
  /** One period from the open, and the redial's 2 s jitter at its middle. */
  const CONNECT = 30_000
  const HALF_JITTER = 1_000

  it('the store dials again one period after the open, the viewer asks the store nothing more, and its request rides the next socket', async () => {
    const warn = vi.spyOn(console, 'warn')
    setActivePinia(createPinia())
    const ws = useWsStore()
    ws.connect()
    const s1 = last()
    s1.opens()
    const openedAt = Date.now()
    ws.setTenantAffinity = vi.fn()
    ws.getDialedTid = () => TENANT
    ws.forceRedial = vi.fn()
    const rc = useRemoteControl(ref(null), { userId: () => null })
    // The pre-flight waits for a `connected` socket, then sends into the open
    // one anyway; the ladder takes it from there.
    const started = rc.connect(AGENT, PERMS, false, TENANT)
    for (let t = 0; t < 2 * WS_DOWNWARD_ASKED_DEADLINE_MS && dials.length < 2; t += 250) await flush(250)
    const redialAt = Date.now()
    await started
    expect(s1.closedByPage).toBe(true)
    expect(dials).toHaveLength(2)
    expect(redialAt - openedAt).toBeLessThanOrEqual(CONNECT + HALF_JITTER + 250)

    // The store's own words, and only its: the request bound's ask found no
    // connected socket to ping, so no ping went up and none was held.
    expect(warned(warn, '[WS] no `connected` frame from the server within 30 s')).toHaveLength(1)
    expect(warned(warn, '[WS] no frame from the server within')).toHaveLength(0)
    expect(pings(s1)).toBe(0)

    // The next socket brings its frame, and the viewer's request rides it.
    const s2 = last()
    s2.opens()
    s2.says(connectedFrame('c-2'))
    expect(ws.status).toBe('connected')
    for (let t = 0; t < 20_000 && requests(s2).length === 0; t += 250) await flush(250)
    expect(requests(s2)).toHaveLength(1)
  })
})

describe('#5052 — a dial whose upgrade is never answered, under a viewer', () => {
  /** One period from the dial, and the redial's 2 s jitter at its middle. */
  const DIAL = 30_000
  const HALF_JITTER = 1_000

  it('the pre-flight and the ladder\'s wait for a socket end on the next socket: the store dials again one period after the dial, and the request rides it', async () => {
    const warn = vi.spyOn(console, 'warn')
    setActivePinia(createPinia())
    const ws = useWsStore()
    ws.connect()
    const dialedAt = Date.now()
    const s1 = last()
    ws.setTenantAffinity = vi.fn()
    ws.getDialedTid = () => TENANT
    ws.forceRedial = vi.fn()
    const rc = useRemoteControl(ref(null), { userId: () => null })
    // The pre-flight waits its 5 s for a connected socket, then sends into the
    // dial, which drops the request; the ladder waits for a socket (`ws_down`).
    const started = rc.connect(AGENT, PERMS, false, TENANT)
    for (let t = 0; t < 2 * WS_DOWNWARD_ASKED_DEADLINE_MS && dials.length < 2; t += 250) await flush(250)
    const redialAt = Date.now()
    await started
    expect(s1.closedByPage).toBe(true)
    expect(dials).toHaveLength(2)
    expect(redialAt - dialedAt).toBeLessThanOrEqual(DIAL + HALF_JITTER + 250)
    // Nothing went up the dial, and the store's words are its own: no ask
    // pinged, and the socket never opened to wait for its frame.
    expect(s1.sent).toEqual([])
    expect(warned(warn, '[WS] the dial was not answered within 30 s')).toHaveLength(1)
    expect(warned(warn, '[WS] no `connected` frame from the server within')).toHaveLength(0)
    expect(warned(warn, '[WS] no frame from the server within')).toHaveLength(0)

    // The next socket opens and brings its frame, and the viewer's request rides it.
    const s2 = last()
    s2.opens()
    s2.says(connectedFrame('c-2'))
    expect(ws.status).toBe('connected')
    for (let t = 0; t < 20_000 && requests(s2).length === 0; t += 250) await flush(250)
    expect(requests(s2)).toHaveLength(1)
  })
})
