// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5274 — a join that failed late left the camera and the microphone live in
// the call while the page said "Ready to join?". The join read the list of
// participants after the media had started, a failed read ended it (a 429, on
// production), and nothing undid what it had done.
//
// Now that read is no part of the join: the call opens, and the list is read
// again. And a join that does fail leaves the call: the tracks stop, the
// transports close, the media room and the call are left.
//
// These run the REAL view over the REAL conference store, with the socket,
// mediasoup-client, the camera and the REST calls stubbed, so what is still
// live after a failure is read from the tracks and the transports themselves.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils'
import { defineComponent, h } from 'vue'
import { createPinia, setActivePinia } from 'pinia'
import { createVuetify } from 'vuetify'
import * as components from 'vuetify/components'
import * as directives from 'vuetify/directives'
import { createMemoryHistory, createRouter, type Router } from 'vue-router'

/** The page's socket: every `send` recorded, each awaited frame answered at once or refused. */
const wire = vi.hoisted(() => ({
  connectionId: 'c1' as string | null,
  sent: [] as string[],
  answers: new Map<string, Record<string, unknown>>(),
}))
/** What mediasoup-client was asked for, and what is still open. */
const media = vi.hoisted(() => ({
  transports: [] as { closed: boolean }[],
  loadFails: null as Error | null,
  produceFails: null as string | null,
  closeFails: false,
  /** A produce waits for this before it answers: the server's word is on its way. */
  gate: null as Promise<void> | null,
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
      wire.sent.push(type)
    },
    onMediaMessage: () => {},
    offMediaMessage: () => {},
    waitForMessage: (type: string) =>
      wire.answers.has(type)
        ? Promise.resolve(wire.answers.get(type))
        : Promise.reject(new Error(`no ${type}`)),
    waitForConnectionId: async () => wire.connectionId,
  }),
}))
vi.mock('mediasoup-client', () => {
  const transport = () => {
    const rec = { closed: false }
    media.transports.push(rec)
    return {
      id: `t${media.transports.length}`,
      on: () => {},
      close: () => {
        if (media.closeFails) throw new Error('already closed')
        rec.closed = true
      },
      produce: async ({ track }: { track: { kind: string } }) => {
        if (media.gate) await media.gate
        if (media.produceFails === track.kind) throw new Error(`no ${track.kind} producer`)
        return {
          id: track.kind,
          kind: track.kind,
          track,
          pause() {},
          resume() {},
          close() {
            if (media.closeFails) throw new Error('already closed')
          },
        }
      },
    }
  }
  return {
    Device: class {
      rtpCapabilities = {}
      async load() {
        if (media.loadFails) throw media.loadFails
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
  onended: (() => void) | null = null
  /** The page's own stop, which fires no event. */
  stop() {
    this.readyState = 'ended'
  }
  /** "Stop sharing" in the browser's own bar. */
  endedByTheBrowser() {
    this.readyState = 'ended'
    this.onended?.()
    this.dispatchEvent(new Event('ended'))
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
const camera = vi.fn<() => Promise<FakeStream>>()
const named = (name: string) => Object.assign(new Error(name), { name })

let router: Router
let wrapper: VueWrapper | null = null
let conference: ReturnType<typeof useConferenceStore>
let rooms: ReturnType<typeof useRoomStore>
let messages: ReturnType<typeof useMessageStore>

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
  wire.connectionId = 'c1'
  wire.sent.length = 0
  wire.answers.clear()
  const side = { id: 't', ice_parameters: {}, ice_candidates: [], dtls_parameters: {} }
  wire.answers.set('media:router_capabilities', { rtp_capabilities: {} })
  wire.answers.set('media:transport_created', { send_transport: side, recv_transport: side, ice_servers: [] })
  media.transports.length = 0
  media.loadFails = null
  media.produceFails = null
  media.closeFails = false
  media.gate = null
  tracks = []
  camera.mockReset().mockImplementation(async () => {
    const both = [new FakeTrack('audio'), new FakeTrack('video')]
    tracks.push(...both)
    return new FakeStream(both)
  })
  Object.defineProperty(navigator, 'mediaDevices', {
    value: { getUserMedia: () => camera(), enumerateDevices: async () => [] },
    writable: true,
    configurable: true,
  })
  useSnackbar().state.text = ''
  for (const level of ['log', 'warn', 'error'] as const) vi.spyOn(console, level).mockImplementation(() => {})

  conference = useConferenceStore()
  vi.spyOn(conference, 'startActiveSpeaker').mockImplementation(() => {})
  rooms = useRoomStore()
  messages = useMessageStore()
  useAuthStore().user = { id: 'u1', display_name: 'Me' } as never
  vi.spyOn(rooms, 'fetchRoom').mockImplementation(async (_t: string, id: string) => {
    rooms.current = { id, name: `Room ${id}`, participant_count: 0 } as never
    return rooms.current as never
  })
  vi.spyOn(rooms, 'startCall').mockResolvedValue(undefined as never)
  vi.spyOn(rooms, 'joinCall').mockResolvedValue(undefined as never)
  vi.spyOn(rooms, 'leaveCall').mockResolvedValue(undefined as never)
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
  media.closeFails = false
  wrapper?.unmount()
  wrapper = null
  conference.leaveRoom()
  document.body.innerHTML = ''
  localStorage.removeItem('roomler-call-rejoin')
  vi.restoreAllMocks()
})

async function settle() {
  for (let i = 0; i < 4; i++) await flushPromises()
}
async function openCallPage() {
  await router.push('/tenant/T/room/A/call')
  await router.isReady()
  wrapper = mount(defineComponent({ render: () => h(KeyedRouterView) }), {
    global: { plugins: [vuetify, i18n, router] },
    attachTo: document.body,
  })
  await settle()
}
const readyToJoin = () => !!document.body.textContent?.includes('Ready to join?')
const said = () => useSnackbar().state.text
async function clickJoin() {
  const button = [...document.body.querySelectorAll('button')].find((b) => /^\s*Join/.test(b.textContent ?? ''))
  expect(button, 'the page has a Join button').toBeTruthy()
  button!.click()
  await settle()
}

/** The page is in the call, and says so. */
function expectInCall() {
  expect(readyToJoin()).toBe(false)
  expect(conference.isInCall).toBe(true)
  expect(rooms.leaveCall).not.toHaveBeenCalled()
}
/** "Ready to join?", and nothing of the join is left. */
function expectNothingLeft() {
  expect(readyToJoin()).toBe(true)
  expect(live(), 'live camera and microphone tracks').toBe(0)
  expect(media.transports.filter((t) => !t.closed)).toEqual([])
  expect(conference.isInCall).toBe(false)
  expect(conference.localStream).toBeNull()
  expect(rooms.leaveCall).toHaveBeenCalledWith('T', 'A')
}

describe('#5274: the list of participants is no part of the join', () => {
  it('a failed read after the media has started: the call opens, and the list is read again', async () => {
    vi.mocked(rooms.fetchParticipants).mockRejectedValueOnce(new Error('Too many requests'))
    await openCallPage()
    await clickJoin()
    expectInCall()
    expect(live()).toBe(2)
    expect(said()).not.toContain('Failed to join call')
    await vi.waitFor(() => expect(rooms.fetchParticipants).toHaveBeenCalledTimes(2), { timeout: 5_000 })
    expect(rooms.fetchParticipants).toHaveBeenLastCalledWith('T', 'A')
  })

  it('a read of the participants or the messages that never answers does not hold the call back', async () => {
    await openCallPage()
    vi.mocked(rooms.fetchParticipants).mockReturnValue(new Promise<never>(() => {}))
    vi.mocked(messages.fetchMessages).mockReturnValue(new Promise<never>(() => {}))
    await clickJoin()
    expectInCall()
  })

  it("a browser that gives no audio context for the speaker's frame: the call opens all the same", async () => {
    vi.spyOn(conference, 'startActiveSpeaker').mockImplementation(() => {
      throw new Error('no audio context')
    })
    await openCallPage()
    await clickJoin()
    expectInCall()
    expect(live()).toBe(2)
    expect(said()).toBe('')
  })

  it('a list that never loads is not asked for without end, nor once the page is left', async () => {
    vi.mocked(rooms.fetchParticipants).mockRejectedValue(new Error('Too many requests'))
    await openCallPage()
    await clickJoin()
    expectInCall()
    wrapper!.unmount()
    wrapper = null
    const asked = vi.mocked(rooms.fetchParticipants).mock.calls.length
    await new Promise((r) => setTimeout(r, 2_500))
    expect(vi.mocked(rooms.fetchParticipants).mock.calls.length).toBe(asked)
  })

  it("the page's own rejoin after a folded media room: a failed read keeps the person in the call", async () => {
    localStorage.setItem('roomler-call-rejoin', '0')
    let rejoin!: (data: { room_id: string; reason: string }) => Promise<void>
    vi.spyOn(conference, 'setRehomedWhenOff').mockImplementation((fn) => {
      rejoin = fn as never
    })
    await openCallPage()
    await clickJoin()
    vi.mocked(rooms.fetchParticipants).mockRejectedValueOnce(new Error('Too many requests'))
    await rejoin({ room_id: 'A', reason: 'rehomed' })
    await settle()
    expect(rooms.joinCall).toHaveBeenCalledTimes(2)
    expectInCall()
    expect(live()).toBe(2)
  })

  it('a page that comes back to its call opens it with a failed read, and reads again', async () => {
    await openCallPage()
    await clickJoin()
    wrapper!.unmount()
    vi.mocked(rooms.fetchParticipants).mockClear().mockRejectedValueOnce(new Error('Too many requests'))
    await openCallPage()
    expectInCall()
    await vi.waitFor(() => expect(rooms.fetchParticipants).toHaveBeenCalledTimes(2), { timeout: 5_000 })
  })
})

describe('#5274: a join that ends on "Ready to join?" leaves nothing behind', () => {
  const steps: { step: string; fail: () => void; says: string }[] = [
    {
      // Its answer can be lost on the way back, so the page may be a member.
      step: 'the join of the call itself',
      fail: () => vi.mocked(rooms.joinCall).mockRejectedValueOnce(new Error('no answer')),
      says: 'no answer',
    },
    {
      step: 'the read of the room, once the call was joined',
      // The page's own load reads the room first.
      fail: () => vi.mocked(rooms.fetchRoom).mockRejectedValueOnce(new Error('no room')),
      says: 'no room',
    },
    {
      step: "the media room's answer",
      fail: () => wire.answers.delete('media:transport_created'),
      says: 'no media:transport_created',
    },
    {
      step: "the browser's media engine",
      fail: () => (media.loadFails = new Error('no codecs')),
      says: 'no codecs',
    },
    { step: 'sending the microphone', fail: () => (media.produceFails = 'audio'), says: 'no audio producer' },
    { step: 'sending the camera', fail: () => (media.produceFails = 'video'), says: 'no video producer' },
  ]
  it.each(steps)('$step fails', async ({ fail, says }) => {
    await openCallPage()
    fail()
    await clickJoin()
    expectNothingLeft()
    expect(said()).toBe(`Failed to join call: ${says}`)
    expect(rooms.leaveCall).toHaveBeenCalledTimes(1)
  })

  it('and tells the media room, once that was joined', async () => {
    await openCallPage()
    media.produceFails = 'video'
    await clickJoin()
    expect(wire.sent.filter((t) => t === 'media:leave')).toHaveLength(1)
  })

  it('a person who leaves the page without a second try leaves with no live track, and in no call', async () => {
    await openCallPage()
    media.produceFails = 'video'
    await clickJoin()
    await router.push('/tenant/T')
    await settle()
    expect(document.body.textContent).toContain('home')
    expect(tracks).toHaveLength(2)
    expect(live()).toBe(0)
    expect(media.transports.filter((t) => !t.closed)).toEqual([])
    expect(conference.isInCall).toBe(false)
    expect(rooms.leaveCall).toHaveBeenCalledTimes(1)
    expect(rooms.leaveCall).toHaveBeenCalledWith('T', 'A')
  })

  it('a second click starts clean: one set of tracks and one membership, not two', async () => {
    const membership: string[] = []
    vi.mocked(rooms.joinCall).mockImplementation(async () => void membership.push('join') as never)
    vi.mocked(rooms.leaveCall).mockImplementation(async () => void membership.push('leave'))
    await openCallPage()
    media.produceFails = 'video'
    await clickJoin()
    expectNothingLeft()

    media.produceFails = null
    await clickJoin()
    expect(readyToJoin()).toBe(false)
    expect(conference.isInCall).toBe(true)
    // The first try's membership ended before the second one's began.
    expect(membership).toEqual(['join', 'leave', 'join'])
    expect(wire.sent.filter((t) => /^media:(join|leave)$/.test(t))).toEqual([
      'media:join',
      'media:leave',
      'media:join',
    ])
    // The camera was opened twice, and only the second try's tracks are live.
    expect(tracks.map((t) => t.readyState)).toEqual(['ended', 'ended', 'live', 'live'])
    expect(conference.localStream?.getTracks()).toEqual(tracks.slice(2))
    expect(media.transports.map((t) => t.closed)).toEqual([true, true, false, false])
  })

  it("a leave that fails too is asked once more, and the join's own error is what the page says", async () => {
    vi.mocked(rooms.leaveCall).mockImplementationOnce(async () => {
      // What the API client does with a 429 before it throws.
      useSnackbar().showError('Too many requests. Try again in 1s.')
      throw new Error('Too many requests. Try again in 1s.')
    })
    await openCallPage()
    media.produceFails = 'video'
    await clickJoin()
    expectNothingLeft()
    expect(said()).toBe('Failed to join call: no video producer')
    await vi.waitFor(() => expect(rooms.leaveCall).toHaveBeenCalledTimes(2), { timeout: 5_000 })
  })

  it('a media close that throws does not hide the error, nor keep the call', async () => {
    await openCallPage()
    media.produceFails = 'video'
    const leave = conference.leaveRoom
    vi.spyOn(conference, 'leaveRoom').mockImplementationOnce(() => {
      leave()
      throw new Error('already closed')
    })
    await clickJoin()
    expectNothingLeft()
    expect(said()).toBe('Failed to join call: no video producer')
  })

  // The guard is the store's, so a hang-up has it too.
  it('a transport or a producer that throws as it closes leaves no live track', async () => {
    await openCallPage()
    media.closeFails = true
    // No producer yet: the transports are what throws.
    media.produceFails = 'audio'
    await clickJoin()
    expect(readyToJoin()).toBe(true)
    expect(tracks).toHaveLength(2)
    expect(live(), 'live after a transport that throws').toBe(0)
    expect(said()).toBe('Failed to join call: no audio producer')
  })

  it('a hang-up whose producer throws as it closes leaves no live track, a shared screen included', async () => {
    await openCallPage()
    await clickJoin()
    const screen = new FakeTrack('video')
    tracks.push(screen)
    Object.assign(navigator.mediaDevices, { getDisplayMedia: async () => new FakeStream([screen]) })
    await conference.startScreenShare()
    expect(live()).toBe(3)
    media.closeFails = true
    expect(() => conference.leaveRoom()).toThrow('already closed')
    expect(live(), 'live after a producer that throws').toBe(0)
  })

  // The call goes on in the mini view, where nothing would take back what the
  // page registers for itself.
  it('a join that ends after the page was left registers nothing for the page that is gone', async () => {
    const kept = vi.spyOn(conference, 'setRehomedWhenOff')
    await openCallPage()
    let granted!: (s: FakeStream) => void
    camera.mockReturnValueOnce(new Promise<FakeStream>((r) => (granted = r)))
    await clickJoin()
    await router.push('/tenant/T')
    await settle()
    const late = [new FakeTrack('audio'), new FakeTrack('video')]
    tracks.push(...late)
    granted(new FakeStream(late))
    await settle()
    expect(conference.isInCall).toBe(true)
    expect(live()).toBe(2)
    expect(kept).not.toHaveBeenCalled()
    const unload = new Event('beforeunload', { cancelable: true })
    window.dispatchEvent(unload)
    expect(unload.defaultPrevented, 'the page that is gone asks before a reload').toBe(false)
  })

  // A leave that names no connection ends every session the person has in the
  // call, another device's too. The server ends this page's with its socket.
  it('with the socket gone, no leave without a connection goes out', async () => {
    await openCallPage()
    vi.mocked(camera).mockImplementationOnce(async () => {
      wire.connectionId = null
      throw new Error('gone')
    })
    await clickJoin()
    expect(readyToJoin()).toBe(true)
    expect(conference.isInCall).toBe(false)
    expect(rooms.leaveCall).not.toHaveBeenCalled()
  })

  // #5070 — the store has left by itself, and the next session's call is not
  // this join's to leave.
  it('a session that ends during the join: the page leaves no call of the next one', async () => {
    await openCallPage()
    let granted!: (s: FakeStream) => void
    camera.mockReturnValueOnce(new Promise<FakeStream>((r) => (granted = r)))
    await clickJoin()
    clearSignedIn()
    const late = [new FakeTrack('audio'), new FakeTrack('video')]
    tracks.push(...late)
    granted(new FakeStream(late))
    await settle()
    expect(live()).toBe(0)
    expect(conference.isInCall).toBe(false)
    expect(rooms.leaveCall).not.toHaveBeenCalled()
    expect(said()).toBe('')
  })

  it("a person who opens another room's call page during the join is not in the first call, unseen", async () => {
    await openCallPage()
    let granted!: (s: FakeStream) => void
    camera.mockReturnValueOnce(new Promise<FakeStream>((r) => (granted = r)))
    await clickJoin()
    await router.push('/tenant/T/room/B/call')
    await settle()
    const late = [new FakeTrack('audio'), new FakeTrack('video')]
    tracks.push(...late)
    granted(new FakeStream(late))
    await settle()
    expectNothingLeft()
    expect(rooms.leaveCall).not.toHaveBeenCalledWith('T', 'B')
    expect(said()).toBe('')
  })
})

// A person whose camera is refused, or who has none, was told so by the first
// click and got into the call, to listen, by the second. Both stay so. What
// the first click left behind is gone.
describe('#5274: a refused camera, or a computer without one', () => {
  it.each([
    ['NotAllowedError', 'Camera/microphone access denied.'],
    ['NotFoundError', 'No camera or microphone found.'],
    ['NotReadableError', 'Failed to join call: NotReadableError'],
  ])('%s: the first click says so and leaves the call, the second one listens', async (name, says) => {
    camera.mockReset().mockRejectedValue(named(name))
    await openCallPage()
    await clickJoin()
    expectNothingLeft()
    expect(said()).toContain(says)

    vi.mocked(rooms.leaveCall).mockClear()
    await clickJoin()
    expectInCall()
    expect(rooms.joinCall).toHaveBeenCalledTimes(2)
    expect(live()).toBe(0)
  })

  it('a camera that is there by the second click is used', async () => {
    camera.mockRejectedValueOnce(named('NotAllowedError'))
    await openCallPage()
    await clickJoin()
    vi.mocked(rooms.leaveCall).mockClear()
    await clickJoin()
    expectInCall()
    expect(live()).toBe(2)
  })
})

// The shared screen had the same fault as the camera: it came late, from the
// picker or from the server's answer, into a call that was over or into the
// next one, or it stayed live after a produce that failed.
describe('#5274: a shared screen leaves nothing behind', () => {
  let screen: FakeTrack
  /** The browser's picker: open until `choose`. */
  function picker(stream?: () => FakeStream) {
    let choose!: () => void
    const chosen = new Promise<void>((r) => (choose = r))
    const opened = vi.fn(async () => {
      await chosen
      screen = new FakeTrack('video')
      if (stream) return stream()
      tracks.push(screen)
      return new FakeStream([screen])
    })
    Object.assign(navigator.mediaDevices, { getDisplayMedia: opened })
    return { opened, choose }
  }
  /** A produce that waits for the server's answer until `answer`. */
  function heldProduce() {
    let answer!: () => void
    media.gate = new Promise<void>((r) => (answer = r))
    return answer
  }
  async function clickShare() {
    const icon = document.body.querySelector('.mdi-monitor-share, .mdi-monitor-off')
    expect(icon, 'the call has a share button').toBeTruthy()
    icon!.closest('button')!.click()
    await settle()
  }
  async function inTheCall() {
    await openCallPage()
    await clickJoin()
    expectInCall()
  }
  /** The camera and the microphone run on, and no screen does. */
  function expectNoScreen() {
    expect(screen.readyState, 'the screen').toBe('ended')
    expect(conference.isScreenSharing).toBe(false)
    expect(conference.producers.has('screen')).toBe(false)
  }

  beforeEach(() => {
    Object.assign(navigator.mediaDevices, { getDisplayMedia: async () => new FakeStream() })
  })

  it('a produce that fails: the screen stops, nothing says it is shared, and the page says why', async () => {
    await inTheCall()
    const p = picker()
    media.produceFails = 'video'
    await clickShare()
    p.choose()
    await settle()
    expectNoScreen()
    expect(said()).toBe('Screen share failed: no video producer')
    expect(live()).toBe(2)
  })

  it('a hang-up while the picker is open: the screen it hands over stops', async () => {
    await inTheCall()
    const p = picker()
    await clickShare()
    conference.leaveRoom()
    p.choose()
    await settle()
    expectNoScreen()
    expect(live()).toBe(0)
    expect(said()).toBe('')
  })

  it('a hang-up and the next call while the picker is open: the screen is not in the next call', async () => {
    await inTheCall()
    const p = picker()
    await clickShare()
    conference.leaveRoom()
    await conference.joinRoom('T', 'B', 'Room B')
    p.choose()
    await settle()
    expectNoScreen()
    expect(conference.isInCall).toBe(true)
  })

  it('a rejoin while the picker is open: the screen is not in the call that was joined again', async () => {
    await inTheCall()
    const p = picker()
    await clickShare()
    await conference.rejoin('rehomed')
    p.choose()
    await settle()
    expectNoScreen()
    expect(conference.isInCall).toBe(true)
    expect(live()).toBe(2)
  })

  it('a produce that fails while the picker is open, and the call with it: the screen it hands over stops', async () => {
    await inTheCall()
    const p = picker()
    await clickShare()
    media.produceFails = 'audio'
    await conference.rejoin('rehomed')
    expect(conference.isInCall).toBe(false)
    p.choose()
    await settle()
    expectNoScreen()
    expect(live()).toBe(0)
  })

  it.each([
    ['the server answers all the same', false],
    ['the wait for the server ends in an error', true],
  ])('a hang-up while the server is asked, and %s: no screen, and no word about it', async (_what, fails) => {
    await inTheCall()
    const p = picker()
    const answer = heldProduce()
    await clickShare()
    p.choose()
    await settle()
    conference.leaveRoom()
    if (fails) media.produceFails = 'video'
    answer()
    await settle()
    expectNoScreen()
    expect(live()).toBe(0)
    expect(said()).toBe('')
  })

  it('"Stop sharing" in the browser\'s own bar ends the share, and the server hears of it', async () => {
    await inTheCall()
    const p = picker()
    await clickShare()
    p.choose()
    await settle()
    expect(conference.isScreenSharing).toBe(true)
    screen.endedByTheBrowser()
    await settle()
    expectNoScreen()
    expect(wire.sent.filter((t) => t === 'media:producer_close')).toHaveLength(1)
  })

  it('"Stop sharing" while the server is asked ends the share once the answer is in', async () => {
    await inTheCall()
    const p = picker()
    const answer = heldProduce()
    await clickShare()
    p.choose()
    await settle()
    screen.endedByTheBrowser()
    answer()
    await settle()
    expectNoScreen()
    expect(wire.sent.filter((t) => t === 'media:producer_close')).toHaveLength(1)
    expect(said()).toBe('')
  })

  it('a stream with no picture: whatever it holds stops', async () => {
    await inTheCall()
    const sound = new FakeTrack('audio')
    tracks.push(sound)
    const p = picker(() => new FakeStream([sound]))
    await clickShare()
    p.choose()
    await settle()
    expect(sound.readyState).toBe('ended')
    expect(conference.isScreenSharing).toBe(false)
  })

  it('a second click while the picker is open opens no second one', async () => {
    await inTheCall()
    const p = picker()
    await clickShare()
    await clickShare()
    expect(p.opened).toHaveBeenCalledTimes(1)
    p.choose()
    await settle()
    expect(conference.isScreenSharing).toBe(true)
    expect(live()).toBe(3)
  })

  it('a picker that was closed does not keep the next share away', async () => {
    await inTheCall()
    Object.assign(navigator.mediaDevices, {
      getDisplayMedia: async () => {
        throw named('NotAllowedError')
      },
    })
    await clickShare()
    expect(said()).toBe('')
    const p = picker()
    await clickShare()
    p.choose()
    await settle()
    expect(conference.isScreenSharing).toBe(true)
  })
})
