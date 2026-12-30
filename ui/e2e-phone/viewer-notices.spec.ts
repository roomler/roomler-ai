// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//
// #5078 — the app's own notices stay off the remote viewer's toolbar. After a
// roll that changes the UI, the new-build banner stays up for the rest of a
// remote session (it has no timeout), and "Call started in …" carries a Join
// button: at the top of the page the first covered Disconnect and the second
// put Join where Disconnect was. At the bottom are the viewer's virtual keys and
// its right stick, so there "Call started" has no Join: the app bar's Active
// Calls menu joins, and a tap meant for a key leaves no session.
//
// Real layout, so a real browser: the built SPA, at the two phone widths of
// playwright.phone.config.ts, at a phone held sideways and at a desktop's. The
// session is one waiting for its consent: the fixture's socket creates it and
// answers nothing more, which is live enough for the banner and puts Disconnect
// on the toolbar.
import { test, expect, type BrowserContext, type Page } from '@playwright/test'
import { installMocks, TID, AGENT, ROOM } from './fixtures'

const VIEWER = `/tenant/${TID}/agent/${AGENT}/remote`
const BANNER = '[data-testid="new-build-banner"] .v-snackbar__wrapper'
const CALL = '.v-snackbar__wrapper:has-text("Call started in")'

/** A socket the page holds as connected, which creates the session it is asked for. */
async function serveSocket(context: BrowserContext) {
  await context.routeWebSocket(/\/ws/, (ws) => {
    ws.onMessage((raw) => {
      const msg = JSON.parse(String(raw)) as { type?: string; t?: string; agent_id?: string }
      if (msg.type === 'ping') ws.send(JSON.stringify({ type: 'pong' }))
      if (msg.t === 'rc:session.request') {
        ws.send(
          JSON.stringify({
            t: 'rc:session.created',
            session_id: 'c'.repeat(24),
            agent_id: msg.agent_id,
            permissions: 'VIEW | INPUT',
            // The longest line the banner has: the device asks again.
            consent_asks: 'owner',
          }),
        )
      }
    })
    ws.send(JSON.stringify({ type: 'connected', connection_id: 'smoke' }))
  })
}

/** The server serves another build than this page's: read once on the page's
 *  10-minute clock, and again 31 s later. */
async function newBuildShows(page: Page) {
  const first = page.waitForResponse('**/version.json*')
  await page.clock.fastForward('10:20')
  await first
  // The page arms its second read once it has the first one's answer.
  await expect(async () => {
    await page.clock.fastForward(32_000)
    await expect(page.locator(BANNER)).toBeVisible({ timeout: 500 })
  }).toPass({ timeout: 20_000 })
}

async function callStarts(page: Page) {
  await page.evaluate((room_id) => {
    window.dispatchEvent(new CustomEvent('room:call_started', { detail: { room_id, room_name: 'standup' } }))
  }, ROOM)
  await expect(page.locator(CALL)).toBeVisible()
  await page.clock.runFor(400) // its transition
}

const joinButton = (page: Page) => page.locator(CALL).getByRole('button', { name: 'Join' })

/** Every toolbar button whose middle a click would not reach, and what would take it. */
async function coveredControls(page: Page): Promise<string[]> {
  return page.evaluate(() => {
    const out: string[] = []
    for (const b of document.querySelectorAll('.rc-toolbar-primary :is(button, a[href])')) {
      const r = b.getBoundingClientRect()
      if (r.width === 0 || r.height === 0) continue
      for (const x of [r.left + 3, r.left + r.width / 2, r.right - 3]) {
        const hit = document.elementFromPoint(x, r.top + r.height / 2)
        if (hit?.closest('.v-snackbar')) {
          out.push(`${b.getAttribute('aria-label') || b.textContent?.trim()} is under "${hit.closest('.v-snackbar')!.textContent?.trim().slice(0, 40)}"`)
          break
        }
      }
    }
    return out
  })
}

async function wholeOnScreen(page: Page, selector: string) {
  const box = (await page.locator(selector).boundingBox())!
  const { width, height } = page.viewportSize()!
  expect(box.x).toBeGreaterThanOrEqual(-0.5)
  expect(box.y).toBeGreaterThanOrEqual(-0.5)
  expect(box.x + box.width).toBeLessThanOrEqual(width + 0.5)
  expect(box.y + box.height).toBeLessThanOrEqual(height + 0.5)
}

const SIZES: Array<{ name: string; viewport: { width: number; height: number } | null }> = [
  { name: 'phone', viewport: null }, // the project's own
  { name: 'phone held sideways', viewport: { width: 844, height: 390 } },
  { name: 'desktop', viewport: { width: 1280, height: 720 } },
]

for (const size of SIZES) {
  test(`the app's notices leave the viewer's toolbar free (${size.name})`, async ({ page, context }, info) => {
    test.skip(size.viewport !== null && info.project.name !== 'phone-360', 'one project is enough for a fixed size')
    if (size.viewport) await page.setViewportSize(size.viewport)
    await installMocks(context, new Set())
    await serveSocket(context)
    await context.route('**/version.json*', (r) => r.fulfill({ json: { build: 'ffffffffffffffff' } }))
    await page.clock.install()
    await page.goto(VIEWER)
    await page.getByRole('button', { name: 'Connect', exact: true }).click({ timeout: 20_000 })
    await expect(page.getByRole('button', { name: 'Disconnect' })).toBeVisible()
    await page.mouse.move(0, 0) // a pointer left on a snackbar holds it there

    await callStarts(page)
    expect.soft(await coveredControls(page), '"Call started" over the toolbar').toEqual([])
    await wholeOnScreen(page, CALL)
    await expect.soft(joinButton(page), 'a Join over the viewer').toHaveCount(0)

    // Its 8 s pass, then the new build is read.
    await newBuildShows(page)
    await expect(page.locator(CALL)).toBeHidden()
    expect.soft(await coveredControls(page), 'the new-build banner over the toolbar').toEqual([])
    await wholeOnScreen(page, BANNER)

    // Neither hides the other: a call that starts while the banner is up can be
    // closed, and the banner is still there after it.
    await callStarts(page)
    expect.soft(await coveredControls(page), 'both over the toolbar').toEqual([])
    await page.locator(CALL).locator('.v-btn').last().click({ trial: true, timeout: 5_000 })
    await page.mouse.move(0, 0)
    await page.clock.fastForward(9_000)
    await expect(page.locator(CALL)).toBeHidden()
    await page.locator(BANNER).getByTestId('new-build-later').click({ timeout: 5_000 })
    await expect(page.locator(BANNER)).toBeHidden()
  })
}

test('on any other page "Call started" offers Join', async ({ page, context }) => {
  await installMocks(context, new Set())
  await serveSocket(context)
  await page.clock.install()
  await page.goto(`/tenant/${TID}`)
  await expect(page.getByRole('button', { name: 'Menu' })).toBeVisible({ timeout: 20_000 })
  await callStarts(page)
  await joinButton(page).click({ trial: true, timeout: 5_000 })
})
