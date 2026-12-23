// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5070 — an audio file played into a call stops when the session that joined
// the call ends. It played on over the login page: the leave closed the call's
// media, and this file is an element of its own that no leave reached.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { effectScope } from 'vue'

vi.mock('@/stores/ws', () => ({ useWsStore: () => ({ send: () => {} }) }))

import { clearSignedIn } from '@/api/session'
import { useAudioPlayback } from '@/composables/useAudioPlayback'

/** The files that play now, by the page's own calls (jsdom plays nothing). */
const playing = new Set<HTMLMediaElement>()

beforeEach(() => {
  vi.spyOn(HTMLMediaElement.prototype, 'play').mockImplementation(async function (this: HTMLMediaElement) {
    playing.add(this)
  })
  vi.spyOn(HTMLMediaElement.prototype, 'pause').mockImplementation(function (this: HTMLMediaElement) {
    playing.delete(this)
  })
  vi.spyOn(HTMLMediaElement.prototype, 'load').mockImplementation(() => {})
  vi.spyOn(console, 'error').mockImplementation(() => {})
})

afterEach(() => {
  vi.restoreAllMocks()
  playing.clear()
})

const start = (id: string) => ({
  action: 'start' as const,
  file_url: `/files/${id}.mp3`,
  playback_id: id,
  room_id: 'A',
})

describe('#5070: an audio file in a call stops with the session', () => {
  it('stops, and shows nothing playing', () => {
    const playback = useAudioPlayback()
    playback.handlePlaybackMessage(start('one'))
    expect(playing.size).toBe(1)
    clearSignedIn()
    expect(playing.size).toBe(0)
    expect(playback.isPlaying.value).toBe(false)
    expect(playback.activePlayback.value).toBeNull()
  })

  it('stops once its page is gone too: the mini view plays it on', () => {
    const page = effectScope()
    page.run(() => useAudioPlayback().handlePlaybackMessage(start('one')))
    page.stop()
    expect(playing.size).toBe(1)
    clearSignedIn()
    expect(playing.size).toBe(0)
  })

  it('stops the file that took the place of another, whose late error says nothing about it', () => {
    const playback = useAudioPlayback()
    playback.handlePlaybackMessage(start('one'))
    const [first] = playing
    playback.handlePlaybackMessage(start('two'))
    // A browser answers the first file's emptied `src` with an `error`, later.
    first!.dispatchEvent(new Event('error'))
    expect(playing.size).toBe(1)
    clearSignedIn()
    expect(playing.size).toBe(0)
  })
})
