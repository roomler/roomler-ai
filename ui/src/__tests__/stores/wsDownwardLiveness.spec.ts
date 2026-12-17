// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * #5041 — the page holds its signalling socket's DOWNWARD leg to a deadline.
 *
 * The server ends a browser socket that has sent it no frame for 90 s
 * (`USER_SOCKET_SILENT_PERIODS`, `crates/core/src/ws/writer.rs`), and the page
 * sends its own `ping` every 30 s, so the server always hears the page. Until
 * #5041 nothing held the other direction: a socket that carried the page's
 * frames up and delivered none down stayed open for as long as the page
 * pinged. On 2026-12-14 a phone sent 18 remote-control requests up one such
 * socket in three minutes; the server made each session and answered into it,
 * and no answer arrived.
 *
 * The rule: every `ping` the page sends while it is in view must be followed by
 * a frame from the server (the `pong`, or anything else): within two ping
 * periods for the page's own periodic ping, within one for a ping someone waits
 * on. If none comes, the page ends the socket and dials again after a random
 * wait of up to 2 s, and the next `connected` frame is a reconnect for the
 * shell (`ws:reconnected`). A hidden page is never judged: a backgrounded phone
 * throttles its timers. Coming back into view it asks at once, as a feature
 * that waited on the server in vain can (`checkDownward`).
 *
 * #5049 — the window before the first ping. The page pings only once it has
 * the server's `connected` frame, every accepted socket's first, so a socket
 * that opened and never brought that frame down had no deadline at all: the
 * page stayed `connecting` on it for as long as the TCP connection lived. The
 * rule: from the socket's open, the `connected` frame must come within one
 * period, or the page ends the socket and dials again, with the same jitter,
 * the same switch and the same hidden-page rule as #5041's. Each socket in a
 * row that misses its frame doubles the next one's wait, up to four periods,
 * and any `connected` frame sets it back to one: a server that holds the frame
 * a little past one period (a database with no primary holds it for the
 * driver's 30 s server selection) connects the page on its second dial.
 *
 * #5052 — the window before the open. A dial whose upgrade is never answered
 * stays `CONNECTING`: no `onopen`, no `onclose`, and the WebSocket API gives the
 * page no timeout of its own (Chromium fails the handshake after 240 s, and the
 * pod's nginx waits a day for the upgrade's answer). The rule: from the dial,
 * the socket must open within the same wait #5049 gives its frame, or the page
 * ends it with its handlers off and dials again, with the same jitter, switch
 * and hidden-page rule. A dial that missed its open counts as a socket that
 * missed its frame (one count, the same steps), the open hands the socket over
 * to #5049's wait, and the two never run at once.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { setActivePinia, createPinia } from 'pinia'

vi.mock('@/plugins/router', () => ({
  default: { push: vi.fn() },
}))

vi.mock('@/composables/usePush', () => ({
  subscribePush: vi.fn(() => Promise.resolve()),
  unsubscribePush: vi.fn(() => Promise.resolve()),
}))

vi.mock('@/api/client', () => ({
  api: { get: vi.fn(), post: vi.fn(), put: vi.fn(), delete: vi.fn() },
}))

vi.mock('@/stores/conference', () => ({
  useConferenceStore: vi.fn(() => ({ isInCall: false, roomId: null, leaveRoom: vi.fn() })),
}))

/** Every socket the store made, oldest first. */
const dials: FakeSocket[] = []

/** #5061 — how long a browser takes to fire the close event after `close()`. */
const CLOSE_TAKES_MS = 50

/**
 * A browser WebSocket as the store sees it, driven by the test the way the
 * server drives a real one. `send` always takes the frame (the upward leg
 * works); a frame reaches the page only when the test says so (`says`). A
 * `close()` from the page fires the close event {@link CLOSE_TAKES_MS} later,
 * as a browser's does (#5061).
 */
class FakeSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3

  readonly url: string
  readyState = FakeSocket.CONNECTING
  onopen: ((ev: Event) => void) | null = null
  onmessage: ((ev: { data: string }) => void) | null = null
  onclose: ((ev: { code: number; reason: string; wasClean: boolean }) => void) | null = null
  onerror: ((ev: Event) => void) | null = null
  readonly sent: string[] = []
  closedByPage = false
  /** #5052 — when the page dialed it (the fake clock). */
  readonly at = Date.now()
  /** #5052 — how many of its four handlers the store still had on it when it
   *  closed it: 0 for a close with its handlers off first. */
  handlersAtClose: number | null = null

  constructor(url: string) {
    this.url = url
    dials.push(this)
  }

  send(data: string) {
    this.sent.push(data)
  }

  close() {
    this.closedByPage = true
    this.handlersAtClose ??= [this.onopen, this.onmessage, this.onclose, this.onerror].filter((h) => h !== null).length
    if (this.readyState >= FakeSocket.CLOSING) return
    const dialing = this.readyState === FakeSocket.CONNECTING
    this.readyState = FakeSocket.CLOSING
    // #5061 — as a browser does: the close event comes later, as a task of its
    // own, to whatever handlers the socket still has by then. A dial the page
    // closes fails (an error, then 1006); an open socket's close comes back
    // after the closing handshake (1005: the page gave no code).
    setTimeout(() => {
      if (this.readyState === FakeSocket.CLOSED) return
      if (dialing) this.onerror?.(new Event('error'))
      this.ends(dialing ? 1006 : 1005)
    }, CLOSE_TAKES_MS)
  }

  opens() {
    this.readyState = FakeSocket.OPEN
    this.onopen?.(new Event('open'))
  }

  /** The server writes a text frame, and it reaches the page. */
  says(frame: unknown) {
    if (this.readyState !== FakeSocket.OPEN) return
    this.onmessage?.({ data: JSON.stringify(frame) })
  }

  ends(code: number, reason = '') {
    this.readyState = FakeSocket.CLOSED
    this.onclose?.({ code, reason, wasClean: code !== 1006 })
  }
}

vi.stubGlobal('WebSocket', FakeSocket)

import {
  connectedDeadlineMs,
  useWsStore,
  WS_CONNECTED_DEADLINE_MAX_MS,
  WS_CONNECTED_DEADLINE_MS,
  WS_DOWNWARD_ASKED_DEADLINE_MS,
  WS_DOWNWARD_DEADLINE_MS,
  WS_DOWNWARD_REDIAL_JITTER_MS,
  WS_PING_EVERY_MS,
} from '@/stores/ws'

/** The numbers this spec holds the store to. */
const PERIOD = 30_000
/** The periodic ping's deadline: two periods. */
const STEADY = 2 * PERIOD
/** A ping someone waits on: one period. */
const ASKED = PERIOD
/** #5049 — an open socket's `connected` frame: one period from the open. */
const CONNECT = PERIOD
/** #5049 — the longest wait for it, after sockets in a row that missed theirs. */
const CONNECT_MAX = 4 * PERIOD
/** The Mongo driver's default server selection: the server's bound on its row ahead of the frame. */
const SELECTION = 30_000
/** The redial's random wait, at most. */
const JITTER = 2_000
/** Where the redial lands inside the jitter in these cells, unless one says otherwise. */
let draw = 0.5

function connectedFrame(connectionId: string) {
  return { type: 'connected', user_id: '65aaaaaaaaaaaaaaaaaaaaaa', connection_id: connectionId }
}

function last(): FakeSocket {
  const s = dials[dials.length - 1]
  if (!s) throw new Error('no dial was made')
  return s
}

function pings(s: FakeSocket): number {
  return s.sent.filter((m) => (JSON.parse(m) as { type?: string }).type === 'ping').length
}

let visibility: DocumentVisibilityState = 'visible'

/** The page is shown or hidden, and the document says so. */
function showPage(state: DocumentVisibilityState) {
  visibility = state
  document.dispatchEvent(new Event('visibilitychange'))
}

let reconnected = 0
const onReconnected = () => {
  reconnected += 1
}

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

let local = memoryStorage()

/** A store whose first socket is open and has had its `connected` frame. */
function connectedStore() {
  const ws = useWsStore()
  ws.connect()
  const s = last()
  s.opens()
  s.says(connectedFrame('c-1'))
  return { ws, s }
}

beforeEach(() => {
  setActivePinia(createPinia())
  vi.useFakeTimers()
  dials.length = 0
  reconnected = 0
  visibility = 'visible'
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => visibility })
  local = memoryStorage()
  vi.stubGlobal('localStorage', local)
  vi.stubGlobal('sessionStorage', memoryStorage())
  vi.stubGlobal('location', { protocol: 'http:', host: 'localhost:5000', pathname: '/' })
  window.addEventListener('ws:reconnected', onReconnected)
  draw = 0.5
  vi.spyOn(Math, 'random').mockImplementation(() => draw)
})

afterEach(() => {
  useWsStore().disconnect()
  window.removeEventListener('ws:reconnected', onReconnected)
  delete (document as unknown as Record<string, unknown>).visibilityState
  vi.restoreAllMocks()
  vi.useRealTimers()
})

describe('#5041: the numbers', () => {
  it('pings every 30 s, gives its own ping two periods and an asked one one period, and spreads the redial over 2 s', () => {
    expect(WS_PING_EVERY_MS).toBe(PERIOD)
    expect(WS_DOWNWARD_DEADLINE_MS).toBe(STEADY)
    expect(WS_DOWNWARD_ASKED_DEADLINE_MS).toBe(ASKED)
    expect(WS_DOWNWARD_REDIAL_JITTER_MS).toBe(JITTER)
  })
})

describe('#5041: a socket that delivers nothing down is ended and dialed again', () => {
  it('ends a socket whose ping no frame follows within two periods, and dials again within the jitter', () => {
    const { ws, s } = connectedStore()
    vi.advanceTimersByTime(PERIOD)
    expect(pings(s)).toBe(1)
    // The ping went up; nothing comes down. The next one asks nothing new.
    vi.advanceTimersByTime(STEADY - 1)
    expect(pings(s)).toBe(2)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
    expect(ws.status).toBe('connecting')
    expect(ws.connectionId).toBeNull()
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(JITTER)
    expect(dials).toHaveLength(2)
  })

  it('spreads the redial over up to 2 s, so the pages of a stalled pod do not dial in one wave', () => {
    draw = 0.999
    connectedStore()
    vi.advanceTimersByTime(PERIOD + STEADY)
    vi.advanceTimersByTime(Math.floor(0.999 * JITTER) - 1)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(1)
    expect(dials).toHaveLength(2)
  })

  it('a sign-out during the wait dials nothing', () => {
    const { ws } = connectedStore()
    vi.advanceTimersByTime(PERIOD + STEADY)
    ws.disconnect()
    vi.advanceTimersByTime(JITTER)
    expect(dials).toHaveLength(1)
    expect(ws.status).toBe('disconnected')
  })

  it('the new socket is the page connected again, and the shell resyncs as after any reconnect', () => {
    connectedStore()
    vi.advanceTimersByTime(PERIOD + STEADY + JITTER)
    expect(dials).toHaveLength(2)
    const next = last()
    next.opens()
    next.says(connectedFrame('c-2'))
    const ws = useWsStore()
    expect(ws.status).toBe('connected')
    expect(ws.connectionId).toBe('c-2')
    expect(reconnected).toBe(1)
  })

  it('the old socket\'s late close touches nothing of the new one', () => {
    const { s } = connectedStore()
    vi.advanceTimersByTime(PERIOD + STEADY + JITTER)
    const next = last()
    next.opens()
    next.says(connectedFrame('c-2'))
    // The browser reports the dead socket's close only now.
    s.ends(1006)
    const ws = useWsStore()
    expect(ws.status).toBe('connected')
    expect(ws.connectionId).toBe('c-2')
    vi.advanceTimersByTime(PERIOD)
    expect(pings(next)).toBe(1)
    expect(dials).toHaveLength(2)
  })

  it('carries the same tenant key and page id on the redial', () => {
    const ws = useWsStore()
    ws.setTenantAffinity('0123456789abcdef01234567')
    ws.connect()
    const s = last()
    s.opens()
    s.says(connectedFrame('c-1'))
    vi.advanceTimersByTime(PERIOD + STEADY + JITTER)
    expect(dials).toHaveLength(2)
    expect(last().url).toBe(s.url)
  })

  it('a dead socket says nothing more to the page once it is ended', () => {
    const { s } = connectedStore()
    const handler = vi.fn()
    useWsStore().onRcMessage('rc:session.created', handler)
    vi.advanceTimersByTime(PERIOD + STEADY + JITTER)
    expect(dials).toHaveLength(2)
    s.says({ t: 'rc:session.created', session_id: 'x', agent_id: 'y' })
    expect(handler).not.toHaveBeenCalled()
  })

  it('a socket the server answers is kept, however long the page stays', () => {
    const { s } = connectedStore()
    for (let i = 1; i <= 20; i += 1) {
      vi.advanceTimersByTime(PERIOD)
      expect(pings(s)).toBe(i)
      vi.advanceTimersByTime(800)
      s.says({ type: 'pong' })
    }
    expect(dials).toHaveLength(1)
    expect(s.closedByPage).toBe(false)
  })

  it('any frame from the server answers a ping, not only the pong', () => {
    const { s } = connectedStore()
    vi.advanceTimersByTime(PERIOD)
    vi.advanceTimersByTime(STEADY - 5_000)
    s.says({ type: 'device:presence', data: [] })
    vi.advanceTimersByTime(STEADY)
    // The next pings are out and their answer not yet due.
    expect(dials).toHaveLength(1)
  })
})

describe('#5041: a hidden page is never judged', () => {
  it('a hidden page keeps pinging and never ends its socket, however long the server is silent', () => {
    const { s } = connectedStore()
    showPage('hidden')
    vi.advanceTimersByTime(20 * PERIOD)
    expect(pings(s)).toBe(20)
    expect(dials).toHaveLength(1)
    expect(s.closedByPage).toBe(false)
  })

  it('a ping whose deadline passes while the page is hidden ends nothing', () => {
    const { s } = connectedStore()
    vi.advanceTimersByTime(PERIOD)
    expect(pings(s)).toBe(1)
    vi.advanceTimersByTime(10_000)
    showPage('hidden')
    vi.advanceTimersByTime(5 * PERIOD)
    expect(dials).toHaveLength(1)
  })

  it('back in view, the page asks at once, and a socket that answers nothing is ended within one period', () => {
    const { s } = connectedStore()
    showPage('hidden')
    vi.advanceTimersByTime(3 * PERIOD + 7_000)
    const before = pings(s)
    showPage('visible')
    expect(pings(s)).toBe(before + 1)
    vi.advanceTimersByTime(ASKED - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
    vi.advanceTimersByTime(JITTER)
    expect(dials).toHaveLength(2)
  })

  it('back in view with a socket that answers, the page keeps it', () => {
    const { s } = connectedStore()
    showPage('hidden')
    vi.advanceTimersByTime(3 * PERIOD)
    showPage('visible')
    vi.advanceTimersByTime(1_200)
    s.says({ type: 'pong' })
    // Past the asked ping's deadline, and short of the next period's.
    vi.advanceTimersByTime(PERIOD + 10_000)
    expect(dials).toHaveLength(1)
    expect(s.closedByPage).toBe(false)
  })
})

describe('#5041: a feature that waited in vain asks at once', () => {
  it('checkDownward pings at once and holds that ping to one period', () => {
    const { ws, s } = connectedStore()
    vi.advanceTimersByTime(5_000)
    ws.checkDownward()
    expect(pings(s)).toBe(1)
    vi.advanceTimersByTime(ASKED - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    // Decided 35 s in, not at the 90 s the period's own ping would have taken.
    expect(s.closedByPage).toBe(true)
    vi.advanceTimersByTime(JITTER)
    expect(dials).toHaveLength(2)
  })

  it('tightens a periodic ping\'s question to one period from the ask, with a ping of its own', () => {
    const { ws, s } = connectedStore()
    vi.advanceTimersByTime(PERIOD)
    expect(pings(s)).toBe(1)
    vi.advanceTimersByTime(10_000)
    ws.checkDownward()
    expect(pings(s)).toBe(2)
    vi.advanceTimersByTime(ASKED - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    // 70 s in: one period after the ask, not the 90 s of the periodic ping's.
    expect(s.closedByPage).toBe(true)
  })

  it('a question already due within one period is not asked twice: it decides', () => {
    const { ws, s } = connectedStore()
    vi.advanceTimersByTime(5_000)
    ws.checkDownward()
    vi.advanceTimersByTime(10_000)
    ws.checkDownward()
    expect(pings(s)).toBe(1)
    vi.advanceTimersByTime(ASKED - 10_000)
    expect(s.closedByPage).toBe(true)
  })

  it('does nothing on a socket that is not connected', () => {
    const warn = vi.spyOn(console, 'warn')
    const ws = useWsStore()
    ws.connect()
    const s = last()
    ws.checkDownward()
    expect(s.sent).toEqual([])
    // #5052: the dial's own wait ends a dial that never opens (30 s, then
    // 60 s, each plus the jitter); the ask adds no ping and no deadline.
    vi.advanceTimersByTime(2 * STEADY)
    expect(dials).toHaveLength(3)
    for (const d of dials) expect(d.sent).toEqual([])
    expect(warned(warn, PING_DEAD)).toHaveLength(0)
    expect(warned(warn, DIAL_LATE_ANY)).toHaveLength(2)
  })
})

describe('#5041: the kill switch', () => {
  it('roomler-ws-downward-liveness=0 keeps today\'s socket: pings, and no deadline', () => {
    local.setItem('roomler-ws-downward-liveness', '0')
    const { ws, s } = connectedStore()
    ws.checkDownward()
    vi.advanceTimersByTime(20 * PERIOD)
    expect(pings(s)).toBeGreaterThanOrEqual(20)
    expect(dials).toHaveLength(1)
    expect(s.closedByPage).toBe(false)
  })

  it('anything else, or no value, leaves the rule on', () => {
    local.setItem('roomler-ws-downward-liveness', 'off')
    const { s } = connectedStore()
    vi.advanceTimersByTime(PERIOD + STEADY)
    expect(s.closedByPage).toBe(true)
  })
})

/** #5049 — a store whose first socket has opened, and no frame came down it. */
function openStore() {
  const ws = useWsStore()
  ws.connect()
  const s = last()
  s.opens()
  return { ws, s }
}

/** The store's warnings that begin with `prefix`. */
function warned(warn: { mock: { calls: unknown[][] } }, prefix: string): string[] {
  return warn.mock.calls.map((c) => String(c[0])).filter((line) => line.startsWith(prefix))
}

const CONNECTED_LATE = '[WS] no `connected` frame from the server within 30 s'
/** #5049 — the same line, whatever the socket's wait was. */
const CONNECTED_LATE_ANY = '[WS] no `connected` frame from the server within'
const PING_DEAD = '[WS] no frame from the server within'

describe('#5049: the numbers', () => {
  it('holds an open socket to its `connected` frame for one period, never longer than a ping someone waits on', () => {
    expect(WS_CONNECTED_DEADLINE_MS).toBe(CONNECT)
    // `checkDownward` asks nothing before `connected`: the question out since
    // the open is due no later than an ask's would be.
    expect(WS_CONNECTED_DEADLINE_MS).toBeLessThanOrEqual(WS_DOWNWARD_ASKED_DEADLINE_MS)
  })

  it('waits 30 s, then 60 s, then 120 s for every socket after, while the sockets in a row miss their frame', () => {
    expect(WS_CONNECTED_DEADLINE_MAX_MS).toBe(CONNECT_MAX)
    expect([0, 1, 2, 3, 10, 2_000].map(connectedDeadlineMs)).toEqual([
      CONNECT,
      2 * CONNECT,
      CONNECT_MAX,
      CONNECT_MAX,
      CONNECT_MAX,
      CONNECT_MAX,
    ])
  })

  it('past the server\'s bounds on the frame: the second wait by one selection, the cap by twice a retried write\'s two', () => {
    // A frame held by one server selection lands 30 s inside the second wait.
    expect(connectedDeadlineMs(1) - SELECTION).toBeGreaterThanOrEqual(SELECTION)
    // A write the driver retries makes two selections; the cap is twice that.
    expect(WS_CONNECTED_DEADLINE_MAX_MS).toBeGreaterThanOrEqual(2 * (2 * SELECTION))
  })
})

describe('#5049: a socket that opens and never brings its `connected` frame is ended and dialed again', () => {
  it('ends the socket one period after its open, and dials again within the jitter', () => {
    const warn = vi.spyOn(console, 'warn')
    const { ws, s } = openStore()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(s.closedByPage).toBe(false)
    expect(ws.status).toBe('connecting')
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
    expect(ws.status).toBe('connecting')
    expect(ws.connectionId).toBeNull()
    expect(warned(warn, CONNECTED_LATE)).toHaveLength(1)
    expect(warned(warn, CONNECTED_LATE)[0]).toContain('#5049')
    expect(warned(warn, PING_DEAD)).toHaveLength(0)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(JITTER / 2 - 1)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(1)
    expect(dials).toHaveLength(2)
    expect(last().url).toBe(s.url)
  })

  it('counts from the open, not the dial: a handshake that takes 20 s still gets its full period', () => {
    const ws = useWsStore()
    ws.connect()
    const s = last()
    vi.advanceTimersByTime(20_000)
    s.opens()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
  })

  it('spreads the redial over up to 2 s, as #5041\'s does', () => {
    draw = 0.999
    openStore()
    vi.advanceTimersByTime(CONNECT)
    vi.advanceTimersByTime(Math.floor(0.999 * JITTER) - 1)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(1)
    expect(dials).toHaveLength(2)
  })

  it('a pod that opens every socket and answers none: the page waits 30 s, 60 s, then 120 s a socket, never dialing faster than once a period', () => {
    const warn = vi.spyOn(console, 'warn')
    const start = Date.now()
    openStore()
    const dialedAt = [0]
    const tenMinutes = 20 * CONNECT
    for (let t = 0; t < tenMinutes; t += 250) {
      vi.advanceTimersByTime(250)
      const s = last()
      if (s.readyState === FakeSocket.CONNECTING) {
        dialedAt.push(Date.now() - start)
        s.opens()
      }
    }
    // Each wait and half the jitter a cycle: 0, 31, 92, 213, 334, 455, 576 s.
    expect(dialedAt).toEqual([0, 31_000, 92_000, 213_000, 334_000, 455_000, 576_000])
    const gaps = dialedAt.slice(1).map((at, i) => at - (dialedAt[i] ?? 0))
    for (const gap of gaps) expect(gap).toBeGreaterThan(CONNECT)
    const lines = warned(warn, CONNECTED_LATE_ANY)
    expect(lines[0]).toContain('within 30 s')
    expect(lines[0]).toContain('the next socket waits 60 s')
    expect(lines[1]).toContain('within 60 s')
    expect(lines[1]).toContain('the next socket waits 120 s')
    expect(lines[2]).toContain('within 120 s')
    expect(lines[2]).toContain('the next socket waits 120 s')
  })

  it('the next socket that brings its frame is the page connected, and a page never connected asks the shell for no resync', () => {
    openStore()
    vi.advanceTimersByTime(CONNECT + JITTER)
    expect(dials).toHaveLength(2)
    const next = last()
    next.opens()
    next.says(connectedFrame('c-2'))
    const ws = useWsStore()
    expect(ws.status).toBe('connected')
    expect(ws.connectionId).toBe('c-2')
    expect(reconnected).toBe(0)
    vi.advanceTimersByTime(PERIOD)
    expect(pings(next)).toBe(1)
    expect(dials).toHaveLength(2)
  })

  it('a page that was connected and lost its socket: the late socket is ended, and the one that connects is a reconnect for the shell', () => {
    const { s } = connectedStore()
    s.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(2)
    const late = last()
    late.opens()
    vi.advanceTimersByTime(CONNECT + JITTER)
    expect(late.closedByPage).toBe(true)
    expect(dials).toHaveLength(3)
    const next = last()
    next.opens()
    next.says(connectedFrame('c-3'))
    expect(useWsStore().status).toBe('connected')
    expect(reconnected).toBe(1)
  })

  it('a forced redial before the frame: the new socket gets its own period from its own open', () => {
    const { ws, s } = openStore()
    vi.advanceTimersByTime(20_000)
    ws.forceRedial()
    expect(s.closedByPage).toBe(true)
    // #5061 — every handler off first, the open's too.
    expect(s.handlersAtClose).toBe(0)
    expect(dials).toHaveLength(2)
    const next = last()
    vi.advanceTimersByTime(5_000)
    next.opens()
    // 30 s after the first socket's open: the first socket's deadline is gone with it.
    vi.advanceTimersByTime(CONNECT - 1)
    expect(next.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(next.closedByPage).toBe(true)
  })
})

describe('#5049: a frame the server holds past the first wait still reaches the page', () => {
  it('a server that answers each socket 31 s after its open: the first socket is ended at 30 s, and the second connects', () => {
    const warn = vi.spyOn(console, 'warn')
    const { ws, s } = openStore()
    vi.advanceTimersByTime(CONNECT)
    expect(s.closedByPage).toBe(true)
    vi.advanceTimersByTime(JITTER / 2)
    expect(dials).toHaveLength(2)
    const next = last()
    next.opens()
    // The server's row waited out one selection; the frame comes at 31 s.
    vi.advanceTimersByTime(SELECTION + 1_000)
    expect(next.closedByPage).toBe(false)
    next.says(connectedFrame('c-2'))
    expect(ws.status).toBe('connected')
    expect(ws.connectionId).toBe('c-2')
    // Kept, as any connected socket that answers its pings.
    for (let i = 1; i <= 10; i += 1) {
      vi.advanceTimersByTime(PERIOD)
      next.says({ type: 'pong' })
    }
    expect(next.closedByPage).toBe(false)
    expect(dials).toHaveLength(2)
    expect(warned(warn, CONNECTED_LATE_ANY)).toHaveLength(1)
    expect(warned(warn, CONNECTED_LATE)[0]).toContain('the next socket waits 60 s')
  })

  it('a `connected` frame sets the wait back to one period: a later socket that misses is ended 30 s after its open', () => {
    openStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    const second = last()
    second.opens()
    second.says(connectedFrame('c-2'))
    expect(useWsStore().status).toBe('connected')
    // Its pod goes; the close's own redial comes 3 s later.
    second.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(3)
    const third = last()
    third.opens()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(third.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(third.closedByPage).toBe(true)
  })

  it('a re-connect sets the wait back too, not only a page\'s first connect', () => {
    // Connected, then its pod goes; the close's own redial comes 3 s later.
    const { s } = connectedStore()
    s.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(2)
    // That socket misses its frame: one miss in a row.
    const missed = last()
    missed.opens()
    vi.advanceTimersByTime(CONNECT)
    expect(missed.closedByPage).toBe(true)
    vi.advanceTimersByTime(JITTER / 2)
    expect(dials).toHaveLength(3)
    // The next one connects, a re-connect for the shell: the count is set back.
    const back = last()
    back.opens()
    back.says(connectedFrame('c-3'))
    expect(useWsStore().status).toBe('connected')
    expect(reconnected).toBe(1)
    // Its pod goes too, and the socket after it misses: ended at one period, not two.
    back.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(4)
    const next = last()
    next.opens()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(next.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(next.closedByPage).toBe(true)
  })

  it('a sign-out sets the wait back: the next sign-in\'s first socket waits one period', () => {
    const { ws } = openStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    expect(dials).toHaveLength(2)
    // One miss in a row: this socket waits 60 s. The person signs out during it.
    last().opens()
    vi.advanceTimersByTime(10_000)
    ws.disconnect()
    ws.connect()
    expect(dials).toHaveLength(3)
    const first = last()
    first.opens()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(first.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(first.closedByPage).toBe(true)
  })

  it('a socket that closes before its frame keeps the count: it is no miss, and sets nothing back', () => {
    openStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    const second = last()
    second.opens()
    vi.advanceTimersByTime(10_000)
    second.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(3)
    const third = last()
    third.opens()
    // Still one miss in a row: 60 s, not 30 s (a close sets nothing back) and not 120 s (a close is no miss).
    vi.advanceTimersByTime(2 * CONNECT - 1)
    expect(third.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(third.closedByPage).toBe(true)
  })

  it('a socket ended for a dead ping leg (#5041) is no miss: the next socket waits one period', () => {
    const { s } = connectedStore()
    vi.advanceTimersByTime(PERIOD + STEADY)
    expect(s.closedByPage).toBe(true)
    vi.advanceTimersByTime(JITTER / 2)
    expect(dials).toHaveLength(2)
    const next = last()
    next.opens()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(next.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(next.closedByPage).toBe(true)
  })

  it('a page hidden and shown keeps its count: the longer wait runs again from the show', () => {
    openStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    const second = last()
    second.opens()
    vi.advanceTimersByTime(10_000)
    showPage('hidden')
    vi.advanceTimersByTime(10_000)
    showPage('visible')
    vi.advanceTimersByTime(2 * CONNECT - 1)
    expect(second.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(second.closedByPage).toBe(true)
  })
})

describe('#5049: guards', () => {
  it('a page shown during the handshake waits from the open, not the show', () => {
    showPage('hidden')
    const ws = useWsStore()
    ws.connect()
    const s = last()
    vi.advanceTimersByTime(5_000)
    showPage('visible')
    vi.advanceTimersByTime(20_000)
    s.opens()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
  })

  it('a `connected` frame within the period: the socket is kept', () => {
    const warn = vi.spyOn(console, 'warn')
    const { ws, s } = openStore()
    vi.advanceTimersByTime(CONNECT - 1)
    s.says(connectedFrame('c-1'))
    expect(ws.status).toBe('connected')
    // Past the open's deadline, short of the first ping's (one period, then two).
    vi.advanceTimersByTime(PERIOD + STEADY - 2)
    expect(s.closedByPage).toBe(false)
    expect(dials).toHaveLength(1)
    expect(warned(warn, CONNECTED_LATE)).toHaveLength(0)
  })

  it('a `connected` frame at once, and a socket that answers its pings: kept however long the page stays', () => {
    const { s } = connectedStore()
    for (let i = 1; i <= 10; i += 1) {
      vi.advanceTimersByTime(PERIOD)
      s.says({ type: 'pong' })
    }
    expect(dials).toHaveLength(1)
    expect(s.closedByPage).toBe(false)
  })

  it('roomler-ws-downward-liveness=0: an open socket waits for its frame as before #5049', () => {
    local.setItem('roomler-ws-downward-liveness', '0')
    const { ws, s } = openStore()
    vi.advanceTimersByTime(10 * CONNECT)
    expect(s.closedByPage).toBe(false)
    expect(dials).toHaveLength(1)
    s.says(connectedFrame('c-1'))
    expect(ws.status).toBe('connected')
  })

  it('a page hidden at the open arms nothing, however long it stays hidden', () => {
    showPage('hidden')
    const { s } = openStore()
    vi.advanceTimersByTime(10 * CONNECT)
    expect(s.closedByPage).toBe(false)
    expect(dials).toHaveLength(1)
  })

  it('a page hidden at the open is held to a full period from the moment it is shown', () => {
    showPage('hidden')
    const { s } = openStore()
    vi.advanceTimersByTime(20_000)
    showPage('visible')
    vi.advanceTimersByTime(CONNECT - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
    vi.advanceTimersByTime(JITTER)
    expect(dials).toHaveLength(2)
  })

  it('a page that leaves view drops the wait, and back in view waits a full period again', () => {
    const { s } = openStore()
    vi.advanceTimersByTime(10_000)
    showPage('hidden')
    vi.advanceTimersByTime(10_000)
    showPage('visible')
    // 50 s after the open: the period runs from the page coming back.
    vi.advanceTimersByTime(CONNECT - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
  })

  it('a page hidden through the deadline ends nothing', () => {
    const { s } = openStore()
    vi.advanceTimersByTime(10_000)
    showPage('hidden')
    vi.advanceTimersByTime(5 * CONNECT)
    expect(s.closedByPage).toBe(false)
    expect(dials).toHaveLength(1)
  })

  it('checkDownward before the frame asks nothing more: no ping, and one redial, at the open\'s deadline', () => {
    const warn = vi.spyOn(console, 'warn')
    const { ws, s } = openStore()
    vi.advanceTimersByTime(5_000)
    ws.checkDownward()
    vi.advanceTimersByTime(10_000)
    ws.checkDownward()
    expect(s.sent).toEqual([])
    vi.advanceTimersByTime(CONNECT - 15_000 - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
    vi.advanceTimersByTime(PERIOD)
    expect(dials).toHaveLength(2)
    expect(warned(warn, CONNECTED_LATE)).toHaveLength(1)
    expect(warned(warn, PING_DEAD)).toHaveLength(0)
  })

  it('a page told its seat ended before any `connected` frame is parked, not dialed again', () => {
    const { ws, s } = openStore()
    s.says({ type: 'socket:seat_ended' })
    expect(ws.parked).toBe(true)
    vi.advanceTimersByTime(10 * CONNECT)
    expect(dials).toHaveLength(1)
  })

  it('a sign-out before the frame dials nothing', () => {
    const { ws } = openStore()
    vi.advanceTimersByTime(10_000)
    ws.disconnect()
    vi.advanceTimersByTime(10 * CONNECT)
    expect(dials).toHaveLength(1)
    expect(ws.status).toBe('disconnected')
  })

  it('a socket that closes before its frame takes the close\'s own redial, and no second one', () => {
    const { s } = openStore()
    vi.advanceTimersByTime(10_000)
    s.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(2)
    // The first socket's deadline went with it: nothing more at its 30 s.
    vi.advanceTimersByTime(CONNECT)
    expect(dials).toHaveLength(2)
  })
})

/** #5052 — a store whose first dial is out and has not opened. */
function dialStore() {
  const ws = useWsStore()
  ws.connect()
  return { ws, s: last() }
}

const DIAL_LATE = '[WS] the dial was not answered within 30 s'
/** #5052 — the same line, whatever the dial's wait was. */
const DIAL_LATE_ANY = '[WS] the dial was not answered within'

describe('#5052: a dial whose upgrade is never answered is ended and dialed again', () => {
  it('ends a dial that has not opened one period after the dial, its handlers off first, and dials again within the jitter', () => {
    const warn = vi.spyOn(console, 'warn')
    const { ws, s } = dialStore()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(s.closedByPage).toBe(false)
    expect(ws.status).toBe('connecting')
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
    expect(s.handlersAtClose).toBe(0)
    expect(ws.status).toBe('connecting')
    expect(ws.connectionId).toBeNull()
    expect(warned(warn, DIAL_LATE)).toHaveLength(1)
    expect(warned(warn, DIAL_LATE)[0]).toContain('#5052')
    expect(warned(warn, DIAL_LATE)[0]).toContain('the next socket waits 60 s')
    expect(warned(warn, CONNECTED_LATE_ANY)).toHaveLength(0)
    expect(warned(warn, PING_DEAD)).toHaveLength(0)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(JITTER / 2 - 1)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(1)
    expect(dials).toHaveLength(2)
    expect(last().url).toBe(s.url)
  })

  it('spreads the redial over up to 2 s, as #5041\'s does', () => {
    draw = 0.999
    dialStore()
    vi.advanceTimersByTime(CONNECT)
    vi.advanceTimersByTime(Math.floor(0.999 * JITTER) - 1)
    expect(dials).toHaveLength(1)
    vi.advanceTimersByTime(1)
    expect(dials).toHaveLength(2)
  })

  it('the ended dial says nothing more to the page: its late open, error and close touch nothing of the next socket', () => {
    const { ws, s } = dialStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    expect(dials).toHaveLength(2)
    const next = last()
    // The old dial's answer, and then its failure, arrive after the page let it go.
    s.opens()
    s.onerror?.(new Event('error'))
    s.ends(1006)
    expect(next.closedByPage).toBe(false)
    expect(ws.status).toBe('connecting')
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(2)
    next.opens()
    next.says(connectedFrame('c-2'))
    expect(ws.status).toBe('connected')
    expect(ws.connectionId).toBe('c-2')
  })

  it('a pod that answers no dial: the page waits 30 s, 60 s, then 120 s a dial, never dialing faster than once a period', () => {
    const warn = vi.spyOn(console, 'warn')
    const start = Date.now()
    dialStore()
    vi.advanceTimersByTime(20 * CONNECT)
    // Each wait and half the jitter a cycle: 0, 31, 92, 213, 334, 455, 576 s.
    const dialedAt = dials.map((s) => s.at - start)
    expect(dialedAt).toEqual([0, 31_000, 92_000, 213_000, 334_000, 455_000, 576_000])
    const gaps = dialedAt.slice(1).map((at, i) => at - (dialedAt[i] ?? 0))
    for (const gap of gaps) expect(gap).toBeGreaterThan(CONNECT)
    for (const s of dials.slice(0, -1)) expect(s.closedByPage).toBe(true)
    const lines = warned(warn, DIAL_LATE_ANY)
    expect(lines).toHaveLength(6)
    expect(lines[0]).toContain('within 30 s')
    expect(lines[0]).toContain('the next socket waits 60 s')
    expect(lines[1]).toContain('within 60 s')
    expect(lines[1]).toContain('the next socket waits 120 s')
    expect(lines[2]).toContain('within 120 s')
    expect(lines[2]).toContain('the next socket waits 120 s')
    expect(warned(warn, CONNECTED_LATE_ANY)).toHaveLength(0)
  })

  it('a page that was connected and lost its socket: a dial that hangs is ended, and the socket that connects is a reconnect for the shell', () => {
    const { s } = connectedStore()
    s.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(2)
    const hung = last()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    expect(hung.closedByPage).toBe(true)
    expect(dials).toHaveLength(3)
    const next = last()
    next.opens()
    next.says(connectedFrame('c-3'))
    expect(useWsStore().status).toBe('connected')
    expect(reconnected).toBe(1)
  })

  it('a forced redial of a hanging dial: the new dial gets its own period from its own dial, and the old dial\'s late open clears nothing', () => {
    const { ws, s } = dialStore()
    vi.advanceTimersByTime(20_000)
    ws.forceRedial()
    expect(s.closedByPage).toBe(true)
    // #5061 — every handler off first, the open's too.
    expect(s.handlersAtClose).toBe(0)
    expect(dials).toHaveLength(2)
    const next = last()
    // The old dial's answer arrives after the page let it go.
    s.opens()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(next.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(next.closedByPage).toBe(true)
  })
})

describe('#5052: the open hands the socket over to #5049\'s wait', () => {
  it('a socket that opens inside the period is held to its frame from the open, by #5049\'s wait alone', () => {
    const warn = vi.spyOn(console, 'warn')
    const { s } = dialStore()
    vi.advanceTimersByTime(CONNECT - 1)
    s.opens()
    // One wait is out: the frame's. The dial's went at the open.
    expect(vi.getTimerCount()).toBe(1)
    vi.advanceTimersByTime(CONNECT - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
    expect(warned(warn, CONNECTED_LATE)).toHaveLength(1)
    expect(warned(warn, DIAL_LATE_ANY)).toHaveLength(0)
  })

  it('a dial that missed its open counts as a socket that missed its frame: the next socket that opens waits 60 s for it', () => {
    dialStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    expect(dials).toHaveLength(2)
    const next = last()
    next.opens()
    vi.advanceTimersByTime(2 * CONNECT - 1)
    expect(next.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(next.closedByPage).toBe(true)
  })

  it('a socket that missed its frame counts too: the next dial waits 60 s for its open', () => {
    openStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    expect(dials).toHaveLength(2)
    const next = last()
    vi.advanceTimersByTime(2 * CONNECT - 1)
    expect(next.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(next.closedByPage).toBe(true)
  })

  it('a `connected` frame sets the dial\'s wait back to one period', () => {
    dialStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    const second = last()
    second.opens()
    second.says(connectedFrame('c-2'))
    expect(useWsStore().status).toBe('connected')
    // Its pod goes; the close's own redial comes 3 s later, and hangs.
    second.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(3)
    const third = last()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(third.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(third.closedByPage).toBe(true)
  })

  it('a dial the browser fails before its deadline is no miss, and sets nothing back', () => {
    dialStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    // One miss in a row. The next dial fails in the browser 10 s in (an
    // upgrade the server refused, the browser's own handshake timeout): the
    // close's own redial.
    const failed = last()
    vi.advanceTimersByTime(10_000)
    failed.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(3)
    const third = last()
    // Still one miss in a row: 60 s, not 30 s (a close sets nothing back) and not 120 s (a close is no miss).
    vi.advanceTimersByTime(2 * CONNECT - 1)
    expect(third.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(third.closedByPage).toBe(true)
  })

  it('a sign-out sets the dial\'s wait back: the next sign-in\'s first dial waits one period', () => {
    const { ws } = dialStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    expect(dials).toHaveLength(2)
    vi.advanceTimersByTime(10_000)
    ws.disconnect()
    ws.connect()
    expect(dials).toHaveLength(3)
    const first = last()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(first.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(first.closedByPage).toBe(true)
  })
})

describe('#5052: guards', () => {
  it('a dial that opens in time and brings its frame in time is kept', () => {
    const warn = vi.spyOn(console, 'warn')
    const { ws, s } = dialStore()
    vi.advanceTimersByTime(CONNECT - 1)
    s.opens()
    vi.advanceTimersByTime(CONNECT - 1)
    s.says(connectedFrame('c-1'))
    expect(ws.status).toBe('connected')
    for (let i = 1; i <= 10; i += 1) {
      vi.advanceTimersByTime(PERIOD)
      s.says({ type: 'pong' })
    }
    expect(s.closedByPage).toBe(false)
    expect(dials).toHaveLength(1)
    expect(warned(warn, DIAL_LATE_ANY)).toHaveLength(0)
    expect(warned(warn, CONNECTED_LATE_ANY)).toHaveLength(0)
  })

  it('roomler-ws-downward-liveness=0: a dial that is never answered waits as before #5052', () => {
    local.setItem('roomler-ws-downward-liveness', '0')
    const { ws, s } = dialStore()
    expect(vi.getTimerCount()).toBe(0)
    vi.advanceTimersByTime(10 * CONNECT)
    expect(s.closedByPage).toBe(false)
    expect(dials).toHaveLength(1)
    s.opens()
    s.says(connectedFrame('c-1'))
    expect(ws.status).toBe('connected')
  })

  it('the switch is read at each dial: set during a hanging dial, it holds from the next one', () => {
    dialStore()
    local.setItem('roomler-ws-downward-liveness', '0')
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    // That dial was made with the rule on: it is ended.
    expect(dials).toHaveLength(2)
    const next = last()
    vi.advanceTimersByTime(10 * CONNECT)
    expect(next.closedByPage).toBe(false)
    expect(dials).toHaveLength(2)
  })

  it('a page hidden at the dial arms nothing, however long it stays hidden', () => {
    showPage('hidden')
    const { s } = dialStore()
    expect(vi.getTimerCount()).toBe(0)
    vi.advanceTimersByTime(10 * CONNECT)
    expect(s.closedByPage).toBe(false)
    expect(dials).toHaveLength(1)
  })

  it('a page hidden at the dial is held to a full period from the moment it is shown', () => {
    showPage('hidden')
    const { s } = dialStore()
    vi.advanceTimersByTime(20_000)
    showPage('visible')
    vi.advanceTimersByTime(CONNECT - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
    vi.advanceTimersByTime(JITTER)
    expect(dials).toHaveLength(2)
  })

  it('a page that leaves view during the dial drops the wait, and back in view waits a full period again', () => {
    const { s } = dialStore()
    vi.advanceTimersByTime(10_000)
    showPage('hidden')
    vi.advanceTimersByTime(10_000)
    showPage('visible')
    // 50 s after the dial: the period runs from the page coming back.
    vi.advanceTimersByTime(CONNECT - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
  })

  it('a page hidden through the deadline ends nothing', () => {
    const { s } = dialStore()
    vi.advanceTimersByTime(10_000)
    showPage('hidden')
    vi.advanceTimersByTime(5 * CONNECT)
    expect(s.closedByPage).toBe(false)
    expect(dials).toHaveLength(1)
  })

  it('a page hidden and shown keeps its count: the longer wait runs again from the show', () => {
    dialStore()
    vi.advanceTimersByTime(CONNECT + JITTER / 2)
    const second = last()
    vi.advanceTimersByTime(10_000)
    showPage('hidden')
    vi.advanceTimersByTime(10_000)
    showPage('visible')
    vi.advanceTimersByTime(2 * CONNECT - 1)
    expect(second.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(second.closedByPage).toBe(true)
  })

  it('a connected page that is hidden and shown arms no wait for an open it already had', () => {
    const { s } = connectedStore()
    vi.advanceTimersByTime(10_000)
    showPage('hidden')
    vi.advanceTimersByTime(10_000)
    showPage('visible')
    for (let i = 1; i <= 5; i += 1) {
      vi.advanceTimersByTime(PERIOD / 2)
      s.says({ type: 'pong' })
    }
    expect(s.closedByPage).toBe(false)
    expect(dials).toHaveLength(1)
  })

  it('a dial the browser fails takes the close\'s own redial, and the next dial gets its own full wait', () => {
    const { s } = dialStore()
    vi.advanceTimersByTime(10_000)
    s.ends(1006)
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(2)
    const next = last()
    vi.advanceTimersByTime(CONNECT - 1)
    expect(next.closedByPage).toBe(false)
    expect(dials).toHaveLength(2)
    vi.advanceTimersByTime(1)
    expect(next.closedByPage).toBe(true)
  })

  it('a sign-out during the dial dials nothing', () => {
    const { ws } = dialStore()
    vi.advanceTimersByTime(10_000)
    ws.disconnect()
    vi.advanceTimersByTime(10 * CONNECT)
    expect(dials).toHaveLength(1)
    expect(ws.status).toBe('disconnected')
  })

  it('checkDownward during the dial asks nothing: no ping, and one redial, at the dial\'s deadline', () => {
    const warn = vi.spyOn(console, 'warn')
    const { ws, s } = dialStore()
    vi.advanceTimersByTime(5_000)
    ws.checkDownward()
    vi.advanceTimersByTime(10_000)
    ws.checkDownward()
    expect(s.sent).toEqual([])
    vi.advanceTimersByTime(CONNECT - 15_000 - 1)
    expect(s.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(s.closedByPage).toBe(true)
    vi.advanceTimersByTime(PERIOD)
    expect(dials).toHaveLength(2)
    expect(warned(warn, DIAL_LATE)).toHaveLength(1)
    expect(warned(warn, PING_DEAD)).toHaveLength(0)
    expect(warned(warn, CONNECTED_LATE_ANY)).toHaveLength(0)
  })
})
