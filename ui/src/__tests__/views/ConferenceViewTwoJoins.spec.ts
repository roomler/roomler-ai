// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// One join at a time. A camera could stay on after leaving a call that was
// joined twice; and a call joined right after a hang-up could take the answer
// of the join before it, and had no sound and no picture. And a hang-up on the
// call page leaves the call without a network too (#5440).
//
// These run the REAL call page, its hang-up elsewhere, and the REAL conference,
// rooms and socket stores. The server is a fake that keeps what the real one
// keeps: who is in a call, who has a seat in its media room, and one queue a
// connection, which takes the next frame when it has answered the last one.
// mediasoup-client and the camera are fakes that count.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { mount, type VueWrapper } from '@vue/test-utils'
import { defineComponent, h, nextTick, watch } from 'vue'
import { createPinia, setActivePinia } from 'pinia'
import { createVuetify } from 'vuetify'
import * as components from 'vuetify/components'
import * as directives from 'vuetify/directives'
import { createMemoryHistory, createRouter, type Router } from 'vue-router'

type Frame = { type: string; data?: Record<string, unknown> }
type Request = 'start' | 'join' | 'leave' | 'room'

const server = vi.hoisted(() => ({
  n: 0,
  /** `<room>|<connection>`: who is in the call, and the seat each has in its media room. */
  members: new Set<string>(),
  seats: new Map<string, string>(),
  /** How long a `media:join` takes, and whether it is answered. */
  joinMs: 20,
  silent: false,
  /** The next requests of a kind, each waiting for the cell. */
  gates: { start: [], join: [], leave: [], room: [] } as Record<Request, Promise<void>[]>,
  /** No network (#5440): a request `fails` at once, or `hangs` and arrives when the network is back. */
  off: null as null | 'fails' | 'hangs',
  /** What waits for the network. */
  late: [] as (() => void)[],
  async reached() {
    if (server.off === 'fails') throw new TypeError('Failed to fetch')
    if (server.off) await new Promise<void>((r) => server.late.push(r))
  },
}))
const media = vi.hoisted(() => ({
  transports: [] as { id: string; closed: boolean; connectionState: string; say: (state: string) => void }[],
}))
const hoisted = vi.hoisted(() => ({
  async stub(name: string) {
    const { defineComponent, h } = await import('vue')
    return { default: defineComponent({ name, render: () => h('div', { 'data-stub': name }) }) }
  },
}))

vi.mock('@/api/client', () => ({
  api: {
    get: async (url: string) => {
      const room = url.match(/\/room\/(\w+)$/)
      if (room) await server.reached()
      if (room) await server.gates.room.shift()
      if (room) return { id: room[1], name: `Room ${room[1]}`, conference_status: 'in_progress', participant_count: 1 }
      return url.endsWith('/participant') ? [] : { items: [] }
    },
    post: async (url: string, body?: { connection_id?: string }) => {
      const call = url.match(/\/room\/(\w+)\/call\/(start|join|leave)$/)
      if (!call) return {}
      const [, room, what] = call as unknown as [string, string, Request]
      await new Promise((r) => setTimeout(r, 20))
      await server.reached()
      await server.gates[what].shift()
      const key = `${room}|${body?.connection_id}`
      if (what === 'join') server.members.add(key)
      if (what === 'leave') {
        // One that names no connection takes the person out on every device.
        const of = body?.connection_id ? key : `${room}|`
        for (const held of [server.members, server.seats])
          for (const k of [...held.keys()]) if (k.startsWith(of)) held.delete(k)
      }
      return {}
    },
    put: async () => ({}),
    delete: async () => ({}),
  },
}))
vi.mock('mediasoup-client', () => {
  class Transport {
    closed = false
    connectionState = 'new'
    private on_ = new Map<string, (...args: unknown[]) => void>()
    private closing: (() => void)[] = []
    constructor(readonly id: string) {
      media.transports.push(this)
    }
    on(event: string, f: (...args: unknown[]) => void) {
      this.on_.set(event, f)
    }
    say(state: string) {
      if (this.closed) return
      this.connectionState = state
      this.on_.get('connectionstatechange')?.(state)
    }
    /** The first track connects it, if the server still has the seat it is of. */
    private connect() {
      if (this.connectionState !== 'new') return
      this.say('connecting')
      setTimeout(() => {
        const seated = [...server.seats.values()].some((seat) => this.id.startsWith(`${seat}-`))
        if (seated && this.connectionState === 'connecting') this.say('connected')
      }, 100)
    }
    async produce({ track, appData, stopTracks }: { track: Track; appData: unknown; stopTracks?: boolean }) {
      if (this.closed || track.readyState === 'ended') throw new Error('cannot send this track')
      this.connect()
      const id = await new Promise<string>((resolve, reject) => {
        this.closing.push(() => reject(new Error('closed')))
        this.on_.get('produce')!(
          { kind: track.kind, rtpParameters: {}, appData },
          (answer: { id: string }) => resolve(answer.id),
          reject,
        )
      })
      const close = () => {
        if (stopTracks !== false) track.stop()
      }
      this.closing.push(close)
      return { id, kind: track.kind, track, pause() {}, resume() {}, close }
    }
    async consume({ id, producerId, kind }: { id: string; producerId: string; kind: string }) {
      if (this.closed) throw new Error('closed')
      this.connect()
      return { id, producerId, kind, track: Object.assign(new Track(kind), { over: this.id }), close() {} }
    }
    close() {
      this.closed = true
      this.connectionState = 'closed'
      for (const f of this.closing) f()
    }
  }
  const make = ({ id }: { id: string }) => new Transport(id)
  return {
    Device: class {
      rtpCapabilities = {}
      async load() {}
      createSendTransport = make
      createRecvTransport = make
    },
  }
})
vi.mock('@/plugins/router', () => ({
  default: { push: vi.fn(), currentRoute: { value: { meta: { auth: true } } } },
}))
vi.mock('@/composables/usePush', () => ({ subscribePush: async () => {}, unsubscribePush: async () => {} }))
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
import { markSignedIn } from '@/api/session'
import { useCallControls } from '@/composables/useCallControls'
import { useSnackbar } from '@/composables/useSnackbar'
import { useAuthStore } from '@/stores/auth'
import { useConferenceStore } from '@/stores/conference'
import { useMessageStore } from '@/stores/messages'
import { useWsStore } from '@/stores/ws'

const vuetify = createVuetify({ components, directives })

/** The other person in the call: a microphone and a camera. */
const OTHERS = ['audio', 'video'] as const

class Socket {
  static readonly CONNECTING = 0
  static readonly OPEN = 1
  static readonly CLOSING = 2
  static readonly CLOSED = 3
  readyState = 0
  onopen: (() => void) | null = null
  onmessage: ((e: { data: string }) => void) | null = null
  onclose: ((e: { code: number }) => void) | null = null
  onerror: (() => void) | null = null
  readonly id = `c${++server.n}`
  private queue = Promise.resolve()
  constructor(readonly url: string) {
    sockets.push(this)
    setTimeout(() => {
      if (this.readyState !== 0) return
      if (server.off) return this.drop()
      this.readyState = 1
      this.onopen?.()
      this.say({ type: 'connected', connection_id: this.id })
    }, 5)
  }
  private say(frame: object) {
    setTimeout(() => {
      if (this.readyState === 1) this.onmessage?.({ data: JSON.stringify(frame) })
    }, 5)
  }
  send(raw: string) {
    this.queue = this.queue.then(async () => {
      if (server.off) await new Promise<void>((r) => server.late.push(r))
      await this.take(JSON.parse(raw))
    })
  }
  private async take({ type, data }: Frame) {
    const key = `${data?.room_id}|${this.id}`
    const answer = (name: string, body: object) => this.say({ type: name, data: body })
    if (type === 'ping') this.say({ type: 'pong' })
    if (type === 'media:leave') server.seats.delete(key)
    if (type === 'media:join') {
      const { silent } = server
      await new Promise((r) => setTimeout(r, server.joinMs))
      if (silent || this.readyState !== 1) return
      const seat = `seat${++server.n}`
      server.seats.set(key, seat)
      const side = { ice_parameters: {}, ice_candidates: [], dtls_parameters: {} }
      answer('media:router_capabilities', { rtp_capabilities: {} })
      answer('media:transport_created', {
        send_transport: { id: `${seat}-send`, ...side },
        recv_transport: { id: `${seat}-recv`, ...side },
        ice_servers: [],
      })
      for (const kind of OTHERS)
        answer('media:new_producer', { producer_id: `their-${kind}`, user_id: 'u2', connection_id: 'x', kind })
    }
    if (type === 'media:produce' || type === 'media:consume') {
      if (!server.seats.has(key)) return answer('media:error', { message: 'no seat', request: type })
      const id = `${type}${++server.n}`
      if (type === 'media:produce') answer('media:produce_result', { id })
      else {
        const producer = String(data?.producer_id)
        answer('media:consumer_created', { id, producer_id: producer, kind: producer.slice(6), rtp_parameters: {} })
      }
    }
  }
  /** The page closes it. The server ends what it held once it hears of that. */
  close() {
    this.readyState = 3
    const heard = () => {
      for (const held of [server.members, server.seats])
        for (const key of [...held.keys()]) if (key.endsWith(`|${this.id}`)) held.delete(key)
    }
    if (server.off) server.late.push(heard)
    else heard()
  }
  /** The network ends it: the page dials again. */
  drop() {
    this.close()
    this.onclose?.({ code: 1006 })
  }
}
let sockets: Socket[] = []

class Track extends EventTarget {
  enabled = true
  readyState = 'live'
  constructor(readonly kind: string) {
    super()
  }
  stop() {
    this.readyState = 'ended'
  }
}
class Stream extends EventTarget {
  constructor(private tracks: Track[] = []) {
    super()
  }
  getTracks = () => this.tracks
  getAudioTracks = () => this.tracks.filter((t) => t.kind === 'audio')
  getVideoTracks = () => this.tracks.filter((t) => t.kind === 'video')
}

/** Every track the browser handed out in a cell, and the camera questions still open. */
let tracks: Track[] = []
let questions: ((refusal?: Error) => void)[] = []
let holdQuestions = false
const live = () => tracks.filter((t) => t.readyState === 'live').length

let router: Router
let wrapper: VueWrapper | null = null
let conference: ReturnType<typeof useConferenceStore>
let miniViewHangUp: () => Promise<void>
/** Every word the page showed. */
let words: string[] = []
let stopWords: (() => void) | null = null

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

beforeEach(async () => {
  vi.useFakeTimers()
  vi.stubGlobal('WebSocket', Socket)
  vi.stubGlobal('MediaStream', Stream)
  for (const level of ['log', 'warn', 'error'] as const) vi.spyOn(console, level).mockImplementation(() => {})
  Object.assign(server, { n: 0, joinMs: 20, silent: false, gates: { start: [], join: [], leave: [], room: [] } })
  Object.assign(server, { off: null, late: [] })
  server.members.clear()
  server.seats.clear()
  media.transports.length = 0
  sockets = []
  tracks = []
  questions = []
  holdQuestions = false
  Object.defineProperty(navigator, 'mediaDevices', {
    value: {
      enumerateDevices: async () => [],
      getUserMedia: () =>
        new Promise((resolve, reject) => {
          questions.push((refusal) => {
            if (refusal) return reject(refusal)
            const both = [new Track('audio'), new Track('video')]
            tracks.push(...both)
            resolve(new Stream(both))
          })
          if (!holdQuestions) questions.pop()!()
        }),
    },
    writable: true,
    configurable: true,
  })

  setActivePinia(createPinia())
  markSignedIn()
  useAuthStore().user = { id: 'u1', display_name: 'Me' } as never
  conference = useConferenceStore()
  vi.spyOn(conference, 'startActiveSpeaker').mockImplementation(() => {})
  vi.spyOn(useMessageStore(), 'fetchMessages').mockResolvedValue(undefined as never)
  useWsStore().connect()

  words = []
  const { state } = useSnackbar()
  state.text = ''
  stopWords = watch(
    () => state.text,
    (text) => {
      if (text) words.push(text)
    },
    { flush: 'sync' },
  )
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
        path: '/tenant/:tenantId',
        name: 'tenant-home',
        component: {
          setup() {
            miniViewHangUp = useCallControls().hangUp
            return () => h('div', 'home')
          },
        },
      },
    ],
  })
  await visit('/tenant/T')
  wrapper = mount(defineComponent({ render: () => h(KeyedRouterView) }), {
    global: { plugins: [vuetify, i18n, router] },
    attachTo: document.body,
  })
  await go(500)
})

afterEach(() => {
  stopWords?.()
  wrapper?.unmount()
  wrapper = null
  conference.leaveRoom()
  useWsStore().disconnect()
  document.body.innerHTML = ''
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
})

async function go(ms: number) {
  await vi.advanceTimersByTimeAsync(ms)
  await nextTick()
}
/** The next request of this kind waits until the function returned here runs. */
function hold(what: Request) {
  let settle!: (error?: Error) => void
  server.gates[what].push(new Promise((resolve, reject) => (settle = (e) => (e ? reject(e) : resolve()))))
  return async (error?: Error) => {
    settle(error)
    await go(1_000)
  }
}
/** The router waits on a timer of its own, so the clock runs before its answer is awaited. */
async function visit(path: string) {
  const there = router.push(path)
  await go(200)
  await there
}
const home = () => visit('/tenant/T')
const callPage = (room = 'A') => visit(`/tenant/T/room/${room}/call`)
const button = (match: (b: HTMLButtonElement) => boolean) => [...document.body.querySelectorAll('button')].find(match)
async function join(ms = 1_000) {
  const b = button((x) => /^\s*Join/.test(x.textContent ?? ''))
  expect(b, 'the page has a Join button').toBeTruthy()
  b!.click()
  await go(ms)
}
async function leave() {
  const b = button((x) => !!x.querySelector('.mdi-phone-hangup'))
  expect(b, 'the page shows the call').toBeTruthy()
  b!.click()
  await go(1_000)
}
/** The hang-up of the mini view, on another page than the call's. */
async function hangUp() {
  void miniViewHangUp()
  await go(100)
}
/** The network comes back, and what waited for it arrives. */
async function networkBack() {
  server.off = null
  for (const arrive of server.late.splice(0)) arrive()
  await go(100)
}
/** The media goes with its pod, which tells nobody: the page's connections fail. */
async function mediaGone() {
  server.seats.clear()
  for (const t of media.transports) t.say('failed')
  await go(10)
}

/** One call, whole: one place in it, its own media, one camera, and the other person's sound and picture. */
function expectWholeCall(room = 'A') {
  const on = `${room}|${sockets.at(-1)!.id}`
  expect.soft([conference.isInCall, conference.roomId]).toEqual([true, room])
  expect.soft([...server.members], 'in the call').toEqual([on])
  expect.soft([...server.seats.keys()], 'in the media room').toEqual([on])
  const open = media.transports.filter((t) => !t.closed)
  const seat = server.seats.get(on)
  expect.soft(open.map((t) => `${t.id} ${t.connectionState}`)).toEqual([`${seat}-send connected`, `${seat}-recv connected`])
  expect.soft(live(), 'live tracks').toBe(2)
  expect.soft([...conference.producers.keys()].sort(), 'sent').toEqual(['audio', 'video'])
  const theirs = conference.remoteStreams.get('x')?.stream.getTracks() ?? []
  expect
    .soft(theirs.map((t) => `${t.kind} ${(t as unknown as { over: string }).over}`).sort(), "the other person's")
    .toEqual([`audio ${seat}-recv`, `video ${seat}-recv`])
}
/** Nothing of the call is left, now or later. */
async function expectNothingLeft() {
  expect.soft(live(), 'live tracks').toBe(0)
  await go(30_000)
  expect.soft(live(), 'live tracks later').toBe(0)
  expect.soft(conference.isInCall).toBe(false)
  expect.soft(media.transports.filter((t) => !t.closed)).toEqual([])
  expect.soft([...server.members], 'in the call').toEqual([])
  expect.soft([...server.seats.keys()], 'in the media room').toEqual([])
}

describe('a call that is joined twice', () => {
  async function joinTwice(slow: Request) {
    const first = hold(slow)
    const second = hold(slow)
    await callPage()
    await join()
    await home()
    await callPage()
    await join()
    return { first, second }
  }

  for (const slow of ['start', 'join'] as const) {
    describe(`call/${slow} is slow`, () => {
      it('the first answers first: one camera, and none after a leave', async () => {
        const { first, second } = await joinTwice(slow)
        await first()
        await second()
        expectWholeCall()
        expect(words).toEqual([])
        await leave()
        await expectNothingLeft()
      })

      it('the second answers first: the same', async () => {
        const { first, second } = await joinTwice(slow)
        await second()
        await first()
        expectWholeCall()
        expect(words).toEqual([])
        await leave()
        await expectNothingLeft()
      })

      it('the first fails, and then the second answers: the same, and nothing is said of a failure', async () => {
        const { first, second } = await joinTwice(slow)
        await first(new Error('API error 502'))
        await second()
        expectWholeCall()
        expect(words).toEqual([])
        await leave()
        await expectNothingLeft()
      })

      it('the second answers, and then the first fails: the call goes on', async () => {
        const { first, second } = await joinTwice(slow)
        await second()
        await first(new Error('API error 502'))
        await go(10_000)
        expectWholeCall()
        expect(words).toEqual([])
        await leave()
        await expectNothingLeft()
      })

      it('the first answers after the leave: it joins nothing', async () => {
        const { first, second } = await joinTwice(slow)
        await second()
        expectWholeCall()
        await leave()
        expect(live()).toBe(0)
        await first()
        await expectNothingLeft()
        expect(words).toEqual([])
      })

      it('the page is gone for good: one camera in the mini view, and none after its hang-up', async () => {
        const { first, second } = await joinTwice(slow)
        await home()
        await first()
        await second()
        expectWholeCall()
        await hangUp()
        await expectNothingLeft()
      })

      it('the first was for another room: it does not come on top of this call', async () => {
        const first = hold(slow)
        await callPage('B')
        await join()
        await callPage('A')
        await join()
        expectWholeCall()
        await home()
        await first()
        await go(10_000)
        expectWholeCall()
        await hangUp()
        await expectNothingLeft()
      })
    })
  }

  it('the first answers while the second reads the room: it does not take the second out of the call', async () => {
    const first = hold('join')
    await callPage()
    await join()
    await home()
    await callPage()
    const read = hold('room')
    await join()
    await first()
    await read()
    expectWholeCall()
    await leave()
    await expectNothingLeft()
  })

  it('the media room is slow: one camera, and none after a leave', async () => {
    server.joinMs = 3_000
    await callPage()
    await join()
    await home()
    await callPage()
    await join(15_000)
    expectWholeCall()
    expect(words).toEqual([])
    await leave()
    await expectNothingLeft()
  })

  it('a switch whose button is pressed twice: one camera in the new call, and none after a leave', async () => {
    await callPage('B')
    await join()
    await home()
    await callPage('A')
    await join()
    const left = hold('leave')
    const press = button((x) => x.dataset.testid === 'call-switch-confirm')
    expect(press, 'the page asks').toBeTruthy()
    press!.click()
    press!.click()
    await go(2_000)
    await left()
    await go(2_000)
    expectWholeCall('A')
    expect(words).toEqual([])
    await leave()
    await expectNothingLeft()
  })

  it('hung up while the browser asks for the camera, and joined again: one camera, and none after a leave', async () => {
    holdQuestions = true
    await callPage()
    await join()
    await home()
    await hangUp()
    await callPage()
    await join()
    expect(questions).toHaveLength(2)
    for (const answer of questions) answer()
    await go(1_000)
    expectWholeCall()
    expect(words).toEqual([])
    await leave()
    await expectNothingLeft()
  })
})

describe('the call ends while the browser asks for the camera', () => {
  const refusal = () => Object.assign(new Error('Permission denied'), { name: 'NotAllowedError' })
  const DENIED = 'Camera/microphone access denied. Please allow permissions in your browser settings.'
  const LEFT = 'Failed to join call: The call was left.'

  async function asked() {
    holdQuestions = true
    await callPage()
    await join()
    expect(questions, 'the browser asks').toHaveLength(1)
    expect(conference.isInCall).toBe(true)
  }
  async function answer(refused?: Error) {
    for (const settle of questions.splice(0)) settle(refused)
    await go(1_000)
  }
  /** The server's word that the call is over, for everybody in it. */
  async function serverEndsCall() {
    const frame = { type: 'room:call_ended', data: { room_id: 'A' } }
    sockets.at(-1)!.onmessage!({ data: JSON.stringify(frame) })
    await go(10)
    expect(conference.isInCall).toBe(false)
  }

  for (const [answered, refused] of [
    ['allowed', undefined],
    ['refused', refusal()],
  ] as const) {
    it(`hung up on the call page, and then ${answered}: nothing is said`, async () => {
      await asked()
      await home()
      await callPage() // which shows the call, with its hang-up
      await leave()
      await answer(refused)
      expect(words).toEqual([])
      await expectNothingLeft()
    })

    it(`hung up from the mini view or the app bar's menu, and then ${answered}: nothing is said`, async () => {
      await asked()
      await home()
      await hangUp()
      await answer(refused)
      expect(words).toEqual([])
      await expectNothingLeft()
    })
  }

  it('left for another call with "Switch", and that page left too: nothing is said', async () => {
    await asked()
    await home()
    await callPage('B')
    await join()
    const left = hold('leave')
    button((x) => x.dataset.testid === 'call-switch-confirm')!.click()
    await go(100)
    await home()
    await answer()
    expect(words).toEqual([])
    await left()
    await expectNothingLeft()
  })

  it('the camera is refused, and nobody left: the page says so', async () => {
    await asked()
    await answer(refusal())
    expect(words).toEqual([DENIED])
    await expectNothingLeft()
  })

  it('the server ended the call: the page says that the join failed', async () => {
    await asked()
    await serverEndsCall()
    await answer()
    expect(words).toEqual([LEFT])
    await expectNothingLeft()
  })

  it('the server ended the call that was joined after a hang-up: that is said', async () => {
    await asked()
    await home()
    await hangUp()
    await answer()
    useSnackbar().state.text = '' // the same words again would not count
    words = []
    await asked()
    await serverEndsCall()
    await answer()
    expect(words).toEqual([LEFT])
    await expectNothingLeft()
  })
})

async function inCall() {
  await callPage()
  await join()
  expectWholeCall()
}

describe('hung up while the call is joined again by itself, and joined once more', () => {
  /** Out of the call from another page, and back to its Join button. */
  async function hangUpAndJoin(ms: number) {
    await home()
    await hangUp()
    expect(live(), 'the camera stops with the hang-up').toBe(0)
    await callPage()
    await join(ms)
  }

  it.each([100, 2_000, 4_000])('%i ms into a join that a dead pod holds up for 5 s: sound and picture', async (into) => {
    await inCall()
    server.joinMs = 5_000
    await mediaGone()
    await go(into)
    await hangUpAndJoin(12_000)
    expectWholeCall()
    expect(words).toEqual([])
    await leave()
    await go(5_000)
    await expectNothingLeft()
  })

  it('and once more, while that one still waits: the last one has sound and picture', async () => {
    await inCall()
    server.joinMs = 5_000
    await mediaGone()
    await go(500)
    await hangUpAndJoin(500)
    await home()
    await callPage()
    await join(15_000)
    expectWholeCall()
    await leave()
    await expectNothingLeft()
  })

  it('the join before gets no answer at all: the next one waits for the end of its 10 s, and no longer', async () => {
    await inCall()
    server.silent = true
    await mediaGone()
    await go(500)
    server.silent = false
    await hangUpAndJoin(10_500)
    expectWholeCall()
  })

  it('the join before went out on a socket that is gone: nothing waits for it', async () => {
    await inCall()
    server.silent = true
    await mediaGone()
    await go(500)
    server.silent = false
    await home()
    await hangUp()
    sockets.at(-1)!.drop()
    await go(5_000)
    expect(sockets).toHaveLength(2)
    await callPage()
    await join()
    expectWholeCall()
  })

  it('a request of the join before hangs: the button does not, and its late answer changes nothing', async () => {
    await inCall()
    const old = hold('start')
    sockets.at(-1)!.drop()
    await go(5_000)
    expect(sockets).toHaveLength(2)
    await hangUpAndJoin(1_000)
    expectWholeCall()
    await old()
    await go(15_000)
    expectWholeCall()
    await leave()
    await expectNothingLeft()
  })

  it('the join before asked once more over a hanging request: it takes no place of the new one', async () => {
    await inCall()
    server.silent = true
    const old = hold('start')
    await mediaGone()
    await go(10_500)
    server.silent = false
    await hangUpAndJoin(1_000)
    expectWholeCall()
    await old()
    await go(15_000)
    expectWholeCall()
  })

  it('the join before was let in late: it does not take the new one out of the call', async () => {
    await inCall()
    const old = hold('join')
    sockets.at(-1)!.drop()
    await go(5_000)
    server.joinMs = 3_000
    await hangUpAndJoin(1_000)
    await old()
    await go(5_000)
    expectWholeCall()
  })

  it('the join before ends while the new call is joined again: that one is still the only one', async () => {
    await inCall()
    const old = hold('start')
    sockets.at(-1)!.drop()
    await go(5_000)
    await hangUpAndJoin(1_000)
    expectWholeCall()

    const own = hold('start')
    sockets.at(-1)!.drop()
    await go(5_000)
    await old()
    // The socket changes once more, while the new call's own join still runs.
    const beside = hold('start')
    sockets.at(-1)!.drop()
    await go(5_000)
    expect(server.gates.start, 'no join runs beside it').toHaveLength(1)
    await own()
    await beside()
    await go(15_000)
    expectWholeCall()
    await leave()
    await expectNothingLeft()
  })
})

it('a camera that is switched off and opened again is off in the own preview at once', async () => {
  await callPage()
  await join()
  conference.toggleVideo()
  for (const t of tracks) t.stop()
  const shown: boolean[] = []
  const stop = watch(
    () => conference.localStream,
    (stream) => {
      if (stream) shown.push(...stream.getVideoTracks().map((t) => t.enabled))
    },
    { flush: 'sync' },
  )
  await mediaGone()
  await go(2_000)
  stop()
  expect(tracks, 'the camera was opened again').toHaveLength(4)
  expect(shown, "each picture of the page's own stream, as it starts").toEqual([false])
  expect(tracks.at(-1)!.enabled).toBe(false)
})

describe('#5440: hung up on the call page while the server cannot be reached', () => {
  const callView = () => !!button((x) => !!x.querySelector('.mdi-phone-hangup'))
  const people = () => [...server.members]
  const where = () => router.currentRoute.value.name

  it.each(['fails', 'hangs'] as const)('a leave that %s: the page is out of the call, and nothing of it is left', async (what) => {
    await inCall()
    server.off = what
    await leave()
    expect(callView(), 'the call view').toBe(false)
    expect(live(), 'live tracks').toBe(0)
    await go(9_000)
    expect(callView()).toBe(false)
    expect(where(), "the next page's code may not load").toBe('room-call')

    await networkBack()
    expect(people(), 'on the list, once the server hears of it').toEqual([])
    await expectNothingLeft()
    expect(words).toEqual([])

    await join()
    expectWholeCall()
    await leave()
    expect(where()).toBe('tenant-home')
    await expectNothingLeft()
  })

  it('a leave that is refused: the same', async () => {
    await inCall()
    const refused = hold('leave')
    await leave()
    await refused(new Error('API error 502'))
    expect(callView()).toBe(false)
    expect(people()).toEqual([])
    await expectNothingLeft()
  })

  it('a leave whose answer is slow: the Join button waits for it, and then the page goes on', async () => {
    await inCall()
    const answer = hold('leave')
    await leave()
    expect(callView()).toBe(false)
    await join()
    await answer()
    expect(where()).toBe('tenant-home')
    await expectNothingLeft()
  })

  it('joined again before the leave has arrived: that one does not end the new call', async () => {
    await inCall()
    const old = hold('leave')
    server.off = 'hangs'
    await leave()
    // The button waits for the leave, 5 s at most. Then a join waits for the page's next socket.
    await join(3_000)
    expect(sockets).toHaveLength(1)
    await go(1_500)
    await join(500)
    await networkBack()
    await go(5_000)
    expectWholeCall()
    await old()
    await go(15_000)
    expectWholeCall()
    await leave()
    await expectNothingLeft()
  })

  it('the socket is gone as well: the page is out of the call, and the person\'s phone stays in it', async () => {
    await inCall()
    server.members.add('A|phone')
    server.off = 'hangs'
    sockets.at(-1)!.drop()
    await leave()
    expect(callView()).toBe(false)
    expect(live()).toBe(0)
    await networkBack()
    await go(30_000)
    expect(people()).toEqual(['A|phone'])
    expect(conference.isInCall).toBe(false)
  })

  it.each(['fails', 'hangs'] as const)('a switch to another call whose leave %s: the page goes there, and the first call is left', async (what) => {
    await inCall()
    server.off = what
    const there = router.push('/tenant/T/room/B/call')
    await go(200)
    button((x) => x.dataset.testid === 'call-switch-confirm')!.click()
    await go(6_000)
    expect(router.currentRoute.value.params.roomId).toBe('B')
    await there
    await networkBack()
    expect(people().filter((p) => p.startsWith('A')), 'on the list, once the server hears of it').toEqual([])
    await go(10_000)
    expectWholeCall('B')
    await leave()
    await expectNothingLeft()
  })
})
