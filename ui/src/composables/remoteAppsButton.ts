// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/** The Remote apps button, from the words of the hello (`AgentCaps.apps`): shown for `list` or
 *  `status`, and what a click does. Without `list` the device could not list when it announced
 *  itself, or it was not asked, because on a Wayland desktop the question would start an X server
 *  (#5360). The words do not tell the two apart, so the hint gives no reason: the dialog has it. */
export function remoteAppsButton(words: readonly string[]): { shown: boolean; hint: string } {
  const lists = words.includes('list')
  return {
    shown: lists || words.includes('status'),
    hint: lists
      ? 'List, focus or launch apps on the controlled host'
      : 'Open to see which apps this device offers',
  }
}
