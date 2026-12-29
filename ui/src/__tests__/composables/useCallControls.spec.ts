// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-116 P2 — the in-call actions offered OUTSIDE the call page, shared by
// the desktop drawer's MiniConference and the phone's app-bar menu: back to
// the call, and hang up (the media teardown, then the server's leave).
import { beforeEach, describe, expect, it, vi } from 'vitest'

const hoisted = vi.hoisted(() => ({
  push: vi.fn(),
  leaveCall: vi.fn(async (..._of: unknown[]) => {}),
  leaveRoom: vi.fn(),
  conference: { tenantId: 't1' as string | null, roomId: 'r1' as string | null },
}))

vi.mock('vue-router', () => ({ useRouter: () => ({ push: hoisted.push }) }))
vi.mock('@/stores/rooms', () => ({ useRoomStore: () => ({ leaveCall: hoisted.leaveCall }) }))
vi.mock('@/stores/conference', () => ({
  useConferenceStore: () => ({
    get tenantId() {
      return hoisted.conference.tenantId
    },
    get roomId() {
      return hoisted.conference.roomId
    },
    leaveRoom: hoisted.leaveRoom,
  }),
}))

import { useCallControls } from '@/composables/useCallControls'

describe('useCallControls', () => {
  beforeEach(() => {
    vi.clearAllMocks()
    hoisted.conference.tenantId = 't1'
    hoisted.conference.roomId = 'r1'
  })

  it('returns to the call page of the call in progress', () => {
    useCallControls().returnToCall()
    expect(hoisted.push).toHaveBeenCalledWith({ name: 'room-call', params: { tenantId: 't1', roomId: 'r1' } })
  })

  // #5410 — a page still in the call joins it again by itself when its media
  // fails, so a hang-up may not wait for the server.
  for (const [what, answer] of [
    ['answers', async () => {}],
    ['refuses', () => Promise.reject(new Error('API error 502'))],
    ['never answers', () => new Promise<void>(() => {})],
  ] as const) {
    it(`hangs up: the media is down before the server is asked, which then ${what}`, async () => {
      vi.spyOn(console, 'warn').mockImplementation(() => {})
      const order: string[] = []
      hoisted.leaveCall.mockImplementationOnce((...of: unknown[]) => {
        order.push(`leaveCall ${of.join(' ')}`)
        return answer()
      })
      hoisted.leaveRoom.mockImplementationOnce(() => {
        order.push('leaveRoom')
        // As the store does: the call it was is gone.
        hoisted.conference.tenantId = hoisted.conference.roomId = null
      })
      const done = useCallControls().hangUp()
      if (what !== 'never answers') await done
      expect(order).toEqual(['leaveRoom', 'leaveCall t1 r1'])
    })
  }

  it('without a call, goes nowhere and still releases any media', async () => {
    hoisted.conference.tenantId = null
    hoisted.conference.roomId = null
    const c = useCallControls()
    c.returnToCall()
    await c.hangUp()
    expect(hoisted.push).not.toHaveBeenCalled()
    expect(hoisted.leaveCall).not.toHaveBeenCalled()
    expect(hoisted.leaveRoom).toHaveBeenCalledOnce()
  })
})
