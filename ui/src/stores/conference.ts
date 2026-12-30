// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
import { defineStore } from 'pinia'
import { onScopeDispose, shallowRef, ref, reactive } from 'vue'
import { Device, type types as msTypes } from 'mediasoup-client'
import { useWsStore } from './ws'
import { buildViewReport, type TileVisibility } from '@/utils/viewReport'
import { withUsableIceServers } from '@/utils/iceServers'
import { useSnackbar } from '@/composables/useSnackbar'
import { onSessionEnded } from '@/api/session'

/**
 * #5041 — the kill switch for a call that follows its page's socket. `'0'` is
 * master's behaviour: a redial leaves the call as it was, and the call page
 * rejoins a folded media room by itself. Read at every trigger.
 */
export const CALL_REJOIN_KEY = 'roomler-call-rejoin'

export function callRejoinOn(): boolean {
  try {
    return localStorage.getItem(CALL_REJOIN_KEY) !== '0'
  } catch {
    return true
  }
}

/** Why the call is entered again: its socket came back, its media room moved pods, or its media connection failed. */
export type RejoinReason = 'reconnected' | 'rehomed' | 'failed'

/** How many times one rejoin runs, counting the passes for sockets that came back while it ran. */
const REJOIN_PASSES_MAX = 3

/**
 * #5410 — the pause before each try to join again over a media connection that
 * failed while the page's socket is open. A pod that crashed tells nobody, so
 * its silence is all the page has, and it is the same silence as a network
 * that lets no media through: hence the pauses, and an end. The first try is
 * at once: a browser says `failed` only when it has given the connection up
 * (16 s after the last packet in Chromium, 26 s in Firefox, measured), and
 * `disconnected`, 5 to 8 s after it, which mostly heals by itself, starts no
 * try. A dead pod's claim on the room, up to 30 s old, holds no try up: the
 * join itself takes it away (`forward_media_cmd`, `media_cluster.rs`). Each
 * try shows the others a person who leaves and comes back.
 */
export const RECONNECT_PAUSES_MS = [0, 5_000, 10_000, 20_000, 40_000, 60_000]

/**
 * #5410 — a try whose media connection still says `connecting` this long after
 * the join got nowhere. A browser says so itself, late: on a network that lets
 * no media through Firefox went to `failed` after 13 s and Chromium after
 * 133 s (measured), and one that connects does it within a second or two.
 */
export const RECONNECT_CONNECT_MS = 20_000

/** #5410 — a connection that failed this long after it came up had held: its tries start from the first pause. */
export const RECONNECT_HELD_MS = 60_000

/** `media:room_closed`: the call's media room closed on its pod, `rehomed` when it moved to another. */
export interface RoomClosed {
  room_id?: string
  reason?: string
}

/** The messages this page waits for after a command, by the command (#5302). */
const ANSWERS_TO: Record<string, string[]> = {
  'media:join': ['media:router_capabilities', 'media:transport_created'],
  'media:produce': ['media:produce_result'],
  'media:consume': ['media:consumer_created'],
}

/** The server's word that a command failed (`media:error` with its name): its answer will not come. */
class CommandFailed extends Error {}

interface RemoteStream {
  userId: string
  connectionId: string
  stream: MediaStream
  kind: string
  source: string
}

interface AnalyserEntry {
  analyser: AnalyserNode
  source: MediaStreamAudioSourceNode
  dataArray: Uint8Array<ArrayBuffer>
}

export const useConferenceStore = defineStore('conference', () => {
  // --- Session metadata ---
  const isInCall = ref(false)
  const tenantId = ref<string | null>(null)
  const roomId = ref<string | null>(null)
  const roomName = ref<string | null>(null)

  // --- MediaSoup state (shallowRef for non-reactive complex objects) ---
  const device = shallowRef<Device | null>(null)
  const sendTransport = shallowRef<msTypes.Transport | null>(null)
  const recvTransport = shallowRef<msTypes.Transport | null>(null)
  const producers = reactive<Map<string, msTypes.Producer>>(new Map())
  const consumers = reactive<Map<string, msTypes.Consumer>>(new Map())
  const remoteStreams = reactive<Map<string, RemoteStream>>(new Map())
  // FR-30 — streamKey -> "their camera is off right now", from the peer's own
  // `media:producer_paused`. It cannot be derived from the received track: a
  // paused sender's track stays `live` and UNMUTED on this side (measured on
  // prod 2026-08-29), which is why "hide participants without video" could
  // never hide anyone.
  const remoteVideoPaused = reactive<Map<string, boolean>>(new Map())
  // FR-30 P3 — the same signal for audio. A remote's mute state was hardcoded
  // `false` in the layout, so the mic-off badge could only ever appear on your
  // own tile; the wire already carries it, kind-agnostic.
  const remoteAudioPaused = reactive<Map<string, boolean>>(new Map())
  // FR-127 P1 — the levers the server runs, from `media:transport_created`'s
  // `meeting` object: `view` — it pauses the video we do not show, so we
  // report what we show; `audioDtx` — produce the microphone with Opus DTX.
  // Both false until a join answers, and false against an older server that
  // sends no `meeting`: then nothing is reported and audio is produced as
  // before, which is exactly what that server expects.
  const meeting = ref<{ view: boolean; audioDtx: boolean }>({ view: false, audioDtx: false })
  const localStream = shallowRef<MediaStream | null>(null)
  const isMuted = ref(false)
  const isVideoOn = ref(true)
  const isScreenSharing = ref(false)

  // --- Device selection ---
  const availableDevices = ref<MediaDeviceInfo[]>([])
  const selectedAudioDeviceId = ref<string>('')
  const selectedVideoDeviceId = ref<string>('')

  async function enumerateDevices() {
    try {
      const devices = await navigator.mediaDevices.enumerateDevices()
      availableDevices.value = devices

      // Auto-select first audio input if none selected
      if (!selectedAudioDeviceId.value) {
        const firstAudio = devices.find(d => d.kind === 'audioinput' && d.deviceId)
        if (firstAudio) {
          selectedAudioDeviceId.value = firstAudio.deviceId
        }
      }

      // Auto-select first video input if none selected
      if (!selectedVideoDeviceId.value) {
        const firstVideo = devices.find(d => d.kind === 'videoinput' && d.deviceId)
        if (firstVideo) {
          selectedVideoDeviceId.value = firstVideo.deviceId
        }
      }
    } catch (err) {
      console.error('[conference] Failed to enumerate devices:', err)
    }
  }

  // --- Active speaker detection ---
  const audioLevels = ref<Map<string, number>>(new Map())
  const activeSpeakerKey = ref<string | null>(null)

  // Private internals
  let screenProducerId: string | null = null
  let consumeChain = Promise.resolve()
  // #5410 — the tracks this media asked for. One that starts while the page's
  // join is seated is announced twice, to every seat and in the join's own
  // list, and was then received twice. People whose media failed with one pod
  // join again within the same second, so that is no rare case.
  const askedFor = new Set<string>()
  const consumerStreamKey = new Map<string, string>()

  // #5041 — the call follows the page's socket. The server ends a
  // connection's part of a call when its socket closes (`ws_media.rs`
  // `on_closed`: the media, the session, the count), so the store notes which
  // connection holds each half, and enters the call again when the socket
  // comes back under another. `sessionOn` is null when the page's own join
  // opened the session: that one names the socket the media joined on.
  let mediaOn: string | null = null
  let sessionOn: string | null = null
  /** #5410 — the connection the media rode last, kept after a try that failed: the next join names it. */
  let mediaLast: string | null = null
  // Every connection this page's media rode in this call. The server may still
  // list an old one's producers to the new join, when that socket's close has
  // not reached it yet; they are this page's own, and are never consumed.
  const heldConnections = new Set<string>()
  // Bumped by every leave. A rejoin in flight that sees it move stops, and
  // undoes what it did: the person's leave, or the server's end, wins.
  let callEpoch = 0
  /** #5070 — a check for a join to make after each wait: it throws once the
   *  call was left, so the join stops where it is and enters nothing. */
  function leftGuard(): () => void {
    const epoch = callEpoch
    return () => {
      if (epoch !== callEpoch) {
        throw Object.assign(new Error('The call was left.'), { said: leaveSaid === callEpoch })
      }
    }
  }
  /** The leave (its `callEpoch`) that needs no word: the person's own, or one a
   *  failed rejoin told them about (#5280). A join that it ends says nothing more. */
  let leaveSaid = -1
  /** The page's join that runs, by the room it is for: one at a time, the newest. */
  let pageJoin: { room: string } | null = null
  /** The last `media:join`: its connection, and the end of its wait, by its answer or by the wait's own 10 s. */
  let joinAsked: { on: string | null; over: Promise<unknown> } | null = null
  let rejoining: Promise<void> | null = null
  let rejoinAgain: RejoinReason | null = null
  /** #5410 — what the page says of the call's media connection. `lost`: the tries are used up. */
  const mediaLink = ref<'up' | 'reconnecting' | 'lost'>('up')
  // Whether media ever ran in this call, since when it runs, how many tries
  // went since it last held, and the next one's pause.
  let mediaWasUp = false
  let mediaUpSince: number | null = null
  let reconnectTries = 0
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null
  let connectTimer: ReturnType<typeof setTimeout> | null = null
  // The store holds the call in the call page and in the mini view alike, so
  // it takes the folded room's `media:room_closed` itself while in a call.
  // With '0' in `roomler-call-rejoin` it hands the message to the call page's
  // own rejoin, master's, when a call page is up to take it.
  let rehomedWhenOff: ((data: RoomClosed) => void) | null = null
  /** #5325 — the room moved while this page's first join was on its way: the join follows it when it is done. */
  let movedWhileJoining = false

  // FR-127 P1 — receive what is visible. The tiles on screen by stream key
  // (a count per key, not a flag: a layout switch may mount the new tile
  // before the old one unmounts), the video producer each stream key
  // consumes, and the `media:view` sender — debounced, with a `seq` that only
  // ever grows so the server can drop a report that arrives after a newer one.
  // `seq` is never reset: a re-join on this page continues it, and the
  // server's fresh participant accepts any first seq.
  const tilesOnScreen = new Map<string, { n: number; w: number; h: number }>()
  const videoProducerByStreamKey = new Map<string, string>()
  let viewSeq = 0
  let viewTimer: ReturnType<typeof setTimeout> | null = null
  const VIEW_DEBOUNCE_MS = 100
  // Self-healing: a report the socket dropped (it sends only while OPEN) or a
  // forward the owner pod never got (best-effort on the bus) would leave the
  // view stale until the next tile change. So the current view goes out again
  // every VIEW_RESEND_MS while in a call, and when the tab comes back to the
  // foreground; `seq` keeps it idempotent and the server plans nothing for a
  // report that changes nothing (found in review).
  const VIEW_RESEND_MS = 15_000
  let viewResend: ReturnType<typeof setInterval> | null = null

  // Active speaker internals
  let audioContext: AudioContext | null = null
  let pollInterval: ReturnType<typeof setInterval> | null = null
  const analysers = new Map<string, AnalyserEntry>()
  let lastSpeakerKey: string | null = null
  let lastSpeakerTime = 0
  const HOLD_MS = 1500
  const POLL_MS = 200
  const SPEAK_THRESHOLD = 0.08

  /**
   * A page's join begins, and it is the only one: what an earlier one brought up
   * closes here, and that one stops at its next step, once it is `replaced`. A
   * camera could stay on after leaving a call that was joined twice.
   */
  function beginJoin(room: string) {
    leaveRoom()
    const mine = { room }
    pageJoin = mine
    return {
      replaced: () => pageJoin !== mine,
      end: () => {
        if (pageJoin === mine) pageJoin = null
      },
    }
  }

  /** Whether the page is in this room's call, or joins it: then an older join of it may not leave it. */
  function holdsRoom(rid: string): boolean {
    return roomId.value === rid || pageJoin?.room === rid
  }

  // ============ MediaSoup Methods ============

  /**
   * Join the call's media on the page's socket. `replaces` is the connection a
   * rejoin's media rode before, which the server ends at once (#5041).
   */
  async function joinRoom(tid: string, rid: string, rName: string, replaces: string | null = null) {
    const ws = useWsStore()
    const stopIfLeft = leftGuard()

    tenantId.value = tid
    roomId.value = rid
    roomName.value = rName

    // An answer does not name its join, and a connection gets them in the order
    // of its joins: one still on its way, for a call that was left, would be
    // taken for this join's, whose call then had no sound and no picture.
    if (joinAsked && joinAsked.on === ws.connectionId) {
      await joinAsked.over
      stopIfLeft()
    }

    // Register handlers FIRST — buffer new_producer messages
    const pendingProducers: Array<{
      producer_id: string
      user_id: string
      connection_id?: string
      kind: string
      source?: string
    }> = []
    ws.onMediaMessage('media:new_producer', (data) => {
      pendingProducers.push(data)
    })
    ws.onMediaMessage('media:peer_left', handlePeerLeft)
    ws.onMediaMessage('media:producer_closed', handleProducerClosed)
    ws.onMediaMessage('media:producer_paused', handleProducerPaused)
    ws.onMediaMessage('media:error', handleMediaError)
    movedWhileJoining = false
    ws.onMediaMessage('media:room_closed', handleRoomClosed)

    let capabilitiesPromise = ws.waitForMessage('media:router_capabilities')
    let transportPromise = ws.waitForMessage('media:transport_created')

    // FR-127 P1 — `caps: ["view"]`: this client reports what it renders, so
    // the server may pause the video it does not show. Declared only where
    // the tiles CAN report (an IntersectionObserver): a declared viewer that
    // never reported would have every camera paused. An older server reads
    // past the field and resumes everything, as before.
    const canReportView = typeof IntersectionObserver !== 'undefined'
    const joinData: { room_id: string; caps?: string[]; replaces?: string } = canReportView
      ? { room_id: rid, caps: ['view'] }
      : { room_id: rid }
    // #5041 — a rejoin names the connection its media rode before. The server
    // ends that connection's media now (`ws_media.rs` `handle_media_join`),
    // not when the old socket's close reaches it, up to 90 s later: until
    // then the others saw a frozen tile of this person beside the live one.
    // It ends only the caller's own seat in this room. An older server reads
    // past the field.
    const sendJoin = () => {
      if (replaces && replaces !== ws.connectionId) joinData.replaces = replaces
      joinAsked = { on: ws.connectionId, over: Promise.allSettled([capabilitiesPromise, transportPromise]) }
      ws.send('media:join', joinData)
    }
    sendJoin()

    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    let capsMsg: any
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    let transportMsg: any
    try {
      ;[capsMsg, transportMsg] = await Promise.all([capabilitiesPromise, transportPromise])
    } catch (e) {
      // Field 2026-08-04: a join sent into a half-dead socket ("Connection
      // reset without closing handshake" — mobile radio blips, pod rolls)
      // never reaches the server, so the capabilities wait times out while
      // the store's 3 s auto-reconnect quietly brings up a NEW socket (and
      // a NEW connection_id). Retry ONCE on the fresh socket: re-run the
      // HTTP call/join so the session is re-scoped to the new connection
      // (the server closes the dead connection's session on disconnect —
      // without the re-join the call could auto-end under us), then
      // re-send media:join.
      console.warn('[conference] join wait failed — retrying once after WS reconnect:', e)
      const deadline = Date.now() + 8000
      while (ws.status !== 'connected' && Date.now() < deadline) {
        await new Promise((r) => setTimeout(r, 250))
      }
      stopIfLeft()
      if (ws.status !== 'connected') throw e
      const { useRoomStore } = await import('./rooms')
      // #5041 — the session is re-scoped to this connection now.
      sessionOn = ws.connectionId ?? null
      // #5325 — a rejoin that asked for the media alone finds out here that
      // its call ended meanwhile.
      if (rejoining) {
        await useRoomStore()
          .startCall(tid, rid)
          .catch(() => {})
      }
      await useRoomStore()
        .joinCall(tid, rid)
        .catch(() => {})
      stopIfLeft() // a join sent now would take the place of the next one's
      capabilitiesPromise = ws.waitForMessage('media:router_capabilities')
      transportPromise = ws.waitForMessage('media:transport_created')
      sendJoin()
      ;[capsMsg, transportMsg] = await Promise.all([capabilitiesPromise, transportPromise])
      console.warn('[conference] join retry succeeded on the reconnected socket')
    }
    stopIfLeft()
    // #5041 — the media's connection: the one the join was answered on.
    mediaOn = ws.connectionId ?? null
    mediaLast = mediaOn
    if (mediaOn) heldConnections.add(mediaOn)

    const dev = new Device()
    await dev.load({ routerRtpCapabilities: capsMsg.rtp_capabilities })
    stopIfLeft()
    device.value = dev

    const forceRelay = !!transportMsg.force_relay
    // FR-127 P1 — which levers this server runs (absent on an older server:
    // both off, today's behaviour).
    const levers = transportMsg.meeting
    meeting.value = {
      view: canReportView && levers?.view === true,
      audioDtx: levers?.audio_dtx === true,
    }
    // ⚠️ Drop entries with no usable URL before they reach RTCPeerConnection.
    // A server configured with a BLANK turn url used to advertise `urls: [""]`,
    // and the constructor rejects the whole thing —
    //   Failed to construct 'RTCPeerConnection': '' is not a valid URL
    // — so the call could not be joined at all, reported only by a snackbar
    // that fades. Fixed server-side too; this keeps an older server harmless.
    let iceServers: RTCIceServer[] | undefined = transportMsg.ice_servers?.length
      ? transportMsg.ice_servers
          .map((s: { urls: string[] | string; username: string; credential: string }) => ({
            urls: (Array.isArray(s.urls) ? s.urls : [s.urls]).filter(
              (u) => typeof u === 'string' && u.trim().length > 0,
            ),
            username: s.username,
            credential: s.credential,
          }))
          .filter((s: { urls: string[] }) => s.urls.length > 0)
      : undefined
    const iceTransportPolicy = forceRelay ? 'relay' : 'all'
    console.log('[conference] ICE config:', { iceServers, iceTransportPolicy, forceRelay })

    // Log server-provided ICE candidates
    for (const label of ['send_transport', 'recv_transport'] as const) {
      const tp = transportMsg[label]
      if (tp?.ice_candidates) {
        for (const c of tp.ice_candidates) {
          console.log(`[conference] ${label} ICE candidate:`, {
            protocol: c.protocol, address: c.address ?? c.ip,
            port: c.port, type: c.type, tcpType: c.tcpType,
          })
        }
      }
    }

    // Helper to dump ICE stats for a transport
    async function dumpTransportStats(transport: msTypes.Transport, label: string) {
      try {
        const stats = await transport.getStats()
        stats.forEach((report: Record<string, unknown>) => {
          if (
            report.type === 'candidate-pair' ||
            report.type === 'local-candidate' ||
            report.type === 'remote-candidate'
          ) {
            console.log(`[conference] ${label} stats:`, report)
          }
        })
      } catch { /* stats not available */ }
    }

    // Create send transport
    const sendParams = transportMsg.send_transport
    // #5275 — the peer is made in this call, and the browser refuses the whole
    // list over one address: what it takes serves both transports.
    const st = withUsableIceServers(
      iceServers,
      (usable) => {
        iceServers = usable
        return dev.createSendTransport({
          id: sendParams.id,
          iceParameters: sendParams.ice_parameters,
          iceCandidates: sendParams.ice_candidates,
          dtlsParameters: sendParams.dtls_parameters,
          iceServers,
          iceTransportPolicy,
        })
      },
      (forms, error) =>
        console.warn('[conference] this browser refuses ICE addresses of the form', forms.join(','), '- going on without them:', error),
    )

    st.on('connectionstatechange', async (state: string) => {
      console.log('[conference] sendTransport connectionState:', state)
      if (state === 'connecting' || state === 'failed' || state === 'disconnected') {
        // Dump stats after a brief delay to let candidates gather
        setTimeout(() => dumpTransportStats(st, 'sendTransport'), state === 'connecting' ? 3000 : 0)
      }
      onMediaState(state)
    })

    st.on('connect', ({ dtlsParameters }, callback) => {
      ws.send('media:connect_transport', {
        room_id: rid,
        transport_id: st.id,
        dtls_parameters: dtlsParameters,
      })
      callback()
    })

    st.on('produce', async ({ kind, rtpParameters, appData }, callback, errback) => {
      try {
        const resultPromise = ws.waitForMessage('media:produce_result')
        ws.send('media:produce', {
          room_id: rid,
          kind,
          rtp_parameters: rtpParameters,
          source: appData?.source || (kind === 'audio' ? 'audio' : 'camera'),
        })
        const result = await resultPromise
        callback({ id: result.id })
      } catch (err) {
        errback(err as Error)
      }
    })

    sendTransport.value = st

    // Create recv transport
    const recvParams = transportMsg.recv_transport
    const rt = dev.createRecvTransport({
      id: recvParams.id,
      iceParameters: recvParams.ice_parameters,
      iceCandidates: recvParams.ice_candidates,
      dtlsParameters: recvParams.dtls_parameters,
      iceServers,
      iceTransportPolicy,
    })

    rt.on('connectionstatechange', async (state: string) => {
      console.log('[conference] recvTransport connectionState:', state)
      if (state === 'connecting' || state === 'failed' || state === 'disconnected') {
        setTimeout(() => dumpTransportStats(rt, 'recvTransport'), state === 'connecting' ? 3000 : 0)
      }
      onMediaState(state)
    })

    rt.on('connect', ({ dtlsParameters }, callback) => {
      ws.send('media:connect_transport', {
        room_id: rid,
        transport_id: rt.id,
        dtls_parameters: dtlsParameters,
      })
      callback()
    })

    recvTransport.value = rt

    // Replace buffering handler with the real one
    ws.onMediaMessage('media:new_producer', handleNewProducer)

    // Process buffered producers
    for (const p of pendingProducers) {
      handleNewProducer(p)
    }

    isInCall.value = true
    // #5041 — from here the call follows the page's socket (`ws.ts`
    // `markConnected` dispatches this on every connect after the first), and
    // its media room, wherever the page is.
    if (typeof window !== 'undefined') {
      window.addEventListener('ws:reconnected', onSocketBack)
    }
    // FR-127 P1 — tell the server what is on screen right now: nothing, on a
    // fresh page; the tiles still mounted, on a re-join. The server holds a
    // new view client's video paused until a report names it.
    scheduleView()
    startViewResend()
    // #5280 — the socket can have come back after the media room's answer and
    // before the store listened for it.
    if (!rejoining && ws.connectionId) onSocketBack()
    if (movedWhileJoining) void rejoin('rehomed')
  }

  /**
   * #5302 — the server says that a command failed, and why. One that names the
   * command (`request`) ends the wait for its answer now, with the server's
   * words, and not at the end of the page's 10 s with none. One that names
   * nothing (an older server, a join refused, too many frames) is logged, and
   * the page waits on. If a join gets no other answer, these are its words.
   */
  function handleMediaError(data: { message?: string; request?: string } | undefined) {
    console.warn('[conference] the server answered with an error:', data)
    const why = new CommandFailed(data?.message || 'The media server refused the command')
    const ws = useWsStore()
    const request = data?.request
    for (const answer of ANSWERS_TO[request || 'media:join'] ?? []) {
      if (request) ws.failWait(answer, why)
      else ws.noteWait(answer, why)
    }
  }

  /**
   * The page's join sends the person's camera and microphone. #5280 — the
   * browser's question can stay open for minutes, and the socket can come back
   * meanwhile. The rejoin that follows it leaves the camera to this join, which
   * waits for it and then sends on the transport it brought up. A rejoin that
   * starts later, while this sends, takes the camera over, and its outcome is
   * this join's.
   */
  async function produceLocalMedia() {
    const stopIfLeft = leftGuard()
    const rejoined = async () => {
      while (rejoining) await rejoining
      stopIfLeft()
    }
    let stream: MediaStream
    try {
      stream = await openCamera()
    } catch (e) {
      stopIfLeft()
      throw e
    }
    answered = stream
    try {
      stopIfLeft()
      await rejoined()
    } catch (e) {
      // The camera prompt was answered after the call was left.
      stream.getTracks().forEach((t) => t.stop())
      throw e
    } finally {
      answered = null
    }

    const transport = sendTransport.value
    try {
      await sendCamera(stream)
    } catch (e) {
      stopIfLeft()
      if (sendTransport.value === transport) throw e
    }
    if (sendTransport.value !== transport) await rejoined()
    return localStream.value ?? undefined
  }

  /** A camera the browser just gave, while the join waits for a rejoin to end. */
  let answered: MediaStream | null = null

  function openCamera(): Promise<MediaStream> {
    return navigator.mediaDevices.getUserMedia({
      audio: selectedAudioDeviceId.value ? { deviceId: { exact: selectedAudioDeviceId.value } } : true,
      video: selectedVideoDeviceId.value ? { deviceId: { exact: selectedVideoDeviceId.value } } : true,
    })
  }

  /** Send a stream's microphone and camera on the current transport, and stop
   *  where another one takes its place: that one's own join sends then. */
  async function sendCamera(stream: MediaStream) {
    // Before the person's own preview shows it: its producer comes after the microphone's.
    stream.getVideoTracks().forEach((t) => (t.enabled = isVideoOn.value))
    localStream.value = stream
    const transport = sendTransport.value
    if (!transport) return
    const moved = () => sendTransport.value !== transport

    // #5041 — a rejoin keeps the person's microphone and camera as they left
    // them: a track they turned off is off before it is produced, so not one
    // frame of it goes out, and its producer is paused and announced as their
    // own toggle does. A first join starts unmuted with the camera on (every
    // leave resets both), so there this changes nothing.
    const audioTrack = stream.getAudioTracks()[0]
    if (audioTrack) {
      audioTrack.enabled = !isMuted.value
      const audioProducer = await transport.produce({
        track: audioTrack,
        appData: { source: 'audio' },
        // #5410 — `dropMedia` stops the camera and the microphone, not the producer's close.
        stopTracks: false,
        // FR-127 P1 — Opus DTX when the server asks for it: a microphone that
        // hears silence then sends about one packet every 400 ms instead of
        // fifty a second, and the SFU forwards exactly what it gets. Fifty
        // people unmuted and quiet cost more packets than one worker carries
        // without this (the P0 arithmetic).
        ...(meeting.value.audioDtx ? { codecOptions: { opusDtx: true } } : {}),
      })
      if (moved()) return audioProducer.close()
      producers.set('audio', audioProducer)
      if (isMuted.value) {
        audioProducer.pause()
        signalProducerPaused('audio', true)
      }
    }

    const videoTrack = stream.getVideoTracks()[0]
    if (videoTrack) {
      videoTrack.enabled = isVideoOn.value
      const videoProducer = await transport.produce({
        track: videoTrack,
        appData: { source: 'camera' },
        stopTracks: false,
      })
      if (moved()) return videoProducer.close()
      producers.set('video', videoProducer)
      if (!isVideoOn.value) {
        videoProducer.pause()
        signalProducerPaused('video', true)
      }
    }
  }

  async function consumeProducer(
    producerId: string,
    userId: string,
    connectionId: string,
    source: string,
  ) {
    const transport = recvTransport.value
    if (!transport || !device.value) return

    const ws = useWsStore()
    const { rtpCapabilities } = device.value
    const ask = () => {
      const answer = ws.waitForMessage('media:consumer_created')
      ws.send('media:consume', {
        room_id: roomId.value,
        producer_id: producerId,
        rtp_capabilities: rtpCapabilities,
      })
      return answer
    }
    // #5302 — a track the server gave up is asked for once more, as a join is:
    // without it this person has no sound or no picture for the rest of the
    // call. Not after silence, whose answer can still come and would bring the
    // track twice, and not once the media it was for has closed.
    const result = await ask().catch((e) => {
      if (!(e instanceof CommandFailed) || recvTransport.value !== transport) throw e
      return ask()
    })

    const consumer = await transport.consume({
      id: result.id,
      producerId: result.producer_id,
      kind: result.kind as msTypes.MediaKind,
      rtpParameters: result.rtp_parameters,
    })

    // FR-30 P4 — seed from the subscription. A pause that happened before we
    // joined has no event for us to hear, so without this the badge only ever
    // appears after the peer's NEXT toggle.
    const startsPaused = result.producer_paused === true

    consumers.set(consumer.id, consumer)

    const streamKey = source === 'screen' ? `${connectionId}:screen` : connectionId
    consumerStreamKey.set(consumer.id, streamKey)
    if (result.kind === 'video') {
      remoteVideoPaused.set(streamKey, startsPaused)
      // FR-127 P1 — the tile may be on screen already (its audio consumer put
      // the stream on the page first, and a tile does not re-mount when its
      // stream gains a track): report again, so this producer joins the view
      // and the server resumes it.
      videoProducerByStreamKey.set(streamKey, result.producer_id)
      scheduleView()
    } else {
      remoteAudioPaused.set(streamKey, startsPaused)
    }

    const existing = remoteStreams.get(streamKey)
    const tracks = existing ? [...existing.stream.getTracks(), consumer.track] : [consumer.track]
    const newStream = new MediaStream(tracks)
    remoteStreams.set(streamKey, {
      userId,
      connectionId,
      stream: newStream,
      kind: result.kind,
      source,
    })
  }

  function handleNewProducer(data: {
    producer_id: string
    user_id: string
    connection_id?: string
    kind: string
    source?: string
  }) {
    // #5041 — this page's own producers, from a connection its media rode
    // before in this call, which the server lists until that socket's close
    // reaches it: consumed, they were a frozen tile of the person themself.
    if (data.connection_id && heldConnections.has(data.connection_id)) return
    if (askedFor.has(data.producer_id)) return
    askedFor.add(data.producer_id)
    const source = data.source || (data.kind === 'audio' ? 'audio' : 'camera')
    const connectionId = data.connection_id || data.user_id
    consumeChain = consumeChain
      .then(() => consumeProducer(data.producer_id, data.user_id, connectionId, source))
      .catch((err) =>
        console.error("[conference] another person's track did not come:", err),
      )
  }

  function handlePeerLeft(data: { user_id: string; connection_id?: string }) {
    const connectionId = data.connection_id || data.user_id
    remoteStreams.delete(connectionId)
    remoteStreams.delete(`${connectionId}:screen`)
    remoteVideoPaused.delete(connectionId)
    remoteVideoPaused.delete(`${connectionId}:screen`)
    remoteAudioPaused.delete(connectionId)
    remoteAudioPaused.delete(`${connectionId}:screen`)
    videoProducerByStreamKey.delete(connectionId)
    videoProducerByStreamKey.delete(`${connectionId}:screen`)
    for (const [id, consumer] of consumers) {
      const key = consumerStreamKey.get(id)
      if (key === connectionId || key === `${connectionId}:screen`) {
        consumer.close()
        consumers.delete(id)
        consumerStreamKey.delete(id)
      }
    }
  }

  function handleProducerClosed(data: { producer_id: string; user_id: string }) {
    for (const [id, consumer] of consumers) {
      if (consumer.producerId === data.producer_id) {
        consumer.close()
        consumers.delete(id)
        const key = consumerStreamKey.get(id)
        consumerStreamKey.delete(id)
        if (key && videoProducerByStreamKey.get(key) === data.producer_id) {
          videoProducerByStreamKey.delete(key)
        }
        if (key && key.endsWith(':screen')) {
          remoteStreams.delete(key)
        }
        break
      }
    }
  }

  /** FR-30 — a peer told us their camera/mic went off (or came back). */
  function handleProducerPaused(data: {
    producer_id: string
    user_id: string
    paused: boolean
  }) {
    for (const [id, consumer] of consumers) {
      if (consumer.producerId !== data.producer_id) continue
      const key = consumerStreamKey.get(id)
      if (!key) break
      // Video decides who is SHOWN; audio only decorates the tile. Same wire,
      // two maps, so a muted-but-visible peer is not confused with a hidden one.
      if (consumer.kind === 'video') remoteVideoPaused.set(key, data.paused)
      else remoteAudioPaused.set(key, data.paused)
      break
    }
  }

  /** FR-30 — tell the room, so peers can hide/annotate our tile. */
  function signalProducerPaused(kind: 'audio' | 'video', paused: boolean) {
    const producer = producers.get(kind)
    if (!producer || !roomId.value) return
    const ws = useWsStore()
    ws.send('media:producer_pause', {
      room_id: roomId.value,
      producer_id: producer.id,
      paused,
    })
  }

  function toggleMute() {
    isMuted.value = !isMuted.value
    const audioProducer = producers.get('audio')
    if (audioProducer) {
      if (isMuted.value) audioProducer.pause()
      else audioProducer.resume()
    }
    if (localStream.value) {
      localStream.value.getAudioTracks().forEach((t) => {
        t.enabled = !isMuted.value
      })
    }
    signalProducerPaused('audio', isMuted.value)
  }

  function toggleVideo() {
    isVideoOn.value = !isVideoOn.value
    const videoProducer = producers.get('video')
    if (videoProducer) {
      if (!isVideoOn.value) videoProducer.pause()
      else videoProducer.resume()
    }
    if (localStream.value) {
      localStream.value.getVideoTracks().forEach((t) => {
        t.enabled = isVideoOn.value
      })
    }
    signalProducerPaused('video', !isVideoOn.value)
  }

  /** The media a share is being started on: one picker at a time for it. */
  let shareAskedOn: msTypes.Transport | null = null

  /**
   * Share a screen. #5274 — the picker and the server's answer both take their
   * time, and whatever ends the share meanwhile wins: a hang-up or a rejoin (a
   * rejoin is no leave, so it is the transport that tells, not `leftGuard`),
   * and "Stop sharing" in the browser's own bar. No screen stays live then.
   */
  async function startScreenShare() {
    const transport = sendTransport.value
    if (!transport || shareAskedOn === transport) return
    const over = () => sendTransport.value !== transport

    shareAskedOn = transport
    try {
      const screenStream = await navigator.mediaDevices.getDisplayMedia({ video: true })
      const stopScreen = () => screenStream.getTracks().forEach((t) => t.stop())
      const screenTrack = screenStream.getVideoTracks()[0]
      if (!screenTrack || over()) return stopScreen()

      let ended = false
      let id: string | null = null
      screenTrack.onended = () => {
        ended = true
        if (id !== null && screenProducerId === id) stopScreenShare()
      }

      let screenProducer: msTypes.Producer
      try {
        screenProducer = await transport.produce({ track: screenTrack, appData: { source: 'screen' } })
      } catch (e) {
        stopScreen()
        if (ended || over()) return
        throw e
      }
      if (over()) {
        screenProducer.close()
        return stopScreen()
      }
      id = screenProducer.id
      screenProducerId = id
      producers.set('screen', screenProducer)
      isScreenSharing.value = true
      if (ended) stopScreenShare()
    } finally {
      if (shareAskedOn === transport) shareAskedOn = null
    }
  }

  function stopScreenShare() {
    const screenProducer = producers.get('screen')
    if (screenProducer) {
      screenProducer.close()
      producers.delete('screen')

      if (roomId.value && screenProducerId) {
        const ws = useWsStore()
        ws.send('media:producer_close', {
          room_id: roomId.value,
          producer_id: screenProducerId,
        })
      }
    }
    screenProducerId = null
    isScreenSharing.value = false
  }

  /** Leave the call — on an explicit hangup (`by` the person) or the session's end, NOT on unmount */
  function leaveRoom(by?: 'person') {
    callEpoch += 1 // #5041 — a rejoin in flight sees this and stops.
    if (by === 'person') leaveSaid = callEpoch
    rejoining = null // nor does the next call wait for it: a request of it can hang
    answered?.getTracks().forEach((t) => t.stop())
    dropMedia(true)
    // FR-127 P1 — the tiles on screen belong to the call that just ended. (A
    // rejoin keeps them: the tiles stay mounted, and report only on a change.)
    tilesOnScreen.clear()
    if (typeof window !== 'undefined') {
      window.removeEventListener('ws:reconnected', onSocketBack)
    }
    useWsStore().offMediaMessage('media:room_closed')
    sessionOn = null
    mediaLast = null
    heldConnections.clear()
    stopReconnectTimers()
    mediaLink.value = 'up'
    mediaWasUp = false
    mediaUpSince = null
    reconnectTries = 0

    // Reset state
    isInCall.value = false
    isMuted.value = false
    isVideoOn.value = true
    tenantId.value = null
    roomId.value = null
    roomName.value = null
  }

  // #5070 — the call goes with the session that joined it, whichever way that
  // ends (the Logout button, another tab, the server): the camera and the
  // microphone stop, and the next sign-in starts with no call. A join still in
  // flight stops at its next `leftGuard`.
  onScopeDispose(onSessionEnded(() => leaveRoom()))

  /**
   * The call's media on this page, closed: everything a leave closes, without
   * leaving. The call itself (`isInCall`, the room) and the person's
   * microphone and camera choices stay. `announce` sends `media:leave` first;
   * media that went with an earlier socket has no connection left to name.
   * `keepCamera` (#5410) leaves the camera and the microphone running, for the
   * next join to send: the person is not asked for them again at every try.
   */
  function dropMedia(announce: boolean, keepCamera = false) {
    // #5274 — the camera, the microphone and a shared screen stop first: if
    // something after this throws, none of them may stay live.
    if (!keepCamera) {
      localStream.value?.getTracks().forEach((t) => t.stop())
      localStream.value = null
    }
    producers.get('screen')?.track?.stop()

    const ws = useWsStore()

    if (announce && roomId.value) {
      ws.send('media:leave', { room_id: roomId.value })
    }

    // Stop active speaker detection
    stopActiveSpeaker()

    // Close all producers
    for (const [, producer] of producers) {
      producer.close()
    }
    producers.clear()

    // Close all consumers
    for (const [, consumer] of consumers) {
      consumer.close()
    }
    consumers.clear()
    consumerStreamKey.clear()

    // Close transports
    sendTransport.value?.close()
    recvTransport.value?.close()
    sendTransport.value = null
    recvTransport.value = null

    remoteStreams.clear()
    remoteVideoPaused.clear()
    remoteAudioPaused.clear()
    device.value = null
    consumeChain = Promise.resolve()
    askedFor.clear()

    // FR-127 P1 — the view belongs to the media that just closed. `viewSeq`
    // stays: it only ever grows.
    stopViewResend()
    if (viewTimer) {
      clearTimeout(viewTimer)
      viewTimer = null
    }
    videoProducerByStreamKey.clear()
    meeting.value = { view: false, audioDtx: false }

    // Remove WS listeners
    ws.offMediaMessage('media:new_producer')
    ws.offMediaMessage('media:peer_left')
    ws.offMediaMessage('media:producer_closed')
    ws.offMediaMessage('media:producer_paused')
    ws.offMediaMessage('media:error')

    // The screen share's producer closed with the rest: sharing again needs
    // the person's own click (`getDisplayMedia` asks for a gesture).
    isScreenSharing.value = false
    mediaOn = null
  }

  // ============ #5041 — the call follows the page's socket ============

  /** Both halves of the call ride the page's current connection. */
  function ridesThisSocket(): boolean {
    const id = useWsStore().connectionId ?? null
    return id !== null && mediaOn === id && (sessionOn === null || sessionOn === id)
  }

  /** The page's socket came back (`ws:reconnected`): the call follows it. */
  function onSocketBack() {
    if (!callRejoinOn()) return
    // #5410 — a new socket may be a new network: the tries start again.
    reconnectTries = 0
    if (rejoining) {
      rejoinAgain ??= 'reconnected'
      // #5410 — a join sent on the old socket gets its answer there: ask on
      // this one now, not when the wait runs out. A laptop that wakes finds
      // its media failed before it finds its socket gone.
      for (const answer of ANSWERS_TO['media:join'] ?? []) {
        useWsStore().failWait(answer, new Error('The connection changed while the call was joined'))
      }
      return
    }
    if (!isInCall.value || ridesThisSocket()) return
    void rejoin('reconnected')
  }

  /**
   * Enter the call again on the page's current socket: the session and the
   * media on its connection, the camera and microphone as the person left
   * them. One at a time: a trigger while one runs makes it run once more when
   * it ends, if the socket changed under it (or the media room moved again).
   * The call stays `isInCall` throughout, so neither the mini view nor the
   * stale-build reload (which never reloads out of a call) sees it end.
   */
  function rejoin(reason: RejoinReason): Promise<void> {
    if (rejoining) {
      if (reason === 'rehomed') rejoinAgain = 'rehomed'
      else rejoinAgain ??= 'reconnected'
      return rejoining
    }
    // #5410 — this rejoin is the one a try was waiting to make.
    stopReconnectTimers()
    if (mediaLink.value === 'lost') mediaLink.value = 'reconnecting'
    // #5280 — what the page had when this began, for every pass (a pass drops
    // it): with no camera the person listens, or the browser still asks them
    // for the page's own join, which brings it. Switched off is not none.
    const camera = localStream.value !== null
    const mine: Promise<void> = (async () => {
      let why = reason
      for (let pass = 1; ; pass++) {
        rejoinAgain = null
        if (!(await rejoinOnce(why, camera))) return
        const again = rejoinAgain as RejoinReason | null
        if (!again) return
        if (again === 'reconnected' && ridesThisSocket()) return
        if (pass >= REJOIN_PASSES_MAX) {
          // The socket came back again, or the room moved again, at the cap:
          // the call rides a connection or a room that is gone. Leave it, as
          // a failed rejoin does, rather than sit in it frozen.
          await giveUp(
            again === 'rehomed'
              ? "the call's media room kept moving while the call was joined again"
              : 'the connection kept changing while the call was joined again',
          )
          return
        }
        why = again
      }
    })().finally(() => {
      if (rejoining !== mine) return
      rejoining = null
      followMedia()
    })
    rejoining = mine
    return mine
  }

  function stopReconnectTimers() {
    if (reconnectTimer) clearTimeout(reconnectTimer)
    if (connectTimer) clearTimeout(connectTimer)
    reconnectTimer = connectTimer = null
  }

  /** #5410 — one of the call's transports changed its state. One that is closed says nothing more. */
  function onMediaState(state: string) {
    if (state === 'connected') {
      mediaWasUp = true
      mediaUpSince ??= Date.now()
    }
    followMedia()
  }

  /**
   * #5410 — what the call's media connection needs now. One that `failed` does
   * not come back by itself, whatever ended it: a pod that crashed, whose
   * people on other pods nobody tells, or the person's own network. So the
   * call is joined again, by the rejoin every other trigger uses, after the
   * next pause of `RECONNECT_PAUSES_MS`; when they are used up the page says
   * so and stays in the call. Without a socket no try is made: its return joins
   * the call again (`onSocketBack`). And a network that has let no media
   * through in this call is left alone: a new join would find it as it is.
   * Called at every change of a transport, at a rejoin's end, and (`late`) when
   * a try has waited `RECONNECT_CONNECT_MS` for its connection.
   */
  function followMedia(late = false) {
    if (!isInCall.value || rejoining || !mediaWasUp || !callRejoinOn()) return
    // No transport: a try got no further than the join.
    const states = [sendTransport.value, recvTransport.value].map((t) => (t ? t.connectionState : 'failed'))
    const waits = states.includes('connecting') && mediaLink.value === 'reconnecting'
    if (!states.includes('failed') && !(late && waits)) {
      if (states.includes('disconnected')) mediaLink.value = 'reconnecting'
      else if (!states.includes('connecting')) {
        // One that came up late, in the pause before the next try, needs none.
        stopReconnectTimers()
        mediaLink.value = 'up'
      } else if (waits) {
        connectTimer ??= setTimeout(() => {
          connectTimer = null
          followMedia(true)
        }, RECONNECT_CONNECT_MS)
      }
      return
    }
    if (mediaUpSince !== null && Date.now() - mediaUpSince >= RECONNECT_HELD_MS) reconnectTries = 0
    mediaUpSince = null
    if (reconnectTimer) return
    const pause = RECONNECT_PAUSES_MS[reconnectTries]
    if (pause === undefined) {
      if (mediaLink.value !== 'lost') console.warn('[conference] the media connection did not come back; no more tries')
      mediaLink.value = 'lost'
      return
    }
    mediaLink.value = 'reconnecting'
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null
      const ws = useWsStore()
      if (ws.status !== 'connected') return
      reconnectTries += 1
      // The socket may have gone with the media and not know it yet.
      ws.checkDownward()
      void rejoin('failed')
    }, pause)
  }

  /** One pass of `rejoin`. False when there is no call to follow, or it was left. */
  async function rejoinOnce(reason: RejoinReason, camera: boolean): Promise<boolean> {
    const ws = useWsStore()
    const tid = tenantId.value
    const rid = roomId.value
    if (!isInCall.value || !tid || !rid) return false
    const epoch = callEpoch
    const left = () => epoch !== callEpoch
    const name = roomName.value ?? 'Call'
    const speaking = pollInterval !== null
    const said: Record<RejoinReason, string> = {
      rehomed: "the call's media room moved to another pod: joining it again",
      failed: `the call's media connection failed: joining it again, try ${reconnectTries} of ${RECONNECT_PAUSES_MS.length}`,
      reconnected: `the page's socket came back as ${ws.connectionId}: joining the call again on it (its old socket took the call's media and session with it)`,
    }
    console.warn(`[conference] ${said[reason]}`)
    // #5325 — a room that moved took the media and nothing else: the call and
    // this page's session in it are on the socket it still has, so it asks for
    // the media alone. The requests for the other two go to the pod the
    // organisation is pinned to, often the very one that stops, and a page that
    // hung on their answer left a call it was in. #5410 — nor does a media
    // connection that failed take more than the media.
    const here = ws.connectionId ?? null
    sessionOn ??= mediaOn
    const mediaAlone = reason !== 'reconnected' && here !== null && sessionOn === here
    // The connection the media rode, which the join names for the server to end.
    const was = mediaLast
    dropMedia(mediaOn !== null && mediaOn === here, reason === 'failed')

    const { useRoomStore } = await import('./rooms')
    const rooms = useRoomStore()
    if (left()) return false
    let session = mediaAlone
    let mine: msTypes.Transport | null = null
    // The person left (or the server ended the call) while this ran: undo
    // what this pass did, and nothing the person did since.
    const undo = () => {
      if (mine && sendTransport.value === mine) leaveRoom()
      else if (!isInCall.value && localStream.value) {
        localStream.value.getTracks().forEach((t) => t.stop())
        localStream.value = null
      }
      if (session && !holdsRoom(rid)) {
        void rooms.leaveCall(tid, rid).catch(() => {})
      }
      return false
    }
    try {
      if (!mediaAlone) {
        const on = await rooms.callConnectionId()
        if (left()) return undo()
        // A call the person was alone in ended with the old socket: start it
        // again, as the page's own join does.
        await rooms.startCall(tid, rid)
        if (left()) return undo()
        await rooms.joinCall(tid, rid)
        session = true
        if (left()) return undo()
        sessionOn = on
      }
      await joinRoom(tid, rid, name, was)
      mine = sendTransport.value
      if (left()) return undo()
      if (camera) {
        // #5410 — the camera that ran on, unless the computer's sleep ended it.
        const kept = localStream.value
        const runs = kept?.getTracks().every((t) => t.readyState !== 'ended')
        if (!runs) kept?.getTracks().forEach((t) => t.stop())
        const stream = kept && runs ? kept : await openCamera()
        if (left()) {
          stream.getTracks().forEach((t) => t.stop())
          return undo()
        }
        await sendCamera(stream)
        if (left()) return undo()
      }
      if (speaking) startActiveSpeaker()
      void rooms.fetchParticipants(tid, rid).catch(() => {})
      return true
    } catch (e) {
      if (left()) return undo()
      if (reason === 'failed' || rejoinAgain) {
        // #5410 — not left over it: `followMedia` tries again, or the socket's
        // return does. Nor when the socket came back once more, or the room
        // moved once more, under any pass: `rejoin` makes the next one.
        console.warn('[conference] this try to join the call again failed:', e)
        dropMedia(mediaOn !== null && mediaOn === (ws.connectionId ?? null), true)
        if (speaking) startActiveSpeaker()
        return true
      }
      console.warn('[conference] joining the call again failed; the call is left:', e)
      leaveRoom()
      leaveSaid = callEpoch
      if (session) void rooms.leaveCall(tid, rid).catch(() => {})
      const why = e instanceof Error ? e.message : String(e)
      useSnackbar().showError(`The call dropped with the connection, and joining it again failed: ${why}`)
      return false
    }
  }

  /** The rejoin cannot follow the call: leave it as a failed rejoin does, and say why. */
  async function giveUp(why: string) {
    const [tid, rid] = [tenantId.value, roomId.value]
    console.warn(`[conference] ${why}; the call is left`)
    leaveRoom()
    leaveSaid = callEpoch
    if (tid && rid) {
      const { useRoomStore } = await import('./rooms')
      void useRoomStore()
        .leaveCall(tid, rid)
        .catch(() => {})
    }
    useSnackbar().showError(`The call dropped with the connection, and joining it again failed: ${why}`)
  }

  /**
   * `media:room_closed`, taken by the store from its join on. `rehomed`: the
   * call's media room moved to another pod, so the call is entered again,
   * from the call page or the mini view alike; a first join still on its way
   * ends first. Any other reason is the call ending, which `room:call_ended`
   * tears down.
   */
  function handleRoomClosed(data: RoomClosed) {
    if (data.reason !== 'rehomed') return
    if (!callRejoinOn()) {
      rehomedWhenOff?.(data)
      return
    }
    if (data.room_id !== roomId.value) return
    if (isInCall.value) void rejoin('rehomed')
    else movedWhileJoining = true
  }

  /** The call page's own rejoin of a folded room, run with '0' in `roomler-call-rejoin`: master's. */
  function setRehomedWhenOff(fn: ((data: RoomClosed) => void) | null) {
    rehomedWhenOff = fn
  }

  /** Let go of the call page's rejoin, if it is still the one held. */
  function clearRehomedWhenOff(fn: (data: RoomClosed) => void) {
    if (rehomedWhenOff === fn) rehomedWhenOff = null
  }

  // ============ FR-127 P1 — receive what is visible ============

  /**
   * A tile came on screen or left it (`VideoTile`'s `visible`, forwarded by
   * every layout with the tile's stream key). The set on screen is what the
   * next `media:view` carries.
   */
  function reportTileVisible(streamKey: string, report: TileVisibility) {
    const cur = tilesOnScreen.get(streamKey)
    if (report.visible) {
      tilesOnScreen.set(streamKey, { n: (cur?.n ?? 0) + 1, w: report.w, h: report.h })
    } else if (cur) {
      if (cur.n <= 1) tilesOnScreen.delete(streamKey)
      else tilesOnScreen.set(streamKey, { ...cur, n: cur.n - 1 })
    }
    scheduleView()
  }

  /**
   * Send the view soon. One pending send at a time, armed by the first change
   * and reading the state as it is when it fires: a scroll keeps reporting
   * every 100 ms while it lasts, and a layout change that touches sixteen
   * tiles costs one message. Nothing is sent while the server has not asked
   * (`meeting.view`) or outside a call.
   */
  function scheduleView() {
    if (!meeting.value.view || !roomId.value) return
    if (viewTimer) return
    viewTimer = setTimeout(() => {
      viewTimer = null
      sendView()
    }, VIEW_DEBOUNCE_MS)
  }

  function sendView() {
    if (!meeting.value.view || !roomId.value) return
    const visible = new Map<string, TileVisibility>()
    for (const [key, t] of tilesOnScreen) visible.set(key, { visible: t.n > 0, w: t.w, h: t.h })
    const video = buildViewReport(visible, videoProducerByStreamKey)
    viewSeq += 1
    useWsStore().send('media:view', { room_id: roomId.value, seq: viewSeq, video })
  }

  function onVisibilityChange() {
    if (typeof document !== 'undefined' && document.visibilityState === 'visible') scheduleView()
  }

  function startViewResend() {
    stopViewResend()
    if (!meeting.value.view) return
    viewResend = setInterval(() => sendView(), VIEW_RESEND_MS)
    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', onVisibilityChange)
    }
  }

  function stopViewResend() {
    if (viewResend) {
      clearInterval(viewResend)
      viewResend = null
    }
    if (typeof document !== 'undefined') {
      document.removeEventListener('visibilitychange', onVisibilityChange)
    }
  }

  /** Is this stream key on screen by at least one reporter? (The tests read it.) */
  function isTileOnScreen(streamKey: string): boolean {
    return (tilesOnScreen.get(streamKey)?.n ?? 0) > 0
  }

  // ============ Active Speaker Detection ============

  function getOrCreateAudioContext(): AudioContext {
    if (!audioContext) {
      audioContext = new AudioContext()
    }
    return audioContext
  }

  function addSpeakerStream(streamKey: string, stream: MediaStream) {
    if (analysers.has(streamKey)) return
    const audioTracks = stream.getAudioTracks()
    if (audioTracks.length === 0) return

    const ctx = getOrCreateAudioContext()
    const source = ctx.createMediaStreamSource(stream)
    const analyser = ctx.createAnalyser()
    analyser.fftSize = 256
    analyser.smoothingTimeConstant = 0.5
    source.connect(analyser)

    const dataArray = new Uint8Array(analyser.frequencyBinCount) as Uint8Array<ArrayBuffer>
    analysers.set(streamKey, { analyser, source, dataArray })
  }

  function removeSpeakerStream(streamKey: string) {
    const entry = analysers.get(streamKey)
    if (entry) {
      entry.source.disconnect()
      analysers.delete(streamKey)
    }
    audioLevels.value.delete(streamKey)
  }

  function syncSpeakerStreams() {
    for (const [key, remote] of remoteStreams) {
      if (key.endsWith(':screen')) continue
      if (!analysers.has(key)) {
        addSpeakerStream(key, remote.stream)
      }
    }
    for (const key of analysers.keys()) {
      if (!remoteStreams.has(key)) {
        removeSpeakerStream(key)
      }
    }
  }

  function pollSpeaker() {
    const now = Date.now()
    let maxLevel = 0
    let maxKey: string | null = null
    const levels = new Map<string, number>()

    for (const [key, entry] of analysers) {
      entry.analyser.getByteFrequencyData(entry.dataArray)
      let sum = 0
      for (let i = 0; i < entry.dataArray.length; i++) {
        const v = entry.dataArray[i] / 255
        sum += v * v
      }
      const rms = Math.sqrt(sum / entry.dataArray.length)
      levels.set(key, rms)

      if (rms > maxLevel && rms > SPEAK_THRESHOLD) {
        maxLevel = rms
        maxKey = key
      }
    }

    audioLevels.value = levels

    if (maxKey) {
      lastSpeakerKey = maxKey
      lastSpeakerTime = now
      activeSpeakerKey.value = maxKey
    } else if (lastSpeakerKey && now - lastSpeakerTime > HOLD_MS) {
      activeSpeakerKey.value = null
      lastSpeakerKey = null
    }
  }

  function startActiveSpeaker() {
    if (pollInterval) return
    syncSpeakerStreams()
    pollInterval = setInterval(() => {
      syncSpeakerStreams()
      pollSpeaker()
    }, POLL_MS)
  }

  function stopActiveSpeaker() {
    if (pollInterval) {
      clearInterval(pollInterval)
      pollInterval = null
    }
    for (const [key] of analysers) {
      removeSpeakerStream(key)
    }
    analysers.clear()
    audioLevels.value = new Map()
    activeSpeakerKey.value = null
    lastSpeakerKey = null

    if (audioContext) {
      audioContext.close().catch(() => {})
      audioContext = null
    }
  }

  return {
    // Session metadata
    isInCall,
    tenantId,
    roomId,
    roomName,

    // MediaSoup state
    device,
    sendTransport,
    recvTransport,
    producers,
    consumers,
    remoteStreams,
    remoteVideoPaused,
    remoteAudioPaused,
    meeting,
    mediaLink,
    localStream,
    isMuted,
    isVideoOn,
    isScreenSharing,

    // Device selection
    availableDevices,
    selectedAudioDeviceId,
    selectedVideoDeviceId,

    // Active speaker
    audioLevels,
    activeSpeakerKey,

    // Methods
    enumerateDevices,
    beginJoin,
    holdsRoom,
    joinRoom,
    produceLocalMedia,
    leaveRoom,
    rejoin,
    setRehomedWhenOff,
    clearRehomedWhenOff,
    toggleMute,
    toggleVideo,
    startScreenShare,
    stopScreenShare,
    startActiveSpeaker,
    stopActiveSpeaker,
    reportTileVisible,
    isTileOnScreen,
  }
})
