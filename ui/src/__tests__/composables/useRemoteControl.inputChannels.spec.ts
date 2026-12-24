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
import { agentTakesReliableKeys, createInputNumbers } from '@/composables/inputChannels'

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
  const pointer = (type: string, x: number, y: number) =>
    stage.dispatchEvent(
      Object.assign(new MouseEvent(type, { bubbles: true, cancelable: true, clientX: x, clientY: y, button: 0 }), {
        pointerId: 1,
        pointerType: 'mouse',
      }),
    )
  const key = (type: 'keydown' | 'keyup', init: KeyboardEventInit) =>
    window.dispatchEvent(new KeyboardEvent(type, { bubbles: true, cancelable: true, ...init }))
  pointer('pointerenter', 50, 50)
  pc.wire.length = 0
  return { rc, pc, dial, channels, stage, pointer, key, signals, deliver: (m: Frame) => [...listeners].forEach((l) => l(m)), frames: () => pc.wire.map(([, f]) => f) }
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
  detach?.()
  detach = null
  document.body.innerHTML = ''
  vi.useRealTimers()
  vi.unstubAllGlobals()
  vi.restoreAllMocks()
  localStorage.clear()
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

  it('sends the counts gathered before a relative press ahead of it, on its channel', async () => {
    const v = await viewer([...FIXTURE.device_words.new, 'mouse-rel'])
    v.rc.setRelativeMouseAllowed(true)
    const sink = v.rc.touchControlsSink
    await vi.advanceTimersByTimeAsync(20)
    sink.move(5, 0)
    sink.move(7, 1)
    sink.button('left', true)
    sink.move(3, 0)
    await vi.advanceTimersByTimeAsync(20)
    sink.button('left', false)
    expect(v.pc.wire.map(([ch, f]) => [ch === v.channels[1], f])).toEqual([
      [false, { t: 'mouse_rel', dx: 5, dy: 0, edge: 0 }],
      [true, { t: 'mouse_rel', dx: 7, dy: 1 }],
      [true, { t: 'mouse_press', btn: 'left', edge: 1 }],
      [false, { t: 'mouse_rel', dx: 3, dy: 0, edge: 1 }],
      [true, { t: 'mouse_release', btn: 'left', edge: 2 }],
    ])
  })

  it('sends the Ctrl+Alt+Del button\'s keys on the channel for keys too', async () => {
    const v = await viewer(FIXTURE.device_words.new)
    v.rc.sendCtrlAltDel()
    expect(v.pc.wire.map(([ch]) => ch)).toEqual(Array(6).fill(v.channels[1]))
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
