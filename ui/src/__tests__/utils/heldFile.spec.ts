// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
import { describe, expect, it } from 'vitest'
import { installChip } from '@/utils/deviceHealth'
import { waitingChip, waitingSentence, type HeldFile } from '@/utils/heldFile'
import { updateRefusal } from '@/utils/updateRefusal'
import { updateStallChip } from '@/utils/updateStall'
import { pushChip, pushFollowed, type SentPush } from '@/utils/updateWait'

const held: HeldFile = { version: '0.4.256', file: 'held' }
const NOW = 1_795_000_000_000
const sent: SentPush = { push_id: 'p1', waits: true, deadline_secs: 900, sent_at_ms: NOW }

describe('#5132 — an installed release whose file waits', () => {
  it('says nothing with no word', () => {
    for (const none of [undefined, null, {}, { file: 'held' }]) {
      expect(waitingChip(none)).toBeNull()
      expect(waitingSentence(none)).toBe('')
    }
  })

  it('says which release, why, and that a restart finishes it, in every state of the file', () => {
    expect(waitingChip(held)?.text).toBe('0.4.256 waits for a restart')
    expect(waitingSentence(held)).toContain('another program has the old roomlerd.exe open')
    expect(waitingSentence({ ...held, file: 'free' })).toContain("at the device's next update check")
    for (const file of ['held', 'free', 'unknown', 'a-later-word', undefined]) {
      const said = waitingSentence({ version: '0.4.256', file })
      expect(said).toContain('0.4.256 is installed on this device')
      expect(said).toContain('next restart of Windows (Restart, not Shut down)')
      // Not the held-back release's words, and never an advice to send it again.
      expect(said).not.toMatch(/--pin|leaves|push|again/i)
    }
  })

  it('answers a push in a word of its own, and once a row where the caps have it too', () => {
    const word = { push_id: 'p1', state: 'waits_for_restart', version: '0.4.256' }
    expect(pushFollowed(word, sent, NOW + 1000)).toBe(false)
    for (const waiting of [{ ...held, version: '0.4.255' }, null, undefined]) {
      const chip = pushChip(word, sent, NOW + 1000, null, waiting)
      expect(chip?.text).toBe('0.4.256 waits for a restart')
      expect(chip?.color).toBe('warning')
      expect(chip?.tooltip).not.toMatch(/push|again|held back/i)
    }
    // Another dashboard's push too, as a held-back one.
    expect(pushChip(word, null, NOW)?.text).toBe('0.4.256 waits for a restart')
    const bare = { push_id: 'p1', state: 'waits_for_restart' }
    expect(pushChip(bare, sent, NOW + 1000)?.text).toBe('the update waits for a restart')
    // `waitingChip` says it already for the release the caps name.
    for (const answer of [word, bare]) {
      expect(pushChip(answer, sent, NOW + 1000, null, held)).toBeNull()
    }
    // A push that nobody answered yet is not hidden by an answer to an earlier one.
    const earlier = { ...word, push_id: 'p0' }
    expect(pushChip(earlier, sent, NOW + 1000, null, held)?.text).toContain('sent')
  })

  it('never blocks the update menu', () => {
    const caps = { update_mode: 'self', held_file: held }
    expect(updateRefusal(caps)).toBeNull()
  })

  it('is one marker: the install verdict of the same release says no more', () => {
    const last = { status: 'SucceededUnverified', expected_version: 'agent-v0.4.256' }
    expect(installChip(last, NOW)?.text).toBe('update unverified')
    expect(installChip(last, NOW, null, held)).toBeNull()
    expect(installChip({ ...last, expected_version: '0.4.257' }, NOW, null, held)).not.toBeNull()
    const running = { status: 'InProgress', expected_version: '0.4.256' }
    expect(installChip(running, NOW, null, held)).not.toBeNull()
  })

  it('is no stall, until a release after it does not install either', () => {
    const day = 86_400_000
    const out = (n: number, daysAgo: number) => ({
      tag_name: `agent-v0.4.${n}`,
      published_at: new Date(NOW - daysAgo * day).toISOString(),
    })
    const chip = (releases: ReturnType<typeof out>[], waiting?: HeldFile) =>
      updateStallChip('0.4.255', true, 'windows', releases, NOW, null, waiting)
    expect(chip([out(256, 9)])).not.toBeNull()
    expect(chip([out(256, 9)], held)).toBeNull()
    expect(chip([out(256, 9), out(257, 3)], held)?.tooltip).toContain('0.4.257 came out 3 d ago')
  })
})
