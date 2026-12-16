// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5041 — a request no answer follows asks the signalling socket to prove its
// downward leg.
//
// On 2026-12-14 a phone's socket carried 18 `rc:session.request`s up in three
// minutes and brought none of the answers down; the ladder re-sent each retry
// into it. The rule that ends such a socket is the WS store's
// (`WS_DOWNWARD_ASKED_DEADLINE_MS`, `wsDownwardLiveness.spec.ts`). The viewer's part
// is to ask for that check the moment its 4 s request bound fires, instead of
// waiting for the socket's next ping. Only the request bound asks: the 15 s
// `negotiating` bound waits on ICE, not on the socket.
//
// The peer is a fake `RTCPeerConnection` and the socket the WS store with its
// I/O stubbed; everything between them is the composable as it ships.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import { RC_REQUEST_TIMEOUT_MS, RC_SIGNALING_TIMEOUT_MS, useRemoteControl } from '@/composables/useRemoteControl'
import { useWsStore } from '@/stores/ws'

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const S1 = '69f0000000000000000000d1'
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

function makeRig() {
  setActivePinia(createPinia())
  const ws = useWsStore()
  const sent: Msg[] = []
  const handlers = new Map<string, Set<(m: any) => void>>()
  ws.sendRaw = (m: unknown) => {
    sent.push(m as Msg)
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
  const checkDownward = vi.fn()
  ws.checkDownward = checkDownward
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  globalThis.fetch = vi.fn(async () => ({})) as unknown as typeof fetch
  const rc = useRemoteControl(ref(null), { userId: () => null })
  return {
    rc,
    checkDownward,
    deliver(m: Msg) {
      for (const h of [...(handlers.get(m.t) ?? [])]) h(m)
    },
    requests: () => sent.filter((m) => m.t === 'rc:session.request'),
  }
}

async function flush(ms = 0) {
  await vi.advanceTimersByTimeAsync(ms)
}

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  localStorage.setItem('roomler-rc-local-relay', '0')
  ;(globalThis as unknown as { RTCPeerConnection: unknown }).RTCPeerConnection = FakePc
})
afterEach(() => {
  vi.useRealTimers()
  localStorage.clear()
})

describe('#5041 — an unanswered request asks the socket to prove its downward leg', () => {
  it('asks the moment the request bound fires, and the ladder still retries', async () => {
    const r = makeRig()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    expect(r.requests()).toHaveLength(1)
    await flush(RC_REQUEST_TIMEOUT_MS - 1)
    expect(r.checkDownward).not.toHaveBeenCalled()
    await flush(1)
    expect(r.checkDownward).toHaveBeenCalledTimes(1)
    await flush(1_000)
    expect(r.requests()).toHaveLength(2)
  })

  it('asks again at every request no answer follows', async () => {
    const r = makeRig()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    for (let i = 0; i < 12 && r.requests().length < 3; i += 1) await flush(1_000)
    await flush(RC_REQUEST_TIMEOUT_MS)
    expect(r.requests().length).toBeGreaterThanOrEqual(3)
    expect(r.checkDownward.mock.calls.length).toBeGreaterThanOrEqual(3)
  })

  it('asks nothing when the request is answered', async () => {
    const r = makeRig()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    await flush(500)
    r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
    await flush(3 * RC_REQUEST_TIMEOUT_MS)
    expect(r.rc.phase.value).toBe('awaiting_consent')
    expect(r.checkDownward).not.toHaveBeenCalled()
  })

  it('asks nothing when the 15 s negotiating bound fires: that waits on ICE, not the socket', async () => {
    const r = makeRig()
    await r.rc.connect(AGENT, PERMS, false, TENANT)
    r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT })
    r.deliver({ t: 'rc:ready', session_id: S1 })
    await flush()
    expect(r.rc.phase.value).toBe('negotiating')
    await flush(RC_SIGNALING_TIMEOUT_MS + 2_000)
    // The negotiating attempt was abandoned and its retry's request is out
    // (the ladder's first step is 250 ms), its own 4 s bound not yet due.
    expect(r.requests()).toHaveLength(2)
    expect(r.checkDownward).not.toHaveBeenCalled()
  })
})
