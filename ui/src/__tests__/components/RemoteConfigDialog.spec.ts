// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #3156 — Device configuration opened with an EMPTY draft the first time after
// a page load, whatever the device's desired config held. AgentsSection mounts
// the dialog with `v-if` on its target and sets the target and the open flag
// in the same tick, so the dialog mounts already open, and a lazy watch on
// `modelValue` never ran for that open. Request was enabled, and a Request
// from there sent only the keys the user touched: every key the device was
// already managed for dropped out of its desired config.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils'
import { createVuetify } from 'vuetify'
import * as components from 'vuetify/components'
import * as directives from 'vuetify/directives'
import type { Agent } from '@/stores/agents'
import { ApiError } from '@/api/client'
import { DEFAULT_ADMIN } from '@/utils/permissions'

const hoisted = vi.hoisted(() => ({
  agent: {} as Record<string, unknown>,
  tenant: { myPermissions: null as number | null, isOwner: true },
}))

vi.mock('@/stores/agents', () => ({ useAgentStore: () => hoisted.agent }))
// The real client imports the app router. The dialog reads only ApiError's
// status (FR-167 D23: a 409 reloads the device), so a stand-in of its shape.
vi.mock('@/api/client', () => {
  class ApiError extends Error {
    constructor(
      public status: number,
      public data: unknown,
      message?: string,
    ) {
      super(message || (data as Record<string, string> | null)?.message || `API error ${status}`)
    }
  }
  return { api: { get: vi.fn(), post: vi.fn(), put: vi.fn(), delete: vi.fn() }, ApiError }
})
// An owner may grant both exec and SSH, so no switch is disabled. FR-167 D23's
// cells set a device admin's mask instead, for one test each.
vi.mock('@/stores/tenant', () => ({
  useTenantStore: () => hoisted.tenant,
}))

import RemoteConfigDialog from '@/components/admin/RemoteConfigDialog.vue'

const vuetify = createVuetify({ components, directives })

beforeAll(() => {
  // Vuetify overlays measure themselves against the viewport; jsdom has
  // neither a ResizeObserver nor a visualViewport.
  const g = globalThis as unknown as Record<string, unknown>
  if (!('ResizeObserver' in g)) {
    g.ResizeObserver = class {
      observe() {}
      unobserve() {}
      disconnect() {}
    }
  }
  if (!('visualViewport' in g)) {
    g.visualViewport = {
      width: 1024,
      height: 768,
      offsetLeft: 0,
      offsetTop: 0,
      pageLeft: 0,
      pageTop: 0,
      scale: 1,
      addEventListener() {},
      removeEventListener() {},
    }
  }
})

/** The store as a fresh page load has it: the org gates not read yet. */
function agentStore() {
  return {
    orgExecEnabled: null as boolean | null,
    orgSshEnabled: null as boolean | null,
    ensureOrgExecEnabled: vi.fn(),
    ensureOrgSshEnabled: vi.fn(),
    updateDesiredConfig: vi.fn().mockResolvedValue({ revision: 4 }),
    fetchAgent: vi.fn().mockResolvedValue({}),
  }
}

let store: ReturnType<typeof agentStore>
beforeEach(() => {
  store = agentStore()
  hoisted.agent = store
  hoisted.tenant = { myPermissions: null, isOwner: true }
})

let wrapper: VueWrapper | null = null
afterEach(() => {
  wrapper?.unmount()
  wrapper = null
  document.body.innerHTML = ''
})

const TID = 'aaaaaaaaaaaaaaaaaaaaaaaa'
const AGENT_ID = 'c00000000000000000000001'

/** A device already managed for four keys, as the server recorded them. */
function managedAgent(): Agent {
  return {
    id: AGENT_ID,
    name: 'build-01',
    agent_version: '0.4.188',
    remote_config: {
      desired: {
        revision: 3,
        exec_enabled: true,
        ssh_enabled: false,
        encoder_cells_deny: 'hevc_qsv:yuv444',
        color_description: 'off',
      },
      state: 'applied',
    },
  } as Agent
}

function mountDialog(modelValue: boolean) {
  const w = mount(RemoteConfigDialog, {
    props: { modelValue, tenantId: TID, agent: managedAgent() },
    global: { plugins: [vuetify] },
    attachTo: document.body,
  })
  wrapper = w
  return w
}

// The dialog's content is teleported to <body>, outside the wrapper.

/** The pressed button of the three-state switch whose label names `key`. */
function switchState(key: string): string | undefined {
  return [...document.body.querySelectorAll('.v-btn-toggle')]
    .find((t) => t.parentElement?.textContent?.includes(`(${key})`))
    ?.querySelector('.v-btn--active')
    ?.textContent?.trim()
}

/** The input of the text field whose label names `key`. */
function field(key: string): HTMLInputElement | null | undefined {
  return [...document.body.querySelectorAll('.v-text-field')]
    .find((f) => f.textContent?.includes(`(${key})`))
    ?.querySelector('input')
}

/** What the select whose label names `key` shows as chosen. */
function selection(key: string): string | undefined {
  return [...document.body.querySelectorAll('.v-select')]
    .find((s) => s.textContent?.includes(`(${key})`))
    ?.querySelector('.v-select__selection-text')
    ?.textContent?.trim()
}

function button(text: string): HTMLButtonElement | undefined {
  return [...document.body.querySelectorAll<HTMLButtonElement>('.v-card-actions button')].find(
    (b) => b.textContent?.trim() === text,
  )
}

/** The recorded config, shown as recorded, with nothing yet to request. */
function expectRecordedDraft() {
  expect(switchState('exec_enabled')).toBe('On')
  expect(switchState('ssh_enabled')).toBe('Off')
  expect(field('encoder_cells_deny')?.value).toBe('hevc_qsv:yuv444')
  expect(selection('color_description')).toBe('Off: no colour description, as earlier roomlerd versions sent')
  expect(button('Request')?.disabled).toBe(true)
}

describe('RemoteConfigDialog fills its draft from the device (#3156)', () => {
  it('on the first open, when it mounts already open', async () => {
    mountDialog(true)
    await flushPromises()
    expectRecordedDraft()
    // And reads the org gates, as every later open does.
    expect(store.ensureOrgExecEnabled).toHaveBeenCalledWith(TID)
    expect(store.ensureOrgSshEnabled).toHaveBeenCalledWith(TID)
  })

  it('when a mounted, closed dialog opens', async () => {
    const w = mountDialog(false)
    await flushPromises()
    // Mounted closed, it asks for nothing and emits nothing.
    expect(store.ensureOrgExecEnabled).not.toHaveBeenCalled()
    expect(store.ensureOrgSshEnabled).not.toHaveBeenCalled()
    expect(w.emitted('update:modelValue')).toBeUndefined()
    // Cast, as VideoTileFr124.spec.ts does: the hosted image type-checks
    // `.vue` through env.d.ts's shim (oven/bun has no `node`), where a REAL
    // prop fails the excess-property check. Uncast, this broke every hosted
    // image build after #3176.
    await w.setProps({ modelValue: true } as unknown as Parameters<typeof w.setProps>[0])
    await flushPromises()
    expectRecordedDraft()
  })

  it('so a Request from the first open keeps every key already managed', async () => {
    mountDialog(true)
    await flushPromises()
    const fps = field('fps_deny')!
    fps.value = '*:144'
    fps.dispatchEvent(new Event('input'))
    await flushPromises()
    button('Request')!.click()
    await flushPromises()
    expect(store.updateDesiredConfig).toHaveBeenCalledWith(TID, AGENT_ID, {
      exec_enabled: true,
      ssh_enabled: false,
      encoder_cells_deny: 'hevc_qsv:yuv444',
      fps_deny: '*:144',
      color_description: 'off',
    })
  })
})

// #4325 — a server grant (`roomler ssh`) is tried before the key list and
// needs no key and no account mode on the device, so an SSH device with an
// empty list is reached by every grant: the list is the break-glass route.
// The account mode still decides whether a KEY-LIST session runs anything.

/** A device whose request manages exactly `desired`. */
function sshAgent(desired: Record<string, unknown>): Agent {
  return {
    id: AGENT_ID,
    name: 'build-01',
    agent_version: '0.4.188',
    remote_config: { desired: { revision: 3, ...desired }, state: 'applied' },
  } as Agent
}

function mountOpen(agent: Agent) {
  const w = mount(RemoteConfigDialog, {
    props: { modelValue: true, tenantId: TID, agent },
    global: { plugins: [vuetify] },
    attachTo: document.body,
  })
  wrapper = w
  return w
}

/** The text of every alert the dialog shows, whitespace collapsed. */
function alerts(): string[] {
  return [...document.body.querySelectorAll('.v-alert')].map(
    (a) => a.textContent?.replace(/\s+/g, ' ').trim() ?? '',
  )
}

describe('RemoteConfigDialog says what an SSH key list does (#4325)', () => {
  it('raises no warning for SSH on with an empty key list, which server grants still reach', async () => {
    mountOpen(sshAgent({ ssh_enabled: true, ssh_authorized_keys: [] }))
    await flushPromises()
    expect(alerts().filter((t) => /nobody|key list|authorized keys/i.test(t))).toEqual([])
    // The caption under the box says what an empty list leaves.
    const page = document.body.textContent?.replace(/\s+/g, ' ') ?? ''
    expect(page).toContain('only server grants (roomler ssh) can sign in')
    expect(page).not.toMatch(/empty list means nobody/i)
  })

  it('does not say SSH needs authorized keys when the list is left to the device', async () => {
    mountOpen(sshAgent({ ssh_enabled: true }))
    await flushPromises()
    const text = alerts().join('\n')
    expect(text).not.toMatch(/needs authorized keys/i)
    // What stays true: keys of the device's own run only with an account mode.
    expect(text).toContain('a key-list session authenticates and then runs nothing')
    expect(text).toContain('Server grants (roomler ssh) need neither')
  })

  it('keeps the account-mode warning when keys are sent without one', async () => {
    mountOpen(sshAgent({ ssh_enabled: true, ssh_authorized_keys: ['ssh-ed25519 AAAAC3Nza test@host'] }))
    await flushPromises()
    expect(
      alerts().some((t) =>
        t.includes('You are sending keys but not an account mode. A key-list session on a device whose account mode is unset authenticates and then runs nothing.'),
      ),
    ).toBe(true)
  })
})

// #4947 — the IPv6 host switch is pushable on the colour description's terms:
// a select of four states (not managed, the device's default, off, on), whose
// managed word the dialog shows and a Request carries on.
describe('RemoteConfigDialog pushes the IPv6 host switch (#4947)', () => {
  it('shows a managed off and keeps it in a Request', async () => {
    mountOpen(sshAgent({ ice_host_ipv6: 'off' }))
    await flushPromises()
    expect(selection('ice_host_ipv6')).toBe('Off: no host candidates on IPv6 addresses')
    const fps = field('fps_deny')!
    fps.value = '*:144'
    fps.dispatchEvent(new Event('input'))
    await flushPromises()
    button('Request')!.click()
    await flushPromises()
    expect(store.updateDesiredConfig).toHaveBeenCalledWith(TID, AGENT_ID, {
      fps_deny: '*:144',
      ice_host_ipv6: 'off',
    })
  })

  it('shows a requested clear as the device default, and says what off leaves', async () => {
    mountOpen(sshAgent({ ice_host_ipv6: '' }))
    await flushPromises()
    expect(selection('ice_host_ipv6')).toBe('The device’s built-in default (on)')
    const page = document.body.textContent?.replace(/\s+/g, ' ') ?? ''
    expect(page).toContain('its IPv4 host, server-reflexive and relay candidates stay as they are')
    expect(page).toContain('cannot take the device offline')
  })

  // #4947 review R3 — the caption says the three cases its doc states
  // (docs/remote-config.md): where a push reads applied while the sessions
  // keep their IPv6 host candidates, and where Off leaves a session no path.
  // Read from this select's own caption: rc_media_legacy's says the first
  // sentence for its own key.
  it('says where a push reads applied with nothing changed, and where off can leave no path', async () => {
    mountOpen(sshAgent({ ice_host_ipv6: 'off' }))
    await flushPromises()
    const caption = captionOf('ice_host_ipv6')
    expect(caption).toContain('cannot take the device offline')
    expect(caption).toContain(
      'on a device with no IPv4 address, Off leaves remote desktop and data-channel tunnels only a server-reflexive candidate on IPv6 and a relay over TCP (TURNS), each only where its server is reachable over IPv6, and no path at all where neither is',
    )
    // Review F1-1: on a two-row Mac a value in one half's environment wins
    // over a push to that half's row only, so the sentence names the row.
    expect(caption).toContain(
      "A value set in the daemon's environment (ROOMLERD_ICE_HOST_IPV6) still wins over a push to its row, and the device reports the push applied",
    )
    expect(caption).toContain(
      'A device whose roomlerd predates this key ignores it and reports the push applied',
    )
  })

  // #4947 review F1-1 — an off wins from either half of a two-row Mac (#4949),
  // so the caption says where an On reads applied and the person's sessions
  // stay off: under an Off on the other row.
  it("says that on a two-row Mac the person's sessions follow an Off on either row", async () => {
    mountOpen(sshAgent({ ice_host_ipv6: 'on' }))
    await flushPromises()
    const caption = captionOf('ice_host_ipv6')
    expect(caption).toContain(
      "On a Mac shown as two rows, the person's sessions offer IPv6 host candidates only while both rows say on, so an On pushed to one row reads applied and leaves them off while the other says Off",
    )
  })

  // #4947 review N6 — a pushed On writes `true`, which stays when a release
  // turns the default off; only the built-in default follows releases.
  it('says that On pins the value and the built-in default follows each release', async () => {
    mountOpen(sshAgent({ ice_host_ipv6: 'on' }))
    await flushPromises()
    const caption = captionOf('ice_host_ipv6')
    expect(caption).toContain(
      'On pins the value, where the built-in default follows each release: should a release turn the default off, a device pushed On stays on',
    )
  })

  // #4947 review F1-2 — the operator kept both directions behind the device's
  // opt-in (the ruling of 2026-12-14), as for exec_enabled, and said to say it
  // plainly: a pushed On, or the default, also undoes an Off the owner set on
  // the device, and an Off in the daemon's environment beats every push.
  it('says that On or the default also undoes an Off set on the device, and what beats every push', async () => {
    mountOpen(sshAgent({ ice_host_ipv6: '' }))
    await flushPromises()
    const caption = captionOf('ice_host_ipv6')
    expect(caption).toContain(
      'On, or the built-in default, also undoes an Off set on the device itself (roomler config set): a device that opted in to remote config accepts both, as it accepts a push of remote execution',
    )
    expect(caption).toContain(
      "An Off in the daemon's environment (ROOMLERD_ICE_HOST_IPV6=0) beats every push",
    )
  })
})

/** The caption under the select whose label names `key`, its spaces folded. */
function captionOf(key: string): string {
  const select = [...document.body.querySelectorAll('.v-select')].find((s) =>
    s.textContent?.includes(`(${key})`),
  )
  return select?.nextElementSibling?.textContent?.replace(/\s+/g, ' ') ?? ''
}

// FR-167 D23 — the canary list: a field of its own, filled from the request;
// an ADD is stopped before it is sent where the server would refuse it
// (ADMINISTRATOR first, then a device whose hello says `media-canary`, matched
// by equality), a take-away never is; and the crash guard's hold is on screen.
describe('RemoteConfigDialog pushes the canary list inside D23 (FR-167)', () => {
  /** A device of a build that takes a pushed canary list, unless `rpc` says
   *  otherwise. */
  function canaryAgent(
    desired: Record<string, unknown>,
    rpc: string[] = ['config', 'config-report', 'media-plan', 'media-canary'],
    remote: Record<string, unknown> = {},
  ): Agent {
    return {
      id: AGENT_ID,
      name: 'build-01',
      agent_version: '0.4.249',
      capabilities: { rpc },
      remote_config: { desired: { revision: 3, ...desired }, state: 'applied', ...remote },
    } as unknown as Agent
  }

  async function typeInto(key: string, value: string) {
    const input = field(key)!
    input.value = value
    input.dispatchEvent(new Event('input'))
    await flushPromises()
  }

  function canaryWarning(): string | undefined {
    return alerts().find((t) => t.includes('canary list'))
  }

  it('fills the field from the request, and an administrator sends an add', async () => {
    mountOpen(canaryAgent({ rc_media_canary: 'capture_wait' }))
    await flushPromises()
    expect(field('rc_media_canary')?.value).toBe('capture_wait')
    await typeInto('rc_media_canary', 'capture_wait, copy_readback')
    expect(canaryWarning()).toBeUndefined()
    button('Request')!.click()
    await flushPromises()
    expect(store.updateDesiredConfig).toHaveBeenCalledWith(TID, AGENT_ID, {
      rc_media_canary: 'capture_wait, copy_readback',
    })
  })

  it('stops a device admin below ADMINISTRATOR before an add, and never before a take-away', async () => {
    hoisted.tenant = { myPermissions: DEFAULT_ADMIN, isOwner: false }
    mountOpen(canaryAgent({ rc_media_canary: 'capture_wait,copy_readback' }))
    await flushPromises()
    // A swap adds a name: refused, Request off, the words say whose call it is.
    await typeInto('rc_media_canary', 'capture_wait,cross_adapter')
    expect(canaryWarning()).toContain('cross_adapter')
    expect(canaryWarning()).toContain('ADMINISTRATOR')
    expect(button('Request')?.disabled).toBe(true)
    // The stored names again, in another order: nothing to stop.
    await typeInto('rc_media_canary', 'copy_readback, capture_wait')
    expect(canaryWarning()).toBeUndefined()
    // A shorter list, none, and a blank box (not managed) add nothing, so
    // nothing stops them (a blank box is no kill: the device keeps its file).
    for (const v of ['capture_wait', 'none', '']) {
      await typeInto('rc_media_canary', v)
      expect(canaryWarning(), v).toBeUndefined()
      expect(button('Request')?.disabled, v).toBe(false)
    }
    button('Request')!.click()
    await flushPromises()
    expect(store.updateDesiredConfig).toHaveBeenCalledWith(TID, AGENT_ID, {})
  })

  it('counts every name as an add when the list was not managed', async () => {
    hoisted.tenant = { myPermissions: DEFAULT_ADMIN, isOwner: false }
    mountOpen(canaryAgent({ rc_media_legacy: 'none' }))
    await flushPromises()
    await typeInto('rc_media_canary', 'capture_wait')
    expect(canaryWarning()).toContain('ADMINISTRATOR')
    await typeInto('rc_media_canary', 'none')
    expect(canaryWarning()).toBeUndefined()
  })

  it('stops an add to a device whose hello lacks the verb, or says a longer one', async () => {
    for (const rpc of [[], ['config', 'media-plan'], ['media-canary-v2']]) {
      mountOpen(canaryAgent({ rc_media_canary: 'none' }, rpc))
      await flushPromises()
      await typeInto('rc_media_canary', 'capture_wait')
      expect(canaryWarning(), rpc.join()).toContain('Update the device first')
      expect(button('Request')?.disabled).toBe(true)
      // A take-away is never stopped, an old device's included: the list does
      // nothing there either way (the view notes it `ignored`).
      await typeInto('rc_media_canary', '')
      expect(canaryWarning()).toBeUndefined()
      wrapper?.unmount()
      wrapper = null
      document.body.innerHTML = ''
    }
  })

  it('says what the crash guard holds, and the way back', async () => {
    mountOpen(
      canaryAgent(
        { rc_media_canary: 'capture_wait' },
        undefined,
        {
          state: 'held',
          report: {
            revision: 3,
            outcome: 'applied',
            live: [],
            needs_restart: [],
            held: ['capture_wait:crashed'],
            reported_at: '2026-12-15T06:00:00Z',
          },
        },
      ),
    )
    await flushPromises()
    const status = alerts().find((t) => t.includes('crash guard holds'))
    expect(status).toBeDefined()
    expect(status).toContain("Held by the device's crash guard: capture_wait:crashed")
    expect(status).toContain('until a pushed canary list stops naming them')
    expect(status).toContain('does not lift a name a push named')
    expect(status).toContain('while the device is online')
  })

  // F3: on a daemon before D23 the stored list does nothing either way, so the
  // dialog says so beside the state, and names the kill that works there.
  it('notes a canary list the device cannot read, and names the kill there', async () => {
    mountOpen(
      canaryAgent({ rc_media_canary: 'none' }, ['config', 'config-report'], {
        ignored: ['rc_media_canary'],
      }),
    )
    await flushPromises()
    const status = alerts().find((t) => t.startsWith('Applied'))
    expect(status).toBeDefined()
    expect(status).toContain("This device's roomlerd predates rc_media_canary")
    expect(status).toContain('ignores the list either way')
    expect(status).toContain('use rc_media_legacy')
  })

  it('says nothing of the sort without the note', async () => {
    mountOpen(canaryAgent({ rc_media_canary: 'capture_wait' }))
    await flushPromises()
    const status = alerts().find((t) => t.startsWith('Applied'))
    expect(status).toBeDefined()
    expect(status).not.toContain('predates rc_media_canary')
  })

  // F2: the store is a compare-and-swap, and a lost race answers 409 with
  // nothing stored. The dialog stays open with the admin's draft, says so, and
  // reloads the device's row; a 403 reloads nothing.
  it('reloads the device after a 409 and keeps the draft', async () => {
    const lost = new ApiError(409, {
      error: 'conflict',
      message: "Another change to this device's configuration was stored while yours was on its way",
    })
    store.updateDesiredConfig.mockRejectedValueOnce(lost)
    mountOpen(canaryAgent({ rc_media_canary: 'capture_wait' }))
    await flushPromises()
    await typeInto('rc_media_canary', 'none')
    button('Request')!.click()
    await flushPromises()
    expect(alerts().some((t) => t.includes('was stored while yours was on its way'))).toBe(true)
    expect(store.fetchAgent).toHaveBeenCalledWith(TID, AGENT_ID)
    expect(field('rc_media_canary')?.value).toBe('none')
    expect(wrapper?.emitted('saved')).toBeUndefined()

    store.updateDesiredConfig.mockRejectedValueOnce(
      new ApiError(403, { error: 'forbidden', message: 'requires ADMINISTRATOR' }),
    )
    store.fetchAgent.mockClear()
    button('Request')!.click()
    await flushPromises()
    expect(store.fetchAgent).not.toHaveBeenCalled()
  })
})
