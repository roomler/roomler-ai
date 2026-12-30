// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// #5275 — the call's half: a browser that refuses one relay address threw out
// of the first transport, and the person could not join. mediasoup-client
// makes its peer in the call that creates the transport, so its stand-in here
// throws there, as the real one does.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { createPinia, setActivePinia } from 'pinia'

const seen = vi.hoisted(() => ({ made: [] as { direction: string; urls: string[] }[] }))
vi.mock('mediasoup-client', () => {
  const create = (direction: string) => (o: { iceServers?: RTCIceServer[] }) => {
    new RTCPeerConnection({ iceServers: o.iceServers }).close()
    seen.made.push({ direction, urls: (o.iceServers ?? []).flatMap((s) => s.urls) })
    return { id: direction, on: () => {}, close: () => {} }
  }
  return {
    Device: class {
      rtpCapabilities = {}
      async load() {}
      createSendTransport = create('send')
      createRecvTransport = create('recv')
    },
  }
})
const params = { id: 't', ice_parameters: {}, ice_candidates: [], dtls_parameters: {} }
const answers: Record<string, unknown> = {
  'media:router_capabilities': { rtp_capabilities: {} },
  'media:transport_created': {
    send_transport: params,
    recv_transport: params,
    ice_servers: [
      { urls: ['turn:relay.example:3478', 'turn:relay.example:3478?transport=tcp'], username: 'u', credential: 'c' },
      { urls: ['turns:relay.example:5349?transport=tcp'], username: 'u', credential: 'c' },
    ],
  },
}
vi.mock('@/stores/ws', () => ({
  useWsStore: () => ({
    status: 'connected',
    connectionId: 'c1',
    send: () => {},
    onMediaMessage: () => {},
    offMediaMessage: () => {},
    waitForMessage: async (t: string) => answers[t],
  }),
}))

import { useConferenceStore } from '@/stores/conference'

let refuses = (_url: string) => false
beforeEach(() => {
  setActivePinia(createPinia())
  seen.made = []
  vi.stubGlobal(
    'RTCPeerConnection',
    class {
      constructor(cfg: RTCConfiguration) {
        if ((cfg.iceServers ?? []).flatMap((s) => s.urls).some((u) => refuses(u))) throw new SyntaxError('Invalid TURN URL query string')
      }
      close() {}
    },
  )
  vi.spyOn(console, 'log').mockImplementation(() => {})
  vi.spyOn(console, 'warn').mockImplementation(() => {})
})
afterEach(() => {
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe('#5275 — a call in a browser that refuses a relay address', () => {
  it('is joined over the addresses it takes, both ways', async () => {
    refuses = (url) => url.includes('?')
    await useConferenceStore().joinRoom('t1', 'r1', 'Room')
    expect(seen.made).toEqual([
      { direction: 'send', urls: ['turn:relay.example:3478'] },
      { direction: 'recv', urls: ['turn:relay.example:3478'] },
    ])
  })

  it('is joined over all of them where the browser takes them all', async () => {
    refuses = () => false
    await useConferenceStore().joinRoom('t1', 'r1', 'Room')
    expect(seen.made.map((m) => m.urls.length)).toEqual([3, 3])
  })
})
