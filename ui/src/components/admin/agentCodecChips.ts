// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
import type { Agent } from '@/stores/agents'
import { cellsFromCaps, type CellCodec } from '@/composables/videoCells'

export interface CodecChip {
  label: string
  color: string
  tooltip: string
}

/**
 * Render the agent's codec capabilities as a list of chips (e.g.
 * "H.264 HW", "H.265 HW 4:4:4", "VP9 SW"). Pure function — exported as a
 * standalone module so vitest can cover it without mounting Vue.
 */
export function codecChips(a: Agent): CodecChip[] {
  const caps = a.capabilities
  if (!caps) return []
  // FR-77 — read through the ONE derivation the picker uses, so the chips and
  // the picker cannot disagree: a codec is HW when any of its cells is a
  // verified hardware backend, and a 4:4:4 cell is shown, since that is what
  // the operator hunting for crisp text needs to know. FR-135 R13 — an agent
  // without `video_cells` too, through the same intake (`legacyCells`): the
  // name test the chips ran on `hw_encoders` read every FFmpeg hardware
  // encoder as software, and chipped a codec the agent only negotiates.
  const cells = cellsFromCaps(caps)
  const order: CellCodec[] = ['h264', 'hevc', 'av1', 'vp9']
  return order
    .filter((codec) => cells.some((c) => c.codec === codec))
    .map((codec) => {
      const mine = cells.filter((c) => c.codec === codec)
      const isHw = mine.some((c) => c.hw)
      const has444 = mine.some((c) => c.chroma.includes('yuv444'))
      const display = codec === 'hevc' ? 'H.265' : codec === 'h264' ? 'H.264' : codec.toUpperCase()
      const backends = [...new Set(mine.map((c) => c.backend).filter(Boolean))].join(', ')
      return {
        label: `${display} ${isHw ? 'HW' : 'SW'}${has444 ? ' 4:4:4' : ''}`,
        color: isHw ? 'primary' : 'default',
        tooltip: `${isHw ? 'Hardware-accelerated' : 'Software'} ${display} encoder${backends ? ` (${backends})` : ''}${has444 ? ' — can emit 4:4:4 (full colour resolution)' : ''}`,
      }
    })
}

export interface PermissionWarning {
  label: string
  tooltip: string
}

/**
 * Host permissions the agent is MISSING, as operator-facing warnings.
 *
 * macOS gates screen capture and input injection, and it never errors when a
 * grant is absent: capture returns wallpaper-only frames and injected events
 * are silently dropped. Without this the product's only symptom is a black
 * screen or a dead mouse with a clean log — so the device list says it.
 *
 * ⚠️ `undefined` and `[]` mean OPPOSITE things and must not be collapsed:
 * `undefined` is a pre-rc.454 agent that cannot report (no information — warn
 * about nothing), `[]` is an agent reporting it holds NEITHER permission (warn
 * about both). A falsy check would silence exactly the case that matters.
 */
export function permissionWarnings(a: Agent): PermissionWarning[] {
  const perms = a.capabilities?.permissions
  if (perms === undefined) return []
  // Not a capture target at all — macOS's root LaunchDaemon, which has no GUI
  // session. It is missing nothing; there is no toggle that would change this,
  // and saying "No screen access" about a mesh-only node is a wild goose chase.
  if (perms.includes('no-gui-session')) return []
  const out: PermissionWarning[] = []
  if (!perms.includes('screen-capture')) {
    out.push({
      label: 'No screen access',
      tooltip:
        'The OS has not granted this device screen-capture permission, so the remote screen will be blank. On macOS: System Settings → Privacy & Security → Screen Recording.',
    })
  }
  if (!perms.includes('input')) {
    out.push({
      label: 'No input access',
      tooltip:
        'The OS has not granted this device input-injection permission, so remote keyboard and mouse will do nothing. On macOS: System Settings → Privacy & Security → Accessibility.',
    })
  }
  return out
}

export interface ScreenWorkerChip {
  label: string
  /** `warning` where a person has to act on the Mac, else `default`. */
  color: 'warning' | 'default'
  tooltip: string
}

/** vue-i18n's `t`, as far as this module needs it. */
export type Translate = (key: string, named: Record<string, unknown>) => string

/** The reasons this page has words for (`GuiWorkerBrief::REASONS`), in
 *  `locales/en.json` under `devices.screenWorker`. */
const SCREEN_WORKER_REASONS = [
  'no-console-user',
  'launchd-owns',
  'starting',
  'gave-up',
  'supervisor-off',
]

/**
 * FR-157 P3 — a connected Mac whose screen worker is not attached, with the
 * reason its daemon gives, or `null`.
 *
 * Silent for `unsupervised` (the healthy two-row Mac), `attached`, a state
 * this page does not know, and no word at all: an older agent, another OS, or
 * the server's read switched off. Silent for a device that is not online too,
 * because its row keeps the last word it said.
 *
 * D6 — a warning where nothing starts the worker until a person acts:
 * `gave-up`, `supervisor-off`, and `launchd-owns` on one row. Two rows are
 * different there: launchd running the person's half is how they work.
 * A reason this page does not know is quoted and never guessed at.
 */
export function screenWorkerChip(a: Agent, t: Translate): ScreenWorkerChip | null {
  const word = a.capabilities?.gui_worker
  if (a.os !== 'macos' || !a.is_online || word?.state !== 'not-attached') return null
  const say = (key: string, named: Record<string, unknown> = {}) => t(`devices.screenWorker.${key}`, named)
  const { reason } = word
  if (!reason || !SCREEN_WORKER_REASONS.includes(reason)) {
    const why = reason ? ` ${say('unknownReason', { reason })}` : ''
    return { label: say('notAttached'), color: 'default', tooltip: say('meaning') + why }
  }
  const oneRowLaunchd = reason === 'launchd-owns' && !!word.one_row
  const act = reason === 'gave-up' || reason === 'supervisor-off' || oneRowLaunchd
  return {
    label: say('notAttachedWhy', { why: say(`why.${reason}`) }),
    color: act ? 'warning' : 'default',
    tooltip: `${say('meaning')} ${say(`explain.${reason}${oneRowLaunchd ? '-one-row' : ''}`)}`,
  }
}
