// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
/**
 * FR-22 part 4 — persist each connect attempt's marks.
 *
 * Parts 1–3b put the eleven connect marks in the console and the verdict in
 * a snackbar. Both live exactly as long as the tab does. The 2026-09-25 field
 * read found what that costs: the server records three of the eleven marks
 * (`remote_audit`), every stall it could see had aged past the pod-log and
 * `agent_logs` windows, and a stall in `requesting` leaves no server row at
 * all — so the phase a stall died in, the one fact the marks exist to
 * capture, was recorded nowhere. `agent_logs` held ZERO browser rows because
 * the `/api/log/browser` route had never been given a caller.
 *
 * This is that caller. One record per attempt, posted when the attempt ends
 * — first paint, a phase bound firing, the operator cancelling, or the ladder
 * advancing past it — into `agent_logs` as a `browser`-source batch with one
 * line, `target: "rc.connect"`, so a stall's phase is mineable server-side
 * within the same 7-day window as the agent's own logs.
 *
 * ⚠️ Best effort, by construction. Nothing here may touch the session: the
 * POST is fire-and-forget, every failure (network, 401, 403, 429, 5xx) is
 * swallowed, and it deliberately bypasses `api/client.ts`, whose 401 handler
 * would try a token refresh and log the operator out, and whose 429/5xx
 * handlers raise a snackbar. A diagnostic must never become the incident.
 *
 * ⚠️ Timing metadata only. The `msg` is the same per-step line the console
 * prints (mark names and millisecond deltas) and `fields` carries ids (the
 * page's build id among them, #3582), booleans and numbers. No URL, no token,
 * no message text, no hostname — the record is about WHEN, never about WHAT.
 *
 * ⚠️ Rate-capped below the API's per-IP governor (60 req/min). One attempt
 * produces one POST, never a retry, and a flapping ladder that abandons an
 * attempt every few seconds is capped by `RC_CONNECT_UPLOAD_MAX_PER_MIN` —
 * dropping a record is the right failure, since a diagnostic that throttles
 * the API it shares with the session would be measuring its own damage.
 */
import {
  RC_CONNECT_MARKS,
  firstMissingMark,
  formatConnectTiming,
  type RcConnectMark,
  type RcConnectTiming,
} from './rcConnectTiming'
import { isBuildId, pageBuildId } from '@/utils/buildId'
import type { StallClass } from './rcDecodeRestart'

/** #5043 (v4) — a stall's class as the record carries it: `none` is no stall,
 *  and a tick that counted a stalled second never classes one `none`. */
export type RcStallClass = Exclude<StallClass, 'none'>

/** How the attempt ended. `abandoned` = the phase bound fired
 *  (`signalingTimeoutFor`); `closed` = the operator hung up, the view
 *  unmounted or a terminal `rc:error` failed it; `retried` = the ladder
 *  advanced past it for another reason (a transient `rc:error` it rides,
 *  an ICE failure, dead air before the first frame). Before part 4 a
 *  `retried` attempt was replaced by the next recorder without a trace. */
export type RcConnectOutcome = 'first_frame' | 'abandoned' | 'closed' | 'retried'

export interface RcConnectUploadContext {
  /** The tenant the row is filed under — the PAGE's org, where the user's
   *  membership is what let them open the page. The route rejects a tenant
   *  the caller is not a member of, and on a cross-org session (FR-52) that
   *  can be the device's org. */
  tenantId: string | null
  /** The device's org when it is not the page's. Kept in `fields` so a
   *  cross-org record still says whose device it was. */
  agentOrgId?: string | null
  agentId: string | null
  /** Known from `rc:session.created` onward. Absent on a `requesting` stall
   *  — which is the point: that absence is the phase. */
  sessionId: string | null
  outcome: RcConnectOutcome
  /** The `rc:error` code that ended the attempt, when one did. Separates
   *  "the server refused" from "nobody answered", which look identical in
   *  the marks (both stop at the same missing step). */
  errorCode?: string | null
  /** #3582 — the build this page runs (`utils/buildId.ts`). The uploader
   *  fills it from the page's shell when the caller does not. */
  build?: string | null
  /** FR-135 R13 (v3) — who painted the attempt's first frame; `null` when
   *  nothing did. */
  paintedBy?: RcPaintedBy | null
  /** FR-135 R13 (v3) — the row the attempt ran: `dc:<codec>:<chroma>` or
   *  `rtp:h264`; `null` before the request went out. */
  pick?: string | null
  /** FR-135 R13 (v3) — which rank picked it. */
  rank?: RcRankArm | null
  /** FR-135 R13 (v3) — this browser's twelve decode answers (`decodeAnswers`). */
  decodes?: string | null
  /** FR-135 R13 (v3) — the browser family (`uaFamily`), and nothing finer. */
  ua?: RcUaFamily | null
  /** FR-135 R13 (v3) — a phone or a tablet (`mobileBrowser`). */
  mobile?: boolean | null
  /** #5043 (v4) — how the media watchdog classed the attempt's stall at its
   *  last stalled tick (`classifyStall`); `null` when it classed none. */
  stallClass?: RcStallClass | null
  /** #5043 (v4) — why the page ended an attempt that did not paint; `null`
   *  on a paint and on a hang-up. */
  recreate?: RcRecreateReason | null
  /** #5043 (v4) — the video bytes the data-channel decode worker had counted
   *  by the attempt's first frame or its end: the high-water of every count
   *  it posted (its stats, its counts before the first frame, the first
   *  frame's own). `0` when the attempt's path counted nothing; `null` on an
   *  attempt with no data-channel path. */
  dcBytes?: number | null
  /** #5043 (v4) — the whole key frames it had counted, its channels summed;
   *  `null` on an unframed session too, which counts none. */
  dcKf?: number | null
  /** #5275 (v5) — the forms of the ICE addresses this browser refused
   *  (`iceAddressForm`), comma-separated; `null` when it took them all. */
  iceRefused?: string | null
}

/** #5043 (v4) — why the page ended an attempt that did not paint: one word
 *  for each path that re-creates a session (`scheduleReconnect`'s `why`).
 *  `stall` is the media watchdog's re-create, its class in the record's
 *  `stall`; `codec_verdict` is step 6b's ban; `decoder_failed` a decoder that
 *  failed before its first frame; `signalling_bound` a phase bound that fired
 *  (outcome `abandoned`); `rc_error` a transient `rc:error` the ladder
 *  rides (its code in `error_code`). `codec_verdict` and `decoder_failed`
 *  belong to the two ban sites alone, and `scheduleReconnect` reads them as a
 *  cell's ban: its redial is not dead air (#5044). */
export const RC_RECREATE_REASONS = [
  'stall',
  'codec_verdict',
  'decoder_failed',
  'signalling_bound',
  'rc_error',
  'session_ended',
  'device_ended',
  'held_expired',
  'ready_without_peer',
  'channel_move_failed',
  'ws_down',
  'connect_failed',
  'peer_disconnected',
  'peer_failed',
  'control_closed',
  'redial_released',
] as const
export type RcRecreateReason = (typeof RC_RECREATE_REASONS)[number]

/** FR-135 R13 — what painted the first frame: the data-channel decode worker
 *  or the `<video>` element. Records from pages before R13's second PR may
 *  also hold `transform`, the RTP transform worker that PR deleted, whose
 *  share its retirement waited on (design §5). */
export type RcPaintedBy = 'dc' | 'video'
/** FR-135 R13 — the rank that picked the row: `one`, R13's rank, the only
 *  one a page has. Records from pages before R13's second PR may also hold
 *  `legacy`, the rank before R13, which a per-browser switch brought back. */
export type RcRankArm = 'one'
/** FR-135 R13 — the browser family. The record never carries the user-agent
 *  string, a version or a device model (35's ruling on Q7). */
export type RcUaFamily = 'chromium' | 'firefox' | 'webkit' | 'other'

const PAINTED_BY: readonly string[] = ['dc', 'video']
const RANK_ARMS: readonly string[] = ['one']
const UA_FAMILIES: readonly string[] = ['chromium', 'firefox', 'webkit', 'other']
const PICK = /^(dc:(h264|hevc|av1|vp9):(yuv420|yuv444)|rtp:h264)$/
const DECODE_ANSWERS = /^[YNU]{12}$/
const ICE_FORM = '(?:(?:stun|turn)s?(?:\\?(?:transport=(?:udp|tcp)|other))?|other)'
const ICE_FORMS = new RegExp(`^${ICE_FORM}(?:,${ICE_FORM})*$`)
const STALL_CLASSES: readonly string[] = ['decode', 'transport']
const RECREATE_REASONS: readonly string[] = RC_RECREATE_REASONS
/** A count by shape: a whole number from 0, never a guess. */
const isCount = (n: unknown): n is number => typeof n === 'number' && Number.isSafeInteger(n) && n >= 0

/** The browser family of a user-agent string, by its engine. Every browser on
 *  iOS and iPadOS is WebKit whatever it calls itself, and its decode answers
 *  are WebKit's. Pure. */
export function uaFamily(ua: string): RcUaFamily {
  if (/\b(iPhone|iPad|iPod)\b/.test(ua)) return 'webkit'
  if (/\bFirefox\//.test(ua)) return 'firefox'
  if (/\b(Chrome|Chromium|CriOS|Edg|EdgA|EdgiOS|OPR|SamsungBrowser)\//.test(ua)) return 'chromium'
  if (/\bAppleWebKit\//.test(ua)) return 'webkit'
  return 'other'
}

/** A phone or a tablet. True when the user agent names one (`Mobi`, Android,
 *  iPhone, iPad, iPod); when the browser's own platform hint is Android or iOS
 *  (`navigator.userAgentData.platform`: Chrome on an Android tablet reports
 *  `mobile` false, and in desktop mode its user agent is Linux's); or when a
 *  Mac's user agent comes with more than one touch point (iPadOS Safari sends
 *  the Mac's user agent by default, and no Mac has a touch screen). Otherwise
 *  the browser's own hint, `navigator.userAgentData.mobile` (Chromium). Only
 *  the boolean reaches the record. Pure. */
export function mobileBrowser(
  ua: string,
  uaDataMobile?: boolean | null,
  uaDataPlatform?: string | null,
  maxTouchPoints?: number | null,
): boolean {
  if (/Mobi|Android|iPhone|iPad|iPod/.test(ua)) return true
  if (uaDataPlatform === 'Android' || uaDataPlatform === 'iOS') return true
  if (/Macintosh/.test(ua) && typeof maxTouchPoints === 'number' && maxTouchPoints > 1) return true
  return uaDataMobile === true
}

export const RC_CONNECT_LOG_TARGET = 'rc.connect'
/** Bump when `fields` changes shape, so a miner can tell records apart.
 *  2 (#3582): `build`. 3 (FR-135 R13): `painted_by`, `pick`, `rank`,
 *  `decodes`, `ua` and `mobile`. 4 (#5043): `stall`, `recreate`, `dc_bytes`
 *  and `dc_kf`, each optional: a v4 record is v3's plus those four, so a
 *  reader of v3 reads it unchanged. 5 (#5275): `ice_refused`, optional too. */
export const RC_CONNECT_RECORD_VERSION = 5
export const RC_CONNECT_UPLOAD_PATH = '/api/log/browser'
/** Well under the governor's 60/min per IP, and above anything the ladder
 *  can legitimately produce (its fastest steady state is one attempt per
 *  `RC_REQUEST_TIMEOUT_MS`, i.e. 15/min, and those are the records worth
 *  having; anything faster is a flap the first dozen already describe). */
export const RC_CONNECT_UPLOAD_MAX_PER_MIN = 12

const OBJECT_ID_HEX = /^[0-9a-f]{24}$/
/** The server's `rc:error` codes are snake_case tokens (`agent_offline`,
 *  `consent_denied`, …; `error_code()` in `crates/modules/remote/src/controller.rs`).
 *  Anything else that arrives in that slot is recorded as `other`: the
 *  record is timing metadata by SHAPE, not by trust in whoever filled the
 *  field, and a free-text code is the one place a URL or a token could ride in. */
const ERROR_CODE = /^[a-z0-9_]{1,64}$/

/** Canonical extended-JSON date — the shape `bson::DateTime` round-trips
 *  through `serde_json`, and the one the ingest route is locked to accept
 *  (`crates/modules/fleet/src/agent_log.rs`, `browser_connect_timing_record_parses`). */
export interface RcConnectExtJsonDate {
  $date: { $numberLong: string }
}

export interface RcConnectRecordFields {
  v: typeof RC_CONNECT_RECORD_VERSION
  outcome: RcConnectOutcome
  attempt: number
  after_drop: boolean
  hidden: boolean
  /** The first wait that never completed; `null` when the attempt painted. */
  stalled_at: RcConnectMark | null
  /** `marks.first_frame` when reached — the number AC4 needs a distribution of. */
  ttff_ms: number | null
  agent_id: string | null
  agent_org_id?: string
  error_code?: string
  /** #3582 — the build the page that connected runs, so a field read can tell
   *  a stale viewer from a bug directly; absent where the page has none (the
   *  dev server, a shell built before #3582). Compare with `/version.json`. */
  build?: string
  /** 3 — who painted the first frame (`dc` or `video`; records from pages
   *  before R13's second PR may hold `transform`); absent when nothing did. A
   *  `<video>` session has no first-frame mark, so its `video` rides the
   *  record that closes its attempt. */
  painted_by?: RcPaintedBy
  /** 3 — the row the attempt ran: `dc:<codec>:<chroma>` or `rtp:h264`. */
  pick?: string
  /** 3 — `one`, R13's rank (records from pages before R13's second PR may
   *  hold `legacy`). */
  rank?: RcRankArm
  /** 3 — this browser's twelve decode answers, W1-W7, M1-M4, then R: each
   *  `Y`, `N` or `U`. */
  decodes?: string
  /** 3 — the browser family; never the user-agent string or a version. */
  ua?: RcUaFamily
  /** 3 — a phone or a tablet. */
  mobile?: boolean
  /** 4 — the media watchdog's class of the attempt's stall at its last stalled
   *  tick: `decode` (bytes moving, the peer connected, `control` open) or
   *  `transport`; absent when it classed none, and where the classifier does
   *  not run (the RTP track, `roomler-rc-decode-recover=0`). */
  stall?: RcStallClass
  /** 4 — why the page ended an attempt that did not paint
   *  (`RC_RECREATE_REASONS`); absent on a paint and on a hang-up. */
  recreate?: RcRecreateReason
  /** 4 — the video bytes the data-channel decode worker had counted by the
   *  first frame or the attempt's end: exact at a first frame, and before one
   *  at most a watchdog tick behind; 0 when the path counted nothing, absent
   *  without a data-channel path. */
  dc_bytes?: number
  /** 4 — the whole key frames it had counted, both video channels summed;
   *  absent on an unframed session, which counts none. */
  dc_kf?: number
  /** 5 — the forms of the relay addresses this browser refused and the attempt
   *  went on without, as `turn?transport=udp`: never a host, never a
   *  credential. Absent when it took them all. */
  ice_refused?: string
  /** Absolute ms from the attempt's start, in wait order; an unreached mark
   *  is ABSENT, never zero. The per-step deltas are in `msg`. */
  marks: Partial<Record<RcConnectMark, number>>
}

export interface RcConnectLogLine {
  ts: RcConnectExtJsonDate
  level: 'INFO' | 'WARN'
  target: typeof RC_CONNECT_LOG_TARGET
  msg: string
  fields: RcConnectRecordFields
}

/** The body `POST /api/log/browser` takes (`BrowserLogBatchPayload`). */
export interface RcConnectUploadBody {
  tenant_id: string
  source: 'browser'
  session_id?: string
  lines: [RcConnectLogLine]
}

function hexOrNull(v: string | null | undefined): string | null {
  return v && OBJECT_ID_HEX.test(v) ? v : null
}

/**
 * Build the record for one finished attempt. Pure; `null` when there is no
 * tenant to file it under (nothing else is worth guessing about).
 *
 * The marks are copied in wait order and only when reached, so the record's
 * missing keys ARE the finding, the same way the console line's `<name>:—`
 * is — a miner asking "which step did the stalls die in" reads `stalled_at`
 * and never has to reconstruct it.
 */
export function buildConnectTimingUpload(
  t: RcConnectTiming,
  ctx: RcConnectUploadContext,
  nowMs: number = Date.now(),
): RcConnectUploadBody | null {
  const tenantId = hexOrNull(ctx.tenantId)
  if (!tenantId) return null
  const marks: Partial<Record<RcConnectMark, number>> = {}
  for (const m of RC_CONNECT_MARKS) {
    const at = t.marks[m]
    if (typeof at === 'number' && Number.isFinite(at)) marks[m] = Math.round(at)
  }
  const fields: RcConnectRecordFields = {
    v: RC_CONNECT_RECORD_VERSION,
    outcome: ctx.outcome,
    attempt: t.attempt,
    after_drop: t.afterDrop,
    hidden: t.hidden === true,
    stalled_at: firstMissingMark(t),
    ttff_ms: marks.first_frame ?? null,
    agent_id: hexOrNull(ctx.agentId),
    marks,
  }
  const agentOrg = hexOrNull(ctx.agentOrgId)
  if (agentOrg && agentOrg !== tenantId) fields.agent_org_id = agentOrg
  if (ctx.errorCode) fields.error_code = ERROR_CODE.test(ctx.errorCode) ? ctx.errorCode : 'other'
  // Hex by shape, like the ids: nothing else can ride in this slot.
  if (isBuildId(ctx.build)) fields.build = ctx.build
  // FR-135 R13 (v3): each by shape too, so no free text can ride in.
  if (ctx.paintedBy && PAINTED_BY.includes(ctx.paintedBy)) fields.painted_by = ctx.paintedBy
  if (ctx.pick && PICK.test(ctx.pick)) fields.pick = ctx.pick
  if (ctx.rank && RANK_ARMS.includes(ctx.rank)) fields.rank = ctx.rank
  if (ctx.decodes && DECODE_ANSWERS.test(ctx.decodes)) fields.decodes = ctx.decodes
  if (ctx.ua && UA_FAMILIES.includes(ctx.ua)) fields.ua = ctx.ua
  if (typeof ctx.mobile === 'boolean') fields.mobile = ctx.mobile
  // #5043 (v4): a word from its list, or a count, never free text.
  if (ctx.stallClass && STALL_CLASSES.includes(ctx.stallClass)) fields.stall = ctx.stallClass
  if (ctx.recreate && RECREATE_REASONS.includes(ctx.recreate)) fields.recreate = ctx.recreate
  if (isCount(ctx.dcBytes)) fields.dc_bytes = ctx.dcBytes
  if (isCount(ctx.dcKf)) fields.dc_kf = ctx.dcKf
  // #5275 (v5): by shape, so no address can ride in.
  if (ctx.iceRefused) fields.ice_refused = ICE_FORMS.test(ctx.iceRefused) ? ctx.iceRefused : 'other'
  const line: RcConnectLogLine = {
    ts: { $date: { $numberLong: String(Math.round(nowMs)) } },
    // An attempt that painted is information; one that did not is a warning
    // — the same split the console makes, so a level filter on either side
    // selects the same rows.
    level: ctx.outcome === 'first_frame' ? 'INFO' : 'WARN',
    target: RC_CONNECT_LOG_TARGET,
    msg: formatConnectTiming(t),
    fields,
  }
  const sessionId = hexOrNull(ctx.sessionId)
  return {
    tenant_id: tenantId,
    source: 'browser',
    ...(sessionId ? { session_id: sessionId } : {}),
    lines: [line],
  }
}

export interface RcConnectTimingUploader {
  /** Post one attempt's record. Never throws, never rejects, never blocks. */
  send(t: RcConnectTiming, ctx: RcConnectUploadContext): void
  /** Records handed to `fetch` so far — for tests and the console. */
  sentCount(): number
}

export interface RcConnectUploaderDeps {
  /** Injected for tests. Defaults to the global `fetch` at call time. */
  fetch?: (input: string, init: RequestInit) => Promise<unknown>
  now?: () => number
  maxPerMinute?: number
  /** #3582 — the page's build. Defaults to the shell's, read once here. */
  build?: string | null
}

/**
 * The fire-and-forget uploader. One instance per viewer composable.
 *
 * `keepalive: true` lets the POST outlive the page: the `closed` record of
 * an attempt the operator abandoned by closing the tab is otherwise the one
 * most likely to be lost, and it is also the one that says how long they
 * waited before giving up. `credentials: 'same-origin'` names what the
 * browser does anyway — the session cookie is the only credential, so a
 * signed-out tab gets a 401 that is swallowed like every other failure.
 */
export function createConnectTimingUploader(
  deps: RcConnectUploaderDeps = {},
): RcConnectTimingUploader {
  const now = deps.now ?? (() => Date.now())
  const maxPerMinute = deps.maxPerMinute ?? RC_CONNECT_UPLOAD_MAX_PER_MIN
  // A page's build never changes under it: the shell is read once.
  const build = deps.build !== undefined ? deps.build : pageBuildId()
  const sentAt: number[] = []
  let sent = 0

  function underCap(nowMs: number): boolean {
    for (;;) {
      const oldest = sentAt[0]
      if (oldest === undefined || nowMs - oldest < 60_000) break
      sentAt.shift()
    }
    if (sentAt.length >= maxPerMinute) return false
    sentAt.push(nowMs)
    return true
  }

  return {
    send(t, ctx) {
      try {
        const nowMs = now()
        const body = buildConnectTimingUpload(t, { ...ctx, build: ctx.build ?? build }, nowMs)
        if (!body) return
        if (!underCap(nowMs)) return
        const init: RequestInit = {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(body),
          keepalive: true,
          credentials: 'same-origin',
        }
        // Call the global unbound-free: `fetch` must be invoked as a plain
        // function of the global, not through a copied reference with a
        // foreign `this`, or some engines throw "Illegal invocation".
        const p = deps.fetch
          ? deps.fetch(RC_CONNECT_UPLOAD_PATH, init)
          : typeof globalThis.fetch === 'function'
            ? globalThis.fetch(RC_CONNECT_UPLOAD_PATH, init)
            : null
        if (!p) return
        sent += 1
        // Swallow BOTH settlements. A rejected promise with no handler is an
        // unhandled-rejection console error on some browsers, which is the
        // closest thing to "affecting the session" a background POST can do.
        void Promise.resolve(p).then(
          () => undefined,
          () => undefined,
        )
      } catch {
        /* never let a diagnostic reach the session */
      }
    },
    sentCount() {
      return sent
    },
  }
}
