// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
// #3316 — keys and buttons on a reliable, ordered channel of their own, where
// the device says it takes one; one channel, frame for frame as before, where
// it does not. The real composable, its stage and its key listener, over fake
// channels. What the device does with these frames is held against the same
// fixture in `agents/roomlerd/src/input/two_channels_tests.rs`.
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createPinia, setActivePinia } from 'pinia'
import { useWsStore } from '@/stores/ws'
import type { Agent } from '@/stores/agents'
import { useRemoteControl } from '@/composables/useRemoteControl'
import { agentTakesReliableKeys, COUNTS_NAMED_MS, createInputNumbers } from '@/composables/inputChannels'

type Frame = Record<string, unknown>
const FIXTURE = JSON.parse(
  readFileSync(
    join(dirname(fileURLToPath(import.meta.url)), '../../../../agents/roomlerd/tests/fixtures/input-channels.json'),
    'utf8',
  ),
) as {
  device_words: { new: string[]; old: string[] }
  two_channels: [string, Frame][]
  one_channel: Frame[]
  relative: { two_channels: [string, Frame][]; one_channel: Frame[] }
}

const TENANT = 'a00000000000000000000001'
const AGENT = 'b00000000000000000000002'
const MAC = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/140.0.0.0 Safari/537.36'

class FakeChannel {
  readyState: 'connecting' | 'open' | 'closed' = 'connecting'
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  onmessage: unknown = null
  constructor(
    readonly label: string,
    readonly init: RTCDataChannelInit | undefined,
    private readonly wire: [FakeChannel, Frame][],
  ) {}
  send(data: unknown) {
    if (this.readyState !== 'open') throw new Error('not open')
    this.wire.push([this, JSON.parse(String(data)) as Frame])
  }
  open() {
    this.readyState = 'open'
    this.onopen?.()
  }
  close() {
    this.readyState = 'closed'
    this.onclose?.()
  }
  addEventListener() {}
  removeEventListener() {}
}

class FakePc {
  static all: FakePc[] = []
  readonly made: FakeChannel[] = []
  /** What went out, on every channel, in order. */
  readonly wire: [FakeChannel, Frame][] = []
  connectionState = 'new'
  onconnectionstatechange: unknown = null
  ontrack: unknown = null
  onicecandidate: ((ev: unknown) => void) | null = null
  constructor(public config: unknown) {
    FakePc.all.push(this)
  }
  createDataChannel(label: string, init?: RTCDataChannelInit) {
    const ch = new FakeChannel(label, init, this.wire)
    this.made.push(ch)
    return ch
  }
  addTransceiver() {
    return {}
  }
  getConfiguration() {
    return this.config
  }
  setConfiguration() {}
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

let detach: (() => void) | null = null

/** A connected viewer of a device that says `words`, its stage attached: 200
 *  by 100 px, so a client point is 200 times the position sent. */
async function viewer(words: string[], open = true) {
  setActivePinia(createPinia())
  const ws = useWsStore()
  const signals: Frame[] = []
  const listeners = new Set<(m: Frame) => void>()
  ws.sendRaw = ((m: Frame) => void signals.push(m)) as typeof ws.sendRaw
  ws.onRcMessage = ((_t: string, h: (m: Frame) => void) => {
    const own = (m: Frame) => {
      if (m.t === _t) h(m)
    }
    listeners.add(own)
    return () => listeners.delete(own)
  }) as unknown as typeof ws.onRcMessage
  ws.forceRedial = vi.fn()
  ws.setTenantAffinity = vi.fn()
  ws.getDialedTid = () => TENANT
  ws.status = 'connected'
  globalThis.fetch = vi.fn(async () => ({})) as unknown as typeof fetch
  const agent = ref({ id: AGENT, capabilities: { input: words } } as unknown as Agent)
  const rc = useRemoteControl(agent, { userId: () => null })
  const dial = async () => {
    await rc.connect(AGENT, 'VIEW | INPUT', false, TENANT)
    await vi.advanceTimersByTimeAsync(0)
    return FakePc.all.at(-1)!
  }
  const pc = await dial()
  const channels = pc.made.filter((c) => c.label === 'input')
  if (open) channels.forEach((c) => c.open())

  const stage = document.createElement('div')
  stage.getBoundingClientRect = () => ({ left: 0, top: 0, width: 200, height: 100, right: 200, bottom: 100, x: 0, y: 0 }) as DOMRect
  stage.setPointerCapture = () => {}
  stage.releasePointerCapture = () => {}
  document.body.appendChild(stage)
  detach = rc.attachInput(stage)
  const pointer = (type: string, x: number, y: number, more: object = {}) => {
    const ev = new MouseEvent(type, { bubbles: true, cancelable: true, clientX: x, clientY: y, button: 0 })
    // What a pointer event has beyond a mouse event's own fields.
    for (const [name, value] of Object.entries({ pointerId: 1, pointerType: 'mouse', ...more })) {
      Object.defineProperty(ev, name, { value })
    }
    stage.dispatchEvent(ev)
  }
  /** The person takes the mouse, or gives it back: the browser's Pointer Lock. */
  const lock = (on: boolean) => {
    Object.defineProperty(document, 'pointerLockElement', { configurable: true, value: on ? stage : null })
    document.dispatchEvent(new Event('pointerlockchange'))
  }
  /** The mouse moves by this many counts while it is taken. */
  const counts = (dx: number, dy = 0) => pointer('pointermove', 50, 50, { movementX: dx, movementY: dy })
  /** What went out since, each on the channel the fixture names. */
  const sent = () => pc.wire.splice(0).map(([ch, frame]) => [ch === channels[1] ? 'keys' : 'motion', frame])
  const key = (type: 'keydown' | 'keyup', init: KeyboardEventInit) =>
    window.dispatchEvent(new KeyboardEvent(type, { bubbles: true, cancelable: true, ...init }))
  pointer('pointerenter', 50, 50)
  pc.wire.length = 0
  return { rc, agent, pc, dial, channels, stage, pointer, lock, counts, sent, key, signals, deliver: (m: Frame) => [...listeners].forEach((l) => l(m)), frames: () => pc.wire.map(([, f]) => f) }
}

type Rig = Awaited<ReturnType<typeof viewer>>

/** The fixture's drag, scroll, Enter and letter. */
async function acts(v: Rig) {
  v.pointer('pointermove', 50, 50)
  await vi.advanceTimersByTimeAsync(20)
  v.pointer('pointerdown', 50, 50)
  v.pointer('pointermove', 150, 50)
  await vi.advanceTimersByTimeAsync(20)
  v.pointer('pointerup', 150, 50)
  v.stage.dispatchEvent(new WheelEvent('wheel', { deltaX: 0, deltaY: 3, deltaMode: 1, cancelable: true }))
  v.key('keydown', { key: 'Enter', code: 'Enter' })
  v.key('keyup', { key: 'Enter', code: 'Enter' })
  v.key('keydown', { key: 'a', code: 'KeyA' })
  v.key('keyup', { key: 'a', code: 'KeyA' })
}

beforeEach(() => {
  vi.useFakeTimers()
  vi.setSystemTime(1_800_000_000_000)
  localStorage.clear()
  // No loopback probe: the page would fetch 127.0.0.1 for a relay.
  localStorage.setItem('roomler-rc-local-relay', '0')
  FakePc.all = []
  vi.stubGlobal('RTCPeerConnection', FakePc)
  vi.spyOn(console, 'info').mockImplementation(() => {})
})
afterEach(() => {
  Reflect.deleteProperty(document, 'pointerLockElement')
  detach?.()
  detach = null
  document.body.innerHTML = ''
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  localStorage.clear()
})

// #5632 — the display of the computer is off, and only input wakes it: the
// notice over the stage must not stand in the way of that.
describe('#5632 — input while the notice of a dark display is shown', () => {
  /** The stage as the view has it: the picture's element, which is as small as
   *  an empty one until a picture came, and the notice over all of it. */
  function dark(v: Rig, permissions: string) {
    v.deliver({ t: 'rc:session.created', session_id: 'session-1', permissions })
    const video = document.createElement('video')
    video.className = 'remote-video'
    video.getBoundingClientRect = () => ({ left: 0, top: 0, width: 30, height: 15, right: 30, bottom: 15, x: 0, y: 0 }) as DOMRect
    v.stage.appendChild(video)
    const control = v.pc.made.find((c) => c.label === 'control')!
    ;(control.onmessage as (e: { data: string }) => void)({
      data: JSON.stringify({ t: 'rc:media-waiting', for: 'display_wake', waits_ms: 60_000, hint: 'Move the mouse.' }),
    })
    expect(v.rc.mediaWaiting.value?.for).toBe('display_wake')
    const notice = v.stage.appendChild(document.createElement('div'))
    v.pc.wire.length = 0
    /** The mouse over the notice, which is what the browser hits. */
    const over = (type: string, x: number, y: number) => {
      const ev = new MouseEvent(type, { bubbles: true, cancelable: true, clientX: x, clientY: y, button: 0 })
      Object.defineProperty(ev, 'pointerId', { value: 1 })
      Object.defineProperty(ev, 'pointerType', { value: 'mouse' })
      notice.dispatchEvent(ev)
    }
    return { over }
  }

  for (const scale of ['adaptive', 'original', 'custom'] as const) {
    it(`the viewer's mouse and keys go to the computer (${scale}, no picture yet)`, async () => {
      const v = await viewer(FIXTURE.device_words.new)
      v.rc.setScaleMode(scale)
      const { over } = dark(v, 'VIEW | INPUT')
      over('pointermove', 150, 50)
      await vi.advanceTimersByTimeAsync(20)
      v.key('keydown', { key: 'a', code: 'KeyA' })
      v.key('keyup', { key: 'a', code: 'KeyA' })
      const [move, ...keys] = v.frames()
      expect(move).toMatchObject({ t: 'mouse_move', x: 0.75, y: 0.5 })
      expect(keys.map((f) => f.t)).toEqual(['key_text'])
      expect(v.rc.mediaWaiting.value, 'input alone does not end the notice').not.toBeNull()
    })
  }

  it('a viewer who may not send input sends none, notice or not', async () => {
    const v = await viewer(FIXTURE.device_words.new)
    const { over } = dark(v, 'VIEW')
    expect(v.rc.inputGranted.value).toBe(false)
    over('pointermove', 150, 50)
    await vi.advanceTimersByTimeAsync(20)
    v.key('keydown', { key: 'a', code: 'KeyA' })
    expect(v.frames()).toEqual([])
  })
})

describe('#3316 — which channel a frame goes on', () => {
  it('with a device that takes them, keys and buttons go on a reliable, ordered channel, motion stays', async () => {
    const v = await viewer(FIXTURE.device_words.new)
    expect(v.channels.map((c) => c.init)).toEqual([{ ordered: false, maxRetransmits: 0 }, { ordered: true }])
    await acts(v)
    expect(v.pc.wire.map(([ch, f]) => [ch === v.channels[1] ? 'keys' : 'motion', f])).toEqual(FIXTURE.two_channels)
  })

  it('with a device that does not say so, everything goes on the one channel, as before', async () => {
    const v = await viewer(FIXTURE.device_words.old)
    expect(v.channels.map((c) => c.init)).toEqual([{ ordered: false, maxRetransmits: 0 }])
    await acts(v)
    expect(v.frames()).toEqual(FIXTURE.one_channel)
  })

  it('matches the word by equality', () => {
    expect(agentTakesReliableKeys(['reliable-keys-2', 'reliable'])).toBe(false)
    expect(agentTakesReliableKeys(undefined)).toBe(false)
  })

  it('never sends a key on the other channel while its own is not open', async () => {
    const v = await viewer(FIXTURE.device_words.new, false)
    v.channels[0]!.open()
    expect(v.rc.inputChannelOpen.value).toBe(false)
    v.key('keydown', { key: 'Enter', code: 'Enter' })
    expect(v.frames()).toEqual([])
    v.channels[1]!.open()
    expect(v.rc.inputChannelOpen.value).toBe(true)
    // Its press was dropped; its release goes where a press would have.
    v.key('keyup', { key: 'Enter', code: 'Enter' })
    expect(v.pc.wire.map(([ch]) => ch)).toEqual([v.channels[1]])
    v.channels[1]!.close()
    expect(v.rc.inputChannelOpen.value).toBe(false)
  })

  it('a session takes input once both channels are open, whichever opens first', async () => {
    const v = await viewer(FIXTURE.device_words.new, false)
    const [motion, keys] = v.channels
    keys!.open()
    expect(v.rc.inputChannelOpen.value).toBe(false)
    motion!.open()
    expect(v.rc.inputChannelOpen.value).toBe(true)
    const w = await viewer(FIXTURE.device_words.new, false)
    w.channels[0]!.open()
    w.channels[0]!.close()
    w.channels[1]!.open()
    expect(w.rc.inputChannelOpen.value).toBe(false)
  })

  it('a second session counts from the start, on the channels its device takes', async () => {
    const v = await viewer(FIXTURE.device_words.new)
    v.lock(true)
    const oneClick = async (pc: FakePc) => {
      pc.made.filter((c) => c.label === 'input').forEach((c) => c.open())
      pc.wire.length = 0
      v.counts(5)
      v.pointer('pointerdown', 50, 50)
      v.pointer('pointerup', 50, 50)
      await vi.advanceTimersByTimeAsync(20)
      return pc.wire.map(([, frame]) => frame)
    }
    await vi.advanceTimersByTimeAsync(20)
    const first = await oneClick(v.pc)
    expect(first).toEqual([
      { t: 'mouse_rel', dx: 5, dy: 0, edge: 0, n: 1 },
      { t: 'mouse_press', btn: 'left', edge: 1, counts: [[1, 5, 0]] },
      { t: 'mouse_release', btn: 'left', edge: 2 },
    ])
    v.rc.disconnect()
    expect(await oneClick(await v.dial())).toEqual(first)
    v.rc.disconnect()
    v.agent.value = { ...v.agent.value, capabilities: { input: FIXTURE.device_words.old } } as Agent
    const pc = await v.dial()
    expect(pc.made.filter((c) => c.label === 'input')).toHaveLength(1)
    expect(await oneClick(pc)).toEqual([
      { t: 'mouse_rel', dx: 5, dy: 0 },
      { t: 'mouse_press', btn: 'left' },
      { t: 'mouse_release', btn: 'left' },
    ])
  })

  it('sends the Ctrl+Alt+Del button\'s keys on the channel for keys too', async () => {
    const v = await viewer(FIXTURE.device_words.new)
    v.rc.sendCtrlAltDel()
    expect(v.pc.wire.map(([ch]) => ch)).toEqual(Array(6).fill(v.channels[1]))
  })

  it('does not count, and does not name, counts that did not go out', () => {
    const n = createInputNumbers()
    const move = { t: 'mouse_rel', dx: 1, dy: 0 }
    expect(n.route(move).frame.n).toBe(1)
    expect(n.route(move).frame.n).toBe(1)
    expect(n.route({ t: 'mouse_press', btn: 'left' }).frame).toEqual({ t: 'mouse_press', btn: 'left', edge: 1 })
  })

  it('does not count an edge that did not go out', () => {
    const n = createInputNumbers()
    const press = { t: 'mouse_press', btn: 'left' }
    expect(n.route(press).frame.edge).toBe(1)
    expect(n.route(press).frame.edge).toBe(1)
    n.sent(n.route(press).frame)
    expect(n.route({ t: 'mouse_rel', dx: 1, dy: 0 }).frame.edge).toBe(1)
  })
})

describe('#5219 — a click while the host shows no cursor always reaches it', () => {
  /** A viewer whose device has shown its pointer, half a second and more ago. */
  const shown = async () => {
    const v = await viewer(['mouse-rel'])
    v.rc.setRelativeMouseAllowed(true)
    const cursor = v.pc.made.find((c) => c.label === 'cursor')!
    const host = (m: Frame) => (cursor.onmessage as (ev: { data: string }) => void)({ data: JSON.stringify(m) })
    const asked = vi.fn(async () => {})
    Object.assign(v.stage, { requestPointerLock: asked })
    document.exitPointerLock = () => v.lock(false)
    v.pointer('pointermove', 20, 50)
    host({ t: 'cursor:pos', id: 1, x: 20, y: 50 })
    await vi.advanceTimersByTimeAsync(1_000)
    v.sent()
    const hide = () => host({ t: 'cursor:hide' })
    const wait = (ms: number) => vi.advanceTimersByTimeAsync(ms)
    const kinds = () => v.sent().map(([, f]) => (f as Frame).t)
    /** Moves with no button held, one every 100 ms, for this long. */
    const wander = async (ms: number) => {
      for (let i = 0; i < ms / 100; i++) {
        v.pointer('pointermove', 60 + i, 50)
        await wait(100)
      }
    }
    return { ...v, host, hide, wait, kinds, wander, asked }
  }

  it('a drag right after the pointer jumped onto a text field is a drag', async () => {
    const v = await shown()
    v.key('keydown', { key: 'a', code: 'KeyA' })
    v.key('keyup', { key: 'a', code: 'KeyA' })
    v.pointer('pointermove', 100, 50)
    await v.wait(20)
    v.hide()
    await v.wait(200)
    v.sent()
    v.pointer('pointerdown', 100, 50)
    v.pointer('pointermove', 50, 50, { buttons: 1 })
    await v.wait(20)
    v.pointer('pointerup', 50, 50)
    expect(v.frames()).toEqual([
      { t: 'mouse_button', btn: 'left', down: true, x: 0.5, y: 0.5, mon: 0 },
      { t: 'mouse_move', x: 0.25, y: 0.5, mon: 0 },
      { t: 'mouse_button', btn: 'left', down: false, x: 0.25, y: 0.5, mon: 0 },
    ])
    expect(v.asked).not.toHaveBeenCalled()
  })

  it('a click where the person just typed is a click', async () => {
    const v = await shown()
    v.key('keydown', { key: 'a', code: 'KeyA' })
    await v.wait(20)
    v.hide()
    v.key('keyup', { key: 'a', code: 'KeyA' })
    // Not 4 s: this rig answers no request, and the viewer then asks anew.
    await v.wait(2_000)
    v.sent()
    v.pointer('pointerdown', 20, 50)
    v.pointer('pointerup', 20, 50)
    expect(v.kinds()).toEqual(['mouse_button', 'mouse_button'])
    expect(v.asked).not.toHaveBeenCalled()
  })

  it('an app that hides the cursor by itself: the first click enters, and reaches it where the pointer is', async () => {
    const v = await shown()
    v.hide()
    await v.wait(20)
    // The click's own move is still waiting for its turn: it goes first.
    v.pointer('pointermove', 90, 50)
    v.pointer('pointermove', 100, 50)
    v.pointer('pointerdown', 100, 50)
    expect(v.asked).toHaveBeenCalledTimes(1)
    v.pointer('pointerup', 100, 50)
    expect(v.frames()).toEqual([
      { t: 'mouse_move', x: 0.45, y: 0.5, mon: 0 },
      { t: 'mouse_move', x: 0.5, y: 0.5, mon: 0 },
      { t: 'mouse_press', btn: 'left' },
      { t: 'mouse_release', btn: 'left' },
    ])
    v.sent()
    v.lock(true)
    await v.wait(0)
    expect(v.rc.relativeMouseAuto.value).toBe(true)
    await v.wait(20)
    v.counts(5)
    expect(v.kinds()).toEqual(['mouse_rel'])
    v.host({ t: 'cursor:pos', id: 1, x: 100, y: 50 })
    expect(v.rc.relativeMouse.value).toBe(false)
  })

  it('an app that takes the pointer under a moving hand: once moves have brought no cursor back', async () => {
    const v = await shown()
    v.pointer('pointermove', 50, 50)
    await v.wait(20)
    v.hide()
    v.pointer('pointerdown', 50, 50)
    v.pointer('pointerup', 50, 50)
    expect(v.kinds()).toEqual(['mouse_move', 'mouse_button', 'mouse_button'])
    await v.wander(500)
    v.sent()
    v.pointer('pointerdown', 64, 50)
    expect(v.kinds()).toEqual(['mouse_press'])
    expect(v.asked).toHaveBeenCalledTimes(1)
  })

  it('a drag that keeps the cursor out of sight is no app holding it', async () => {
    const v = await shown()
    v.pointer('pointermove', 50, 50)
    await v.wait(20)
    v.hide()
    v.pointer('pointerdown', 50, 50)
    for (let i = 0; i < 10; i++) {
      v.pointer('pointermove', 60 + i, 50, { buttons: 1 })
      await v.wait(100)
    }
    v.pointer('pointerup', 69, 50)
    v.sent()
    v.pointer('pointerdown', 69, 50)
    expect(v.kinds()).toEqual(['mouse_button'])
    expect(v.asked).not.toHaveBeenCalled()
  })

  it('the app answers the click with its cursor before the browser gives the lock: the lock goes again', async () => {
    const v = await shown()
    v.hide()
    v.pointer('pointerdown', 20, 50)
    v.host({ t: 'cursor:pos', id: 1, x: 20, y: 50 })
    v.lock(true)
    expect(v.rc.relativeMouse.value).toBe(false)
    v.pointer('pointerup', 20, 50)
    expect(v.kinds().filter((t) => t === 'mouse_button')).toEqual([])
  })

  it('a lock the browser refuses: the press is let go where it was made', async () => {
    const v = await shown()
    v.asked.mockRejectedValue(new Error('refused'))
    v.hide()
    v.pointer('pointerdown', 20, 50)
    await v.wait(0)
    expect(v.rc.relativeMouseAuto.value).toBe(false)
    v.pointer('pointercancel', 20, 50)
    expect(v.kinds()).toEqual(['mouse_press', 'mouse_release'])
    // And the next one is a click of its own again, once the cursor is back.
    v.host({ t: 'cursor:pos', id: 1, x: 20, y: 50 })
    v.pointer('pointerdown', 20, 50)
    v.pointer('pointerup', 20, 50)
    expect(v.kinds()).toEqual(['mouse_button', 'mouse_button'])
  })
})

describe('#3316 — a press or a release in relative mode, on the shipped stage', () => {
  /** A viewer whose person has taken the mouse. One send has just gone, so what
   *  the mouse moves next is gathered, not sent. */
  const taken = async (words: string[]) => {
    const v = await viewer([...words, 'mouse-rel'])
    v.rc.setRelativeMouseAllowed(true)
    v.lock(true)
    await vi.advanceTimersByTimeAsync(20)
    return v
  }

  it.each(['new', 'old'] as const)('sends what the fixture says to a device that is %s', async (age) => {
    const v = await taken(FIXTURE.device_words[age])
    v.counts(5)
    v.counts(7, 1)
    v.pointer('pointerdown', 50, 50)
    v.counts(3)
    await vi.advanceTimersByTimeAsync(20)
    v.pointer('pointerup', 50, 50)
    if (age === 'new') expect(v.sent()).toEqual(FIXTURE.relative.two_channels)
    else expect(v.frames()).toEqual(FIXTURE.relative.one_channel)
  })

  it('names only the counts a person cannot have seen missing yet', async () => {
    const v = await taken(FIXTURE.device_words.new)
    v.counts(5)
    await vi.advanceTimersByTimeAsync(1)
    v.counts(7)
    await vi.advanceTimersByTimeAsync(COUNTS_NAMED_MS - 1)
    v.sent()
    v.pointer('pointerdown', 50, 50)
    expect(v.sent()).toEqual([['keys', { t: 'mouse_press', btn: 'left', edge: 1, counts: [[2, 7, 0]] }]])
    v.pointer('pointerup', 50, 50)
    expect(v.sent()).toEqual([['keys', { t: 'mouse_release', btn: 'left', edge: 2 }]])
  })

  /** Every way a press or a release goes out in relative mode. What the mouse
   *  moved since the last send goes ahead of it, and it names that. */
  const edges: [string, string, (v: Rig) => void, (v: Rig) => void][] = [
    ['the mouse presses', 'mouse_press', () => {}, (v) => v.pointer('pointerdown', 50, 50)],
    ['the mouse lets go', 'mouse_release', (v) => v.pointer('pointerdown', 50, 50), (v) => v.pointer('pointerup', 50, 50)],
    ['the browser cancels the press', 'mouse_release', (v) => v.pointer('pointerdown', 50, 50), (v) => v.pointer('pointercancel', 50, 50)],
    ['the person leaves the lock in a drag', 'mouse_release', (v) => v.pointer('pointerdown', 50, 50), (v) => v.lock(false)],
    ['an on-screen button presses', 'mouse_press', () => {}, (v) => v.rc.touchControlsSink.button('left', true)],
  ]
  it.each(edges)('%s: the counts gathered since the last send go first', async (_way, t, before, edge) => {
    const v = await taken(FIXTURE.device_words.new)
    before(v)
    await vi.advanceTimersByTimeAsync(200)
    v.counts(5)
    v.counts(7)
    expect(v.sent().at(-1)).toMatchObject(['motion', { dx: 5 }])
    edge(v)
    const [moved, went] = v.sent()
    expect(moved).toMatchObject(['motion', { t: 'mouse_rel', dx: 7, n: 2 }])
    expect(went).toMatchObject(['keys', { t, counts: [[1, 5, 0], [2, 7, 0]] }])
  })

  it('a finger on the trackpad lets go: the same', async () => {
    const v = await viewer([...FIXTURE.device_words.new, 'mouse-rel'])
    v.rc.setRelativeMouseAllowed(true)
    v.rc.setTouchMode('trackpad')
    v.rc.mediaIntrinsicW.value = 200
    v.rc.mediaIntrinsicH.value = 100
    const finger = (type: string, x: number) => v.pointer(type, x, 50, { pointerType: 'touch' })
    // It rests on the pad for long enough to take hold, then drags.
    finger('pointerdown', 50)
    await vi.advanceTimersByTimeAsync(600)
    expect(v.sent()).toEqual([['keys', { t: 'mouse_press', btn: 'left', edge: 1 }]])
    finger('pointermove', 55)
    finger('pointermove', 62)
    finger('pointerup', 62)
    expect(v.sent()).toEqual([
      ['motion', { t: 'mouse_rel', dx: 5, dy: 0, edge: 1, n: 1 }],
      ['motion', { t: 'mouse_rel', dx: 7, dy: 0, edge: 1, n: 2 }],
      ['keys', { t: 'mouse_release', btn: 'left', edge: 2, counts: [[1, 5, 0], [2, 7, 0]] }],
    ])
  })
})

describe('#5272 — in relative mode each count of the mouse goes out once, on the shipped stage', () => {
  /** One event of the browser: the counts it carries, and when the newest motion
   *  in it was made. */
  type Told = { kind: 'raw' | 'move'; at: number; dx: number; dy: number }
  const raw = (at: number, dx: number, dy = 0): Told => ({ kind: 'raw', at, dx, dy })
  const move = (at: number, dx: number, dy = 0): Told => ({ kind: 'move', at, dx, dy })

  /** A viewer in a browser that has `pointerrawupdate`, or not. */
  const inBrowser = async (hasRaw = true) => {
    if (hasRaw) Object.defineProperty(HTMLElement.prototype, 'onpointerrawupdate', { configurable: true, value: null })
    const v = await viewer([...FIXTURE.device_words.new, 'mouse-rel'])
    v.rc.setRelativeMouseAllowed(true)
    const one = (e: Told, more: object = {}) =>
      v.pointer(e.kind === 'raw' ? 'pointerrawupdate' : 'pointermove', 50, 50, {
        movementX: e.dx, movementY: e.dy, timeStamp: e.at, ...more,
      })
    /** Each event past the send gap, so each count shows where it went out. */
    const tell = async (events: Told[], more?: object) => {
      for (const e of events) {
        one(e, more)
        await vi.advanceTimersByTimeAsync(20)
      }
    }
    const counts = () => v.sent().map(([, f]) => f as Frame).filter((f) => f.t === 'mouse_rel').map((f) => [f.dx, f.dy])
    return { v, one, tell, counts }
  }
  afterEach(() => void Reflect.deleteProperty(HTMLElement.prototype, 'onpointerrawupdate'))

  // What each browser makes of a motion, as measured with a kernel mouse on a
  // headed browser on 2026-12-26.
  it.each<[string, boolean, Told[], number[][]]>([
    ['Chrome, where a raw event can come after the move that holds it', true,
      [raw(1, 3, 1), move(1, 3, 1), raw(2, 4), move(3, 9, -1), raw(3, 5, -1), raw(4, 6, 2), move(4, 6, 2), move(5, 2), raw(5, 2)],
      [[3, 1], [4, 0], [5, -1], [6, 2], [2, 0]]],
    ['Chrome, where that raw event holds newer motion too', true,
      [raw(2, 7), move(1, 3), move(3, 6), raw(5, 10), move(5, 8)],
      [[7, 0], [10, 0]]],
    ['Firefox from 148', true,
      [raw(1, 3, 1), raw(2, 4), move(2, 7, 1), raw(3, 5, -1), raw(4, 6, 2), move(4, 11, 1)],
      [[3, 1], [4, 0], [5, -1], [6, 2]]],
    ['Firefox 140 to 147, whose raw event carries nothing', true,
      [raw(1, 0), raw(2, 0), move(2, 7, 1), raw(3, 0), raw(4, 0), move(4, 11, 1)],
      [[7, 1], [11, 1]]],
    ['a browser without the raw event', false,
      [move(2, 7, 1), move(4, 11, 1)],
      [[7, 1], [11, 1]]],
  ])('%s', async (_browser, hasRaw, events, out) => {
    const { v, tell, counts } = await inBrowser(hasRaw)
    v.lock(true)
    await tell(events)
    expect(counts()).toEqual(out)
  })

  it('takes nothing twice as the raw event begins to carry the motion', async () => {
    const { v, tell, counts } = await inBrowser()
    v.lock(true)
    // The first raw event is as old as the move that went out already.
    await tell([raw(1, 0), move(1, 3), move(2, 4), raw(2, 4), raw(3, 5), move(3, 5)])
    expect(counts()).toEqual([[3, 0], [4, 0], [5, 0]])
  })

  it('goes back to the moves when the raw events fall silent, and loses and repeats nothing', async () => {
    const { v, tell, counts } = await inBrowser()
    v.lock(true)
    // The first move holds the 5 that went out, and 4 no raw event tells.
    await tell([raw(1, 5), raw(2, 0), move(2, 9), raw(3, 0), move(3, 6), raw(4, 0), move(4, 7), raw(5, 0), move(5, 8)])
    expect(counts()).toEqual([[5, 0], [17, 0], [8, 0]])
    await tell([raw(6, 3), move(6, 3), raw(7, 2), move(7, 2)])
    expect(counts()).toEqual([[3, 0], [2, 0]])
  })

  // No browser measured does this: there the two tell the same and often meet.
  it.each([['newer', 0.5], ['older', -0.5]])('saves up no jump where the raw events tell half of it and are always %s', async (_which, off) => {
    const { v, tell, counts } = await inBrowser()
    v.lock(true)
    for (let i = 1; i <= 20; i++) await tell([raw(i + off, 5), move(i, 10)])
    expect(counts()).toEqual(Array(20).fill([5, 0]))
    // The three moves, and what one frame of both can hold.
    await tell([move(21, 10), move(22, 10), move(23, 10)])
    expect(counts().reduce((sum, [dx]) => sum + Number(dx), 0)).toBe(30 + 15)
  })

  it('counts no motion from before the lock, and what it knew before does not hold the next lock back', async () => {
    const { v, tell, counts } = await inBrowser()
    // The mouse is moving as the browser gives the lock.
    await tell([raw(1, 4)])
    v.lock(true)
    await tell([move(1, 4), raw(2, 5), move(2, 5)])
    expect(counts()).toEqual([[5, 0]])
    v.lock(false)
    v.lock(true)
    await tell([raw(3, 0), move(3, 4), raw(4, 0), move(4, 6), raw(5, 0), move(5, 7)])
    expect(counts()).toEqual([[17, 0]])
  })

  it('a press in the middle comes after exactly the motion before it', async () => {
    const { v, one, tell } = await inBrowser()
    v.lock(true)
    await tell([raw(1, 5), move(1, 5)])
    v.sent()
    for (const e of [raw(2, 2), raw(3, 7), move(3, 9)]) one(e)
    v.pointer('pointerdown', 50, 50)
    expect(v.sent()).toMatchObject([
      ['motion', { t: 'mouse_rel', dx: 2 }],
      ['motion', { t: 'mouse_rel', dx: 7 }],
      ['keys', { t: 'mouse_press' }],
    ])
  })

  it('a finger goes once too, whose first step no raw event tells', async () => {
    const { v, tell, counts } = await inBrowser()
    v.lock(true)
    await tell([raw(1, 5), move(1, 5)])
    await tell([raw(2, 0), move(2, 4), raw(3, 3), move(3, 3)], { pointerId: 2, pointerType: 'touch' })
    await tell([raw(4, 6), move(4, 6)])
    expect(counts()).toEqual([[5, 0], [4, 0], [3, 0], [6, 0]])
  })

  it('outside relative mode the pointer still goes where the raw event says, at once', async () => {
    const { v } = await inBrowser()
    await vi.advanceTimersByTimeAsync(20)
    v.pointer('pointerrawupdate', 100, 50, { movementX: 50, movementY: 0 })
    expect(v.sent()).toMatchObject([['motion', { t: 'mouse_move', x: 0.5, y: 0.5 }]])
  })
})

/** `code` with v for a press and ^ for a release. */
const keys = (v: Rig) =>
  v.frames().map((f) => (f.t === 'key' ? `${Number(f.code).toString(16)}${f.down ? 'v' : '^'}` : String(f.t)))

describe.each(['new', 'old'] as const)('#3316 — the key listener on the shipped stage, a device that is %s', (age) => {
  const words = FIXTURE.device_words[age]

  it('lets go of a letter whose Ctrl went first', async () => {
    const v = await viewer(words)
    v.key('keydown', { key: 'Control', code: 'ControlLeft', ctrlKey: true })
    v.key('keydown', { key: 'a', code: 'KeyA', ctrlKey: true })
    v.key('keyup', { key: 'Control', code: 'ControlLeft' })
    v.key('keyup', { key: 'a', code: 'KeyA' })
    expect(keys(v)).toEqual(['e0v', '4v', 'e0^', '4^'])
  })

  it('leaves what an on-screen control holds to that control', async () => {
    const v = await viewer(words)
    v.rc.touchControlsSink.key(0x1a, true)
    v.key('keydown', { key: 'w', code: 'KeyW' })
    v.key('keyup', { key: 'w', code: 'KeyW' })
    expect(keys(v)).toEqual(['1av', 'key_text'])
    v.rc.touchControlsSink.key(0x1a, false)
    expect(keys(v)).toEqual(['1av', 'key_text', '1a^'])
  })

  it('lets go at once of a key under Cmd on a Mac, whose release the browser never says', async () => {
    vi.spyOn(globalThis.navigator, 'userAgent', 'get').mockReturnValue(MAC)
    const v = await viewer(words)
    v.key('keydown', { key: 'Meta', code: 'MetaLeft', metaKey: true })
    v.key('keydown', { key: 'z', code: 'KeyZ', metaKey: true })
    v.key('keyup', { key: 'Meta', code: 'MetaLeft' })
    expect(keys(v)).toEqual(['e3v', '1dv', '1d^', 'e3^'])
    // Both frames of the tap on the channel that loses neither.
    if (age === 'new') expect(v.pc.wire.every(([ch]) => ch === v.channels[1])).toBe(true)
  })
})

describe('#5012 — the candidates of a peer that is gone', () => {
  it('are not sent under the session that replaced it', async () => {
    const v = await viewer(FIXTURE.device_words.old)
    const live = async (session_id: string) => {
      v.deliver({ t: 'rc:session.created', session_id, agent_id: AGENT })
      v.deliver({ t: 'rc:ready', session_id })
      await vi.advanceTimersByTimeAsync(0)
    }
    const candidate = (name: string) => ({ candidate: { toJSON: () => ({ candidate: name }) } })
    const ice = () => v.signals.filter((m) => m.t === 'rc:ice').map((m) => (m.candidate as Frame).candidate)
    await live('c00000000000000000000001')
    v.pc.onicecandidate?.(candidate('its own'))
    expect(ice()).toEqual(['its own'])
    v.rc.disconnect()
    await v.dial()
    await live('c00000000000000000000002')
    v.pc.onicecandidate?.(candidate('late'))
    expect(ice()).toEqual(['its own'])
  })
})
