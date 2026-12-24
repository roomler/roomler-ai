// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * #5132 — a release that is installed on a device while the device still runs the one
 * before it, as its caps say it (`capabilities.held_file`): on Windows another program
 * had `roomlerd.exe` open while it was updated.
 *
 * Not a release held back (`utils/heldRelease.ts`): nothing failed, and nothing is
 * declined. A restart of Windows puts the new file in, and so does the device once the
 * program lets go. Until then the same update sent again changes nothing, so nothing
 * here says to send it.
 *
 * No word (nothing waits, or an older agent) shows nothing.
 */
import type { HealthChip } from '@/utils/deviceHealth'

/** `AgentCaps.held_file` (crates/remote_control/src/models.rs). */
export interface HeldFile {
  /** The installed release, as a plain version (`0.4.256`). */
  version?: string
  /** `held` · `free` · `unknown`, and only ever added to. */
  file?: string
}

/** What the waiting release's words read of the device's caps. */
export interface WaitingCaps {
  held_file?: HeldFile
  update_mode?: string
}

/** Why it waits and what puts it in, or '' with nothing waiting. An update check puts
 *  it in only on a device that says it updates itself. */
export function waitingSentence(caps: WaitingCaps | null | undefined): string {
  const waiting = caps?.held_file
  if (!waiting?.version) return ''
  const restart = 'at the next restart of Windows (Restart, not Shut down)'
  const checks = caps?.update_mode === 'self'
  let why = 'its roomlerd.exe was in use when the update ran'
  let when = restart
  if (waiting.file === 'held') {
    why = 'another program has the old roomlerd.exe open'
    if (checks) when = `${restart}, or at a later update check, once that program lets go`
  } else if (waiting.file === 'free') {
    why = 'another program had the old roomlerd.exe open when the update ran'
    if (checks) when = `at an update check within a day, or ${restart}`
  }
  return (
    `${waiting.version} is installed on this device, which still runs the version before it: ` +
    `${why}. The new one goes in ${when}.`
  )
}

/** The row's marker, or `null` with nothing waiting. */
export function waitingChip(caps: WaitingCaps | null | undefined): HealthChip | null {
  const waiting = caps?.held_file
  if (!waiting?.version) return null
  return {
    text: `${waiting.version} waits for a restart`,
    color: 'warning',
    tooltip: waitingSentence(caps),
  }
}
