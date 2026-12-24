// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * #5125 — the release a device leaves alone, as its caps say it
 * (`capabilities.held_release`): its install failed there twice, or the device
 * went back from it. A device can leave several alone; it tells of the newest.
 *
 * Neither "up to date" nor a failure an admin has to act on. The next release
 * installs by itself, so nothing here ever says to send the same update again:
 * the device declines that. The way out named here is the one that works on every
 * such device, at the device: no push from this page names a version.
 *
 * No word (nothing held, or an older agent) shows nothing.
 */
import type { HealthChip } from '@/utils/deviceHealth'

/** `AgentCaps.held_release` (crates/remote_control/src/models.rs). */
export interface HeldRelease {
  /** The release, as a plain version (`0.4.256`). */
  version?: string
  /** `install_failed` · `rolled_back` · `put_back`, and only ever added to. */
  cause?: string
  /** Its failed installs that counted. */
  tries?: number
  since_unix?: number
}

/** Why, as the rest of a sentence about the device. */
function why(held: HeldRelease): string {
  switch (held.cause) {
    case 'rolled_back':
      return 'it crash-looped there and the device rolled itself back'
    case 'install_failed':
      return held.tries ? `its install failed there ${held.tries} times` : 'its install failed there'
    case 'put_back':
      return 'an older release was put back there after it'
    default:
      return 'it had trouble with it'
  }
}

/** What the word means, or '' with none. */
export function heldSentence(held: HeldRelease | null | undefined): string {
  if (!held?.version) return ''
  return (
    `This device leaves ${held.version} alone: ${why(held)}. The next release installs by itself. ` +
    `To have it try ${held.version} all the same, run "roomlerd self-update --retry-held" on the device.`
  )
}

/** The row's marker, or `null` with nothing held. */
export function heldChip(held: HeldRelease | null | undefined): HealthChip | null {
  if (!held?.version) return null
  return { text: `${held.version} held back`, color: 'warning', tooltip: heldSentence(held) }
}

/** The device's line in the "Update all" dialog, after its name. */
export function heldShort(held: HeldRelease): string {
  return `leaves ${held.version} alone: ${why(held)}`
}

/** Whether `version` (a tag or a plain version) is the release `held` is about. */
export function isHeld(
  held: { version?: string } | null | undefined,
  version: string | undefined,
): boolean {
  const plain = (version ?? '').trim().replace(/^agent-v/, '').replace(/^v(?=\d)/, '')
  return !!held?.version && plain === held.version
}
