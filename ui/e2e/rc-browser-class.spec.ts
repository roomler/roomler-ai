// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-167 lane L6 (#4989): one remote-desktop session per browser class, the
 * field read #4943's gate 1 asks for (FR-167 §3.3): a session with
 * `roomler-rc-rank-legacy` unset, so the one codec rank picks, and the page's
 * own `rc.connect` record (v3) saying what painted it.
 *
 * Run by `ui/playwright.browser-class.config.ts`, one project per browser, one
 * session per run, headless:
 *
 *   msedge       the installed Microsoft Edge (Playwright's `msedge` channel)
 *   moz-firefox  the installed release Firefox, driven over WebDriver BiDi
 *   firefox      Playwright's own Firefox build: no H.264 on its RTP receiver
 *   chrome       the installed Google Chrome, in a profile of its own
 *
 * Which FR-135 §12 class each one stands for, and which it cannot, is in
 * `docs/rc-field-rig.md` (§ The browser classes), with the capability probe
 * that decided it. Playwright's WebKit on Windows is no project: it has no
 * `RTCPeerConnection` and no `VideoDecoder`, so it cannot open a session.
 *
 * What it does, and what it does not:
 *  - Signs in from inside the page (`POST /api/auth/login`, the browser keeps
 *    the HttpOnly cookie), so it works the same on every engine. The secret is
 *    read from the environment and passed to the page only; it is never
 *    printed.
 *  - Clears `roomler-rc-rank-legacy` and `roomler-rc-render-path` before the
 *    page's own code runs, and asserts the session's record says `rank: one`.
 *  - Sends NO input to the device unless `RC_CLASS_INPUT=1`, and takes no
 *    screenshot unless `RC_CLASS_SHOT=1`: the device's screen is somebody's.
 *  - Ends with the page's own Disconnect, then closes the page, so the agent
 *    closes its peer.
 *
 * Env (the spec skips without the first four):
 *   E2E_BASE_URL or VMTEST_SERVER            the web app's origin
 *   E2E_VMTEST_TENANT_ID or VMTEST_TENANT_ID the org the device is in
 *   E2E_VMTEST_EMAIL or VMTEST_ADMIN_EMAIL   the viewer's sign-in
 *   E2E_VMTEST_PASSWORD or VMTEST_ADMIN_PASSWORD
 *   RC_CLASS_AGENT_ID     the device, by its exact id (no name match: two rows
 *                         with one name cannot cross)
 *   RC_CLASS_LABEL        the class, as the log names it ("Edge on Windows")
 *   RC_CLASS_SECONDS      how long the session streams, default 120
 *   RC_CLASS_INPUT=1      wiggle the pointer over the surface (a lab device only)
 *   RC_CLASS_SHOT=1       save the viewer's screenshot (a lab device only)
 *   RC_CLASS_FPS          60, 120 or 144: the viewer's stored pick (`roomler-rc-fps`)
 *                         before the page runs. Unset leaves the default, 60. The rig
 *                         pins 60, so no stored pick can ask a host above it.
 *   RC_CLASS_OUT          a file the summary is appended to, one JSON line a session:
 *                         the rig's log (`scripts/rc-rig.cjs`); Playwright empties its
 *                         own output folder at every run. A Connect that never reaches
 *                         `connected` writes its line too (`connected: null`). Each
 *                         line's `connect` says how many attempts the Connect took and
 *                         the time from the click to `connected` (#5012's
 *                         first-attempt rate, `rc-pair.cjs --connects`)
 *   RC_CLASS_STOP         a file whose appearance ends the session early, with the
 *                         page's own Disconnect (the rig's stop; read every second
 *                         while it connects, every 10 s while it streams)
 *   RC_CLASS_CODEC        a Codec-picker value stored for this device before the page
 *                         runs (`roomler-rc-codec.v1:<device>`), such as `vp9-444` or
 *                         `vp9-420`, to read one pump (#5004's RED). Unset leaves the
 *                         one rank to pick, as gate 1 reads it.
 *   RC_CLASS_RESIZE       seconds between two viewport sizes, 1600×900 and 1100×620,
 *                         while the session streams: each moves the viewer's Fit target,
 *                         so the device re-sizes its encoder (#5004's dims change).
 *                         A resize stores Fit for the device and display-match off
 *                         first (the viewer's default is `original`, which no
 *                         viewport moves). Unset or 0: no resize, a fps sample
 *                         every 10 s
 *   RC_CLASS_FIT          1: Fit and display-match off, as under a resize, without
 *                         one
 *   RC_CLASS_FORCE_CHROMA `yuv420` or `yuv444`: this viewer's VP9 4:4:4
 *                         `rc:session.request` asks that chroma (`chroma_pref`)
 *                         whatever the hello lists, to reach a cell the page's own
 *                         rank never asks (#5004's RED). The summary lists each
 *                         rewrite (`forced_chroma`) and the page's text
 *   RC_CLASS_LIVE         how many of the rig's sessions were still live on the
 *                         device when this one started (`scripts/rc-rig.cjs`'s
 *                         `--overlap-s`). Above 0 writes `overlapped: true`: the
 *                         Connect met a warm device holding a session already, so
 *                         the first-attempt rate keeps it apart
 */
import { test, expect, type Page, type BrowserContext, type Locator } from '@playwright/test'
import { cpus } from 'node:os'
import { appendFileSync, existsSync, writeFileSync } from 'node:fs'

const BASE_URL = (process.env.E2E_BASE_URL || process.env.VMTEST_SERVER || '').replace(/\/+$/, '')
const TENANT_ID = process.env.E2E_VMTEST_TENANT_ID || process.env.VMTEST_TENANT_ID || ''
const EMAIL = process.env.E2E_VMTEST_EMAIL || process.env.VMTEST_ADMIN_EMAIL || ''
const PASSWORD = process.env.E2E_VMTEST_PASSWORD || process.env.VMTEST_ADMIN_PASSWORD || ''
const AGENT_ID = process.env.RC_CLASS_AGENT_ID || ''
const LABEL = process.env.RC_CLASS_LABEL || ''
const SECONDS = Number(process.env.RC_CLASS_SECONDS || '120')
const INPUT = process.env.RC_CLASS_INPUT === '1'
const SHOT = process.env.RC_CLASS_SHOT === '1'
/** `frameRate.ts`'s `FRAME_RATES`, spelled out for the same reason as below. */
const FPS_PICK = process.env.RC_CLASS_FPS || ''
const OUT = process.env.RC_CLASS_OUT || ''
const STOP = process.env.RC_CLASS_STOP || ''
const OVERLAPPED = Number(process.env.RC_CLASS_LIVE || '0') > 0
const FPS_STORAGE_KEY = 'roomler-rc-fps'
/** `useRemoteControl.ts`'s `CODEC_STORAGE_PREFIX` and `RC_CODEC_CHOICES`,
 *  spelled out for the same reason as below. */
const CODEC_PICK = process.env.RC_CLASS_CODEC || ''
const CODEC_STORAGE_PREFIX = 'roomler-rc-codec.v1:'
const CODEC_CHOICES = ['av1', 'hevc', 'hevc-444', 'vp9', 'vp9-444', 'vp9-420', 'h264', 'h264-444', 'auto-444', 'auto-420', 'hevc-420', 'h264-420']
const RESIZE_S = Number(process.env.RC_CLASS_RESIZE || '0')
/** The two viewports a resize moves between (`RC_CLASS_RESIZE`). */
const SIZES = [
  { width: 1600, height: 900 },
  { width: 1100, height: 620 },
]
/** The viewer's resolution default is `original`, so a viewport move alone
 *  never moves the device's encoder (R8's RED, #5004). Under a resize, or
 *  `RC_CLASS_FIT=1`, Fit is stored for the device and display-match off, so
 *  the device's display mode stays as found and only its encoder follows the
 *  viewport (`useRemoteControl.ts`'s `RESOLUTION_STORAGE_PREFIX`,
 *  `RemoteControl.vue`'s `DISPLAY_MATCH_STORAGE_PREFIX`). */
const FIT = RESIZE_S > 0 || process.env.RC_CLASS_FIT === '1'
const RESOLUTION_STORAGE_PREFIX = 'roomler-rc-resolution.v2:'
const DISPLAY_MATCH_STORAGE_PREFIX = 'roomler-rc-display-match.v2:'
/** A chroma this viewer asks for in its VP9 4:4:4 `rc:session.request`
 *  (`chroma_pref`), whatever the hello lists: the page's own rank never asks
 *  a cell the device does not advertise, so a denied cell is reached only by
 *  rewriting the outgoing request (R8's RED (b), #5004). Opt-in, this test
 *  viewer's only; each rewrite is in the summary (`forced_chroma`). */
const FORCE_CHROMA = process.env.RC_CLASS_FORCE_CHROMA || ''

/** The two per-browser switches gate 1 needs unset (`useRemoteControl.ts`:
 *  `RANK_LEGACY_STORAGE_KEY`, `RENDER_PATH_STORAGE_KEY`). Spelled out, not
 *  imported: a spec must not pull the app's module graph into the runner. */
const UNSET_KEYS = ['roomler-rc-rank-legacy', 'roomler-rc-render-path']

const HEX24 = /^[0-9a-f]{24}$/

const say = (s: string) => console.log(`[rc-class] ${new Date().toISOString()} ${s}`)

/** The `rc.connect` record's fields the gate reads (`rcConnectTimingUpload.ts`,
 *  `RcConnectRecordFields`). */
interface ConnectRecord {
  v?: number
  outcome?: string
  /** 1-based attempt within one Connect: each attempt asks for a session of its own. */
  attempt?: number
  /** True when an earlier attempt of the same Connect had painted: a reconnect after a drop. */
  after_drop?: boolean
  ttff_ms?: number | null
  stalled_at?: string | null
  painted_by?: string
  pick?: string
  rank?: string
  decodes?: string
  ua?: string
  mobile?: boolean
  build?: string
  error_code?: string
}

interface SeenRecord {
  at: string
  session: string
  fields: ConnectRecord
}

/**
 * One Connect, by its attempts (#5012's first-attempt rate): how many attempts
 * it took (each asks for an RC session of its own), the time from the click to
 * the strip's `connected`, and how each attempt it gave up on ended. The
 * attempt that connected is the first record of this Connect (not a reconnect
 * after a drop) that painted: `first_frame`, or a `painted_by` (a `<video>`
 * session's rides the record that closes it). When none arrived, the attempt
 * after the last one given up is taken, and `attempts_inferred` says so.
 * The page renumbers its attempts from 1 when it resets its counter inside a
 * Connect (media waiting, a capture notice), so an attempt's number alone can
 * undercount: an earlier session's record counts as an attempt given up by its
 * arrival before the one that painted, and the count is never below the
 * sessions those records name.
 */
function connectOf(records: SeenRecord[], clickedAt: Date, connectedAt: Date | null) {
  const own = records.filter((r) => !r.fields.after_drop)
  const won = own.find((r) => r.fields.outcome === 'first_frame' || !!r.fields.painted_by)
  const wonAt = won?.fields.attempt
  const wonIdx = won ? own.indexOf(won) : -1
  const gaveUp = own.filter(
    (r, i) =>
      r !== won &&
      r.fields.outcome !== 'first_frame' &&
      (won === undefined || (r.session !== won.session && ((r.fields.attempt ?? 0) < (wonAt ?? 0) || i < wonIdx))),
  )
  const lastGaveUp = Math.max(0, ...gaveUp.map((r) => r.fields.attempt ?? 0))
  const gaveUpSessions = new Set(gaveUp.map((r) => r.session).filter(Boolean)).size
  const attempts = connectedAt
    ? Math.max(wonAt ?? lastGaveUp + 1, gaveUpSessions + 1)
    : Math.max(lastGaveUp, gaveUpSessions)
  const sessions = new Set([...gaveUp, ...(won ? [won] : [])].map((r) => r.session).filter(Boolean))
  return {
    click_to_connected_ms: connectedAt ? connectedAt.getTime() - clickedAt.getTime() : null,
    attempts,
    attempts_inferred: connectedAt !== null && wonAt === undefined,
    sessions_seen: sessions.size,
    gave_up: gaveUp.map((r) => ({
      attempt: r.fields.attempt ?? null,
      outcome: r.fields.outcome ?? null,
      stalled_at: r.fields.stalled_at ?? null,
      error_code: r.fields.error_code ?? null,
      session: r.session,
    })),
    after_drop_records: records.length - own.length,
  }
}

/** This box's CPU busy share over an interval, from the kernel's own counters
 *  (`os.cpus()` times), so a timing the viewer reads carries the load it ran
 *  under. No child process. */
function cpuTimes(): { idle: number; total: number } {
  let idle = 0
  let total = 0
  for (const c of cpus()) {
    const t = c.times
    idle += t.idle
    total += t.user + t.nice + t.sys + t.idle + t.irq
  }
  return { idle, total }
}
function busyPct(a: { idle: number; total: number }, b: { idle: number; total: number }): number | null {
  const total = b.total - a.total
  if (total <= 0) return null
  return Math.round((1 - (b.idle - a.idle) / total) * 1000) / 10
}

/** The viewer's own fps readout (`vmtest-remote.spec.ts`'s oracle): the stats
 *  pill renders only while frames arrive, on every transport. */
async function viewerFps(page: Page): Promise<number> {
  return await page.evaluate(() => {
    const m = (document.body.innerText || '').match(/(\d+(?:\.\d+)?)\s*fps/i)
    return m ? Number(m[1]) : 0
  })
}

/** The codec pill (`H.264 4:2:0 HW (h264_nvenc) · relay · dec SW`). */
async function codecPill(page: Page): Promise<string> {
  const pills = await page.locator('.stats-pill').allInnerTexts().catch(() => [] as string[])
  return pills.find((t) => /\b(H\.264|H\.265|VP9|AV1)\b/.test(t)) ?? ''
}

async function wiggle(page: Page): Promise<void> {
  const box = await page.locator('video, canvas').first().boundingBox().catch(() => null)
  if (!box) return
  for (let i = 0; i < 6; i++) {
    await page.mouse.move(box.x + box.width * (0.3 + 0.07 * i), box.y + box.height * (0.4 + 0.05 * (i % 3)), { steps: 4 })
    await page.waitForTimeout(120)
  }
}

/** Sign in from inside the page, so the browser itself keeps the HttpOnly
 *  cookie on every engine. Answers the bearer for the listing; the secret
 *  stays in the page's memory and this process's environment. */
async function signIn(page: Page): Promise<string> {
  // A same-origin page to fetch from: the app's own 404 shell is enough.
  await page.goto(`${BASE_URL}/rc-browser-class-probe`)
  const res = await page.evaluate(
    async ([email, password]) => {
      const r = await fetch('/api/auth/login', {
        method: 'POST',
        credentials: 'include',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ email, password }),
      })
      const body = (await r.json().catch(() => ({}))) as { access_token?: string }
      return { status: r.status, token: body.access_token ?? '' }
    },
    [EMAIL, PASSWORD] as [string, string],
  )
  expect(res.status, `sign-in failed: HTTP ${res.status}`).toBe(200)
  expect(res.token, 'sign-in returned no access token').not.toBe('')
  return res.token
}

/** The device's listing row: online, its version and name (the name stays in
 *  this run's local output only). */
async function deviceRow(
  page: Page,
  token: string,
): Promise<{ online: boolean; version: string; name: string } | null> {
  return await page.evaluate(
    async ([tid, aid, bearer]) => {
      for (let p = 1, pages = 1; p <= pages; p++) {
        const r = await fetch(`/api/tenant/${tid}/agent?per_page=100&page=${p}`, {
          headers: { Authorization: `Bearer ${bearer}` },
        })
        if (!r.ok) return null
        const b = (await r.json()) as {
          total_pages?: number
          items?: Array<{ id: string; is_online: boolean; agent_version?: string; version?: string; name?: string; display_name?: string; machine_name?: string }>
        }
        pages = b.total_pages ?? 1
        const hit = b.items?.find((a) => a.id === aid)
        if (hit)
          return {
            online: hit.is_online,
            version: hit.agent_version ?? hit.version ?? '',
            name: hit.display_name || hit.name || hit.machine_name || '',
          }
      }
      return null
    },
    [TENANT_ID, AGENT_ID, token] as [string, string, string],
  )
}

test.describe('FR-167 L6: one session per browser class (#4943 gate 1)', () => {
  test.skip(
    !BASE_URL || !HEX24.test(TENANT_ID) || !EMAIL || !PASSWORD || !HEX24.test(AGENT_ID),
    'env not set: the base URL, the org, the viewer sign-in and RC_CLASS_AGENT_ID',
  )
  test.setTimeout((SECONDS + 240) * 1000)
  if (FPS_PICK && !['60', '120', '144'].includes(FPS_PICK))
    throw new Error(`RC_CLASS_FPS is 60, 120 or 144 (the picker's rates), not ${FPS_PICK}`)
  if (CODEC_PICK && !CODEC_CHOICES.includes(CODEC_PICK))
    throw new Error(`RC_CLASS_CODEC is one of the picker's values (${CODEC_CHOICES.join(', ')}), not ${CODEC_PICK}`)
  if (!Number.isFinite(RESIZE_S) || RESIZE_S < 0) throw new Error(`RC_CLASS_RESIZE is a number of seconds, not ${RESIZE_S}`)
  if (FORCE_CHROMA && !['yuv420', 'yuv444'].includes(FORCE_CHROMA))
    throw new Error(`RC_CLASS_FORCE_CHROMA is yuv420 or yuv444 (a chroma_pref), not ${FORCE_CHROMA}`)

  test('a session with roomler-rc-rank-legacy unset paints, and its record says so', async ({ browser }, testInfo) => {
    const project = testInfo.project.name
    const version = browser.version()

    // A headless Chromium names itself `HeadlessChrome/`, which the viewer's
    // `uaFamily` files as `webkit`. The headed browser's own string is what a
    // user's browser sends, so the record files the class as it is.
    const probeCtx = await browser.newContext()
    const rawUa = await (await probeCtx.newPage()).evaluate(() => navigator.userAgent)
    await probeCtx.close()
    const userAgent = rawUa.includes('HeadlessChrome/') ? rawUa.replace('HeadlessChrome/', 'Chrome/') : undefined

    const context: BrowserContext = await browser.newContext(userAgent ? { userAgent } : {})
    // Analytics never counts a test session (FR-102).
    await context.route('https://purestat.ai/**', (r) => r.abort())
    await context.addInitScript(
      ([keys, fpsKey, fps, codecKey, codec, resKey, matchKey, fit]) => {
        try {
          for (const k of keys) window.localStorage.removeItem(k)
          window.localStorage.setItem('roomler-signed-in', '1')
          if (fps) window.localStorage.setItem(fpsKey, fps)
          if (codec) window.localStorage.setItem(codecKey, codec)
          if (fit === '1') {
            window.localStorage.setItem(resKey, JSON.stringify({ mode: 'fit' }))
            window.localStorage.setItem(matchKey, '0')
          }
        } catch {
          /* storage blocked: the cookie still authenticates, and the record says the rank */
        }
      },
      [
        UNSET_KEYS,
        FPS_STORAGE_KEY,
        FPS_PICK,
        CODEC_STORAGE_PREFIX + AGENT_ID,
        CODEC_PICK,
        RESOLUTION_STORAGE_PREFIX + AGENT_ID,
        DISPLAY_MATCH_STORAGE_PREFIX + AGENT_ID,
        FIT ? '1' : '0',
      ] as [string[], string, string, string, string, string, string, string],
    )
    if (FORCE_CHROMA) {
      await context.addInitScript((chroma) => {
        const w = window as unknown as { __rcClassForced?: Array<{ at: string; from: unknown; to: string }> }
        w.__rcClassForced = []
        const send = WebSocket.prototype.send
        WebSocket.prototype.send = function (data: string | ArrayBufferLike | Blob | ArrayBufferView) {
          if (typeof data === 'string' && data.includes('rc:session.request')) {
            try {
              const m = JSON.parse(data) as { t?: string; preferred_transport?: string; chroma_pref?: unknown }
              if (m.t === 'rc:session.request' && m.preferred_transport === 'data-channel-vp9-444') {
                w.__rcClassForced!.push({ at: new Date().toISOString(), from: m.chroma_pref ?? null, to: chroma })
                m.chroma_pref = chroma
                return send.call(this, JSON.stringify(m))
              }
            } catch {
              /* not JSON: sent as it is */
            }
          }
          return send.call(this, data)
        }
      }, FORCE_CHROMA)
    }
    // The page's own `rc.connect` POST, read inside the page: WebDriver BiDi
    // (the release Firefox) reports a request without its body, so a
    // `request` listener alone sees no record there. The uploader calls the
    // global `fetch` at call time (`rcConnectTimingUpload.ts`), so a wrapper
    // installed before the app's code sees every record on every engine.
    await context.addInitScript(() => {
      const w = window as unknown as { __rcClassBodies?: string[]; fetch: typeof fetch }
      const orig = w.fetch
      w.__rcClassBodies = []
      w.fetch = function (this: unknown, input: RequestInfo | URL, init?: RequestInit) {
        try {
          const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url
          if (/\/api\/log\/browser$/.test(url) && init && typeof init.body === 'string') w.__rcClassBodies!.push(init.body)
        } catch {
          /* never in the way of the page's own request */
        }
        return orig.call(this ?? globalThis, input, init)
      } as typeof fetch
    })
    const page = await context.newPage()

    const records: SeenRecord[] = []
    const seenBodies = new Set<string>()
    const takeBody = (raw: string | null) => {
      if (!raw || seenBodies.has(raw)) return
      seenBodies.add(raw)
      try {
        const body = JSON.parse(raw) as {
          session_id?: string
          lines?: Array<{ target?: string; fields?: ConnectRecord }>
        }
        for (const line of body.lines ?? []) {
          if (line.target === 'rc.connect' && line.fields)
            records.push({ at: new Date().toISOString(), session: (body.session_id ?? '').slice(-6), fields: line.fields })
        }
      } catch {
        /* not a record this spec reads */
      }
    }
    const pageBodies = async () => {
      const bodies = await page
        .evaluate(() => (window as unknown as { __rcClassBodies?: string[] }).__rcClassBodies ?? [])
        .catch(() => [] as string[])
      for (const b of bodies) takeBody(b)
    }
    page.on('request', (req) => {
      if (req.method() !== 'POST' || !req.url().endsWith('/api/log/browser')) return
      takeBody(req.postData())
    })
    let consoleErrors = 0
    const rcLines: string[] = []
    // #5004's RED (b): what an `rc:media-plan` said of the media's end, read
    // whole, since a plan's line can run past the 240 characters kept above.
    const mediaStopped: Array<{ at: string; stopped: unknown }> = []
    page.on('console', (msg) => {
      if (msg.type() === 'error') consoleErrors++
      const t = msg.text()
      if (/^\[rc\] (rank|pick|codec|decode|media plan|viewer_hz)/.test(t) && rcLines.length < 40) rcLines.push(t.slice(0, 240))
      if (t.startsWith('[rc] media plan {')) {
        try {
          const plan = JSON.parse(t.slice('[rc] media plan '.length)) as { stopped?: unknown }
          if (plan.stopped !== undefined && plan.stopped !== null) mediaStopped.push({ at: new Date().toISOString(), stopped: plan.stopped })
        } catch {
          /* not a plan this spec reads */
        }
      }
    })

    const token = await signIn(page)
    const row = await deviceRow(page, token)
    expect(row, `device ${AGENT_ID.slice(-6)} not in the org's listing`).not.toBeNull()
    expect(row!.online, `device ${AGENT_ID.slice(-6)} is offline`).toBe(true)

    const started = new Date()
    const cpu0 = cpuTimes()
    await page.goto(`${BASE_URL}/tenant/${TENANT_ID}/agent/${AGENT_ID}/remote`)
    const unset = await page.evaluate((keys) => keys.map((k) => window.localStorage.getItem(k)), UNSET_KEYS)
    expect(unset, 'a per-browser switch is set').toEqual([null, null])
    const fpsStored = await page.evaluate((k) => window.localStorage.getItem(k), FPS_STORAGE_KEY)
    if (FPS_PICK) expect(fpsStored, 'the pinned frame-rate pick did not hold').toBe(FPS_PICK)
    const connect = page.getByRole('button', { name: /^connect$/i }).first()
    await expect(connect).toBeVisible({ timeout: 30_000 })
    const clickedAt = new Date()
    await clickThrough(connect, `${project} Connect`)
    // A Connect that never reaches `connected` is a line of the rig's log too,
    // with what its attempts recorded: the first-attempt rate counts it (#5012).
    const logFailedConnect = async (why: string) => {
      await pageBodies()
      if (OUT)
        appendFileSync(
          OUT,
          `${JSON.stringify({ class: LABEL || project, project, browser: version, device: AGENT_ID.slice(-6), device_version: row!.version, overlapped: OVERLAPPED, started: started.toISOString(), connected: null, ended: new Date().toISOString(), connect: connectOf(records, clickedAt, null), connect_error: why })}\n`,
        )
    }
    // A device that asks its person to accept (`awaitingConsentLabel`, or a
    // locked device) is not a device for an unattended read: cancel within
    // 20 s by closing the page, which ends the request, and say so.
    const connectDeadline = Date.now() + 90_000
    let consentSince = 0
    for (;;) {
      if (await page.locator('text=/^connected( ·.*)?$/i').first().isVisible().catch(() => false)) break
      // The rig's stop reaches a session that is still connecting too: close
      // the page, which ends the request, so no browser is left behind for the
      // rig's kill a minute later. `rc-pair --connects` skips this line.
      if (STOP && existsSync(STOP)) {
        await logFailedConnect('stopped')
        await page.close()
        await context.close()
        say(`${project} the stop file appeared while connecting: request ended`)
        return
      }
      const text = await page.evaluate(() => document.body.innerText || '').catch(() => '')
      if (/approve the connection|allow the connection|That device is locked/.test(text)) {
        consentSince ||= Date.now()
        if (Date.now() - consentSince > 20_000) {
          await logFailedConnect('consent')
          await page.close()
          await context.close()
          throw new Error('the device asks its person to accept the session: cancelled, not a device for an unattended read')
        }
      }
      if (Date.now() > connectDeadline) {
        await logFailedConnect('timeout_90s')
        throw new Error('not connected within 90 s')
      }
      await page.waitForTimeout(1_000)
    }
    const connectedAt = new Date()
    // The records of the attempts this Connect gave up on are posted before it
    // connects; read them now (WebDriver BiDi shows no request body).
    await pageBodies()
    say(`${project} connected after ${connectedAt.getTime() - clickedAt.getTime()} ms from the click`)

    const fps: number[] = []
    const resizes: Array<{ at: string; width: number; height: number }> = []
    const step = RESIZE_S > 0 ? RESIZE_S * 1000 : 10_000
    const deadline = Date.now() + SECONDS * 1000
    let stoppedEarly = false
    while (Date.now() < deadline) {
      if (STOP && existsSync(STOP)) {
        stoppedEarly = true
        say(`${project} the stop file appeared: ending the session now`)
        break
      }
      if (INPUT) await wiggle(page)
      if (RESIZE_S > 0) {
        // #5004's RED (a): a new Fit target, which the device follows by
        // re-sizing its encoder. The time is when the viewport moved; the
        // device's own lines say when its encoder did.
        const size = SIZES[resizes.length % SIZES.length]
        await page.setViewportSize(size)
        resizes.push({ at: new Date().toISOString(), ...size })
      }
      await page.waitForTimeout(Math.min(step, Math.max(0, deadline - Date.now())))
      fps.push(await viewerFps(page))
    }
    const pill = await codecPill(page)
    if (SHOT) await page.screenshot({ path: testInfo.outputPath('rc-class-surface.png') }).catch(() => undefined)

    // The page's own Disconnect: a `<video>` session's `painted_by` rides the
    // record that closes its attempt.
    const disconnect = page.getByRole('button', { name: 'Disconnect' }).first()
    if (await disconnect.isVisible().catch(() => false)) await clickThrough(disconnect, `${project} Disconnect`)
    const recDeadline = Date.now() + 15_000
    for (;;) {
      await pageBodies()
      if (records.some((r) => r.fields.painted_by) || Date.now() > recDeadline) break
      await page.waitForTimeout(500)
    }
    // Under a forced chroma, what the page says to its user, as text (never a
    // screenshot of the device's screen), and each request it rewrote.
    const pageText = FORCE_CHROMA
      ? ((await page.locator('body').innerText().catch(() => '')) || '').replace(/\s+/g, ' ').slice(0, 1500)
      : ''
    const forced = FORCE_CHROMA
      ? await page.evaluate(() => (window as unknown as { __rcClassForced?: unknown[] }).__rcClassForced ?? null).catch(() => null)
      : null
    const ended = new Date()
    const cpu1 = cpuTimes()
    await page.close()
    await context.close()

    const painted = records.find((r) => r.fields.painted_by) ?? records[records.length - 1]
    const f: ConnectRecord = painted?.fields ?? {}
    const moving = fps.filter((x) => x > 0)
    const summary = {
      class: LABEL || project,
      project,
      browser: version,
      device: AGENT_ID.slice(-6),
      device_version: row!.version,
      overlapped: OVERLAPPED,
      started: started.toISOString(),
      connected: connectedAt.toISOString(),
      ended: ended.toISOString(),
      session: painted?.session ?? '',
      connect: connectOf(records, clickedAt, connectedAt),
      record: {
        v: f.v,
        outcome: f.outcome,
        rank: f.rank,
        painted_by: f.painted_by,
        pick: f.pick,
        decodes: f.decodes,
        ua: f.ua,
        mobile: f.mobile,
        build: f.build,
        ttff_ms: f.ttff_ms,
        stalled_at: f.stalled_at,
        error_code: f.error_code,
      },
      records: records.length,
      codec_pill: pill,
      codec_pick: CODEC_PICK || null,
      fit: FIT,
      forced_chroma: forced,
      page_text: pageText || null,
      resizes,
      media_stopped: mediaStopped,
      fps_pick: fpsStored,
      stopped_early: stoppedEarly,
      fps_samples: fps,
      fps_nonzero: `${moving.length}/${fps.length}`,
      box_cpu_busy_pct: busyPct(cpu0, cpu1),
      console_errors: consoleErrors,
      rc_lines: rcLines,
    }
    say(JSON.stringify(summary))
    writeFileSync(testInfo.outputPath(`rc-class-${project}.json`), JSON.stringify({ ...summary, device_name: row!.name }, null, 2))
    // The rig's log: one line a session, before the assertions, so a session that
    // fails one is still counted with what it was (`scripts/rc-rig.cjs` reads it).
    if (OUT) appendFileSync(OUT, `${JSON.stringify(summary)}\n`)

    expect(records.length, 'the page posted no rc.connect record').toBeGreaterThan(0)
    expect(f.rank, 'the record does not say the one rank picked').toBe('one')
    expect(['dc', 'video'], `painted_by is ${f.painted_by}`).toContain(f.painted_by)
    expect(moving.length, 'the viewer never reported fps').toBeGreaterThan(0)
  })
})

/** A click that a snackbar over the button cannot hold up. A `role=status`
 *  snackbar on top of the page's Disconnect took the pointer on every retry
 *  until the test's timeout ended the run: no Disconnect was sent and no summary
 *  line written (#5077). So: a real click for 10 s, then the click dispatched on
 *  the button itself, which no overlay intercepts. If that fails too, it throws.
 *  Down here, hoisted, so that the line anchors into this file stay true. */
async function clickThrough(target: Locator, what: string): Promise<void> {
  try {
    await target.click({ timeout: 10_000 })
  } catch (e) {
    const why = String((e as Error)?.message ?? e).split('\n')[0].slice(0, 200)
    say(`${what}: the click did not land in 10 s (${why}): dispatching it on the button`)
    await target.dispatchEvent('click', undefined, { timeout: 10_000 })
    say(`${what}: dispatched`)
  }
}
