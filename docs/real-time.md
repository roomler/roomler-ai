# Real-Time Protocols

The server exposes two upgrade endpoints. `/ws` multiplexes three client roles over
one handshake; `/derp` is a purpose-built relay for overlay pairs whose UDP is
blocked in both directions. *As of 0.3.0-rc.381.*

```mermaid
flowchart TB
    subgraph endpoints["wss endpoints"]
        WS["/ws?role=…&tid=…"]
        DERP["/derp?role=agent&tid=…"]
    end

    U["Browser (user)"] -->|"no role / role=user<br/>Access JWT"| WS
    A["roomlerd (agent)"] -->|"role=agent<br/>Agent JWT"| WS
    T["roomler CLI"] -->|"role=tunnel-client<br/>TunnelClient JWT"| WS
    A2["roomlerd (UDP-blocked)"] -->|"Agent JWT"| DERP

    WS --> H["ws/handler.rs<br/>role → claim validator"]
    H --> UP["user plane<br/>chat · presence · media"]
    H --> RC["rc:* plane<br/>remote control · tunnels · overlay · rpc"]
    DERP --> DR["pubkey-addressed frame relay<br/>tenant-isolated, opaque WG bytes"]
```

Each role is validated against its own JWT audience — a user token cannot open an
agent socket and vice-versa. An optional `tid=<tenant-hex>` query parameter lets the
front load balancer hash tenant-affine connections onto one pod; tokens must match
the claimed tenant (membership-checked for users).

### Where a native client's credential travels (#3656)

The agent and tunnel-client roles and `/derp` take the device's JWT as
`Authorization: Bearer <jwt>`, as the daemon's HTTP routes always have: a request
line is what access logs and URL-logging proxies record, and a request header is
not. `role` and `tid` stay in the query, because the load balancer hashes on `tid`.
The daemon and the CLI move to the header in 0.4.210; every earlier one sends the
JWT in the query (`token=`), and that keeps working. The browser role reads no
header: it takes the session cookie, or a query token from an older bundle.

| Dial carries | Judged on |
|---|---|
| `Authorization: Bearer <jwt>` | the header |
| `?token=<jwt>` only | the query, as before |
| both | the header; the query is not read, so a refused header is not rescued by a good query |
| `Authorization` with another scheme (Basic, NTLM, Negotiate) | the query, as if no header came |
| neither | refused |

Every check after that is the same for both forms: the audience, the `tid` claim,
the device's row (`refusal_reason`, deletion first) and its token generation. A
refusal of these upgrades is a `401` with `WWW-Authenticate: Bearer
realm="roomler"`, and `error="invalid_token"` when a credential arrived in either
form. A client tries the query form only on a refusal without that `error`: one
from a server older than the header, or one whose header was dropped on the way.
The shared rules live in `crates/remote_control/src/upgrade_auth.rs`.

#### How the daemon and the CLI dial (#3656)

From 0.4.210 every native dial puts its credential in an `Authorization: Bearer`
header whose value is marked sensitive: the daemon's control socket
(`agents/roomlerd/src/signaling.rs:2462`), its central and regional DERP sockets
(`agents/roomlerd/src/derp.rs:427`) and the CLI's tunnel-client socket. The URL
names the role and the tenant only. The rule is one function in each client
(`agents/roomlerd/src/ws_connect.rs:240`, `agents/roomler-cli/src/forward.rs:546`):

| The header-only dial hears | The client |
|---|---|
| `101` | is connected |
| `401` with `error="invalid_token"` (a server that read the credential and refused it) | stops: the daemon's FR-103 recovery and auth ladder take it from there, the CLI reports it |
| a bare `401` (a server older than the header) or a bare `400` (a regional relay older than it) | dials ONCE more with the credential in the query: `token=`, or `ticket=` for a relay |
| `401` with a challenge and no `error` (our server saw no credential: the header was dropped on the way) | dials once more in the query, the same way |
| `403`, `5xx`, a timeout or anything else | handles it as before, with no second dial |

A redial that upgrades notes its endpoint (the URL before its `?`), and the
client's dials there take the query form for 6 h (`QUERY_FORM_FOR`,
`crates/remote_control/src/upgrade_auth.rs:158`): a server or relay older than the
header costs one refused dial per endpoint every six hours, and one updated
meanwhile hears the header again the same day. The note is in memory, per
process. A redial refused too notes nothing, so a refused credential is offered in
the header first again next time. Each dial has its own 30 s limit
(`WS_CONNECT_TIMEOUT`, `DERP_CONNECT_TIMEOUT`, and the CLI's `WS_DIAL_TIMEOUT`,
new: the CLI's dial had none), so a dial that falls back can take two. The
daemon's control connection also ends its attempt at the order to stop (#5369):
the attempt has then failed and notes nothing, no outage, no carrier and no word
on the token (`unless_stopped`, `agents/roomlerd/src/signaling.rs`).

tungstenite writes a client's whole upgrade request at TRACE, the `Authorization`
line included, and marking the value sensitive does not reach that line. The
daemon's and the CLI's subscribers drop those lines whatever `RUST_LOG` asks
(`upgrade_auth::may_log`, `crates/remote_control/src/upgrade_auth.rs:243`), with a
global `filter_fn` beside the `EnvFilter` (`crates/agent-core/src/logging.rs:464`,
`agents/roomler-cli/src/cli.rs:917`). Not a directive, on purpose: a fixed
`tungstenite=debug` would raise those crates above the default `warn`, and any
target directive loses to a span-scoped one such as `[org]=trace`, which
`EnvFilter` lets win.

Delivery across pods: WS sessions are pod-local; chat, presence, and notification
events fan out through Redis pub/sub so every pod pushes to its own sockets. Each pod's
subscriber probes its own connection, so one that a lost Redis left deaf is found and subscribes
again within a minute of Redis answering, losing the events in between (at-most-once)
([multi-pod-scale-out.md](multi-pod-scale-out.md#the-subscriptions-3952)). On the pod
that holds a user socket, a delivery puts its message on that connection's queue and
returns, and the connection's writer sends it (#4657, [below](#connection-hygiene)).

## User plane (browser)

JSON messages, `{"type": "...", ...}`.

**Client → server**

| Type | Purpose |
|---|---|
| `media:join` / `media:leave` | Enter/exit a room call (mediasoup). FR-127 P1: a join may carry `caps: ["view"]` — this client will report what it renders, [below](#a-meeting-receives-what-is-visible-fr-127-p1). #5041: a rejoin's join may carry `replaces`, the connection its page's media rode before, which the server ends at once when it is the caller's own seat in the room ([below](#a-call-follows-its-pages-socket-5041)) |
| `media:produce` / `media:consume` | Publish / subscribe a track |
| `media:connect_transport` | DTLS-connect a transport |
| `media:producer_close` | Stop publishing |
| `media:producer_pause` | FR-30 — the OWNER paused or resumed one of their producers (camera off, mic muted); the room is told as `media:producer_paused` |
| `media:view` | FR-127 P1 — the viewer's WHOLE rendered set, `{ room_id, seq, video: [{ producer_id, w, h }] }`: the server resumes those video consumers and pauses the viewer's others; no reply |
| `media:play_audio` / `media:stop_audio` | Bot/audio playback control |
| `ping` | Keepalive |

**Server → client** (consumed by `ui/src/stores/ws.ts`)

| Event | Purpose |
|---|---|
| `message:create` / `update` / `delete` / `reaction` | Live chat |
| `call:message:create` | In-call chat |
| `room:call_started` / `call_ended` / `call_updated` | Call presence on the room list. A `call_started` comes only from the start that began the call, never from a start of a call in progress ([#5041](#a-call-follows-its-pages-socket-5041)). A `call_ended` the plan's meeting-length cap caused carries `reason: "plan_limit"`, `max_minutes` and `plan`. One sent because a person's membership ended carries `reason: "not_a_member"` and goes to each of their connections whose seat closed; one sent because the room was deleted carries `reason: "room_deleted"` and goes to each connection seated in the call's media, since the room's member list went with it ([below](#a-room-deleted-mid-call-ends-its-call)) |
| `room:call_ending_soon` | FR-115 P5 — the plan's meeting-length cap (Free: 60 minutes) warns the room's members five minutes before it ends the meeting: `ends_at` (epoch ms), `max_minutes`, `plan`. Shown only to those in that call |
| `typing:start` | Typing indicators |
| `notification:new` / `notification:unread_count` | Notification bell |
| `task:update` | Background-task progress |
| `media:error` | A `media:*` command did not run: `message` says why, `request` names the command it ends, so its page stops waiting for the answer (#5302, [below](#a-media-worker-that-does-not-answer-5302)). A join that was refused is not named: its page asks once more when its own wait ends |

The mediasoup signalling (`media:*`) carries router RTP capabilities, transport
parameters, and producer/consumer ids — the SFU forwards RTP between participants
without decoding it.

The meeting-length cap is a **sweep, not a timer** (FR-115 P5): every pod reads
the calls in progress every 30 s and decides each against the org's plan, and the
two writes it can make — the warning and the end — are conditional on the call it
read, so two pods warn and end a meeting once
(`crates/modules/conference/src/meeting_cap.rs:100`). A timer would have lived in the
pod that started the call and died with it on a rolling deploy. The design, its guards
and its one known gap are in
[FR-115 *Meetings, as built*](fr/FR-115-pricing-reshape.md#meetings-as-built-p5).

### The call session: join, leave, socket close, sweep (#3416)

A call is kept in two places. The room holds `conference_status` and `participant_count`,
the number of **people** in the call. Each person's `room_members` row holds `sessions[]`,
one entry per join, open while its `left_at` is null. A session carries the
`connection_id` of the page's socket, so one person can be in a call from several devices
and one device's leave closes only its own session. The count rises when a person's first
open session opens, falls when their last one closes, and the call ends at 0.

```mermaid
sequenceDiagram
    participant P as Call page
    participant S as Server (conference module)
    participant M as room_members.sessions
    P->>S: WebSocket upgrade
    Note over P: Join clicked: callConnectionId() waits for the id, up to 10 s
    S-->>P: connected {connection_id: C}
    P->>S: POST call/start, then POST call/join {connection_id: C}
    S->>M: push {connection_id: C, left_at: null}, the person's first: count +1
    P->>S: media:join on socket C
    alt the person leaves
        P->>S: POST call/leave {connection_id: C}
    else the tab closes
        Note over S: on_closed(C): the room from C's media, else from M by C
    end
    S->>M: close C's open session, or, if C never held one, the person's sessions with no id
    S-->>P: room:call_updated, or room:call_ended when the count reaches 0
```

| Moment | Where | What happens |
|---|---|---|
| Join | `ConferenceView.vue:701`, `stores/rooms.ts:274` `callConnectionId`, `:280` `joinCall`; server `call.rs:171`, `dao/room.rs:749` `join_participant` | The page waits up to `CALL_SOCKET_WAIT_MS` (`rooms.ts:264`, 10 s) for its socket's id (`stores/ws.ts:993` `waitForConnectionId`; the id comes with the `connected` frame, `ws.ts:410`), then starts the call and joins naming it. Past the bound it starts and joins nothing, and says why: "Failed to join call: Not connected to the server…" (`ConferenceView.vue:771`). A join on a connection that already holds a session closes that one first |
| A join that fails | `ConferenceView.vue:796` `leaveFailedJoin` | The page goes back to "Ready to join?" and leaves nothing behind (#5274): the store's `leaveRoom` stops the camera and the microphone and leaves the media room, the page says why, and then `leaveCall` tells the server, once more after 2 s if that fails. The Join button waits for that leave, 5 s at most ([below](#a-media-worker-that-does-not-answer-5302)). Not when the session ended (the store has left by itself), and not without a socket (a leave with no id would close the person's sessions on other devices). The list of participants is not part of the join: the call opens, and a failed read of it is asked again after 2, 5 and 15 s (`:654` `readParticipants`). A refused camera, or none, is told by the first click, and the next click joins without it, to listen (`:717`). A join that the person's own leave ended is no failure, and the page says nothing (#5423): they hung up, or switched to another call, while the browser still asked for the camera (`leaveRoom('person')`, `stores/conference.ts:950`). When the server ended the call in that time, the page still says that the join failed |
| One join at a time | `stores/conference.ts` `beginJoin`, `holdsRoom`; `ConferenceView.vue` `doJoin` | The newest join of the page is the only one. An earlier one that still runs has what it opened closed, stops at its next step and says nothing. Its own place in the call ends too, unless the newer join, or the call it opened, is in the same room. A camera could stay on after leaving a call that was joined twice |
| A join right after a hang-up | `joinRoom`, `joinAsked` | The media room's answer does not name its join, and a connection gets the answers in the order of its joins. So a join first waits until the last one on the same connection has its answer or has waited its 10 s. Without that it could take that one's answer, and the call had no sound and no picture. A leave frees the place of a rejoin that still runs (`leaveRoom`), so the next call never waits for a request of it that hangs |
| A shared screen | `stores/conference.ts:888` `startScreenShare` | Its picker and the server's answer both take their time, and what ends the share meanwhile wins (#5274): a hang-up, a rejoin (it brings another transport, which is what the share compares), or "Stop sharing" in the browser's own bar. The screen's track stops then, and nothing is said. A share that fails by itself stops the track too, and the page says why. One picker at a time |
| Leave | `useCallControls.ts` `hangUp` (the mini view, the phone's menu), `ConferenceView.vue` `leaveThisCall` and `confirmSwitch`; `rooms.ts:288` `leaveCall`, `call.rs:236`, `finalize_call_leave_db` (`call.rs:313`), `leave_participant` (`dao/room.rs:951`) | The page stops its media first and waits for nothing before that: a page still in the call joins it again by itself when its media fails ([#5410](#a-media-connection-that-fails-5410)), and would send the camera of a person who has hung up. Then the server is asked. From the mini view and the menu a failure is only logged. The switch from the Join button's dialog joins the other call after 5 s at most. The page's own Leave, and a switch in place (the Active Calls menu), do not need the server ([#5440](#a-hang-up-without-a-network-5440)). The request names the socket's id at leave time and closes that connection's open session. With no body (older clients) it closes every open session of the person in the room |
| Socket close | `ws_media.rs:84` `on_closed` | The leave the page never sent. The room comes from the socket's media (`media:join`), else from Mongo by the connection id (`:137`), and the same leave runs naming the socket (`:144`) |
| Socket back | `stores/conference.ts:1069` `onSocketBack`, `:1095` `rejoin` | The page's side of a socket close: a page in a call whose socket came back under another connection enters the call again on it, session and media ([below](#a-call-follows-its-pages-socket-5041)) |
| A miss | `dao/room.rs:973`, the close itself `close_sessions` (`:1047`) | A leave or a socket close whose connection **never held** a session in that room closes the person's open sessions there that have no connection id: a page whose join went out before its socket had an id, or an older client's. A connection that holds its own session never touches them. Nor does one that held a session and closed it, because it is leaving twice: a repeated leave, a leave racing its socket's close, a leave after the call ended. A closed session keeps its `connection_id`, so the filter can tell (`$ne` on `sessions.connection_id`) |
| Sweep | `maintenance.rs` `close_orphaned_call_state`, every rollup cycle | Closes the open sessions in rooms that are **not** `in_progress`. A room in progress is skipped, so the sweep never reaches a session that keeps its call's count above 0 |
| Nobody in it | `call.rs:41` `start_call_after_an_orphan` (`:641`), `dao/room.rs:1287` `end_orphaned_call` | A call in progress that has held nobody for a minute, such as a start whose join never came, has no leave left to end it. The next `call/start` ends it and begins a new one, which tells the room ([below](#a-call-left-in-progress-with-nobody-in-it-5048)) |
| Nobody carries it | `maintenance.rs` `end_calls_nobody_carries`, on every pod: at boot and each minute | A call that no session will ever end: its open sessions name no process, or it was started and nobody joined ([below](#a-pod-that-starts-leaves-the-calls-of-the-others-5328)). A server's start used to end every call in progress here |
| Pod gone | `maintenance.rs` `end_call_sessions_of_gone_pods`, on every pod: at boot, whoever holds the lease, and each minute | A dying pod runs no socket's close, so its people's sessions stay open. Each one whose connection a gone process held leaves the call as its socket's close would have had it leave ([below](#what-a-pod-that-is-gone-leaves-open-5056-5059)) |
| Room deleted | `crates/modules/chat/src/room.rs:373`, `dao/room.rs:348` `cascade_delete` | The room's `room_members` rows go with its document, and their sessions with them. The call ends for everyone in it, on the pod serving it ([below](#a-room-deleted-mid-call-ends-its-call)) |

When the sweep's read of the rooms in progress fails, the pass closes nothing and says so in one
warning; the next cycle asks again (#5332).

What a leave naming connection C may close:

| The open session | Closed? |
|---|---|
| the person's, connection C | yes |
| the person's, no connection id | only when C never held a session in that room |
| the person's, another connection | never: that is their other device |
| another person's | never: the update is keyed by the leaver's own `user_id` |

**Why a miss closes every session with no id, not only the oldest.** Such a session names
no device. On a miss the leaver's own session is among them, if it has one, and nothing
says which. Closing only the oldest would leave the leaver listed whenever an older dead
one sits beside it, which is the bug itself. Closing them all always takes the leaver out.

**What it does not heal.** Since #3416 the page never sends a join without the id, so
sessions with no id come only from older cached bundles, and these three cases last only
while those are in use:

1. A dead session with no id beside a later session of the same person that has one: that
   later session's leave closes only its own. It is closed once that call has ended.
   An older bundle leaves exactly this when its first `media:join` finds the socket not
   open yet. The store's retry (`stores/conference.ts:355`) joins again on the open socket,
   this time with the id, so the person holds both sessions, and the page's leave closes
   the scoped one.
2. Two devices of one person that both joined without an id (both older bundles, both
   raced): a miss from one closes both, so the other drops off the list while still in the
   call, and a call the person was alone in ends.
3. A page whose socket redialled mid-call held nothing under its new id, because the old
   socket's close took its session, so its Leave was a miss, and closed the person's
   sessions with no id in that room: an older bundle's, on another of their devices.
   Healed since #5041: the page enters the call again on the new connection
   ([below](#a-call-follows-its-pages-socket-5041)), so its Leave names a connection that
   holds a session. With `roomler-call-rejoin` at `'0'` it is as before.

The disconnect cleanup reaches a session only through the socket's media or its own id,
so a socket that was never in the call, such as another tab of the same person, closes
nothing.

**Tests.** The #3416 block in `crates/tests/src/conference_tests.rs:2084`: a join with no
body, then a leave or a socket close; two devices; another person's session; a device that
already left, leaving again; a repeated leave; a socket never in the call. `ui/src/__tests__/stores/rooms.spec.ts:296`: the wait
and the refusal. `ui/e2e/conference-fast-join.spec.ts` holds back the socket's frames until after
the click, against a real API, and reads the outcome from the server's participant list.

### A hang-up without a network (#5440)

The red button on the call page stops the camera and the microphone and closes the call view at
once, before the server is asked (`leaveThisCall`, `ConferenceView.vue:846`). It used to wait for
the answer: without a network the leave failed, nothing caught that, and the page stayed in the
call view until a second press. The page then says "Ready to join?", and its Join button waits for
the leave, 5 s at most.

| The leave | The page | The list of the call |
|---|---|---|
| is taken | goes on to the dashboard | the person is off it |
| fails, is refused, or has no answer after 5 s | stays at "Ready to join?" and takes a new socket (`forceRedial`), as after [a failed join](#a-media-worker-that-does-not-answer-5302) | the server ends the old socket's part at its close, as a closed tab's. A leave that still arrives names the old connection, so it does not end the next join |
| is not sent, because the page's socket is gone | stays at "Ready to join?" | the same. A leave that names no connection would end the person's calls on other devices too |

Without the server the page does not go on to the dashboard, because that page's code may not be
loaded yet. The import then fails, and the reload that follows it (`utils/staleBuild.ts`) ends at
the browser's error page.

A switch to another room's call on the same page leaves the first call the same way, and goes on
after 5 s at most.

**What it does not cover.** The mini view, the phone's menu and the switch from the Join button's
dialog stop the media at once too, but they take no new socket: the one they have may carry the next
call or a remote-control session. If their leave fails while that socket lives on, the person stays
on the list until it ends.

**Tests.** The #5440 block in `ui/src/__tests__/views/ConferenceViewTwoJoins.spec.ts`: a leave that
fails, hangs, is refused or is slow, one that arrives after the next join, a socket that is gone as
well, and the switch.

### A media worker that does not answer (#5302)

One connection's messages run one after another (`crates/api/src/ws/handler.rs:496`),
so a request to the media worker that is not answered holds everything the person sends
behind it. On production the first track of one join had no answer for about a minute, and
the `media:leave` sent behind it was acted on only after that. What stood still that time is
not known, and the worker is one of several things a message waits for (see the log, below).
Its part of the wait has an end now: each step that asks the worker something for a person's
message is answered within 3 s or given up.

```mermaid
sequenceDiagram
    participant P as Call page
    participant S as Server (this connection's messages)
    participant T as The request's own task
    participant W as Media worker
    P->>S: media:produce
    S->>T: ask
    T->>W: produce
    P->>S: media:leave (waits behind the produce)
    Note over S: 3 s, one warning: room, kind, waited_ms
    S-->>P: media:error {request: media:produce, message}
    Note over P: says why, stops the camera and the microphone
    S->>S: media:leave: the seat closes
    W-->>T: the producer, late
    Note over T: dropped, which closes it, and recorded nowhere
```

| `kind` in the log | The message that waits | What else its 3 s hold |
|---|---|---|
| `create_router` | the join, or `call/start`, that opens the room | a `call/start` goes on without its answer (`call.rs:60`): the call has begun, so its members are told, and the first join asks for the router again |
| `create_transports` | `media:join` | both transports: one without the other is no seat |
| `connect_transport` | `media:connect_transport` | |
| `produce` | `media:produce` | |
| `consume` | `media:consume` | the wait for the viewer's turn, and the resume |
| `view` | `media:view` | the wait for the viewer's turn. The consumers it asked for are set again by the next report, whatever their flag says (`unsettled`, `media/room_manager.rs:75`) |
| `producer_pause` | `media:producer_pause` | the room is told of the pause all the same: it is what the person did |

| Bound | Where | Why this long |
|---|---|---|
| 3 s a step | `ANSWER_WITHIN`, `media/answer.rs:37`; asked in `Question::answer` (`:131`) | A page waits 10 s for an answer (`stores/ws.ts:949` `waitForMessage`), and a join's first track waits for two steps in a row, its transport's connect and the produce. For a person who is alone in the call both and the way there and back fit. With others there, a consume and a view report can be ahead of them, which is 12 s if the worker answers none of the four: the page's own wait ends first, and it says so in its own words |
| 120 s for a late answer | `LATE_WITHIN`, `media/answer.rs:46` | A request given up is not taken back, because the worker may still run it: its task waits on, and drops what comes, which closes it. After 120 s the task lets go, or a request that is never answered would keep a transport's ports for the life of the process; what comes even later stays in the worker until its transport or its router closes, and a router for good |
| 5 s on the bus | `forward_media_cmd`, `media_cluster.rs:237` | A command forwarded to the pod that serves the call waits longer than that pod waits for its worker. At the bus's usual 2 s a live pod with a slow worker was taken for a dead one, and lost its claim on the call. A view report keeps the 2 s: one that is lost costs no claim, and the next one follows |
| 5 s for the leave | `LEAVE_WAIT_MS`, `ConferenceView.vue:776` | The Join button waits for the leave of a join that failed, and for the page's own ([#5440](#a-hang-up-without-a-network-5440)), so that a leave that arrives late does not end the next join. Past 5 s the page takes a new socket (`stores/ws.ts:345` `forceRedial`): the server ends the old connection's part of the call at its close, the next join waits for the new connection's id, and the late leave does not name that one. Only while the person is still on that page: from another one they can be joining another call on this socket, or be in a remote-control session signalled over it |

The page ends its wait for the command that `request` names (`stores/conference.ts:570`
`handleMediaError`, `stores/ws.ts:974` `failWait`): a track that failed ends the join with
the server's words, and a join that failed is asked once more at once. So is another person's
track (`stores/conference.ts:690` `consumeProducer`): if the second ask fails too, the console
has one line, and the next track is asked for. A join that the server refused comes without its
name, so the page waits out its 10 s, asks once more, and then says what the server said
(`stores/ws.ts:983` `noteWait`). A page that hears nothing at all says so after its own 10 s.

In the server's log, `the media worker did not answer in time; the request is given up` is the
one warning of a step that was given up, and `the media worker answered a request that was
given up` says how long it took (`took_ms`). Read them in the log of the pod that **serves** the
call: a command forwarded from the pod of the person's socket asks the worker there. A page that
waited in vain while the serving pod wrote neither was not kept waiting by the worker, and that
is all it says. A join waits for these as well, and none of them writes that line:

- MongoDB: a join is admitted before and after it is seated (`ws_media.rs:279`, `:546`), and
  the org is read for its plan (`:492`);
- Redis: which pod serves the call, and its claim (`media_cluster.rs:88`, `:139`);
- the bus between the pods, for a forwarded command and for its answer;
- the page's own connection.

### A call follows its page's socket (#5041)

The server ends a connection's part of a call when its socket closes (`on_closed`, above):
its media, its session, and the call itself when that connection was the last one in it. A
page whose socket came back under another connection held nothing there. Its tiles froze,
its transports only logged `failed` (since #5410 [a failed one joins again too](#a-media-connection-that-fails-5410)), and nothing joined again, whatever ended the socket: a
pod roll, a phone's network change, or the page's own redial of a socket that delivers
nothing down (#5046). The store, which holds the call while the page moves between the
call page and the mini view, now enters the call again on the socket that came back.

```mermaid
sequenceDiagram
    participant P as Page (conference store)
    participant W as Socket (ws store)
    participant S as Server
    participant O as The others in the call
    Note over P,S: in the call on connection C1
    W--xS: C1 ends (a roll, a blip, a redial)
    Note over S: on_closed(C1) now, or up to 90 s later on a half-open socket
    W->>S: dial
    S-->>W: connected {connection_id: C2}
    W-->>P: ws:reconnected
    Note over P: close the media, keep the call and the mic and camera choices
    P->>S: POST call/start, POST call/join {connection_id: C2}
    Note over S: a start of a call in progress tells no one
    P->>S: media:join on C2 {replaces: C1}
    S-->>O: media:peer_left C1, when C1 still holds its seat
    S-->>P: the transports, then the others' producers
```

| Step | Where | What it does |
|---|---|---|
| The trigger | `stores/ws.ts:462` dispatches `ws:reconnected` on every connect after the first; the store listens from its join (`stores/conference.ts:550`) to its leave (`:958`) | `onSocketBack` (`:1069`) acts when the page is in a call whose media or session is on another connection than the socket's (`ridesThisSocket`, `:1063`). The media's connection is the one its join was answered on (`:384`); the session's is the one the rejoin named, or the join's own retry (`:364`) |
| The rejoin | `rejoin` (`stores/conference.ts:1095`), one pass in `rejoinOnce` (`:1206`) | Closes the media with `dropMedia` (`:993`): what a leave closes, without leaving, and `media:leave` only when the media rides this socket. Then it runs the page's own join: the start (`:1258`), since a call the person was alone in ended with the old socket; the join naming the new connection (`:1260`); `media:join` naming the connection the media rode before (`:1265`); the transports, the producers, and the participant list again |
| The start tells no one | `crates/modules/conference/src/call.rs:41`, `:95` | `call/start` sends `room:call_started` and `notify_call_started` (a bell row for every member, a web push to the ones offline) only when it flipped the room to `in_progress`. A start of a call already in progress, which every rejoin sends and so does every person's own Join, still claims or routes the media room, which a roll needs (the room is pod-local, and a new pod's boot ends every call), and tells no one. So a roll in a meeting tells the room once, from the first page back, and a Join into a running call never does. A start that finds the call in progress with nobody in it for a minute ends it first, so its transition tells the room ([#5048](#a-call-left-in-progress-with-nobody-in-it-5048)) |
| The connection it replaces | the page: `joinRoom`'s `replaces` (`stores/conference.ts:323`), the connections its media rode (`:181`, `:386`), skipped (`:769`); the server: `crates/modules/conference/src/ws_media.rs:661` | The old socket's close can reach the server after the rejoin's join: on a phone's network change, or on a socket a middlebox holds open, which the server ends only at its 90 s receive deadline. Until then the old connection held its seat: the others saw a frozen tile of this person beside the live one, and the page was sent its own old producers. Now the join names the connection the media rode before, and the server ends that connection's media at once, as its own `media:leave` would: `media:peer_left` to the others, and its call mark. The page also never consumes a producer from a connection it held in this call |
| Whose connection a join may end | `media_gate::seat` (`crates/modules/conference/src/media_gate.rs:151`) | Only the caller's own seat in the room joined: the seat is resolved as this user's. Another person's connection, the caller's seat in another room, an id that names no one, and the joining connection itself are left as they are. The page names only a connection its own media rode, so a second device or tab of the same person is never named. The old seat ends after the new one exists, so a person at the plan's participant limit still counts as present |
| The person's choices | `sendCamera`, `stores/conference.ts:652` and `:675` | A microphone or camera the person turned off is off before its track is produced, so not one frame of it goes out. Its producer is then paused and announced, as the person's own toggle does. The person's own preview starts with the camera off as well. A first join starts unmuted with the camera on, because every leave resets both, so there this changes nothing |
| One at a time | `rejoin` | A trigger while a rejoin runs makes it run once more when it ends, if the socket changed under it or the room moved pods again, up to 3 passes (`REJOIN_PASSES_MAX`, `stores/conference.ts:31`). A folded room overrides a pending socket change: its pass runs even on the socket the call already rides. At the cap, with the socket changed again or the room moved again, the page leaves the call with the snackbar below (`:1120`), rather than rest on a connection that is gone |
| A leave wins | `callEpoch` (`stores/conference.ts:184`), moved by every leave (`:949`); `undo` (`:1241`) | The person's Leave, or the server's `room:call_ended`, stops a rejoin in flight. The rejoin undoes only its own steps: the media it brought up, the camera it opened and the session it opened, never a call the person joined since, or is joining |
| Who brings the camera (#5280) | `rejoin` (`stores/conference.ts:1095`), `produceLocalMedia` (`:589`) | The browser's camera question can stay open for minutes, and the socket can come back meanwhile. The rejoin runs at once then, or the server would hold no part of the call for this page. It brings back only what the page had when it began: with no camera stream it asks for none. The page's first join, which asked, waits for the rejoin and sends on the transport that one brought up. A rejoin that starts while the first join already sends takes the camera over, and its outcome is that join's. A person who joined to listen has no stream either, so they stay in the call and are not asked. One whose camera is switched off has a stream. A rejoin that had a camera opens it again, and some browsers ask the person again then |
| A failed rejoin | `stores/conference.ts:1295` | The page leaves the call as a leave does, and tells the person why: "The call dropped with the connection, and joining it again failed: …" Not when the socket came back once more, or the room moved once more, while that pass ran: the next pass follows it, within the three |
| A folded media room | `handleRoomClosed`, taken from the start of the join (`joinRoom`) to the leave (`leaveRoom`) | `media:room_closed` with `rehomed` goes through the same store rejoin, from the call page and the mini view alike: the store takes the message itself while in a call. A roll can fold the room and end the socket together, and that runs one rejoin, not two joins. On the socket the call already rides, it asks for the media alone ([#5325](#a-pod-that-stops-gives-its-calls-away-5325)) |
| The switch | `CALL_REJOIN_KEY` (`stores/conference.ts:17`), `callRejoinOn` (`:19`) | `localStorage['roomler-call-rejoin'] = '0'` is master's behaviour: a redial leaves the call as it was, and a folded room goes to the call page's own rejoin (`ConferenceView.vue:626`), which the page hands the store (`setRehomedWhenOff`, `stores/conference.ts:1339`) and takes back when it leaves the call or unmounts (`:1344`). It is read at every trigger. The server's half has no switch: a first start tells the room as before, and an older page sends no `replaces` |

The call stays `isInCall` throughout the rejoin. So the mini view stays on screen, and the
stale-build watch, which never reloads out of a call (`AppLayout.vue:794`), does not reload
the page in the gap.

**What it does not cover.**
- A screen share ends with the old media, and does not start again: `getDisplayMedia` waits
  for the person's own click.
- A socket that ends after `call/join` and is back before `media:join` goes out leaves the
  first join's session on the old connection: the page knows only the media's connection.
  The join's own retry covers a socket that ends while the answer is awaited (`stores/conference.ts:355`).
- Everyone else in the call sees this person leave and come back (`media:peer_left`, then
  their new producers).
- A call left `in_progress` with no one in it, such as a start whose join never came, or a
  room leave whose owner pod did not answer (`revoke.rs`), was started again silently: the
  start that would tell the room found the call already in progress. Since #5048 a start
  that finds the call held by nobody for a minute ends it and begins a new one, which tells
  the room once ([below](#a-call-left-in-progress-with-nobody-in-it-5048)). A call that emptied
  ends by the sweep within a minute or two (#5056), one that nobody joined when its pod is gone.
- After a failed rejoin the call page's toolbar stays over no call: the page's `joined` does
  not follow the store's `isInCall`, as after master's `room:call_ended`. A follow-up.
- A pass whose media landed on the newest socket while its session is on the one before
  runs the whole join again, a second camera open included, where `call/join` alone would
  do. It takes a socket that comes back twice within one rejoin.
- A rejoin opens the camera even while the page is hidden. A browser that refuses
  `getUserMedia` there leaves the call with the snackbar, where waiting for the page to
  come back would have joined it again. Not seen in the field yet.

**Tests.** `ui/src/__tests__/stores/conferenceRejoin.spec.ts`: the rejoin on the new
socket, the person's choices, one rejoin at a time, a leave during a rejoin, a failed
rejoin, and the three cases that change nothing (the same connection, no call, the
switch); then the connection a rejoin names to replace, the page's own old producers left
unconsumed, a folded room from any page and with the switch at `'0'`, the cap, the camera
a leave lets go of, and a folded room during a rejoin.
`ui/src/__tests__/views/ConferenceViewRoomSwitch.spec.ts`: the page registers no
`media:room_closed` handler of its own, hands the store its `'0'` rejoin, and takes it back
when it unmounts. `crates/tests/src/conference_rejoin_tests.rs`: a start of a call in
progress sends no `room:call_started` and rings no bell; a join naming its page's old
connection ends that connection's media at once; a join ends no connection but the
caller's own in the room.

### A pod that stops gives its calls away (#5325)

A pod that stops in good order (a roll, a drained node) ends the media of every call it
serves. The people whose socket is on it notice: the socket closes, and the page joins again
([above](#a-call-follows-its-pages-socket-5041)). A person can also be in the call from a socket
on another pod, because a socket is placed by organisation: a page that came from another
organisation keeps that one's socket. Nobody told that person. Their picture and sound stopped,
and the page did nothing until its own socket closed too, 12 s later in the roll where it was
read, and never when only the one pod goes. The stopping pod now tells them, once the room is
free to open elsewhere.

```mermaid
sequenceDiagram
    participant A as Page, socket on pod 1
    participant P1 as Pod 1, serves the call
    participant R as Redis
    participant P2 as Pod 2
    participant B as Page, socket on pod 2
    Note over P1: SIGTERM: from here it takes no room and no join from another pod
    P1->>R: delete the room's claim, if it is still mine
    P1->>R: media:room_closed {reason: rehomed} for B's connection
    R->>P2: the word
    P2->>B: the word
    B->>P2: media:leave, media:join on the same socket
    P2->>R: claim the room
    P2-->>B: the transports of the room pod 2 opened
    P1--xA: the process ends, and the socket with it
    Note over A: its page dials again, and joins the call on the new socket
```

| Part | Where | Rule |
|---|---|---|
| Stopping comes first | `media_cluster.rs` `Handover::begun`, read by `claim_missing`, `handle_media_cmd_rpc` and `refresh_media_claims_once` | The pod goes on serving until its process ends: its listener until `shutdown_cleanup` returns, its sockets, its bus and its loops up to 3 s more. A forwarded join, a `call/start`, a join on a socket of its own and the claim refresh each brought a released room back to it, under a claim that then named a dead pod for up to 30 s. So it marks itself as stopping before it releases anything, and none of the four claims a room after that |
| A join that still reaches it | `handle_media_cmd_rpc`, `forward_media_cmd` | The other pod may have read the claim just before its release. The stopping pod refuses the forwarded join and names no owner; the pod that asked removes that record and serves the join itself. A join that was under way is finished, and its person is told afterwards |
| The claim, then the word | `hand_over_rooms` | Room by room. A page joins again the moment it is told, and would land on the stopping pod while the claim still names it |
| Two people told at once | `claim_missing` | Their joins can both read that nobody holds the claim. One wins it, and the other one, which finds this very process as the owner, opens the room as well: `create_room` keeps the first. It used to be answered "Room does not exist" and to wait 10 s for its next try |
| Who is told | `tell_moved` | Each connection of the room whose socket is on another pod, once. Not those on the pod's own sockets: with the word, their page would join on the socket that is about to end, wait 10 s there for an answer, and join again on the next one. Without it, it is back about 3 s after the socket's end |
| What the page asks for | `stores/conference.ts` `rejoinOnce` | The media alone, when the call and its session are on the socket the page still has: the room took nothing else with it. `call/start` and `call/join` go to the pod the organisation is pinned to, often the stopping one. It answers 502 for a moment, and a page that waited for them left the call over it. If the join of the media gets no answer, the page sends both and joins once more |
| A first join on its way | `joinRoom`, `movedWhileJoining` | The page listens for the word from the start of its join. One that comes before the join is done is followed right after it |
| The bound | `HANDOVER_BOUND`, 2 s | For all rooms together, 32 at a time. 200 rooms with a person each took 22 to 34 ms (nine runs) on the test runner; the bound is for a Redis that does not answer |

**A pod that crashes tells nobody**, and neither does a hand-over that the bound cut off. A page
whose socket is on another pod then goes by its own media connection
([below](#a-media-connection-that-fails-5410)). The people on the crashed pod's sockets come back
by themselves, as in a roll.

**Tests.** `crates/tests/src/media_handover_tests.rs`: the word and the next join on the pod
that stays, the order of claim and word as Redis sees it, nobody told twice and nobody on the
pod's own sockets, a join that reaches the stopping pod, one that was under way, two people who
join at once, the ways a room could come back, 200 rooms, and a Redis that does not answer.
`ui/src/__tests__/stores/conferenceRejoin.spec.ts`: the media alone, the session as well when the
socket changed, a call that ended meanwhile, a room that is nowhere, a person who leaves in that moment, and a
first join on its way.

### A media connection that fails (#5410)

A pod that crashes tells nobody. A person whose event socket is on another pod kept the call on
the screen without picture and sound: the transports went to `failed`, which the store only
logged, and the `media:view` report every 15 s found no seat and got no answer. They came back by
leaving and joining, or when their own socket ended. Now the page joins again by itself once a
transport has `failed` while its socket is open.

```mermaid
sequenceDiagram
    participant P as Page, socket on pod 2
    participant P2 as Pod 2
    participant R as Redis
    participant P1 as Pod 1, served the call
    Note over P1: crashes: no word, and its claim stands for up to 30 s
    Note over P: disconnected after 5 to 8 s, failed after 16 to 18 s (Chromium) or 24 to 30 s (Firefox)
    P->>P2: media:leave, media:join on the same socket
    P2->>R: media:leave for pod 1
    Note over P2: no answer within 2 s: pod 1 is taken for dead
    P2->>R: delete pod 1's claim, if it is still that one, and claim the room
    P2-->>P: the transports of the room pod 2 opened
```

| Part | Where | Rule |
|---|---|---|
| The trigger | `stores/conference.ts` `onMediaState`, `followMedia` | A transport of the call is `failed`. `disconnected` starts nothing: a break shorter than the time to `failed` mostly heals by itself, and in the measurement below no connection came back after `failed` |
| One mechanism | `rejoin('failed')` | The rejoin that a moved room and a returned socket use, so one runs at a time. A rejoin for either of those cancels a try that waits, and closes the transports, which then say nothing more |
| What it asks for | `rejoinOnce` | The media alone, as for a room that moved: the call and the session are on the socket the page still has |
| What the server does | `forward_media_cmd`, `prune_owner_record` (`media_cluster.rs`) | Nothing new. The leave waits 2 s for the dead pod (`RPC_DEADLINE`), and the pod that asked deletes that pod's claim. The join behind it finds the room free. A join with no leave before it waits 5 s. The page waits 10 s for an answer |
| The old seat | | Went with the pod's memory. When the server lives and the person's own network broke, the `media:leave` ends it before the join. Nobody sees the person twice |
| A track announced twice | `handleNewProducer`, `askedFor` | People whose media failed with one pod join again within the same second. A track that starts while a join is seated is announced to every seat and in that join's own list. The page asks for it once: read before that, a person's sound or picture came twice |
| The next tries | `RECONNECT_PAUSES_MS` | At once, then 5, 10, 20, 40 and 60 s after the try before got nowhere. After the sixth the page stops. A connection that ran for a minute, or a new socket, starts the count again (`RECONNECT_HELD_MS`, `onSocketBack`) |
| A try that got nowhere | `RECONNECT_CONNECT_MS` | No answer to the join, a new connection that `failed`, or one that still says `connecting` after 20 s: Chromium would say so for 133 s |
| It stays in the call | `rejoinOnce` | A try that fails does not leave the call, unlike a failed rejoin on a new socket. After the last one the person is where they were before this change, and the page says so |
| The word | `mediaLink`: `up`, `reconnecting`, `lost` | On the call page, in the mini view and in the phone's call menu, from `disconnected` on |
| Camera and microphone | `dropMedia`'s `keepCamera` | They run on from try to try. Opening them again would ask the person in some browsers, and a page in the background may be refused. A camera that ended meanwhile is opened again |
| Hanging up meanwhile | `useCallControls.ts` `hangUp` | The media, the camera and the pause before the next try end at once, then the server is asked. A request that fails or hangs brings nothing back |
| The switch | `CALL_REJOIN_KEY` | `'0'` turns this off with the rest |

**When it is the person's own network.** The page cannot tell that from a crash, so the same tries
run, and each case was held against what happened before:

| Case | What happens |
|---|---|
| A break shorter than the time to `failed` | Nothing but the word. The connection comes back by itself |
| A longer break with the socket still open | Before, the call stayed dark for good. Now it comes back with the try that runs when the network does, or with the next one. The others see the person leave and come back at each try, six times at most |
| The socket is gone as well (another network, a computer that slept) | No try is made and none is used up. The socket's return joins the call again, as before |
| The socket is dead and the page does not know it yet | The try goes out on it and gets no answer. The page asks the socket for a sign of life at the same time, so a dead one is replaced within about half a minute and not after up to a minute and a half (`checkDownward`). When the next socket is there, the join that waits is asked again on it at once, and names the seat it replaces |
| A network that lets no media through at all | A call in which no media ever ran is left as it was: a new join would find the same network. One in which media ran before uses its six tries up |
| A relay that went away | The join brings new relay credentials and a new connection |
| A page in the background | Its timers run late, so its tries do. No camera question comes up |

**Measured**, first the browsers alone: two pages and a forwarder between them that goes dark
(Chromium 151, Firefox 153). From the last packet, and in the last column, read in the call below,
from the join:

| | `disconnected` | `failed` | The longest break that healed by itself | A new connection in the dark says `failed` |
|---|---|---|---|---|
| Chromium | 5.6 to 6.2 s | 15.6 to 15.9 s | 16 s | after 133 s |
| Firefox | 5.0 to 7.6 s | 25.9 to 26.3 s | 20 s | after 13 s |

Then a call of three, A with its socket on the pod that has the media and B and C on the other one:
two processes of a production image in containers, the first one killed with `SIGKILL`. The times are
B's and C's, from the kill, watched for 100 s:

| What happens | The page before | The page now |
|---|---|---|
| The pod is killed, Chromium | `failed` at 17.6 s, no join, never back | Join at 17.6 s, picture and sound at 18.1 to 19.3 s |
| The same, Firefox | `failed` at 28 to 30 s, no join, never back | Join at 26 to 30 s, picture and sound within a second of it |
| The same, and A's person is gone too: the first to ask meets the dead pod's claim | Never back | Join at 17.6 s, picture and sound at 20.0 s |
| The same, and the killed process is back under its name after 5 s | Never back | Join at 17.6 s, picture and sound at 18.1 to 18.3 s |
| No kill, the media ports are shut for 10 s | Back at 12 s, no join | The same, with the word meanwhile |
| No kill, the media ports are shut for 60 s, Chromium | Never back | Second try at 43 s, back at 63 s |
| The same, Firefox | Not read | Third try at 66 to 68 s, back at 69 to 70 s |

B's and C's pages did not load again, asked for no camera and sent no request for the call.

**What it does not cover.**
- A shared screen ends with the old media, as in every rejoin.
- A person who only listens sees the word go when the join is answered, not when the first sound comes.
- A crash of the pod that a person's own socket is on is the socket's return
  ([above](#a-call-follows-its-pages-socket-5041)), with that path's requests and its limits.

**Tests.** `ui/src/__tests__/stores/conferenceRejoin.spec.ts`: the join on the open socket, the
pauses and their end, a connection that never comes up, a break that heals, one join beside a
room that moved and beside a socket that comes back, a dead socket under a try, the camera kept,
a track announced twice, a muted person kept muted, a leave and a hang-up meanwhile, and what is
left alone. `composables/useCallControls.spec.ts` and `views/ConferenceViewRoomSwitch.spec.ts`: the
media is down before the server is asked, on a hang-up, a switch and a Leave.
`ui/src/__tests__/views/ConferenceViewTwoJoins.spec.ts`: a call that is joined twice, in each order of
the answers, and one joined right after a hang-up: one camera, the others' sound and picture, and
nothing left after the leave.
`ui/src/__tests__/views/ConferenceViewNoAnswer.spec.ts` and `components/MiniConference.spec.ts`: the
word. `crates/tests/src/media_handover_tests.rs`: a pod that is gone without a word, its claim
standing, and the page's leave and join, and its join alone, served by the other pod in time.

### A call left in progress with nobody in it (#5048)

A call can stay `in_progress` with nobody in it, because nothing that ends a call reached
it:
- a start whose join never came: the call never had a session, so no leave can bring its
  count to 0 and end it;
- a last leave whose end never ran: the leave closed the session and the count
  (`dao/room.rs:951` `leave_participant`), and the pod went before
  `settle_call_after_departure` (`call.rs:354`) ended the call;
- a room leave whose owner pod did not answer (`revoke.rs:223` `room_membership_ended`).

Since #5047 a start tells the room only when it flips the call to `in_progress`, so the
next start of such a call found it in progress and began it again in silence: nobody was
rung, though for the room a call was starting. Now a start that finds the call held by
nobody for a minute ends it first, and its transition tells the room once.

```mermaid
flowchart TD
    S["POST call/start"] --> Q{"in progress, count 0,<br/>no session open,<br/>begun and emptied 60 s ago or more?"}
    Q -- yes --> E["end it: one conditional write,<br/>its stats record closed as orphaned"]
    Q -- no --> T
    E --> T{"start_call: did this start<br/>flip the call to in_progress?"}
    T -- yes --> N["room:call_started, and a bell for<br/>every member but the caller"]
    T -- no --> Z["tells no one"]
```

| Part | Where | Rule |
|---|---|---|
| The check | `crates/modules/conference/src/call.rs:41`, `start_call_after_an_orphan` (`:641`) | Every `call/start` runs it before its transition (`start_call`). A check that fails is logged, and the start goes on as before it |
| Nobody in it | `crates/services/src/dao/room.rs:1287` `end_orphaned_call` | The call is `in_progress` with `participant_count` 0, no session of the room is open, and none closed within the window |
| The window | `ORPHANED_AFTER` (`call.rs:605`), 60 s | Counted from the later of the call's start (`actual_start_time`) and the last close of a session in the room. A call begun or emptied seconds ago is no orphan, however long the meeting has run |
| The end | `dao/room.rs:1298` | One `find_one_and_update` on the room with every condition in its filter, writing what `end_call` writes: `ended`, `actual_end_time`, `current_call_id` unset. Of two pods' starts racing, one ends the call and one wins the transition. A join landing between the sessions' read and the room's write pushes its session before it bumps the count, so its session belongs to the new call |
| The stats record | `call.rs:654` | The orphan's `call_sessions` record closes with `end_reason: "orphaned"` (`ORPHANED`, `:611`). The new call gets its own, as every transition does |
| Left out | | No `room:call_ended`: the start that follows at once says the call is on, and a page rejoining that room would take an end as its leave (`ui/src/stores/ws.ts:906`). The media room stays: the start claims or routes it (`call.rs:56`), and the new call takes it over |

**A pod roll is never taken for an orphan.** What each moment of a roll leaves in the store:

| Moment | What the store holds | What a rejoining page's start does |
|---|---|---|
| The dying pod exits | On SIGTERM it runs `shutdown_cleanup` and exits 3 s later without ending its user sockets (`crates/api/src/main.rs:375`), so their close (`crates/api/src/ws/handler.rs:671`) never runs. Every session stays open, the count up, the call in progress | Sessions are open: no orphan. The page's start (`stores/conference.ts:1050`) and join (`:1052`) tell no one |
| A new pod boots | It leaves the calls that go on, and the sessions of a process gone for less than a minute ([below](#a-pod-that-starts-leaves-the-calls-of-the-others-5328)). Until #5328 the first pod to boot ended every call in progress | Sessions are open: no orphan |
| The leaves ran, the end did not | Every session closed seconds ago, the count 0, the call in progress since long ago | The room emptied within the window: no orphan |

**Tests.** `crates/tests/src/conference_rejoin_tests.rs`: two orphans, a start whose join
never came and a last leave an hour ago whose end never ran, are each ended by the next
start, which tells the room once and rings every member but the caller once; the orphan's
stats record closes as `orphaned`. Then the three moments of a roll above, which tell the
room no more than master does. Against master the two orphans fail and the three rolls
pass. A window of 0 fails the rejoin of a call that ended meanwhile, and a window counted from the
call's start alone fails the roll whose leaves ran.

Two more hold the check itself (#5056): a start while a session is open and not counted yet
leaves the call, and fails without the filter's `{ left_at: null }` branch; three pages'
starts at once of one orphan begin one call, ring once, and leave one record `orphaned` and
one open.

**Still open.** A call that was started and that nobody joined stays `in_progress` for as long as
the pod that serves its media runs, or until the next start or the plan's meeting cap, and the
room list shows a call in progress meanwhile. One that emptied ends by the sweep.

### What a pod that is gone leaves open (#5056, #5059)

A pod's exit closes none of its sockets, so two kinds of row stay open behind it: the
`ws_sessions` row of each socket, which the statistics read as connected until now, and the
call session of each person on one, which held a call's count up and every later
`call/start` silent. Any pod that is alive ends both, at its own boot and each minute.

```mermaid
flowchart TD
    R["an open row"] --> P{"which process held it?"}
    P -->|"ws_sessions.epoch, or the first 8 digits<br/>of the session's connection_id"| D{"its record in pod_processes"}
    D -->|"stopped_at is set"| G["gone"]
    D -->|"a beat within 3 min"| L["running: left alone"]
    D -->|"no beat for 3 min"| A{"asked for a beat<br/>50 s ago or more?"}
    A -->|no| U
    A -->|"yes, and none came"| Q{"roomler:pod-alive names<br/>this process?"}
    Q -->|yes| L
    Q -->|"no answer from Redis"| U["not decided: left alone,<br/>asked again in a minute"]
    Q -->|"absent, or another process's"| G
    G --> W["a socket's row ends at once"]
    G -->|"for 60 s or more"| C["the person leaves the call"]
```

| Part | Where | Rule |
|---|---|---|
| The process on record | `crates/core/src/cluster/process.rs`, collection `pod_processes` | One record a process, not a pod: a pod id is a node's address, which the next process on it takes over. A beat every 15 s by the database's clock, the first one before the pod serves, and `stopped_at` from an orderly stop (`shutdown_cleanup`) |
| Gone | `process.rs` `life_of` | It stopped, or both stores have lost it. A pod whose writes to the database wait is slow, and Redis still hears it. A Redis that does not answer decides nothing. A server without Redis goes by the beats alone |
| Asked first | `process.rs` `ask`, `asked_at` | When both stores were away, the first pod to reach the database finds every other one silent, though its beat is seconds away. So the pod that finds a process silent for a minute writes `asked_at` on its record, which that process's next beat takes off again. Only one that left the question open for 50 s (`ANSWERS_WITHIN`), with the database answering, is gone |
| Whose a call session is | `crates/core/src/cluster/identity.rs` `connection_id`, `epoch_of` | The connection id is a UUID whose first group is the epoch of the process that holds the socket. The page's `call/join` may reach another pod, so the session cannot ask the pod that wrote it |
| A socket's row | `crates/core/src/user_analytics.rs` `end_rows_of_gone_pods` | Ends at the process's last sign of life, never at the sweep's clock and never before it began, with `end_source: "pod_gone"`. Should its own pod turn out to be alive, that pod's close still has the last word (`close_row`) |
| A row that names no process | the same | Written before #5059. It ends when it began before the process now on its pod did, or when nobody runs that pod. Nothing says when its socket ended, so it ends where it began: a visit, with no time |
| A call session | `maintenance.rs` `end_call_sessions_of_gone_pods` | The normal leave, dated at the last sign of life: media on another pod, session, count, and the call when nobody else is in it. It waits until the process has been gone for `ORPHANED_AFTER` (60 s), so a roll's pages are back by then: a person who joined again holds a session of the new socket and stays |
| Two pods at once | | Every write is conditional on the row being open, so each row ends once and the count drops once |
| A leave cut between its writes | `call.rs` `finish_cut_leaves`, `dao/room.rs` `calls_nobody_is_left_in` | A leave closes the session, lowers the count, then ends the call. A pod that stops drops the sweep it is in, and the database can refuse the second write. No session is open then, so nobody is left to leave. Each run therefore also ends the calls in progress that people joined and nobody has been in for 60 s, with `room:call_ended`, and puts a count nobody holds to 0. A call that was started and not joined yet goes on: its page may still be asking for the camera |

A crash is seen 3 to 4 minutes after it by a pod that ran beside it, and 1 to 3 minutes after its
own boot by one that starts later; an orderly stop at the next minute. A session with no
connection id (an older client's join) names no socket: its call is judged by the next part.

#### A pod that starts leaves the calls of the others (#5328)

A pod that started used to end **every** call in progress, as if none could outlive a server's
start. With two pods that was the living one's calls too: picture and sound went on, but the
call counted as ended, its people were no longer in it, their sessions closed at the wrong
time, and the next page back told the whole room that a call had started. The startup lease
did not help: it keeps two pods from doing the work at once, and says nothing about who is
alive.

The sweep above judges every call whose sessions name their process, so a start has nothing of
its own to do. What the sweep cannot judge are the calls that no session will ever end. Each
pod looks at those right after it, at its boot, before it listens, and each minute
(`maintenance.rs` `sweep_calls`, `end_calls_nobody_carries`):

| A call in progress, begun over a minute ago | What happens |
|---|---|
| An open session names a process on record | Left to the sweep: the session ends when the process is gone, and the call with the last one |
| A session closed within the last minute | Left: its pages may be on their way back |
| An open session names no process, and was opened when a pod already ran that still runs, or may, or went less than a minute ago | Left: the person's socket may be on that pod |
| None of these, and the room's media claim names a process that runs, or may | Left. A claim of a process that is gone does not count, nor one of the process that ran on this very pod before |
| None of these and no such claim: a call that nobody joined, or an older client's session, of a pod that is gone | Ended, with `room:call_ended`, its stats record closed as `stale_reset`. The log line `calls nobody carries: ended` names the rooms' ids, 20 at most, and how many `more` there were |
| Redis does not answer | All of these are left, with a warning. The next minute's run asks again, until Redis answers |
| Somebody is back while the claims are read | Left: who holds the call is read again behind them. A person whose old session is still open is not counted anew, so the count, which the end compares, does not show them |

What a roll is for the people in a call:

| | The call | For how long |
|---|---|---|
| Both pods are replaced, one after the other, and everybody is back within a minute | One call throughout: the same `current_call_id`, start time and number of people, and nobody hears "Call started". Each person holds two sessions until the sweep ends the one of the pod that went, and is counted once, since the count is of people | |
| Nobody comes back after an orderly stop | It stands in the room list as in progress, with the people who went counted. Whoever joins it is in a call that works, and stays in it when the sweep takes the others out | At most 2 minutes from the stop: they are gone for 60 s, and the next minute's run ends it |
| Nobody comes back after a crash | The same | 3 to 4 minutes, as above |
| A pod still runs the image from before #5328 | Only a pod that **starts** with that image ends every call. The roll that brings this in starts pods with the new one, so calls go through it already. It happens once more if a pod of the old image starts again: when it crashes during that roll, or after a rollback | |

**Tests.** `crates/tests/src/gone_pod_tests.rs`: the end time, a slow pod, a pod restarted at the
same address, a Redis that does not answer, rows from before, a call only a gone pod held, two
pods at once, a person who came back, an orderly stop, a run cut between its writes, a leave
under way and a start not yet joined, and a live pod right after both stores were away. And a
pod that starts (#5328): beside a call that goes on, after a pod long dead, after one that died
seconds ago, in a roll of the pod everybody is on and in one of both pods, with nobody back and
somebody new, with a session that names no connection, with each kind of media claim, one of a
pod that is only silent among them, with a Redis that does not answer or answers late while
somebody comes back, after a call emptied seconds ago, and after one began; and what the room
hears of a call that ends.

### Who may use `media:*`: the participants of the call

The socket path admits only someone the REST path admitted. A connection may send a
`media:*` command for a room only while it is a participant of that room's call, and the
participation gate (`crates/modules/conference/src/media_gate.rs`) decides before any
handler runs.

```mermaid
flowchart LR
    F["media:* frame naming a room"] --> K{"which command"}
    K -->|media:join| J["admit_join: the room's tenant, its visibility, a call session for this socket"]
    J -->|admitted| P["placement: this pod, or forward to the owner"]
    P --> O["the owner admits again and seats the connection"]
    K -->|any other| S["placement"]
    S --> T["seat check on the pod that holds the seats"]
    J -->|refused| X["media:error Not a participant of this call"]
    T -->|no seat| X
```

| Command | Requires | Checked |
|---|---|---|
| `media:join` | What `call/join` checks: a member of the **room's** tenant (read from the room, never from the frame), the room's visibility, and an open call session for **this** connection, or one with no connection id (an older client). A session opened for another socket of the same person does not count | `media_gate.rs:114` `admit_join`, the session by `dao/room.rs:1127` `has_open_call_session`. Before placement (`ws_media.rs:169`), so a refused join claims no room and builds no router, and again on the pod that seats the connection, the owner of a forwarded join (`media_cluster.rs:1131`) |
| every other `media:*` | This connection's seat in the room's media, as this user: a participant entry that only an admitted join creates | `media_gate.rs:151` `seat`, by `room_manager.rs:1086` `holds_seat`, in `dispatch_media_local` (`ws_media.rs:281`) on the pod that runs the command, so a forwarded command is checked at the owner, where the seats are |

- The handlers take the gate's proof, a `JoinPass` or a `Seat`, never a bare room, user or
  connection id (`dispatch_seated`, `ws_media.rs:299`). A new handler has nothing else to
  act on.
- A refusal says the same for every reason, `Not a participant of this call`
  (`media_gate.rs:35`). Only join, produce and consume answer at all, as they answered
  their failures before; the reason goes to the log.
- A `media:join` that took marks its connection's seat in the pod's socket table until
  that connection's `media:leave` of the room, its socket's close or its next join that
  took (`call_marks`, `ws_media.rs:180`), so at `act` a page in a call is never the one
  the socket budget ends
  ([below](#a-persons-sockets-are-the-seats-of-their-pages-fr-162-p2)).
- `media:play_audio` plays only a live file of the call's own room, in the room's tenant,
  and each playback carries its own `playback_id` (`ws_media.rs:1084`).
- `GET /api/cluster/status`, which lists every live meeting room on a pod, is for platform
  admins only (`crates/api/src/routes/cluster.rs:23`).

**Tests.** `crates/tests/src/conference_gate_tests.rs`: an account of another org, a member
outside a Private room and a member not in the call each get nothing from any `media:*`
command, and nothing of theirs reaches the call; the participant path end to end; a
playback of another room's file, or of a removed one.
`cluster_tests::cluster_status_is_for_platform_admins_only`.

### A seat ends with the membership that admitted it

The gate checks membership once, at `media:join`. The seat it admits lasts only as long as
that membership: when someone is removed from the org or leaves it, or leaves the room, any
seat they hold in a call of that org or room goes at once, on whichever pod serves the call.
When no word of it reaches that pod, the pod finds it by its own seat check, within 40 s
([below](#the-pod-serving-a-call-checks-its-own-seats)).
The membership's owner tells `conference` through core's `MembershipLifecycle` hook
(`crates/core/src/hooks.rs:260`), once the membership row is gone, so nothing can be
admitted on it again while the seats are withdrawn. A room deleted mid-call ends every
membership of it at once, and so its whole call
([below](#a-room-deleted-mid-call-ends-its-call)).

```mermaid
sequenceDiagram
    participant R as member route (host) or room leave (chat)
    participant H as core.hooks
    participant C as conference (revoke.rs), the pod that served R
    participant O as the call's owner pod
    participant M as the person's sockets
    participant P as everyone else in the call
    R->>R: delete the membership row
    R->>H: org_member_removed / room_member_removed
    H->>C: MembershipLifecycle
    C->>O: media.withdraw_seats (or locally, when this pod serves the call)
    O->>O: close the person's transports, producers, consumers
    O->>M: room:call_ended, reason not_a_member
    O->>P: media:peer_left for each closed connection
    C->>C: close their call sessions: the count drops, a call they were last in ends
```

| Trigger | Told by | What ends |
|---|---|---|
| Removed from the org by an admin, or left it (`DELETE …/member/{user_id}`) | `crates/api/src/routes/user.rs:239`, `org_member_removed` | every call of the org they may sit in: the rooms they belong to whose call is live, and any where they still hold an open call session (`dao/room.rs:1160` `call_rooms_of_member`), plus any room on the pod where they sit (`revoke.rs:251`). Their open call sessions close through the hang-up path, `finalize_call_leave_db` |
| Left the room (`POST …/room/{room_id}/leave`) | `crates/modules/chat/src/room.rs:239`, `room_member_removed` | their seats in that room's call (`revoke.rs:223`). The membership row held their call sessions, so the leave itself drops the call's count (`dao/room.rs:526`), and a call they were the last one in ends (`call.rs:354` `settle_call_after_departure`) |
| The room was deleted (`DELETE …/room/{room_id}`) | `crates/modules/chat/src/room.rs:393`, `room_removed` | the room's call, for everyone in it (`revoke.rs:120` `room_deleted`): every seat, the router, the claim and the call's stats record ([below](#a-room-deleted-mid-call-ends-its-call)) |

- The seats close on the pod that holds them (`revoke.rs:355` `withdraw_seats_here`), reached
  over the bus as `media.withdraw_seats` when it is the other pod (`revoke.rs:316`,
  `media_cluster.rs:1031`). A withdrawal that does not reach that pod (no answer within the
  bus deadline, or no bus on this pod) is not taken to mean the pod is gone: it may be alive
  and serving the call. It is a warning with the org, the room, the person and the pod
  (`alert = membership_seat_unreached`), conference's hook still answers `Ok` so the hooks
  after it run, and the pod serving the call ends the seat by its own check where it runs
  one ([below](#the-pod-serving-a-call-checks-its-own-seats)). A request that was only late
  closed the seat there and settled nothing: a call a room leave emptied stays `in_progress`
  at count 0 until the next leave in it or the minute's sweep (`finish_cut_leaves`), or, when
  nobody else was ever in it, until its pod is gone. An org removal's hook settles the call itself.
- `room:call_ended` is what the web client already reads as "this call is over for you"
  (`ui/src/stores/ws.ts:906`): it tears the call down, with no client change.
- A join already on its way when the membership ends asks the gate again once its seat
  exists (`ws_media.rs:491`): either the withdrawal sees that seat, or the seat sees the
  membership gone and closes itself before the client hears anything.
- The routes answer the membership change whatever the hook says, since it has happened; a
  hook that fails (a database read or write of the call's books) is logged as an error with
  the org, room and person. A pod the withdrawal did not reach is no failure of the hook.
- Before the seats, `network` (first in `HOOK_ORDER`) removes the tunnel clients the person
  owns in the org ([tunnels.md](tunnels.md#what-ends-a-tunnel-client)). It never stops the
  cascade, so a failure there cannot keep a seat or a room membership alive.
- After the seats, `chat` (the record owner, later in `HOOK_ORDER`) drops the person's room
  memberships of the org they left (`crates/modules/chat/src/membership.rs`). Every room
  fan-out (messages, reactions, pins, typing, mentions) is addressed to those rows, so the
  org's rooms stop reaching the person with the org membership. Rows of people no longer in
  the org are ended by `POST /api/admin/room-members/prune`, an operator step (a dry run
  by default, bounded, idempotent).

**Tests.** `conference_gate_tests`: a member removed from the org, one who leaves it and one
who leaves the room each lose the seat at once (their client hears the call ended, the host
sees them leave, their transports, producers and consumers close, the host's consumer of
their camera closes, they are off the participant list and the count, and their socket gets
nothing more); `the_last_participant_leaving_the_room_ends_its_call`.
`cluster_tests::an_org_removal_on_one_pod_withdraws_the_seat_the_other_pod_holds` and
`a_room_leave_on_one_pod_withdraws_the_seat_the_other_pod_holds`.

### The pod serving a call checks its own seats

A withdrawal reaches only a pod that answers. When the bus request is lost or late, when
the pod that took the membership's end has no bus, when the pod serving the call runs an
older image during a roll, or when a membership goes by a path that never calls the hook,
no word reaches the seat, and the pod serving the call is not gone: the person would keep
hearing and being heard in a meeting of an org or a room they no longer belong to. So that
pod checks its own seats (`crates/modules/conference/src/seat_check.rs`). Its reads pick the
seats whose admission reads as gone twice in a row, a pass apart; the room guard `media:join`
runs then decides each, and only its refusal ends the seat there.

```mermaid
sequenceDiagram
    participant R as membership's end, on the pod the request reached
    participant O as the pod serving the call (seat_check.rs)
    participant DB as MongoDB primary
    participant M as the person's sockets
    participant P as everyone else in the call
    R--xO: media.withdraw_seats lost, late, no bus, or an older image
    R->>R: warn alert=membership_seat_unreached, the hook answers Ok, chat's hook runs
    loop every SEAT_CHECK_SECS = 10 s
        O->>O: read its seats into owned values, each connection with its send transport
        O->>DB: rooms by _id, tenant_members, room_members of members-only rooms, within 5 s
        DB-->>O: one complete read, each document decoded on its own, or a failed read
        O->>O: seats_to_end, a second miss in a row is a verdict
    end
    O->>DB: the room guard of media:join, for each verdict, all within 5 s
    DB-->>O: a refusal ends the seat, an admission, a failure or no answer keeps it
    O->>O: close each connection still holding the seat read, same person and send transport
    O->>M: room:call_ended, reason not_a_member
    O->>P: media:peer_left for each closed connection
    O->>O: warn seat check ended a call seat whose admission is gone, alert=seat_check_ended
    O->>DB: close their open call sessions, settle the call once
```

- **The loop.** Every pod runs it in a task of its own (`seat_check::spawn`,
  `seat_check.rs:280`, started at `crates/modules/conference/src/lib.rs:213`), every
  `SEAT_CHECK_SECS` = 10 s (`seat_check.rs:109`), the room reconcile's cadence. A pass is a
  read half and an end half, in that order (`check_seats_once`, `:341`). The read half
  (`read_seats`, `:370`) first reads the pod's seats out of the room manager into owned
  values (`seats_here`, `:325`): each person in each room, with their connections and the
  seat each holds, its send transport's id (`HeldSeat`, `:320`), which every join makes
  anew. No guard of the room manager is held across a read. The end half (`end_seats`,
  `:418`) ends only what the read half hands it, and a test drives the two apart to act
  between them.
- **The reads pick, the guard decides.** The reads re-check two of the three checks
  `media:join` passed (`media_gate.rs:114`): membership of the room's org (the `tenant_id`
  the room records), and, in a room whose visibility `requires_membership()` (Private,
  Secret), a room membership. Each counts as `is_member` counts it: `{tenant_id, user_id}`
  for the org, `{tenant_id, room_id, user_id}` for the room. The third, an open call session
  for the connection, is not re-read: a person's other tab, or a call whose sessions a sweep
  closed, would lose a seat they are entitled to. What the reads find is a cheap filter: it
  picks the seats to ask the room guard about, and the guard's own answer decides each, so
  any admission path the guard has or gains keeps its seats with no change here.
- **One read a pass, three queries, from the primary** (`read_admissions_unbounded`,
  `:907`): the rooms by `_id`; `tenant_members` by `$in` lists of the rooms' orgs and the
  people, on its unique `(tenant_id, user_id)` index (`crates/db/src/indexes.rs:155`); and,
  for the members-only rooms only, `room_members` by `$in` lists of their orgs, the rooms and
  the people, the three fields `RoomDao::is_member` names
  (`crates/services/src/dao/room.rs:565`), served by the unique `(room_id, user_id)` index
  (`crates/modules/chat/src/lib.rs:276`) with the org checked on the rows it fetches, or by
  `(user_id, tenant_id)` (`:260`); no index is new. Each query has a projection and reads the
  primary whatever the connection string says (`seat_check.rs:951`), so a person added a
  moment ago reads as a member, as the join's own gate read them; all three together within
  `READ_TIMEOUT` = 5 s (`:117`). A pod with 300 seats in 20 rooms makes three indexed queries
  every 10 s, with `$in` lists of at most 20 rooms, their orgs and the seated people, and
  reads back at most about 620 small documents; a pod with no seats reads nothing.
- **The verdict** (`seats_to_end`, `:219`, a pure function), counted by the person in the
  room. A seat whose admission the `MISSES_TO_END` = 2nd complete read in a row finds gone
  (`:113`) is a verdict. A read that fails, breaks off or is late changes nothing, not even
  what it forgets, and from the `FAILED_READS_TO_WARN` = 3rd in a row each one warns
  (`:121`). A person found admitted, one seated in a room the read found no document for
  (the reconcile's case, [below](#a-room-deleted-mid-call-ends-its-call)), and one a document
  that did not decode bears on all start again from zero, and a seat no longer held is
  forgotten.
- **A document that does not decode costs only its own seats their verdict.** Each room
  document and each membership row decodes on its own (`RoomsRead::decode`, `:677`;
  `decode_rows`, `:748`). One that does not fails no read: the seats it bears on read
  `Unreadable` (`:178`), and every other seat reads as the complete read would read it
  without that document (`readings_of`, `:828`). When in doubt, more seats lose their
  verdict, never fewer:

  | The document that does not decode | The seats it bears on, which get no verdict |
  |---|---|
  | a room (a visibility the model does not know, a `tenant_id` that is not an id) | the room's own. It stays out of the membership reads, and its `_id` decodes, since the read matched it by `_id` |
  | a `tenant_members` row (an id in an array, an id missing) | every seat whose room's org is among the row's `tenant_id` values and whose person is among its `user_id` values |
  | a `room_members` row | every seat whose room is among the row's `room_id` values and whose person is among its `user_id` values, whatever its `tenant_id` |

  A value is the id itself or an array's elements, and a field that holds no id could name
  any. ⚠️ A membership row that does not decode is never "absent": `TenantDao::is_member`
  counts rows without decoding them (`crates/services/src/dao/tenant.rs:762`), so the guard
  admits a person through an org row whose `tenant_id` is an array holding the org, and
  skipping such a row would end a seat the guard admits. A `room_members` row of no org or
  of another org is no doubt: the filter never matches it, as the guard's own filter never
  does. Each document that does not decode warns (`ODD_DOCUMENT`, in the log below); while it
  stays so, a pod warns about it at most once an hour (`ODD_DOCUMENT_WARN_EVERY`, `:177`),
  and again at its first pass after a start.
- **The room guard decides each end** (`ask_the_room_guard`, `:535`). For each verdict the
  end half asks `roomler_ai_mod_chat::guards::require_room_in_tenant_with`
  (`crates/modules/chat/src/guards.rs:89`), the function `media:join`'s gate runs
  (`crates/modules/conference/src/guards.rs:24`), about the person, in the org the read found
  for the room. Its two DAOs sit on a handle that reads the primary (`on_the_primary`,
  `seat_check.rs:579`), as the check's own reads do: the driver's default is the primary, but
  a connection string naming another read preference would move the default DAOs to a
  secondary, where a lagging one could admit a person whose row is gone or refuse one added a
  moment ago. At most `GUARD_READS_AT_ONCE` = 8 asks run at once (`:149`), all within one
  deadline of `READ_TIMEOUT` (`:539`). Only a refusal ends a seat, matched by the error's
  variant (`guard_word`, `:518`), never by its message, and never through `admit_join`'s
  folded refusal:

  | The guard answers | The seat |
  |---|---|
  | `NotAMember`: not in the room's org (`chat/src/guards.rs:49`) | ends, and `ENDED` names the refusal (`guard = not_a_member`) |
  | `Forbidden`: a private room the person is not in (`:81`) | ends (`guard = forbidden`) |
  | `NotFound`: no live room of that id in the org (`:51`), or a secret room the person is not in (`:79`) | ends (`guard = not_found`) |
  | `Ok`: it admits the person | stays, and warns `GUARD_ADMITS` with what each read found |
  | any other error (a failed read, a row its typed read cannot decode), or no answer by the deadline | stays: debug, and from the 3rd in a row a warning |

  A verdict the guard does not refuse is spent, and the seat is read again from zero, so a
  guard that does not answer keeps it for two more passes at least. The 24-cell matrix test
  stays as the other direction: wherever the guard refuses, the reads find the seat gone.
- **One teardown, counted once.** A seat the guard refuses ends as a withdrawal that reached
  it ends (`revoke::withdraw_these_seats_here`, `revoke.rs:372`), for each connection still
  holding the seat the pass read: the same person and the same send transport, decided and
  removed under one lock of the room's map (`RoomManager::close_participant_seat`,
  `media/room_manager.rs:1280`, one `remove_if`). A connection that took a seat again since
  (a rejoin on it makes a new send transport) or closed meanwhile (a hang-up, a withdrawal
  that came late) is left alone, and a seat taken since is the next passes' to judge. Each
  connection closed hears `room:call_ended` with `reason: "not_a_member"` once, and everyone
  left hears `media:peer_left` once for it. Then the call's books, as a hang-up keeps them
  (`seat_check.rs:485`): the person's open call sessions in the room close and the count
  drops (`finalize_call_leave_db`, `call.rs:313`), and the call is settled once: by finalize
  when it closed their last session, else by the check (`settle_call_after_departure`,
  `call.rs:354`), as when the membership's hook closed the sessions already or finalize
  failed. So a call they were the last one in ends on the pod where its media is. A pass that
  closed nothing for a verdict logs nothing and keeps no books. A room row deleted by a raw
  write took its call sessions with it; the count it leaves is the stale sweep's, not the
  check's. ⚠️ **The cross-pod repeat stays.** Where the pod that took an org membership's end
  closed the person's sessions (its hook's finalize settles the call, `revoke.rs:251`) and
  the pod serving the call then ends the seat by its check, that pod settles too: the room's
  members hear `room:call_updated` twice, with one count. Nothing dedupes it across pods.
- **The bound.** On a pod whose reads succeed, a seat whose admission is gone ends within
  `2 × (SEAT_CHECK_SECS + 2 × READ_TIMEOUT)` = 40 s of the membership's end: the read under
  way then, two sleeps, the two reads that miss and one ask of the room guard, each at its
  5 s limit (each takes milliseconds on a healthy pod, so the seat goes in about 20 s). Asks
  about other seats in the same passes can add up to 5 s to each of the two passes before the
  deciding one, 50 s at most: many seats ending at once (an org removal of a person seated in
  many rooms on one pod) cost one ask each, 8 at a time, all within their pass's one 5 s
  deadline. A guard that does not answer keeps the seat for two more passes. Before the
  guard decided, the bound was `2 × (SEAT_CHECK_SECS + READ_TIMEOUT)` = 30 s.
- **Doubt keeps the seat.** Wherever the guard admits, the seat stays, whatever the reads
  found, and a read or an ask that fails or is late keeps every seat it bears on. A room that
  still has a document, a tombstone included, is judged by its memberships, as the reconcile
  reads "no document" literally: the guard, which answers 404 for a tombstone, is asked only
  about a seat whose admission the reads found gone.
- **The window that is left.** A person added back after the guard's read and before the
  close loses the seat they held, and is admitted again on their next join. Before the guard
  decided, the same read-then-act window ran from the deciding read to the close, wider.
- **Who holds a seat.** Every participant entry is made by `RoomManager::create_transports`
  (`media/room_manager.rs:333`), whose one caller, `handle_media_join` (`ws_media.rs:476`),
  takes a `JoinPass` that only `admit_join` mints (`media_gate.rs:138`). A recording is no
  seat (a member uploads it over REST), and the room manager's RTP taps are kept apart from
  its participants. ⚠️ A seat made any other way (a recorder, a bot, a pipe between pods or
  workers: anything no membership admits by design) must be skipped by the check, or the
  check ends it.
- **The switch.** `ROOMLER__CONFERENCE__SEAT_CHECK` (`SWITCH`, `seat_check.rs:124`) is read
  from the environment only, once, as the pod starts: no config file sets it (`Settings` has
  no `conference` section), and turning it off takes a pod restart with the variable set,
  not a new image. `spawn` reads it in one line and hands the value to `start` (`:289`),
  which the tests drive with each value. `false`, `0`, `off` or `no`, in any case and with
  the space around it aside, turns the check off on that pod; unset, empty, `true`, `1`, `on`
  or `yes` leaves it on; any other value leaves it on and warns (`SWITCH_UNKNOWN`), so a typo
  never turns it off unseen (`switch_of`, `:263`). As it starts, a pod logs
  `seat check: on this pod` or `seat check: off on this pod` at info; with it off, a seat no
  withdrawal reached keeps its call.
- **The log, read by hand.** Each line has one wording, and most an `alert` field: a handle
  for a person, on which nothing files or pages. The count of an `alert` since a time, across
  pods and rolls, is in `server_alerts` for 30 days
  ([deployment.md](deployment.md#reading-the-servers-alerts), #3959). In a pod's log, count with
  `grep -F` on plain text (strip the colour codes from a log older than #4402's roll first):

  | Line (its wording, and what it carries) | `alert` | Expected | A count above that means | Seen firing in |
  |---|---|---|---|---|
  | `seat check: on this pod` / `seat check: off on this pod`, info (`seat_check.rs:307`, `:292`) | none | one of the two at each pod's start | | every test app's log |
  | `seat check: ended a call seat whose admission is gone` (`ENDED`, `:132`): the org, the room, the person, the connections closed, both readings and the guard's refusal (`guard`) | `seat_check_ended` | one per seat no withdrawal reached, beside a membership's end | a seat ended with no membership's end near it: read its two readings and its `guard` | `cluster_tests::an_org_removal_the_pod_serving_the_call_did_not_hear_ends_the_seat_there` |
  | `seat check: the room guard admits a seat its reads found gone; the seat stays` (`GUARD_ADMITS`, `:145`): the org, the room, the person and both readings | `seat_check_guard_admits` | 0 | the reads and the guard disagree (an admission path the reads do not know): the seat stays | `seat_check_tests::a_seat_the_room_guard_admits_is_not_ended_whatever_the_reads_found` |
  | `seat check: a document did not decode; the seats it bears on get no verdict` (`ODD_DOCUMENT`, `:135`): the collection, the `_id` and the fields read | `seat_check_odd_document` | 0 | a document the models cannot read: the seats it bears on go unchecked while it stays | `seat_check_tests::a_document_that_stays_odd_warns_once` |
  | `seat check: the switch has a value it does not know; the check runs on this pod` (`SWITCH_UNKNOWN`, `:128`): the value | `seat_check_switch_unknown` | 0 | a mistyped switch: the check runs anyway | `seat_check_tests::the_switch_decides_inside_spawn` |
  | `seat check: the admissions read keeps failing; no seat ends here until it reads again` (`:386`) | none | 0 | a pod that ends no seat until it reads again | `seat_check_tests::a_failed_read_ends_no_seat_and_keeps_the_count` |
  | `seat check: the room guard keeps failing to answer; the seat stays` (`:452`) | none | 0 | a guard that cannot read: every verdict is kept | `seat_check_tests::a_seat_whose_room_guard_cannot_answer_is_kept` |
  | `call seat withdrawal did not reach the pod serving the call; that pod's seat check ends the seat where it runs one, and a pod without the check keeps it` (`revoke.rs:316`): the org, the room, the person and the pod, on the pod that took the membership's end | `membership_seat_unreached` | once per room with a remote claim when a removal lands in a roll's mixed minute, else 0 | a bus that did not answer | `cluster_tests::an_org_removal_the_pod_serving_the_call_did_not_hear_ends_the_seat_there` |

  The unreached line keeps its prefix, `call seat withdrawal did not reach the pod serving the
  call`, byte for byte, so a roll's count reads it on both images; only what follows the
  semicolon changed.
- **Mixed versions.** The check runs where the seat lives and adds no message:
  `media.withdraw_seats` and its reply are unchanged, so pods on either image ask and answer
  each other as before. During a roll, the pod on the previous image runs that image's check:
  before #3950, one that ends a verdict on its own reads with no word from the guard; before
  #3839, none, and a seat it serves that no withdrawal reached lasts until that pod is
  replaced.

**Tests.** `seat_check::tests`: a seat ends on its second miss in a row and not before; an
admitted seat never ends; a failed read changes nothing; one miss then found starts again
from zero; no room document and no reading give no verdict; only the seat whose admission is
gone ends; a seat no longer here is forgotten; both readings are reported; the switch knows
its on and off values and no others; a room document decodes with the model's visibility
default; the readings of a world of documents are the ones a complete read gave before, and
a room document, an org row or a room row that does not decode costs only the seats it could
name their verdict (`the_worlds_readings_are_the_ones_master_gives` and the three after it);
the room rows are read by the rooms' orgs, as the guard reads them;
`only_a_refusal_of_the_room_guard_ends_a_seat`;
`a_document_that_stays_odd_warns_once_an_hour_at_most`. `media::room_manager::tests`:
`a_close_of_a_gone_or_a_foreign_connection_reports_false_and_changes_nothing` and
`a_close_of_a_seat_taken_again_on_its_connection_reports_false_and_keeps_it`.
`seat_check_tests` (one pod; each cell drives its own passes, the read and the end half apart
where it says so, within the background loop's 10 s window):

| Test | What it pins |
|---|---|
| `a_room_document_that_does_not_decode_costs_only_its_own_seats_their_verdict` | a room of a visibility the model does not know blinds the pass to no other seat |
| `an_org_row_that_does_not_decode_keeps_the_seats_it_could_admit_and_blinds_no_other` | an org row with an array `tenant_id`, which the guard admits by, gives that seat no verdict, and another seat ends |
| `a_room_row_that_does_not_decode_keeps_the_seats_it_could_admit_and_blinds_no_other` | the same for a room row with an array `room_id` |
| `a_room_row_without_its_org_is_not_read` | a `room_members` row with no `tenant_id` is not read, so it blinds the pass to nothing |
| `a_room_row_of_no_org_does_not_hide_the_seat_it_names` | nor does it hide the seat it names: the guard refuses, and the seat ends |
| `a_document_that_stays_odd_warns_once` | `ODD_DOCUMENT` fires, once over three passes, and ends nothing |
| `a_failed_read_ends_no_seat_and_keeps_the_count`, `a_late_read_ends_no_seat_and_keeps_the_count` | a read that fails (the 3rd in a row warns) or is late ends nothing and keeps the miss before it |
| `one_person_on_two_connections_loses_both_seats_counted_once` | both connections close, under one key, each frame heard once |
| `an_ended_seat_settles_its_call_once` | the host hears one `room:call_updated`, as a hang-up gives |
| `a_seat_the_room_guard_admits_is_not_ended_whatever_the_reads_found` | a verdict for an entitled person ends nothing and `GUARD_ADMITS` fires; the same verdict ends the seat once the guard refuses |
| `a_seat_whose_room_guard_cannot_answer_is_kept` | a guard that cannot be reached keeps the seat (the 3rd in a row warns) |
| `a_pass_ends_only_the_seat_it_read`, `a_join_on_a_new_connection_after_the_read_is_not_ended_by_that_pass` | a rejoin on the same connection, or a join on another, between the read and the end keeps its seat |
| `a_reached_withdrawal_during_a_pass_leaves_it_nothing_to_end` | a withdrawal that reached the seats first leaves the pass nothing, each frame heard once |
| `the_switch_decides_inside_spawn` | no loop for each off value; a loop, and `SWITCH_UNKNOWN`, for a value it does not know |

`cluster_tests`:
`an_org_removal_the_pod_serving_the_call_did_not_hear_ends_the_seat_there` and
`a_private_room_leave_the_pod_serving_the_call_did_not_hear_ends_the_seat_there` (the pod
serving the call cannot be reached: the removal answers, chat's hook runs, and the seat ends
within the bound with `not_a_member`, the call going on for the host, counted once; both
fail without the check), `the_seat_checks_reading_agrees_with_the_room_guard_in_every_cell`,
`an_entitled_member_keeps_the_seat_across_seat_checks`,
`a_person_the_rooms_visibility_admits_without_a_room_row_keeps_the_seat` and
`the_seat_check_ends_only_the_seat_whose_admission_is_gone_and_once` (the same person's seat
in another room of the org and in a room of another org stays, a call they were the last one
in ends, and passes after the closes end nothing).

### A room deleted mid-call ends its call

Deleting a room (`DELETE /api/tenant/{tenant_id}/room/{room_id}`, `MANAGE_CHANNELS`) ends
every membership of it at once: `cascade_delete` (`dao/room.rs:348`) removes the room's
document and its `room_members` rows, and the call sessions those rows held go with them.
The call running in the room ends with them, for everyone in it, on whichever pod serves
it. `chat` tells `conference` through `MembershipLifecycle::room_removed`
(`crates/core/src/hooks.rs:295`) once the room is gone
(`crates/modules/chat/src/room.rs:393`).

```mermaid
sequenceDiagram
    participant D as room delete (chat), on the pod the request reached
    participant H as core.hooks
    participant C as conference (revoke.rs)
    participant O as the pod serving the call
    participant P as each connection seated in the call
    D->>D: cascade_delete: the room, its memberships, their call sessions
    D->>H: room_removed
    H->>C: MembershipLifecycle
    C->>O: media.close_room, reason room_deleted (or locally, when this pod serves the call)
    O->>O: close every seat's transports, producers, consumers, the router, release the claim
    O->>P: room:call_ended, reason room_deleted
    O->>O: close the call's stats record, by the room
    Note over O: no word of the delete reached it: two reconcile reads in a row find no room document, and the same teardown runs
```

- **The order: the delete first, then the hook.** Every admission reads the room's document
  (`media_gate.rs:127`), so once it is gone nothing new is admitted while the call ends. A
  join or a start already on its way when the room went looks again once it has built its
  seat or its router (`ws_media.rs:500`, `call.rs:63`), and a room that is gone takes an
  empty router with it.
- **One teardown.** Whatever finds a deleted room's call ends it in `close_room_here`
  (`media_cluster.rs:520`), the way `call/end` ends a call: every seat's transports,
  producers and consumers close, the router goes and the claim is released. The release
  waits at most `CLAIM_RELEASE_BOUND`, 2 s: a Redis link lost without a reset parks a
  command with no answer, and the people are told all the same, while the record's own
  30 s TTL ends the claim. Each connection
  that was seated hears `room:call_ended` with `reason: "room_deleted"` (`revoke.rs:170`
  `deleted_rooms_call_ended`), and the call's stats record closes by the room
  (`dao/stats.rs:473`), because the room's `current_call_id` went with its document. The
  member list went too, so the connections to tell come from the call's media, and they are
  told wherever their sockets are (`send_to_connection_routed`).
- **The other pod.** A delete that reaches the pod not serving the call asks the one serving
  it over the bus: `media.close_room` with `reason: "room_deleted"` (`media_cluster.rs:442`
  `close_room_everywhere`, handled at `:1042`). The hook awaits one directory read, at most
  one request whose reply waits at most `RPC_DEADLINE`, 2 s
  (`crates/core/src/cluster/bus.rs:42`), a second read and a release when no reply comes,
  and one update of the stats record.
- **The delete waits a bounded time.** The hook runs in a task of its own, and the delete
  waits for it at most `ROOM_REMOVED_BOUND`, 5 s (`crates/modules/chat/src/room.rs:351`),
  well above the slowest healthy teardown. Past the bound (a Redis or Mongo node lost
  without a reset hangs a read without end), or when the client hangs up, the delete
  answers and the teardown goes on: it is never cut off between a router removed and its
  people told. The task itself logs how the teardown ended, so a failure past the bound is
  still seen: an error names each holder that failed, and a teardown that ends after the
  delete answered says how long it took.
- **The pod serving the call ends it on its own** when no word of the delete reached it: the
  hook failed, its request was lost, or a pod whose code ends no call served the delete. Its
  reconcile (`end_calls_of_rooms_gone`, `media_cluster.rs:770`), a loop of its own every
  `MEDIA_REFRESH_SECS` = 10 s (`:1078`), apart from the claim heartbeat so that neither
  waits for the other, reads the documents of the rooms it serves media for, and a room
  with no document in `MISSES_TO_END` = 2 reads in a row (`:741`) is gone: its call ends
  through the same teardown, within about 20 s. Only a read that completes counts: one that
  fails, breaks off or takes longer than 5 s (`:745`) changes nothing, and from the third
  failed read in a row (`FAILED_READS_TO_WARN`, `:749`) each one is a warning, so a
  reconcile that cannot read shows in the log. "No document" is literal: a legacy room that
  still carries `deleted_at` has a document, and its call is left alone. The reconcile runs
  on every pod, whether or not it has a cluster directory.
- **The delete answers 200 whatever the hook says**, since the room is gone. When the pod
  serving the call could not be reached (`RoomClose::NotReached`, `media_cluster.rs:422`),
  the hook fails, the delete logs it as an error with the org and the room, and that pod
  ends the call itself as above. When no reply comes in time, the claim is read again
  (`media_cluster.rs:479`): a claim gone with the media means that pod closed the call and
  answered late, and nothing failed (`RoomClose::Owner` with no seats); a claim that still
  names it, as a crashed pod's does until its record runs out, is pruned and stays a
  failure. Every holder of `room_removed` runs even when one before it fails
  (`crates/core/src/hooks.rs:462`), and the error names each failure. A stats record that
  does not close behind the reconcile or a guard of a join or a start is closed by the stats
  rollup's orphan sweep as `stale_reset` within 15 minutes (`maintenance.rs`
  `close_orphaned_call_state`, each cycle at `crates/api/src/stats_rollup.rs:633`).
- **It is idempotent.** A call that already ended, or a second `room_removed`, finds no
  media and no open record: nothing closes and nobody hears anything.
- **During a roll**, a pod on the previous image that serves the call takes the request as
  an ended call: its seats, router and claim go, but its people hear nothing until that pod
  is replaced. A request with no `reason`, as the previous image sends, closes the room as
  an ended call, as before.
- The web client reads `room:call_ended` as "this call is over for you" whatever its reason
  (`ui/src/stores/ws.ts:906`), so a deleted room needs no client change.

**Tests.** `conference_gate_tests`: `deleting_a_room_mid_call_ends_its_call_for_everyone_in_it`,
`deleting_a_room_leaves_a_call_in_another_room_alone` (the deleted room has no call, and
the call's people are members of it),
`removing_a_room_whose_call_ended_or_a_second_time_tells_no_one`,
`a_room_removed_again_after_its_call_ended_ends_nothing_twice`,
`a_call_whose_room_is_gone_is_ended_by_the_pod_serving_it`,
`a_router_left_for_a_room_already_gone_is_reaped` and
`a_room_delete_answers_at_its_bound_and_its_teardown_runs_on` (a holder that outlasts the
bound: the delete answers at the bound and the holder still runs to its end; it fails both
with the hook awaited inline and with a plain timeout around it). `cluster_tests`:
`a_room_deleted_on_the_pod_serving_its_call_ends_the_call_on_both_pods`,
`a_room_deleted_on_the_other_pod_ends_its_call_on_the_pod_serving_it`,
`a_call_whose_room_is_gone_is_ended_by_the_pod_serving_it_across_pods`,
`the_pod_serving_a_deleted_rooms_call_tells_its_own_people`,
`a_room_deleted_while_the_pod_serving_its_call_cannot_be_reached_ends_it_afterwards` (the
delete answers within the bound, and the reconcile ends the call) and
`a_close_answered_too_late_after_its_claim_went_is_no_failure`. The two-miss rule and the
close request's reason are unit tests in `media_cluster::tests`, and every holder running
past a failing one is `hooks::tests::a_holder_that_fails_a_deleted_room_does_not_stop_the_others`.
The guards of a join and a start that raced the delete have no test of their own: reaching
either needs the room to go between two reads inside one request, which no test can time
without a seam in production code. What they miss, the reconcile reaps within two passes
(`a_router_left_for_a_room_already_gone_is_reaped`).

### A socket's `media:*` frames are limited

Each socket has a token bucket for its `media:*` frames: `[meetings] media_frame_burst`
frames at once (400), refilled at `media_frame_rate` a second (20)
(`crates/config/src/settings.rs:323`, `:328`; env `ROOMLER__MEETINGS__MEDIA_FRAME_BURST` and
`…_RATE`; `0` turns the limit off). A frame is counted on the pod that holds the socket, as it
arrives and before anything is looked up for it (`ws_media.rs:57`), so a frame forwarded to
the call's owner pod is counted once, where it came in.

| A frame over the limit | Where |
|---|---|
| is not run, and the socket hears `media:error` with `code: "rate_limited"`, `retry_after_ms` (the time until the bucket holds a frame again) and a `message` | `crates/modules/conference/src/frame_limit.rs:48` `refused` |
| leaves the socket open: a client that overruns loses that frame, never its socket or its call | the same |
| counts in `media_frames_rate_limited_total` on `GET /api/cluster/status` | `crates/core/src/cluster/metrics.rs:41`, `crates/api/src/cluster/metrics.rs:64` |
| is logged: the socket's first refusal at warn, and its total at info when it closes | `frame_limit.rs:48`, `:85` `socket_closed` |

**How deep, measured.** The deepest burst a real client sends is a join into a large
meeting: the join, one `media:consume` for every producer already in the call, back to back
as fast as the answers come (`consumeChain`, `ui/src/stores/conference.ts`), both
transports' connects, its own camera and microphone, and the view reports its tiles trigger.
`conference_rate_tests` builds Business's largest meeting, 100 people with a camera and a
microphone each, and joins it that way: **212 frames** (1 join, 198 consumes, 2 connects,
2 produces, 9 view reports) in about 1 s, at most 211 in any one second. The default holds
that join on the bucket's depth alone, with room for screen shares, people on two devices and
a rejoin a second later. The refill is twice the fastest steady sender the client has, the
view report (debounced to 10 a second while the grid scrolls), and holds a flood to 20 frames
a second after its first 400.

**Tests.** `conference_rate_tests`: the 100-person join passes the shipped limit whole, and a
flood of 1000 frames on the same socket right after it is refused frame by frame (791
refused, 209 run, measured), the socket answers a ping and gets on with the call once the
bucket refills; a refusal's wire and that the frame never reaches the participation gate; a
zero burst turns the limit off. Unit: the bucket's arithmetic (`frame_limit.rs` `tests`).

### A meeting receives what is visible (FR-127 P1)

One room is one mediasoup router on one worker thread, and every participant's every
video stream used to be forwarded to every other participant whether or not a tile showed
it — which is the N×(N−1) that FR-115 O4 measured running out at about 20 cameras.
[FR-127](fr/FR-127-meeting-room-scales-past-one-worker.md) lifts that in three levers; P1
is the first: **the viewer says what it renders, and the server forwards only that.**
Audio always flows, and the microphone is produced with Opus DTX so a silent participant
costs the worker about one packet every 400 ms instead of fifty a second.

```mermaid
sequenceDiagram
    participant V as Viewer (browser)
    participant S as Owner pod (ws_media.rs → room_manager.rs)
    participant W as mediasoup worker

    V->>S: media:join {room_id, caps: ["view"]}
    S-->>V: media:transport_created {…, meeting: {view, audio_dtx, simulcast: null}}
    S-->>V: media:new_producer (one per producer already in the room)
    V->>S: media:consume (one per producer)
    S->>W: Consumer created paused for video the view does not name, resumed for audio
    Note over V: the layout mounts its tiles and each remote tile reports it is on screen
    V->>S: media:view {room_id, seq, video: [{producer_id, w, h} …]} (the whole set, debounced 100 ms)
    S->>W: resume the named video consumers, pause the rest, audio untouched
    W-->>V: a key frame per resumed consumer (the worker requests it on resume)
```

**The wire** — two additive fields, both ignored by a server or a client that predates them:

| Message | Change | Where |
|---|---|---|
| `media:join` | `caps: ["view"]` declares a client that will report its view. Read only while the lever is on | `crates/modules/conference/src/ws_media.rs:468` |
| `media:transport_created` | `meeting: { view, audio_dtx, simulcast: null }` — the levers this server runs, so a behaviour the client carries (DTX now, simulcast in P2) keeps a server-side switch | `ws_media.rs:638`, `meeting_levers` at `:871` |
| `media:view` | `{ room_id, seq, video: [{ producer_id, w, h }] }`, the WHOLE rendered set, never a delta: idempotent, self-healing after a lost message. `seq` only grows, and the server drops a report older than the one it holds. `w`/`h` are device pixels, kept for P2's layer map | the arm at `ws_media.rs:321`, the handler at `:888`, applied by `RoomManager::apply_view` (`media/room_manager.rs:654`) |

It is dispatched where `media:consume` is — through the C-4 placement gate — so a viewer
whose socket is on the other pod reaches the owner's participant state over `media.cmd`
like every other command, and one connection's `join` → `view` → `consume` order holds end
to end because the WS loop awaits each message in turn.

**Three states, never collapsed.** A participant's view is `Option<ViewState>`
(`media/room_manager.rs:56`, the pure half in `media/view.rs:38`):

| `ParticipantMedia.view` | Who | Video consumers | Audio consumers |
|---|---|---|---|
| `None` | a legacy client — no `caps` on its join, or the lever off | all resumed, as before P1; a `media:view` from it is ignored (`room_manager.rs:685`), never read as "show nothing" | resumed |
| `Some(empty)` | a view client that renders nothing yet (just joined, navigated to the mini view, its grid empty) | all paused | resumed |
| `Some(set)` | a view client showing `set` | the named ones resumed, every other paused | resumed |

The decision is pure and unit-tested (`view::wants`, `view.rs:68`; `view::plan`,
`view.rs:97`): a consumer is created with `ConsumerOptions.paused = !wanted`
(`room_manager.rs:589` — ⚠️ mediasoup 0.20.0 creates consumers *resumed* by default,
whatever the old comment there said), and a report that names a producer before its
consumer exists is kept and honoured at the consume.

**No map guard across a worker round trip (P1.1).** Every async method of the room
manager reads under its DashMap guards, drops them, awaits the worker, and takes a guard
again only to record the result — the pattern FR-30's `set_producer_paused` set. A guard
held across an `.await` does not park the task that holds it; it parks the **thread** of
every task that wants the same shard, and a production pod's 2 CPUs give tokio 2 worker
threads:

```mermaid
sequenceDiagram
    participant A as task A (consume)
    participant W as mediasoup worker
    participant B as tasks B, C (consume)
    participant RT as tokio's 2 threads
    A->>A: takes the participant's entry
    A->>W: consume, then await
    B->>RT: scan the same map, PARK both threads
    W-->>A: answered, A is ready to run
    Note over A,RT: no thread is left to poll A, so the entry is never released<br/>and /health stops answering until the liveness probe kills the pod
```

P1 first shipped with `consume` holding the participant's entry across both of its round
trips, and on 2026-10-27 a field run's joins froze a production pod that way twice before
it was rolled back. Two nets now catch it, and neither catches everything:

- **A build error for the common shape.** The root `clippy.toml` lists dashmap's guard
  types for `clippy::await_holding_invalid_type`, which CI's `-D warnings` denies. A guard
  dropped with `drop()` still counts, because a value that was borrowed stays in the future
  until its scope ends, so a guard lives in a block that ends before the await
  (`connect_transport`, `room_manager.rs:359`). ⚠️ The lint matches the type of the value
  held, so it sees a bare guard but **not** one inside an `Option` (a `map.get(k)` kept
  unwrapped), a `Result`, a tuple, a struct or an iterator adapter. The review measured
  it: `consume` holding an `Option<RefMut>` across its awaits passed clippy. Read what the
  await needs into owned values first, and `rooms_ref()` is crate-private so every caller
  is behind the same gate.
- **Tests on two worker threads** (`room_manager.rs`'s `tests`, `room_manager.rs:1558`). A burst of
  joins, publishes, consumes and view reports in one room, behind a watchdog: on the old
  code both threads park in dashmap's lock and the test fails at 60 s, and the review's
  `Option<RefMut>` variant froze it too. Fixed, the conference unit suite finishes in under
  2 s. Three more tests hold a participant's turn from the outside, so dropping the turn
  or its identity check fails them deterministically, and a 50-round race of two room
  creators checks `create_room`.

What the held guards used to serialise as a side effect, three pieces now hold explicitly:

| Piece | Rule | Where |
|---|---|---|
| the participant's `ops` turn | an async mutex that `consume` and `apply_view` hold from decision to record, so a report cannot land between a new consumer's `wanted` and its push into `consumers`; a waiter yields its thread | `room_manager.rs:67`, taken at `:538` and `:665` |
| "the same participant" | a record step re-reads the participant and compares its `ops` to the one it started with: a participant that left meanwhile, or left and joined again on the same connection, gets nothing recorded, and the new producer or consumer is dropped, which closes it | `room_manager.rs:488`, `:618` |
| one room per id | two joins that both found no room each build a router, and the first to insert keeps the room; an `insert` would have replaced a room that may already hold the first joiner's transports | `create_room`, `room_manager.rs:243` |

**Two pauses, two flags.** FR-30's owner pause is `Producer::pause()`, which the worker
mirrors into every consumer's `producer_paused` and which `media:consumer_created` and the
`media:producer_paused` event carry. The viewer's pause is `Consumer::pause()`, the
consumer's own `paused`. Nothing in P1 reads or writes the owner's flag, and the planner's
input (`view::ConsumerLine`, `view.rs:80`) has no field for it, so the two cannot be
confused: a viewer hiding a tile changes nothing another viewer sees, and an owner's pause
reaches every viewer whatever their view says. Locked against a real worker by
`crates/tests/src/conference_view_tests.rs:439`.

**What "visible" is.** Each remote `VideoTile` runs an `IntersectionObserver` on its root
(`ui/src/components/conference/VideoTile.vue:481`), which applies the clip of every
scrolling ancestor, and emits `visible: { visible, w, h }` once per change and `false` on
unmount (`:527`), while its parent still listens. Every layout forwards it with the stream
key (`layouts/TiledLayout.vue:23`, `SpotlightLayout.vue:25`, `SidebarLayout.vue:25`), the
call page hands it to the store (`ConferenceView.vue:456`), and the store keeps the tiles on
screen, maps stream keys to the video producers it consumes
(`ui/src/stores/conference.ts:642`) and sends one `media:view` at most every 100 ms
(`sendView`) — and again every 15 s while in the call and when the tab returns to the
foreground, so a report the socket dropped or a forward the owner pod never got heals
within the period (`seq` keeps the re-send idempotent, and the server plans nothing for a
report that changes nothing). A tile never reports for the local stream: nothing is received
for it. The cap is declared on the join only where an `IntersectionObserver` exists: a
declared viewer that never reported would have every camera paused.

| Layout | Rendered | In the view |
|---|---|---|
| tiled | `primary`, at most `tiledMaxTiles` (`useConferenceLayout.ts:306`), no scrolling | exactly the rendered remote tiles |
| spotlight | the big tile, a 120 px filmstrip that scrolls sideways | the big tile plus the strip tiles inside the strip's viewport |
| sidebar | the big tile, a 280 px column that scrolls | the same rule |
| the mini view (another page of the app, `MiniConference.vue`) | up to three remote cameras in the app bar's widget, no `VideoTile` | exactly those three (the widget reports them itself; the per-key count tolerates its report overlapping a tile's during the page switch); the rest paused until the call page is back; audio flows, and the app shell's `CallAudio` plays every participant's, these three included (#3563) |

A tile scrolled into view plays within a second: one debounce, one round trip, and the
worker requests a key frame the moment a consumer resumes (`SimpleConsumer::UserOnResumed`
in mediasoup-sys 0.10.0). FR-124's black-picture detector needs three black samples, about
3 s, so a resumed tile paints long before it could be judged. Its sampler keeps running on a
paused tile too — safely: `sampleLuma` answers `null` until the element has a frame
(`ui/src/utils/blackPicture.ts:82`), and once a tile has painted, pausing its consumer
leaves the last frame on screen, which is not black unless the camera was. A tile in
picture-in-picture reports itself visible even when its strip has scrolled it out, so the
floating window keeps playing.

**Opus DTX.** When `meeting.audio_dtx` is true the microphone producer is created with
`codecOptions: { opusDtx: true }` (`ui/src/stores/conference.ts:574`); Chrome then sends
about one packet every 400 ms while the microphone hears silence, and the SFU forwards
exactly what it gets. FR-127's P0 arithmetic is why: fifty people unmuted and quiet cost
more packets than one worker carries without it.

**Switches** — `[meetings]` in `crates/config/src/settings.rs`, env `ROOMLER__MEETINGS__*`:

| Setting | Default | Off means |
|---|---|---|
| `visible_tiles` (`:387`) | on | the server ignores `caps` and every `media:view`, every consumer is resumed at creation, and the client is told `meeting.view = false`, so it stops reporting — today's shape, exactly |
| `audio_dtx` (`:394`) | on | `meeting.audio_dtx = false`, the client produces as before |
| `view_max` (`:399`) | 49 (the UI's own grid maximum) | a load guard, not a policy: a longer report is truncated in the order sent |

**Reading it.** `GET /api/cluster/status` gains `local.media_video_paused` — the video
consumers held back by their viewers' views, never the owner's FR-30 pause
(`crates/api/src/cluster/metrics.rs:101`, from `MediaGauges::video_paused_total`,
`crates/modules/conference/src/lib.rs:145`) — and each row of `media_rooms_detail` its
`video_paused`. With `RUST_LOG=roomler_ai_mod_conference=debug` every applied report logs
`view applied` with `resumed` and `paused` counts. What this lever buys in packets, and the
two that follow it (simulcast, a room piped across workers), are in the FR's §3.0.

## The `rc:*` plane (agents, tunnel clients, controllers)

Defined in `crates/remote_control/src/signaling.rs` (`ClientMsg` / `ServerMsg`,
~60 wire tags). Serialization is **wire-locked by tests**: tags are pinned,
ObjectIds serialize as raw hex, `Permissions` as pipe-separated names. Renaming a
tag is a deliberate wire break.

| Family | Tags | Purpose |
|---|---|---|
| Agent lifecycle | `rc:agent.hello` · `rc:agent.heartbeat` · `rc:agent.sleeping` · `rc:agent.update` · `rc:agent.join_org` · `rc:goodbye` | Hello carries caps (codecs, transports, rpc), displays, advertised routes; heartbeat every 30 s, with the device's power posture (`power`, FR-55 P4); `rc:agent.sleeping {power}` is the device's goodbye just before the OS sleeps it, which the server records and answers with the ordinary teardown, so the device reads **asleep** instead of **offline** ([power.md](power.md) §3); `rc:agent.update {pin?, deadline_secs?, push_id?}` is an operator's push: since FR-156 P2a the server always names how long the device may wait for its live work (900 s unless the operator picks another, at most 7 h, 0 with `rc.update_wait` off) and an id per push, which the device's caps word `update_wait` names when it reports on the push ([installation.md](installation.md#an-operators-push-and-its-deadline-fr-156-p2a)); `goodbye` carries a close reason (deleted / replaced / policy) |
| Remote-desktop session | `rc:session.request` · `rc:session.created` · `rc:request` · `rc:ready` · `rc:terminate` · `rc:session.stats` · `rc:error` | Session state machine between controller, server, agent |
| Session resume ([FR-138](fr/FR-138-the-session-outlives-its-control-socket.md), wire only) | `rc:agent.resume_window {secs}` · `rc:session.resumed {session_id}` · `rc:session.detached {session_id, resume_by}` · `rc:session.rejoin {session_id}`, and the fields `kept_sessions` on `rc:agent.hello`, `replaces` on `rc:session.request`, `resume_secs` on `rc:session.created`, with the `rc-resume` verb in `AgentCaps.rpc` | A live session outlives its device's control socket: the device keeps its peer and claims it back in its next hello, the viewer holds and rejoins, and the server decides each claim. **Inert at window 0**, as P1a shipped it: every field is absent unless set, nothing sends the four messages, nothing reads `kept_sessions` or `replaces`, and a rejoin is dropped unanswered, as a server before it drops it. The window (`ROOMLER__RC__SESSION_RESUME_SECS`, default 0) and the platform admin's resume scope (`/api/admin/rc-resume-scope`) gate it. `resume_by` is unix ms on the server's clock. `rc:agent.resume_window` is never sent to an agent without the verb |
| Tunnel session resume ([FR-158](fr/FR-158-tunnel-session-outlives-control-sockets.md) P2) | `rc:agent.tunnel_resume_window {secs}` · `rc:tunnel.resumed {session_id}`, and the field `kept_tunnels: [{session_id, role: client \| exit}]` on `rc:agent.hello`, with the `tunnel-resume` verb in `AgentCaps.rpc` | A live quic-v1 tunnel session outlives either device's control socket for the window: the server detaches the half whose socket dropped, sends nothing, and ends what nobody claims by `resume_by`. The window (`ROOMLER__RC__TUNNEL_RESUME_SECS`, default 0) and FR-138's resume scope gate it; it is told after the hello, right after `rc:agent.resume_window`, and never to an agent without the verb. `kept_tunnels` is absent unless set, and a role this server does not know decodes as `unknown`, which no record names. Each claim is answered once, before the hello's read loop starts: `rc:tunnel.resumed {session_id}` when every check passes (P2b), and otherwise `rc:tunnel.terminate {server_terminated}`, `close_connection` true for a claim as `exit` and false for one as `client`. At window 0 every claim is refused with nothing read. See [tunnels.md](tunnels.md#the-claim-p2b) |
| Control-socket hand-over ([FR-22](fr/FR-22-time-to-first-frame.md) Part 5, wire only) | `rc:agent.handover {level}`, with the `ws-handover` verb in `AgentCaps.rpc` | How far the server accepts a device's replacement control socket at a network change: `shadow` or `act`, told after the hello to a device that says the verb. Silence is `off`, from this server and from one that has never heard of the hand-over alike. The level is `ROOMLER__RC__CONTROL_WS_HANDOVER` (default `shadow`), and the device does the lower of it and its own key. Never sent to an agent without the verb. See [how an agent socket ended](#how-an-agent-socket-ended-3517) |
| SDP / ICE | `rc:sdp.offer` · `rc:sdp.answer` · `rc:ice` | WebRTC negotiation relayed through the server |
| Consent | `rc:consent` · `rc:consent.pending` · `rc:consent.no_surface` | Owner consent decision (pairs with the HTTP capability URLs); and, while the question waits, that the device is locked, or that nothing there could show it (#3962). The last two decide nothing ([remote-control.md](remote-control.md) §11.2) |
| Keepalive | `rc:ping` / `rc:pong` | Application-level liveness |
| Tunnel session | `rc:tunnel.hello` · `.open` · `.opened` · `.terminate` · `.revoked` | Client ⇄ agent tunnel establishment (`open_nonce` correlates concurrent opens) |
| Tunnel TCP flows | `rc:tunnel.tcp.request` → `.forward` → `.accept`/`.reject` · `.half_close` · `.closed` | Per-flow lifecycle |
| Tunnel UDP flows | `rc:tunnel.udp.request` → `.forward` → `.accept`/`.reject` · `.closed` | SOCKS5 UDP ASSOCIATE flows |
| Tunnel carriers | `rc:tunnel.sdp.offer`/`.answer` · `.ice` · `.quic.setup`/`.ready`/`.candidate` | WebRTC-DC and QUIC data-plane negotiation |
| Overlay | `rc:overlay.join` · `.endpoints` · `.srflx` · `.leave` · `.relay_request` → `.netmap` · `.netmap_delta` · `.relay_grant` · `.force_derp` · `.warm_relay_request`/`.warm_relay_grant` | Mesh membership, endpoint discovery, relay coordination |
| Relay / DERP | `rc:relay.regions` · `.probe_report` · `.derp_ticket_request`/`.derp_ticket` | Multi-region PoP selection + ticket auth for standalone DERP relays |
| Fleet RPC | `rc:rpc.exec` · `.cancel` · `.result` · `.request` · `.response` | Remote command execution over the control WS (see [fleet-rpc.md](fleet-rpc.md)) — capability-gated via `AgentCaps.rpc` |
| Overlay key rotation | `rc:agent.key_rotate` → `rc:agent.key_rotated` | An **order** to re-mint the device's overlay key, never a delivery: the order carries no key material (test-locked), the report carries public keys only and is sent on every outcome, refusals included, then re-sent on the next session. One order waits with no report: on an `[[orgs]]` entry of root's daemon on a Mac whose overlay is off, while the host holds live work (FR-155 P3-3; see [overlay-key-rotation.md](overlay-key-rotation.md)) — capability-gated via `AgentCaps.rpc` (`key-rotate`), never sent blind |
| Retired with FR-90 (FR-137) | `rc:hive.*` · `rc:vault.*` · `rc:knowhow.*`, and the user socket's `hive:*` | **Reserved, never reused.** A 0.4.199 agent, or a tab opened before FR-90 was parked, still sends and expects frames under them, so a new tag named into one would feed a build that means something else by it. The same holds for FR-90's 21 `RpcCap` spellings, which such an agent keeps advertising and which match by equality, and for the module ids `hive`, `vault`, `knowhow`. The lists are `RETIRED_RPC_VERBS` (`crates/remote_control/src/models.rs:1418`), `RETIRED_RC_TAG_FAMILIES` (`:1447`), `RETIRED_USER_WS_NAMESPACES` (`:1452`) and `RETIRED_MODULE_IDS` (`:1456`), locked by `retired_rpc_verbs_are_never_reused` (`:9494`), `retired_wire_families_and_module_ids_are_never_reused` (`:9563`) and a frozen 0.4.199 hello (`a_0_4_199_hello_with_the_retired_words_still_parses`, `crates/remote_control/src/signaling.rs:5558`). The checklist: [retired-names.md](retired-names.md#reserved-after-fr-90-was-parked-fr-137) |

### Remote-desktop session setup

```mermaid
sequenceDiagram
    participant C as Controller (browser /ws user)
    participant S as Server (Hub)
    participant A as Agent (/ws role=agent)

    C->>S: rc:session.request {agent_id}
    S->>A: rc:request {session, controller, permissions}
    A->>A: consent (auto-grant or LocalAPI/tray prompt, 30 s timeout)
    A->>S: rc:ready
    S->>C: rc:session.created
    C->>S: rc:sdp.offer
    S->>A: rc:sdp.offer
    A->>S: rc:sdp.answer
    S->>C: rc:sdp.answer
    C-->>S: rc:ice (trickle, both directions)
    S-->>A: rc:ice
    Note over C,A: DTLS/SRTP established — video, input,<br/>clipboard, files, apps ride P2P from here
    C->>S: rc:terminate (or agent/server side)
```

Once the P2P link is up, everything else is **DataChannel traffic that never
touches the server**: input events, clipboard chunks, file transfers, the apps
menu, cursor shapes, decoder statistics (`rc:decodestat` feedback that drives the
agent's rate control), decode-error reports (`rc:decode-error`, one per error, counted
into the session's stats: FR-132, [remote-control.md §11.10](remote-control.md#1110-the-viewers-decode-errors-fr-132-p1)),
and — on the DC render paths — the video bitstream itself.

### Tunnel flow open

```mermaid
sequenceDiagram
    participant T as roomler CLI
    participant S as Server (policy)
    participant A as Agent (exit)

    T->>S: rc:tunnel.hello {supported_transports}
    T->>S: rc:tunnel.open {agent_id, transport}
    Note over T,A: Drawn for quic-v1 / quic-derp-v1. On webrtc-dc-v1, rc:tunnel.sdp.offer / .answer and rc:tunnel.ice<br/>take the place of the quic.* frames, the tcp.* frames are the same,<br/>and each flow rides the pool DataChannel its tcp.accept names (dc_index)
    S->>A: rc:tunnel.quic.setup {quic_auth_token}
    S->>T: rc:tunnel.opened {session_id, transport, quic_auth_token}
    A->>S: rc:tunnel.quic.ready {cert_fingerprint, addrs}
    S->>T: rc:tunnel.quic.ready
    T->>S: rc:tunnel.quic.candidate {relay addr} (QUIC-over-TURN only)
    S->>A: rc:tunnel.quic.candidate
    T-->>A: QUIC (direct → TURN-relayed → TURNS/TCP :443, or DERP)
    T->>S: rc:tunnel.tcp.request {flow_id, dst}
    S->>S: ACL policy evaluate (default-deny)
    S->>A: rc:tunnel.tcp.forward
    A->>A: agent-local ACL + dial dst
    A->>S: rc:tunnel.tcp.accept
    S->>T: rc:tunnel.tcp.accept
    T-->>A: QUIC stream for the flow ({flow_id} preamble)
```

### Overlay join

```mermaid
sequenceDiagram
    participant N as Node (roomlerd / CLI)
    participant S as Server (IPAM + netmap)
    participant P as Peers

    N->>S: rc:overlay.join {wg_pubkey, advertised_routes}
    S->>S: lease overlay IP (pool-first, then cursor)
    S->>N: rc:overlay.netmap {self, peers, cidr, magic_dns}
    S->>P: rc:overlay.netmap_delta {adds}
    N->>S: rc:overlay.endpoints {lan, public} + rc:overlay.srflx
    S->>P: rc:overlay.netmap_delta (endpoint refresh)
    Note over N,P: carriers negotiate per peer:<br/>LAN → public → srflx punch → relay → DERP
    N->>S: rc:overlay.relay_request (only if needed)
    S->>N: rc:overlay.relay_grant {worker, creds}
```

## DERP

`GET /derp?role=agent&tid=<tenant>` with `Authorization: Bearer <agent-jwt>` (or,
from a daemon older than 0.4.210, `?token=<agent-jwt>`; [above](#where-a-native-clients-credential-travels-3656))
upgrades to a minimal frame relay for overlay pairs where **both** sides are
UDP-blocked:

- Frames are `[dst_pubkey(32) || payload]` client→server, rewritten to
  `[src_pubkey(32) || payload]` on delivery.
- Hard tenant/network isolation; the payload is WireGuard ciphertext the relay
  cannot read.
- Standalone regional PoPs (`crates/derp-relay`) run the same protocol DB-free,
  authenticated by Ed25519 tickets minted over `rc:relay.derp_ticket_request`. A
  ticket travels like the JWT: `Authorization: Bearer <ticket>`, or `?ticket=` from
  an older daemon, with the same precedence and the same challenge
  ([scripts/relay-pop/README.md](../scripts/relay-pop/README.md#the-admission-ticket-and-the-access-log-3656)).
  - **Each control connection asks for its ticket once (#4569).** The first
    `rc:relay.regions` list on a connection that names a regional relay asks for
    an admission ticket, whatever ticket the org loop's slot already holds, and no
    later list on that connection asks again (`DerpTicketConn::on_regions`,
    `agents/roomlerd/src/relay_probe.rs:183`, from the arm at
    `agents/roomlerd/src/signaling.rs:6683`). The arm that takes the reply fills the
    slot, which the regional dialer reads at each connect attempt
    (`agents/roomlerd/src/derp.rs:367`), and schedules the ticket's renewal on the same
    connection, at about 90 % of its remaining validity
    (`agents/roomlerd/src/signaling.rs:6725`, `relay_probe.rs:200`).
    The renewal ends with its connection, so a later connection's ask never waits on
    it. So while a daemon is connected it holds a regional relay ticket that has not
    ended, after any number of reconnects, and the tickets minted stay about one per
    connection, plus the renewals.

**A token rotation (FR-155 P1d).** While the agent token rotation is on, the central
relay admits a registration only at the device's current token generation, and a
rotation ends the device's registrations below its new generation on every pod
([overlay-communication.md § 6](overlay-communication.md#server-side)). A refused
registration wrote nothing, and its line says why:

| Line | Fields | What refused it |
|---|---|---|
| `derp: REFUSED at registration` | `reason`, `generation`, `row_gen`, `at=registration` | the row, read on the primary after the registration frame: removed, quarantined, or of another generation (the upgrade's `reason`) |
| `derp: REFUSED — agent row unavailable` | `e`, `at=registration` | the row could not be read within 10 s; DERP fails closed, as at its upgrade |
| `derp: registration REFUSED — below the generation this pod admits for the device; closing` | `generation`, `floor`, `at=registration` | the floor of a rotation this pod applied, or the registration of a higher generation in place for the key, which stays |

A registration that a rotation ended closes with
`derp: closing: a token rotation ended this connection (by=rotated)`, then the usual
`derp: node disconnected`.

**A socket that goes silent (#4600).** The central relay pings each `/derp` socket
every 30 s and ends one that has delivered no frame for 90 s, three of its periods,
as a lost link: its registration goes as after a read that failed, and a newer
registration of the same key stays, on its pod or another. The registration frame is
awaited under the same deadline, armed at the upgrade
([overlay-communication.md § 6](overlay-communication.md#a-socket-that-goes-silent-is-ended-4600)).
Each end says why in one INFO line:

| Line | Fields | What ended the socket |
|---|---|---|
| `derp: no registration frame within the receive deadline; ending the socket as a lost link` | `agent_id`, `node`, `silent_s` | no frame within 90 s of the upgrade. Nothing was registered, so no line follows it |
| `derp: the node delivered no frame within its receive deadline; ending its socket as a lost link` | `agent_id`, `network_id`, `node`, `pk`, `silent_s` | a registered node sent nothing for 90 s. The usual `derp: node disconnected` follows |

The regional relays (`crates/derp-relay`) do the same with the same numbers, their
first Ping one period in, and say why in their own two lines
([overlay-communication.md § 6](overlay-communication.md#a-socket-that-goes-silent-is-ended-4600)):

| Line | Fields | What ended the socket |
|---|---|---|
| `derp-relay: no registration frame within the receive deadline; ending the socket as a lost link` | `network`, `silent_s` | no frame within 90 s of the upgrade. Nothing was registered, so no line follows it |
| `derp-relay: the node delivered no frame within its receive deadline; ending its socket as a lost link` | `network`, `silent_s` | a registered node sent nothing for 90 s. The usual `derp-relay: node disconnected` follows |

## Connection hygiene

- Agents keep one outbound WSS control link: WS ping every 25 s,
  `rc:agent.heartbeat` every 30 s, exponential reconnect capped at 60 s.
  - The ladder restarts at 1 s when a connection that sent its hello lived ≥ 30 s
    and then dropped (#2221). Before that, a successful reconnect kept the
    ladder where the outage left it, so the next ordinary drop waited out the
    PREVIOUS outage's step (8 s in the field after a pod roll; up to 60 s).
  - A server that accepts and drops at once still climbs the ladder. That 30 s
    bar is what keeps a flapping server from drawing a fleet-wide reconnect
    every second.
- A `401` on upgrade (after [the one query-form redial](#how-the-daemon-and-the-cli-dial-3656)
  where that applies) is not fatal. It closes the sessions the agent kept, and
  FR-103 looks for a newer token in the config file, else renews this one, and
  retries once (`agents/roomlerd/src/signaling.rs:1795`). Otherwise the agent
  waits 30 s, 60 s, 5 min, then an hour between tries
  (`agents/roomlerd/src/signaling.rs:2158`), and the third refusal in a row raises
  the re-enrollment prompt on the primary org.
- Agents also enforce **receive-liveness**: no inbound frame for 80 s ⇒ reconnect —
  this heals half-open sockets that TLS-inspecting middleboxes keep artificially
  alive.
- Tunnel clients (`roomler`) keep one WSS control socket per session, with a WS ping
  every 30 s and a 90 s receive deadline of their own. The server pings that socket
  every 30 s as well and ends one that has delivered no frame for 90 s, as a lost
  link (#4571, [tunnels.md](tunnels.md#a-socket-that-goes-silent-is-ended-4571)).
  Each write the server makes to it has a send deadline of 30 s plus its size at
  32 KiB/s (#4680), and one that misses it ends the socket the same way; the server's
  own end of the socket completes within 10 s (#4649,
  [tunnels.md](tunnels.md#each-write-has-a-deadline-and-the-servers-end-is-bounded-4649)).
  A frame from outside the connection (what the session's exit relays, an overlay
  push) is put on its queue at once, and a full queue (4,096 frames, or 16 MiB) ends
  the socket as a lost link (#4662, `crates/modules/network/src/tunnel/queue.rs:279`,
  [tunnels.md](tunnels.md#every-push-returns-at-once-and-a-full-queue-ends-the-socket-4662)).
- Each overlay node keeps one `/derp` socket to a relay. The central relay pings it
  every 30 s and ends one that has delivered no frame for 90 s as a lost link, a socket
  that never sends its registration frame too (#4600, `DERP_KEEPALIVE`,
  `DERP_SILENT_PERIODS`, `crates/modules/network/src/derp.rs:100`, `:109`;
  [overlay-communication.md § 6](overlay-communication.md#a-socket-that-goes-silent-is-ended-4600)).
  Every daemon that dials it answers each Ping, and since agent-v0.3.0-rc.293 it also
  pings every 25 s and dials again after 80 s with no inbound frame
  (`agents/roomlerd/src/derp.rs:56`, `:61`). A regional relay does the same, with the
  same numbers and its first Ping one period in (`DERP_KEEPALIVE`,
  `DERP_SILENT_PERIODS`, `crates/derp-relay/src/main.rs:1290`, `:1297`;
  [scripts/relay-pop/README.md](../scripts/relay-pop/README.md#a-socket-that-goes-silent-4600)):
  every daemon that dials one, since agent-v0.3.0-rc.302, pings every 25 s on its own.
- Each agent's control socket (`/ws?role=agent`) has its own writer on the server, with
  a bounded queue in front of it (#4675, core's writer with no Ping period,
  `crates/modules/fleet/src/socket.rs:295-298`, started once the Hub admits the
  connection). The pump puts each of the Hub's messages to the device on the queue and
  returns, and the writer sends it (`pump_server_messages`, `:1941`). The pump starts only
  once the registration's read of the row admits the connection (`:497`,
  [below](#how-an-agent-socket-ended-3517)). The queue holds 64 messages, as many as the Hub's
  channel to a device (`SERVER_TX_CAPACITY`, `crates/modules/fleet/src/hub.rs:47`), and
  16 MiB. A full queue drops the message, as a full channel to a device does, and the
  socket stays; one WARN a second at most counts the drops (`agent WS queue full:
  messages dropped`, with `dropped`). The one sender that waits instead is a hello's
  answers to its tunnel claims (FR-158 P2b): each waits for room in this queue, up to
  the hello's answer deadline, and goes in directly, not through the Hub's channel
  (`SocketQueue`, `crates/core/src/agent_socket.rs:94`; `WsSender::send_when_room`,
  `crates/core/src/ws/writer.rs:327`; [tunnels.md](tunnels.md#the-claim-p2b)). Each
  write has a send deadline of 30 s plus its
  size at 32 KiB/s (`AGENT_SOCKET_SEND_DEADLINE`, `AGENT_SOCKET_SEND_FLOOR`,
  `socket.rs:1911`, `:1922`), so the netmap a large organisation sends at each join,
  several MB, gets the time a slow link needs. A write that misses it ends the socket as
  a lost link (`cause=send_deadline`, [below](#how-an-agent-socket-ended-3517)), and the
  device dials again. At the teardown the writer writes what is queued, within 1 s,
  then ends; a device that does not read is cut at the bound (`socket.rs:1417-1435`).
  The server sends no Ping on this socket: the device's own pings and heartbeats feed
  its receive deadline, and a socket silent past `rc.ws_rx_deadline_secs` is reaped.
- That socket is read on while one of its messages is handled (#5600,
  `crates/modules/fleet/src/socket.rs:712`). Most messages wait for the database, and a
  device whose Ping is not read has no Pong: after two such Pings it drops the
  connection. So until #5600 every device left a server whose database was away, and all
  of them came back at once.
  - Messages are handled one at a time and in the order they came. What was read waits in
    a queue (`Ahead`, `crates/modules/fleet/src/socket_ahead.rs`): at most 256 messages or
    1 MiB of one connection, and 64 MiB of all connections of a pod (`MESSAGES`, `BYTES`, `BYTES_OF_ALL`).
    Past that the socket is not read until there is room, and the receive deadline does
    not run.
  - A heartbeat renews the device's presence record in Redis as it is read, before its
    writes to the database. The record runs out after 90 s, and the other pods go by it.
  - When the device ends its socket, what waits is handled before the teardown, for 10 s
    at most (`REST_WITHIN`, `socket.rs:1362`), and the rest is dropped. After any other
    end (the Hub's cancel, the writer's, the receive deadline) it is dropped at once. The
    message in hand always runs to its end: a write given up half way can still land
    after the teardown's `Offline`.
  - A device that comes back on another pod within those 10 s has said its hello there, and
    an older heartbeat that carries capabilities can be written after it here. The row then
    shows the older ones until the device announces them again. The write does not ask whose
    connection the row names, as the teardown's does: the hello's own write is best effort,
    and a live connection whose hello did not reach the row would never have its
    capabilities written.
  - What a person waits for stands in the same queue: a consent answer or the end of a
    session behind a heartbeat waits for that heartbeat's queries, as it did before.
- A connection that outlives an outage of the database is ended for what the outage took
  (#5600, `crates/modules/fleet/src/said_in_vain.rs`). A device says most things once: its
  join, its relayed addresses, a changed capability. Until #5600 a longer outage ended
  every connection, and the next one said everything anew.
  - Each message whose loss nobody repairs within about a minute (`Said::of`) leaves a mark
    when its handling met a database that is away
    (`crates/services/src/dao/away.rs`: no server to be found, a broken connection, a
    server that is no primary). A row that does not decode, or any other fault of the
    device's own, leaves none.
  - The connection ends 16 to 36 s after the database took a heartbeat of the device again,
    at a random point. It is 75 to 95 s where only its public addresses, what it measured
    of its network or its request for relay credentials were lost. Said again with success
    by then, a mark is gone.
  - Nothing is ended while something lives on the connection that would end with it: a
    remote session, a command, a tunnel. One that the server keeps for the next connection
    (`rc.session_resume_secs`, `rc.tunnel_resume_secs`) does not count. It is looked at
    every 5 s. A tunnel has one limit: where the join or the hello is lost, the device is
    out of its network, and the end goes before a tunnel 5 min after it was due
    (`TUNNEL_WAITS`). A forward dials again by itself; one that is always open would keep
    the device out for days.
  - After an end the device is left alone for 5 min, after the next ones for 10, 20, 40 and
    then 60 min, on this pod (`LEFT_ALONE`). Two hours without one start it over.
  - `rc.said_in_vain_secs` is the least wait, 16 by default, and 0 ends none
    ([deployment.md](deployment.md)). The disconnect line says `cause=said_in_vain`.
  - Limits. The server does not see an SSH session over the mesh, nor a recording the
    device makes for itself; neither runs over this socket. Where only an address or
    another smaller thing is lost, a forward that is always open puts the end off for as
    long as it is open, unless tunnels are kept. Rows of the audits (SSH, recording, the
    privacy screen) that the outage took are not written later.
- Each pod ends the control socket of a device whose row reads removed or quarantined
  within one period of `rc.presence_sweep_secs` (30 s by default, never under 5 s) and
  5 s more, whatever the token rotation says (#4704). Once a period the pod reads the
  rows of the device sockets it holds, on the primary in one query
  (`AgentDao::row_liveness_on_the_primary`, `crates/services/src/dao/agent.rs:1745`),
  and each entry takes its verdict (`verdict`,
  `crates/modules/fleet/src/generation_check.rs:232`). A removed row's connection is told
  the removal's `rc:goodbye AgentDeleted` and ends `by=removed` 5 s on, through the step
  the removal's kick runs (`Hub::end_for_its_row`,
  `crates/modules/fleet/src/hub/row_check.rs:81`). A quarantined row's is told the
  upgrade's goodbye and ends `by=quarantined`, and its teardown closes the socket with
  the upgrade's close frame 4003 `agent_deleted` (`close_queue`,
  `crates/modules/fleet/src/socket.rs:2374`). A row the read does not return ends its
  connection at the second read in a row that misses it, as a removed row's. A read that
  fails ends nothing, a row of another tenant is left as it is with a warning, and an end
  takes the entry only while it holds the connection the round read. The presence
  writes match only a row a registration admits, live and not quarantined
  (`AgentDao::admitted`, `crates/services/src/dao/agent.rs:1793`): the hello's, the
  teardown's `Offline`, `mark_status`, a pod's shutdown and the heartbeat's `Online`. So
  none of them changes the `status` of a removed or a quarantined row; the heartbeat
  writes its other fields on such a row as on any other. `rc.row_liveness_check`
  (`ROOMLER__RC__ROW_LIVENESS_CHECK`, default on) is the switch; off, the round is
  FR-155 P1c's alone
  ([`device-credentials.md`](device-credentials.md#each-pods-round-ends-the-socket-of-a-removed-or-quarantined-row-4704)).
- `rc:goodbye` close reasons distinguish *replaced by newer connection* (benign
  restart) from *deleted / policy-rejected* (stop retrying).
- At a MAJOR network change an agent pings its control link at once and judges it
  in two windows of 10 s, instead of trusting it for another keepalive. Beside
  that it dials a replacement socket, and where both sides say `act` and the old
  socket stays silent, the next connection starts on the replacement
  ([below](#the-control-socket-at-a-network-change-fr-22-part-5)).
- Browser tabs keep one WSS socket each (`/ws` with no `role`). Each has its own
  writer, with a bounded queue: a delivery puts its message on the queue and returns,
  and the writer sends it (#4657, `crates/core/src/ws/writer.rs:460`). A full queue
  (4,096 messages, or 16 MiB of queued messages: `crates/core/src/ws/writer.rs:89`, `:98`),
  or a write past the 30 s send deadline (`crates/core/src/ws/writer.rs:65`), ends
  that socket as a lost link. The server pings the socket every 30 s and ends one
  that has delivered no frame for 90 s, as a lost link (#4600,
  `crates/core/src/ws/writer.rs:41`, `:50`). The page is connected at the server's
  `connected` frame (`ui/src/stores/ws.ts:452`), sends its own `ping` every 30 s from
  then (`:466`, `WS_PING_EVERY_MS` `:50`), and dials again 3 s after a close (`:440`).
  A page that reads the line `socket:seat_ended`, or a close with code 4030, arms no
  redial (FR-162 P2, `:746` `park`): it dials once when it comes into view again, or
  when its person presses Reconnect on its notice (`:774` `resume`). Every dial names
  its page (`:316`). Every end of the socket runs its cleanup once
  (`crates/api/src/ws/handler.rs:458`).
- The page holds the other direction (#5041,
  [below](#a-socket-that-delivers-nothing-to-the-page-5041)): a `ping` it sends in view
  must be followed by some frame from the server within 60 s, or 30 s for a ping someone
  waits on, or it ends the socket and dials again within 2 s. Before its first ping, a
  socket that has opened must bring the `connected` frame within 30 s, under the same
  rule, and within 60 s, then 120 s, while sockets in a row miss it (#5049). Before its
  open, a dial must be answered within the same wait, by the same count, or the page
  ends it and dials again (#5052).
- One rule holds on an agent's control socket and on a browser tab's socket: the
  WebSocket library answers a Ping with one Pong, with the Ping's payload, and neither
  read loop sends a Pong (#4675, `crates/modules/fleet/src/socket.rs:1273`; #4692,
  `crates/api/src/ws/handler.rs:499`).
- Every socket holds a place in its pod's table of sockets, under its identity, from
  its upgrade to the end of its task. The table is counted and recorded, and it
  refuses no socket. At `act` it ends one kind: a device's oldest socket that has said
  no hello, when the device holds more of them than its number
  ([below](#the-sockets-an-identity-holds-on-a-pod-fr-162)).

### A socket that delivers nothing to the page (#5041)

The server's receive deadline holds a tab's socket in one direction: frames up. The
page's own `ping` keeps that deadline from firing, so until #5041 a socket that took the
page's frames up and delivered none down stayed open for as long as the page pinged. On
2026-12-14 a phone's socket did this for three minutes: 18 remote-control requests
reached the server, each was answered into the socket, and no answer reached the page,
whose ladder re-sent each retry into the same socket
([remote-control.md §12.1.9](remote-control.md#1219-a-signalling-socket-that-delivers-nothing-down-5041)).

The server answers each `ping` with a `pong` (`crates/api/src/ws/handler.rs:724-727`).
The page now holds the socket to it, as an agent holds its control socket to its
receive deadline:

| | |
|---|---|
| The question | A `ping` the page sends while it is in view arms one deadline (`ui/src/stores/ws.ts:481` `ping`). A ping whose answer would be due no sooner than the question already out asks nothing new: the question due first decides. |
| The answer | Any frame from the server, whatever it holds, a `pong` or a push (`:397`). The `pong` goes to every socket of the person on the pod (`crates/core/src/ws/dispatcher.rs:34`, a local broadcast), so another tab's `pong` can answer this tab's ping. It is still a frame on this socket, which is all the rule asks: the broadcast needs no change on the rule's account. |
| The deadline | 60 s, two ping periods, for the page's own periodic ping (`WS_DOWNWARD_DEADLINE_MS`, `:75`); 30 s for a ping someone waits on (`WS_DOWNWARD_ASKED_DEADLINE_MS`, `:84`). It is a round trip, not the downward leg alone. The server makes the `pong` in its read loop, behind any upward frame it is still handling. Its 30 s send deadline (`USER_SOCKET_SEND_DEADLINE`, `crates/core/src/ws/writer.rs:65`) ends when the pod's socket takes the frame, and the pod's and the ingress's buffers and the link come after it. So a healthy socket can take past 30 s: a large frame ahead of the `pong` on a slow link, or TCP's backoff after a mobile outage. The check nobody waits on gets two periods, near the agent's own 80 s, because a redial costs the page a resync and a call a rejoin. |
| Past it | The page ends the socket, its handlers off first, and dials again after a random wait of up to 2 s (`:522` `downwardDead`; `WS_DOWNWARD_REDIAL_JITTER_MS`, `:163`), so the pages of a pod that stalled do not all dial again in one wave. The new socket's `connected` frame is a re-connect (`ws:reconnected`). The shell fetches what no push could bring, every feature sees its socket go and come back as at any redial, and a call on the page joins again on the new connection ([above](#a-call-follows-its-pages-socket-5041), with its switch `roomler-call-rejoin`). The close goes up the leg that still works, so the server lets go of what the dead socket held (a remote-control session it made and could not answer into ends at the close). |
| A feature that waited in vain | `checkDownward()` (`:678`) asks at once instead of at the next ping, held to 30 s. It tightens a periodic ping's question that is due later, and never asks twice. The remote-control viewer calls it when its 4 s request bound fires (`ui/src/composables/useRemoteControl.ts:5248`), so a dead socket is ended within 34 s of the first unanswered request. |
| How soon | Within 90 s of the leg going dead with no feature asking (a ping just answered: the next goes 30 s later, with its 60 s); within 30 s of a `checkDownward` or of the page coming into view; within 30 s of the open for a socket that never brings its `connected` frame, or 60 s or 120 s after sockets in a row that missed theirs (#5049); within 30 s of the dial for a socket that never opens, by the same count (#5052). Then the redial, within 2 s. |
| Before the `connected` frame (#5049) | The page pings only once it has the server's `connected` frame (`markConnected`, `ws.ts:452`), so until then no ping's deadline runs. The socket's open arms a deadline of its own for that frame (`onopen`, `:392`; `awaitConnected`, `:623`): 30 s (`WS_CONNECTED_DEADLINE_MS`, `:116`), twice the last for each socket in a row that missed its frame, up to 120 s (`connectedDeadlineMs`, `:153`), cleared by the `connected` frame and by nothing else the server says. Past it the page ends the socket and dials again as above, after the same jitter (`connectedLate`, `:655`; `redialDead`, `:534`). The socket that connects next is a re-connect for the shell only if the page was connected before. `checkDownward` asks nothing of such a socket (`:679`): the open's wait came first, one period as an ask's would be, and longer only while sockets in a row miss their frame, when a new socket would meet the same held server. |
| Before the open (#5052) | A dial whose upgrade is never answered stays `CONNECTING`, with no open and no close, so neither of the deadlines above runs on it. The dial arms a deadline for its open (`awaitOpen`, `ws.ts:384`, `:565`): the wait #5049 gives the frame, by the same count (`connectedDeadlineMs`, `:153`). The open clears it and arms #5049's in its place (`opened`, `:590`). Past it the page ends the dial, its handlers off first, and dials again after the same jitter (`openLate`, `:606`; `redialDead`, `:534`), and the dial counts as a socket that missed its frame ([below](#before-the-open-5052)). |
| The kill switch | `localStorage['roomler-ws-downward-liveness'] = '0'` (`WS_DOWNWARD_LIVENESS_KEY`, `ws.ts:176`), read at every dial: the page pings as before, holds no ping to a deadline, holds no open socket to its `connected` frame (#5049), and holds no dial to its open (#5052). Anything else leaves the rule on. |

**A page out of view is never judged.** A hidden page's timers are throttled (Chrome
aligns them to about one a minute) and a frozen page runs none, so a deadline there would
fire late or in a burst on resume:

- Going hidden drops the question the page was waiting on (`ws.ts:694` `onVisibility`).
- A hidden page keeps pinging, which keeps the server's receive deadline from ending its
  socket, and arms no deadline.
- Back in view it pings at once and holds that ping to 30 s: a phone that comes back
  from the background with a dead socket dials again within 30 s, not when its TCP
  gives up.
- The deadline's own handler checks again that the page is in view and the socket is
  the store's, so at most one redial follows one deadline, and none while hidden.
- An open socket's wait for its `connected` frame (#5049) follows the same rule: a
  page hidden at the open arms none, going hidden drops it, and back in view the
  socket gets its whole wait from then (30 s, or the longer wait after misses, whose
  count the hide keeps).
- A dial's wait for its open (#5052) follows it too: a page hidden at the dial arms
  none, going hidden drops it, and back in view a dial still connecting gets its whole
  wait from then, with the count kept.

**What the rule sees, and what it does not.** The `pong` is the socket's own pod
answering: `send_to_user` (`crates/core/src/ws/dispatcher.rs:34`) is a local broadcast
with no Redis hop, into the socket's own writer queue. So the rule sees a socket whose
round trip to its own pod is dead: #5041's hypothesis A, a mobile link that stalls one
way, a stale NAT, proxy or middlebox state on that one flow, or a writer that sends
nothing. It does not see #5041's hypothesis B, a reply lost before it reaches the
socket's pod:
- the cross-pod path: Redis pub/sub and the relay (`crates/modules/remote/src/relay.rs:180-215`);
- the Hub's channel and its pump (`crates/api/src/compose.rs:758-775`).

Such a socket answers every ping, no deadline fires, and the remote-control ladder
behaves as before. A redial would not reach B anyway: the dial carries `tid=`
(`ui/src/stores/ws.ts:316`) and the front hashes by it, so the new connection lands on
the same pod unless the mapping moved. In the field this tells A from B:
- a run of `abandoned` remote-control attempts beside a `[WS] no frame from the server …`
  line is A, and the line says the page ended it;
- a run with no such line, its pings answered, is B.

A remote-control retry on the new connection cannot join the dead socket's session:
the hub coalesces a duplicate request only from the same connection's sender
(`crates/modules/fleet/src/hub.rs:1912-1916`).

#### Before the `connected` frame (#5049)

The page starts pinging at the server's `connected` frame, so until #5049 a socket that
opened and never brought that frame down had no deadline at all. The page stayed
`connecting` on it for as long as its TCP connection lived, and the remote-control
ladder waited for the socket (`ws_down`) with no end. The open now starts a deadline of
its own, under the same switch and the same hidden-page rule. The wait is 30 s, and each
socket in a row that misses its frame doubles the next one's, up to 120 s; any
`connected` frame, and a sign-out, set it back to 30 s:

```mermaid
stateDiagram-v2
    [*] --> Dialing: connect()
    Dialing --> Open: onopen (the upgrade's answer)
    Open --> Connected: the connected frame (the wait back to 30 s)
    Open --> Redial: no connected frame within the wait (30 s, 60 s, then 120 s)
    Connected --> Redial: a ping no frame follows within 60 s, or 30 s when asked
    Dialing --> Redial: no open within the same wait
    Dialing --> Closed: the handshake fails
    Open --> Closed: the server closes
    Connected --> Closed: the server closes
    Closed --> Dialing: 3 s
    Redial --> Dialing: after 0 to 2 s
```

| | The server's connect path, and the deadline that holds it |
|---|---|
| Before the open | The session check (`verify_access_token`, `crates/api/src/ws/handler.rs:153`), the tenant check for a dial that names one (`member_within`, `:182`, held to 20 s since #5052's [server half](#before-the-open-5052)), and the socket budget (`admit_person`, `:225`). All of it is the handshake's, so none of it is against this deadline, which runs from the upgrade's answer. The dial's own wait holds it (#5052, [below](#before-the-open-5052)). |
| Between the open and the frame | The upgrade task (`:234`) checks the budget's verdict (`:242`) and starts the socket's analytics row when stats are on (`SessionRow::open`, `:261`). That builds the row and hands its one `insert_one` to a task of its own (`spawn_row`, `crates/core/src/user_analytics.rs:302-309`), so it returns at once. The upgrade task then queues `connected` as the socket's first frame (`handler.rs:312-317`), ahead of the writer it starts (`:319`). The writer sends it under the 30 s send deadline (`USER_SOCKET_SEND_DEADLINE`, `crates/core/src/ws/writer.rs:65`). Since #5053 nothing between the open and the frame waits on the database. |
| What can delay it | Only the writer's send deadline. A database with no primary, or one that takes the row's write and never answers (a majority write concern with no `wtimeout` while replication stalls, a stalled disk), holds the row's task, not the frame. Until #5053 the write sat ahead of `connected` with no bound of its own. No primary held the frame to the driver's server selection, 30 s (`crates/db/src/connection.rs:8-17` sets no `serverSelectionTimeoutMS`, and no connection string in this repository does, so the driver's default applies), and a write the driver retries makes two selections, so the page's first 30 s wait lost that race every time. A write never answered held the frame for as long as that lasted, and each socket the page ended left one upgrade task on the server waiting on its row. The deadline below is sized for such a server. |
| The analytics row | `SessionRow` (`crates/core/src/user_analytics.rs:207`) is a guard that stands for the socket. The upgrade task hands it to the connection, whose cleanup drops it first, ahead of every await there (`UserConn::close`, `handler.rs:600`). `serve` runs that cleanup once the writer has gone, within 1 s of the socket's end (`WRITER_ENDS_WITHIN`, `crates/core/src/ws/writer.rs:103`; a page told its seat is ended has 5 s to answer first). So the guard's drop stamps the socket's end (`user_analytics.rs:213-219`), not the cleanup's: the cleanup awaits Redis, bounded, and the conference module's read for a call session on the connection (`find_call_room_for_connection`), which has no bound of its own. The row's task (`spawn_row`, `:295`) writes the row, waits for the guard to go, and then closes it with the end the guard stamped (`close_row`, `:317`, which moves only an open row). A row whose write returns after its socket ended is closed at once, at the socket's end, so its `duration_s` does not carry the stall. While the database answers, a socket's end never leaves its row open. The write has no timeout, on purpose: a timeout that drops a write the server has already taken lets the row land later with nothing left to close it, and the analytics read an open row as connected until now (`$ifNull: [$ended_at, $$NOW]`, `crates/api/src/routes/stats.rs:1311`). What a stalled write costs: one parked task for each socket opened during the stall, the ended ones included, and, while a primary that has taken the write leaves it unanswered, one of the pool's connections. In a stall of writes alone (a majority write concern with no `wtimeout` while replication stalls), ten such writes hold the whole pool, the driver's default (no deploy configuration in this repository sets `max_pool_size`, `crates/db/src/connection.rs:10`), and the pod's other operations on the primary, reads included (the handshake's `is_member`, the cleanup's call-session read), wait behind them until the stall ends. With no primary at all the write waits in server selection, which holds no connection. The bound that would free the pool and still leave the row to its close is the server's, a `wtimeout` on the row's write concern: a follow-up. A row is still left open by a close that fails (no primary at the socket's end), and by an insert whose answer was lost and which lands after the close. A pod's exit closes no socket's row either: another pod ends those within minutes ([above](#what-a-pod-that-is-gone-leaves-open-5056-5059)). |
| The display name | The name the viewee's overlay and the owner's approval show for a controller (`ControllerName`, `handler.rs:763`): the profile's display name, else the login username. Its read starts with the socket, beside the read loop (`:349`). Until #5053 the read loop waited on it, so a read the database never answered left every frame unread, the page's `ping` among them. Now the first frame that needs the name waits on it, a frame whose text holds `"rc:` (`:695-701`), for up to 2 s (`NAME_WITHIN`, `:752`). The read loop takes one frame at a time, so the frames behind that one, a `ping` among them, wait with it, once per connection. Past the 2 s the login username stands for the connection's life, the sessions it starts later included, even if the read answers after. A read still out then, or at the connection's end, is aborted. |
| The deadline | 30 s from the open (`WS_CONNECTED_DEADLINE_MS`, `ui/src/stores/ws.ts:116`), one ping period: a person waits on this frame, as on an asked ping, and no ask can come due sooner, so `checkDownward` has nothing to tighten before the frame (`:679`). Each socket in a row that missed its frame doubles the next one's wait, up to 120 s (`connectedDeadlineMs`, `:153`; `WS_CONNECTED_DEADLINE_MAX_MS`, `:132`; counted in `connectedLate`, `:655`), and any `connected` frame, a page's first or a re-connect, sets it back to 30 s (`markConnected`, `:452`), as a sign-out does (`disconnect`, `:1056`). A close before the frame, a socket ended for a dead ping leg (#5041) and a hidden page neither count nor set it back. The second wait is twice a selection, so a frame one selection holds lands 30 s inside it; it equals a retried write's two selections, so a frame that write holds can race it, and then the third socket connects with 60 s in hand. The cap is twice a retried write's two selections, so no bound of the server's sits on it. It stays at 120 s because a socket whose frame never comes is ended only at the cap. |
| The redial | The same end and jitter as #5041's (`redialDead`, `:534`). A pod that opens sockets and answers none is dialed by each of its pages after 30 s, 60 s, then every 120 s, each plus the jitter: never faster than an asked ping's redial, and four times slower once at the cap. A socket that closes still redials after 3 s. |
| The remote-control viewer | Its pre-flight waits up to 5 s for a connected socket, then sends its request into the open one anyway; its request bound's ask finds no connected socket and asks nothing, and its ladder waits for the socket (`ws_down`). The store's own deadline ends the socket 30 s after its open (longer after sockets in a row that missed their frame), and the request goes again on the next socket the moment it connects. |

The cells are `ui/src/__tests__/stores/wsDownwardLiveness.spec.ts` (`#5049:`) and, for
the viewer, `ui/src/__tests__/composables/useRemoteControl.downwardRedial.spec.ts`. The
store's line in the console says which deadline ended a socket: ``[WS] no `connected`
frame from the server within 30 s of the socket's open … (#5049) … the next socket waits
60 s`` for this one, with the socket's own wait and the next one's, and
`[WS] no frame from the server within … of a ping … (#5041)` for a ping's.

The server's cells are `crates/tests/src/socket_connect_tests.rs`. Their database sits
behind `MongoStall` (`crates/tests/src/fixtures/mongo_stall.rs`), a forwarder that holds
the commands a cell names (`insert` on `ws_sessions`, `find` on `users`, `find` on
`room_members`) and answers everything else, heartbeats included, as a primary that
answers its monitors and stalls a write. With the first two held, a new socket gets
`connected`, and its first `ping` its `pong`, within 5 s. A healthy socket's row is
written and closed at its end. A socket that ends while its write is held, and its
cleanup's call-session read with it, leaves no open row once both are answered, 3 s
later, and its row reads the socket's end, not the write's return or the cleanup's. The
row's task is held to its order on a paused clock by `crates/core/src/user_analytics.rs`'s
own cells: a write held a day past its socket's end closes nothing until it returns, so
a give-up in `spawn_row` at any bound up to the day fails
(`spawn_row_never_gives_up_on_its_write`, `:579`), and the close stamps the socket's
end, whether the write returned before it or after (`:605`, `:626`). A bound put inside
the insert that `open` hands the task is the server cell's to catch, when it is shorter
than that cell's hold.

#### Before the open (#5052)

#5041 holds a connected socket to an answer for each ping, and #5049 holds a socket that
has opened to its `connected` frame. Neither held a dial whose upgrade is never
answered. Such a socket stays `CONNECTING`, with no `onopen` and no `onclose`, and the
WebSocket API gives the page no timeout of its own. The page showed itself connecting,
with no chat push, no presence and no call signalling, and a remote-control Connect
retried on `ws_down` with no end. The dial now arms a deadline for its open, under the
same switch, the same hidden-page rule and the same count as #5049's:

```mermaid
sequenceDiagram
    participant P as Page (ui/src/stores/ws.ts)
    participant N as The pod's nginx (location /ws)
    participant S as Server (crates/api/src/ws/handler.rs)
    P->>N: dial (new WebSocket), the wait armed (awaitOpen, 30 s)
    N->>S: the upgrade request (nginx waits up to a day for its answer)
    S->>S: session check, tenant read, socket budget, and no answer
    Note over P: 30 s from the dial and no open
    P->>P: openLate: a miss, handlers off, close (redialDead)
    P->>N: after 0 to 2 s, dial again (this wait 60 s)
    N->>S: the upgrade request
    S-->>P: 101 (answered this time)
    P->>P: opened: the dial's wait cleared, the frame's wait armed (60 s)
    S-->>P: connected
    P->>P: markConnected: the count back to 0
```

| | |
|---|---|
| What held a dial | Until the server half (below), nothing on the server's side. The pod's nginx waits a day for the upgrade's answer (`proxy_read_timeout 86400`, `files/nginx-pod.conf:211`), and the handler's steps before the answer had no deadline of their own: the tenant read for a dial that names one was one `count` with none (`is_member`, `crates/services/src/dao/tenant.rs:762`). The browser's own handshake timeout was the only end. Chromium's is 240 s, so a Chromium page whose upgrade was held sat 4 min on each dial, then dialed again 3 s after the failure. Firefox's is 20 s (`network.websocket.timeout.open`, its `modules/libpref/init/all.js`), so a Firefox page fails each held dial itself, before the page's wait, and dials again 3 s after the failure, with no jitter and no count: about 26 dials in ten minutes. That is so before and after #5052; counting such a close as a miss is #5069. |
| The server's bound | Since #5052's server half the tenant read is held to 20 s (`TENANT_READ_WITHIN`, `crates/api/src/ws/handler.rs:833`; `member_within`, `:839`, called at `:182`). The bound is around the whole read: its server selection, its wait for a pool connection a stall of writes holds (#5065), and a read the database takes and never answers. A read that cannot tell within it, given up at the bound or failed (`member_verdict`, `:854`), refuses the dial 503 (`cannot_tell`, `:867`), with one `warn!` that names the org, the person and why. It fails closed: the refusal comes ahead of the socket budget (`admit_person`, `:225`) and the upgrade (`:233`), so it takes no seat and writes no row. Its body is the same for a member and a non-member, so it says nothing of membership. A read that answers decides as before: 101 for a member, 403 for anyone else. Until then a read that failed was a 403, which told a member they were not one. Giving a read up mid-flight is safe: the driver closes a connection dropped mid-operation and opens its slot again (#5065). The browser sees the 503 only as a failed handshake (close code 1006), so the page takes the close's redial at 3 s. |
| Why 20 s | Above a primary election (MongoDB's 10 s `electionTimeoutMillis` and the catch-up), so an election alone refuses no dial. Below the page's first 30 s wait, with about 10 s left for the dial's way in (DNS, TCP, TLS, the proxies) and the answer's way back, so the page hears the refusal and does not cut the dial itself. Below the driver's own 30 s server selection, so a pod with no primary refuses at the bound, not at the selection's failure. |
| The deadline | From the dial (`connect`, `ui/src/stores/ws.ts:384`; `awaitOpen`, `:565`), the wait #5049 gives the frame, by the same count (`connectedDeadlineMs(connectedMisses)`, `:153`): 30 s, then 60 s, then 120 s while sockets in a row miss their open or their frame. |
| Why that length | Before the upgrade's answer, the server's path waits only on the tenant read. Until the server half, with no primary the read waited out the database's 30 s server selection and failed, and the dial was refused (403), not opened. Nothing bounded the read past its selection: it carries no `maxTimeMS`, and the client sets no socket timeout (`crates/db/src/connection.rs`). A read the database took and never answered (a stalled disk, a lock) held the dial for good, and so did a read queued for a connection in a stall of writes alone, which holds the primary's pool until the stall ends ([the analytics row](#before-the-connected-frame-5049); the bound that frees the pool is #5065). Those were the dials this wait ends: none of them would have opened within any wait. The server's bound now refuses them at 20 s, inside this wait, so the wait ends what that bound does not reach: an upgrade held by a pod that answers nothing, or by a box on the way. A primary election holds the read for seconds. TCP and TLS ahead of it take a healthy link seconds. So the first 30 s cuts no handshake that would have opened, short of one whose read is answered after 30 s, and that dial opens on the second, which waits 60 s, or the third. |
| Cleared by | The open (`opened`, `:590`), which arms #5049's wait in its place, so the two never run at once: the dial's wait is armed only on a socket still `CONNECTING`, and #5049's only on an open one. With the socket (`cleanup`, `:1040`): a close, a forced redial, a sign-out. By the page leaving view (`onVisibility`, `:694`). |
| Past it | `openLate` (`:606`) counts a miss and ends the dial through #5041's path (`redialDead`, `:534`): every handler off first, the open's too, then the close, and a dial after 0 to 2 s. The old dial's late open, error or close reaches nothing of the next socket. |
| The count | #5049's `connectedMisses` (`:230`): a dial ended unopened brought no `connected` frame either, so it is one more socket in a row that missed it. The next dial waits twice as long for its open and, once open, twice as long for its frame. Any `connected` frame and a sign-out set it back (`markConnected`, `:452`; `disconnect`, `:1056`). A dial the browser fails (an upgrade refused, its own handshake timeout) takes the close's own redial at 3 s, and neither counts nor sets it back. |
| Switch | #5041's `roomler-ws-downward-liveness` = `'0'` (`WS_DOWNWARD_LIVENESS_KEY`, `:176`), read at the dial: no wait, as before. |
| Hidden page | A page hidden at the dial arms none, going hidden drops it, and back in view a dial still connecting gets its whole wait from then, with the count kept (`onVisibility`, `:694`). |
| No redial storm | The Chromium pages of a pod that answers no dial dial after 30 s, 60 s, then every 120 s, each plus the jitter: 7 dials in ten minutes, never two within one period. The cap, 120 s, is under Chromium's 240 s, so the page and not the browser ends each held dial. A browser whose own handshake timeout is shorter than the page's wait ends each held dial first (Firefox: 20 s, [above](#before-the-open-5052)), and the page dials again after the close's 3 s, as before #5052. Since the server half, a pod whose tenant read cannot answer refuses each dial that names an org at 20 s, inside the page's wait, so every browser's page dials again after the close's 3 s, uncounted: about 26 dials in ten minutes for each page, Chromium's as Firefox's, against 7 from the page's wait alone, until #5069 counts such a close as a miss. In return no upgrade the server holds outlives 20 s, where an upgrade the page had given up on could hold its read for as long as the stall lasted. |
| The remote-control viewer | Its pre-flight waits 5 s for a connected socket (`RC_PREFLIGHT_WS_WAIT_MS`, `ui/src/composables/useRemoteControl.ts:356`, `:9816-9817`), then sends into the dial, which drops the request. Its ladder finds no connected socket and waits for one (`ws_down`, `:9445`), until the status watcher fires the retry (`:9581-9582`). The store ends the dial 30 s after it went out, and the request rides the next socket the moment it connects. |
| What it leaves | The page cannot tell the server's 503 from any other failed handshake, so a refusal of the bound is not counted as a miss and a held read costs each page a dial every 23 s, until #5069. Past the read, the path to the 101 (the budget, the upgrade) waits on no database call. |

The cells are `ui/src/__tests__/stores/wsDownwardLiveness.spec.ts` (`#5052:`) and, for
the viewer, `ui/src/__tests__/composables/useRemoteControl.downwardRedial.spec.ts`
(`#5052 —`). The store's line in the console is ``[WS] the dial was not answered within
30 s: the socket never opened (#5052) … the next socket waits 60 s``.

The server half's cells are in `crates/tests/src/socket_connect_tests.rs` (`#5052 —`).
With the member read held (`aggregate` on `tenant_members`, behind `MongoStall`), a dial
that names the person's org and one that names an org they are not in are both refused
503, with the same body, at the bound and within 5 s of it, and no seat or row is taken.
Released, the next dial opens. While the read answers, a member's dial opens and a
non-member's is refused 403. The server's line is ``ws upgrade refused 503: the member
read had no answer within 20s``. The handler's own cell holds the verdict: a failed
read and one past the bound are each a refusal, never an admit, and the refusal is one
503 body (`a_member_read_that_cannot_tell_never_admits`, `crates/api/src/ws/handler.rs`).

#### A sign-out lets go of the socket (#5061)

Every other close the page makes on purpose takes the socket's handlers off first, because a
browser fires the close event later, as a task of its own, to whatever handlers the
socket still has by then. Until #5061 the sign-out did not, and the signed-out page
kept dialing:

```mermaid
sequenceDiagram
    participant P as Page (ui/src/stores/ws.ts)
    participant B as Browser (the closed socket)
    participant S as Server (crates/api/src/ws/handler.rs)
    P->>B: disconnect: every handler off, then close()
    B-->>B: the close event, later (1005 or 1000, or an error and 1006 for a dial)
    Note over P,B: it reaches no handler, and no dial follows
    alt before the fix: the handlers left on
        B-->>P: onclose: a dial 3 s on
        loop every 3 s, on the login page
            P->>S: a dial with no session cookie
            S-->>P: 401 no session, and the dial fails
            P->>P: onclose: a dial 3 s on
        end
    end
```

| | |
|---|---|
| The gap | `disconnect()` (`ui/src/stores/ws.ts:1056`) closed the socket with its handlers on. The close event reached the store's own `onclose` (`:430`), which dials again 3 s later after any close (`:440`). The session cookie was gone, so the server refused that dial (401, `crates/api/src/ws/handler.rs:60-61`), the refusal's close armed the next one, and a signed-out page dialed every ~3 s until a sign-in or a reload: 20 dials in a minute. Nothing else ended it: the Logout button calls `disconnect()` once (`ui/src/composables/useAuth.ts:20-22`), and the login page is a route of the same page, so the store lives on. |
| A sign-in right after it | The old socket's late events reached the sign-in's socket. A dial's error closes the store's socket (`onerror`, `ws.ts:443`), which was by then the sign-in's dial, and a close's `cleanup` (`:1040`) cleared the sign-in dial's wait for its open (#5052). |
| The rule | `disconnect()` takes all four handlers off (`onopen`, `onmessage`, `onclose`, `onerror`) and then closes the socket, in a `try` (`:1069-1081`), as the page's other closes do: a forced redial (`forceRedial`, `:345`, which takes the open's handler off too since #5061), a dead downward leg, a missed frame or a missed open (`redialDead`, `:534`), and an ended seat (`seatEnded`, `:726`, which leaves only the open's, on a socket already open). Nothing the closed socket does after reaches the page. |
| What still dials | A close of the store's socket that the page did not make: the server's, the network's, the browser's own handshake timeout. Each takes the close's 3 s redial, as before, if it is the socket the store still holds (`ui/src/stores/ws.ts:432`): the late close of one that another dial has replaced schedules nothing (#5070). |
| The other ends of a session (#5070) | A session the server refused (`endSessionLocally`, `ui/src/api/client.ts:41-44`) and a sign-out in another tab left the socket open, and once it dropped, the login page dialed every 3 s. Every end now comes to one place (`onSessionEnded`, `ui/src/api/session.ts:58`): `clearSignedIn` here, and in the other tabs the browser's `storage` event for the signed-in hint (`:71`). The store answers it with `disconnect()` (`ui/src/stores/ws.ts:1092`). A tab that was signed out from another one goes to the login page, if its page needs a session (`ui/src/stores/auth.ts:216`). A hint that is back when the event arrives is another sign-in's, and ends nothing. |
| A call in that page (#5070) | It belongs to the session that joined it, so every end of the session leaves it: the conference store answers `onSessionEnded` with `leaveRoom()` (`ui/src/stores/conference.ts:873`), which stops the camera, the microphone and a screen share and lets go of `ws:reconnected`, so a later sign-in enters no call. A join still in flight stops at its next wait, in the store (`leftGuard`) and in the call page's own steps (`doJoin`), and a camera prompt or a screen picker answered after the end has its tracks stopped. A join that waits for the page to load, or for a switch to leave the other call, does not start. An audio file played into the call stops too (`useAudioPlayback`), on the call page and in the mini view. |

The cells are `ui/src/__tests__/stores/wsSignOut.spec.ts` (`#5061:`, `#5070:`), the Logout
button's path among them, and the sign-out cells of `wsDownwardLiveness.spec.ts`. Both
fakes fire the close event the way a browser does, 50 ms after `close()`. Before #5061
every fake fired nothing on `close()`, so no cell saw the store's own handlers hear a
close the page had made.

### The control socket at a network change (FR-22 Part 5)

When the network monitor reports a MAJOR change (the default route moved or addresses
vanished, as when a VPN comes up or goes away), the loop does not wait for its keepalive to
learn whether the control socket survived it. It pings at once and reads the answer at two
ticks of 10 s (`WS_NETCHANGE_PROBE_DEADLINE`, `agents/roomlerd/src/signaling.rs:530`;
the arm, `:3233`). A frame since the ping keeps the socket. A first silent tick
pings again, and a second ends the connection as `netchange_probe`, about 20 s after the
change. The two windows are deliberate: behind a throttling VPN a healthy socket answers in
6 to 15 s, and the first cut, one window of 5 s, cycled working sockets all over such a
host.

Part 5 shortens the dead case without shortening those windows. At the same moment the
device dials a **replacement** socket beside the old one, up to the upgrade's answer and
with no hello, and the two race: the old socket's first frame, against a wait of at least
2 s and at least twice the replacement's dial. The dial took about three round trips of
the path as it is now and a pong takes one, so twice the dial gives the old socket about
six, at whatever speed the path has. The dial's time also holds the server's check of the
token before it answers the upgrade, one database read, so a loaded server moves the look
later and never earlier.

**P5a runs that race and acts on none of it.** The replacement is closed unused as soon as
its upgrade answers, with the reason `handover-probe-unused`
([what the server makes of it](#how-an-agent-socket-ended-3517)), the old socket is judged
exactly as before, and one log line says what the race saw and what the rule would have
done. The hand-over itself is P5b. It is built, and acts only where a device's own key
says `act`. A fleet's records are to be read against the bar in
[the spec](fr/FR-22-time-to-first-frame.md) before any device's key says so.

```mermaid
sequenceDiagram
    participant M as network monitor
    participant L as control loop
    participant R as race, a task of its own
    participant S as server
    M->>L: MAJOR change
    L->>S: ping on the old socket
    L->>R: probe, where the device's key and the server's word both say shadow
    R->>S: the replacement, an upgrade and no hello
    S-->>R: 101, after T
    R->>S: close, reason handover-probe-unused
    alt the old socket answers
        S-->>L: pong
        L->>R: its first frame and its first pong, each with its time
    else it stays silent
        Note over L: ticks at 10 s and 20 s, today's rule
        L->>R: the connection ended, as netchange_probe
    end
    Note over R: one record, written like any log line
```

**P5b acts on it, at `act`.** Where both sides say `act`, the connection keeps its
sessions through its loss and the loop's hand-overs are not held, the dial keeps the
replacement. At the rule's moment, if the old socket has still said nothing, the race
offers it to the loop. The loop looks at its socket once more, and then either sends the
replacement away or starts its next connection on it: no close on the old socket, the old
connection ends by the exit `handover`, and the server replaces it at the replacement's
hello. The steps, the cases that hand nothing over, the hold and what a hand-over costs
are in
[remote-control.md §12.1.8](remote-control.md#1218-the-control-sockets-hand-over-after-a-network-change-fr-22-part-5).

The loop never waits on the race, but for its offer while a race may hand over. It tells
it what it sees and goes on: the probe, each first frame, the connection's end, and at
`act` its take of the offer or its no.

| Step | Code |
|---|---|
| The hello says `ws-handover`, unless the device's key says `off` | `Handover::began` (`agents/roomlerd/src/handover.rs:907`), read once per connection (`agents/roomlerd/src/signaling.rs:2524`) |
| The server's word arrives, silence is `off`, and a word the hello did not ask for is not stored | the `rc:agent.handover` arm (`agents/roomlerd/src/signaling.rs:6666`), `Handover::server_said` (`agents/roomlerd/src/handover.rs:917`) |
| The probe starts a race where both say `shadow` or more | the MAJOR arm (`agents/roomlerd/src/signaling.rs:3278`), `Handover::probe` (`agents/roomlerd/src/handover.rs:1078`) |
| The old socket's first frame, and its first pong that answers the probe's own ping | `Handover::frame` (`agents/roomlerd/src/handover.rs:952`), at the loop's four receive arms |
| The connection's end, stamped when its exit is named | `SessionTable::end_connection` (`agents/roomlerd/src/session_table.rs:1651`), taken by `run` (`agents/roomlerd/src/signaling.rs:1747`) |
| The replacement's dial and its goodbye | `dial_replacement` (`agents/roomlerd/src/handover.rs:595`), `close_unused` (`:627`) |
| The race on the clock, and the verdict | `race` (`agents/roomlerd/src/handover.rs:440`), `Facts::record` (`:270`) |
| At `act`: the offer, the loop's last look at its socket, and its take or its no | the offer arm (`agents/roomlerd/src/signaling.rs:3295`), `Handover::took` (`agents/roomlerd/src/handover.rs:1032`), `Handover::declined` (`:1059`) |
| After a take: the old socket read for what it says, and acted on by nothing | `look_after` (`agents/roomlerd/src/handover.rs:697`) |
| A wrong hand-over counted, and the hold | `Handover::finished` (`agents/roomlerd/src/handover.rs:1244`), `State::wrong_at` (`:815`) |

The replacement goes through the loop's own dial path
([how the daemon dials](#how-the-daemon-and-the-cli-dial-3656)), with the token as it is
at that moment. It marks no token refused or accepted: a refusal there is a fact for the
record, and only the loop's own dial decides what the other loops do with the token.

It also carries the token only the way this endpoint's dials carry it at that moment
(`dial_as_noted`, `agents/roomlerd/src/ws_connect.rs:283`). Where a path
drops the `Authorization` header, the loop's own dial tries once more with the token in the
URL and notes the endpoint for 6 h. A replacement nothing depends on does neither: it is
refused, and no token went into a URL for a socket that was thrown away. A failed
replacement does ask the address cache to look again, as every failed dial does, and the
remembered address stays until a lookup finds another.

**The rule.** `T` is how long the replacement's dial took. The rule looks once, at the
later of 2 s and twice `T` after the probe (`Rule::decides_at`,
`agents/roomlerd/src/handover.rs:161`; the numbers, `Rule::FIRST`, `:146`).

| The record says | When |
|---|---|
| `handover=true` | the replacement was ready, the look fell inside the first 10 s, the old socket had sent no frame up to the look, and its connection had not ended |
| `wrong=true` | a hand-over the old socket answered within 15 s of the look: it was alive after all. After a hand-over that was done, the server's goodbye to the replaced connection is no answer (`bye_ms`, below) |
| `handover=false` | the old socket spoke first, or the dial failed or ran out its 10 s, or twice the dial is past 10 s. There today's two windows decide, as now |

**The record.** One INFO line per race, target `roomlerd::handover`, with the message
`control socket hand-over, shadow: what the race at this network change saw (FR-22 P5a)`
(`RECORD_MSG`, `agents/roomlerd/src/handover.rs:70`). A race that handed over writes the
same message, with `acted=true`, so one query reads a fleet of mixed versions. It reaches
`agent_logs` like any other line, under `lines.msg` and `lines.fields`, and is kept there
for 7 days. A device whose log upload is off keeps its records in its own log file only.
Every time is a number of milliseconds since the probe, `keeps`, `handover`, `wrong` and
`acted` are booleans, and a field that does not apply is left off the line.

| Field | What it says |
|---|---|
| `org` | the loop: `primary`, or the org's label |
| `does` | what both sides allowed: `shadow` or `act` |
| `keeps` | whether this connection keeps its sessions through its loss: its server's resume window is open at the probe (FR-138, `SessionTable::window_open`, `agents/roomlerd/src/session_table.rs:1391`). P5b hands over only where it does |
| `dial` · `dial_ms` | `ready`, `failed` or `timeout`, and `T` |
| `err` · `http` · `io` | a failed dial's kind (`http`, `io`, `tls`, `protocol`, `url`, `other`), the status of an answer that was no upgrade, the kind of an I/O error |
| `old` | what the old socket did first: `answered`, `ended` or `silent` |
| `answer_ms` · `pong_ms` | its first frame since the probe, of any kind, which is what today's rule reads as life, and its first pong that answers the probe's own ping or a later one |
| `exit` · `end_ms` | the exit that ended the old connection (`netchange_probe` when today's rule did, `handover` when the replacement took over), and when |
| `handover` · `at_ms` · `wrong` | the verdict, and when the rule looked |
| `acted` | the replacement took over (P5b). Then `old`, `answer_ms` and `pong_ms` are what the old socket said after it, and `exit` is `handover` (`Record`, `agents/roomlerd/src/handover.rs:355`) |
| `why` | only at `act`, where the rule decided for a hand-over and none was done: `held` (the loop's hand-overs are held), `no_window` (the connection keeps no session through its loss), `answered` (the old socket spoke between the rule's look and the loop's), `token` (the device's token changed after the dial), `ended` (the connection ended first) or `untaken` (the loop never came for the replacement) (`agents/roomlerd/src/handover.rs:362`) |
| `bye_ms` | after a hand-over that was done: when the server's goodbye to the replaced connection reached the old socket. It is told apart from an answer and not counted as one: the path still delivers to this device, which says nothing about the way up (`agents/roomlerd/src/handover.rs:367`) |

⚠️ **A record never holds a dial's error text or its URL.** A dial refused in the query
form carries the device's credential in its URL, so the line says one word for the error
and no more.

⚠️ **What a record cannot see.**

- In shadow the old socket still ends by today's rule, about 20 s after the change. An
  answer after a hand-over can be seen only until then: the whole 15 s for a look at up to
  5 s, and less for a later one. `end_ms` says where the watch stopped. After a hand-over
  that was done, the old socket is read until 15 s past the look unless it ends first,
  and a pong ends that read early.
- A first frame can have been on its way before the network moved. `pong_ms` is there
  for that reason: a frame with no pong after it within 5 s reads `answer_ms` alone.
  So can the pong of a keepalive sent before the change. The loop stamps every ping and a
  pong echoes its stamp, so the race's pong is the one that echoes the probe's own stamp
  or a later one, and an earlier one counts as a frame.
- One race at a time for a loop, and none within 60 s of the last one's start. A probe
  already in flight covers a second change, as it does for today's rule.
- A daemon that stops in the seconds a race takes closes the replacement without its
  reason, and the server writes its usual warning for a socket that ended before its hello.
- A replacement whose path went away before its close frame was read tells the server
  nothing. The server ends a control socket that has said no hello for 120 s, and writes
  that warning with `cause=no_hello`
  ([before the hello](#how-an-agent-socket-ended-3517)).
- A path that drops the `Authorization` header refuses the replacement, which reads
  `dial=failed err=http http=401`, where the loop's own dial would have got through with
  the token in the URL. Such a path counts as one with no replacement ready.

**The two switches.** A race runs only where both say `shadow` or more, and hands over
only where both say `act` ([what a device is told](#how-an-agent-socket-ended-3517)).

| Whose | Switch | Values | Takes effect |
|---|---|---|---|
| the device's | `control_ws_handover` in its config (`roomler config set control_ws_handover off`; `crates/agent-core/src/config_surface.rs:758`). The device's own: the server can never write it (`agents/roomlerd/src/remote_config.rs:229`) | `shadow` (unset, the default) · `act` · `off` | `off`, and `act` after `shadow`: at the next network change, with no restart (`RemoteConfigServices::control_ws_handover`, `agents/roomlerd/src/remote_config.rs:572`). Anything after `off`: at the device's next connection, when its hello says the verb |
| the server's | `rc.control_ws_handover` (`ROOMLER__RC__CONTROL_WS_HANDOVER`) | `shadow` (the default) · `off` · `act` | at each device's next connection, after a server restart |

A device told `act` by its server does `act` only where its own key says `act` too, and
unset, the key reads `shadow`. A build before P5b goes no higher than `shadow`, whatever
it is told. Since P5b the most a device's key does is `act` (`DEVICE_CEILING`,
`agents/roomlerd/src/handover.rs:80`). A GUI worker's loop on the stand-in control plane
says no verb and runs no race. The hello's word is the connection's for its whole life. A
level the server names to a connection whose hello did not say the verb is not stored, so
a key set to `shadow` or `act` on a connection that began with it at `off` races from the
next connection on.

**The hold.** Only a hand-over that was done is counted. Three wrong ones of one loop
inside 600 s hold that loop's hand-overs for 3600 s, and the hold starts with one WARN
line, target `roomlerd::handover`, with `org`, `limit`, `within_s` and `hold_s`
(`Handover::finished`, `agents/roomlerd/src/handover.rs:1244`; `HOLD_MSG`, `:75`):

```
control socket hand-over, held: old sockets answered after this loop's hand-overs, so it hands over no more for a while and today's rule decides (FR-22 P5b)
```

A held loop races as at `shadow`, and a record whose rule decided for a hand-over says
`why=held`. The hold is in memory only: a daemon that restarts starts with no hold and no
count.

**Reading the records.** `scripts/handover-shadow-read.cjs` reads the fleet's records out of
`agent_logs` and judges them against P5a's bar
([production-mongo-reads.md §9](production-mongo-reads.md#9-fr-22s-hand-over-records-read-against-the-bar)).
It also counts the hand-overs that were done, the `why` of those that were not, and the
holds' lines. It finds a record by the start of its message and a hold by the start of
its own, and reads a record by the names above, so one test in `handover.rs` holds the two
together (`the_reader_reads_the_record_the_daemon_writes`): the script's phrase, its field
names in a line's order, the hold's phrase, and the three times it reads a record by.

**Tests.** The rule, the race on a paused clock and the loop's handle are unit tests in
`handover.rs`, with one on a loopback socket that reads the close frame a server gets
(`an_unused_replacement_says_so_as_it_closes`) and one on a front that drops the header
(`a_replacement_never_moves_the_token_into_a_url`). Since P5b they also hold the take, the
look after it, the hold and every refusal. Through the real server, with the real daemon
in the same process (`crates/tests/src/agent_handover_tests.rs`): the daemon says the verb
and reads `shadow`, does `shadow` when its server says `act` and its own key says nothing,
and says no verb with its key at `off`. The integration tests build the daemon without the
network monitor, so a network change reaches it through
`signaling::simulate::major_netchange` (`agents/roomlerd/src/signaling.rs:625`), which a
build with the monitor never listens to. Through a relay that cuts the way up under the
control socket while the server's frames still arrive, the daemon hands over at `act`
(`a_control_socket_whose_way_up_is_gone_hands_over`) and hands nothing over at `shadow`
(`at_shadow_the_same_path_hands_nothing_over`). What real paths do, on the hosts that
matter, is still proven on the fleet.

#### The path wake (FR-22 Part 6)

A control socket's dial that ends with no HTTP answer (no route to the server, a reset, a
TLS failure, or nothing within the dial's 30 s) waits out the next step of the loop's
ladder before it dials again: 1, 2, 4, 8, 16, 32 and then 60 s. A path that comes back
early in a long step keeps the device away for the rest of it, while other sockets of the
same daemon already reach the same server: the central relay's `/derp` socket waits at
most 10 s between two dials (`DERP_BACKOFF_MAX`, `agents/roomlerd/src/derp.rs:50`), and
another org's control socket on the same server keeps a ladder of its own.

Part 6 lets them tell the loop. Every WebSocket of the daemon dials through
`ws_connect::connect`, which counts each upgrade it completes under its server's
`host:port`, the key the address cache uses, so a server's `/ws` and `/derp` share one
count. A loop that waits after a dial with no HTTP answer hears the count move, and its
next dial comes sooner: 0.5 to 1 s after the upgrade, never sooner than 10 s after the
failed attempt began, and only where that is before the ladder's own dial.

```mermaid
sequenceDiagram
    participant L as control loop
    participant R as the relay's socket, /derp
    participant C as ws_connect, the one dial path
    participant S as the server's front
    L->>S: dial /ws
    S--xL: no HTTP answer
    Note over L: the ladder's wait, 16 s here
    R->>C: dial /derp, same host and port
    C->>S: upgrade
    S-->>C: 101
    C-->>L: one more upgrade to this host and port
    Note over L: the wait now ends 0.5 to 1 s later, and no sooner than 10 s after the failed attempt began
    L->>S: dial /ws
```

| The wait after | What an upgrade to the same `host:port` does |
|---|---|
| a dial with no HTTP answer, on the ladder | brings the next dial forward, once, and writes one INFO line |
| the same, where the ladder's own dial comes sooner | nothing, and no line |
| an answer that refused the upgrade, of any status (FR-28's 502 among them; a 401 has a wait of its own) | nothing: the front answered, so the path to it works |
| a socket that upgraded and then dropped (#2221) | nothing: the dial got through, and the ladder climbs as before |
| FR-28's flat wait | nothing: it is 0.5 to 1 s already |

**What it never does.**

- It never dials by itself. The wait's own timer still ends the wait, so the ladder
  doubles as before, the sessions the last connection kept are served until then, and the
  next attempt starts as any other does.
- It never brings a dial forward twice in one wait, and never makes one later. The spread
  is drawn once per wait, so a later upgrade cannot move the dial again
  (`path_wake_after`).
- It never counts an upgrade from before the failed attempt began: the loop reads the
  count as seen when each attempt starts.
- Beside sockets that keep opening and dropping, the loop dials through the wake at most
  once every 10 s (`PATH_WAKE_SPACING`). The limit is the loop's own. The relay redials
  1 s only after a session that lived 10 s, and after a shorter one it waits its ladder's
  next step, up to 10 s (#4802, `agents/roomlerd/src/derp.rs:666`, `:637`).
- A MAJOR network change still ends the wait at once, as before.

**What it can add.** A dial that ran out its 30 s is one with no HTTP answer, whether it
never connected or a front took the request and held it, and by then the 10 s have
passed. Beside another socket of the daemon that keeps reconnecting, such a loop can dial
as often as every 31 s, where the ladder alone gives 30 s plus its step of up to 60 s. A
socket that stays up counts once, so this takes a second socket that keeps dropping.

| Step | Code |
|---|---|
| Each upgrade the dial completes counts once for its `host:port`, on every path of the dial. A refusal, an I/O failure and a timeout count nothing | `connect` (`agents/roomlerd/src/ws_connect.rs:477`), `upgraded` (`:575`) |
| A loop listens to its server's count where the switch is on | `upgrades_to` (`agents/roomlerd/src/ws_connect.rs:565`), at the top of `run` (`agents/roomlerd/src/signaling.rs:1567`) |
| The count is read as seen when an attempt starts | `agents/roomlerd/src/signaling.rs:1707` |
| A dial that ends with no HTTP answer is marked, by the last answer where #3656's one redial in the query form followed a refusal, and its log text stays today's | `got_no_http_answer` (`agents/roomlerd/src/signaling.rs:755`), `dial_failed` (`:766`), `NoHttpAnswer` (`:728`), at the dial (`:2443`) and its timeout (`:2446`) |
| The wait's arm, and the moment it moves the dial to | the arm (`agents/roomlerd/src/signaling.rs:2116`), `path_wake_after` (`:711`), `PATH_WAKE_SPACING` (`:703`) |

**The line.** One INFO line per wait it shortens, with `saved_ms`, how much sooner the
dial comes than the ladder's own:

```
signaling: a socket of this daemon reached the server, so the reconnect wait is cut short (FR-22 P6)
```

**The switch.** `ws_path_wake` in the device's config, on unless set off
(`roomler config set ws_path_wake off`, or `ROOMLERD_WS_PATH_WAKE=0`;
`crates/agent-core/src/config_surface.rs:734`). Each loop reads it once, when it starts
(`path_wake_from_config`, `agents/roomlerd/src/ws_connect.rs:535`), so a change takes
effect at the next restart. It is the device's own, as `ws_flat_redial` is: the server's
remote config has no such field.

**Tests.** In `signaling.rs`, the rule (`a_path_wake_brings_a_dial_forward_and_never_back`),
the mark (`only_a_dial_with_no_http_answer_is_marked`,
`a_marked_dial_error_reads_as_it_always_did`) and the arm's ear
(`the_path_wake_hears_an_upgrade_and_turns_off_without_its_sender`). In `ws_connect.rs`,
the count (`an_upgrade_tells_the_loops_of_its_host_and_port`,
`a_refusal_or_a_failed_dial_tells_no_loop`). Through the real control loop, against a
front that closes each `/ws` dial before it answers
(`an_upgrade_beside_an_unanswered_dial_brings_the_next_dial_forward`,
`crates/tests/src/agent_redial_tests.rs`): a `/derp` upgrade 10 s into the 16 s step
brings the next dial to under 15 s after the one before it. With the switch off, after a
502, or after a socket that upgraded and then dropped, the 16 s stand.

### How an agent socket ended (#3517)

Every end of a registered agent socket leaves one line on the pod that held it, at the
end of its teardown (`crates/modules/fleet/src/socket.rs:1495-1507`), and its `cause`
says how the socket ended:

```
INFO roomler_ai_mod_fleet::socket: remote-control agent WS disconnected agent_id=… cause=error kind=eof error="…"
```

Each exit of the read loop (`socket.rs:1166`) breaks with a `SocketEnd`
(`crates/modules/fleet/src/socket_end.rs:34`), so an exit added later does not compile
until it names its cause. A registration that its read of the row refuses ends with one
too, `Refused`, and runs the same teardown with no read loop (#4685, `socket.rs:355-384`;
**At the registration**, below). `cause` is always on the line. Every other field appears only
with the cause it belongs to, so the line never carries a field that means nothing for
its end. Before #3517 the line carried the agent id alone, and a close frame or a reset
showed on no line at all.

```mermaid
flowchart LR
    RL["read loop<br/>(biased select!)"]
    RL -->|"the Hub's cancel"| C["cancelled · by"]
    RL -->|"no frame past the deadline"| L["liveness_deadline · elapsed_s"]
    RL -->|"what the device said was lost (#35;5600)"| V["said_in_vain"]
    RL -->|"rc:agent.sleeping"| S["sleep"]
    RL -->|"a close frame"| CL["close · code · reason<br/>or close_no_frame"]
    RL -->|"a failed read"| E["error · kind · error"]
    RL -->|"the stream ended"| SE["stream_end"]
    RL -->|"the writer's end (#4675)"| W["send_deadline<br/>or write_error"]
    RG["the registration's read of the row<br/>(#35;4685, before the read loop)"] -->|"removed, quarantined or gone"| R["refused"]
    C & L & V & S & CL & E & SE & W & R --> T["teardown:<br/>unregister, end the writer, Offline"]
    T --> D["remote-control agent WS disconnected<br/>cause=…"]
```

| `cause` | its fields | what ended the socket |
|---|---|---|
| `close` | `code`, `reason` (quoted) | the device sent a close frame with a status code |
| `close_no_frame` | — | a close frame with no status code: the daemon's own clean stop, on a service stop, a restart or an update (`agents/roomlerd/src/signaling.rs:2912`), and since #4774 its end on the server's `rc:goodbye`, once its peers have ended (`end_on_goodbye`, `:10365`). So a told device whose row was removed or quarantined ends its socket this way before the 5 s of `removed` or `quarantined` (below) pass; before #4774 that line read `cause=error kind=eof`. A replaced connection's line still reads `by=replaced`: the Hub cancels its loop at once, before the daemon's close can arrive. Since #4780 a key rotation's end reads this way too, after the device's report and the end of its peers (`end_on_key_rotation`, `:10383`); before #4780 that line read `cause=error kind=eof`. Every such close goes through `close_control_socket` (`:10418`): after the frame the daemon reads on, and drops what it reads, until the pod answers, which it does by ending the socket once this line is written; for 2 s at most (`CLOSE_ANSWER_WITHIN`, `:10397`), within `WS_SEND_TIMEOUT` with the send. A socket dropped with input it has not read is reset on Linux and on Windows, and the reset discards a close that still waits in the device's kernel behind bytes the far end has not acknowledged; read to the answer, the drop leaves nothing unread and ends the socket after the close. The rotation's side: [overlay-key-rotation.md](overlay-key-rotation.md#how-a-rotations-end-reads-on-the-pod-4780) |
| `error` | `kind`, `error` (quoted) | the read failed; `kind` below |
| `liveness_deadline` | `elapsed_s` | no frame for longer than `rc.ws_rx_deadline_secs` (90 s by default): a half-open socket, reaped (`socket.rs:1205`). The check runs on a tick, so `elapsed_s` reads past the deadline |
| `send_deadline` | — | a write to the device did not complete within its send deadline, 30 s plus the write's size at 32 KiB/s ([above](#connection-hygiene), #4675): a lost link. The loop sees the writer's end in the arm right after the cancel's (`socket.rs:1185`), and the device dials again |
| `write_error` | — | a write to the device failed: a lost link (#4675) |
| `queue_full` · `writer_ended` · `queue_closed` · `writer_panicked` | — | the writer's other ends (`WriteEnd`, `crates/core/src/ws/writer.rs:237`), none expected here: the agent socket's queue drops a message that does not fit, the server ends the writer only in the teardown, and the loop holds a handle to the queue while it runs. `writer_panicked` is a panic in the writer's task |
| `cancelled` | `by` | the Hub cancelled the loop; `by` below |
| `said_in_vain` | — | the database was away as the device said something of itself that it says once, and its next connection says it anew (#5600, [above](#connection-hygiene)). The info line before this one names what was lost |
| `sleep` | — | the device said it is going to sleep (FR-55 P4). Its daemon sends a close frame next, which the loop never reads |
| `stream_end` | — | the stream ended with neither a frame nor an error. tokio-tungstenite ends it that way only after a close or an error, and the loop leaves on both first, so this is not expected |
| `refused` | — | the registration's read of the device's row, on the primary right after the Hub admitted the connection, found the row removed, quarantined or gone (#4685). The device was sent `rc:goodbye AgentDeleted` and the close frame 4003 `agent_deleted`, and the read loop never ran (**At the registration**, below) |
| `budget` | — | the socket budget ended the socket before its hello (FR-162 P1): its device held more sockets that had said no hello than its number, and this was the oldest of them. Nothing was registered for it, so the disconnect line never says this. Only the line before a hello does, at debug (**Before the hello**, below) |

`by`, for `cause=cancelled`. Each trigger records itself just before its notify
(`AgentCancel`, `crates/modules/fleet/src/hub.rs:229`), and each notifies with
`notify_one`, which a loop busy with a message still sees on its next turn (#4742).
The cancel arm's own line, `agent connection cancelled by Hub; exiting read-loop`, carries the same `by`.

| `by` | the trigger |
|---|---|
| `replaced` | a newer connection for the same agent registered (`Hub::register_agent_resuming`, `hub.rs:1200`): a reconnect that beat the old socket's teardown, a hand-over, or two daemons on one identity. A hand-over (FR-22 P5b) is the device's hello on the replacement it dialled at a network change: it says no close on the old socket, so that socket's line reads `cause=cancelled by=replaced`, and the device's own record names its exit `handover` ([above](#the-control-socket-at-a-network-change-fr-22-part-5)) |
| `idle_nudge` | the idle nudge cycled an idle agent, so its reconnect re-hashes through the LB (`Hub::nudge_agent_if_idle`, `hub.rs:1490`) |
| `renumber` | an overlay renumber (`Hub::cycle_agent_ws`, `hub.rs:1518`) |
| `shutdown` | this pod's graceful shutdown (`Hub::cancel_all_agents`, `hub.rs:1533`) |
| `rotated` | the device's token rotated (FR-155), and this connection was admitted below the new generation (`Hub::end_below_generation`, `crates/modules/fleet/src/hub/rotation.rs:244`): on the pod the rotation reached, on another through the control channel's `end_below_generation` (`ctrl.rs:284`), or, while the rotation is on, in any pod's own check of its entries against their rows' generations, once a period of `rc.presence_sweep_secs` (FR-155 P1c: `generation_check::run`, `crates/modules/fleet/src/generation_check.rs:105`, with `rc.row_liveness_check` off, and the round's `after_read`, `:277`, with it on, #4704). Nothing is sent to the device first |
| `removed` | the device was removed, and 5 s (`REMOVED_CLOSE_WITHIN`, `hub.rs:442`) have passed since the kick took this connection out of the hub (`Hub::kick_removed_agent`, `hub.rs:1394`, #4670): on the pod the removal ran on, or on the one that holds the socket, through the control channel's `kick` (`ctrl.rs:75`). The device was told `rc:goodbye AgentDeleted` at the kick when its removal tells it ([`device-credentials.md`](device-credentials.md#a-connected-device-is-told-at-once-and-its-socket-ends-within-5-s-2267-4670)). A pod's round ends a connection the same way, told unless `rc.removal_goodbye` is off, once it reads the device's row removed, or once two of its reads in a row miss the row (`Hub::end_for_its_row`, `crates/modules/fleet/src/hub/row_check.rs:81`, #4704, [above](#connection-hygiene)) |
| `quarantined` | a pod's round read the device's row quarantined, and 5 s (`REMOVED_CLOSE_WITHIN`) have passed since it took this connection out of the hub (`Hub::end_for_its_row`, `crates/modules/fleet/src/hub/row_check.rs:81`, #4704). The device was told the upgrade's `rc:goodbye AgentDeleted`, and the teardown closes the socket with the upgrade's close frame 4003 `agent_deleted` (`close_queue`, `crates/modules/fleet/src/socket.rs:2374`) |
| `unknown` | a cancel with no trigger recorded. Nothing fires one today |

`kind`, for `cause=error` (`error_kind`, `socket_end.rs:237`):

| `kind` | what the transport under the socket said |
|---|---|
| `eof` | the TCP leg ended with no close frame |
| `reset` | the TCP leg was reset |
| `aborted` · `timeout` · `broken_pipe` · `io` | the other I/O errors; `io` is any not named |
| `protocol` | a frame RFC 6455 forbids, invalid UTF-8 in a text frame among them |
| `capacity` | a frame over `MAX_WS_MESSAGE_BYTES` |
| `other` | an error that is not tungstenite's |

⚠️ **The pod sees the hop in front of it, not the device.** The binary's peer is the
pod's nginx ([deployment.md § Topology](deployment.md#topology)), so a device whose
process died or whose network dropped mid-stream usually reads `kind=eof` once the
proxies close their legs, whatever the device's own TCP stack sent. `eof` means *no
close frame*, not *a clean FIN at the device*.

⚠️ **`kind=other` on every error means the tungstenite pin drifted.** `error_kind`
downcasts axum's error to the tungstenite that `crates/modules/fleet/Cargo.toml`
pins. If axum moves to another one, every error reads `other`, and the loopback test
`socket::tests::a_dropped_tcp_leg_reads_eof` fails first.

**Before the hello.** A socket that ends before its `rc:agent.hello` registered nothing,
so it gets no disconnect line. The hello wait (`read_hello`, `socket.rs:2301`,
over `read_next_rc`, `:1888`) says how it ended on its own warn line,
`agent opened WS without rc:agent.hello — closing`, with the same `cause`, `code`,
`reason`, `kind` and `error`. Before #3517 that line read `other=None` for every end.

A control socket has 120 s to say its hello (`HELLO_WAIT`, `socket.rs:2297`,
FR-22 P5a). One that says none and does not end either is closed then, with
`cause=no_hello elapsed_s=120` on that warning. The time is the whole wait's: frames that
are no hello do not start it again. A device says its hello right after the upgrade.
Before it, it closes only the sessions whose deadline has passed, 5 s each at the most,
and its own watchdog calls a setup of 90 s a stall, so the wait ends no socket a working
device is still setting up. What it ends is a socket nothing will speak on, such as a
hand-over probe whose path went away before its close frame was read.

One end before the hello is expected, and writes no warning (FR-22 P5a). At a network
change a device opens a replacement control socket beside the one it has, up to the
upgrade's answer, and says no hello on it. When it does not take the replacement over, as
at `shadow` it never does, it closes it with the reason `handover-probe-unused`
(`UNUSED_HANDOVER_PROBE`, `crates/remote_control/src/ws_close.rs:18`). That end is one
debug line, `agent WS closed before its hello: an unused hand-over probe`, with `cause`,
`code` and `reason`, under the same target as the warning
(`SocketEnd::log_before_hello`, `crates/modules/fleet/src/socket_end.rs:195`). The reason
is compared whole, so a text that only starts like it is still the warning. Only a daemon
with the shadow race sends that reason
([the control socket at a network change](#the-control-socket-at-a-network-change-fr-22-part-5)).
An older one never closes a socket before its hello on purpose, so from it the warning
means what it always did.

A second end before the hello writes no warning either, and it is the server's own
(FR-162 P1). At `act` the socket budget ends a device's oldest socket that has said no
hello, once the device holds more of them than its number
([below](#the-sockets-an-identity-holds-on-a-pod-fr-162)). The hello wait hears that end
beside its read (`hello_under_budget`, `crates/modules/fleet/src/socket.rs:2406`), and
the upgrade's wait on the database before it is over at that end (`unless_budget_ended`,
`crates/modules/fleet/src/socket.rs:2445`). The
server drops the socket and writes nothing to it: no close frame, and no typed goodbye.
Its line is one debug line,
`agent WS closed before its hello: ended by the socket budget`, with `cause=budget`
(`SocketEnd::log_before_hello`, `crates/modules/fleet/src/socket_end.rs:195`). It is at
debug because the table has said it already, at info and by device: at a device's 1st,
2nd, 4th, 8th… time in an hour, so a device that stays over its number does not fill the
log, and a line for each socket would undo that.

**What a device is told about the hand-over (FR-22 P5a).** A device opens that replacement
socket only on a connection whose server said it accepts one. A device that can open it
says the `ws-handover` verb in its hello (`RpcCap::WsHandover`,
`crates/remote_control/src/models.rs:1269`), and the server answers after the
registration with `rc:agent.handover {level}` (`ServerMsg::AgentHandover`,
`crates/remote_control/src/signaling.rs:2792`; the send, `socket.rs:414`). The level is
the server's `rc.control_ws_handover` setting (`crates/config/src/settings.rs:1181`), one
word of `Level` (`crates/remote_control/src/handover.rs:21`):

| The hello says `ws-handover` | `rc.control_ws_handover` | The device is told |
|---|---|---|
| no | any | nothing: an older agent drops a tag it does not know |
| yes | `shadow`, the default | `rc:agent.handover {level: "shadow"}` |
| yes | `act` | `rc:agent.handover {level: "act"}` |
| yes | `off`, or a word that names no level | nothing, and the device reads silence as `off` |

The device does the lower of that level and its own `control_ws_handover` key
(`Level::both`, `crates/remote_control/src/handover.rs:61`), and a level word it does not
know is `off` to it (`Level::heard`, `:56`). Two things follow.

- **The setting is the fleet-wide switch.** At `off` no device opens a second socket from
  its next connection on, with no agent release and no change on any device. The server
  can lower what a device does, and never raise it past the device's own key.
- **A server that has never heard of the hand-over is left alone.** An older server, a
  self-hosted one not yet updated and a stand-in control plane all say nothing, so no
  device sends them a socket that closes before its hello.

`announcement` decides what a connection is told (`crates/modules/fleet/src/handover.rs:48`).
A setting that names no level is read as `off` and logged once, as a warning (`accepted`,
`:26`): a typo never turns a fleet on. `the_setting_is_the_fleet_wide_switch` and
`a_device_that_asks_is_told_the_servers_level_and_no_other_is`
(`crates/tests/src/agent_handover_tests.rs`) hold it through the real socket.

**At the registration (FR-155).** A socket refused before the Hub admits it
registered nothing either, and gets no disconnect line; its own line says why. `refusing
agent WS: below the generation this pod admits for the device`, with `floor`, is the Hub's
refusal (`socket.rs:282`): a rotation's floor (P1b) or, while the rotation is on, the entry
of a higher generation, which stays (P1c). While the rotation is on, the registration first
reads the row after the hello (`registration_generation`, `socket.rs:1728`), and its
refusals carry `at=registration`: `refusing agent WS: token of another generation`, with
the upgrade's `reason` and `row_gen`, and `refusing agent WS: row gone (a reaped ephemeral
device?)`. A row that is gone is answered there as the upgrade answers a removed one:
`rc:goodbye AgentDeleted`, then the close frame 4003 `agent_deleted`, both within 1 s
(`write_refusal`, `socket.rs:1866`).

Then, whatever the rotation says, every registration runs in one order (#4685):

1. **The admit.** The Hub takes the connection (`register_agent_resuming`, `socket.rs:265`),
   and the connection's writer starts (`:295-298`).
2. **The row, on the primary.** The registration reads the device's row
   (`registration_row`, `socket.rs:1795`) and judges it as the upgrade does
   (`refusal_reason`): a row that is removed or quarantined refuses, and so does a row that
   is gone. A read that fails admits, as the rotation's read does, with the warning `agent row
   unreadable after the admit: admitted, as the rotation's read does`.
3. **The announcement**, for a row the read admits: the sessions' and the tunnels' resume
   announcements and the hand-over level, the ONLINE transition, the presence claim and the
   holders' `hello`, then the pump and the read loop.

A refused row ends the connection at step 2 (`socket.rs:355-384`), as a kicked connection
ends. Its own entry leaves the Hub by its tx identity (`Hub::end_refused_registration`,
`crates/modules/fleet/src/hub.rs:1444`), so a newer connection of the device is never taken
out by it, and the device's sessions end. The goodbye and the close frame go on the writer's
queue (`queue_refusal`, `socket.rs:1855`), and the teardown runs with `cause=refused`. The
entry is gone by then, so the teardown writes no `Offline`, releases no presence and runs no
overlay leave. The pump never starts, so nothing the Hub queued for the connection reaches
the device. The line is `refusing agent WS with rc:goodbye`, with `at=registration`, the
`reason` and `own_entry` (`false` when the removal's kick took the entry first). The removal
writes the row before its kick, on every pod
([`device-credentials.md`](device-credentials.md#a-registration-reads-the-row-after-its-admit-4685)),
so in any order of a removal and a registration the device's connection ends the same way.

The hello's write of the row comes before step 1 (`socket.rs:193-211`). It matches only a row
that is live and not quarantined (`AgentDao::update_hello`,
`crates/services/src/dao/agent.rs:683`), so on a removed or quarantined row it writes nothing,
and step 2 reads such a row as it was.

**The grep.** Since #4402 a pod's log is plain text; a log written before that roll carries
ANSI colour codes, which the `sed` below strips (on plain text it changes nothing). Tenant affinity pins
each socket to one pod, so read every pod. Select the pods by their label. A name match
such as `grep roomler2-` also catches the `roomler2-prepull-*` pods of FR-28's pre-pull
DaemonSet (`.github/workflows/promote.yml:46`), which carry `app=roomler2-prepull` and
run no `roomler2` container.

```bash
for p in $(kubectl -n roomler-ai get pods -l app=roomler2 -o name); do
  echo "== $p"
  kubectl -n roomler-ai logs "$p" | sed -E 's/\x1b\[[0-9;]*m//g' \
    | grep 'remote-control agent WS disconnected' \
    | grep -oE 'cause=[a-z_]+( kind=[a-z_]+| by=[a-z_]+)?' | sort | uniq -c | sort -rn
done
```

For one device's history, replace the last `grep -oE …` with `grep 'agent_id=<hex>'`.

⚠️ **`kubectl logs` reads only the pod's current log file.** The kubelet rotates that
file at its size cap, which under daytime traffic has been every 10 to 15 minutes, so an
empty grep can be the file's boundary rather than the absence of a disconnect. Most of
those lines were one DEBUG line per item: two for each request, one for each peer of an
overlay fan-out, one for each inserted row and one for each WS message sent or received.
Since #4402 they write at TRACE, except a request's finished line for a 4xx, a 5xx or an
answer of 1 s or more (`crates/api/src/request_log.rs:32`), and a pass over a network writes one
`overlay: delta fanned out` line with its counts (`crates/modules/network/src/teller.rs:632`).
The other part of the size was colour codes. The server coloured every line whatever its output
was, and in the first hour after that change the codes were 41 % of the busier pod's bytes. It
now colours only when stdout is a terminal and `NO_COLOR` is unset or empty
(`crates/api/src/logging.rs:58`, asked once at start in `crates/api/src/main.rs:27`). In a
container stdout is a pipe, so the node stores plain text, with the same words, levels, targets
and fields as before. For an older window, read the rotated files through the kubelet's log proxy. The newest rotated
file is plain text and the older ones are gzipped, and each line there carries the CRI
prefix `<ts> stdout F`:

```bash
P=roomler2-…   # the pod's name, without the pod/ prefix
N=$(kubectl -n roomler-ai get pod "$P" -o jsonpath='{.spec.nodeName}')
U=$(kubectl -n roomler-ai get pod "$P" -o jsonpath='{.metadata.uid}')
D="/api/v1/nodes/$N/proxy/logs/pods/roomler-ai_${P}_${U}/roomler2"
kubectl get --raw "$D/"                  # lists 0.log, 0.log.<ts> and the *.gz files
kubectl get --raw "$D/0.log.<ts>" | sed -E 's/\x1b\[[0-9;]*m//g' | grep 'remote-control agent WS disconnected'
```

### The sockets an identity holds on a pod (FR-162)

A pod keeps one table of the sockets it holds, by identity, for every socket role
(`SocketBudget`, `crates/core/src/ws/budget.rs:565`). A socket takes its place in the
table as a **permit** in its upgrade function, and gives the place back when its task
ends. [FR-162](fr/FR-162-socket-budget-per-identity.md) counts and records every role's
sockets, and **the table refuses no socket.** How far it goes is its level
(`ROOMLER__WS__SOCKET_BUDGET`). At `shadow`, the default, it ends no socket. At `act` it
ends a device's oldest waiting socket, once the device holds more of them than its number,
and a tunnel client's and a relay socket's the same way once the role's number is set. A
socket of those two roles also has a time to wait for its work, which ends it at `act` once
that wait is set.
A person's sockets are counted as the seats of their pages, and with a number given for a
person `act` ends the idle seat open longest for one page more
([below](#a-persons-sockets-are-the-seats-of-their-pages-fr-162-p2)).

| Role | Its upgrade, and where the permit is taken | The identity | Let in | Carries work |
|---|---|---|---|---|
| `device` | `ws_upgrade_agent` (`crates/modules/fleet/src/socket.rs:2114`, `:2214`) | the device | waiting (`admit`, `crates/core/src/ws/budget.rs:637`) | once its hello is read (`hello_under_budget`, `crates/modules/fleet/src/socket.rs:2406`) |
| `person` | `ws_upgrade_user` (`crates/api/src/ws/handler.rs:145`, `:225`) | the signed-in user | at work, as its page's seat (`admit_person`, `crates/core/src/ws/budget.rs:772`) | from its first frame |
| `tunnel_client` | `ws_upgrade_tunnel_client` (`crates/modules/network/src/tunnel.rs:3417`, `:3478`) | the tunnel client | waiting (`admit`) | once its session is in the pod's table (`enter_session`, `crates/modules/network/src/tunnel/budget.rs:142`), or once the overlay admits its client's join over it (`after_join`, `crates/modules/network/src/tunnel/budget.rs:179`) |
| `relay` | `admit` (`crates/modules/network/src/derp.rs:364`, `:487`) | the device, as a role of its own | waiting (`admit`) | once its registration frame is read and admitted, ahead of the write of its registration (`registers`, `crates/modules/network/src/derp.rs:780`) |

```mermaid
stateDiagram-v2
    [*] --> waiting: a device's, a tunnel client's or a relay socket's upgrade
    [*] --> working: a person's upgrade
    waiting --> working: a device's hello is read, a tunnel client's session is taken or its overlay join admitted, or a relay socket's registration is admitted
    waiting --> ending: at act, its identity is over its number and this is the oldest that waits
    waiting --> ending: at act, with its role's wait set, its wait for its work ran out
    ending --> [*]: its socket is dropped, and its task ends
    waiting --> [*]: its task ends
    working --> [*]: its task ends
```

- **A device's relay socket is not one of its control sockets.** It is counted under the
  same device, as the role `relay`, so the two never add up to one number.
- **The permit is taken after every refusal that answers before the upgrade.** A
  credential turned away there takes no place in the table. A socket refused after its
  upgrade (a removed device's typed goodbye, a revoked tunnel client) holds its place
  until its task ends.
- **An upgrade that never completes gives its place back.** The permit moves into the
  upgrade's closure, and a closure that never runs is dropped with it. Each closure
  names the permit (`let _permit = permit;`), because a capture the body never names is
  not moved in at all.
- **Dropping the permit is the one way out of the table** (`impl Drop for Permit`,
  `crates/core/src/ws/budget.rs:1693`), so every end of a socket's task gives the place
  back, and none has a line of its own to forget.
- **A device's socket stops waiting when its hello is read** (`hello_under_budget`,
  `crates/modules/fleet/src/socket.rs:2406`, over `Permit::working`,
  `crates/core/src/ws/budget.rs:1321`). From there the table never chooses it. The step
  comes before anything registers, so no connection the Hub holds is one the budget
  ended.
- **A device's and a tunnel client's waiting sockets are held against a number.** A
  device's is `ROOMLER__WS__SOCKET_BUDGET_DEVICE`, 4 by default and never under 4. A tunnel
  client's is `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT`: unset by default, which counts its
  sockets against no number, and never under 8 (`WS_SOCKET_BUDGET_TUNNEL_CLIENT_FLOOR`,
  `crates/config/src/settings.rs:1870`), since each forward and SOCKS5 process holds a
  socket and they all dial again at once after a roll. A device's on the relay is
  `ROOMLER__WS__SOCKET_BUDGET_RELAY`: unset by default, and never under 4
  (`WS_SOCKET_BUDGET_RELAY_FLOOR`, `crates/config/src/settings.rs:1882`). At `shadow` the
  number decides which sockets the record marks. At `act` it decides which are ended:
  for each socket over the number, the oldest that still waits, and never the one just
  let in.
- **At `act` a socket is ended or it carries work, and never both.** `Permit::working`
  decides in one step under the table's lock, and a socket told to end first hears
  `false` there and closes. The hello wait looks for the hello first and for the end
  second, so a hello that has already arrived when the end is heard is read, and that
  step counts the socket (`ended_then_worked`). The socket closes all the same.
  ⚠️ That count is a sign and no measure. It holds an attempt its daemon gave up after
  its hello was sent: a daemon gives a connection up after 80 s with nothing received
  (`WS_RX_DEADLINE`), and a pod that reads slowly reads the hello later than that. It
  does not hold a hello that was still on its way when the socket ended. So it is not
  `would_end_then_worked` under another name. That one counts, at `shadow`, a marked
  socket whose hello is read at any later time, and a number is turned on only where it
  stayed 0 through the role's read. At `act` the first thing to read is `ended` itself,
  against the `shadow` hours of the same fleet.
- **The end is heard at every wait between the refusal check and the hello.** That is
  the hello wait, and before it the upgrade's write of the credential's expiry
  (`stamp_unless_budget_ended`, `crates/modules/fleet/src/socket.rs:2475`, over
  `unless_budget_ended`, `crates/modules/fleet/src/socket.rs:2445`). The upgrade's task
  waits there for as long as the database takes, and a slow database is when a daemon
  gives an attempt up and dials again. For a socket the budget ended that wait is over at
  once, and the socket's own task then hears the end in its hello wait. No other place
  ends a socket on the budget's word, and a hello that has reached it is counted there. The write is
  not cut off: it goes on to its answer on a task of its own, because a write dropped in
  the middle costs the pool its connection. A socket that is already ended starts none.
  ⚠️ A new wait there needs the same.
- **A socket whose hello is read is at work from there, also while its registration
  waits on the database.** The budget does not take it back: a live daemon is never cut
  during a slow registration.
- **A tunnel client's socket waits until it carries work** (FR-162 P3). It turns to working
  at one of two steps, each `Permit::working` with nothing awaited between it and what it
  guards: the write of its session into the pod's table (`enter_session`, called in
  `handle_tunnel_open`, `crates/modules/network/src/tunnel.rs:1246`), and the overlay's
  admission of its client's join over it (`after_join`,
  `crates/modules/network/src/tunnel.rs:446`). A join is admitted once its node's row is
  written and kept, past the owner's settlement (`handle_overlay_join` answers `true`,
  `crates/modules/network/src/overlay.rs:279`, through
  `relay_overlay_msg_from_node_judged`, `:108`). A join the overlay refuses is no work: the
  socket stays as it was, waiting and held against its number. A socket the budget ended
  first enters no session, and its loop drops it. A join the overlay admits on a socket
  the budget ended while the join ran is not work either: the loop drops the socket, and
  its end leaves the node, as a link lost right after a join does. Its task hears the end
  while it waits as well: in its loop (`crates/modules/network/src/tunnel.rs:384`), in the
  read of each frame (`:409`), and ahead of each wait of its start, where it asks and
  never cuts a wait already begun: the upgrade asks once the read of the client's row has
  answered, ahead of the socket's task (`:3571`), and the task asks ahead of its presence
  (`:200`) and ahead of the read of the client's row for its audit (`:205`). Each of
  those gives back what the socket took by then, its permit and, past the presence, its
  presence seat, and writes nothing.
- **The budget never sends an answer of its own.** An answer the open's own checks give
  (an `rc:error`), or the overlay's to a join, is true, and it may be the one that stops
  its client's dialing, so it is still sent, as the connect-time goodbye is. The budget's
  end never takes the form of an answer that ends a client for good
  (`rc:tunnel.revoked`, `rc:error` with `origin_revoked` or `cross_tenant`): the client
  reads a lost connection and dials again by its growing wait.
- **A device's relay socket waits for its registration** (FR-162 P3, `crate::derp_budget`).
  Its wait for the registration frame hears the budget's end (`first_frame`, in
  `registration_frame`, `crates/modules/network/src/derp.rs:953`), and a socket ended by then is dropped ahead of the registration's
  reads. Its task asks ahead of each of its reads as well, and never cuts a read already
  begun: ahead of the read of its node (`:625`), at its first frame, which is ahead of
  the retired-key read (`ended_at_frame`, `:669`), and ahead of the read of the device's
  generation (`:737`). Each gives back its permit and drops the socket with nothing
  written, and a registration frame read by then is counted as work that reached an
  ended socket. It turns to working once the frame is read and admitted, at one step ahead of
  the write of its registration (`registers`, `crates/modules/network/src/derp.rs:780`). Nothing is awaited
  between that step and the write, and nothing between the read of the device's
  generation and the write (FR-155). A socket the budget ended first writes no
  registration, replaces none, and is dropped with nothing written. The registration in
  place, and a socket whose registration a newer one replaced, carry work: the budget
  never ends them, and the relay's own ends, a move to another pod and a credential's
  rotation, end them through the relay's own record and are not counted by the budget.
  Nor is the relay's receive deadline (#4600, [§ DERP](#derp)), which ends a node
  silent for 90 s.
  Its wait is `RELAY_WAIT`, 30 s (`crates/modules/network/src/derp_budget.rs:29`): a daemon sends the frame the moment
  its upgrade is done and gives a dial up after 30 s. With
  `ROOMLER__WS__SOCKET_BUDGET_RELAY_WAIT_SECS` set (never under 15) it ends the socket at
  `act`, and unset it only counts, as a tunnel client's does. At every level the receive
  deadline drops a socket that sends no frame within 90 s of its upgrade (#4600,
  [§ DERP](#derp)); when the budget's end and the deadline are both due, the budget's
  is heard first.
- **A tunnel client's socket has a time to wait for its work** (`SocketWait`,
  `crates/modules/network/src/socket_wait.rs:25`, over `Permit::waited_long`,
  `crates/core/src/ws/budget.rs:1529`). A released client asks for its session as soon as
  its socket is up and gives the attempt up after 15 s, so a socket that holds no session
  and no admitted join at twice that is one its client has given up (`TUNNEL_CLIENT_WAIT`, 30 s,
  `crates/modules/network/src/tunnel/budget.rs:47`). There the table counts the socket
  once, in the wait's own count (`waited_out`), at every level. With
  `ROOMLER__WS__SOCKET_BUDGET_TUNNEL_CLIENT_WAIT_SECS` set, the wait is that many seconds,
  never under 15: it ends the socket at `act` (`waited_out_ended`), and at `shadow` it
  takes the socket out of its number's count from there, as at `act`. Unset, the wait only
  counts, and the socket is still held against its number. No socket that carries work is
  ended by its wait, and work that reaches a socket its wait counted is counted in the
  wait's family too (`waited_out_then_worked`).
- **The wait's counts are its own.** The number's counts (`would_end`,
  `would_end_then_worked`, `ended`, `ended_then_worked` and the youngest socket) hold what
  the number did and nothing of the wait's, and the wait's three hold what the wait did.
  Each family counts a socket once, so a socket the number marked and the wait counted is
  counted once in each.
- **A tunnel client's overlay entry is the socket's that joined.** `overlay_nodes_by_id`
  holds one queue for each client, the one its netmaps and deltas are pushed through. A
  join takes it for its own socket (`overlay_step`,
  `crates/modules/network/src/tunnel/budget.rs:98`), since the join's answers reach the
  socket through it. A join the overlay refuses gives it back (`give_back_entry`,
  `crates/modules/network/src/tunnel/budget.rs:204`), in one step under the entry's guard:
  an entry the socket held before its join stays as it is, and so does one another socket
  took while the join ran. An entry still this socket's is removed, and what it held is put
  back when that is another socket's queue that is still open. A socket says its own end to
  its queue as its loop leaves, ahead of the entry's release (`OriginQueue::close`,
  `crates/modules/network/src/tunnel/queue.rs:306`, called at
  `crates/modules/network/src/tunnel.rs:697`), so its queue reads ended from that step on,
  whenever its write side lets the receiver go. When that socket ended while
  the join ran, its end found the entry this socket's and left the node as it was, so the
  socket of the refused join leaves the node in its place (`Joined::LeaveNode`,
  `crates/modules/network/src/tunnel.rs:459`). A socket's end gives the entry back and
  leaves the overlay only while it is its own (`release_entry`,
  `crates/modules/network/src/tunnel/budget.rs:126`, at
  `crates/modules/network/src/tunnel.rs:712`). A leave from a socket that does not hold the
  entry is ignored. So the end of another socket of the client, the budget's or its
  client's, leaves the node in its peers' maps. A socket the budget ended takes the loop's
  own way out: it closes its own presence seat and gives its permit back, and its write
  side is aborted with nothing written.
- **A socket the budget ended is dropped, and the server writes nothing to it.** No
  close frame, and no typed goodbye. A daemon that still holds such a socket reads a
  lost connection (`agents/roomlerd/src/signaling.rs:4316`). Every version counts that
  as a failed attempt and answers by its reconnect ladder: a wait of at least 1 s that
  doubles up to 60 s, until a connection lasts 30 s (`ladder_after_drop`,
  `agents/roomlerd/src/signaling.rs:691`). So a device whose sockets a pod keeps ending
  dials that pod more and more slowly. ⚠️ A close frame would undo that. A daemon reads
  one as a clean end (`agents/roomlerd/src/signaling.rs:4302`): its backoff goes back
  to 1 s and it dials again with no wait. Most such sockets are attempts the daemon
  gave up, and nothing reads their end.
- **A device that is refused hears the refusal, whatever the budget did.** A socket
  whose row is removed or quarantined gets `rc:goodbye AgentDeleted` and the close frame
  4003 from its upgrade, which comes before every wait the budget's end is heard in. The
  read of the row that decides it does not hear the budget's end, by design: that
  goodbye is what stops the device's dialing, and a socket ended in front of it would
  only bring the next one.
- **So does a tunnel client** (FR-162 P3). A removed or quarantined client, and a token
  that predates its client's removal, get `rc:tunnel.revoked` and the close frame 4003
  from the upgrade. The read of the client's row that decides it does not hear the
  budget's end, and the budget's end is asked once that read has answered and neither
  goodbye was due (`crates/modules/network/src/tunnel.rs:3571`).
- **The level a pod runs at is the setting's** (`from_setting`,
  `crates/core/src/ws/budget.rs:591`, read at `crates/api/src/state.rs:526`). The build's
  ceiling is `act` since P1, because a device's waiting socket hears its end and closes.
  A tunnel client's and the relay's sockets are ended at `act` only where their role's
  settings are set. A person's seats go as far as the level since P2,
  because a seat that carries a call or a remote-control session is marked, and a marked
  seat is never the one ended
  ([below](#a-persons-sockets-are-the-seats-of-their-pages-fr-162-p2)).
- **At `ROOMLER__WS__SOCKET_BUDGET=off` no permit exists.** `admit` answers `None`, and
  every site carries an `Option`.
- **Where it shows.** Live, to a platform admin, as `local.sockets` of
  `GET /api/cluster/status` (`snapshot`, `crates/core/src/ws/budget.rs:995`). Kept, as
  one `stats_sockets` document per pod and hour
  ([production-mongo-reads.md](production-mongo-reads.md#11-the-socket-hours-what-each-identity-held)).
  Both carry counts, and no identity: `ended` and `ended_then_worked` are what the
  number did at `act`, `would_end` and `would_end_then_worked` what it would have done
  at `shadow`. `waited_out`, `waited_out_ended` and `waited_out_then_worked` are the
  wait's, at every level: the sockets that still waited when their wait ran out, the ones
  of those it ended, and the ones work reached after. ⚠️ A number is taken from
  `would_end_then_worked` and a wait from `waited_out_then_worked`: each is given only
  where its count read 0 through the role's `shadow` hours. On the pod, the table says a
  device over its number at info
  (`socket budget: an identity is over its number of waiting sockets`), at the device's
  1st, 2nd, 4th, 8th… time in an hour, and each ended socket has one debug line
  ([above](#how-an-agent-socket-ended-3517)).

#### A person's sockets are the seats of their pages (FR-162 P2)

A page names itself on every dial with `page=<id>`, an id it makes once per load
(`ui/src/stores/ws.ts:316`, `:36`). The server reads 16 to 64 characters of the base64url
alphabet as a page's name and anything else as no name, and refuses no dial for the word
(`page_named`, `crates/core/src/ws/upgrade.rs:89`). A person's sockets are counted by
**seats**: one for each page, and one for each socket that names no page (`admit_person`,
`crates/core/src/ws/budget.rs:772`). ⚠️ This seat is a page's place in the pod's socket
table. It is not the seat a connection holds in a call's media
([above](#a-seat-ends-with-the-membership-that-admitted-it)).

```mermaid
stateDiagram-v2
    [*] --> seated: a page's dial, or a dial that names no page
    seated --> replaced: its page dials again
    replaced --> [*]: its task ends, or at act it is dropped once its time is up and nothing runs on it, or as the one the count of its seat takes
    seated --> carrying: a call or a remote-control session marks one of its connections
    carrying --> seated: its last mark drops
    carrying --> [*]: its task ends
    seated --> told: at act, one page more than the ceiling, and this is the idle seat open longest
    told --> [*]: the line, the close frame 4030, then the page's own close
    seated --> [*]: its task ends
```

- **A page that dials again takes its own seat, at any count.** Its newest socket holds
  the seat, and the socket it replaced shares it until that socket's task ends. A replaced
  socket is left 90 s (`REPLACED_FOR`, `crates/core/src/ws/budget.rs:190`), and a seat
  keeps sixteen of them (`REPLACED_KEPT`, `:186`). Past either, `act` drops the socket
  with nothing written, as it drops a device's (`seat_end`,
  `crates/api/src/ws/handler.rs:384`).
  A replaced socket that carries a call or a session is not ended by its time: a page
  that has dialed again has its call on the older socket until it takes it over. Past its
  time, its task asks the table again as soon as nothing runs on it, and `act` drops it
  then (`Permit::unmarked`, `crates/core/src/ws/budget.rs:1485`). Past the count, the
  oldest replaced socket with nothing on it is the one dropped, and the oldest of them
  all when each carries one (`admit_person`, `:855`). So a seat keeps no more than
  sixteen replaced sockets whatever runs on them, and what one person holds on a pod has
  a bound for any page.
- **The ceiling is a number of seats** (`ROOMLER__WS__SOCKET_BUDGET_PERSON`, unset by
  default and never under 8: `person_seats_at_most`,
  `crates/config/src/settings.rs:1920`). With no number, nothing is held against one.
- **At `act`, one page more than the ceiling is let in**, and the seat open longest that
  carries no call and no session ends for it (`idle_seat`,
  `crates/core/src/ws/budget.rs:406`). Its page reads the line
  `{"type":"socket:seat_ended"}` and then a close frame with the code 4030 and the reason
  `seat-ended`, on its connection's queue behind what that holds (`tell_page`,
  `crates/api/src/ws/handler.rs:523`). The page answers with its own close, within 5 s or
  the socket is dropped, and waits for its person (`park`, `ui/src/stores/ws.ts:746`).
- **When every seat carries a call or a session, the newest page is the one told**, as
  its socket's first frames and with no `connected` frame ahead of them, and nothing live
  is cut.
- **A dial that names no page is a seat of its own.** At the ceiling `act` answers it 429
  ahead of its upgrade (`at_the_ceiling`, `crates/api/src/ws/handler.rs:105`), and no seat
  ends for it.
- **A seat carries work while a module holds a mark on one of its connections**
  (`SocketBudget::mark`, `crates/core/src/ws/budget.rs:1642`). The module names the
  connection by the id its `connected` frame gave (`Permit::connection`, `:1576`), the
  table sets the mark under its own lock, and the mark's drop takes it off. A mark asked
  for on a seat that is already ended is refused, and counted.
- **At `shadow`, and with no number at any level, a person's seats are counted and none
  ends.** With a number at `shadow`, a seat that `act` would have ended is marked once and
  counted (`would_end` under `person`), a socket `act` would not have let in is marked
  too, and the hour's record carries the seats (`seats_document`,
  `crates/core/src/ws/budget_record.rs:93`;
  [production-mongo-reads.md](production-mongo-reads.md#11-the-socket-hours-what-each-identity-held)).
  The record's `seats.level` is the table's level.
- **The module that owns the call or the session sets its mark, and that owner's own end
  drops it.** The mark is set on the pod that holds the page's connection, at the frame
  that makes the seat busy, before the join, the session's creation or its rejoin is
  done. On a connection the budget ended first (`Ended`) that frame is not performed and
  nothing is answered, as its socket is closing. Where the table holds no such connection
  (`Unknown`: the budget is off, or the connection has gone) the work goes on with no
  mark. A join or a request that is refused drops its mark with the refusal.

| Work on the seat | Where its mark is set | Who keeps it | What drops it |
|---|---|---|---|
| a call | `media:join`, after `admit_join` and before placement (`crates/modules/conference/src/ws_media.rs:180`); kept once the join took (`:216`) | the conference module, one for each connection in a call (`call_marks`, `crates/modules/conference/src/lib.rs:103`) | the connection's `media:leave` of that room (`ws_media.rs:241`), its socket's close (`on_closed`, `:86`), a later join of it that took, a rejoin's join on this pod that names it (`replaces`, `:669`) |
| a remote-control session this pod's hub holds | `rc:session.request` (`crates/modules/remote/src/controller.rs:184`), `rc:session.rejoin` (`crates/modules/remote/src/rejoin.rs:258`), an external-access session (`crates/modules/remote/src/extauth.rs:1140`) | the hub, beside the session, while that connection is its viewer (`Hub::keep_mark`, `crates/modules/fleet/src/hub.rs:1620`, from `dispatch_marked`, `:3728`), also once the session leaves the hub for its device's claim | the session's end (`end_removed`, `:2862`), its viewer's socket's end (`unregister_controller`, `:1592`), a rejoin on another connection, a request on the same connection that replaces a session kept for its device's claim (`Hub::end_replaced`, `crates/modules/fleet/src/hub/hold.rs:290`) |
| a remote-control session a hub on another pod holds | the same frames; a request holds its one mark through the probe and the relay (`controller.rs:285`, `relay::dispatch`, `crates/modules/remote/src/relay.rs:879`) | the remote module, one for each connection, beside its sender (`rc_relay_marks`, `crates/modules/remote/src/lib.rs:116`), kept once the frame was relayed, and when no answer came back from the owner (`controller.rs:351`, `:386`, `rejoin.rs:359`, `extauth.rs:1152`, over `keep_relayed`, `crates/modules/remote/src/seat.rs:55`) | the connection's end (`forward_conn_closed`, `crates/modules/remote/src/relay.rs:538`), or the next close of another connection once its sender has closed (`connection_closed`, `seat.rs:67`) |
| a remote-control session held for its device's claim, while a rejoin is answered `rc:session.detached` | `rc:session.rejoin` (`rejoin.rs:258`) | the remote module, as above, for as long as the answer says the session is held (`answer_held`, `crates/modules/remote/src/rejoin.rs:235`) | as above |

A session a hub on another pod holds keeps its page's seat marked until that page's
connection ends, as the session's end is that pod's to see: the seat may stay busy after
the session, and is never told while the session lives. So does a rejoin answered
`rc:session.detached`, while the session waits for its device's claim. A mark kept when a
frame is forwarded stays when the owner refuses the frame, as that refusal comes back over
the relay later, and a request the owner's hub refuses in its answer keeps none. A
request's mark is kept as well when no answer came back from the owner,
or Redis failed the publish: the owner may have made the session for this connection. A
session kept for its device's claim keeps its mark until its viewer's connection ends or
asks to replace it. When a viewer's connection ends and its page dials again, the new
connection carries the mark from its rejoin frame on, on whichever pod holds the session.

Twenty-three integration cells hold it against a real pod (`crates/tests/src/socket_budget_tests.rs`).
Five of them open real sockets of the four roles:
`a_devices_socket_waits_until_its_hello_and_leaves_the_table_with_its_task`,
`every_roles_sockets_are_counted_under_their_identity`,
`with_the_budget_off_a_real_socket_takes_no_permit` and, at `act`,
`at_act_a_device_over_its_number_holds_the_number_and_its_newest_socket_registers`: a
device opens one socket more than its number and says no hello, the oldest is dropped
with nothing written to it, the newest stays, and a hello on it registers. The fifth,
`at_act_the_upgrades_write_does_not_hold_a_socket_the_budget_ended`, pauses each
upgrade in front of its database write (`rc.token_exp_stamp_pause`, which no deployment
sets): the oldest is dropped, and its place given back, while that write is still out.

Two more hold what the budget at `act` does beside FR-22's hand-over, with the real daemon
in the same process (`crates/tests/src/agent_handover_tests.rs`). Until its hello a
replacement is one more waiting socket of its device.
`under_the_socket_budget_at_act_a_hand_over_ends_no_socket`: the replacement and the socket
at work are under a device's number, no socket ends, and the hand-over's record reads as it
does with the budget at its default.
`under_the_socket_budget_at_act_a_hand_over_past_the_number_ends_the_oldest_attempt`: with
as many attempts as the number already waiting, the replacement is one over it. The oldest
attempt is dropped with nothing written to it, the others still wait, and the daemon takes
its replacement with no dial of its own.

Nine more go through a person's real upgrade (FR-162 P2).
`a_persons_sockets_are_counted_by_their_pages_seats` and
`with_no_number_a_persons_seats_are_counted_at_act_and_none_ends` hold what a pod does
with no number for a person, as a deployment runs by default: at `act` too, every seat
is counted and none ends. Four hold `act` with a number: one page more than the ceiling
is let in and the idle seat open longest reads the line and the close frame, a page at the
ceiling dials again and no other page ends, a dial that names no page is answered 429 at
the ceiling, and with a mark on every seat the newest page is the one told. Two hold the
modules' marks through their real frames:
`at_act_the_seat_in_a_call_is_never_the_one_told` joins a call with `media:join` on the
seat open longest, and
`at_act_the_seat_with_a_remote_control_session_is_never_the_one_told` opens a session on
an enrolled device with `rc:session.request` there. In each, one page more tells the idle
seat after it and never that one, and once the call is left or the session is ended, that
seat is the one told. The ninth, `at_act_a_replaced_socket_in_a_call_stays_past_its_time`,
joins a call on a page that then dials again with its own name while its older socket stays
open: past the replaced socket's time, that socket still answers and the call is still on
it.

Four more go through a tunnel client's real upgrade at `act` (FR-162 P3).
`at_act_a_tunnel_client_over_its_number_has_its_oldest_waiting_socket_dropped_and_its_newest_opens`:
the socket that holds a session stays, the oldest socket with no work is dropped with
nothing written, and the newest opens its session.
`the_released_clients_dial_is_dropped_over_its_number_with_nothing_written` dials with the
released client's own dial (`roomler_cli::forward::dial`).
`a_clients_node_stays_in_its_peers_maps_when_another_socket_of_its_client_ends`: no delta
names the node of a client whose join was admitted while its other sockets come and go,
and the joined socket's own end is the node's leave.
`at_act_a_socket_whose_join_was_refused_is_the_oldest_waiting_one_and_the_newest_ends_it`:
a socket whose join the overlay refused `key_retired` still waits, the entry its join took
goes back, and the newest socket over the number ends it. On the relay,
`at_act_the_relays_registration_in_place_stays_while_sockets_with_no_frame_come_and_go`.

Seventeen unit tests hold the tunnel client's steps. Eleven drive a loop of the real steps
on loopback sockets (`tunnel_sockets_on_loopback`,
`crates/modules/network/src/tunnel/budget.rs`): a socket held between the read of its
open and the step that decides, and ended there, enters no session; over the number the
oldest socket with no work is dropped and the newest opens; a socket that holds a session
stays however many newer ones its client opens; the socket that joined keeps its overlay
entry when another socket of its client ends; the wait drops a socket with no work at
`act` only with its setting set; at `shadow`, at `off` and with the settings unset no
socket is ended; a socket whose join was refused still waits and is the one its number
ends; a refused join gives the entry back to the socket that joined; a socket carries
work once its join is admitted, and waits while the join runs; a socket the budget ended
while its join ran is dropped and its node left; and a refused join on the socket that
holds the entry leaves the entry as it is. One holds the entry's rules after a join on a
map of its own (`after_a_join_the_overlay_entry_goes_back_by_its_rules`). Five hold the
wait itself (`crates/modules/network/src/socket_wait.rs`). Three hold the relay socket's steps
(`relay_sockets_on_loopback`, `crates/modules/network/src/derp_budget.rs`): a socket held
between the read of its registration frame and the step that decides, and ended there,
writes no registration; the registration in place stays while sockets that send no frame
come and go, at the number and at their wait; and the kill switches end none.

Six unit tests drive the hello wait under a budget on a loopback socket
(`budgeted_hello_on_loopback`, `crates/modules/fleet/src/socket.rs:3197`): the oldest
waiting socket is dropped and the newest stays, at `shadow` every socket stays, a socket
whose hello is read is never the one ended, a socket told to end is dropped with its
hello already sent, and is counted, one whose first frame is no hello ends as the
budget's, and such a frame on a socket that is not ended is its caller's. Two more hold
the upgrade's wait: the end is heard while the work is out and the work goes on, and a
socket that is already ended starts none.

Nine unit tests hold the end of a person's socket by the budget (`serve`,
`crates/api/src/ws/handler.rs:458`, and `seat_end`, `:384`). A told page reads what its
connection had queued, then the line and the close frame, and its own close ends the
socket. A page that does not answer is dropped at the bound, the writer's end ends that
wait at once, and a dropped socket is written nothing. The seat's end is heard as told at
the ceiling and as dropped for a replaced socket past its time, and it is never heard
where seats are only counted, or by a socket with no permit. A replaced socket with a call
on it stays past its time, and is dropped once the call goes. A tenth test reads the page's
store (`ui/src/stores/ws.ts:27`, `:28`) and holds its line and its close code to the
constants this server writes.

The owners of the marks hold them in unit tests. The hub's six
(`crates/modules/fleet/src/hub/hold.rs:990`, `:1021`, `:1061`, `:1096`, `:1123`, `:1162`):
a requested session keeps its viewer's mark until it ends; the session's end, its viewer's
socket's end and its device's socket's end each take it, a duplicate request that joins
the live session leaves one mark, and a refused request keeps none; a rejoin moves the
mark to the connection that rejoined; a session kept for its device's claim keeps it, a
request on the same connection that replaces it takes it, and one on another connection
leaves it; and a request the hub refuses leaves its mark with the caller, while a session
that keeps it takes it out. The remote module's three
(`crates/modules/remote/src/seat.rs:112`, `:134`, `:160`): a seat the budget ended first
takes no session and a live one is marked, a relayed session's mark is kept until its
connection ends, and a mark kept after its connection's close goes at the next close,
while a keep for a connection whose sender has closed keeps nothing. The pod's table ends
a person's idle seat at `act` and none at
`shadow` (`at_act_the_pods_table_ends_a_persons_idle_seat_at_the_ceiling`,
`crates/api/src/state.rs:624`), and the table's own test holds the same with the hour's
`seats.level` (`a_persons_seats_go_as_far_as_the_tables_level_and_the_hour_says_it`,
`crates/core/src/ws/budget.rs:2744`).
The table keeps a replaced socket that carries a call past its time, wakes its task when
its last mark drops, and ends it then (`crates/core/src/ws/budget.rs:2315`, `:2349`).
Past the count of kept sockets it ends the oldest with no call on it, and the oldest of
them all when each carries one, and at `shadow` it counts and ends none (`:2384`,
`:2405`, `:2455`).
