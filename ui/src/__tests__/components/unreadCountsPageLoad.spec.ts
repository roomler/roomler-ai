// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5269 — a page load asked for the unread count of every room, one request
// each, and did it twice: once from the watcher on the current organisation,
// which the organisation list's landing changes from none to one, and once
// from the shell's own mount. With 80 rooms that was 160 requests at once, the
// server's limit for one address refused most of them, and the join of a
// meeting right after got the 429.
//
// These mount the REAL shell over the real stores and the real API client, and
// count what reaches `fetch`.
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, shallowMount, type VueWrapper } from '@vue/test-utils'
import { createPinia, setActivePinia } from 'pinia'
import { createVuetify } from 'vuetify'
import * as components from 'vuetify/components'
import * as directives from 'vuetify/directives'
import { createMemoryHistory, createRouter } from 'vue-router'

import i18n from '@/plugins/i18n'
import AppLayout from '@/components/layout/AppLayout.vue'
import { useRoomStore } from '@/stores/rooms'
import { useTenantStore } from '@/stores/tenant'

const ORG_A = 'org-a'
const ORG_B = 'org-b'
const ROOMS = 80

const roomsOf = (org: string) =>
  Array.from({ length: ROOMS }, (_, i) => ({ id: `${org}-r${i}`, name: `Room ${i}`, path: `r${i}` }))

/** The organisations the server lists for the person. */
let orgs: string[] = []
/** Every request the page made, in order: `GET /api/…`. */
let asked: string[] = []

function answer(method: string, path: string): unknown {
  if (path === '/api/tenant' && method === 'POST') return { id: ORG_A, name: ORG_A, slug: ORG_A }
  if (path === '/api/tenant') return orgs.map((id) => ({ id, name: id, slug: id }))
  const inOrg = /^\/api\/tenant\/([^/]+)(\/.*)$/.exec(path)
  if (inOrg) {
    const [, org, rest] = inOrg
    if (rest === '/room') return roomsOf(org!)
    if (rest === '/room/unread-counts') return { counts: { [`${org}-r3`]: 2 } }
    if (rest!.endsWith('/message/unread-count')) return { count: 1 }
    if (rest === '/member/me') return { permissions: 0, is_owner: false }
    return { items: [], total: 0 }
  }
  if (path === '/api/notification/unread-count') return { count: 0 }
  if (path === '/api/user/unread-summary') return { tenants: [] }
  return {}
}

/** The requests for unread counts of rooms, whatever route they use. */
const forCounts = () =>
  asked.filter((r) => /^GET \/api\/tenant\/[^/]+\/room\/.*unread-counts?$/.test(r))
/** The requests for an organisation's room list. */
const forRooms = () => asked.filter((r) => /^GET \/api\/tenant\/[^/]+\/room$/.test(r))

let shell: VueWrapper | null = null

async function openPage(path: string): Promise<void> {
  const page = { template: '<div />' }
  const router = createRouter({
    history: createMemoryHistory(),
    routes: [
      { path: '/', name: 'dashboard', component: page },
      { path: '/tenant/:tenantId', name: 'tenant-dashboard', component: page },
      { path: '/:rest(.*)*', name: 'other', component: page },
    ],
  })
  await router.push(path)
  await router.isReady()
  shell = shallowMount(AppLayout, {
    global: { plugins: [router, createVuetify({ components, directives }), i18n] },
  })
  await settle()
}

/** Let every answer land, and what it sets off. */
async function settle(): Promise<void> {
  for (let i = 0; i < 5; i++) await flushPromises()
}

beforeAll(() => {
  const g = globalThis as unknown as Record<string, unknown>
  g.ResizeObserver ??= class {
    observe() {}
    unobserve() {}
    disconnect() {}
  }
})

beforeEach(() => {
  setActivePinia(createPinia())
  localStorage.clear()
  orgs = [ORG_A, ORG_B]
  asked = []
  vi.stubGlobal(
    'fetch',
    vi.fn(async (url: string, init?: RequestInit) => {
      const method = init?.method ?? 'GET'
      asked.push(`${method} ${url}`)
      return new Response(JSON.stringify(answer(method, url.split('?')[0]!)), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    }),
  )
})

afterEach(() => {
  shell?.unmount()
  shell = null
  vi.unstubAllGlobals()
})

describe('the unread counts of a page load (#5269)', () => {
  it('a page load over 80 rooms asks for the counts with one request', async () => {
    await openPage('/')
    expect(useRoomStore().rooms).toHaveLength(ROOMS)
    expect(forCounts()).toEqual([`GET /api/tenant/${ORG_A}/room/unread-counts`])
    expect(forRooms()).toHaveLength(1)
    expect(useRoomStore().unreadCounts[`${ORG_A}-r3`]).toBe(2)
    expect(useRoomStore().totalUnread).toBe(2)
  })

  it("a deep link into another organisation than the browser's last asks once, for the one the URL names", async () => {
    localStorage.setItem('roomler-current-tenant', ORG_A)
    await openPage(`/tenant/${ORG_B}`)
    expect(forCounts()).toEqual([`GET /api/tenant/${ORG_B}/room/unread-counts`])
    expect(useRoomStore().totalUnread).toBe(2)
  })

  it('a shell mounted over an organisation that is already current asks once', async () => {
    useTenantStore().setCurrent({ id: ORG_A, name: ORG_A, slug: ORG_A })
    await openPage('/')
    expect(forCounts()).toEqual([`GET /api/tenant/${ORG_A}/room/unread-counts`])
  })

  it('a change of organisation asks once more, for the new one', async () => {
    await openPage('/')
    asked = []
    useTenantStore().setCurrent({ id: ORG_B, name: ORG_B, slug: ORG_B })
    await settle()
    expect(forCounts()).toEqual([`GET /api/tenant/${ORG_B}/room/unread-counts`])
    // The badge counts the new organisation's rooms, not both.
    expect(useRoomStore().totalUnread).toBe(2)
  })

  it("a person's first organisation, made after the load, loads its rooms and counts", async () => {
    orgs = []
    await openPage('/')
    expect(forCounts()).toEqual([])
    await useTenantStore().createTenant(ORG_A, ORG_A)
    await settle()
    expect(forCounts()).toEqual([`GET /api/tenant/${ORG_A}/room/unread-counts`])
    expect(useRoomStore().rooms).toHaveLength(ROOMS)
  })

  it('a reconnect asks again, once', async () => {
    await openPage('/')
    asked = []
    window.dispatchEvent(new CustomEvent('ws:reconnected'))
    await settle()
    expect(forCounts()).toEqual([`GET /api/tenant/${ORG_A}/room/unread-counts`])
    expect(forRooms()).toHaveLength(1)
  })
})
