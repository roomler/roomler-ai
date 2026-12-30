// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5405 — the invite page keeps its code for the sign-in that may follow, and
// forgets it once the invite is accepted. A code that stayed would bring every
// later sign-in in the same tab back to an invite that is over.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount } from '@vue/test-utils'
import { createVuetify } from 'vuetify'
import * as components from 'vuetify/components'
import * as directives from 'vuetify/directives'
import { createMemoryHistory, createRouter } from 'vue-router'
import { createPinia } from 'pinia'

vi.mock('@/api/client', () => ({
  api: { get: vi.fn(), post: vi.fn(), put: vi.fn(), delete: vi.fn() },
}))
vi.mock('@/stores/auth', () => ({ useAuthStore: () => ({ isAuthenticated: true }) }))

import InviteLandingView from '@/views/invite/InviteLandingView.vue'
import { api } from '@/api/client'

const vuetify = createVuetify({ components, directives })
const mockApi = vi.mocked(api)
const KEY = 'pending_invite_code'

async function open() {
  mockApi.get.mockResolvedValue({
    code: 'abc123',
    tenant_id: 't1',
    tenant_name: 'Org',
    tenant_slug: 'org',
    inviter_name: 'A',
    is_valid: true,
    status: 'active',
    already_member: false,
  })
  const router = createRouter({
    history: createMemoryHistory(),
    routes: [
      { path: '/invite/:code', name: 'invite', component: InviteLandingView },
      { path: '/tenant/:tenantId', component: { template: '<div />' } },
      { path: '/', component: { template: '<div />' } },
    ],
  })
  await router.push('/invite/abc123')
  await router.isReady()
  const w = mount(InviteLandingView, { global: { plugins: [vuetify, router, createPinia()] } })
  await flushPromises()
  const accept = w.findAll('button').find((b) => b.text().includes('Accept'))
  expect(accept, 'no accept button').toBeDefined()
  return { w, router, accept: accept! }
}

beforeEach(() => {
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  )
  mockApi.get.mockReset()
  mockApi.post.mockReset()
  sessionStorage.clear()
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('InviteLandingView — the pending invite code', () => {
  it('is kept for the sign-in, and forgotten once the invite is accepted', async () => {
    mockApi.post.mockResolvedValue({ tenant_id: 't1', tenant_name: 'Org', tenant_slug: 'org' })
    const { router, accept } = await open()
    expect(sessionStorage.getItem(KEY)).toBe('abc123')
    await accept.trigger('click')
    await vi.waitFor(() => expect(router.currentRoute.value.path).toBe('/tenant/t1'))
    expect(sessionStorage.getItem(KEY)).toBeNull()
  })

  it('stays when the server refuses, so the person can sign in as someone else', async () => {
    mockApi.post.mockRejectedValue(new Error('This invite is for a different email address'))
    const { router, accept } = await open()
    await accept.trigger('click')
    await flushPromises()
    expect(mockApi.post).toHaveBeenCalledTimes(1)
    expect(router.currentRoute.value.path).toBe('/invite/abc123')
    expect(sessionStorage.getItem(KEY)).toBe('abc123')
  })
})
