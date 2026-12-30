// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5280 — a socket that comes back while the page's first join waits, for the
// browser's camera question above all, made two joins side by side: the page's
// own, and the store's rejoin (#5041). Both asked for the camera, the second
// stream replaced the first, and nobody stopped the first one's tracks.
//
// Now only the join that asked for the camera brings it. A rejoin brings back
// what the page had when it began, and the join waits for it before it sends.
//
// These run the REAL view over the REAL conference store. The socket, the
// server's two seats (the call and its media room), mediasoup-client and the
// camera are fakes that count: what is live, sent and joined is read there.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils'
import { defineComponent, h, watch } from 'vue'
import { createPinia, setActivePinia } from 'pinia'
import { createVuetify } from 'vuetify'
import * as components from 'vuetify/components'
import * as directives from 'vuetify/directives'
import { createMemoryHistory, createRouter, type Router } from 'vue-router'

/** The page's socket and the server behind it. */
const wire = vi.hoisted(() => ({
  connectionId: 'c1' as string | null,
  handlers: new Map<string, (data: Record<string, unknown>) => void>(),
  answers: new Map<string, Record<string, unknown>>(),
  /** The connections in the call, and the ones in its media room. */
  members: new Set<string>(),
  seats: new Set<string>(),
}))
/** What mediasoup-client holds. */
const media = vi.hoisted(() => ({
  transports: [] as { closed: boolean }[],
  producers: [] as { kind: string; closed: boolean; paused: boolean; transport: { closed: boolean } }[],
  /** A produce of this kind waits for the server's answer until its transport closes. */
  holds: null as string | null,
  held: 0,
  loadGate: null as Promise<void> | null,
  onLoad: null as (() => void) | null,
}))
const hoisted = vi.hoisted(() => ({
  async stub(name: string) {
    const { defineComponent, h } = await import('vue')
    return { default: defineComponent({ name, render: () => h('div', { 'data-stub': name }) }) }
  },
}))

vi.mock('@/stores/ws', () => ({
  useWsStore: () => ({
    status: 'connected',
    get connectionId() {
      return wire.connectionId
    },
    send: (type: string) => {
      if (type === 'media:join') wire.seats.add(wire.connectionId!)
      if (type === 'media:leave') wire.seats.delete(wire.connectionId!)
    },
    onMediaMessage: (type: string, handler: (data: Record<string, unknown>) => void) => {
      wire.handlers.set(type, handler)
    },
    offMediaMessage: (type: string) => {
      wire.handlers.delete(type)
    },
    waitForMessage: (type: string) =>
      wire.answers.has(type) ? Promise.resolve(wire.answers.get(type)) : Promise.reject(new Error(`no ${type}`)),
    failWait: () => {},
    waitForConnectionId: async () => wire.connectionId,
  }),
}))
vi.mock('mediasoup-client', () => {
  // As the library does it: closing a transport closes its producers, stops
  // their tracks, and refuses a produce that still waits.
  const transport = () => {
    const closing: (() => void)[] = []
    const rec = { closed: false }
    media.transports.push(rec)
    return {
      id: `t${media.transports.length}`,
      on: () => {},
      close: () => {
        rec.closed = true
        for (const f of closing) f()
      },
      produce: async ({ track }: { track: { kind: string; readyState: string; stop: () => void } }) => {
        if (rec.closed) throw new Error('closed')
        if (track.readyState === 'ended') throw new Error('track ended')
        if (media.holds === track.kind) {
          media.held += 1
          await new Promise<void>((_, reject) =>
            closing.push(() => {
              track.stop()
              reject(new Error('closed'))
            }),
          )
        }
        const p = { kind: track.kind, closed: false, paused: false, transport: rec }
        media.producers.push(p)
        const close = () => {
          p.closed = true
          track.stop()
        }
        closing.push(close)
        return {
          id: `p${media.producers.length}`,
          kind: track.kind,
          track,
          pause: () => (p.paused = true),
          resume: () => (p.paused = false),
          close,
        }
      },
    }
  }
  return {
    Device: class {
      rtpCapabilities = {}
      async load() {
        media.onLoad?.()
        if (media.loadGate) await media.loadGate
      }
      createSendTransport = transport
      createRecvTransport = transport
    },
  }
})
vi.mock('@/composables/usePictureInPicture', () => ({
  usePictureInPicture: () => ({
    isSupported: { value: false },
    isPiPActive: { value: false },
    requestPiP: async () => null,
    exitPiP: async () => {},
  }),
}))
vi.mock('@/composables/useAudioPlayback', () => ({
  useAudioPlayback: () => ({ handlePlaybackMessage: () => {}, stopCurrentPlayback: () => {} }),
}))
vi.mock('@/composables/useBlackPictureTiles', () => ({
  useBlackPictureTiles: () => ({ isBlack: () => false, report: () => {} }),
}))
vi.mock('@/components/conference/layouts/TiledLayout.vue', () => hoisted.stub('TiledLayout'))
vi.mock('@/components/conference/layouts/SpotlightLayout.vue', () => hoisted.stub('SpotlightLayout'))
vi.mock('@/components/conference/layouts/SidebarLayout.vue', () => hoisted.stub('SidebarLayout'))
vi.mock('@/components/conference/LayoutSwitcher.vue', () => hoisted.stub('LayoutSwitcher'))
vi.mock('@/components/conference/ConferenceFilesPanel.vue', () => hoisted.stub('ConferenceFilesPanel'))
vi.mock('@/components/chat/MessageBubble.vue', () => hoisted.stub('MessageBubble'))
vi.mock('@/components/chat/MessageEditor.vue', () => hoisted.stub('MessageEditor'))

import i18n from '@/plugins/i18n'
import KeyedRouterView from '@/components/layout/KeyedRouterView.vue'
import ConferenceView from '@/views/conference/ConferenceView.vue'
import { useConferenceStore } from '@/stores/conference'
import { useRoomStore } from '@/stores/rooms'
import { useMessageStore } from '@/stores/messages'
import { useAuthStore } from '@/stores/auth'
import { useSnackbar } from '@/composables/useSnackbar'
import { clearSignedIn, markSignedIn } from '@/api/session'

const vuetify = createVuetify({ components, directives })

class FakeTrack extends EventTarget {
  enabled = true
  readyState = 'live'
  constructor(readonly kind: 'audio' | 'video') {
    super()
  }
  stop() {
    this.readyState = 'ended'
  }
}
class FakeStream extends EventTarget {
  constructor(private tracks: FakeTrack[] = []) {
    super()
  }
  getTracks = () => this.tracks
  getAudioTracks = () => this.tracks.filter((t) => t.kind === 'audio')
  getVideoTracks = () => this.tracks.filter((t) => t.kind === 'video')
}

/** Every track the browser handed out in a cell. */
let tracks: FakeTrack[] = []
const live = () => tracks.filter((t) => t.readyState === 'live').length
const named = (name: string) => Object.assign(new Error(name), { name })
/** The browser's camera questions: answered at once, or open until the cell answers. */
let asked: { grant: () => Promise<void>; refuse: () => Promise<void> }[] = []
let held = false

let router: Router
let wrapper: VueWrapper | null = null
let conference: ReturnType<typeof useConferenceStore>
let rooms: ReturnType<typeof useRoomStore>
/** Every word the page showed. */
let words: string[] = []

beforeAll(() => {
  const g = globalThis as unknown as Record<string, unknown>
  g.ResizeObserver ??= class {
    observe() {}
    unobserve() {}
    disconnect() {}
  }
  g.visualViewport ??= Object.assign(new EventTarget(), {
    width: 1024,
    height: 768,
    offsetLeft: 0,
    offsetTop: 0,
    pageLeft: 0,
    pageTop: 0,
    scale: 1,
  })
})

function ask(): Promise<FakeStream> {
  return new Promise((resolve, reject) => {
    const grant = async () => {
      const both = [new FakeTrack('audio'), new FakeTrack('video')]
      tracks.push(...both)
      resolve(new FakeStream(both))
      await settle()
    }
    const refuse = async () => {
      reject(named('NotAllowedError'))
      await settle()
    }
    asked.push({ grant, refuse })
    if (!held) void grant()
  })
}

beforeEach(() => {
  setActivePinia(createPinia())
  markSignedIn()
  wire.connectionId = 'c1'
  wire.handlers.clear()
  wire.answers.clear()
  wire.members.clear()
  wire.seats.clear()
  const side = { id: 't', ice_parameters: {}, ice_candidates: [], dtls_parameters: {} }
  wire.answers.set('media:router_capabilities', { rtp_capabilities: {} })
  wire.answers.set('media:transport_created', { send_transport: side, recv_transport: side, ice_servers: [] })
  media.transports.length = 0
  media.producers.length = 0
  media.holds = null
  media.held = 0
  media.loadGate = null
  media.onLoad = null
  tracks = []
  asked = []
  held = false
  Object.defineProperty(navigator, 'mediaDevices', {
    value: { getUserMedia: ask, enumerateDevices: async () => [] },
    writable: true,
    configurable: true,
  })
  words = []
  const snackbar = useSnackbar()
  snackbar.state.text = ''
  for (const level of ['log', 'warn', 'error'] as const) vi.spyOn(console, level).mockImplementation(() => {})

  conference = useConferenceStore()
  vi.spyOn(conference, 'startActiveSpeaker').mockImplementation(() => {})
  rooms = useRoomStore()
  const messages = useMessageStore()
  useAuthStore().user = { id: 'u1', display_name: 'Me' } as never
  vi.spyOn(rooms, 'fetchRoom').mockImplementation(async (_t: string, id: string) => {
    rooms.current = { id, name: `Room ${id}`, participant_count: 0 } as never
    return rooms.current as never
  })
  vi.spyOn(rooms, 'startCall').mockResolvedValue(undefined as never)
  vi.spyOn(rooms, 'joinCall').mockImplementation(async () => void wire.members.add(wire.connectionId!) as never)
  vi.spyOn(rooms, 'leaveCall').mockImplementation(async () => void wire.members.delete(wire.connectionId!))
  vi.spyOn(rooms, 'fetchParticipants').mockResolvedValue([] as never)
  vi.spyOn(rooms, 'fetchMembers').mockResolvedValue([] as never)
  vi.spyOn(rooms, 'markAllRead').mockResolvedValue(undefined as never)
  vi.spyOn(messages, 'fetchMessages').mockResolvedValue(undefined as never)

  router = createRouter({
    history: createMemoryHistory(),
    routes: [
      {
        path: '/tenant/:tenantId/room/:roomId/call',
        name: 'room-call',
        component: ConferenceView,
        meta: { remountOn: 'roomId' },
      },
      { path: '/tenant/:tenantId', name: 'tenant-home', component: { render: () => h('div', 'home') } },
    ],
  })
})

afterEach(() => {
  stopWords?.()
  stopWords = null
  wrapper?.unmount()
  wrapper = null
  conference.leaveRoom()
  document.body.innerHTML = ''
  vi.restoreAllMocks()
})

async function settle() {
  for (let i = 0; i < 6; i++) await flushPromises()
}
let stopWords: (() => void) | null = null
async function openCallPage() {
  await router.push('/tenant/T/room/A/call')
  await router.isReady()
  wrapper = mount(defineComponent({ render: () => h(KeyedRouterView) }), {
    global: { plugins: [vuetify, i18n, router] },
    attachTo: document.body,
  })
  const { state } = useSnackbar()
  stopWords = watch(
    () => state.text,
    (text) => {
      if (text) words.push(text)
    },
    { flush: 'sync' },
  )
  await settle()
}
const readyToJoin = () => !!document.body.textContent?.includes('Ready to join?')
async function clickJoin() {
  const button = [...document.body.querySelectorAll('button')].find((b) => /^\s*Join/.test(b.textContent ?? ''))
  expect(button, 'the page has a Join button').toBeTruthy()
  button!.click()
  await settle()
}
/** The socket ended, and with it its part of the call on the server; it is back under another id. */
async function socketBack(id: string) {
  wire.members.delete(wire.connectionId!)
  wire.seats.delete(wire.connectionId!)
  wire.connectionId = id
  window.dispatchEvent(new CustomEvent('ws:reconnected'))
  await settle()
}
/** The next `call/join` waits until the function returned here runs. */
function holdNextCallJoin() {
  let go!: (error?: Error) => void
  const gate = new Promise<void>((resolve, reject) => (go = (e) => (e ? reject(e) : resolve())))
  vi.mocked(rooms.joinCall).mockImplementationOnce(async () => {
    await gate
    wire.members.add(wire.connectionId!)
    return undefined as never
  })
  return async (error?: Error) => {
    go(error)
    await settle()
  }
}
/** The next join of the media waits in the browser until the function returned
 *  here runs. A room that moved is followed with no `call/join` before it (#5325). */
function holdNextMediaJoin() {
  let go!: () => void
  media.loadGate = new Promise<void>((resolve) => (go = resolve))
  return async () => {
    media.loadGate = null
    go()
    await settle()
  }
}
/** The first join, up to the open camera question. */
async function joinToTheQuestion() {
  held = true
  await openCallPage()
  await clickJoin()
  expect(asked).toHaveLength(1)
}

const sending = () => media.producers.filter((p) => !p.closed).map((p) => p.kind).sort()
/** One call: one membership, one seat, one set of tracks, one of producers. */
function expectOneCall(on: string) {
  expect(conference.isInCall).toBe(true)
  expect([...wire.members], 'in the call').toEqual([on])
  expect([...wire.seats], 'in the media room').toEqual([on])
  expect(media.transports.filter((t) => !t.closed), 'open transports').toHaveLength(2)
  expect(live(), 'live tracks').toBe(2)
  expect(sending()).toEqual(['audio', 'video'])
  const stream = conference.localStream as unknown as FakeStream
  expect(stream.getTracks().every((t) => t.readyState === 'live'), "the page's own stream").toBe(true)
}
function expectNothingLeft() {
  expect(conference.isInCall).toBe(false)
  expect(live(), 'live tracks').toBe(0)
  expect(sending()).toEqual([])
  expect(media.transports.filter((t) => !t.closed)).toEqual([])
  expect(conference.localStream).toBeNull()
  expect([...wire.members], 'in the call').toEqual([])
}

describe('#5280: the socket comes back while the camera question is open', () => {
  /** What moves the call while the question is open. */
  const moves = [
    ['the socket comes back', () => socketBack('c2'), 'c2', holdNextCallJoin],
    [
      'the media room moves to another pod',
      async () => {
        wire.handlers.get('media:room_closed')!({ room_id: 'A', reason: 'rehomed' })
        await settle()
      },
      'c1',
      holdNextMediaJoin,
    ],
  ] as const

  for (const [what, move, on, holdNext] of moves) {
    it(`${what}, then the answer: one call, one camera, and none after a leave`, async () => {
      await joinToTheQuestion()
      await move()
      expect(asked, 'the camera is asked for once').toHaveLength(1)
      await asked[0].grant()
      expectOneCall(on)
      expect(readyToJoin()).toBe(false)
      expect(words).toEqual([])
      conference.leaveRoom()
      expect(live()).toBe(0)
    })

    it(`${what}, and the answer comes while the call is joined again: the same`, async () => {
      await joinToTheQuestion()
      const joined = holdNext()
      await move()
      await asked[0].grant()
      expect(readyToJoin(), 'the join waits').toBe(true)
      await joined()
      expect(asked).toHaveLength(1)
      expectOneCall(on)
      expect(readyToJoin()).toBe(false)
      expect(words).toEqual([])
      conference.leaveRoom()
      expect(live()).toBe(0)
    })
  }

  it('a second question, if there were one, answered first: no track stays live after a leave', async () => {
    await joinToTheQuestion()
    await socketBack('c2')
    for (const q of [...asked].reverse()) await q.grant()
    expectOneCall('c2')
    conference.leaveRoom()
    expect(live()).toBe(0)
  })

  it('a leave while the answered camera waits for the rejoin stops it at once', async () => {
    await joinToTheQuestion()
    const joined = holdNextCallJoin()
    await socketBack('c2')
    await asked[0].grant()
    conference.leaveRoom()
    expect(live()).toBe(0)
    await joined()
    expectNothingLeft()
  })

  it('a session that ends then: nothing is live, and nothing is joined', async () => {
    await joinToTheQuestion()
    const joined = holdNextCallJoin()
    await socketBack('c2')
    clearSignedIn()
    await asked[0].grant()
    expect(live()).toBe(0)
    await joined()
    expectNothingLeft()
    expect(words).toEqual([])
  })

  it.each([
    ['after the rejoin', false],
    ['while the call is joined again', true],
  ])('a refused camera %s: one message, and no call', async (_when, during) => {
    await joinToTheQuestion()
    const joined = during ? holdNextCallJoin() : null
    await socketBack('c2')
    for (const q of asked) await q.refuse()
    await joined?.()
    expect(words).toEqual(['Camera/microphone access denied. Please allow permissions in your browser settings.'])
    expect(readyToJoin()).toBe(true)
    expectNothingLeft()
  })

  it.each([
    ['answered while it ran', async () => asked[0].grant(), async () => {}],
    ['answered afterwards', async () => {}, async () => asked[0].grant()],
    ['refused afterwards', async () => {}, async () => asked[0].refuse()],
  ])('a rejoin that fails says why, and the join adds nothing: the question %s', async (_when, before, after) => {
    await joinToTheQuestion()
    const joined = holdNextCallJoin()
    await socketBack('c2')
    await before()
    await joined(new Error('no room for you'))
    await after()
    expect(words).toEqual([
      'The call dropped with the connection, and joining it again failed: no room for you',
    ])
    expect(readyToJoin()).toBe(true)
    expectNothingLeft()
  })

  it('a rejoin that gives up says why, and the join adds nothing', async () => {
    await joinToTheQuestion()
    // The room moves again in every pass, up to the last one the store makes.
    media.onLoad = () => wire.handlers.get('media:room_closed')!({ room_id: 'A', reason: 'rehomed' })
    await socketBack('c2')
    await asked[0].grant()
    expect(words).toHaveLength(1)
    expect(words[0]).toContain('kept moving while the call was joined again')
    expect(readyToJoin()).toBe(true)
    expectNothingLeft()
  })

  it('the person has gone on to another page: the call runs there, with one camera', async () => {
    await joinToTheQuestion()
    await router.push('/tenant/T')
    await settle()
    await socketBack('c2')
    await asked[0].grant()
    expect(document.body.textContent).toContain('home')
    expectOneCall('c2')
    expect(words).toEqual([])
  })
})

describe('#5280: the socket comes back while the first join does something else', () => {
  it.each(['audio', 'video'])('sends its %s: the rejoin takes over, and the join opens the call', async (kind) => {
    await openCallPage()
    media.holds = kind
    await clickJoin()
    expect(media.held).toBe(1)
    media.holds = null
    await socketBack('c2')
    expectOneCall('c2')
    expect(readyToJoin()).toBe(false)
    expect(words).toEqual([])
    conference.leaveRoom()
    expect(live()).toBe(0)
  })

  it('sends, and the rejoin fails: one message, and no call', async () => {
    await openCallPage()
    media.holds = 'video'
    await clickJoin()
    vi.mocked(rooms.joinCall).mockRejectedValueOnce(new Error('no room for you'))
    await socketBack('c2')
    expect(words).toEqual([
      'The call dropped with the connection, and joining it again failed: no room for you',
    ])
    expect(readyToJoin()).toBe(true)
    expectNothingLeft()
  })

  it('sends, and the person leaves while the rejoin runs: nothing is left', async () => {
    await openCallPage()
    media.holds = 'video'
    await clickJoin()
    const joined = holdNextCallJoin()
    await socketBack('c2')
    conference.leaveRoom()
    await joined()
    expectNothingLeft()
  })

  it('sets up its media, before the store listens for the socket: the call is joined again', async () => {
    let loaded!: () => void
    media.loadGate = new Promise((r) => (loaded = r))
    await openCallPage()
    await clickJoin()
    await socketBack('c2')
    media.loadGate = null
    loaded()
    await settle()
    expectOneCall('c2')
    expect(asked).toHaveLength(1)
    expect(readyToJoin()).toBe(false)
  })
})

describe('#5280: a rejoin brings back what the page had when it began', () => {
  it('a person who joined to listen stays, and is not asked for a camera', async () => {
    await joinToTheQuestion()
    await asked[0].refuse()
    await clickJoin()
    await asked[1].refuse()
    expect(conference.isInCall).toBe(true)
    words.length = 0

    await socketBack('c2')
    // The browser that refused the camera refuses it again, if it is asked.
    for (const q of asked.slice(2)) await q.refuse()
    expect(words).toEqual([])
    expect(conference.isInCall).toBe(true)
    expect(asked).toHaveLength(2)
    expect([...wire.members]).toEqual(['c2'])
    expect([...wire.seats]).toEqual(['c2'])
  })

  it('a socket that changes again during the rejoin: the person still sends', async () => {
    await openCallPage()
    await clickJoin()
    const joined = holdNextCallJoin()
    await socketBack('c2')
    await socketBack('c3')
    await joined()
    expectOneCall('c3')
  })

  it('a person with the camera switched off has one: it comes back, switched off', async () => {
    await openCallPage()
    await clickJoin()
    conference.toggleVideo()
    await socketBack('c2')
    expectOneCall('c2')
    expect(media.producers.filter((p) => !p.closed).map((p) => [p.kind, p.paused])).toEqual([
      ['audio', false],
      ['video', true],
    ])
  })
})
