// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5302 — a join whose first track the media server does not answer. The
// server gives the wait up after some seconds and says so (`media:error` with
// the command it ends in `request`). The page must then say in words that the
// join did not work, stop the camera and the microphone, and join when the
// person clicks Join again. That click waits for the failed join's leave, so
// the leave has a bound too, and one that arrives late must not end the next
// join.
//
// These run the REAL view over the REAL conference, socket and room stores.
// The browser's WebSocket, the REST calls, mediasoup-client and the camera are
// stubbed, so what the server is told is read from the wire.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils'
import { defineComponent, h } from 'vue'
import { createPinia, setActivePinia } from 'pinia'
import { createVuetify } from 'vuetify'
import * as components from 'vuetify/components'
import * as directives from 'vuetify/directives'
import { createMemoryHistory, createRouter, type Router } from 'vue-router'

const hoisted = vi.hoisted(() => ({
  async stub(name: string) {
    const { defineComponent, h } = await import('vue')
    return { default: defineComponent({ name, render: () => h('div', { 'data-stub': name }) }) }
  },
}))

/** mediasoup-client asks the page for each track, and fails it with the page's own error. */
vi.mock('mediasoup-client', () => {
  type Ask = (
    what: { kind: string; rtpParameters: object; appData: object },
    done: (made: { id: string }) => void,
    failed: (e: Error) => void,
  ) => void
  const transport = (options: { id: string }) => {
    let ask: Ask | undefined
    return {
      id: options.id,
      on: (event: string, handler: Ask) => {
        if (event === 'produce') ask = handler
      },
      close: () => {},
      produce: ({ track, appData }: { track: { kind: string }; appData: object }) =>
        new Promise((resolve, reject) => {
          const made = ({ id }: { id: string }) =>
            resolve({ id, kind: track.kind, track, pause() {}, resume() {}, close() {} })
          ask!({ kind: track.kind, rtpParameters: {}, appData }, made, reject)
        }),
      consume: async (made: { id: string; producerId: string; kind: 'audio' | 'video' }) => ({
        ...made,
        track: new FakeTrack(made.kind),
        close() {},
      }),
    }
  }
  return {
    Device: class {
      rtpCapabilities = {}
      async load() {}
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
vi.mock('@/composables/usePush', () => ({
  subscribePush: vi.fn(() => Promise.resolve()),
  unsubscribePush: vi.fn(() => Promise.resolve()),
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
import { useWsStore } from '@/stores/ws'
import { useSnackbar } from '@/composables/useSnackbar'
import { markSignedIn } from '@/api/session'

const vuetify = createVuetify({ components, directives })

/** What the server says of a command its media worker did not answer. */
const NOT_ANSWERED = 'The media server did not answer in time — please try again'

type Frame = { type: string; data?: Record<string, unknown> }
type Answer = (frame: Frame) => Frame[]

/** The page's sockets, in the order it dialed them. */
let sockets: FakeSocket[] = []
/** What the server answers a frame with. A cell replaces it for the commands it is about. */
let answers: Map<string, Answer>
class FakeSocket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  readyState = FakeSocket.CONNECTING
  onopen: (() => void) | null = null
  onmessage: ((event: { data: string }) => void) | null = null
  onclose: (() => void) | null = null
  onerror: (() => void) | null = null
  sent: Frame[] = []
  id = ''
  constructor(readonly url: string) {
    sockets.push(this)
  }
  send(raw: string) {
    const frame = JSON.parse(raw) as Frame
    this.sent.push(frame)
    for (const answer of answers.get(frame.type)?.(frame) ?? []) this.hears(answer)
  }
  /** The server ends what the connection held in the call as its socket closes. */
  close() {
    this.readyState = FakeSocket.CLOSED
    members.delete(this.id)
  }
  accepted(id: string) {
    this.id = id
    this.readyState = FakeSocket.OPEN
    this.onopen?.()
    this.onmessage?.({ data: JSON.stringify({ type: 'connected', connection_id: id }) })
  }
  hears(frame: Frame) {
    queueMicrotask(() => this.onmessage?.({ data: JSON.stringify(frame) }))
  }
}
const sent = (type: string) => sockets.flatMap((s) => s.sent).filter((f) => f.type === type)

/** The connections the server has in the call. */
let members: Set<string>
/** The `call/*` requests the page made, in order. */
let calls: string[]
/** Set: a leave reaches the server only when it is called, and is answered then. */
let leaveArrives: (() => void) | null
let holdLeave: boolean
async function rest(input: string, init: { method?: string; body?: string } = {}) {
  const action = /\/call\/(start|join|leave)$/.exec(input)?.[1]
  if (action) {
    const { connection_id: connection } = JSON.parse(init.body ?? '{}') as { connection_id?: string }
    calls.push(connection ? `${action} ${connection}` : action)
    if (action === 'join') members.add(connection!)
    if (action === 'leave') {
      if (holdLeave) await new Promise<void>((arrive) => (leaveArrives = arrive))
      members.delete(connection!)
    }
  }
  return new Response('{}', { status: 200, headers: { 'content-type': 'application/json' } })
}

class FakeTrack extends EventTarget {
  enabled = true
  readyState = 'live'
  onended: (() => void) | null = null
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
let tracks: FakeTrack[] = []
const live = () => tracks.filter((t) => t.readyState === 'live').length

let router: Router
let wrapper: VueWrapper | null = null
let conference: ReturnType<typeof useConferenceStore>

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

beforeEach(() => {
  setActivePinia(createPinia())
  markSignedIn()
  vi.stubGlobal('WebSocket', FakeSocket)
  vi.stubGlobal('fetch', vi.fn(rest))
  vi.stubGlobal('MediaStream', FakeStream)
  sockets = []
  members = new Set()
  calls = []
  leaveArrives = null
  holdLeave = false
  tracks = []
  const side = { id: 't', ice_parameters: {}, ice_candidates: [], dtls_parameters: {} }
  answers = new Map<string, Answer>([
    [
      'media:join',
      () => [
        { type: 'media:router_capabilities', data: { rtp_capabilities: {} } },
        {
          type: 'media:transport_created',
          data: { send_transport: side, recv_transport: side, ice_servers: [] },
        },
      ],
    ],
    ['media:produce', (frame) => [{ type: 'media:produce_result', data: { id: `${frame.data?.kind}` } }]],
  ])
  Object.defineProperty(navigator, 'mediaDevices', {
    value: {
      enumerateDevices: async () => [],
      getUserMedia: async () => {
        const both = [new FakeTrack('audio'), new FakeTrack('video')]
        tracks.push(...both)
        return new FakeStream(both)
      },
    },
    writable: true,
    configurable: true,
  })
  useSnackbar().state.text = ''
  for (const level of ['log', 'warn', 'error'] as const) vi.spyOn(console, level).mockImplementation(() => {})

  conference = useConferenceStore()
  vi.spyOn(conference, 'startActiveSpeaker').mockImplementation(() => {})
  useAuthStore().user = { id: 'u1', display_name: 'Me' } as never
  const rooms = useRoomStore()
  vi.spyOn(rooms, 'fetchRoom').mockImplementation(async (_t: string, id: string) => {
    rooms.current = { id, name: `Room ${id}`, participant_count: 0 } as never
    return rooms.current as never
  })
  vi.spyOn(rooms, 'fetchParticipants').mockResolvedValue([] as never)
  vi.spyOn(rooms, 'fetchMembers').mockResolvedValue([] as never)
  vi.spyOn(rooms, 'markAllRead').mockResolvedValue(undefined as never)
  vi.spyOn(useMessageStore(), 'fetchMessages').mockResolvedValue(undefined as never)

  router = createRouter({
    history: createMemoryHistory(),
    routes: [
      {
        path: '/tenant/:tenantId/room/:roomId/call',
        name: 'room-call',
        component: ConferenceView,
        meta: { remountOn: 'roomId' },
      },
      {
        path: '/tenant/:tenantId/agent/:agentId/remote',
        name: 'agent-remote',
        component: { render: () => h('div', 'remote control') },
      },
      { path: '/tenant/:tenantId', name: 'tenant-home', component: { render: () => h('div', 'home') } },
    ],
  })
})

afterEach(() => {
  leaveArrives?.()
  wrapper?.unmount()
  wrapper = null
  conference.leaveRoom()
  useWsStore().disconnect()
  document.body.innerHTML = ''
  vi.useRealTimers()
  vi.restoreAllMocks()
  vi.unstubAllGlobals()
})

async function settle() {
  for (let i = 0; i < 6; i++) await flushPromises()
}
/** The page is open, and its socket has its id. */
async function openCallPage() {
  useWsStore().connect()
  sockets[0]!.accepted('c1')
  await router.push('/tenant/T/room/A/call')
  await router.isReady()
  wrapper = mount(defineComponent({ render: () => h(KeyedRouterView) }), {
    global: { plugins: [vuetify, i18n, router] },
    attachTo: document.body,
  })
  await settle()
}
const joinButton = () =>
  [...document.body.querySelectorAll('button')].find((b) => /^\s*Join/.test(b.textContent ?? ''))
const joinWaits = () => !!joinButton()?.classList.contains('v-btn--loading')
async function clickJoin() {
  const button = joinButton()
  expect(button, 'the page has a Join button').toBeTruthy()
  expect(joinWaits(), 'the Join button still waits').toBe(false)
  button!.click()
  await settle()
}
const said = () => useSnackbar().state.text

/** The server's word on a command its media worker did not answer. */
const unanswered = (request: string): Answer => () => [
  { type: 'media:error', data: { message: NOT_ANSWERED, request } },
]
/** The page's clocks stand still until the cell moves them. */
function clocks() {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval'] })
}
async function pass(ms: number) {
  await vi.advanceTimersByTimeAsync(ms)
  await settle()
}

/** "Ready to join?", the reason in words, and no camera or microphone. */
function expectJoinFailed(why: string) {
  expect(said()).toBe(`Failed to join call: ${why}`)
  expect(document.body.textContent).toContain('Ready to join?')
  expect(live(), 'live camera and microphone tracks').toBe(0)
  expect(conference.isInCall).toBe(false)
}
function expectInCall() {
  expect(document.body.textContent).not.toContain('Ready to join?')
  expect(conference.isInCall).toBe(true)
  expect(live()).toBe(2)
}

describe('#5302: the media server does not answer', () => {
  it.each([
    ['microphone', 'audio'],
    ['camera', 'video'],
  ])('the %s: the page says so at once and leaves, and the next click joins', async (_, kind) => {
    const produced = answers.get('media:produce')!
    answers.set('media:produce', (frame) =>
      frame.data?.kind === kind ? unanswered('media:produce')(frame) : produced(frame),
    )
    await openCallPage()
    await clickJoin()
    expectJoinFailed(NOT_ANSWERED)
    expect(sent('media:leave')).toHaveLength(1)
    expect(calls).toEqual(['start', 'join c1', 'leave c1'])

    answers.set('media:produce', produced)
    await clickJoin()
    expectInCall()
    expect([...members]).toEqual(['c1'])
    expect(sockets, 'a leave that is answered costs the page no socket').toHaveLength(1)
  })

  it('the join itself: it is asked once more at once, and then the page says so', async () => {
    const joined = answers.get('media:join')!
    answers.set('media:join', unanswered('media:join'))
    await openCallPage()
    await clickJoin()
    expectJoinFailed(NOT_ANSWERED)
    expect(sent('media:join')).toHaveLength(2)

    answers.set('media:join', joined)
    await clickJoin()
    expectInCall()
  })

  it('an error that names no command ends no wait', async () => {
    const produced = answers.get('media:produce')!
    answers.set('media:produce', (frame) => [
      { type: 'media:error', data: { message: 'Too many frames', code: 'rate_limited' } },
      ...produced(frame),
    ])
    await openCallPage()
    await clickJoin()
    expectInCall()
  })

  it('a join the server refuses: the page asks once more, and then says what the server said', async () => {
    answers.set('media:join', () => [
      { type: 'media:error', data: { message: 'Not a participant of this call' } },
    ])
    await openCallPage()
    clocks()
    await clickJoin()
    await pass(10_000)
    expect(sent('media:join')).toHaveLength(2)
    expect(said()).toBe('')
    await pass(10_000)
    expectJoinFailed('Not a participant of this call')
    expect(sent('media:join')).toHaveLength(2)
  })

  it('no word from the server at all: the page says so after its own wait', async () => {
    answers.delete('media:produce')
    await openCallPage()
    clocks()
    await clickJoin()
    expect(said()).toBe('')
    await pass(10_000)
    expectJoinFailed('The server did not answer in time — please try again')
  })
})

describe("#5302: another person's track is given up", () => {
  /** The server gives up the first `times` asks for p1, and answers every other. */
  function givesUp(times: number) {
    answers.set('media:consume', (frame) => {
      const { producer_id } = frame.data as { producer_id: string }
      if (producer_id === 'p1' && times-- > 0) return unanswered('media:consume')(frame)
      const data = { id: `to-${producer_id}`, producer_id, kind: 'audio', rtp_parameters: {} }
      return [{ type: 'media:consumer_created', data }]
    })
  }
  /** In a call with others: p1 is the first one's microphone, p2 the second one's. */
  async function joinOthers(others = [['p1', 'c8'], ['p2', 'c9']]) {
    await openCallPage()
    await clickJoin()
    for (const [producer_id, connection_id] of others) {
      sockets[0]!.hears({
        type: 'media:new_producer',
        data: { producer_id, user_id: `of-${connection_id}`, connection_id, kind: 'audio' },
      })
    }
    await settle()
  }
  const asked = () => sent('media:consume').map((f) => f.data?.producer_id)
  const heard = () => [...conference.remoteStreams.keys()]

  it('once: it is asked for once more, and comes', async () => {
    givesUp(1)
    await joinOthers()
    expect(asked()).toEqual(['p1', 'p1', 'p2'])
    expect(heard()).toEqual(['c8', 'c9'])
    expect(console.error).not.toHaveBeenCalled()
  })

  it('twice: one plain line in the console, and the next one is asked for at once', async () => {
    givesUp(2)
    await joinOthers()
    expect(asked()).toEqual(['p1', 'p1', 'p2'])
    expect(heard()).toEqual(['c9'])
    expect(vi.mocked(console.error).mock.calls.map(([line]) => line)).toEqual([
      "[conference] another person's track did not come:",
    ])
  })

  it('the call was joined again meanwhile: the old ask is not asked again', async () => {
    answers.set('media:consume', () => [])
    await joinOthers([['p1', 'c8']])
    expect(asked()).toEqual(['p1'])
    sockets[0]!.hears({ type: 'media:room_closed', data: { room_id: 'A', reason: 'rehomed' } })
    await settle()
    expect(sent('media:join')).toHaveLength(2)
    expectInCall()
    sockets[0]!.hears(unanswered('media:consume')({ type: 'media:consume' })[0]!)
    await settle()
    expect(asked()).toEqual(['p1'])
  })
})

describe("#5302: the failed join's leave is not answered", () => {
  /** A join that failed, whose leave the server has not got yet. */
  async function failedJoin() {
    const produced = answers.get('media:produce')!
    answers.set('media:produce', unanswered('media:produce'))
    holdLeave = true
    await openCallPage()
    clocks()
    await clickJoin()
    expectJoinFailed(NOT_ANSWERED)
    answers.set('media:produce', produced)
    expect(joinWaits(), 'the Join button waits for the leave').toBe(true)
  }

  it('the Join button waits 5 s for it, and the leave that comes late does not end the next join', async () => {
    // A join reads the call's list once. It gives the tiles their names.
    const rooms = useRoomStore()
    vi.mocked(rooms.fetchParticipants).mockImplementation(async () => {
      rooms.participants = [{ user_id: 'u2', display_name: 'Second person' }] as never
      return rooms.participants
    })
    const names = () => rooms.participants.map((p) => p.display_name)

    await failedJoin()
    await pass(4_900)
    expect(joinWaits()).toBe(true)
    expect(sockets).toHaveLength(1)
    await pass(200)
    expect(joinWaits(), 'the Join button after 5 s').toBe(false)

    // The next click waits for the page's new socket, and joins under its id.
    await clickJoin()
    expect(calls).toEqual(['start', 'join c1', 'leave c1'])
    expect(sockets).toHaveLength(2)
    expect(sockets[0]!.readyState).toBe(FakeSocket.CLOSED)
    sockets[1]!.accepted('c2')
    await settle()
    expectInCall()
    expect(calls).toEqual(['start', 'join c1', 'leave c1', 'start', 'join c2'])
    expect(names()).toEqual(['Second person'])

    // The late leave arrives now.
    leaveArrives!()
    await settle()
    expect([...members], 'who the server has in the call').toEqual(['c2'])
    expect(names(), 'the names of the call the page is in').toEqual(['Second person'])
    expectInCall()
    expect(sockets).toHaveLength(2)
  })

  /** The person opens another page while the leave is out. */
  async function open(path: string) {
    // Vuetify's back-button guard passes a navigation on from a timer.
    const opened = router.push(path)
    await pass(1)
    await opened
    await settle()
  }

  it('the person is joining another call by then: that join keeps its socket', async () => {
    await failedJoin()
    await open('/tenant/T/room/B/call')
    // The server has them in B's call, and the page is not in its media yet.
    const rooms = useRoomStore()
    let roomRead!: (room: never) => void
    vi.mocked(rooms.fetchRoom).mockReturnValueOnce(new Promise((read) => (roomRead = read)))
    await clickJoin()
    expect(calls).toEqual(['start', 'join c1', 'leave c1', 'start', 'join c1'])
    expect(conference.roomId).toBeNull()
    await pass(6_000)
    expect(sockets).toHaveLength(1)
    roomRead(null as never)
    await settle()
    expect(conference.roomId).toBe('B')
    expectInCall()
  })

  it('the person is on a remote-control page by then: the socket of its session stays', async () => {
    await failedJoin()
    await open('/tenant/T/agent/D/remote')
    await pass(6_000)
    expect(sockets).toHaveLength(1)
  })

  it('the person is in another call by then: its socket stays', async () => {
    await failedJoin()
    await open('/tenant/T/room/B/call')
    await clickJoin()
    expectInCall()
    await pass(6_000)
    expect(conference.roomId).toBe('B')
    expectInCall()
    expect(sockets).toHaveLength(1)
  })
})

// The store joins the call again by itself (`stores/conferenceRejoin.spec.ts`).
// The person sees still pictures meanwhile, so the page says what goes on.
describe('#5410: the call page says that its media connection failed', () => {
  const notice = () => document.body.querySelector('[data-testid="media-link-notice"]')?.textContent?.trim()

  it('while it joins again, and when it has given up', async () => {
    await openCallPage()
    await clickJoin()
    expectInCall()
    expect(notice()).toBeUndefined()

    conference.mediaLink = 'reconnecting'
    await settle()
    expect(notice()).toMatch(/Reconnecting/)
    conference.mediaLink = 'lost'
    await settle()
    expect(notice()).toMatch(/Leave the call and join it again/)
    conference.mediaLink = 'up'
    await settle()
    expect(notice()).toBeUndefined()
  })
})
