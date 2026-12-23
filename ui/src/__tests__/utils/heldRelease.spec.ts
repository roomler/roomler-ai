// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
import { describe, expect, it } from 'vitest'
import { installChip } from '@/utils/deviceHealth'
import { heldChip, heldSentence, heldShort, type HeldRelease } from '@/utils/heldRelease'
import { refusalShort, updateRefusal } from '@/utils/updateRefusal'
import { updateStallChip } from '@/utils/updateStall'
import { pushChip, pushFollowed, pushLine, type SentPush } from '@/utils/updateWait'

const failed: HeldRelease = { version: '0.4.256', cause: 'install_failed', tries: 2 }
const rolledBack: HeldRelease = { version: '0.4.256', cause: 'rolled_back', tries: 0 }
const NOW = 1_795_000_000_000

describe('#5125 — a release the device holds back', () => {
  it('says nothing with no word', () => {
    for (const none of [undefined, null, {}]) {
      expect(heldChip(none)).toBeNull()
      expect(heldSentence(none)).toBe('')
    }
  })

  it('says which release, why, and what happens next', () => {
    expect(heldChip(failed)?.text).toBe('0.4.256 held back')
    expect(heldSentence(failed)).toContain('its install failed there 2 times')
    // The crash word's own terms (`crashSentence`), so the two markers agree.
    expect(heldSentence(rolledBack)).toContain('0.4.256 alone: it crash-looped there and the device rolled itself back')
    expect(heldSentence({ version: '0.4.256', cause: 'a-newer-word' })).toContain('0.4.256')
    for (const held of [failed, rolledBack]) {
      expect(heldSentence(held)).toContain('next release installs by itself')
      expect(heldSentence(held)).toContain('--pin 0.4.256')
      expect(heldShort(held)).toContain('leaves 0.4.256 alone')
    }
  })

  it('never sends an admin to push the same update again', () => {
    const word = { push_id: 'p', state: 'held_back', version: '0.4.256' }
    const chip = pushChip(word, null, NOW, failed)
    expect(chip?.text).toBe('0.4.256 held back')
    const dropped = pushChip({ push_id: 'p', state: 'dropped' }, null, NOW, failed)
    for (const text of [heldSentence(failed), chip?.tooltip, dropped?.tooltip]) {
      expect(text).toBeTruthy()
      expect(text).not.toMatch(/push again|try again/i)
    }
    // A device that holds nothing back reads as before.
    expect(pushChip({ push_id: 'p', state: 'dropped' }, null, NOW)?.tooltip).toMatch(/push again/i)
  })

  it('ends the push it declined', () => {
    const sent: SentPush = { push_id: 'p', waits: true, deadline_secs: 900, sent_at_ms: NOW }
    expect(pushFollowed({ push_id: 'p', state: 'held_back' }, sent, NOW)).toBe(false)
  })

  it('is no refusal of every push: the device takes the next release', () => {
    const caps = { update_mode: 'self', held_release: failed }
    expect(updateRefusal(caps)).toBeNull()
    expect(refusalShort('held_back')).toContain('leaves the newest release alone')
    const refused = { agent_id: 'a', delivered: false, refused: 'x', refused_code: 'held_back' }
    expect(pushLine(refused)).toContain('leaves the newest release alone')
  })

  it('stands in for the failed install and the stalled update of that release', () => {
    const install = { status: 'InstallerFailed', expected_version: 'agent-v0.4.256' }
    expect(installChip(install, NOW, failed)).toBeNull()
    expect(installChip(install, NOW)?.text).toBe('update failed')
    const other = { ...install, expected_version: 'agent-v0.4.257' }
    expect(installChip(other, NOW, failed)?.text).toBe('update failed')

    const out = (n: number) => ({
      tag_name: `agent-v0.4.${n}`,
      published_at: new Date(NOW - 72 * 3_600_000).toISOString(),
    })
    const stall = (releases: ReturnType<typeof out>[], held?: HeldRelease) =>
      updateStallChip('0.4.255', true, 'windows', releases, NOW, held)
    expect(stall([out(256), out(255)])?.text).toBe('not updating')
    expect(stall([out(256), out(255)], failed)).toBeNull()
    // The one after it should have installed.
    expect(stall([out(257), out(256), out(255)], failed)?.text).toBe('not updating')
  })
})
