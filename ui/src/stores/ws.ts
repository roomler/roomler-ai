// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
import { defineStore } from 'pinia'
import { onScopeDispose, ref, watch } from 'vue'
import { useAuthStore } from './auth'
import { useRoomStore } from './rooms'
import { useMessageStore } from './messages'
import { useNotificationStore } from './notification'
import { useTaskStore } from './tasks'
import { useConferenceStore } from './conference'
import { useTenantStore } from './tenant'
import { useOrgBadgesStore } from './orgBadges'
import { useAgentStore } from './agents'
import { useDeviceStore } from './devices'
import type { SleepView } from '@/utils/devicePresence'
import { useSnackbar } from '@/composables/useSnackbar'
import { onSessionEnded } from '@/api/session'
import { callEndedByPlanMessage, callEndingSoonMessage } from '@/utils/meetingCap'

type WsStatus = 'disconnected' | 'connecting' | 'connected'

// eslint-disable-next-line @typescript-eslint/no-explicit-any
type MediaMessageHandler = (data: any) => void

// FR-162 P2 — the line a pod sends a page whose seat it ended, and the code of
// the close that follows it. The line can be a socket's first frame.
const SEAT_ENDED_LINE = 'socket:seat_ended'
const SEAT_ENDED_CLOSE = 4030

/**
 * FR-162 P2 — this page's name, sent as `page=` on every dial, so the pod
 * gives each page one seat and a page's newest socket takes the seat its older
 * ones held. Made once per page load, in memory only: a duplicated tab copies
 * session storage, and no two pages may share an id. 22 characters of base64url.
 */
const PAGE_ID = newPageId()

function newPageId(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16))
  let bin = ''
  for (const b of bytes) bin += String.fromCharCode(b)
  return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '')
}

/**
 * The page's own `ping` period on its socket: the server's Ping period on the
 * same socket (`USER_SOCKET_PING_EVERY`, `crates/core/src/ws/writer.rs`). The
 * server answers each with a `pong` (`crates/api/src/ws/handler.rs`, `"ping"`).
 */
export const WS_PING_EVERY_MS = 30_000

/**
 * #5041 — how long the page's own periodic `ping`, sent while in view, waits
 * for ANY frame from the server before the page takes the socket's downward
 * leg for dead, ends the socket and dials again.
 *
 * The server holds the upward leg: it ends a socket that has sent it no frame
 * for three of its periods (`USER_SOCKET_SILENT_PERIODS`), and the page's own
 * ping keeps that from ever firing. Until #5041 nothing held the other
 * direction, so a socket that carried the page's frames up and delivered none
 * down stayed open for as long as the page pinged (12-14: 18 remote-control
 * requests went up one such socket in three minutes, and none was answered).
 *
 * The deadline is a round trip, not the downward leg alone. The server makes
 * the `pong` in its read loop, behind any upward frame it is still handling (a
 * request whose handler waits on the database). Its own 30 s send deadline
 * (`USER_SOCKET_SEND_DEADLINE`) ends when the pod's socket takes the frame, and
 * the pod's and the ingress's buffers and a slow link come after that. A
 * healthy socket can therefore take past one period: a large frame ahead of
 * the `pong` on a slow link, or TCP's backoff after a mobile outage. Two
 * periods give the check nobody waits on that slack, near the agent's own 80 s,
 * because a redial costs the page a resync and its call a rejoin. A dead leg is
 * found within three periods of going dead.
 */
export const WS_DOWNWARD_DEADLINE_MS = 2 * WS_PING_EVERY_MS

/**
 * #5041 — the deadline of a `ping` that someone waits on: a feature that waited
 * on the server in vain (`checkDownward`, as the remote-control request's 4 s
 * bound does), and a page coming back into view. One period: a person waits
 * on it, and the server's own send deadline is the same 30 s. It tightens a
 * periodic ping's question that is due later; it never loosens one.
 */
export const WS_DOWNWARD_ASKED_DEADLINE_MS = WS_PING_EVERY_MS

/**
 * #5049 — how long a socket that has opened waits for the server's `connected`
 * frame before the page takes it for dead, ends it and dials again (after
 * {@link WS_DOWNWARD_REDIAL_JITTER_MS}). The page pings only once it has that
 * frame, so before it no ping's deadline runs, and a socket that opened and
 * delivered nothing down kept the page `connecting` for as long as its TCP
 * connection lived.
 *
 * Counted from the open, because everything before it (the session check, the
 * tenant pick, the socket budget) is the handshake's. Since #5053 nothing
 * between the open and the frame waits on the database: the analytics row and
 * the display-name read run beside the socket, and the frame is the first on
 * the writer's queue, under the server's 30 s send deadline
 * (`crates/api/src/ws/handler.rs`). A server from before #5053 wrote the row
 * ahead of the frame. A database with no primary held it to the driver's
 * server selection, 30 s (the connection string sets none), so the frame came
 * just after this wait, every time, and a write the database took and never
 * answered held the frame for as long as that lasted. So the wait grows, for
 * such a server and for whatever else holds a frame: each socket in a row
 * that missed its frame makes the next wait twice as long, up to
 * {@link WS_CONNECTED_DEADLINE_MAX_MS} ({@link connectedDeadlineMs}), and any
 * `connected` frame starts the count again.
 *
 * One period, as for a ping someone waits on: a person waits on this frame
 * (the page shows itself connecting, and a remote-control request waits for
 * it), and no ask can come due sooner, so `checkDownward` has nothing to
 * tighten before it. It is the same redial rate as an asked ping's, so the
 * pages of a pod that opens sockets and answers none dial once a period each
 * at first, and less often for every frame they miss, never faster.
 */
export const WS_CONNECTED_DEADLINE_MS = WS_PING_EVERY_MS

/**
 * #5049 — the longest an open socket waits for its `connected` frame: four
 * periods, the wait once two sockets in a row have missed theirs.
 *
 * Above every bound a server from before #5053 has on the frame, with room to
 * spare. Server selection is 30 s, and a write the driver retries makes two
 * selections, so about 60 s and the row's own time. The second wait (60 s)
 * already leaves a frame held by one selection 30 s in hand. The cap is twice
 * the retried write's bound, so no server bound lands on it.
 *
 * Kept this low because a page whose frame will never come on this socket (a
 * write that is never answered) is ended only at the cap: back from the fault,
 * a page dials again within the cap and the jitter.
 */
export const WS_CONNECTED_DEADLINE_MAX_MS = 4 * WS_CONNECTED_DEADLINE_MS

/**
 * #5049 — how long a socket waits for its `connected` frame after `misses`
 * sockets in a row ended without one: {@link WS_CONNECTED_DEADLINE_MS}, then
 * twice the last, up to {@link WS_CONNECTED_DEADLINE_MAX_MS}. 30 s, 60 s,
 * 120 s, 120 s, …
 *
 * #5052 — and how long a dial waits for its open, by the same count: a dial
 * the page ended unopened is a socket that brought no `connected` frame too.
 * Before the upgrade's answer the server waits only on the tenant read, and
 * gives it up at 20 s with a 503 (`TENANT_READ_WITHIN`, #5071), inside the first
 * wait. What this ends is a dial that no server answers: a pod that is stuck, or
 * a box on the way that takes the request and forwards nothing back.
 * TCP and TLS take a healthy link seconds. Chromium fails a handshake only
 * after 240 s, Firefox after 20 s (its close then redials in 3 s, uncounted),
 * and the pod's nginx waits a day (`files/nginx-pod.conf`, `location /ws`).
 * The same steps as the frame's, for the same reasons: an answer that comes
 * a little past one wait opens the second dial, and the pages of a pod that answers
 * no dial dial less often for every one they miss.
 */
export function connectedDeadlineMs(misses: number): number {
  return Math.min(WS_CONNECTED_DEADLINE_MS * 2 ** Math.max(0, misses), WS_CONNECTED_DEADLINE_MAX_MS)
}

/**
 * #5041 — the redial after a dead downward leg waits a random 0 to this long.
 * A pod that stalls holds back every page's `pong` at once, and the pages
 * would otherwise all dial again in one wave, each with its refetches,
 * hashed by its tenant key back onto that same pod.
 */
export const WS_DOWNWARD_REDIAL_JITTER_MS = 2_000

/**
 * #5041 — the per-browser kill switch for {@link WS_DOWNWARD_DEADLINE_MS}, and
 * (#5049) for {@link WS_CONNECTED_DEADLINE_MS}, and (#5052) for a dial's wait
 * for its open:
 * `localStorage.setItem('roomler-ws-downward-liveness', '0')`, then reload or
 * let the socket dial again. The page still pings every period, no ping is
 * held to a deadline, an open socket waits for its `connected` frame for as
 * long as it lives, and a dial waits for its open until the browser fails it,
 * as before #5041. Anything else, no value, or storage that cannot be read
 * leaves the rule on. Read at every dial.
 */
export const WS_DOWNWARD_LIVENESS_KEY = 'roomler-ws-downward-liveness'

export function downwardLivenessOn(): boolean {
  try {
    return (globalThis.localStorage?.getItem(WS_DOWNWARD_LIVENESS_KEY) ?? '').trim() !== '0'
  } catch {
    return true
  }
}

/** #5041 — a hidden page's timers are throttled, so only a page in view is held
 *  to the deadline. A document that cannot say counts as in view. */
function pageInView(): boolean {
  return typeof document === 'undefined' || document.visibilityState !== 'hidden'
}

export const useWsStore = defineStore('ws', () => {
  const status = ref<WsStatus>('disconnected')
  // Server-minted id of THIS WebSocket connection (from the `connected`
  // frame). Scopes call sessions per connection (call/join + call/leave
  // bodies) so the same user can be in a call from several browsers.
  // Re-minted on every redial — always read the current value at call time.
  const connectionId = ref<string | null>(null)
  // FR-162 P2 — the pod ended this page's seat (the line, or a close with its
  // code): this person has more pages open than it keeps connected. A parked
  // page dials by no path of its own until it comes into view again or its
  // person presses the notice's button (`resume`). Dialing by itself, it would
  // end another page's seat, and that page's dial would end this one's.
  const parked = ref(false)
  let socket: WebSocket | null = null
  let pingInterval: ReturnType<typeof setInterval> | null = null
  let reconnectTimeout: ReturnType<typeof setTimeout> | null = null
  // #5041 — the ping the page is waiting on an answer to: its deadline. Set
  // when a ping goes out in view, cleared by any frame from the server, by the
  // page leaving view, and with the socket. At most one: the one due first
  // decides (`downwardDueAt`, wall ms).
  let downwardDeadline: ReturnType<typeof setTimeout> | null = null
  let downwardDueAt = 0
  // #5049 — the open socket's wait for its `connected` frame: its deadline. Set
  // at the open while the page is in view (or when the page comes back into
  // view before the frame), cleared by the frame, by the page leaving view, and
  // with the socket.
  let connectedDeadline: ReturnType<typeof setTimeout> | null = null
  // #5052 — the dial's wait for its open: its deadline. Set at the dial while
  // the page is in view (or when the page comes back into view before the
  // open), cleared by the open, by the page leaving view, and with the socket.
  // It and `connectedDeadline` never both run: this one goes at the open, and
  // that one is set only on an open socket.
  let openDeadline: ReturnType<typeof setTimeout> | null = null
  // #5049 — the sockets in a row the page ended for no `connected` frame: the
  // next one waits `connectedDeadlineMs(connectedMisses)`, and (#5052) its dial
  // waits as long for the open. A dial the page ended unopened counts: it
  // brought no frame either. Any `connected` frame, and a sign-out, set it
  // back to 0.
  let connectedMisses = 0
  // #5041 — the kill switch, as read at this socket's dial.
  let downwardOn = true
  // #5041 — the page's visibility listener, while a socket is live.
  let watchingVisibility = false

  // Pending one-shot message waiters (resolve on first matching message)
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const pendingWaiters = new Map<string, { resolve: (data: any) => void; reject: (err: Error) => void; heard?: Error }>()

  // Persistent media message handlers
  const mediaHandlers = new Map<string, MediaMessageHandler>()

  // Remote-control message handlers — rc:* messages use a `t` discriminator
  // instead of the `{type, data}` envelope, so they get their own channel.
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  type RcHandler = (msg: any) => void
  // Multi-user P3: MULTI-subscriber per rc:* type. This was
  // one-handler-per-type — a second mounted RC surface (a device modal
  // over the RC page, two composable instances after an HMR remount)
  // silently CLOBBERED the first's handlers, and its unmount cleanup then
  // deleted the survivor's. Each subscriber now gets its own slot and an
  // unsubscribe that removes only itself; per-session demux stays in the
  // subscribers (`sessionGateAllows` in useRemoteControl).
  const rcHandlers = new Map<string, Set<RcHandler>>()

  // S6 — tenant-affinity key. Carried as `tid=` on the WS URL so the
  // front load-balancer hashes this connection onto the pod that owns
  // the active tenant (rc-hub / tunnel-hub / mediasoup are pod-local).
  // The server validates membership; other-tenant notifications still
  // arrive via the Redis fan-out, so a multi-tenant user loses nothing.
  let affinityTid: string | null = null
  // The affinity the LIVE socket was actually dialed with. `affinityTid`
  // can move ahead of it (lazy affinity — org switches don't redial);
  // placement-critical flows (rc pre-flight) compare against THIS.
  let dialedTid: string | null = null
  // Whether a session has ever been dialed on this store. Replaces the old
  // `lastToken`: the credential is a cookie now, so there is no token to hold
  // — but `forceRedial` still needs to know there is something to redial.
  let dialedOnce = false
  // True once a socket has had its `connected` frame — a later one is a
  // RE-connect and the shell must resync state that WS pushes would have
  // delivered meanwhile. FR-162 P2: a park sets it too (see `park`).
  let hadConnection = false

  /**
   * The affinity key an about-to-happen dial should carry. Resolution:
   * app-set affinity (active org of THIS tab; also how the rc
   * pre-flight pins a cross-org agent's tenant over the page URL) →
   * URL path (synchronously correct before the router/pinia boot —
   * THE deep-link fix: the first dial used to go out key-less and hash
   * on client IP, landing tenants on the wrong pod 50% of the time) →
   * persisted last tenant (may be a sibling tab's org — harmless, the
   * rc pre-flight corrects).
   */
  function effectiveTid(): string | null {
    if (affinityTid) return affinityTid
    const fromPath = (location.pathname ?? '').match(/^\/tenant\/([0-9a-f]{24})\b/)?.[1]
    if (fromPath) return fromPath
    try {
      return globalThis.localStorage?.getItem('roomler-current-tenant') ?? null
    } catch {
      return null
    }
  }

  /**
   * The handshake carries NO credential in the URL.
   *
   * The browser attaches the `access_token` session cookie automatically —
   * it is `HttpOnly` and set by login / OAuth / refresh, and the server reads
   * it on the upgrade (see `ws::handler::session_cookie`). A query string is
   * written to every access log it passes through and kept in browser history,
   * and a socket that reconnects every few seconds wrote a live 7-day
   * credential to disk each time.
   *
   * Dev connects straight to the API port to bypass the Vite proxy, which does
   * not relay WS frames. That is a different PORT, not a different host, and
   * cookies ignore ports — so the session cookie is sent there too. The
   * server's origin check compares against `app.frontend_url`, which must
   * therefore name the Vite origin in dev.
   */
  function wsUrl(tid: string | null): string {
    const protocol = location.protocol === 'https:' ? 'wss:' : 'ws:'
    const wsHost = import.meta.env.DEV ? 'localhost:5001' : location.host
    // FR-162 P2 — every dial names this page (`PAGE_ID`).
    const query = tid ? `?tid=${tid}&page=${PAGE_ID}` : `?page=${PAGE_ID}`
    return `${protocol}//${wsHost}/ws${query}`
  }

  /**
   * Set (or clear) the tenant-affinity key — LAZILY. The next natural
   * dial (drop-reconnect, forceRedial) carries it; nothing on this
   * socket is placement-critical outside the rc pre-flight, which does
   * its own compare-and-redial against `dialedTid`. Eagerly redialing
   * here (the pre-lazy behavior) killed live rc sessions and conference
   * calls on every org switch, and cross-org pushes ride the Redis
   * fan-out regardless of which pod holds the socket.
   */
  function setTenantAffinity(tid: string | null) {
    affinityTid = tid
  }

  /** The affinity key the LIVE socket was dialed with (null = key-less). */
  function getDialedTid(): string | null {
    return dialedTid
  }

  /**
   * C-2 — immediate redial with the CURRENT affinity, even when the tid
   * didn't change. The rehome path needs this: after a server roll a
   * socket can sit PARKED on a pod the LB no longer maps this tenant to —
   * the affinity value is right, the placement is wrong, and only a fresh
   * dial re-hashes it. No-op when no socket is live.
   */
  function forceRedial() {
    // FR-162 P2 — a parked page dials only when its person comes back to it.
    if (parked.value) return
    if (socket && socket.readyState <= WebSocket.OPEN && dialedOnce) {
      const old = socket
      // Intentional: every handler off (#5061), so no 3 s redial races ours.
      old.onopen = null
      old.onclose = null
      old.onmessage = null
      old.onerror = null
      socket = null
      cleanup()
      // #5302 — the old socket's id goes with it, as at every other close: who
      // needs an id waits for the new one (`waitForConnectionId`).
      connectionId.value = null
      try {
        old.close()
      } catch {
        /* ignore */
      }
      connect()
    }
  }

  /**
   * Open the socket. Takes no credential: the session cookie is the
   * credential, and the browser attaches it to a same-site handshake.
   */
  function connect() {
    // FR-162 P2 — no caller dials a parked page: it waits for its person.
    if (parked.value) return
    if (socket && socket.readyState <= WebSocket.OPEN) return

    status.value = 'connecting'
    dialedOnce = true
    dialedTid = effectiveTid()
    // #5041 — the kill switch is read at every dial.
    downwardOn = downwardLivenessOn()
    watchVisibility()
    socket = new WebSocket(wsUrl(dialedTid))
    const dialed = socket
    // #5052 — the dial waits for its open, as the open waits for its frame.
    awaitOpen(dialed)

    // FR-162 P2 — the socket's open is not the page's connection: the pod
    // can answer an open socket with the seat-ended line instead of
    // `connected`. The page is connected at the `connected` frame
    // (`markConnected`), so a dial that is told sets nothing off on the page.
    // #5049 — and the open starts the wait for that frame, (#5052) in place of
    // the dial's wait for the open.
    socket.onopen = () => opened(dialed)

    socket.onmessage = (event) => {
      // #5041 — any frame from the server, whatever it holds, answers the
      // ping the page is waiting on: the socket's downward leg delivers.
      if (socket === dialed) heardDown()
      try {
        const msg = JSON.parse(event.data)
        if (msg.type?.startsWith('media:') || msg.type === 'connected') {
          console.log('[WS] received:', msg.type)
        }
        if (msg.type === SEAT_ENDED_LINE) {
          seatEnded(dialed)
          return
        }
        if (msg.type === 'connected') {
          // The id first: whoever reacts to 'connected' reads this socket's.
          if (typeof msg.connection_id === 'string') {
            connectionId.value = msg.connection_id
          }
          markConnected()
        }
        // rc:* messages use the flat `{t, ...}` shape from the signalling
        // protocol and don't go through the main dispatch.
        if (typeof msg.t === 'string' && msg.t.startsWith('rc:')) {
          const hs = rcHandlers.get(msg.t)
          if (hs) {
            // Snapshot: a handler may (un)subscribe during dispatch.
            for (const h of [...hs]) h(msg)
          }
          return
        }
        handleMessage(msg)
      } catch {
        // ignore malformed messages
      }
    }

    socket.onclose = (ev?: CloseEvent) => {
      // #5070 — the late close of a socket the store has let go of says nothing.
      if (socket !== dialed) return
      cleanup()
      status.value = 'disconnected'
      connectionId.value = null
      // FR-162 P2 — the close code parks the page as the line does.
      if (ev?.code === SEAT_ENDED_CLOSE) park()
      // A parked page arms no redial.
      if (parked.value) return
      reconnectTimeout = setTimeout(() => connect(), 3000)
    }

    socket.onerror = () => {
      if (socket === dialed) dialed.close()
    }
  }

  /**
   * The server's `connected` frame, every accepted socket's first: the page is
   * connected from here. Once per socket, so the ping runs once.
   */
  function markConnected() {
    // #5049 — the frame the open was waiting for: the next socket waits one
    // period again.
    stopAwaitingConnected()
    connectedMisses = 0
    if (status.value === 'connected') return
    status.value = 'connected'
    // Anything that arrived while the socket was down is lost — let the
    // shell (AppLayout) refetch rooms/unread/current messages on re-open.
    if (hadConnection) {
      window.dispatchEvent(new CustomEvent('ws:reconnected'))
    }
    hadConnection = true
    if (pingInterval === null) {
      pingInterval = setInterval(() => {
        if (socket) ping(socket, WS_DOWNWARD_DEADLINE_MS)
      }, WS_PING_EVERY_MS)
    }
  }

  /**
   * The page's `ping` on `sock`. It keeps the server's receive deadline from
   * ending the socket, and (#5041) while the page is in view it is a question:
   * some frame from the server must follow it within `deadlineMs`
   * ({@link WS_DOWNWARD_DEADLINE_MS} for the periodic ping,
   * {@link WS_DOWNWARD_ASKED_DEADLINE_MS} for one someone waits on), or the
   * socket is taken for dead. A question already out that is due no later
   * decides, and the ping asks nothing new.
   */
  function ping(sock: WebSocket, deadlineMs: number) {
    if (sock.readyState !== WebSocket.OPEN) return
    sock.send(JSON.stringify({ type: 'ping' }))
    if (!downwardOn || !pageInView()) return
    const due = Date.now() + deadlineMs
    if (downwardDeadline !== null) {
      if (downwardDueAt <= due) return
      clearTimeout(downwardDeadline)
    }
    downwardDueAt = due
    downwardDeadline = setTimeout(() => {
      downwardDeadline = null
      downwardDead(sock, deadlineMs)
    }, deadlineMs)
  }

  /** #5041 — a frame from the server arrived: the ping waiting on one is answered. */
  function heardDown() {
    if (downwardDeadline !== null) {
      clearTimeout(downwardDeadline)
      downwardDeadline = null
    }
  }

  /**
   * #5041 — `sock` took the page's ping up and brought nothing back within the
   * deadline: the round trip is dead, which this pod's own answer can tell (a
   * mobile link that stalls one way, a stale NAT or proxy leg on this flow, a
   * writer that sends nothing). A reply lost before it reaches this pod is not
   * among them: the `pong` is this pod's own, so such a socket answers every
   * ping. End the socket and dial again, as `forceRedial` does, after a random
   * wait of up to {@link WS_DOWNWARD_REDIAL_JITTER_MS}. The new socket's
   * `connected` frame is a re-connect for the shell (`ws:reconnected`), which
   * fetches again what no push could bring. Every feature that waits on the
   * socket sees it go and come back, and a call rejoins on it. The close goes
   * up the leg that still works, so the server lets go of what the dead socket
   * held at once (a remote-control session it made for this page and could not
   * answer into ends at the close, not 30 s later). Never for a page out of
   * view: a hidden page's timers are throttled, and its question was dropped
   * when it left.
   */
  function downwardDead(sock: WebSocket, deadlineMs: number) {
    if (socket !== sock || parked.value || !pageInView()) return
    console.warn(
      `[WS] no frame from the server within ${deadlineMs / 1000} s of a ping: this socket delivers nothing to the page (#5041). Ending it and dialing again`,
    )
    redialDead(sock)
  }

  /** #5041 — the end and the jittered redial {@link downwardDead} describes.
   *  #5049's {@link connectedLate} ends a socket the same way, and so does
   *  #5052's {@link openLate} a dial that never opened: every handler off
   *  first, its open's too, so nothing the socket does after reaches the page. */
  function redialDead(sock: WebSocket) {
    sock.onopen = null
    sock.onclose = null
    sock.onmessage = null
    sock.onerror = null
    socket = null
    cleanup()
    connectionId.value = null
    status.value = 'connecting'
    try {
      sock.close()
    } catch {
      /* ignore */
    }
    // `cleanup`, `park` and `disconnect` clear this wait, as they clear the
    // close's own redial.
    reconnectTimeout = setTimeout(() => {
      reconnectTimeout = null
      connect()
    }, Math.random() * WS_DOWNWARD_REDIAL_JITTER_MS)
  }

  /**
   * #5052 — `sock` has been dialed: hold it to its open for
   * {@link connectedDeadlineMs} of the misses in a row, the wait its frame
   * would get. A dial whose upgrade is never answered stays `CONNECTING`, with
   * no open and no close, and the WebSocket API gives the page no timeout of
   * its own. Only the socket the store holds, only while it is still dialing,
   * only while the page is in view (a hidden page's timers are throttled),
   * only under the switch, and once: a wait already out decides.
   */
  function awaitOpen(sock: WebSocket) {
    if (!downwardOn || !pageInView() || openDeadline !== null) return
    if (socket !== sock || sock.readyState !== WebSocket.CONNECTING) return
    const waitMs = connectedDeadlineMs(connectedMisses)
    openDeadline = setTimeout(() => {
      openDeadline = null
      openLate(sock, waitMs)
    }, waitMs)
  }

  /** #5052 — the dial opened, the page left view, or the socket went: the
   *  dial's wait is over. */
  function stopAwaitingOpen() {
    if (openDeadline !== null) {
      clearTimeout(openDeadline)
      openDeadline = null
    }
  }

  /**
   * `sock`'s open: (#5052) the dial's wait is over, and (#5049) the wait for
   * the `connected` frame starts from here. Only for the socket the store
   * holds: every close the page makes of a dial takes its open handler off
   * first (#5061), and this check is a second lock: a late open touches nothing.
   */
  function opened(sock: WebSocket) {
    if (socket !== sock) return
    stopAwaitingOpen()
    awaitConnected(sock)
  }

  /**
   * #5052 — `sock` did not open within its wait, `waitMs`: the upgrade went out
   * and no answer came (a pod that is stuck, whose own 20 s bound never ran, or
   * a proxy that takes the request and forwards nothing back). The page is not
   * connected on it, so nothing on the page waits on it but the page's own
   * connection. End it with its handlers off and dial again, as
   * {@link connectedLate} does an open socket that brought no frame: after the
   * same jitter, and with the next socket's waits doubled, up to
   * {@link WS_CONNECTED_DEADLINE_MAX_MS}. Never for a page out of view.
   */
  function openLate(sock: WebSocket, waitMs: number) {
    if (socket !== sock || parked.value || !pageInView()) return
    connectedMisses += 1
    console.warn(
      `[WS] the dial was not answered within ${waitMs / 1000} s: the socket never opened (#5052). Ending it and dialing again; the next socket waits ${connectedDeadlineMs(connectedMisses) / 1000} s`,
    )
    redialDead(sock)
  }

  /**
   * #5049 — `sock` has opened: hold it to its `connected` frame for
   * {@link WS_CONNECTED_DEADLINE_MS}, or longer after sockets in a row that
   * missed theirs ({@link connectedDeadlineMs}). Only the socket the store
   * holds, only while the page is in view (a hidden page's timers are
   * throttled, as for a ping), only under the switch, and once: a wait already
   * out decides.
   */
  function awaitConnected(sock: WebSocket) {
    if (!downwardOn || !pageInView() || connectedDeadline !== null) return
    if (socket !== sock || sock.readyState !== WebSocket.OPEN || status.value === 'connected') return
    const waitMs = connectedDeadlineMs(connectedMisses)
    connectedDeadline = setTimeout(() => {
      connectedDeadline = null
      connectedLate(sock, waitMs)
    }, waitMs)
  }

  /** #5049 — the `connected` frame came, the page left view, or the socket
   *  went: the open's wait is over. */
  function stopAwaitingConnected() {
    if (connectedDeadline !== null) {
      clearTimeout(connectedDeadline)
      connectedDeadline = null
    }
  }

  /**
   * #5049 — `sock` opened and brought no `connected` frame within its wait,
   * `waitMs`: the server took the dial, and nothing of what it writes reaches
   * the page (a pod that stalls behind its open, a leg that delivers nothing
   * down from the start, a database that holds the server's row ahead of the
   * frame). The page is not connected on it, so nothing on the page waits on it
   * but the page's own connection. End it and dial again as
   * {@link downwardDead} does, after the same jitter, and give the next socket
   * twice the wait, up to {@link WS_CONNECTED_DEADLINE_MAX_MS}: a frame the
   * server holds for as long as this wait then still reaches the page. The
   * socket that connects next is a re-connect for the shell only if the page
   * had been connected before. Never for a page out of view.
   */
  function connectedLate(sock: WebSocket, waitMs: number) {
    if (socket !== sock || parked.value || !pageInView()) return
    connectedMisses += 1
    console.warn(
      `[WS] no \`connected\` frame from the server within ${waitMs / 1000} s of the socket's open: this socket delivers nothing to the page (#5049). Ending it and dialing again; the next socket waits ${connectedDeadlineMs(connectedMisses) / 1000} s`,
    )
    redialDead(sock)
  }

  /**
   * #5041 — a feature that waited on the server in vain (a remote-control
   * request no answer followed) asks whether the socket still delivers: a ping
   * now, held to {@link WS_DOWNWARD_ASKED_DEADLINE_MS}. A question already out
   * that is due by then decides, and nothing more is sent; a periodic ping's
   * question due later is tightened to it. Nothing on a socket that is not
   * connected, on a page out of view, or under the kill switch. #5049: before
   * its `connected` frame a socket is already waiting on the server from its
   * open ({@link awaitConnected}). That wait is one period, as long as this
   * question, so the ask adds nothing. After sockets in a row that missed their
   * frame it is longer, and a new socket would meet the same held server, so
   * the ask still adds nothing. #5052: the same holds before the open, where
   * the dial is already waiting on the server from the dial ({@link awaitOpen}).
   */
  function checkDownward() {
    if (!downwardOn || status.value !== 'connected') return
    if (!socket || socket.readyState !== WebSocket.OPEN || !pageInView()) return
    if (downwardDeadline !== null && downwardDueAt <= Date.now() + WS_DOWNWARD_ASKED_DEADLINE_MS) return
    ping(socket, WS_DOWNWARD_ASKED_DEADLINE_MS)
  }

  /**
   * #5041 — a page leaving view drops the question it was waiting on, so a
   * throttled or frozen page is never judged by a timer that ran late. Back in
   * view it asks at once: a phone that comes back from the background with a
   * dead socket dials again within one deadline, not when its TCP gives up.
   * #5049: a socket still waiting for its `connected` frame drops that wait
   * too, and back in view waits its whole wait again from then. #5052: so does
   * a dial still waiting for its open.
   */
  function onVisibility() {
    if (!pageInView()) {
      heardDown()
      stopAwaitingOpen()
      stopAwaitingConnected()
      return
    }
    if (socket) {
      awaitOpen(socket)
      awaitConnected(socket)
    }
    checkDownward()
  }

  function watchVisibility() {
    if (watchingVisibility || typeof document === 'undefined') return
    document.addEventListener('visibilitychange', onVisibility)
    watchingVisibility = true
  }

  function unwatchVisibility() {
    if (!watchingVisibility || typeof document === 'undefined') return
    document.removeEventListener('visibilitychange', onVisibility)
    watchingVisibility = false
  }

  /**
   * FR-162 P2 — the seat-ended line on `told`. The pod closes the socket
   * with 4030 next, and the page closes it as well, its handlers off first:
   * nothing more of it is read, its close arms nothing, and it ends even if
   * the pod's close does not reach the page.
   */
  function seatEnded(told: WebSocket) {
    if (socket !== told) return
    told.onclose = null
    told.onmessage = null
    told.onerror = null
    socket = null
    park()
    try {
      told.close()
    } catch {
      /* ignore */
    }
  }

  /**
   * FR-162 P2 — wait for the person: no redial timer, and `connect` and
   * `forceRedial` do nothing until `resume`. The next `connected` frame is a
   * re-connect for the shell even on a page told at its first dial: what the
   * page shows was fetched before the park, and no push reached it since.
   */
  function park() {
    console.info('[WS] seat ended (FR-162): this page waits until it is shown again or Reconnect is pressed')
    parked.value = true
    cleanup()
    status.value = 'disconnected'
    connectionId.value = null
    hadConnection = true
    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', onPageShown)
    }
  }

  function unpark() {
    parked.value = false
    if (typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', onPageShown)
    }
  }

  /** FR-162 P2 — a parked page that comes into view again dials once. */
  function onPageShown() {
    if (document.visibilityState === 'visible') resume()
  }

  /**
   * FR-162 P2 — leave the parked state and dial once: the notice's button, or
   * the page coming into view again. Nothing on a page that is not parked.
   */
  function resume() {
    if (!parked.value) return
    unpark()
    connect()
  }

  function handleMessage(msg: { type: string; data?: unknown }) {
    const roomStore = useRoomStore()
    const messageStore = useMessageStore()
    const notificationStore = useNotificationStore()
    const taskStore = useTaskStore()

    // Check pending waiters first
    const waiter = pendingWaiters.get(msg.type)
    if (waiter) {
      pendingWaiters.delete(msg.type)
      waiter.resolve(msg.data)
      return
    }

    // Check persistent media handlers
    const handler = mediaHandlers.get(msg.type)
    if (handler) {
      handler(msg.data)
      return
    }

    switch (msg.type) {
      case 'message:create': {
        const msgData = msg.data as { room_id?: string; author_id?: string; tenant_id?: string }
        const selfId = useAuthStore().user?.id
        const isOwn = !!selfId && msgData.author_id === selfId
        // P4 — cross-org routing: an event for an org this UI is NOT showing
        // feeds the org-switcher badge store. Pre-P4 it fell through into the
        // ACTIVE org's stores, inflating totalUnread with phantom room keys
        // the sidebar could never render or navigate to.
        const activeTid = useTenantStore().current?.id
        if (msgData.tenant_id && activeTid && msgData.tenant_id !== activeTid) {
          if (!isOwn) useOrgBadgesStore().noteForeignMessage(msgData.tenant_id)
          break
        }
        messageStore.addMessageFromWs(msg.data as never)
        // Increment unread count if no page shows this room now — but
        // NEVER for the user's own messages: since 2026-08-04 the server
        // broadcasts to ALL members including the sender (so their other
        // browsers get realtime), and a self-echo must not inflate badges.
        // #4395 — asks the room a page shows (`shownRoomId`), not `current`:
        // that keeps naming the last opened room after its page is left.
        if (msgData.room_id && !isOwn && roomStore.shownRoomId !== msgData.room_id) {
          roomStore.incrementUnread(msgData.room_id)
        }
        break
      }
      case 'message:update':
        messageStore.updateMessageFromWs(msg.data as never)
        break
      case 'message:delete':
        messageStore.removeMessageFromWs(msg.data as never)
        break
      case 'message:reaction':
        messageStore.handleReactionFromWs(msg.data as never)
        break
      case 'message:pin':
      case 'message:unpin':
        messageStore.pinFromWs(msg.data as never)
        break
      case 'task:update':
        taskStore.updateFromWs(msg.data as never)
        break
      case 'notification:new': {
        // The bell is user-scoped (cross-org), so the row always lands there;
        // a non-active-org notification ADDITIONALLY bumps that org's badge.
        notificationStore.addFromWs(msg.data as never)
        const nData = msg.data as { tenant_id?: string; notification_type?: string }
        const activeNotifTid = useTenantStore().current?.id
        if (nData.tenant_id && activeNotifTid && nData.tenant_id !== activeNotifTid) {
          useOrgBadgesStore().noteForeignNotification(nData.tenant_id, nData.notification_type)
        }
        break
      }
      case 'notification:unread_count': {
        const ncData = msg.data as { count: number }
        notificationStore.setUnreadCount(ncData.count)
        break
      }
      case 'device:presence': {
        // P4 — realtime device transitions. Active org → patch the agents
        // store in place; any other org → attention marker on its switcher
        // row. Replaces most of the 30 s presence poll (a slow poll stays
        // as belt).
        const dp = msg.data as {
          tenant_id?: string
          // FR-55 P4 — `sleep` rides an offline row whose device announced
          // a sleep (`crates/modules/fleet/src/presence.rs`).
          agents?: Array<{
            agent_id: string
            name: string
            presence: 'online' | 'stale' | 'offline'
            sleep?: SleepView
          }>
        }
        if (!dp.tenant_id || !dp.agents?.length) break
        if (dp.tenant_id === useTenantStore().current?.id) {
          useAgentStore().applyPresence(dp.agents)
          // The unified devices grid renders from its own row feed — patch
          // it too so presence dots stay live without a refetch.
          useDeviceStore().applyPresence(dp.agents)
        } else {
          useOrgBadgesStore().noteDevicePresence(dp.tenant_id, dp.agents)
        }
        break
      }
      case 'room:call_started': {
        const csData = msg.data as { room_id: string; room_name: string; started_by: string }
        roomStore.updateRoomCallStatus(csData.room_id, 'in_progress')
        window.dispatchEvent(new CustomEvent('room:call_started', { detail: csData }))
        break
      }
      case 'room:call_ending_soon': {
        // FR-115 P5 — the plan's meeting-length cap warns before it ends the
        // meeting; only that meeting's participants are told.
        const soon = msg.data as { room_id: string; ends_at: number; max_minutes: number; plan?: string }
        const confStore = useConferenceStore()
        if (confStore.isInCall && confStore.roomId === soon.room_id) {
          useSnackbar().showSnackbar(
            callEndingSoonMessage(soon.ends_at, soon.max_minutes, soon.plan),
            'warning',
            20000,
          )
        }
        break
      }
      case 'room:call_ended': {
        const ceData = msg.data as { room_id: string; reason?: string; max_minutes?: number; plan?: string }
        roomStore.updateRoomCallStatus(ceData.room_id, null, 0)
        // Auto-teardown conference if the ended call matches the active one
        const confStore = useConferenceStore()
        if (confStore.isInCall && confStore.roomId === ceData.room_id) {
          // FR-115 P5 — ended by the plan's cap, not by a person: say so.
          if (ceData.reason === 'plan_limit' && ceData.max_minutes) {
            useSnackbar().showSnackbar(callEndedByPlanMessage(ceData.max_minutes, ceData.plan), 'info', 10000)
          }
          confStore.leaveRoom()
        }
        break
      }
      case 'room:call_updated': {
        const cuData = msg.data as { room_id: string; participant_count: number; conference_status: string }
        roomStore.updateRoomCallStatus(cuData.room_id, cuData.conference_status, cuData.participant_count)
        break
      }
    }
  }

  function send(type: string, data: unknown) {
    if (socket?.readyState === WebSocket.OPEN) {
      const payload = JSON.stringify({ type, data })
      if (type.startsWith('media:')) {
        console.log('[WS] sending:', type)
      }
      socket.send(payload)
    } else {
      console.warn('[WS] cannot send, socket not open:', type, 'readyState:', socket?.readyState)
    }
  }

  function sendTyping(roomId: string) {
    send('typing:start', { room_id: roomId })
  }

  /** Wait for a specific message type (one-shot). Returns the data payload. */
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  function waitForMessage(type: string, timeoutMs = 10000): Promise<any> {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        // #5302 — another wait for the same message may have replaced this one.
        if (pendingWaiters.get(type) === waiter) pendingWaiters.delete(type)
        console.warn('[WS] no answer in time:', type)
        // The person reads this one: "Failed to join call: …".
        reject(waiter.heard ?? new Error('The server did not answer in time — please try again'))
      }, timeoutMs)

      const waiter: NonNullable<ReturnType<typeof pendingWaiters.get>> = {
        resolve: (data) => {
          clearTimeout(timer)
          resolve(data)
        },
        reject: (err) => {
          clearTimeout(timer)
          reject(err)
        },
      }
      pendingWaiters.set(type, waiter)
    })
  }

  /** #5302 — end the wait for a message that is not coming, with the reason. */
  function failWait(type: string, reason: Error) {
    const waiter = pendingWaiters.get(type)
    if (!waiter) return
    pendingWaiters.delete(type)
    waiter.reject(reason)
  }

  /** #5302 — what the server said while the page waits for a message: the wait
   *  goes on, and if nothing comes it ends with this. */
  function noteWait(type: string, reason: Error) {
    const waiter = pendingWaiters.get(type)
    if (waiter) waiter.heard = reason
  }

  /**
   * This socket's connection id, waiting up to `timeoutMs` for the `connected`
   * frame that brings it. Null when none came in time. A redial clears the id
   * and the next socket's frame brings a new one, which is the one returned.
   */
  function waitForConnectionId(timeoutMs: number): Promise<string | null> {
    if (connectionId.value) return Promise.resolve(connectionId.value)
    return new Promise((resolve) => {
      let timer: ReturnType<typeof setTimeout> | undefined
      const stop = watch(connectionId, (cid) => {
        if (!cid) return
        clearTimeout(timer)
        stop()
        resolve(cid)
      })
      timer = setTimeout(() => {
        stop()
        resolve(null)
      }, timeoutMs)
    })
  }

  /** Register a persistent handler for a media message type. */
  function onMediaMessage(type: string, handler: MediaMessageHandler) {
    mediaHandlers.set(type, handler)
  }

  /** Remove a persistent handler for a media message type. */
  function offMediaMessage(type: string) {
    mediaHandlers.delete(type)
  }

  /** Send a raw object as-is (no `{type, data}` envelope). Used by the
   *  remote-control signalling protocol which has its own `{t, ...}` shape. */
  function sendRaw(msg: unknown) {
    if (socket?.readyState === WebSocket.OPEN) {
      socket.send(JSON.stringify(msg))
    } else {
      console.warn('[WS] cannot sendRaw, socket not open')
    }
  }

  /** Register a handler for an rc:* message type (e.g. `rc:sdp.answer`).
   *  Multi-subscriber (P3): every registered handler for the type runs;
   *  the returned function unsubscribes ONLY this handler. `offRcMessage`
   *  (legacy surface, still exported) removes a specific handler when
   *  given one, else every handler for the type. */
  function onRcMessage(t: string, handler: RcHandler): () => void {
    let hs = rcHandlers.get(t)
    if (!hs) {
      hs = new Set()
      rcHandlers.set(t, hs)
    }
    hs.add(handler)
    return () => {
      const set = rcHandlers.get(t)
      if (set) {
        set.delete(handler)
        if (set.size === 0) rcHandlers.delete(t)
      }
    }
  }
  function offRcMessage(t: string, handler?: RcHandler) {
    if (!handler) {
      rcHandlers.delete(t)
      return
    }
    const set = rcHandlers.get(t)
    if (set) {
      set.delete(handler)
      if (set.size === 0) rcHandlers.delete(t)
    }
  }

  function cleanup() {
    if (pingInterval) {
      clearInterval(pingInterval)
      pingInterval = null
    }
    if (reconnectTimeout) {
      clearTimeout(reconnectTimeout)
      reconnectTimeout = null
    }
    // #5041 — a ping's question goes with its socket, and (#5049) so does the
    // open's wait for its `connected` frame, and (#5052) the dial's for its open.
    heardDown()
    stopAwaitingOpen()
    stopAwaitingConnected()
  }

  function disconnect() {
    cleanup()
    unwatchVisibility()
    // FR-162 P2 — a sign-out ends the parked state: the next sign-in dials
    // as a page's first dial does, and (#5049) waits one period for its frame.
    unpark()
    connectedMisses = 0
    // #5061 — a sign-out lets go of the socket as the page's other closes do:
    // its handlers off first, the open's too. A browser fires the close event
    // later, to the handlers the socket has by then, and the store's own
    // `onclose` dials again 3 s on: a signed-out page dialed a refused upgrade
    // every 3 s, and a sign-in right after it found its dial closed by the old
    // dial's error, or its wait for its open (#5052) cleared by the old close.
    const old = socket
    socket = null
    if (old) {
      old.onopen = null
      old.onmessage = null
      old.onclose = null
      old.onerror = null
      try {
        old.close()
      } catch {
        /* ignore */
      }
    }
    status.value = 'disconnected'
    connectionId.value = null
    pendingWaiters.clear()
    mediaHandlers.clear()
    rcHandlers.clear()
  }

  // #5070 — every end of the session lets go of the socket, not the Logout
  // button's alone: one the server refused and a sign-out in another tab left
  // it open, and once it dropped, the login page dialed every 3 s.
  onScopeDispose(onSessionEnded(() => disconnect()))

  return {
    status,
    connectionId,
    parked,
    connect,
    resume,
    disconnect,
    setTenantAffinity,
    getDialedTid,
    forceRedial,
    checkDownward,
    send,
    sendRaw,
    sendTyping,
    waitForMessage,
    failWait,
    noteWait,
    waitForConnectionId,
    onMediaMessage,
    offMediaMessage,
    onRcMessage,
    offRcMessage,
  }
})
