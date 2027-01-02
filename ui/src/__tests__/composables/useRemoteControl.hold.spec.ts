// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-138 P1c (#3604) — the viewer's hold, end to end through the real
// composable: a session whose `rc:session.created` carried `resume_secs` rides
// out the loss of its control socket (its own, or the device's, which the
// server says with `rc:session.detached`), claims the session back with
// `rc:session.rejoin`, and falls back to today's ladder at its deadline or on a
// transport signal, naming what its redial replaces. Without `resume_secs` the
// page is today's, on the wire and off it. Spec §4.5.
//
// The peer is a fake `RTCPeerConnection` and the socket the WS store with its
// I/O stubbed; everything between them is the composable as it ships.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { mount } from '@vue/test-utils'
import { defineComponent, ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import {
  RC_PC_DISCONNECTED_GRACE_MS,
  classifyDegraded,
  friendlyEndReason,
  parseControlInbound,
  useRemoteControl,
} from '@/composables/useRemoteControl'
import { useWsStore } from '@/stores/ws'

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const S1 = '69f0000000000000000000d1'
const S2 = '69f0000000000000000000d2'
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES | RECORD'
/** The spec's numbers (§4.5), pinned here rather than read from the code:
 *  the page gives a held session up `resume_by` plus 5 s, and asks again once
 *  a second while the device has not claimed it. */
const RC_HOLD_GRACE_MS = 5_000
const RC_REJOIN_RETRY_MS = 1_000

class FakeChannel {
  readyState: 'connecting' | 'open' | 'closed' = 'connecting'
  binaryType = 'blob'
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onmessage: ((ev: { data: unknown }) => void) | null = null
  sent: unknown[] = []
  constructor(readonly label: string) {}
  send(d: unknown) {
    this.sent.push(d)
  }
  open() {
    this.readyState = 'open'
    this.onopen?.()
  }
  close() {
    if (this.readyState === 'closed') return
    this.readyState = 'closed'
    this.onclose?.()
  }
  addEventListener() {}
  removeEventListener() {}
}

class FakePc {
  static all: FakePc[] = []
  connectionState = 'new'
  closed = false
  bytes = 0
  channels: FakeChannel[] = []
  onconnectionstatechange: (() => void) | null = null
  ontrack: unknown = null
  onicecandidate: ((ev: { candidate: unknown }) => void) | null = null
  constructor(public config: unknown) {
    FakePc.all.push(this)
  }
  createDataChannel(label: string) {
    const c = new FakeChannel(label)
    this.channels.push(c)
    return c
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
  /** RTP bytes that grow on every read: media is flowing, so the media
   *  watchdog never re-creates the session on its own. */
  async getStats() {
    this.bytes += 10_000
    return new Map([['in', { type: 'inbound-rtp', kind: 'video', bytesReceived: this.bytes, timestamp: Date.now() }]])
  }
  async createOffer() {
    return { type: 'offer', sdp: 'v=0\r\n' }
  }
  async setLocalDescription() {}
  async setRemoteDescription() {}
  async addIceCandidate() {}
  close() {
    this.closed = true
    this.connectionState = 'closed'
  }
  setState(s: string) {
    this.connectionState = s
    this.onconnectionstatechange?.()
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

/** One page: its own store, so a second rig in a test never shares a socket
 *  with the first. */
function makeRig(opts: { external?: boolean } = {}) {
  setActivePinia(createPinia())
  const ws = useWsStore()
  const sent: Msg[] = []
  const dropped: Msg[] = []
  const handlers = new Map<string, Set<(m: any) => void>>()
  // The real `sendRaw` drops what it is given while the socket is not open.
  ws.sendRaw = (m: unknown) => {
    if (ws.status === 'connected') sent.push(m as Msg)
    else dropped.push(m as Msg)
  }
  ws.onRcMessage = (t: string, h: (m: any) => void) => {
    let s = handlers.get(t)
    if (!s) {
      s = new Set()
      handlers.set(t, s)
    }
    s.add(h)
    return () => {
      handlers.get(t)?.delete(h)
    }
  }
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  const posts: Msg[] = []
  globalThis.fetch = vi.fn(async (_url: unknown, init?: RequestInit) => {
    posts.push(JSON.parse(String(init?.body)))
    return {}
  }) as unknown as typeof fetch
  const rc = useRemoteControl(ref(null), { userId: () => null, ...opts })
  return {
    rc,
    ws,
    sent,
    dropped,
    posts,
    deliver(m: Msg) {
      for (const h of [...(handlers.get(m.t) ?? [])]) h(m)
    },
    pc: () => FakePc.all[FakePc.all.length - 1]!,
    control: () => FakePc.all[FakePc.all.length - 1]!.channels.find((c) => c.label === 'control')!,
    sentOf: (t: string) => sent.filter((m) => m.t === t),
    records: (target: string): Msg[] =>
      posts.flatMap((b) => (b.lines as Msg[]).filter((l) => l.target === target).map((l) => ({ ...l, session_id: b.session_id }))),
    /** The page's socket goes down, or comes back as the store brings it back. */
    socket(up: boolean) {
      ws.status = up ? 'connected' : 'disconnected'
      if (up) window.dispatchEvent(new CustomEvent('ws:reconnected'))
    },
  }
}
type Rig = ReturnType<typeof makeRig>

async function flush(ms = 0) {
  await vi.advanceTimersByTimeAsync(ms)
}

/** A live session: requested, created with `created`'s extra fields, offered,
 *  answered and connected, its control channel open. */
async function live(r: Rig, created: Msg = {}, sid = S1) {
  await r.rc.connect(AGENT, PERMS, false, TENANT)
  r.deliver({ t: 'rc:session.created', session_id: sid, agent_id: AGENT, ...created })
  r.deliver({ t: 'rc:ready', session_id: sid })
  await flush()
  r.deliver({ t: 'rc:sdp.answer', session_id: sid, sdp: 'v=0\r\n' })
  await flush()
  r.pc().setState('connected')
  r.control().open()
  await flush(1_000)
  expect(r.rc.phase.value).toBe('connected')
}

/** Frames on the `<video>` path, as the view's frame callback reports them:
 *  one every `every` ms for `ms` ms (`ms` a multiple of `every`). */
async function paint(r: Rig, ms: number, every = 20) {
  for (let t = 0; t < ms; t += every) {
    r.rc.notePaint(performance.now())
    await flush(every)
  }
}

/** The next redial's request, once the ladder has fired it. */
async function nextRequest(r: Rig): Promise<Msg> {
  const before = r.sentOf('rc:session.request').length
  for (let i = 0; i < 40 && r.sentOf('rc:session.request').length === before; i += 1) await flush(250)
  const all = r.sentOf('rc:session.request')
  expect(all.length).toBeGreaterThan(before)
  return all[all.length - 1]!
}

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  // No loopback probe: the page would fetch 127.0.0.1 for a relay.
  localStorage.setItem('roomler-rc-local-relay', '0')
  ;(globalThis as unknown as { RTCPeerConnection: unknown }).RTCPeerConnection = FakePc
  FakePc.all = []
})
afterEach(() => {
  vi.useRealTimers()
  localStorage.clear()
})

describe('FR-138 P1c — hold', () => {
  it('holds through its own socket loss: connected, the same peer and channels, the chip reading server link down', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    const pc = r.pc()
    r.socket(false)
    await flush(10_000)
    expect(r.rc.phase.value).toBe('connected')
    expect(r.rc.sessionHeld.value).toBe(true)
    expect(pc.closed).toBe(false)
    expect(r.control().readyState).toBe('open')
    expect(FakePc.all).toHaveLength(1)
    expect(r.rc.degraded.value).toBe('signalling_offline')
  })

  it('holds through rc:session.detached while its own socket is up, and still says server link down', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    await flush(2_000)
    expect(r.rc.phase.value).toBe('connected')
    expect(r.rc.degraded.value).toBe('signalling_offline')
    expect(r.rc.sessionHeld.value).toBe(true)
    expect(r.pc().closed).toBe(false)
  })

  it('a held session reads live to #3582: a new build gets the banner, never a reload mid-hold', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(1_000)
    expect(r.rc.reloadSurface.state().session).toBe('live')
    expect(r.rc.reloadSurface.holdRedial()).toBeNull()
  })

  it('sends no ICE while it holds: the server cannot route it, and an error back would end the session', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    r.pc().onicecandidate?.({ candidate: { toJSON: () => ({ candidate: 'candidate:1' }) } })
    expect(r.sentOf('rc:ice')).toEqual([])
  })
})

// #5632 — an unlocked computer whose display is off: its last picture is on the
// stage, and the notice over it is the only thing that tells it from a live one.
describe('#5632 — the notice over a picture that may be old', () => {
  const say = (r: Rig, m: Msg) => r.control().onmessage?.({ data: JSON.stringify(m) })
  const dark = (r: Rig, more: Msg = { shown: true }) =>
    say(r, { t: 'rc:media-waiting', for: 'display_wake', waits_ms: 3_600_000, hint: 'off', ...more })
  /** From now on a frame comes only when the cell sends one. */
  const still = () =>
    vi.spyOn(FakePc.prototype, 'getStats').mockImplementation(async function (this: FakePc) {
      return new Map([['in', { type: 'inbound-rtp', kind: 'video', bytesReceived: this.bytes, timestamp: Date.now() }]])
    })
  afterEach(() => {
    vi.restoreAllMocks()
  })

  it('no frame takes it away, however late; "live again" does, with no frame after it', async () => {
    const r = makeRig()
    await live(r)
    still()
    dark(r)
    await flush(2_000)
    dark(r)
    await flush(10_000)
    expect(r.rc.mediaWaiting.value?.shown).toBe(true)
    // Ten seconds after the second word, a slow link brings a frame from before it.
    r.pc().bytes += 10_000
    await flush(3_000)
    expect(r.rc.mediaWaiting.value?.shown, 'an old frame passes for live').toBe(true)
    expect(FakePc.all, 'and the silence is no stall').toHaveLength(1)
    say(r, { t: 'rc:media-live' })
    expect(r.rc.mediaWaiting.value).toBeNull()
  })

  it('a picture that goes on does not take it away either', async () => {
    const r = makeRig()
    await live(r)
    dark(r)
    await flush(15_000)
    expect(r.rc.mediaWaiting.value?.shown).toBe(true)
    r.rc.disconnect()
  })

  it('a wait with no picture ends with its first frame, as before, and not with "live again"', async () => {
    const r = makeRig()
    await live(r)
    still()
    dark(r, {})
    await flush(2_000)
    say(r, { t: 'rc:media-live' })
    expect(r.rc.mediaWaiting.value?.for).toBe('display_wake')
    r.pc().bytes += 10_000
    await flush(2_000)
    expect(r.rc.mediaWaiting.value).toBeNull()
    r.rc.disconnect()
  })

  // The watchdog's own numbers: it asks for a key frame after 6 s without media,
  // and makes the session anew after 10.
  const asks = (r: Rig) => r.control().sent.filter((m) => String(m).includes('rc:keyframe')).length
  /** A session that is up with no picture yet, and told that it may be old. */
  const upWithNoPicture = (r: Rig, sid: string) => {
    r.pc().setState('connected')
    r.control().open()
    dark(r)
    expect(r.rc.sessionId.value).toBe(sid)
  }

  it('once this session has shown a picture, the watch rests under it', async () => {
    const r = makeRig()
    await live(r)
    await flush(2_000)
    still()
    dark(r)
    await flush(60_000)
    expect(asks(r), 'nothing is wrong').toBe(0)
    expect(FakePc.all).toHaveLength(1)
    expect(r.rc.mediaWaiting.value?.shown).toBe(true)
    r.rc.disconnect()
  })

  it('with no picture at all a key frame is asked for, and then a new session', async () => {
    const r = makeRig()
    still()
    await live(r)
    dark(r)
    await flush(6_500)
    expect(asks(r), 'the picture is asked for').toBe(1)
    expect(FakePc.all).toHaveLength(1)
    await flush(6_000)
    expect(r.sentOf('rc:session.request'), 'and then the session is made anew').toHaveLength(2)
    r.rc.disconnect()
  })

  it('a picture that the key frame brings ends it: nothing is made anew', async () => {
    const r = makeRig()
    still()
    await live(r)
    dark(r)
    await flush(6_500)
    expect(asks(r)).toBe(1)
    r.pc().bytes += 10_000
    await flush(60_000)
    expect(asks(r)).toBe(1)
    expect(FakePc.all).toHaveLength(1)
    expect(r.rc.mediaWaiting.value?.shown).toBe(true)
    r.rc.disconnect()
  })

  it('a wait with no picture starts the ladder of the redials again, as before; this notice does not', async () => {
    const r = makeRig()
    still()
    await live(r)
    await flush(12_000)
    await nextRequest(r)
    const sid = S2
    r.deliver({ t: 'rc:session.created', session_id: sid, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id: sid })
    await flush()
    r.deliver({ t: 'rc:sdp.answer', session_id: sid, sdp: 'v=0\r\n' })
    await flush()
    upWithNoPicture(r, sid)
    expect(r.rc.reconnectAttempt.value).toBeGreaterThan(0)
    dark(r, {})
    expect(r.rc.reconnectAttempt.value).toBe(0)
    r.rc.disconnect()
  })

  it('ten sessions in a row without one: each waits longer than the last, up to 8 s, and no network is blamed', async () => {
    const r = makeRig()
    const at: Record<string, number[]> = { 'rc:terminate': [], 'rc:session.request': [] }
    const send = r.ws.sendRaw
    r.ws.sendRaw = (m: unknown) => {
      at[(m as Msg).t]?.push(Date.now())
      send(m)
    }
    still()
    await live(r)
    dark(r)
    for (let n = 2; n <= 10; n += 1) {
      for (let i = 0; i < 100 && at['rc:session.request']!.length < n; i += 1) await flush(250)
      expect(r.rc.notice.value, `before session ${n}`).toBeNull()
      const sid = `${S1.slice(0, -2)}${(0xd0 + n).toString(16)}`
      r.deliver({ t: 'rc:session.created', session_id: sid, agent_id: AGENT })
      r.deliver({ t: 'rc:ready', session_id: sid })
      await flush()
      r.deliver({ t: 'rc:sdp.answer', session_id: sid, sdp: 'v=0\r\n' })
      await flush()
      upWithNoPicture(r, sid)
    }
    const waited = at['rc:session.request']!.slice(1).map((t, i) => t - at['rc:terminate']![i]!)
    expect(waited).toEqual([250, 500, 1000, 2000, 4000, 8000, 8000, 8000, 8000])
    // The picture came at last, so the next trouble begins at the ladder's foot.
    r.pc().bytes += 10_000
    await flush(2_000)
    expect(r.rc.reconnectAttempt.value).toBe(0)
    r.rc.disconnect()
  })

  it('it ends with the session, and the next one says it again', async () => {
    const r = makeRig()
    await live(r)
    dark(r)
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'agent_disconnect' })
    await nextRequest(r)
    expect(r.rc.mediaWaiting.value).toBeNull()
    r.deliver({ t: 'rc:session.created', session_id: S2, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id: S2 })
    await flush()
    r.deliver({ t: 'rc:sdp.answer', session_id: S2, sdp: 'v=0\r\n' })
    await flush()
    r.pc().setState('connected')
    r.control().open()
    dark(r)
    await flush(5_000)
    expect(r.rc.mediaWaiting.value?.shown).toBe(true)
    r.rc.disconnect()
  })
})

describe('#5012 — a candidate never overtakes the offer', () => {
  const candidate = (n: number) => ({ candidate: { toJSON: () => ({ candidate: `candidate:${n}` }) } })
  const order = (r: Rig) =>
    r.sent.filter((m) => m.t === 'rc:sdp.offer' || m.t === 'rc:ice').map((m) => (m.t === 'rc:ice' ? m.candidate.candidate : 'offer'))

  /** A peer whose `setLocalDescription` gathers two candidates before it
   *  resolves, as a browser's may. */
  function gathersEarly() {
    vi.spyOn(FakePc.prototype, 'setLocalDescription').mockImplementation(async function (this: FakePc) {
      this.onicecandidate?.(candidate(1))
      this.onicecandidate?.(candidate(2))
    })
  }
  afterEach(() => {
    vi.restoreAllMocks()
  })

  it('what is gathered while the offer is being made goes out behind it, in order; the rest at once', async () => {
    gathersEarly()
    const r = makeRig()
    await live(r)
    expect(order(r)).toEqual(['offer', 'candidate:1', 'candidate:2'])
    r.pc().onicecandidate?.(candidate(3))
    expect(order(r)).toEqual(['offer', 'candidate:1', 'candidate:2', 'candidate:3'])
  })

  it('an attempt whose offer never went sends none of them, and the next attempt only its own', async () => {
    const r = makeRig()
    let old: FakePc | null = null
    vi.spyOn(FakePc.prototype, 'setLocalDescription').mockImplementationOnce(async function (this: FakePc) {
      old = this
      this.onicecandidate?.(candidate(1))
      throw new Error('no local description')
    })
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id: S1 })
    await flush()
    expect(order(r)).toEqual([])
    await live(r, {}, S2)
    old!.onicecandidate?.(candidate(9))
    r.pc().onicecandidate?.(candidate(2))
    expect(order(r)).toEqual(['offer', 'candidate:2'])
  })
})

describe('FR-138 P1c — rejoin', () => {
  it('rejoins the moment its socket is back; rc:session.resumed clears the chip, and no new attempt starts', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(3_000)
    expect(r.sentOf('rc:session.rejoin')).toEqual([])
    r.socket(true)
    expect(r.sentOf('rc:session.rejoin')).toEqual([{ t: 'rc:session.rejoin', session_id: S1 }])
    r.deliver({ t: 'rc:session.resumed', session_id: S1 })
    expect(r.rc.sessionHeld.value).toBe(false)
    await flush(1_000)
    expect(r.rc.degraded.value).toBeNull()
    expect(r.rc.phase.value).toBe('connected')
    expect(r.sentOf('rc:session.request')).toHaveLength(1)
    expect(FakePc.all).toHaveLength(1)
  })

  it('a rejoin answered rc:session.detached asks again once a second, until it is answered', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(2_000)
    r.socket(true)
    expect(r.sentOf('rc:session.rejoin')).toHaveLength(1)
    for (let i = 2; i <= 4; i += 1) {
      r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 50_000 })
      await flush(RC_REJOIN_RETRY_MS - 1)
      expect(r.sentOf('rc:session.rejoin')).toHaveLength(i - 1)
      await flush(1)
      expect(r.sentOf('rc:session.rejoin')).toHaveLength(i)
    }
    r.deliver({ t: 'rc:session.resumed', session_id: S1 })
    await flush(10_000)
    expect(r.sentOf('rc:session.rejoin')).toHaveLength(4)
    expect(r.rc.sessionHeld.value).toBe(false)
  })

  it('a rejoin answered rc:terminate with a retryable reason starts today\'s ladder, and the redial names the session it replaces', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    const held = r.pc()
    r.socket(false)
    await flush(2_000)
    r.socket(true)
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'agent_disconnect' })
    expect(r.rc.phase.value).toBe('reconnecting')
    expect(held.closed).toBe(true)
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
    expect(req.agent_id).toBe(AGENT)
  })

  it('a rejoin answered rc:terminate with a deliberate reason closes, says why, and redials nothing', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(2_000)
    r.socket(true)
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'admin_terminated' })
    expect(r.rc.phase.value).toBe('closed')
    expect(r.rc.error.value).toBe(friendlyEndReason('admin_terminated'))
    expect(r.rc.error.value).not.toBeNull()
    await flush(30_000)
    expect(r.sentOf('rc:session.request')).toHaveLength(1)
  })

  it('an rc:error while it holds is the server refusing the rejoin: it redials, naming what it replaces', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(1_000)
    r.socket(true)
    r.deliver({ t: 'rc:error', code: 'session_not_found', message: 'no such session' })
    expect(r.rc.phase.value).toBe('reconnecting')
    expect(r.rc.error.value).toBeNull()
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
  })
})

describe('FR-138 P1c — fall back', () => {
  it('with no resume_by at all: its socket\'s loss + resume_secs + 5 s, then the peer is closed and the ladder starts', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    const held = r.pc()
    r.socket(false)
    await flush(60_000 + RC_HOLD_GRACE_MS - 100)
    expect(r.rc.phase.value).toBe('connected')
    expect(held.closed).toBe(false)
    await flush(200)
    expect(r.rc.phase.value).toBe('reconnecting')
    expect(held.closed).toBe(true)
    r.socket(true)
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
  })

  it('the deadline from resume_by is skew-safe: a browser an hour BEHIND the server holds resume_secs + 5 s, not an hour', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    const serverNow = Date.now() + 3_600_000
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: serverNow + 60_000 })
    await flush(60_000 + RC_HOLD_GRACE_MS - 100)
    expect(r.rc.phase.value).toBe('connected')
    await flush(200)
    expect(r.rc.phase.value).toBe('reconnecting')
  })

  it('…and a browser an hour AHEAD reads the deadline as past: it gives the session up after the grace alone', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    const serverNow = Date.now() - 3_600_000
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: serverNow + 60_000 })
    await flush(RC_HOLD_GRACE_MS - 100)
    expect(r.rc.phase.value).toBe('connected')
    await flush(200)
    expect(r.rc.phase.value).toBe('reconnecting')
  })

  it('a transport signal during the hold keeps today\'s meaning: the peer failed, so it redials, naming what it replaces', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(1_000)
    r.pc().setState('failed')
    expect(r.rc.phase.value).toBe('reconnecting')
    // The best-effort hangup went into a dead socket, as it does today.
    expect(r.dropped.filter((m) => m.t === 'rc:terminate')).toEqual([
      { t: 'rc:terminate', session_id: S1, reason: 'controller_hangup', limit: 'redial' },
    ])
    r.socket(true)
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
    expect(r.rc.sessionHeld.value).toBe(false)
  })

  it('a peer sitting disconnected past its grace during the hold redials as today (the derp case)', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    r.pc().setState('disconnected')
    await flush(RC_PC_DISCONNECTED_GRACE_MS + 10)
    expect(r.rc.phase.value).toBe('reconnecting')
    r.socket(true)
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
  })

  it('the replaced id is kept until a request is answered, then dropped', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.pc().setState('failed')
    const first = await nextRequest(r)
    expect(first.replaces).toBe(S1)
    // Unanswered: the next attempt names it again.
    const second = await nextRequest(r)
    expect(second.replaces).toBe(S1)
    // Answered with a session this page never held: nothing to replace next.
    r.deliver({ t: 'rc:session.created', session_id: S2, agent_id: AGENT })
    r.deliver({ t: 'rc:terminate', session_id: S2, reason: 'agent_disconnect' })
    const third = await nextRequest(r)
    expect(third.replaces).toBeUndefined()
  })

  it('a redial a reload takes over carries what it replaces to the next page load', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    r.pc().setState('failed')
    expect(r.rc.phase.value).toBe('reconnecting')
    const args = r.rc.reloadSurface.holdRedial()
    expect(args).toEqual({ agentId: AGENT, permissions: PERMS, orgId: TENANT, replaces: S1 })
    // The next page load resumes through the redial's own ladder.
    const next = makeRig()
    next.rc.resumeAfterReload(args!)
    const req = await nextRequest(next)
    expect(req.replaces).toBe(S1)
  })
})

describe('FR-138 D5 — no hangup before the redial of a session the server says is detached', () => {
  // D5 = A (the operator, 2026-11-11). The device is away, so the session
  // ended on its side, and the redial's `replaces` records that
  // (`agent_disconnect`, inferred). A hangup sent first, over this page's own
  // socket, wrote `controller_hangup` for a session nobody hung up (#3604,
  // AC4 cell (d)).
  const hangups = (r: Rig) => [...r.sent, ...r.dropped].filter((m) => m.t === 'rc:terminate')
  const HANGUP = { t: 'rc:terminate', session_id: S1, reason: 'controller_hangup' }
  /** #4853 — the redial's own, which says that nobody hung up. */
  const REDIAL = { ...HANGUP, limit: 'redial' }

  it('the device closes its kept peer at its deadline: no rc:terminate, and the redial names what it replaces', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    await flush(2_000)
    r.control().close()
    expect(r.rc.phase.value).toBe('reconnecting')
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
    expect(hangups(r)).toEqual([])
  })

  it('…nor when the peer fails during the gap', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    await flush(2_000)
    r.pc().setState('failed')
    expect(r.rc.phase.value).toBe('reconnecting')
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
    expect(hangups(r)).toEqual([])
  })

  it('…nor at the page\'s own deadline, resume_by + 5 s', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    await flush(60_000 + RC_HOLD_GRACE_MS + 100)
    expect(r.rc.phase.value).toBe('reconnecting')
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
    expect(hangups(r)).toEqual([])
  })

  it('a rejoin answered rc:session.detached counts the same: the page\'s own socket was back first', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(2_000)
    r.socket(true)
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 50_000 })
    await flush(500)
    r.control().close()
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
    expect(hangups(r)).toEqual([])
  })

  it('the person\'s own Disconnect during the gap still says controller_hangup', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    await flush(1_000)
    r.rc.disconnect()
    expect(hangups(r)).toEqual([HANGUP])
  })

  it('once the device has claimed it back (rc:session.resumed), a transport signal sends the hangup as today', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    await flush(1_000)
    r.deliver({ t: 'rc:session.resumed', session_id: S1 })
    r.pc().setState('failed')
    expect(hangups(r)).toEqual([REDIAL])
  })

  it('a session the server never said is detached keeps today\'s hangup: its device is connected, and the hangup frees its place now', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.pc().setState('failed')
    expect(hangups(r)).toEqual([REDIAL])
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
  })
})

describe('#4853 — only the redial\'s hang-up says it is one', () => {
  // A device whose lock waits for a lost controller must not take the redial's
  // hang-up for the person's own, nor the person's own for a redial.
  const hangups = (r: Rig) => [...r.sent, ...r.dropped].filter((m) => m.t === 'rc:terminate')
  const HANGUP = { t: 'rc:terminate', session_id: S1, reason: 'controller_hangup' }
  const REDIAL = { ...HANGUP, limit: 'redial' }

  it.each<[string, (r: Rig) => void]>([
    ['a peer that failed', (r) => r.pc().setState('failed')],
    ['a peer lost past its grace', (r) => r.pc().setState('disconnected')],
    ['a control channel that closed', (r) => r.control().close()],
  ])('%s: the redial says so', async (_, lose) => {
    const r = makeRig()
    await live(r)
    lose(r)
    for (let ms = 0; ms <= RC_PC_DISCONNECTED_GRACE_MS && r.rc.phase.value !== 'reconnecting'; ms += 100) await flush(100)
    expect(r.rc.phase.value).toBe('reconnecting')
    expect(hangups(r)).toEqual([REDIAL])
  })

  it('the person\'s Disconnect is a plain hang-up', async () => {
    const r = makeRig()
    await live(r)
    r.rc.disconnect()
    expect(hangups(r)).toEqual([HANGUP])
  })

  it('…and so is the one that ends a redial: the session it had asked for is hung up for good', async () => {
    const r = makeRig()
    await live(r)
    r.pc().setState('failed')
    await nextRequest(r)
    r.deliver({ t: 'rc:session.created', session_id: S2, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id: S2 })
    await flush()
    r.rc.disconnect()
    expect(hangups(r)).toEqual([REDIAL, { ...HANGUP, session_id: S2 }])
  })

  it('leaving the page hangs up as the person\'s Disconnect does', async () => {
    let r: Rig | null = null
    const page = mount(
      defineComponent({
        setup() {
          r = makeRig()
          return () => null
        },
      }),
    )
    await live(r!)
    page.unmount()
    expect(hangups(r!)).toEqual([HANGUP])
  })

  it('a Connect the person pressed over a live session never says it redials', async () => {
    const r = makeRig()
    await live(r)
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    await flush(1_000)
    // A session the server opened for the request before it is given back.
    r.deliver({ t: 'rc:session.created', session_id: S2, agent_id: 'another-agent' })
    await flush()
    expect(hangups(r).filter((m) => m.limit !== undefined)).toEqual([])
  })

  it('an older device that passes the word on in rc:ended: the session closes as any hang-up, and no text names it', async () => {
    const said = async (ended: Msg) => {
      const r = makeRig()
      await live(r, { resume_secs: 60 })
      r.control().onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'controller_hangup', ...ended }) })
      await flush()
      return [r.rc.phase.value, r.rc.endedBy.value, r.rc.error.value, r.rc.notice.value]
    }
    expect(await said({ limit: 'redial' })).toEqual(await said({}))
  })
})

describe('FR-138 P1c — rc:ended on the control channel', () => {
  it('the person at the device ended it during the gap: closed as host_disconnect is, no ladder, the replay arguments dropped', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(1_000)
    r.control().onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'host_disconnect' }) })
    expect(r.rc.phase.value).toBe('closed')
    expect(r.rc.endedBy.value).toBe('host')
    expect(r.rc.reloadSurface.resumeArgs()).toBeNull()
    expect(r.pc().closed).toBe(true)
    r.socket(true)
    await flush(30_000)
    expect(r.sentOf('rc:session.request')).toHaveLength(1)
    expect(r.sentOf('rc:session.rejoin')).toEqual([])
  })

  it('a retryable end said by the device (a refused claim) starts today\'s ladder, naming what it replaces', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    r.control().onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'agent_disconnect' }) })
    expect(r.rc.phase.value).toBe('reconnecting')
    expect(r.rc.endedBy.value).toBeNull()
    expect(r.rc.error.value).toBeNull()
    r.socket(true)
    const req = await nextRequest(r)
    expect(req.replaces).toBe(S1)
  })

  it('a final end said by the device (a kick) closes with its sentence, no ladder, the replay arguments dropped', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.control().onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'admin_terminated' }) })
    expect(r.rc.phase.value).toBe('closed')
    expect(r.rc.endedBy.value).toBeNull()
    expect(r.rc.error.value).toBe(friendlyEndReason('admin_terminated'))
    expect(r.rc.reloadSurface.resumeArgs()).toBeNull()
    await flush(30_000)
    expect(r.sentOf('rc:session.request')).toHaveLength(1)
  })

  it('the organization\'s maximum length, said by the device, is final and says so', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.control().onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'idle_timeout', limit: 'max_duration' }) })
    expect(r.rc.phase.value).toBe('closed')
    expect(r.rc.error.value).toBe(friendlyEndReason('idle_timeout', 'max_duration'))
    await flush(30_000)
    expect(r.sentOf('rc:session.request')).toHaveLength(1)
  })

  it('rc:ended then rc:terminate for the same session is one end: the first wins, the second does nothing', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.control().onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'host_disconnect' }) })
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'admin_terminated' })
    expect(r.rc.phase.value).toBe('closed')
    expect(r.rc.endedBy.value).toBe('host')
    expect(r.rc.error.value).toBeNull()
  })

  it('rc:terminate then rc:ended for the same session is one end too: a late retryable rc:ended starts no ladder', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    const control = r.control()
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'admin_terminated' })
    control.onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'agent_disconnect' }) })
    expect(r.rc.phase.value).toBe('closed')
    expect(r.rc.error.value).toBe(friendlyEndReason('admin_terminated'))
    await flush(30_000)
    expect(r.sentOf('rc:session.request')).toHaveLength(1)
  })

  it('a late rc:ended from a peer the page has replaced ends nothing', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    const oldControl = r.control()
    r.pc().setState('failed')
    await nextRequest(r)
    r.deliver({ t: 'rc:session.created', session_id: S2, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id: S2 })
    await flush()
    r.deliver({ t: 'rc:sdp.answer', session_id: S2, sdp: 'v=0\r\n' })
    await flush()
    r.pc().setState('connected')
    expect(r.rc.phase.value).toBe('connected')
    oldControl.onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'host_disconnect' }) })
    expect(r.rc.phase.value).toBe('connected')
    expect(r.rc.endedBy.value).toBeNull()
  })

  it('the device\'s idle limit says so, and is no more retried than the server\'s idle end', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    r.control().onmessage?.({ data: JSON.stringify({ t: 'rc:ended', reason: 'idle_timeout', limit: 'idle' }) })
    expect(r.rc.phase.value).toBe('closed')
    expect(r.rc.endedBy.value).toBeNull()
    expect(r.rc.error.value).toBe(friendlyEndReason('idle_timeout', 'idle'))
    await flush(30_000)
    expect(r.sentOf('rc:session.request')).toHaveLength(1)
  })
})

describe('FR-138 P1c — rc.resume, a record of its own', () => {
  it('resumed: v, outcome, gap_ms across the cut, ws_down_ms, filed under the held session; no rc.connect for a resume', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    await paint(r, 200)
    const connectBefore = r.records('rc.connect').length
    r.socket(false)
    await paint(r, 3_000)
    r.socket(true)
    await paint(r, 400)
    r.deliver({ t: 'rc:session.resumed', session_id: S1 })
    const rec = r.records('rc.resume')
    expect(rec).toHaveLength(1)
    expect(rec[0]!.session_id).toBe(S1)
    expect(rec[0]!.level).toBe('INFO')
    expect(rec[0]!.fields).toMatchObject({
      v: 1,
      outcome: 'resumed',
      gap_open: false,
      ws_down_ms: 3_000,
      held_ms: 3_400,
      agent_id: AGENT,
      hidden: false,
    })
    // Frames every 20 ms straight through the cut: the gap is one of them.
    expect(rec[0]!.fields.gap_ms).toBe(20)
    expect(r.records('rc.connect')).toHaveLength(connectBefore)
  })

  it('a frozen picture across the cut is what gap_ms reads', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    await paint(r, 100)
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    await flush(2_436)
    await paint(r, 100)
    r.deliver({ t: 'rc:session.resumed', session_id: S1 })
    const f = r.records('rc.resume')[0]!.fields
    expect(f.gap_open).toBe(false)
    expect(f.gap_ms).toBeGreaterThanOrEqual(2_436)
    expect(f.gap_ms).toBeLessThan(2_436 + 40)
  })

  it('ended, with the server\'s reason', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(500)
    r.socket(true)
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'agent_disconnect' })
    const ended = r.records('rc.resume')
    expect(ended.map((x) => [x.fields.outcome, x.fields.reason])).toEqual([['ended', 'agent_disconnect']])
    expect(ended[0]!.level).toBe('WARN')
  })

  it('expired at the deadline, its socket down the whole time', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(65_100)
    const expired = r.records('rc.resume')
    expect(expired.map((x) => x.fields.outcome)).toEqual(['expired'])
    expect(expired[0]!.fields.ws_down_ms).toBe(65_000)
    expect(expired[0]!.fields.held_ms).toBe(65_000)
  })

  it('a peer that fails during the hold ends it as transport', async () => {
    const r = makeRig()
    await live(r, { resume_secs: 60 })
    r.socket(false)
    await flush(700)
    r.pc().setState('failed')
    expect(r.records('rc.resume').map((x) => [x.fields.outcome, x.fields.reason])).toEqual([['ended', 'transport']])
  })
})

describe('FR-138 P1c — without resume_secs, the page is today\'s', () => {
  it('no rejoin, rc:session.detached ignored, no rc.resume, and the redial\'s request is the same as master\'s', async () => {
    const r = makeRig()
    await live(r, {})
    const first = r.sentOf('rc:session.request')[0]!
    r.deliver({ t: 'rc:session.detached', session_id: S1, resume_by: Date.now() + 60_000 })
    await flush(2_000)
    expect(r.rc.degraded.value).toBeNull()
    r.socket(false)
    await flush(5_000)
    expect(r.rc.degraded.value).toBe('signalling_offline')
    r.socket(true)
    await flush(70_000)
    expect(r.sentOf('rc:session.rejoin')).toEqual([])
    expect(r.rc.phase.value).toBe('connected')
    r.pc().setState('failed')
    const redial = await nextRequest(r)
    expect(Object.keys(redial).sort()).toEqual(Object.keys(first).sort())
    expect(redial).toEqual(first)
    expect('replaces' in redial).toBe(false)
    expect(r.records('rc.resume')).toEqual([])
  })

  it('a resume_secs of 0 or of no number is no window', async () => {
    for (const resume_secs of [0, '60', -1]) {
      const r = makeRig()
      await live(r, { resume_secs })
      r.socket(false)
      await flush(1_000)
      r.socket(true)
      expect(r.sentOf('rc:session.rejoin')).toEqual([])
      r.rc.disconnect()
    }
  })
})

describe('#2781 — a device with no network path', () => {
  const OFF = friendlyEndReason('error', 'no_path_mesh_off')
  const requests = (r: Rig) => r.sentOf('rc:session.request').length
  const sid = (n: number) => n.toString(16).padStart(24, '0')

  /** The request in flight, created, offered and answered, never connected. */
  async function answered(r: Rig) {
    const session_id = sid(requests(r))
    r.deliver({ t: 'rc:session.created', session_id, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id })
    await flush()
    r.deliver({ t: 'rc:sdp.answer', session_id, sdp: 'v=0\r\n' })
    await flush()
    expect(r.rc.phase.value).toBe('negotiating')
  }
  /** The request in flight ends as a device behind a blocked network ends it. */
  async function noPath(r: Rig, limit = 'no_path_mesh_off') {
    await answered(r)
    await flush(8_500)
    r.deliver({ t: 'rc:terminate', session_id: sid(requests(r)), reason: 'error', limit })
    await flush()
  }
  /** A connect that never stood, past its quick second try: the page waits
   *  for its third, which a verdict makes the last. */
  async function twoVerdicts(r: Rig, limit?: string) {
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    await noPath(r, limit)
    await flush(6_000)
    expect(requests(r)).toBe(2)
    await noPath(r, limit)
    expect(r.rc.phase.value).toBe('reconnecting')
  }
  /** `ms` of a device that gives every request that verdict. */
  async function blockedFor(r: Rig, ms: number) {
    const until = Date.now() + ms
    let seen = requests(r)
    while (Date.now() < until) {
      await flush(250)
      if (requests(r) === seen) continue
      seen = requests(r)
      await noPath(r)
    }
  }

  it('asks again after 5 s and after 30 s more, says why meanwhile, and ends on the third verdict', async () => {
    const r = makeRig()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    await noPath(r)
    // The person reads why at once, though the page is not done.
    expect(r.rc.phase.value).toBe('reconnecting')
    expect(r.rc.notice.value).toBe(OFF)
    expect(r.rc.noPathRetrying.value).toBe(true)
    // A network still coming up: the second try is quick.
    await flush(4_000)
    expect(requests(r)).toBe(1)
    await flush(2_000)
    expect(requests(r)).toBe(2)
    await noPath(r)
    expect(r.rc.phase.value).toBe('reconnecting')
    expect(r.rc.notice.value).toBe(OFF)
    // One fault of half a minute must not give all three verdicts.
    await flush(29_000)
    expect(requests(r)).toBe(2)
    await flush(2_000)
    expect(requests(r)).toBe(3)
    await noPath(r)
    expect(r.rc.phase.value).toBe('closed')
    expect(r.rc.endedBy.value).toBe('no_path')
    expect(r.rc.error.value).toBe(OFF)
    expect(r.rc.notice.value).toBeNull()
    expect(r.rc.noPathRetrying.value).toBe(false)
    // An error in flight as it ended does not start it again.
    r.deliver({ t: 'rc:error', code: 'session_not_found', session_id: sid(3), message: 'gone' })
    await flush(600_000)
    expect(requests(r)).toBe(3)
    expect(r.rc.error.value).toBe(OFF)
    // The person's button: a new request, and the notice goes.
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    expect(requests(r)).toBe(4)
    expect(r.rc.endedBy.value).toBeNull()
  })

  it.each([2, 3])('a road that is back by try %i connects, with no click', async (n) => {
    const r = makeRig()
    if (n === 3) await twoVerdicts(r, 'no_path')
    else {
      await r.rc.connect(AGENT, PERMS, false, TENANT)
      await noPath(r, 'no_path')
    }
    await flush(n === 3 ? 31_000 : 6_000)
    expect(requests(r)).toBe(n)
    await answered(r)
    r.pc().setState('connected')
    expect(r.rc.phase.value).toBe('connected')
    expect(r.rc.notice.value).toBeNull()
    expect(r.rc.noPathRetrying.value).toBe(false)
  })

  // The pixels of this session ride the `<video>` element, which marks no
  // first frame: that it once CONNECTED is what counts.
  it('never ends a session that once connected: it says why, slows down, and comes back by itself', async () => {
    const r = makeRig()
    await live(r)
    await paint(r, 1_000)
    // The device's network flips: its control socket drops, and is back 2 s on.
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'agent_disconnect' })
    await nextRequest(r)
    await noPath(r)
    expect(r.rc.phase.value).toBe('reconnecting')
    expect(r.rc.notice.value).toBe(OFF)
    // The next try is quick: a short fault is over by then.
    await flush(2_500)
    expect(requests(r)).toBe(3)
    await noPath(r)
    await blockedFor(r, 600_000)
    expect(r.rc.phase.value).toBe('reconnecting')
    expect(r.rc.notice.value).toBe(OFF)
    // A verdict 8.5 s after each request, then half a minute.
    expect(requests(r)).toBeGreaterThanOrEqual(15)
    expect(requests(r)).toBeLessThanOrEqual(20)
    // The road is back: the next try connects.
    const before = requests(r)
    while (requests(r) === before) await flush(1_000)
    await answered(r)
    r.pc().setState('connected')
    expect(r.rc.phase.value).toBe('connected')
    expect(r.rc.notice.value).toBeNull()
    r.rc.disconnect()
  })

  // The road is back right after a verdict at worst, and only the next try
  // finds it: no verdict may cost more than half a minute, however many came.
  it('a session that worked asks again within half a minute of every verdict', async () => {
    const r = makeRig()
    await live(r)
    await paint(r, 1_000)
    r.pc().setState('failed')
    await nextRequest(r)
    const waits: number[] = []
    for (let run = 1; run <= 10; run += 1) {
      await noPath(r)
      const said = Date.now()
      const before = requests(r)
      while (requests(r) === before && Date.now() - said < 600_000) await flush(250)
      waits.push(Date.now() - said)
    }
    expect(Math.max(...waits.slice(0, 2))).toBeLessThanOrEqual(2_000)
    expect(Math.min(...waits.slice(2))).toBeGreaterThanOrEqual(29_000)
    expect(Math.max(...waits)).toBeLessThanOrEqual(31_000)
    r.rc.disconnect()
  })

  // A verdict comes from a computer that is awake. The view shows what the
  // redial keeps, so the sleep notice goes with the first one.
  it('a verdict ends the sleep notice of the session before it', async () => {
    const r = makeRig()
    await live(r)
    await paint(r, 1_000)
    r.control().onmessage?.({
      data: JSON.stringify({ t: 'rc:media-waiting', for: 'host_sleep', waits_ms: 60_000, hint: '' }),
    })
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'agent_disconnect' })
    await nextRequest(r)
    // Nothing heard from it yet: the page goes on saying that it sleeps.
    expect(r.rc.mediaWaiting.value?.for).toBe('host_sleep')
    await noPath(r)
    expect(r.rc.noPathRetrying.value).toBe(true)
    expect(r.rc.mediaWaiting.value).toBeNull()
    r.rc.disconnect()
  })

  it('counts verdicts in a row only: any other end of an attempt starts over', async () => {
    const r = makeRig()
    await twoVerdicts(r)
    await flush(31_000)
    // The device's own network moves: this attempt ends without a verdict.
    await answered(r)
    r.deliver({ t: 'rc:terminate', session_id: sid(3), reason: 'agent_disconnect' })
    expect(r.rc.noPathRetrying.value).toBe(false)
    expect(r.rc.notice.value).toBeNull()
    await nextRequest(r)
    await noPath(r)
    expect(r.rc.phase.value).toBe('reconnecting')
    await flush(6_000)
    expect(requests(r)).toBe(5)
    await noPath(r)
    expect(r.rc.phase.value).toBe('reconnecting')
    await flush(31_000)
    expect(requests(r)).toBe(6)
    await noPath(r)
    expect(r.rc.phase.value).toBe('closed')
  })

  it('this page\'s own network changed: it asks at once, and the count starts over', async () => {
    const r = makeRig()
    await twoVerdicts(r)
    r.socket(false)
    await flush(3_000)
    r.socket(true)
    await flush()
    expect(requests(r)).toBe(3)
    await noPath(r)
    expect(r.rc.phase.value).toBe('reconnecting')
    r.rc.disconnect()
  })

  it('the person need not wait: Try again asks at once, and the count starts over', async () => {
    const r = makeRig()
    await twoVerdicts(r)
    r.rc.retryNow()
    await flush()
    expect(requests(r)).toBe(3)
    expect(r.rc.notice.value).toBeNull()
    // In flight, a second click asks nothing.
    r.rc.retryNow()
    await flush()
    expect(requests(r)).toBe(3)
    await noPath(r)
    expect(r.rc.phase.value).toBe('reconnecting')
    await flush(6_000)
    expect(requests(r)).toBe(4)
    r.rc.disconnect()
  })

  it('a reload that took the redial and gave it back leaves the wait as it was', async () => {
    const r = makeRig()
    await twoVerdicts(r)
    expect(r.rc.reloadSurface.holdRedial()).not.toBeNull()
    r.rc.reloadSurface.releaseRedial()
    expect(r.rc.notice.value).toBe(OFF)
    await flush(29_000)
    expect(requests(r)).toBe(2)
    await flush(2_000)
    expect(requests(r)).toBe(3)
    await noPath(r)
    expect(r.rc.phase.value).toBe('closed')
  })

  it.each(['no_path_mesh_off', 'no_path'])('an external session takes no second try, and reads the cause alone (%s)', async (limit) => {
    const r = makeRig({ external: true })
    const appKey = new Uint8Array(32).fill(7)
    await r.rc.connectExternal({ connectCode: 'ABCD', attemptId: 'a1', appKey })
    r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'error', limit })
    expect(appKey.every((b) => b === 0)).toBe(true)
    await flush(120_000)
    expect(r.sentOf('rc:extauth.session')).toHaveLength(1)
    expect(r.rc.phase.value).toBe('closed')
    expect(r.rc.endedBy.value).toBe('no_path')
    expect(r.rc.error.value).toBe("This device can't reach a relay server: its network seems to block them.")
  })

  it('a server that drops the word leaves a plain error, asked again as before', async () => {
    const r = makeRig()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    await answered(r)
    r.deliver({ t: 'rc:terminate', session_id: sid(1), reason: 'error' })
    await flush(1_000)
    expect(requests(r)).toBe(2)
    expect(r.rc.endedBy.value).toBeNull()
    expect(r.rc.notice.value).toBeNull()
    r.rc.disconnect()
  })
})

// `connectExternal`: "when it ends, its key is zeroed". Every road to an end.
describe('FR-52 P4e — an external session\'s login ends with it', () => {
  const terminate = (r: Rig, m: Msg) => r.deliver({ t: 'rc:terminate', session_id: S1, ...m })
  const ended = (r: Rig, m: Msg) => r.control().onmessage?.({ data: JSON.stringify({ t: 'rc:ended', ...m }) })
  const ends: [string, (r: Rig) => void, string][] = [
    ['no network path', (r) => terminate(r, { reason: 'error', limit: 'no_path_mesh_off' }), 'closed'],
    ['the person at the device', (r) => terminate(r, { reason: 'host_disconnect' }), 'closed'],
    ['the time limit', (r) => terminate(r, { reason: 'idle_timeout', limit: 'max_duration' }), 'closed'],
    ['the person at the device, said by the device', (r) => ended(r, { reason: 'host_disconnect' }), 'closed'],
    ['the time limit, said by the device', (r) => ended(r, { reason: 'idle_timeout', limit: 'max_duration' }), 'closed'],
    ['a peer that closed', (r) => r.pc().setState('closed'), 'closed'],
    ['a device that went away', (r) => terminate(r, { reason: 'agent_disconnect' }), 'error'],
    ['a peer that failed', (r) => r.pc().setState('failed'), 'error'],
    ['the viewer\'s own hangup', (r) => r.rc.disconnect(), 'closed'],
  ]
  it.each(ends)('%s: the key is zeroed', async (_what, end, phase) => {
    const r = makeRig({ external: true })
    const appKey = new Uint8Array(32).fill(7)
    await r.rc.connectExternal({ connectCode: 'ABCD', attemptId: 'a1', appKey })
    r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
    await flush()
    r.pc().setState('connected')
    r.control().open()
    await flush(1_000)
    expect(r.rc.phase.value).toBe('connected')
    // In use while the session stands.
    expect(appKey.every((b) => b === 7)).toBe(true)
    end(r)
    expect(r.rc.phase.value).toBe(phase)
    expect(appKey.every((b) => b === 0)).toBe(true)
    r.rc.disconnect()
  })
})

describe('FR-138 P1c — the pure pieces the page reads', () => {
  it('classifyDegraded: a held session reads server link down while its socket is up; the priorities stand', () => {
    expect(classifyDegraded({ pcState: 'connected', wsConnected: true, stallTicks: 0, held: true })).toBe('signalling_offline')
    expect(classifyDegraded({ pcState: 'connected', wsConnected: true, stallTicks: 0, held: false })).toBeNull()
    expect(classifyDegraded({ pcState: 'connected', wsConnected: true, stallTicks: 0 })).toBeNull()
    expect(classifyDegraded({ pcState: 'disconnected', wsConnected: true, stallTicks: 0, held: true })).toBe('transport_unstable')
    expect(classifyDegraded({ pcState: 'connected', wsConnected: true, stallTicks: 6, held: true })).toBe('media_stalled')
  })

  it('parseControlInbound reads rc:ended, its reason and its limit', () => {
    expect(parseControlInbound(JSON.stringify({ t: 'rc:ended', reason: 'host_disconnect' }))).toEqual({
      kind: 'ended',
      reason: 'host_disconnect',
      limit: null,
    })
    expect(parseControlInbound(JSON.stringify({ t: 'rc:ended', reason: 'idle_timeout', limit: 'idle' }))).toEqual({
      kind: 'ended',
      reason: 'idle_timeout',
      limit: 'idle',
    })
    expect(parseControlInbound(JSON.stringify({ t: 'rc:ended' }))).toBeNull()
  })

  it('an admin\'s end gets a sentence (spec §2.5)', () => {
    expect(friendlyEndReason('admin_terminated')).toMatch(/administrator/i)
  })
})
