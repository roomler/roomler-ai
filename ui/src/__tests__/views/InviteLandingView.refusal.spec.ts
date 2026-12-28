// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5407 — a refused accept is not a missing invite. The page keeps the
// invite and shows the server's reason; "Invite not found" is for an invite
// that could not be loaded.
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
import { useInviteStore } from '@/stores/invite'

const vuetify = createVuetify({ components, directives })
const mockApi = vi.mocked(api)
const REASON = 'This invite is for a different email address'

async function open() {
  const router = createRouter({
    history: createMemoryHistory(),
    routes: [
      { path: '/invite/:code', name: 'invite', component: InviteLandingView },
      { path: '/tenant/:tenantId', component: { template: '<div />' } },
      { path: '/login', component: { template: '<div />' } },
    ],
  })
  await router.push('/invite/abc123')
  await router.isReady()
  const w = mount(InviteLandingView, { global: { plugins: [vuetify, router, createPinia()] } })
  await flushPromises()
  const accept = () => w.findAll('button').find((b) => b.text().includes('Accept'))
  return { w, router, accept }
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
  mockApi.get.mockResolvedValue({
    code: 'abc123',
    tenant_id: 't1',
    tenant_name: 'The Org',
    tenant_slug: 'the-org',
    inviter_name: 'A',
    is_valid: true,
    status: 'active',
    already_member: false,
  })
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('InviteLandingView — a refused accept', () => {
  it("keeps the invite and shows the server's reason, and a second try can succeed", async () => {
    mockApi.post.mockRejectedValueOnce(new Error(REASON))
    const { w, router, accept } = await open()
    await accept()!.trigger('click')
    await flushPromises()
    expect(w.text()).toContain(REASON)
    expect(w.text()).toContain('The Org')
    expect(w.text()).not.toContain('Invite not found')

    mockApi.post.mockResolvedValueOnce({ tenant_id: 't1', tenant_name: 'The Org', tenant_slug: 'the-org' })
    await accept()!.trigger('click')
    await vi.waitFor(() => expect(router.currentRoute.value.path).toBe('/tenant/t1'))
    expect(w.text()).not.toContain(REASON)
  })

  it('still says "Invite not found" for an invite that could not be loaded', async () => {
    const { w, accept } = await open()
    const store = useInviteStore()
    mockApi.get.mockRejectedValueOnce(new Error('not found'))
    await expect(store.fetchInviteInfo('abc123')).rejects.toThrow('not found')
    await flushPromises()
    expect(w.text()).toContain('Invite not found')
    expect(accept()).toBeUndefined()
  })
})
