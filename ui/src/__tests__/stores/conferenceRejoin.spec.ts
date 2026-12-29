// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5041 — a call follows its page's socket. The server ends a connection's
// part of a call when its socket closes (`ws_media.rs` `on_closed`: the
// media, the session, the count, and the call itself when it was the last
// one). So a page whose socket redialled mid-call held nothing under its new
// connection: its tiles froze, its transports only logged `failed`, and
// nothing joined again (`docs/real-time.md`, "What it does not heal", case 3).
// Any redial does it: a pod roll, a network blip, and #5046's redial of a
// socket that delivers nothing down.
//
// Now the store, which holds the call while the page moves between the call
// page and the mini view, enters the call again on the socket that came back:
// the session and the media on the new connection, the person's microphone
// and camera as they left them, one rejoin at a time, and never after the
// person's own leave. `localStorage['roomler-call-rejoin'] = '0'` is master's
// behaviour.
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest'
import { setActivePinia, createPinia } from 'pinia'

// The page's socket as the store sees it: its connection id and status, every
// `send` recorded with its time, the media handlers kept, and `waitForMessage`
// answered at once with the canned frame for its type. One named in `silent`
// waits its 10 s out, as on a socket that is dead and does not know it.
const wire = vi.hoisted(() => ({
  connectionId: 'c1' as string | null,
  status: 'connected',
  sent: [] as { type: string; data: Record<string, unknown>; on: string | null; at: number }[],
  handlers: new Map<string, (data: Record<string, unknown>) => void>(),
  answers: new Map<string, Record<string, unknown>>(),
  silent: new Set<string>(),
  waits: new Map<string, (why: Error) => void>(),
  checks: 0,
}))
vi.mock('@/stores/ws', () => ({
  useWsStore: () => ({
    get status() {
      return wire.status
    },
    get connectionId() {
      return wire.connectionId
    },
    send: (type: string, data: Record<string, unknown>) => {
      wire.sent.push({ type, data: { ...data }, on: wire.connectionId, at: Date.now() })
    },
    onMediaMessage: (type: string, handler: (data: Record<string, unknown>) => void) => {
      wire.handlers.set(type, handler)
    },
    offMediaMessage: (type: string) => {
      wire.handlers.delete(type)
    },
    waitForMessage: (type: string) =>
      wire.silent.has(type)
        ? new Promise((_, reject) => {
            const timer = setTimeout(() => reject(new Error('no answer in time')), 10_000)
            wire.waits.set(type, (why) => {
              clearTimeout(timer)
              reject(why)
            })
          })
        : wire.answers.has(type)
          ? Promise.resolve(wire.answers.get(type))
          : Promise.reject(new Error(`no canned ${type}`)),
    failWait: (type: string, why: Error) => wire.waits.get(type)?.(why),
    checkDownward: () => {
      wire.checks += 1
    },
  }),
}))

// The call's REST half, each call recorded with the connection it names. A
// test may hold the join (`gate`) to see what happens while it is in flight,
// or make it fail.
const rest = vi.hoisted(() => ({
  calls: [] as string[],
  gate: null as Promise<void> | null,
  startFails: null as Error | null,
  joinFails: null as Error | null,
  leave: null as (() => Promise<void>) | null,
  onStart: null as (() => void) | null,
  onJoin: null as (() => void) | null,
}))
vi.mock('@/stores/rooms', () => ({
  useRoomStore: () => ({
    callConnectionId: async () => {
      if (!wire.connectionId) throw new Error('Not connected to the server.')
      return wire.connectionId
    },
    startCall: async (_t: string, rid: string) => {
      rest.calls.push(`start ${rid} on ${wire.connectionId}`)
      if (rest.startFails) throw rest.startFails
      rest.onStart?.()
    },
    joinCall: async (_t: string, rid: string) => {
      rest.calls.push(`join ${rid} on ${wire.connectionId}`)
      if (rest.gate) await rest.gate
      if (rest.joinFails) throw rest.joinFails
      rest.onJoin?.()
    },
    leaveCall: async (_t: string, rid: string) => {
      rest.calls.push(`leave ${rid} on ${wire.connectionId}`)
      await rest.leave?.()
    },
    fetchParticipants: async () => {},
  }),
}))

const shown = vi.hoisted(() => ({ errors: [] as string[] }))
vi.mock('@/composables/useSnackbar', () => ({
  useSnackbar: () => ({
    showError: (text: string) => shown.errors.push(text),
    showSnackbar: (text: string) => shown.errors.push(text),
  }),
}))

// mediasoup-client, as far as the store drives it: every transport recorded
// with whether it was closed and what it says of its state, and every produce with the track's `enabled` at
// that moment and whether the producer was paused afterwards.
const media = vi.hoisted(() => ({
  transports: [] as { id: string; closed: boolean; state: string; say?: (state: string) => void }[],
  produced: [] as { id: string; kind: string; enabledAtProduce: boolean; paused: boolean; transport: string }[],
  refuseNext: false,
  // Whether a transport that connects gets through, 0.3 s later. Off: it says `connecting` for good.
  connects: false,
}))
vi.mock('mediasoup-client', () => {
  const transport = (dir: string) => {
    const rec: (typeof media.transports)[number] = {
      id: `${dir}-${media.transports.length + 1}`,
      closed: false,
      state: 'new',
    }
    media.transports.push(rec)
    return {
      id: rec.id,
      get connectionState() {
        return rec.state
      },
      on: (event: string, handler: (state: string) => void) => {
        if (event === 'connectionstatechange') rec.say = handler
      },
      close: () => {
        rec.closed = true
      },
      produce: async (opts: { track: { kind: string; enabled: boolean } }) => {
        if (media.refuseNext) {
          media.refuseNext = false
          throw new Error('the pod went between the join and the camera')
        }
        // The first track is what makes the library connect.
        if (rec.state === 'new') {
          rec.state = 'connecting'
          rec.say?.('connecting')
          if (media.connects) {
            setTimeout(() => {
              if (rec.closed || rec.state !== 'connecting') return
              rec.state = 'connected'
              rec.say?.('connected')
            }, 300)
          }
        }
        const p = {
          id: `prod-${opts.track.kind}-${media.produced.length + 1}`,
          kind: opts.track.kind,
          enabledAtProduce: opts.track.enabled,
          paused: false,
          transport: rec.id,
        }
        media.produced.push(p)
        return {
          id: p.id,
          kind: p.kind,
          pause: () => {
            p.paused = true
          },
          resume: () => {
            p.paused = false
          },
          close: () => {},
        }
      },
      consume: async () => {
        throw new Error('no consume in these cells')
      },
    }
  }
  return {
    Device: class {
      rtpCapabilities = {}
      async load() {}
      createSendTransport() {
        return transport('send')
      }
      createRecvTransport() {
        return transport('recv')
      }
    },
  }
})

// The Logout button's path (#5070) goes through the real auth store.
vi.mock('@/api/client', () => ({ api: { get: vi.fn(), post: vi.fn(async () => ({})), put: vi.fn(), delete: vi.fn() } }))
vi.mock('@/plugins/router', () => ({
  default: { push: vi.fn(), currentRoute: { value: { meta: { auth: true } } } },
}))
vi.mock('vue-router', () => ({ useRouter: () => ({ push: vi.fn() }) }))
vi.mock('@/composables/usePush', () => ({
  subscribePush: vi.fn(async () => {}),
  unsubscribePush: vi.fn(async () => {}),
}))

import { clearSignedIn, markSignedIn } from '@/api/session'
import { useCallControls } from '@/composables/useCallControls'
import { useAuthStore } from '@/stores/auth'
import { useConferenceStore } from '@/stores/conference'

const REJOIN_KEY = 'roomler-call-rejoin'

/** A camera and a microphone, as `getUserMedia` hands them out. */
function fakeTrack(kind: 'audio' | 'video') {
  return {
    kind,
    enabled: true,
    stopped: false,
    stop() {
      this.stopped = true
    },
  }
}
class FakeMediaStream {
  tracks: ReturnType<typeof fakeTrack>[]
  constructor(tracks: ReturnType<typeof fakeTrack>[] = []) {
    this.tracks = tracks
  }
  getTracks() {
    return this.tracks
  }
  getAudioTracks() {
    return this.tracks.filter((t) => t.kind === 'audio')
  }
  getVideoTracks() {
    return this.tracks.filter((t) => t.kind === 'video')
  }
}
const streams: FakeMediaStream[] = []

const transportCreated = () => ({
  send_transport: { id: 'send', ice_parameters: {}, ice_candidates: [], dtls_parameters: {} },
  recv_transport: { id: 'recv', ice_parameters: {}, ice_candidates: [], dtls_parameters: {} },
  ice_servers: [],
  force_relay: false,
})

/** The view's join, as `ConferenceView.doJoin` runs it, on the socket `c1`. */
async function inCall() {
  const store = useConferenceStore()
  rest.calls.push(`start r1 on ${wire.connectionId}`, `join r1 on ${wire.connectionId}`)
  await store.joinRoom('t1', 'r1', 'Room')
  await store.produceLocalMedia()
  rest.calls.length = 0
  wire.sent.length = 0
  return store
}

/** The page's socket came back under a new connection id (`ws.ts` `markConnected`). */
function socketBack(id: string) {
  wire.connectionId = id
  wire.status = 'connected'
  window.dispatchEvent(new CustomEvent('ws:reconnected'))
}

const sentTypes = () => wire.sent.map((m) => `${m.type} on ${m.on}`)
const settle = () => vi.waitFor(() => expect(media.produced.length).toBeGreaterThanOrEqual(4))

beforeEach(() => {
  setActivePinia(createPinia())
  wire.connectionId = 'c1'
  wire.status = 'connected'
  wire.sent.length = 0
  wire.handlers.clear()
  wire.answers.clear()
  wire.silent.clear()
  wire.waits.clear()
  wire.checks = 0
  wire.answers.set('media:router_capabilities', { rtp_capabilities: {} })
  wire.answers.set('media:transport_created', transportCreated())
  wire.answers.set('media:produce_result', { id: 'srv-prod' })
  rest.calls.length = 0
  rest.gate = null
  rest.startFails = null
  rest.joinFails = null
  rest.leave = null
  rest.onStart = null
  rest.onJoin = null
  shown.errors.length = 0
  media.transports.length = 0
  media.produced.length = 0
  streams.length = 0
  localStorage.removeItem(REJOIN_KEY)
  vi.stubGlobal('MediaStream', FakeMediaStream)
  Object.defineProperty(navigator, 'mediaDevices', {
    value: {
      getUserMedia: async () => {
        const s = new FakeMediaStream([fakeTrack('audio'), fakeTrack('video')])
        streams.push(s)
        return s
      },
    },
    writable: true,
    configurable: true,
  })
  vi.spyOn(console, 'log').mockImplementation(() => {})
  vi.spyOn(console, 'warn').mockImplementation(() => {})
})

afterEach(() => {
  useConferenceStore().leaveRoom()
  localStorage.removeItem(REJOIN_KEY)
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

describe('#5041: a call follows its page\'s socket', () => {
  it('enters the call again on the socket that came back: the session, the media join and new transports', async () => {
    const store = await inCall()
    expect(media.transports.map((t) => t.id)).toEqual(['send-1', 'recv-2'])

    socketBack('c2')
    await settle()

    // The REST half names the new connection: a call the person was alone in
    // ended with the old socket, so it is started again before the join.
    expect(rest.calls).toEqual(['start r1 on c2', 'join r1 on c2'])
    // The media half joins on the new socket, and only there: the media a
    // `media:leave` would name went with the old connection.
    expect(sentTypes()).toContain('media:join on c2')
    expect(sentTypes()).not.toContain('media:leave on c2')
    // The old transports are closed, the new ones carry the producers.
    expect(media.transports.map((t) => [t.id, t.closed])).toEqual([
      ['send-1', true],
      ['recv-2', true],
      ['send-3', false],
      ['recv-4', false],
    ])
    expect(media.produced.slice(2).map((p) => `${p.kind} on ${p.transport}`)).toEqual([
      'audio on send-3',
      'video on send-3',
    ])
    // The old camera and microphone were let go; the new ones are live.
    expect(streams[0].tracks.every((t) => t.stopped)).toBe(true)
    expect(streams[1].tracks.some((t) => t.stopped)).toBe(false)
    // The page never left the call while it rejoined.
    expect(store.isInCall).toBe(true)
    expect(store.roomId).toBe('r1')
  })

  it('keeps the person muted with the camera off: the new tracks are off before they are produced, then paused and announced', async () => {
    const store = await inCall()
    store.toggleMute()
    store.toggleVideo()
    wire.sent.length = 0

    socketBack('c2')
    await settle()

    const fresh = media.produced.slice(2)
    expect(fresh.map((p) => [p.kind, p.enabledAtProduce, p.paused])).toEqual([
      ['audio', false, true],
      ['video', false, true],
    ])
    expect(store.isMuted).toBe(true)
    expect(store.isVideoOn).toBe(false)
    const announced = wire.sent
      .filter((m) => m.type === 'media:producer_pause')
      .map((m) => [m.data.producer_id, m.data.paused, m.on])
    expect(announced).toEqual([
      [fresh[0].id, true, 'c2'],
      [fresh[1].id, true, 'c2'],
    ])
  })

  it('rejoins one at a time: a socket that comes back during a rejoin gets one more, on the newest socket', async () => {
    await inCall()
    let open!: () => void
    rest.gate = new Promise<void>((r) => (open = r))

    socketBack('c2')
    await vi.waitFor(() => expect(rest.calls).toContain('join r1 on c2'))
    socketBack('c3')
    // The second socket does not start a second rejoin beside the first.
    await new Promise((r) => setTimeout(r, 20))
    expect(rest.calls.filter((c) => c.startsWith('join'))).toHaveLength(1)

    rest.gate = null
    open()
    await vi.waitFor(() => expect(media.produced.length).toBe(6))

    expect(rest.calls).toEqual(['start r1 on c2', 'join r1 on c2', 'start r1 on c3', 'join r1 on c3'])
    expect(sentTypes().filter((t) => t.startsWith('media:join'))).toEqual(['media:join on c3', 'media:join on c3'])
    // Only the last transports are open.
    expect(media.transports.filter((t) => !t.closed).map((t) => t.id)).toEqual(['send-5', 'recv-6'])
  })

  it('never takes the person back into a call they left while it rejoined', async () => {
    const store = await inCall()
    let open!: () => void
    rest.gate = new Promise<void>((r) => (open = r))

    socketBack('c2')
    await vi.waitFor(() => expect(rest.calls).toContain('join r1 on c2'))
    // Leave, as the page's Leave runs it: the store first, then the REST leave.
    store.leaveRoom()
    rest.gate = null
    open()
    await new Promise((r) => setTimeout(r, 30))

    expect(store.isInCall).toBe(false)
    expect(sentTypes()).not.toContain('media:join on c2')
    expect(media.produced).toHaveLength(2)
    expect(streams).toHaveLength(1)
    // The session the rejoin opened on c2 is closed again.
    expect(rest.calls).toEqual(['start r1 on c2', 'join r1 on c2', 'leave r1 on c2'])
  })

  it('leaves the call cleanly, and says so, when the rejoin fails', async () => {
    const store = await inCall()
    rest.joinFails = new Error('Forbidden')

    socketBack('c2')
    await vi.waitFor(() => expect(shown.errors).toHaveLength(1))

    expect(shown.errors[0]).toMatch(/Forbidden/)
    expect(store.isInCall).toBe(false)
    expect(store.roomId).toBeNull()
    expect(media.transports.every((t) => t.closed)).toBe(true)
    expect(streams[0].tracks.every((t) => t.stopped)).toBe(true)
  })

  it('a socket that comes back under the connection the call already rides is not rejoined', async () => {
    await inCall()
    socketBack('c1')
    await new Promise((r) => setTimeout(r, 20))
    expect(rest.calls).toEqual([])
    expect(wire.sent).toEqual([])
  })

  it('does nothing on a page in no call, nor after the person left the call', async () => {
    socketBack('c2')
    await new Promise((r) => setTimeout(r, 20))
    expect(rest.calls).toEqual([])

    const store = await inCall()
    store.leaveRoom()
    wire.sent.length = 0
    socketBack('c3')
    await new Promise((r) => setTimeout(r, 20))
    expect(rest.calls).toEqual([])
    expect(wire.sent).toEqual([])
  })

  it(`'0' in ${REJOIN_KEY} is master's behaviour: the call stays as it was`, async () => {
    localStorage.setItem(REJOIN_KEY, '0')
    const store = await inCall()
    socketBack('c2')
    await new Promise((r) => setTimeout(r, 20))
    expect(rest.calls).toEqual([])
    expect(wire.sent).toEqual([])
    expect(media.transports.some((t) => t.closed)).toBe(false)
    expect(store.isInCall).toBe(true)
  })
})

// W-21's review of #5047. m1: when the old socket's close reaches the server
// after the rejoin's join (a phone's network change, a socket a middlebox
// holds open: up to the 90 s receive deadline), the old connection was still
// in the call. The others saw a frozen tile of this person beside the live
// one, and the page was sent its own old producers. n1, n3, n5: the folded
// room from any page, three pins, and the cap.
describe('#5041: the connection a rejoin replaces, the folded room, the cap', () => {
  it("the rejoin's media:join names the connection it replaces; the first join names none", async () => {
    const store = useConferenceStore()
    await store.joinRoom('t1', 'r1', 'Room')
    await store.produceLocalMedia()
    const first = wire.sent.filter((m) => m.type === 'media:join')
    expect(first.map((m) => [m.on, m.data.replaces])).toEqual([['c1', undefined]])
    wire.sent.length = 0

    socketBack('c2')
    await settle()

    const joins = wire.sent.filter((m) => m.type === 'media:join')
    expect(joins.map((m) => [m.on, m.data.replaces])).toEqual([['c2', 'c1']])
  })

  it("never consumes this page's own producers from a connection it held, and still consumes everyone else's", async () => {
    vi.spyOn(console, 'error').mockImplementation(() => {})
    await inCall()
    socketBack('c2')
    await settle()
    wire.sent.length = 0

    const deliver = wire.handlers.get('media:new_producer')!
    // The old connection's producer, which the server lists until its close.
    deliver({ producer_id: 'p-own-old', user_id: 'u1', connection_id: 'c1', kind: 'video' })
    // The same person on another device, and someone else: theirs are tiles.
    deliver({ producer_id: 'p-other-device', user_id: 'u1', connection_id: 'c9', kind: 'video' })
    deliver({ producer_id: 'p-peer', user_id: 'u2', connection_id: 'cm', kind: 'audio' })
    const consumed = () => wire.sent.filter((m) => m.type === 'media:consume').map((m) => m.data.producer_id)
    await vi.waitFor(() => expect(consumed()).toHaveLength(2))
    await new Promise((r) => setTimeout(r, 20))

    expect(consumed()).toEqual(['p-other-device', 'p-peer'])
  })

  it('rejoins a folded media room from any page: the store takes media:room_closed itself while in a call', async () => {
    const store = await inCall()
    expect(wire.handlers.has('media:room_closed')).toBe(true)

    // Another room's, or the call ending: not a rejoin.
    wire.handlers.get('media:room_closed')!({ room_id: 'r9', reason: 'rehomed' })
    wire.handlers.get('media:room_closed')!({ room_id: 'r1', reason: 'ended' })
    await new Promise((r) => setTimeout(r, 20))
    expect(rest.calls).toEqual([])

    wire.handlers.get('media:room_closed')!({ room_id: 'r1', reason: 'rehomed' })
    await settle()

    // The same socket: its media leaves the folded room and joins again,
    // naming no connection to replace.
    const joinsAndLeaves = wire.sent.filter((m) => m.type === 'media:join' || m.type === 'media:leave')
    expect(joinsAndLeaves.map((m) => [m.type, m.on, m.data.replaces])).toEqual([
      ['media:leave', 'c1', undefined],
      ['media:join', 'c1', undefined],
    ])
    // The call and the session stayed where they were (#5325, below).
    expect(rest.calls).toEqual([])
    expect(store.isInCall).toBe(true)

    store.leaveRoom()
    expect(wire.handlers.has('media:room_closed')).toBe(false)
  })

  it(`with '0' in ${REJOIN_KEY} a folded room goes to the call page's own rejoin, as on master`, async () => {
    localStorage.setItem(REJOIN_KEY, '0')
    const store = await inCall()
    const page = vi.fn()
    store.setRehomedWhenOff(page)

    wire.handlers.get('media:room_closed')!({ room_id: 'r1', reason: 'rehomed' })
    await new Promise((r) => setTimeout(r, 20))
    expect(page).toHaveBeenCalledWith({ room_id: 'r1', reason: 'rehomed' })
    expect(rest.calls).toEqual([])

    // A page that let go is not called again; nor is one that never held it.
    store.clearRehomedWhenOff(page)
    wire.handlers.get('media:room_closed')!({ room_id: 'r1', reason: 'rehomed' })
    await new Promise((r) => setTimeout(r, 20))
    expect(page).toHaveBeenCalledTimes(1)
  })

  it('runs at most three passes in one rejoin, and leaves the call, saying why, when the socket changed again at the cap', async () => {
    const store = await inCall()
    const opens: (() => void)[] = []
    const hold = () => {
      rest.gate = new Promise<void>((r) => opens.push(r))
    }
    hold()
    socketBack('c2')
    for (const [now, next] of [
      ['c2', 'c3'],
      ['c3', 'c4'],
      ['c4', 'c5'],
    ]) {
      // Each pass's join is held while the socket comes back once more.
      await vi.waitFor(() => expect(rest.calls).toContain(`join r1 on ${now}`))
      socketBack(next)
      if (next === 'c5') rest.gate = null
      else hold()
      opens.shift()!()
    }
    await vi.waitFor(() => expect(shown.errors).toHaveLength(1))

    expect(rest.calls.filter((c) => c.startsWith('join'))).toEqual(['join r1 on c2', 'join r1 on c3', 'join r1 on c4'])
    expect(shown.errors[0]).toMatch(/kept changing/)
    expect(store.isInCall).toBe(false)
    expect(media.transports.every((t) => t.closed)).toBe(true)
  })

  it('lets go of the camera a rejoin opened when the person leaves while it opens', async () => {
    const store = await inCall()
    let open!: () => void
    const held = new Promise<void>((r) => (open = r))
    let asked = false
    const real = navigator.mediaDevices.getUserMedia
    Object.defineProperty(navigator, 'mediaDevices', {
      value: {
        getUserMedia: async (c: MediaStreamConstraints) => {
          asked = true
          await held
          return real(c)
        },
      },
      writable: true,
      configurable: true,
    })

    socketBack('c2')
    await vi.waitFor(() => expect(asked).toBe(true))
    store.leaveRoom()
    open()
    await vi.waitFor(() => expect(streams).toHaveLength(2))
    await new Promise((r) => setTimeout(r, 20))

    expect(streams[1].tracks.every((t) => t.stopped)).toBe(true)
    expect(media.produced).toHaveLength(2)
    expect(store.isInCall).toBe(false)
    // The session the rejoin opened on c2 is closed again.
    expect(rest.calls).toContain('leave r1 on c2')
  })

  it('a folded room during a rejoin runs one more pass, even on the socket it already rides', async () => {
    const store = await inCall()
    let open!: () => void
    rest.gate = new Promise<void>((r) => (open = r))

    socketBack('c2')
    await vi.waitFor(() => expect(rest.calls).toContain('join r1 on c2'))
    // The same socket again, which alone needs no pass, and then the room folds.
    socketBack('c2')
    void store.rejoin('rehomed')
    rest.gate = null
    open()
    await vi.waitFor(() => expect(media.produced.length).toBe(6))

    expect(sentTypes().filter((t) => /^media:(join|leave)/.test(t))).toEqual([
      'media:join on c2',
      'media:leave on c2',
      'media:join on c2',
    ])
    expect(store.isInCall).toBe(true)
  })
})

// A pod that stops gives its calls away and tells the people whose socket is
// on another pod: `media:room_closed` with `rehomed`. The room took the media
// with it and nothing else. The call and this page's session in it are on the
// socket the page still has, so the page asks for the media alone. The requests
// for the call and the session go to the pod the organisation is pinned to,
// often the very one that stops: it answers 502 while it does, and a rejoin
// that hung on them put the page out of a call it was in.
describe('#5325: the media room of a pod that stops', () => {
  const moved = () => wire.handlers.get('media:room_closed')?.({ room_id: 'r1', reason: 'rehomed' })
  const joins = () => wire.sent.filter((m) => m.type === 'media:join').map((m) => m.on)

  it('is followed over the socket alone: no request to the pod that stops can put the page out of the call', async () => {
    const store = await inCall()
    rest.startFails = rest.joinFails = new Error('Server error (502)')

    moved()
    await vi.waitFor(() => expect(!store.isInCall || media.produced.length >= 4).toBe(true))

    expect(shown.errors).toEqual([])
    expect(store.isInCall).toBe(true)
    expect(rest.calls).toEqual([])
    expect(joins()).toEqual(['c1'])
  })

  it('takes the session along when the page has another socket by then', async () => {
    const store = await inCall()
    wire.connectionId = 'c2'

    moved()
    await settle()

    expect(rest.calls).toEqual(['start r1 on c2', 'join r1 on c2'])
    expect(joins()).toEqual(['c2'])
    expect(store.isInCall).toBe(true)
  })

  it('starts the call again when it ended meanwhile, which the join finds out', async () => {
    const store = await inCall()
    // No media room for a call that ended: the join is refused and its wait
    // runs out, until the call is started.
    wire.answers.delete('media:transport_created')
    rest.onStart = () => wire.answers.set('media:transport_created', transportCreated())

    moved()
    await vi.waitFor(() => expect(!store.isInCall || media.produced.length >= 4).toBe(true))

    expect(store.isInCall).toBe(true)
    expect(rest.calls).toEqual(['start r1 on c1', 'join r1 on c1'])
    expect(joins()).toEqual(['c1', 'c1'])
  })

  it('and a first join that gets no answer starts none: its page has just done that', async () => {
    const store = useConferenceStore()
    wire.answers.delete('media:transport_created')
    rest.onJoin = () => wire.answers.set('media:transport_created', transportCreated())

    await store.joinRoom('t1', 'r1', 'Room')

    expect(rest.calls).toEqual(['join r1 on c1'])
    expect(store.isInCall).toBe(true)
  })

  it('leaves the call and its session when the join finds no room at all', async () => {
    const store = await inCall()
    wire.answers.delete('media:transport_created')

    moved()
    await vi.waitFor(() => expect(store.isInCall).toBe(false))

    expect(shown.errors).toHaveLength(1)
    expect(rest.calls.at(-1)).toBe('leave r1 on c1')
  })

  it('is not followed by a page whose person leaves in the same moment', async () => {
    const store = await inCall()
    wire.sent.length = 0

    moved()
    store.leaveRoom()
    await new Promise((r) => setTimeout(r, 50))

    expect(joins()).toEqual([])
    expect(store.isInCall).toBe(false)
  })

  it('is followed by a first join that hears of it on its way', async () => {
    const store = useConferenceStore()
    const joining = store.joinRoom('t1', 'r1', 'Room')
    moved()
    await joining
    await vi.waitFor(() => expect(joins()).toEqual(['c1', 'c1']))
    await vi.waitFor(() => expect(media.transports).toHaveLength(4))

    expect(media.transports.map((t) => t.closed)).toEqual([true, true, false, false])
    expect(store.isInCall).toBe(true)

    // Once: the next join of the page follows nothing.
    store.leaveRoom()
    wire.sent.length = 0
    await store.joinRoom('t1', 'r1', 'Room')
    await new Promise((r) => setTimeout(r, 20))
    expect(joins()).toEqual(['c1'])
  })
})

// A pod that crashed tells nobody. A page whose socket is on another pod has
// its media connection as the only sign, and that says the same when it is the
// person's own network that broke.
describe('#5410: a media connection that failed while the socket is open', () => {
  /** A transport changes its state, as the library says it: a closed one says nothing. */
  function turn(state: string, ...which: (typeof media.transports)[number][]) {
    for (const t of which) {
      if (t.closed || t.state === state) continue
      t.state = state
      t.say?.(state)
    }
  }
  const open = () => media.transports.filter((t) => !t.closed)
  /** In a call whose media ran for `ms`, on fake time. */
  async function running(ms = 120_000) {
    const store = await inCall()
    turn('connected', ...open())
    await vi.advanceTimersByTimeAsync(ms)
    wire.sent.length = 0
    t0 = Date.now()
    return store
  }
  let t0 = 0
  const joins = () => wire.sent.filter((m) => m.type === 'media:join')
  /** The seconds after `t0` at which a join went out, each once. */
  const joinedAt = () => [...new Set(joins().map((m) => Math.round((m.at - t0) / 1000)))]
  const MINUTES = 60_000

  beforeEach(() => {
    vi.useFakeTimers()
    media.connects = true
  })
  afterEach(() => {
    media.connects = false
    vi.useRealTimers()
  })

  it('joins the call again at once, on the socket it has, and asks for the media alone', async () => {
    const store = await running()

    turn('failed', ...open())
    expect(store.mediaLink).toBe('reconnecting')
    await vi.advanceTimersByTimeAsync(200)

    expect(joinedAt()).toEqual([0])
    expect(sentTypes().filter((t) => /^media:(join|leave)/.test(t))).toEqual(['media:leave on c1', 'media:join on c1'])
    expect(rest.calls).toEqual([])
    expect(media.transports.map((t) => t.closed)).toEqual([true, true, false, false])
    expect(media.produced.slice(2).map((p) => `${p.kind} on ${p.transport}`)).toEqual(['audio on send-3', 'video on send-3'])
    // A dead socket would be found in half a minute, not in one and a half.
    expect(wire.checks).toBe(1)

    // The word stays until the new media runs.
    expect(store.mediaLink).toBe('reconnecting')
    await vi.advanceTimersByTimeAsync(200)
    expect(store.mediaLink).toBe('up')
    await vi.advanceTimersByTimeAsync(10 * MINUTES)
    expect(joins()).toHaveLength(1)
    expect(shown.errors).toEqual([])
  })

  it('keeps the camera and the microphone it has, switched off as the person left them', async () => {
    const store = await running()
    store.toggleVideo()

    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(1_000)

    // Not asked for again: a page in the background may be refused, and some browsers ask the person.
    expect(streams).toHaveLength(1)
    expect(streams[0].tracks.some((t) => t.stopped)).toBe(false)
    expect(media.produced.slice(2).map((p) => [p.kind, p.enabledAtProduce, p.paused])).toEqual([
      ['audio', true, false],
      ['video', false, true],
    ])
    store.leaveRoom()
    expect(streams[0].tracks.every((t) => t.stopped)).toBe(true)
  })

  it('keeps a muted person muted through every try', async () => {
    const store = await running()
    store.toggleMute()
    wire.answers.delete('media:transport_created')
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(6_000)
    expect(store.isMuted).toBe(true)

    wire.answers.set('media:transport_created', transportCreated())
    wire.sent.length = 0
    await vi.advanceTimersByTimeAsync(10_000)
    const mic = media.produced[2]
    expect([mic.kind, mic.enabledAtProduce, mic.paused]).toEqual(['audio', false, true])
    expect(wire.sent.filter((m) => m.type === 'media:producer_pause').map((m) => m.data)).toEqual([
      { room_id: 'r1', producer_id: mic.id, paused: true },
    ])
    expect(store.isMuted).toBe(true)
  })

  for (const [word, after] of [
    ['reconnecting', 2_000],
    ['lost', 10 * MINUTES],
  ] as const) {
    it(`a leave while the page says "${word}" stops the camera and the microphone`, async () => {
      const store = await running()
      wire.answers.delete('media:transport_created')
      turn('failed', ...open())
      await vi.advanceTimersByTimeAsync(after)
      expect(store.mediaLink).toBe(word)
      expect(streams[0].tracks.some((t) => t.stopped)).toBe(false)

      store.leaveRoom()
      expect(streams[0].tracks.every((t) => t.stopped)).toBe(true)
      expect(store.localStream).toBeNull()
    })
  }

  for (const [what, answer] of [
    ['fails', () => Promise.reject(new Error('API error 502'))],
    ['never answers', () => new Promise<void>(() => {})],
  ] as const) {
    it(`a hang-up in the pause whose request ${what}: nothing is sent any more, and the call stays left`, async () => {
      const store = await running()
      wire.answers.delete('media:transport_created')
      turn('failed', ...open())
      await vi.advanceTimersByTimeAsync(2_000)
      wire.answers.set('media:transport_created', transportCreated())
      wire.sent.length = 0
      rest.leave = answer

      useCallControls()
        .hangUp()
        .catch(() => {})
      await vi.advanceTimersByTimeAsync(10 * MINUTES)

      expect(joins()).toEqual([])
      expect(media.produced).toHaveLength(2)
      expect(streams.flatMap((s) => s.tracks).every((t) => t.stopped)).toBe(true)
      expect(store.isInCall).toBe(false)
      expect(rest.calls.at(-1)).toBe('leave r1 on c1')
    })
  }

  it('opens the camera again when it ended meanwhile', async () => {
    await running()
    Object.assign(streams[0].tracks[1], { readyState: 'ended' })

    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(1_000)

    expect(streams).toHaveLength(2)
    expect(streams[0].tracks.every((t) => t.stopped)).toBe(true)
    expect(media.produced).toHaveLength(4)
  })

  it('does not join for a break the connection recovers from', async () => {
    const store = await running()

    turn('disconnected', ...open())
    expect(store.mediaLink).toBe('reconnecting')
    await vi.advanceTimersByTimeAsync(20_000)
    turn('connected', ...open())
    expect(store.mediaLink).toBe('up')
    await vi.advanceTimersByTimeAsync(10 * MINUTES)

    expect(wire.sent.filter((m) => m.type !== 'media:view')).toEqual([])
  })

  it('tries again with growing pauses while no pod answers, then says so and stays in the call', async () => {
    const store = await running()
    wire.answers.delete('media:transport_created')

    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(130_000)
    expect(store.mediaLink).toBe('reconnecting')
    await vi.advanceTimersByTimeAsync(30 * MINUTES)

    expect(joinedAt()).toEqual([0, 5, 15, 35, 75, 135])
    expect(store.mediaLink).toBe('lost')
    expect(store.isInCall).toBe(true)
    expect(shown.errors).toEqual([])
    // What the person sees of themselves goes on, and so does their speaker's frame.
    expect(streams[0].tracks.some((t) => t.stopped)).toBe(false)
  })

  it('is back with the try that a pod answers, camera and speaker included', async () => {
    const store = await running()
    store.startActiveSpeaker()
    wire.answers.delete('media:transport_created')

    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(4_000)
    expect(media.produced).toHaveLength(2)
    wire.answers.set('media:transport_created', transportCreated())
    rest.calls.length = 0
    const speaker = vi.spyOn(globalThis, 'setInterval')
    await vi.advanceTimersByTimeAsync(2_000)

    expect(joinedAt()).toEqual([0, 5])
    // The session is still on this socket: this try asks for the media alone, too.
    expect(rest.calls).toEqual([])
    expect(media.produced.slice(2).map((p) => p.kind)).toEqual(['audio', 'video'])
    expect(speaker.mock.calls.some(([, ms]) => ms === 200)).toBe(true)
    turn('connected', ...open())
    expect(store.mediaLink).toBe('up')
  })

  it('a try that broke off after the join was answered: the next one asks for the media alone, too', async () => {
    await running()
    media.refuseNext = true

    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(6_000)

    expect(joinedAt()).toEqual([0, 5])
    expect(rest.calls).toEqual([])
    expect(media.produced.slice(2).map((p) => p.kind)).toEqual(['audio', 'video'])
  })

  it('goes on with the pauses when the media fails again soon, and starts them anew once it held', async () => {
    await running()
    for (const ranFor of [15_000, 15_000, 70_000, 15_000]) {
      turn('failed', ...open())
      await vi.advanceTimersByTimeAsync(20_000)
      turn('connected', ...open())
      await vi.advanceTimersByTimeAsync(ranFor)
    }
    // Each round is 35 s, the third one 90 s. The pauses: none, 5 s, 10 s, then none again.
    expect(joinedAt()).toEqual([0, 35 + 5, 70 + 10, 160])
  })

  it('a network that lets the join through and no media: a try gets 20 s to connect, and they are used up as well', async () => {
    const store = await running()
    media.connects = false
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(4 * MINUTES)
    expect(store.mediaLink).toBe('reconnecting')
    await vi.advanceTimersByTimeAsync(30 * MINUTES)

    expect(joinedAt()).toEqual([0, 25, 55, 95, 155, 235])
    expect(store.mediaLink).toBe('lost')
    expect(store.isInCall).toBe(true)
  })

  it('asks once for a track that is announced twice, and again after the next join', async () => {
    await running()
    const announce = () =>
      wire.handlers.get('media:new_producer')!({ producer_id: 'p9', user_id: 'u9', connection_id: 'c9', kind: 'audio' })
    const asks = () => wire.sent.filter((m) => m.type === 'media:consume').map((m) => m.data.producer_id)

    announce()
    announce()
    await vi.advanceTimersByTimeAsync(1_000)
    expect(asks()).toEqual(['p9'])

    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(1_000)
    announce()
    await vi.advanceTimersByTimeAsync(1_000)
    expect(asks()).toEqual(['p9', 'p9'])
  })

  it('makes no next try when the connection of the last one came up after all', async () => {
    const store = await running()
    media.connects = false
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(22_000)
    turn('connected', ...open())
    expect(store.mediaLink).toBe('up')
    await vi.advanceTimersByTimeAsync(10 * MINUTES)
    expect(joinedAt()).toEqual([0])
  })

  it('leaves a call that runs alone while one of its connections takes long to come up', async () => {
    const store = await running()
    const [, recv] = open()
    turn('connecting', recv)
    await vi.advanceTimersByTimeAsync(10 * MINUTES)
    turn('connected', recv)
    expect(joins()).toEqual([])
    expect(store.mediaLink).toBe('up')
  })

  it('a connection of a try that says itself that it failed is followed from then on', async () => {
    const store = await running()
    media.connects = false
    turn('failed', ...open())
    for (let s = 0; s < 1_200; s++) {
      await vi.advanceTimersByTimeAsync(1_000)
      const t = Date.now()
      if (joins().some((m) => t - m.at >= 13_000 && t - m.at < 14_000)) turn('failed', ...open())
    }
    expect(joinedAt()).toEqual([0, 18, 41, 74, 127, 200])
    expect(store.mediaLink).toBe('lost')
    expect(store.isInCall).toBe(true)
  })

  it('does not join a second time beside media:room_closed, in either order', async () => {
    await running()
    const moved = () => wire.handlers.get('media:room_closed')!({ room_id: 'r1', reason: 'rehomed' })

    // The word first: the transports it closed say nothing more.
    const old = open()
    moved()
    turn('failed', ...old)
    await vi.advanceTimersByTimeAsync(MINUTES)
    expect(joins()).toHaveLength(1)

    // The failure first, and the word in the pause before its next try.
    turn('connected', ...open())
    wire.answers.delete('media:transport_created')
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(2_000)
    wire.answers.set('media:transport_created', transportCreated())
    wire.sent.length = 0
    moved()
    await vi.advanceTimersByTimeAsync(MINUTES)
    expect(joins()).toHaveLength(1)
  })

  it('leaves the call to its socket when that is gone too: one join, on the next one', async () => {
    const store = await running()
    wire.status = 'disconnected'
    wire.connectionId = null

    turn('failed', ...open())
    expect(store.mediaLink).toBe('reconnecting')
    await vi.advanceTimersByTimeAsync(3_000)
    expect(joins()).toEqual([])
    socketBack('c2')
    await vi.advanceTimersByTimeAsync(MINUTES)

    expect(rest.calls).toEqual(['start r1 on c2', 'join r1 on c2'])
    expect(joins().map((m) => [m.on, m.data.replaces])).toEqual([['c2', 'c1']])
  })

  it('uses no try up while the socket is gone, however long that takes', async () => {
    const store = await running()
    wire.answers.delete('media:transport_created')
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(2_000)
    wire.status = 'disconnected'
    wire.connectionId = null
    wire.sent.length = 0
    await vi.advanceTimersByTimeAsync(30 * MINUTES)
    expect(joins()).toEqual([])
    // Not "it did not come back, leave the call": nothing was tried.
    expect(store.mediaLink).toBe('reconnecting')
    wire.answers.set('media:transport_created', transportCreated())
    socketBack('c2')
    await vi.advanceTimersByTimeAsync(MINUTES)
    expect(joins().map((m) => m.on)).toEqual(['c2'])
  })

  it('a socket that proves dead under the try: asked again on the next one at once, which names the seat it replaces', async () => {
    const store = await running()
    wire.silent.add('media:router_capabilities').add('media:transport_created')

    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(1_000)
    // A computer that woke: the socket's end is found a moment later, and it is back 3 s after that.
    wire.status = 'disconnected'
    wire.connectionId = null
    await vi.advanceTimersByTimeAsync(3_000)
    wire.silent.clear()
    socketBack('c2')
    await vi.advanceTimersByTimeAsync(MINUTES)

    expect(joins().map((m) => [m.on, m.data.replaces])).toEqual([
      ['c1', undefined],
      ['c2', 'c1'],
    ])
    expect(joinedAt()).toEqual([0, 4])
    expect(media.produced).toHaveLength(4)
    expect(store.isInCall).toBe(true)
  })

  it('a socket that comes back and is gone twice more within one join: the call is followed to the last one', async () => {
    const store = await running()
    wire.silent.add('media:router_capabilities').add('media:transport_created')
    socketBack('c2')
    await vi.advanceTimersByTimeAsync(2_000)
    socketBack('c3')
    await vi.advanceTimersByTimeAsync(2_000)
    wire.silent.clear()
    socketBack('c4')
    await vi.advanceTimersByTimeAsync(MINUTES)

    expect(store.isInCall).toBe(true)
    expect(shown.errors).toEqual([])
    expect(joins().map((m) => [m.on, m.data.replaces])).toEqual([
      ['c2', 'c1'],
      ['c3', 'c1'],
      ['c4', 'c1'],
    ])
    expect(media.produced.slice(2).map((p) => p.kind)).toEqual(['audio', 'video'])
    // The camera of before was stopped with the socket it rode; the one that runs is one.
    expect(streams.map((s) => s.tracks.every((t) => t.stopped))).toEqual([true, false])
  })

  it('a room that moves once more while a join for the last move gets no answer: the call is followed', async () => {
    const store = await running()
    const moved = () => wire.handlers.get('media:room_closed')!({ room_id: 'r1', reason: 'rehomed' })
    wire.silent.add('media:router_capabilities').add('media:transport_created')
    moved()
    await vi.advanceTimersByTimeAsync(2_000)
    moved()
    await vi.advanceTimersByTimeAsync(9_000)
    expect(joins()).toHaveLength(2)
    // The second wait was begun in silence, and ends with none.
    wire.silent.clear()
    await vi.advanceTimersByTimeAsync(MINUTES)

    expect(store.isInCall).toBe(true)
    expect(shown.errors).toEqual([])
    expect(joins()).toHaveLength(3)
    expect(media.produced.slice(2).map((p) => p.kind)).toEqual(['audio', 'video'])
  })

  it('a try that failed leaves the next rejoin what it needs: the camera, and the seat to replace', async () => {
    const store = await running()
    wire.answers.delete('media:transport_created')
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(2_000)

    wire.answers.set('media:transport_created', transportCreated())
    wire.sent.length = 0
    socketBack('c2')
    await vi.advanceTimersByTimeAsync(MINUTES)

    expect(joins().map((m) => [m.on, m.data.replaces])).toEqual([['c2', 'c1']])
    expect(media.produced.slice(2).map((p) => p.kind)).toEqual(['audio', 'video'])
    expect(store.isInCall).toBe(true)
  })

  it('starts the tries again on a new socket after they were used up', async () => {
    const store = await running()
    wire.answers.delete('media:transport_created')
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(10 * MINUTES)
    expect(store.mediaLink).toBe('lost')

    wire.answers.set('media:transport_created', transportCreated())
    socketBack('c2')
    expect(store.mediaLink).toBe('reconnecting')
    await vi.advanceTimersByTimeAsync(1_000)
    wire.sent.length = 0
    t0 = Date.now()
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(1_000)
    expect(joinedAt()).toEqual([0])
  })

  it('leaves a call alone in which no media ever ran, as before', async () => {
    const store = await inCall()
    wire.sent.length = 0
    turn('connecting', ...open())
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(10 * MINUTES)
    expect(joins()).toEqual([])
    expect(store.mediaLink).toBe('up')
  })

  it('never takes the person back into a call they left in the pause', async () => {
    const store = await running()
    wire.answers.delete('media:transport_created')
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(2_000)
    wire.sent.length = 0

    store.leaveRoom()
    expect(store.mediaLink).toBe('up')
    // Nor does the pause of the old call end in the next one, whose media is not up yet.
    wire.answers.set('media:transport_created', transportCreated())
    media.connects = false
    await inCall()
    await vi.advanceTimersByTimeAsync(10 * MINUTES)
    expect(joins()).toEqual([])
  })

  it(`'0' in ${REJOIN_KEY}: the page notes it and does nothing, as before`, async () => {
    localStorage.setItem(REJOIN_KEY, '0')
    const store = await running()
    turn('failed', ...open())
    await vi.advanceTimersByTimeAsync(10 * MINUTES)
    expect(joins()).toEqual([])
    expect(store.mediaLink).toBe('up')
  })
})

// The call belongs to the session that joined it. The page and its store live
// on past a sign-out; the call, its camera and its microphone do not.
describe('#5070: a session that ends takes its call with it', () => {
  /** Another tab signs out: the hint goes there, and this tab hears of it. */
  function signedOutInAnotherTab() {
    localStorage.removeItem('roomler-signed-in')
    window.dispatchEvent(new StorageEvent('storage', { key: 'roomler-signed-in', oldValue: '1', newValue: null }))
  }
  /** The next sign-in in this tab: its socket connects. */
  async function signInAgain() {
    markSignedIn()
    socketBack('c2')
    await new Promise((r) => setTimeout(r, 20))
  }
  /** A camera prompt, or a screen picker, that stays open until `answer`. */
  function heldPrompt(name: 'getUserMedia' | 'getDisplayMedia') {
    let answer!: () => void
    const held = new Promise<void>((r) => (answer = r))
    const asked = vi.fn()
    Object.assign(navigator.mediaDevices, {
      [name]: async () => {
        asked()
        await held
        const s = new FakeMediaStream([fakeTrack('video')])
        streams.push(s)
        return s
      },
    })
    return { answer, asked }
  }

  beforeEach(() => markSignedIn())
  afterEach(() => localStorage.removeItem('roomler-signed-in'))

  for (const [what, end] of [
    ['the Logout button', () => useAuthStore().logout()],
    ['a sign-out in another tab', async () => signedOutInAnotherTab()],
    ['a session the server refused', async () => clearSignedIn()],
  ] as const) {
    it(`${what}: the call is left, its camera and microphone stop, and the next sign-in joins nothing`, async () => {
      const store = await inCall()
      await end()
      expect(store.isInCall).toBe(false)
      expect(store.roomId).toBeNull()
      expect(streams[0].tracks.every((t) => t.stopped)).toBe(true)
      expect(media.transports.every((t) => t.closed)).toBe(true)

      wire.sent.length = 0
      await signInAgain()
      expect(rest.calls).toEqual([])
      expect(sentTypes()).toEqual([])
      expect(streams).toHaveLength(1)
    })
  }

  it('during a join: it stops there, and the next sign-in joins nothing', async () => {
    let answer!: (frame: Record<string, unknown>) => void
    wire.answers.set('media:transport_created', new Promise((r) => (answer = r)) as never)
    const store = useConferenceStore()
    const joining = store.joinRoom('t1', 'r1', 'Room').then(
      () => 'joined',
      () => 'stopped',
    )
    signedOutInAnotherTab()
    answer(transportCreated())
    expect(await joining).toBe('stopped')
    expect(store.isInCall).toBe(false)
    expect(media.transports).toHaveLength(0)

    wire.sent.length = 0
    await signInAgain()
    expect(sentTypes()).toEqual([])
  })

  it('while the camera prompt is open: what it hands over is stopped', async () => {
    const store = useConferenceStore()
    await store.joinRoom('t1', 'r1', 'Room')
    const prompt = heldPrompt('getUserMedia')
    const producing = store.produceLocalMedia().catch(() => {})
    expect(prompt.asked).toHaveBeenCalled()
    signedOutInAnotherTab()
    prompt.answer()
    await producing
    expect(streams[0].tracks.every((t) => t.stopped)).toBe(true)
    expect(store.localStream).toBeNull()
    expect(media.produced).toHaveLength(0)
  })

  it('while the screen picker is open: what it hands over is stopped', async () => {
    const store = await inCall()
    const picker = heldPrompt('getDisplayMedia')
    const sharing = store.startScreenShare().catch(() => {})
    expect(picker.asked).toHaveBeenCalled()
    signedOutInAnotherTab()
    picker.answer()
    await sharing
    expect(streams[1].tracks.every((t) => t.stopped)).toBe(true)
    expect(store.isScreenSharing).toBe(false)
  })
})
