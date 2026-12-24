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
const putBack: HeldRelease = { version: '0.4.256', cause: 'put_back', tries: 0 }
const NOW = 1_795_000_000_000

/** The caps of a device that updates itself, with this release held back. */
const caps = (held_release: HeldRelease, update_mode = 'self') => ({ update_mode, held_release })

describe('#5125 — a release the device holds back', () => {
  it('says nothing with no word', () => {
    for (const none of [undefined, null, {}, caps({})]) {
      expect(heldChip(none)).toBeNull()
      expect(heldSentence(none)).toBe('')
    }
  })

  it('says which release, why, and what happens next', () => {
    expect(heldChip(caps(failed))?.text).toBe('0.4.256 held back')
    expect(heldSentence(caps(failed))).toContain('its install failed there 2 times')
    // The crash word's own terms (`crashSentence`), so the two markers agree.
    expect(heldSentence(caps(rolledBack))).toContain('0.4.256 alone: it crash-looped there and the device rolled itself back')
    // An older release was put back, by whom the device does not know: no crash loop.
    expect(heldSentence(caps(putBack))).toContain('0.4.256 alone: an older release was put back there after it.')
    expect(heldSentence(caps({ version: '0.4.256', cause: 'a-newer-word' }))).toContain('0.4.256')
    for (const held of [failed, rolledBack, putBack]) {
      expect(heldSentence(caps(held))).toContain('next release installs by itself')
      // The way out that works on every such device. The CLI's push is refused for a Mac,
      // for a Linux device whose root helper installs, and where the server has it off.
      expect(heldSentence(caps(held))).toContain('run "roomlerd self-update --retry-held" on the device')
      expect(heldSentence(caps(held))).not.toContain('--pin')
      expect(heldShort(held)).toContain('leaves 0.4.256 alone')
    }
  })

  it('promises the next release only where the device updates itself', () => {
    // Switched off there, driven by another organization's settings, or not said.
    for (const device of [caps(failed, 'off'), caps(failed, 'primary_org'), { held_release: failed }]) {
      const dropped = pushChip({ push_id: 'p', state: 'dropped' }, null, NOW, device)
      const older = pushChip({ push_id: 'p', state: 'held_back', version: '0.4.255' }, null, NOW, device)
      for (const text of [heldSentence(device), heldChip(device)?.tooltip, dropped?.tooltip, older?.tooltip]) {
        expect(text).toContain('alone')
        expect(text).not.toContain('installs by itself')
      }
      expect(heldSentence(device)).toContain('0.4.256 alone: its install failed there 2 times. To have it try')
      expect(heldChip(device)?.text).toBe('0.4.256 held back')
    }
  })

  it('never sends an admin to push the same update again', () => {
    const word = { push_id: 'p', state: 'held_back', version: '0.4.256' }
    // From a device whose caps do not say it: the word names the release itself.
    const chip = pushChip(word, null, NOW)
    expect(chip?.text).toBe('0.4.256 held back')
    const dropped = pushChip({ push_id: 'p', state: 'dropped' }, null, NOW, caps(failed))
    for (const text of [heldSentence(caps(failed)), chip?.tooltip, dropped?.tooltip]) {
      expect(text).toBeTruthy()
      expect(text).not.toMatch(/push again|try again/i)
    }
    // A device that holds nothing back reads as before.
    expect(pushChip({ push_id: 'p', state: 'dropped' }, null, NOW)?.tooltip).toMatch(/push again/i)
  })

  it('leaves a declined push to its own marker, and no other push', () => {
    const word = { push_id: 'p', state: 'held_back', version: '0.4.256' }
    const push = (push_id: string): SentPush => ({ push_id, waits: true, deadline_secs: 900, sent_at_ms: NOW })
    expect(pushChip(word, push('p'), NOW, caps(failed))).toBeNull()
    expect(pushChip(word, null, NOW, caps(failed))).toBeNull()
    // The word stays for an hour. A push sent in that hour is not answered by it.
    expect(pushChip(word, push('q'), NOW, caps(failed))?.text).toBe('update sent, no answer yet')
    // The marker names the newest release that is left alone; a push can meet an older one.
    expect(pushChip({ ...word, version: '0.4.255' }, null, NOW, caps(failed))?.text).toBe('0.4.255 held back')
  })

  it('ends the push it declined', () => {
    const sent: SentPush = { push_id: 'p', waits: true, deadline_secs: 900, sent_at_ms: NOW }
    expect(pushFollowed({ push_id: 'p', state: 'held_back' }, sent, NOW)).toBe(false)
  })

  it('is no refusal of every push: the device takes the next release', () => {
    expect(updateRefusal(caps(failed))).toBeNull()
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
