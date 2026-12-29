// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5442 — an invite that can let nobody in any more offers to ask for a new
// one. The page decides by the server's `ask_again` and never by the sentence
// of a refusal; a server that sends no such word gets the page it always had.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount } from '@vue/test-utils'
import { createVuetify } from 'vuetify'
import * as components from 'vuetify/components'
import * as directives from 'vuetify/directives'
import { createMemoryHistory, createRouter } from 'vue-router'
import { createPinia } from 'pinia'

const auth = vi.hoisted(() => ({ isAuthenticated: true }))
vi.mock('@/api/client', () => ({
  api: { get: vi.fn(), post: vi.fn(), put: vi.fn(), delete: vi.fn() },
}))
vi.mock('@/stores/auth', () => ({ useAuthStore: () => auth }))

import InviteLandingView from '@/views/invite/InviteLandingView.vue'
import { api } from '@/api/client'
import { useInviteStore } from '@/stores/invite'

const vuetify = createVuetify({ components, directives })
const mockApi = vi.mocked(api)
const ROLE_GONE =
  'The role this invitation gives no longer exists in the organization: ask for a new invitation'
const SENT = 'Your request was sent'
const WHO_SEES_IT =
  'The sender, or an administrator of the organization, gets your name and email address.'

const works = {
  code: 'abc123',
  tenant_id: 't1',
  tenant_name: 'The Org',
  tenant_slug: 'the-org',
  inviter_name: 'A',
  is_valid: true,
  status: 'active',
  already_member: false,
  asked: false,
}
const roleGone = { ...works, ask_again: 'role' }
/** Nothing writes `expired`: an invite past its day still reads `active`. */
const expired = { ...works, is_valid: false, ask_again: 'expired' }

async function open(info: object) {
  // A copy: a sent request writes `asked` into what the store holds.
  mockApi.get.mockResolvedValue({ ...info })
  const router = createRouter({
    history: createMemoryHistory(),
    routes: [
      { path: '/invite/:code', name: 'invite', component: InviteLandingView },
      { path: '/tenant/:tenantId', component: { template: '<div />' } },
      { path: '/login', component: { template: '<div />' } },
      { path: '/register', component: { template: '<div />' } },
    ],
  })
  await router.push('/invite/abc123')
  await router.isReady()
  const w = mount(InviteLandingView, { global: { plugins: [vuetify, router, createPinia()] } })
  await flushPromises()
  const find = (text: string) => w.findAll('button, a').find((b) => b.text().includes(text))
  const ask = () => find('Ask for a new invitation')
  const accept = () => find('Accept')
  const text = () => w.text().replace(/\s+/g, ' ')
  return { w, find, ask, accept, text }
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
  auth.isAuthenticated = true
})

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('InviteLandingView — asking for a new invitation', () => {
  it.each([
    ['an expired invite', expired, 'no longer valid (expired)'],
    ['a revoked invite', { ...expired, status: 'revoked', ask_again: 'revoked' }, 'no longer valid (revoked)'],
    ['a used-up invite', { ...expired, status: 'exhausted', ask_again: 'exhausted' }, 'no longer valid (exhausted)'],
    ['an invite whose role is gone', roleGone, 'This invite can no longer be accepted.'],
  ])('%s: says who gets what, asks once, and says it was sent', async (_name, info, why) => {
    mockApi.post.mockResolvedValue({ asked: true })
    const { ask, accept, text } = await open(info)
    expect(text()).toContain(why)
    expect(text()).toContain(WHO_SEES_IT)
    expect(accept()).toBeUndefined()

    await ask()!.trigger('click')
    await flushPromises()
    expect(mockApi.post.mock.calls).toEqual([['/invite/abc123/ask']])
    expect(text()).toContain(SENT)
    expect(ask()).toBeUndefined()
  })

  it('still says it was sent after a reload', async () => {
    const { ask, text } = await open({ ...expired, asked: true })
    expect(text()).toContain(SENT)
    expect(ask()).toBeUndefined()
  })

  it('a refused accept brings the button without a reload, and the card never goes away', async () => {
    const { w, ask, accept, text } = await open(works)
    expect(ask()).toBeUndefined()

    let refuse!: (e: unknown) => void
    let answer!: (v: unknown) => void
    mockApi.post.mockReturnValueOnce(new Promise((_, rej) => (refuse = rej)) as never)
    mockApi.get.mockReturnValueOnce(new Promise((r) => (answer = r)) as never)
    await accept()!.trigger('click')
    expect(text(), 'while the accept is on its way').toContain('The Org')
    refuse(new Error(ROLE_GONE))
    await flushPromises()
    expect(text(), 'while the invite is read again').toContain('The Org')
    expect(text()).not.toContain('Loading invite')

    answer({ ...roleGone })
    await flushPromises()
    expect(ask()).toBeDefined()
    expect(accept()).toBeUndefined()
    expect(text()).toContain(ROLE_GONE)
    expect(w.text()).not.toContain('Invite not found')
  })

  it('a refused accept that a new invitation would not help keeps the page as it was', async () => {
    mockApi.post.mockRejectedValueOnce(new Error('ask for a new invitation, says a sentence'))
    const { ask, accept } = await open(works)
    await accept()!.trigger('click')
    await flushPromises()
    expect(ask(), 'the page read a sentence').toBeUndefined()
    expect(accept()).toBeDefined()
  })

  it('a failed second read after a refused accept leaves the refusal on the page', async () => {
    const { accept, text } = await open(works)
    mockApi.post.mockRejectedValueOnce(new Error(ROLE_GONE))
    mockApi.get.mockRejectedValueOnce(new Error('offline'))
    await accept()!.trigger('click')
    await flushPromises()
    expect(text()).toContain(ROLE_GONE)
    expect(text()).toContain('The Org')
    expect(text()).not.toContain('Invite not found')
  })

  it("a refused request stays on the page with the server's reason", async () => {
    mockApi.post.mockRejectedValueOnce(new Error('Too many people asked'))
    const { ask, text } = await open(expired)
    await ask()!.trigger('click')
    await flushPromises()
    expect(text()).toContain('Too many people asked')
    expect(text()).toContain('The Org')
    expect(text()).not.toContain(SENT)
    expect(ask()).toBeDefined()
    expect(useInviteStore().error).toBeNull()
  })

  it('a request refused because the invite works again offers to accept it', async () => {
    mockApi.post.mockRejectedValueOnce(new Error('This invitation still works: accept it'))
    const { ask, accept } = await open(roleGone)
    mockApi.get.mockResolvedValueOnce(works)
    await ask()!.trigger('click')
    await flushPromises()
    expect(accept()).toBeDefined()
    expect(ask()).toBeUndefined()
  })

  it('an accept ends what an earlier request was told', async () => {
    mockApi.post.mockRejectedValueOnce(new Error('This invitation still works: accept it'))
    const { ask, accept, text } = await open(roleGone)
    mockApi.get.mockResolvedValueOnce(works)
    await ask()!.trigger('click')
    await flushPromises()

    mockApi.post.mockRejectedValueOnce(new Error('The role is gone'))
    mockApi.get.mockResolvedValueOnce(roleGone)
    await accept()!.trigger('click')
    await flushPromises()
    expect(text()).toContain('The role is gone')
    expect(ask()).toBeDefined()
    expect(text()).not.toContain('This invitation still works')
  })

  it('signed out, an invite that is no longer valid offers to sign in and come back', async () => {
    auth.isAuthenticated = false
    const { ask, find } = await open({ ...works, is_valid: false, status: 'revoked', already_member: undefined, asked: undefined })
    expect(ask()).toBeUndefined()
    const signIn = find('Sign in to ask for a new invitation')
    expect(signIn!.attributes('href')).toBe('/login?invite=abc123')
    expect(sessionStorage.getItem('pending_invite_code')).toBe('abc123')
  })

  it('a session that ran out can still ask: the server answers as signed out', async () => {
    mockApi.post.mockResolvedValue({ asked: true })
    const { ask, text } = await open({ ...works, is_valid: false, already_member: undefined, asked: undefined })
    expect(text()).toContain('This invite is no longer valid.')
    expect(text()).toContain(WHO_SEES_IT)
    await ask()!.trigger('click')
    await flushPromises()
    expect(mockApi.post.mock.calls).toEqual([['/invite/abc123/ask']])
    expect(text()).toContain(SENT)
    expect(ask()).toBeUndefined()
  })

  it('a renewed session that may not ask is told why, and not left with a page gone quiet', async () => {
    const lapsed = { ...works, is_valid: false, already_member: undefined, asked: undefined }
    const { ask, text } = await open(lapsed)
    mockApi.post.mockRejectedValueOnce(new Error('This invite is for a different email address'))
    mockApi.get.mockResolvedValue({ ...lapsed, already_member: false, asked: false })
    await ask()!.trigger('click')
    await flushPromises()
    expect(text()).toContain('This invite is no longer valid.')
    expect(text()).toContain('This invite is for a different email address')
    expect(ask()).toBeUndefined()
  })

  it('signed out, an invite past its day does not call itself active', async () => {
    auth.isAuthenticated = false
    const { find, text } = await open({ ...works, is_valid: false, already_member: undefined, asked: undefined })
    expect(text()).toContain('This invite is no longer valid.')
    expect(text()).not.toContain('active')
    expect(find('Sign in to ask for a new invitation')).toBeDefined()
  })

  it('signed out, an invite that still stands offers what it always did', async () => {
    auth.isAuthenticated = false
    const { ask, find } = await open({ ...works, already_member: undefined, asked: undefined })
    expect(ask()).toBeUndefined()
    expect(find('Sign in to ask')).toBeUndefined()
    expect(find('Register to Join')).toBeDefined()
    expect(find('Login to Join')).toBeDefined()
  })

  it('an older server, which sends no such word, gets the page as it was', async () => {
    const old = { ...works, asked: undefined }
    const usable = await open(old)
    expect(usable.accept()).toBeDefined()
    expect(usable.ask()).toBeUndefined()
    const over = await open({ ...old, is_valid: false, status: 'revoked' })
    expect(over.text()).toContain('no longer valid (revoked)')
    expect(over.ask()).toBeUndefined()
    expect(over.find('Sign in to ask')).toBeUndefined()
  })

  it('a member is never asked to ask', async () => {
    const { ask } = await open({ ...expired, already_member: true })
    expect(ask()).toBeUndefined()
  })
})

describe('invite store — reading an invite again', () => {
  it('drops an answer for an invite the page has left', async () => {
    await open(works)
    const store = useInviteStore()
    let answerOld!: (v: unknown) => void
    mockApi.get.mockReturnValueOnce(new Promise((r) => (answerOld = r)) as never)
    const old = store.refreshInviteInfo('abc123')
    mockApi.get.mockResolvedValueOnce({ ...works, code: 'other' })
    await store.fetchInviteInfo('other')
    answerOld(roleGone)
    await old
    expect(store.inviteInfo!.code).toBe('other')
  })
})
