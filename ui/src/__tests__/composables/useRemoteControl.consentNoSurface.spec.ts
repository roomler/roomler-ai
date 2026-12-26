// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #3962 — the device says that nothing there could show this viewer's consent
// question (`rc:consent.no_surface`). The viewer shows it while it waits, for
// its own question only. It ends nothing: the phase stays, and what happens
// next is the answer's or the window's.
//
// The peer is a fake `RTCPeerConnection` and the socket the WS store with its
// I/O stubbed; everything between them is the composable as it ships.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref, type Ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'

vi.mock('@/api/client', () => ({ api: { get: vi.fn(async () => ({ ice_servers: [] })) } }))

import { useRemoteControl } from '@/composables/useRemoteControl'
import { useWsStore } from '@/stores/ws'

const AGENT = '69f0000000000000000000c3'
const TENANT = '69f0000000000000000000a1'
const S1 = '69f0000000000000000000d1'
const S2 = '69f0000000000000000000d2'
const PERMS = 'VIEW | INPUT | CLIPBOARD | FILES'
const NOTICE = 'rc:consent.no_surface'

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
  ws.checkDownward = vi.fn()
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  globalThis.fetch = vi.fn(async () => ({})) as unknown as typeof fetch
  const rc = useRemoteControl(ref(null), { userId: () => null })
  return {
    rc,
    sent,
    shown: () => (rc as unknown as { consentNoSurface?: Ref<boolean> }).consentNoSurface?.value,
    deliver(m: Msg) {
      for (const h of [...(handlers.get(m.t) ?? [])]) h(m)
    },
  }
}

async function waiting() {
  const r = makeRig()
  await r.rc.connect(AGENT, PERMS, false, TENANT)
  r.deliver({ t: 'rc:session.created', session_id: S1, agent_id: AGENT, consent_asks: 'host' })
  expect(r.rc.phase.value).toBe('awaiting_consent')
  expect(r.shown()).toBe(false)
  return r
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

describe('#3962: the question nothing on the device could show', () => {
  it('is said at once, and the viewer goes on waiting', async () => {
    const r = await waiting()
    const before = r.sent.length
    r.deliver({ t: NOTICE, session_id: S1 })
    expect(r.shown()).toBe(true)
    expect(r.rc.phase.value).toBe('awaiting_consent')
    // No timer of the viewer's own starts with it: the server owns the window.
    await vi.advanceTimersByTimeAsync(290_000)
    expect(r.rc.phase.value).toBe('awaiting_consent')
    expect(r.shown()).toBe(true)
    expect(r.sent.slice(before)).toEqual([])
  })

  it('is about this session only', async () => {
    const r = await waiting()
    r.deliver({ t: NOTICE, session_id: S2 })
    r.deliver({ t: NOTICE })
    expect(r.shown()).toBe(false)
  })

  it('goes when the answer comes', async () => {
    const r = await waiting()
    r.deliver({ t: NOTICE, session_id: S1 })
    expect(r.shown()).toBe(true)
    r.deliver({ t: 'rc:ready', session_id: S1 })
    await vi.advanceTimersByTimeAsync(0)
    expect(r.rc.phase.value).toBe('negotiating')
    expect(r.shown()).toBe(false)
  })

  it('goes when the window ends, which is told as before', async () => {
    const r = await waiting()
    r.deliver({ t: NOTICE, session_id: S1 })
    expect(r.shown()).toBe(true)
    r.deliver({ t: 'rc:terminate', session_id: S1, reason: 'no_prompt_surface' })
    await vi.advanceTimersByTimeAsync(0)
    expect(r.shown()).toBe(false)
    expect(r.rc.error.value).toMatch(/could not show a prompt/)
  })
})
