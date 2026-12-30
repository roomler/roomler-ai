// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// FR-167 lane L6 (#4989): the browser-class sessions (`e2e/rc-browser-class.spec.ts`),
// one project per browser, one session a run, headless, against a real device in
// production. Run one project at a time, under Node (bun trips over a `.ts` config,
// see playwright.config.cjs):
//
//   npx playwright test -c playwright.browser-class.config.ts --project=msedge
//
// The spec skips unless its environment names the server, the org, the viewer and
// the device (`docs/rc-field-rig.md`, § The browser classes). `msedge`, `chrome` and
// `moz-firefox` drive the browsers installed on the machine; `firefox` is Playwright's
// own build (`npx playwright install firefox`).
import { defineConfig } from '@playwright/test'

export default defineConfig({
  testDir: './e2e',
  testMatch: /rc-browser-class\.spec\.ts$/,
  fullyParallel: false,
  forbidOnly: !!process.env.CI,
  retries: 0,
  workers: 1,
  reporter: 'list',
  outputDir: 'test-results-browser-class',
  use: {
    headless: true,
    screenshot: 'off',
    trace: 'off',
    video: 'off',
  },
  projects: [
    { name: 'msedge', use: { browserName: 'chromium', channel: 'msedge' } },
    { name: 'chrome', use: { browserName: 'chromium', channel: 'chrome' } },
    { name: 'moz-firefox', use: { browserName: 'firefox', channel: 'moz-firefox' } },
    { name: 'firefox', use: { browserName: 'firefox' } },
  ],
})
