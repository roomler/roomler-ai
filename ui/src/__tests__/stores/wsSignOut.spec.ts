// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * #5061 — a sign-out lets go of the page's signalling socket.
 *
 * A browser fires a socket's close event later, as a task of its own, to
 * whatever handlers the socket still has by then: after the closing handshake
 * for an open socket (1005 when the page gave no code, 1000 when the server
 * echoes one), an error and then 1006 for one still dialing. Until #5061 the
 * sign-out (`disconnect`) closed the socket with its handlers still on it, so
 * that close event reached the store's own `onclose`, which dials again 3 s
 * later. The session cookie was gone, the server refused the upgrade, that
 * refusal's close armed the next dial, and a signed-out page dialed a refused
 * upgrade every 3 s for as long as it sat on the login page.
 *
 * The rule: the sign-out takes every handler off the socket before it closes
 * it, as every other close the page makes on purpose does (`forceRedial`,
 * `redialDead`, the seat-ended close). Nothing the closed socket does after
 * reaches the page: no dial after the sign-out, and a sign-in right after it
 * keeps its own dial and that dial's wait for its open (#5052).
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { setActivePinia, createPinia } from 'pinia'

vi.mock('@/plugins/router', () => ({
  default: { push: vi.fn(), currentRoute: { value: { meta: { auth: true } } } },
}))

vi.mock('@/composables/usePush', () => ({
  subscribePush: vi.fn(() => Promise.resolve()),
  unsubscribePush: vi.fn(() => Promise.resolve()),
}))

vi.mock('@/api/client', () => ({
  api: {
    get: vi.fn(),
    // The logout POST answers 200 ms later (the fake clock).
    post: vi.fn(() => new Promise((r) => setTimeout(() => r({}), 200))),
    put: vi.fn(),
    delete: vi.fn(),
  },
}))

vi.mock('@/stores/conference', () => ({
  useConferenceStore: vi.fn(() => ({ isInCall: false, roomId: null, leaveRoom: vi.fn() })),
}))

/** Every socket the store made, oldest first. */
const dials: BrowserSocket[] = []
/** After the sign-out the server refuses every dial (401, no session). */
let refuseDials = false

/** How long a browser takes to fire the close event after `close()`. */
const CLOSE_TAKES_MS = 50
/** How long a refused upgrade takes to fail the dial. */
const REFUSAL_TAKES_MS = 30
/** #5049/#5052 — the first wait for a socket's open and for its frame. */
const CONNECT = 30_000

/**
 * A WebSocket that behaves as a browser's does on `close()`: the close event
 * comes {@link CLOSE_TAKES_MS} later, to the handlers the socket has then.
 */
class BrowserSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  /** The code an open socket's close event carries after the page's close. */
  static closeCode = 1005

  readonly url: string
  readyState = BrowserSocket.CONNECTING
  onopen: ((ev: Event) => void) | null = null
  onmessage: ((ev: { data: string }) => void) | null = null
  onclose: ((ev: { code: number; reason: string; wasClean: boolean }) => void) | null = null
  onerror: ((ev: Event) => void) | null = null
  readonly sent: string[] = []
  closedByPage = false
  /** How many of its four handlers the store still had on it when it closed
   *  it: 0 for a close with its handlers off first. */
  handlersAtClose: number | null = null

  constructor(url: string) {
    this.url = url
    dials.push(this)
    // The upgrade is answered 401: the browser fails the dial.
    if (refuseDials) setTimeout(() => this.fails(), REFUSAL_TAKES_MS)
  }

  send(data: string) {
    this.sent.push(data)
  }

  close() {
    this.closedByPage = true
    this.handlersAtClose ??= [this.onopen, this.onmessage, this.onclose, this.onerror].filter((h) => h !== null).length
    if (this.readyState >= BrowserSocket.CLOSING) return
    const dialing = this.readyState === BrowserSocket.CONNECTING
    this.readyState = BrowserSocket.CLOSING
    // The closing handshake, or the abort of a dial, takes a round trip.
    setTimeout(() => {
      if (dialing) {
        this.fails()
        return
      }
      this.readyState = BrowserSocket.CLOSED
      this.onclose?.({ code: BrowserSocket.closeCode, reason: '', wasClean: true })
    }, CLOSE_TAKES_MS)
  }

  /** The server, or the network, ends an open socket: the close event comes
   *  now, or later while the socket is already closing. */
  drops(closingForMs = 0) {
    this.readyState = BrowserSocket.CLOSING
    const closed = () => {
      this.readyState = BrowserSocket.CLOSED
      this.onclose?.({ code: 1006, reason: '', wasClean: false })
    }
    if (closingForMs > 0) setTimeout(closed, closingForMs)
    else closed()
  }

  /** The dial fails: an error, then a close with 1006. */
  fails() {
    if (this.readyState === BrowserSocket.CLOSED) return
    this.readyState = BrowserSocket.CLOSED
    this.onerror?.(new Event('error'))
    this.onclose?.({ code: 1006, reason: '', wasClean: false })
  }

  opens() {
    this.readyState = BrowserSocket.OPEN
    this.onopen?.(new Event('open'))
  }

  says(frame: unknown) {
    if (this.readyState !== BrowserSocket.OPEN) return
    this.onmessage?.({ data: JSON.stringify(frame) })
  }
}

vi.stubGlobal('WebSocket', BrowserSocket)

import { useWsStore } from '@/stores/ws'
import { useAuth } from '@/composables/useAuth'
import { useAuthStore } from '@/stores/auth'
import { clearSignedIn, markSignedIn } from '@/api/session'
import router from '@/plugins/router'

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

function last(): BrowserSocket {
  const s = dials[dials.length - 1]
  if (!s) throw new Error('no dial was made')
  return s
}

function connectedFrame(connectionId: string) {
  return { type: 'connected', user_id: '65aaaaaaaaaaaaaaaaaaaaaa', connection_id: connectionId }
}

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
  refuseDials = false
  BrowserSocket.closeCode = 1005
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => 'visible' })
  vi.stubGlobal('localStorage', memoryStorage())
  vi.stubGlobal('sessionStorage', memoryStorage())
  vi.stubGlobal('location', { protocol: 'http:', host: 'localhost:5000', pathname: '/' })
  vi.spyOn(Math, 'random').mockImplementation(() => 0.5)
  vi.spyOn(console, 'warn').mockImplementation(() => {})
  vi.spyOn(console, 'log').mockImplementation(() => {})
})

afterEach(() => {
  useWsStore().disconnect()
  delete (document as unknown as Record<string, unknown>).visibilityState
  vi.restoreAllMocks()
  vi.useRealTimers()
})

describe('#5061: a sign-out lets go of the socket, and the signed-out page dials nothing', () => {
  for (const code of [1005, 1000]) {
    it(`ws.disconnect() on a connected socket (its close event ${code}): its handlers come off first, and no dial follows`, () => {
      BrowserSocket.closeCode = code
      const { ws, s } = connectedStore()
      ws.disconnect()
      refuseDials = true
      vi.advanceTimersByTime(60_000)
      expect(dials).toHaveLength(1)
      expect(ws.status).toBe('disconnected')
      expect(s.closedByPage).toBe(true)
      expect(s.handlersAtClose).toBe(0)
    })
  }

  it('ws.disconnect() during a dial (an error, then 1006): its handlers come off first, and no dial follows', () => {
    const ws = useWsStore()
    ws.connect()
    const s = last()
    ws.disconnect()
    refuseDials = true
    vi.advanceTimersByTime(60_000)
    expect(dials).toHaveLength(1)
    expect(ws.status).toBe('disconnected')
    expect(s.handlersAtClose).toBe(0)
  })

  it("the Logout button's path (useAuth().logout(), its POST answered 200 ms later): no dial follows on the login page", async () => {
    const { ws, s } = connectedStore()
    const { logout } = useAuth()
    logout()
    refuseDials = true
    await vi.advanceTimersByTimeAsync(60_000)
    expect(dials).toHaveLength(1)
    expect(ws.status).toBe('disconnected')
    expect(s.handlersAtClose).toBe(0)
  })

  it("a sign-in right after a sign-out during a dial connects on its own dial: the old dial's error and close reach nothing", () => {
    const ws = useWsStore()
    ws.connect()
    const old = last()
    vi.advanceTimersByTime(1_000)
    ws.disconnect()
    vi.advanceTimersByTime(10)
    ws.connect()
    expect(dials).toHaveLength(2)
    const next = last()
    // The old dial's error and close come now, after the sign-in's dial.
    vi.advanceTimersByTime(1_000)
    expect(old.readyState).toBe(BrowserSocket.CLOSED)
    expect(next.closedByPage).toBe(false)
    expect(ws.status).toBe('connecting')
    next.opens()
    next.says(connectedFrame('c-2'))
    expect(ws.status).toBe('connected')
    expect(ws.connectionId).toBe('c-2')
    vi.advanceTimersByTime(10_000)
    expect(dials).toHaveLength(2)
  })

  it("a sign-in right after a sign-out keeps its dial's wait for its open (#5052): the old socket's close clears nothing", () => {
    const { ws, s } = connectedStore()
    vi.advanceTimersByTime(1_000)
    ws.disconnect()
    vi.advanceTimersByTime(10)
    ws.connect()
    const next = last()
    // The old socket's close event comes now, after the sign-in's dial.
    vi.advanceTimersByTime(1_000)
    expect(s.readyState).toBe(BrowserSocket.CLOSED)
    expect(ws.status).toBe('connecting')
    // The sign-in's dial is never answered: its own wait ends it.
    vi.advanceTimersByTime(CONNECT - 1_000 - 1)
    expect(next.closedByPage).toBe(false)
    vi.advanceTimersByTime(1)
    expect(next.closedByPage).toBe(true)
    expect(next.handlersAtClose).toBe(0)
  })
})

/** What this tab hears when another one signs out: the hint, removed there. */
function signedOutInAnotherTab() {
  localStorage.removeItem('roomler-signed-in')
  window.dispatchEvent(new StorageEvent('storage', { key: 'roomler-signed-in', oldValue: '1', newValue: null }))
}

describe('#5070: every end of the session lets go of the socket, not the Logout button’s alone', () => {
  for (const [what, end] of [
    // What `endSessionLocally` (api/client.ts) does with a refused session.
    ['a session the server refused', () => clearSignedIn()],
    ['a sign-out in another tab', signedOutInAnotherTab],
  ] as const) {
    it(`${what}: its handlers come off, and once the socket has dropped no dial follows`, () => {
      markSignedIn()
      const { ws, s } = connectedStore()
      end()
      refuseDials = true
      s.drops()
      vi.advanceTimersByTime(60_000)
      expect(dials).toHaveLength(1)
      expect(ws.status).toBe('disconnected')
      expect(s.handlersAtClose).toBe(0)
    })

    it(`${what}: a sign-in right after dials once`, () => {
      markSignedIn()
      const { ws } = connectedStore()
      end()
      vi.advanceTimersByTime(1_000)
      markSignedIn()
      ws.connect()
      last().opens()
      last().says(connectedFrame('c-2'))
      vi.advanceTimersByTime(20_000)
      expect(dials).toHaveLength(2)
      expect(ws.connectionId).toBe('c-2')
    })
  }

  it('a sign-out in another tab signs this one out too, and it goes to the login page', () => {
    markSignedIn()
    const auth = useAuthStore()
    expect(auth.isAuthenticated).toBe(true)
    vi.mocked(router.push).mockClear()
    signedOutInAnotherTab()
    expect(auth.isAuthenticated).toBe(false)
    expect(router.push).toHaveBeenCalledWith({ name: 'login' })
  })

  it('another key another tab wrote, or a hint that is back by now, ends nothing (control)', () => {
    markSignedIn()
    const { ws, s } = connectedStore()
    window.dispatchEvent(new StorageEvent('storage', { key: 'roomler-theme', newValue: 'dark' }))
    window.dispatchEvent(new StorageEvent('storage', { key: 'roomler-signed-in', newValue: null }))
    expect(ws.status).toBe('connected')
    expect(s.closedByPage).toBe(false)
  })

  it('a drop of a signed-in page’s socket still dials again after 3 s (control)', () => {
    markSignedIn()
    const { s } = connectedStore()
    s.drops()
    vi.advanceTimersByTime(3_000)
    expect(dials).toHaveLength(2)
  })

  it('the late close of a socket another dial has replaced schedules nothing and touches nothing', () => {
    const { ws, s } = connectedStore()
    s.drops(500) // the server closes it: closing, its close event still to come
    ws.connect()
    expect(dials).toHaveLength(2)
    last().opens()
    last().says(connectedFrame('c-2'))
    vi.advanceTimersByTime(20_000)
    expect(s.readyState).toBe(BrowserSocket.CLOSED)
    expect(ws.status).toBe('connected')
    expect(ws.connectionId).toBe('c-2')
    expect(dials).toHaveLength(2)
  })
})
