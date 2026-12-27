// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
import { describe, expect, it } from 'vitest'
import { remoteAppsButton } from '@/composables/remoteAppsButton'

describe('remoteAppsButton', () => {
  it('shows for every hello that can answer, old or new, and gives no reason without list', () => {
    const lists = { shown: true, hint: 'List, focus or launch apps on the controlled host' }
    const opens = { shown: true, hint: 'Open to see which apps this device offers' }
    // An agent from before `status`, and one of today, with a desktop to list.
    expect(remoteAppsButton(['list', 'focus', 'launch'])).toEqual(lists)
    expect(remoteAppsButton(['status', 'list', 'focus', 'launch'])).toEqual(lists)
    // `status` alone: it was asked and could not, or (#5360) it was not asked.
    expect(remoteAppsButton(['status'])).toEqual(opens)
    // No backend, or an agent from before Remote apps.
    expect(remoteAppsButton([]).shown).toBe(false)
  })
})
