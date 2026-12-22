# The remote-desktop field rig: browser classes, the pair harness and the moving-hours scheduler

> **Scope.** What lane L6 of [FR-167](fr/FR-167-rc-media-pipeline-finished.md) (#4989) built so that the
> program's field time is cheap to spend and to read:
>
> 1. an automated remote-desktop session per browser class, the field read #4943's gate 1 asks for
>    (FR-167 §3.3);
> 2. `scripts/rc-pair.cjs`, which prints a phase's before and after by
>    [FR-135](fr/FR-135-one-rc-media-pipeline.md) §14's "How a pair is read" from one command, over the
>    daemon's own log lines, and sums a window's moving hours;
> 3. `scripts/rc-rig.cjs` and a motion page, which run moving sessions on a schedule, for the delete gate's
>    traffic (FR-167 D21: 20 moving hours since the flip, of which forced sessions may supply any part) and
>    for the pairs' rounds;
> 4. what a device's opt-in to remote config takes, and how its state can and cannot be read (D17).
>
> The method stays where it was decided: FR-135 §12 (the field route) and §14 (how a pair is read), and
> FR-167 §3 and §5.1. This doc says how the tools apply it, and where they stop.
>
> Anchors read at master `29c45a1dd`, except those into this lane's own files (`scripts/rc-pair.cjs`,
> `scripts/rc-rig.cjs`, `ui/e2e/rc-browser-class.spec.ts`), which read them as #5018 leaves them. A `.rs`
> path with no directory is under `agents/roomlerd/src/`.

---

## 1. The parts, in one picture

```mermaid
flowchart LR
    subgraph box["Viewer box"]
        direction TB
        RIG["scripts/rc-rig.cjs<br/>schedule, lease, STOP, fps pin"]
        SPEC["ui/e2e/rc-browser-class.spec.ts<br/>one session, one browser class"]
        LOG["sessions.ndjson<br/>one line a session: rank, painted_by"]
        PAIR["scripts/rc-pair.cjs<br/>a pair, or a window's moving hours"]
    end
    subgraph web["The web app"]
        direction TB
        RC["RC page, Connect<br/>rc.connect v3 record"]
        API["GET /api/tenant/:tid/agent/:aid/logs<br/>newest 500 batches"]
    end
    subgraph host["The device"]
        direction TB
        MOT["ui/e2e/rc-rig-motion.html<br/>full screen, repaints each frame"]
        D["roomlerd<br/>heartbeats, paths line, carrier line"]
    end
    RIG -->|"spawns, one at a time"| SPEC
    SPEC -->|"sign-in, Connect, Disconnect"| RC
    SPEC --> LOG
    MOT -->|"what the capture sees"| D
    RC <-->|"the session"| D
    D -->|"INFO lines, uploaded every 5 s"| API
    API --> PAIR
    LOG --> PAIR
```

| File | What it is | Run |
|---|---|---|
| `ui/e2e/rc-browser-class.spec.ts` | One RC session per run, in one browser, headless, with the rank's switches asserted unset | `npx playwright test -c playwright.browser-class.config.ts --project=msedge` from `ui/` |
| `ui/playwright.browser-class.config.ts` | The four projects: `msedge`, `chrome`, `moz-firefox`, `firefox` | as above, one project at a time, under Node |
| `scripts/rc-pair.cjs` | A phase's pair by FR-135 §14; a window's moving hours; the registry; a self-test | `node scripts/rc-pair.cjs R4b capture_stage FROM..TO --host HEX --api env` |
| `scripts/rc-rig.cjs` | The scheduler: sessions of the spec one after another, with stops | `node scripts/rc-rig.cjs --agent HEX --project msedge --log DIR` |
| `ui/e2e/rc-rig-motion.html` | The motion source, opened full screen on the device being read | a file in a browser on the device |

Each tool names its device by its exact 24-hex id, never by a name: two rows with one name cannot cross.
Every secret comes from the environment (`set -a; . <key file>; set +a`), never from argv, and none is
printed.

## 2. The browser classes (#4943's gate 1)

#4943 deletes the legacy codec rank, its switch `roomler-rc-rank-legacy`, the RTP transform worker and
`roomler-rc-render-path`. Its first gate is one field session per browser class in FR-135 §12, with the
switch unset (FR-167 §3.3). The spec runs the classes an automated browser can honestly stand for.

### 2.1 Which classes an automated browser stands for

Each browser was first asked the viewer's own twelve decode questions (`DECODE_QUESTION_IDS`,
`ui/src/composables/videoCells.ts:504`; `probeDecodes`, `:645`), headless, with no host and no session. Its
answer string is the `decodes` an `rc.connect` v3 record from it carries (W1-W7, M1-M4, R):

| Browser, as driven | Version read | `decodes` | Stands for (FR-135 §12, Viewer rows) |
|---|---|---|---|
| The installed Microsoft Edge, headless, on the machine's GPU | 158 | `YYYNYYYYYYYY` | Chrome and Edge on Windows |
| The installed Google Chrome, in a profile of its own | 158 | `YYYNYYYYYYYY` | the same class, a second engine build |
| The installed release Firefox, driven over WebDriver BiDi | 160.0.1 | `YYNNYYNNNNNY` | Firefox on Windows, with H.264 on its RTP receiver |
| Playwright's own Firefox build | 153.0 | `YYNNYYNYNNNN` | Firefox on Windows, without H.264 on its RTP receiver |
| Playwright's WebKit on Windows | 26.5 | `NNNNNNNNNNNU` | **nothing**: no `RTCPeerConnection` and no `VideoDecoder`, so it cannot open a session. No project |

**They stay the operator's:** Chrome on Linux (it needs a Linux browser on a Linux desktop), Chrome and
Safari on macOS, Chrome on Android and Safari on iOS. A phone emulated in a desktop browser keeps the
desktop's decoders, so it stands for no phone. Turning OpenH264 off by pref in the release Firefox did not
change its R answer, which is why §12's two Firefox profiles are the release build and Playwright's.

`rc.connect` v3's `ua` is the engine family only (`uaFamily`, `ui/src/composables/rcConnectTimingUpload.ts:113`):
a record never tells Edge from Chrome, or Windows from Linux. The run's own log names the class.

### 2.2 One session, step by step

```mermaid
sequenceDiagram
    participant S as The spec
    participant P as The page
    participant W as The web app
    participant D as The device
    S->>P: init scripts: clear the two switches, pin roomler-rc-fps, wrap fetch
    P->>W: POST /api/auth/login, inside the page
    W-->>P: the HttpOnly cookie, and a bearer
    P->>W: GET /api/tenant/:tid/agent: is the device online, which build
    P->>W: the RC page, then Connect
    W->>D: the session
    Note over S,P: a consent panel or a locked device for 20 s: cancel, fail
    loop every 10 s, for RC_CLASS_SECONDS
        S->>P: the viewer's fps readout, and is there a STOP file?
    end
    S->>P: the page's own Disconnect
    P->>W: the rc.connect record that closes the attempt (painted_by)
    S->>S: one summary line, then: rank is one, painted_by is dc or video
```

| Step | Where | Why it is done this way |
|---|---|---|
| The two switches are removed before the app's code runs, then asserted absent | `UNSET_KEYS`, `ui/e2e/rc-browser-class.spec.ts:131`; init script `:339` | gate 1 is a session with the switch unset; a stored switch would read the old rank |
| Sign-in from inside the page | `signIn`, `:257` | the browser keeps the HttpOnly cookie the same way on every engine |
| The device must be online, its build recorded | `deviceRow`, `:280` | a session to an offline device reads nothing |
| A headless Chromium sends the headed user agent | `:328-334` | a headless UA says `HeadlessChrome/`, which `uaFamily` files as `webkit`: the record would name the wrong class |
| The page's `fetch` is wrapped before the app runs | `:392` | WebDriver BiDi (the release Firefox) reports a request without its body, so a request listener sees no record there |
| A consent panel or a locked device cancels the run within 20 s | `:499` | a device that asks its person is not one for an unattended read |
| The page's own Disconnect ends the session | after the stream; `clickThrough`: a real click for 10 s, then the click dispatched on the button itself, for Connect too | a `<video>` session's `painted_by` rides the record that closes its attempt, and the device closes its peer. A snackbar over the button held a plain click until the test's timeout: no Disconnect, no summary line (#5077) |
| No input, no screenshot unless asked | `RC_CLASS_INPUT=1`, `RC_CLASS_SHOT=1` | the device's screen may be somebody's |
| Analytics requests are aborted | the context's route | a test session is never counted (FR-102) |

**The environment.** The spec skips unless the first four are set:

| Key | What |
|---|---|
| `E2E_BASE_URL` or `VMTEST_SERVER` | the web app's origin |
| `E2E_VMTEST_TENANT_ID` or `VMTEST_TENANT_ID` | the org the device is in |
| `E2E_VMTEST_EMAIL` or `VMTEST_ADMIN_EMAIL`, and `E2E_VMTEST_PASSWORD` or `VMTEST_ADMIN_PASSWORD` | the viewer's sign-in |
| `RC_CLASS_AGENT_ID` | the device, 24 hex |
| `RC_CLASS_LABEL` | the class as the log names it, for example "Edge on Windows" |
| `RC_CLASS_SECONDS` | how long the session streams; 120 by default |
| `RC_CLASS_FPS` | 60, 120 or 144: the viewer's stored pick (`roomler-rc-fps`, `ui/src/composables/frameRate.ts:30`) before the page runs; unset leaves the default, 60 |
| `RC_CLASS_OUT` | a file the summary is appended to, one JSON line a session (`:618`), before the assertions, so a failed session is still counted |
| `RC_CLASS_STOP` | a file whose appearance ends the session early through the page's own Disconnect, read every 10 s while it streams (`:526`) and every second while it connects (`:491`): a session still connecting closes its page, writes `connect_error: 'stopped'` and ends |
| `RC_CLASS_LIVE` | how many of the rig's sessions were still live on the device when this one started (`rc-rig.cjs --overlap-s`); above 0, the line says `overlapped: true` (`:99`) |
| `RC_CLASS_CODEC` | a Codec-picker value stored for the device before the page runs (`roomler-rc-codec.v1:<device>`), such as `vp9-444` or `vp9-420`, to read one pump (R8 part 2's RED, #5004); unset leaves the one rank to pick, as gate 1 reads it |
| `RC_CLASS_RESIZE` | seconds between two viewport sizes, 1600×900 and 1100×620, while the session streams: each moves the viewer's Fit target, so the device re-sizes its encoder (#5004's dims change). A resize stores Fit for the device and turns display-match off first (`:346`): the viewer's default resolution is `original`, which no viewport moves, so without it a resize moves no encoder (R8 part 2's RED). The summary lists each move's time (`resizes`) and every `stopped` an `rc:media-plan` carried (`media_stopped`) |
| `RC_CLASS_FIT` | `1`: Fit and display-match off, as under a resize, without one (`:118`); the summary says `fit` |
| `RC_CLASS_FORCE_CHROMA` | `yuv420` or `yuv444`: this viewer's VP9 4:4:4 `rc:session.request` asks that chroma (`chroma_pref`) whatever the hello lists, by rewriting the outgoing request (`:365`). The page's own rank never asks a cell the device does not advertise, so a denied cell is reached only this way (R8 part 2's RED). The summary lists each rewrite (`forced_chroma`) and what the page says to its user, as text, never a screenshot (`page_text`, `:558`) |

Run one project at a time, under Node (bun trips over a `.ts` config), with Playwright's browsers in a
folder of their own (`PLAYWRIGHT_BROWSERS_PATH`), so a run never updates another viewer's browsers.
`firefox` needs `npx playwright install firefox`; the other three drive the browsers installed on the
machine.

### 2.3 Gate 1's first read, 2026-12-15

One session per class, both switches unset (asserted before Connect), headless, no input, to the lab's
Windows guest (a VM with no GPU) on agent 0.4.248 (#4989, the AC2 comment):

| Class | Browser | Record: outcome, rank, `painted_by`, pick | ttff | Carrier | fps, 10 s samples |
|---|---|---|---|---|---|
| Chrome and Edge on Windows | Edge 158 | `first_frame`, `one`, `dc`, `dc:vp9:yuv444` | 1,674 ms | direct | 12-14 |
| Firefox on Windows, with H.264 on RTP | Firefox 160.0.1 | `first_frame`, `one`, `dc`, `dc:vp9:yuv444` | 3,484 ms | direct | 13-14 |
| Firefox on Windows, without | Firefox 153.0 | `first_frame`, `one`, `dc`, `dc:vp9:yuv444` | 3,727 ms | relay | 12-15 |

`painted_by` read `transform` in none of the three. **What it does not show:** the guest has software cells
only, so every class got VP9 4:4:4 over the data channel and the rank's real choices (Firefox to AV1 or
H.264, Edge to HEVC or AV1) were not exercised; a host with hardware cells would. The viewer box ran busy
with other work, so the ttff column carries that load.

### 2.4 A viewer that sets the device's rate

> This section's anchors read at master `a3a98fc04e`.

> [!WARNING]
> An automated viewer can be the slowest stage of the session. When it is, the device paces itself to the
> viewer's decode, and nothing upstream of it, the data channel included, is ever loaded. A sender-side pair
> read through such a viewer measures the viewer, not the arm.

**Where it was seen.** R7's D27 pair on the lab Mac, 2026-12-16 (FR-167 §8, #4985). One headless Edge on the dev
box, driven by Playwright with no extra switches (Playwright adds `--enable-unsafe-swiftshader` and no
`--disable-gpu`), watched VideoToolbox H.264 over the data channel through the control's relay:

| Read, per 10 min round | R2 (on) | R3 (off) | R4 (on) |
|---|---|---|---|
| The viewer box's load, mean | 68 % | 80 % | 57 % |
| The viewer's decode-time histogram (`viewer_dec_ms`) | all in 512-1023 ms | all in 512-1023 ms | all in 512-1023 ms |
| Windows the device classed `viewer-late` | 97 % | 98 % | 96 % |
| The viewer's DC arrival gaps over 200 ms, share of the round | 2.0 % | 2.1 % | 1.7 % |
| Frames sent per second, against a 30 fps target | 10.65 | 10.59 | 10.66 |
| Σ`send_wait` | 286 ms | 334 ms | 284 ms |

- The bytes arrived on time. The time went to decode, and it did not move with the box's load.
- `struggling` held in 1,925 of the 1,926 reports across the three rounds.
- The device's `viewer-late` class means the browser's own share is at least `VIEWER_SLACK_MS` (100 ms) over its floor, or that it reports `struggling` (`agents/roomlerd/src/encode/pipe_state.rs:35`, `:65`, `:214`).
- `viewer_dec_ms` is a log-2 ms histogram, so bucket 10 is 512-1023 ms (`agents/roomlerd/src/media_window.rs:77`). The device logs it from the viewer's report (`agents/roomlerd/src/peer.rs:10882`).

**What `viewer_decoder_hw = true` does not prove.** The flag is `VideoDecoder.isConfigSupported` asked with
`hardwareAcceleration: 'prefer-hardware'` (`decoderIsHardware`, `ui/src/workers/rc-media-window.ts:97-111`): the
browser says it could decode in hardware, not that it did. A headless browser's launch flags cannot settle
that either. Only the decode times can.

**The bar a viewer meets before a sender-side pair counts.** Checked in the smoke round, before any round is read:

| Gate | Bar | Read from |
|---|---|---|
| Decode keeps up | `viewer_dec_ms` counts in buckets of 32 ms or less, under the frame interval at 30 fps | the device's heartbeat lines |
| The viewer is not the limiter | `viewer-late` under 10 % of moving windows | the heartbeat's `pipe` |
| The device runs at its target | frames sent per second at the session's target rate | the heartbeat's `frames_sent` |

A headless Edge that fails it is not a valid viewer for that read, whatever its load. Whether hardware decode
in headless Edge can pass is unknown from its flags; a headed Chrome on a GPU box did keep up in R7's RED, whose
windows read `overproduced`, the pump and not the viewer setting the pace. A viewer that passes is necessary, not
sufficient: a pair that needs the pipe loaded also needs a cell whose pump outruns its drain (FR-167 §8).

A harness trap from the same night: the viewer harness's consent check matched the page's transient
"allow the connection" label (`ui/src/composables/useRemoteControl.ts:932`), which a slow box shows for a moment
while the device's grant is in flight, and aborted a round the device had already allowed. Match the consent
phase, not the label's text.

## 3. The pair harness: `scripts/rc-pair.cjs`

```
node scripts/rc-pair.cjs <phase> <switch> <FROM..TO> --host HEX (--api ORIGIN|env [--tenant HEX] [--save FILE] | --rows FILE...) [--load TEXT] [--json]
node scripts/rc-pair.cjs --hours <FROM..TO> --host HEX [--switch S] [--rig DIR/sessions.ndjson] (source as above)
node scripts/rc-pair.cjs --phases
node scripts/rc-pair.cjs --self-test
```

It measures. It decides nothing: a phase's flip and its delete stay with their FR's gates.

### 3.1 FR-135 §14, rule by rule

| §14 says | The harness | Where |
|---|---|---|
| One host | one agent id; lines of another agent are dropped and counted | `fold`, `scripts/rc-pair.cjs:421` |
| One build | every heartbeat's `agent_version` is one; two builds in the window is no pair | `readPair`, `:594` |
| One window | `FROM..TO` in UTC with a date; nothing outside it is read | `fold` |
| One load | invisible in the logs: `--load TEXT` is printed with the result | — |
| Off and on, alternating, two rounds or more of each | a round is a **run** of consecutive sessions on one arm, so a drop and a reconnect inside a round stay one round; runs alternate by construction | `runsOf`, `:496` |
| The arm: off by `rc_media_legacy`, on by `rc_media_canary` | the heartbeat's own field (`capture_wait`, `capture_stage`; R8's `encode_stage`, absent = off, `ABSENT_OFF`), or the per-session paths line (`media_paths.rs:345`): a canary entry not refused is on; a legacy entry, listed or implied, is off; a session neither key decided the path for ran its build's default (`new_by_default`, `media_paths.rs:204`): off, or on from the release that flipped it (`defaultOnFrom` in `PHASES`; R7's `dc_sink` from 0.4.253, FR-167 D38). A held entry (`dc_sink:crashed`) is that default too | `fold`; `FIELD_ARMS`, `:691` |
| The statistic | p50 and p90 for a time; p50 and p5 for a delivered rate; the mean for a rate; freezes per 10 min of moving windows direct and per 5 min relayed; every reading when an arm has fewer than ten | `METRICS`, `:86` |
| The change | after minus before, and that over before in %; no ratio when before is 0; each metric says which direction is better | `readPair` |
| The spread | each round's own statistic; a change no larger than the larger arm's round-to-round range is "inside spread: no gain" | `readPair` |
| Attribution | R17's switch on is not its path taken: where the path logs its own line (with no session id), the lines are counted by form and printed beside the pair | `PHASES`, `:151` (`effects`) |
| A metric whose meaning changed between its reads is no pair | the metric's change is not read, and says why | `:653` |

**A moving window** is one whose real frame rate, (frames encoded − keepalive frames) ÷ the window, is 5
or more (FR-135 §13's R0 week read, 2026-11-14). `frames_*` and `viewer_freezes` are cumulative within a
session, so a window is the difference of two consecutive heartbeats of one session, and a session's first
heartbeat has none (`windowOf`, `:516`).

**The carrier** comes from the session's carrier line (`session_carrier.rs:947`), by its exact words
(`as_str`, `session_carrier.rs:177`): `direct` and `overlay_direct` count per 10 min, `turn`, `turn_local`,
`overlay_turn`, `derp` and `org_relay` per 5 min (`CARRIER_DIRECT`, `:546`). Never a pattern:
`overlay_direct` holds "direct" and `overlay_turn` holds "turn". The self-test fails on a word the daemon
logs that is in neither set.

### 3.2 The phases it reads

`--phases` prints the registry (`PHASES`, `:151`). A phase's `<switch>` must be its own, so a typo never
reads another path's arm.

| Phase | Switch | Arm from | Metrics | Also owed, off the logs |
|---|---|---|---|---|
| R4a, the capture wait (#3275) | `capture_wait` | the heartbeat field | capture asks per 30 s, encode ms, real fps, freezes | L4 on FR-98 cells 3 and 4 |
| R4b, the capture stage (#4782) | `capture_stage` | the heartbeat field | real fps, capture ms, encode ms, freezes | L4 on cells 3 and 4; N10 and L4 on `hevc_qsv` 1080p at 60 |
| R17 PR 2 (#4836) | `copy_readback` | the paths line | readback ms, real fps, encode ms; its own line counted by `form` | the Radeon's 3D engine by process |
| R17 PR 3 (#4851) | `cross_adapter` | the paths line | real fps, encode ms, freezes; its lines counted by `class` and `form` | roomlerd's share of the panel GPU's 3D engine; the NVIDIA card's P-state and link |
| R5 (not built) | `zero_copy_shared` | the paths line | capture asks, encode ms, real fps | a reopen across a lock edge |
| **R7, DcSink (#4994)** | `dc_sink`, new by default since FR-167 D38 | the paths line, else the build's default | real fps, and `send_wait` and the viewer age **flagged, not read** | **its pair is FR-167 D27's**, below |
| R8 part 1 (#5003, built, off) | `encode_stage` | the heartbeat's own `encode_stage`; a heartbeat without it is off (the old loop, and a session refused at its start under a canary entry: review M1) | encode ms, real fps, freezes | VP9's rebuild stall at a dims change; N16's summary |
| R12 (not built) | `high_refresh` | the paths line | real fps, encode ms | L4 at 120 and 144; the delivered rate against the granted |

**R7 is read by D27, not by this harness.** R7 moves the frame's stamp on purpose: on `dc_sink`,
`send_wait` and `viewer_age_ms` hold the queue wait, and the old arm's leave out its wait at the mutex. So
a plain before and after of them compares two different spans, and FR-135 §14 calls that no pair. FR-167
D27 (§5.1) fixed R7's pair before any GREEN: two claims (the share of the sender-side wait outside
`send_wait`, from `dc_lock_ms`'s buckets and the STALL lines; a window's time at the mutex) and four reads of
what the user sees (the viewer age corrected by the old arm's mutex wait, delivered fps as a mean, stall
episodes, `frames_dropped_backpressure`). For R7 the harness prints the rounds, which D27's setup needs
(off, on, off, on, two or more of each, one host and build), and the real fps; its verdict always says it is
not R7's pair (`:626`), and the two moved metrics say why (`:653`).

⚠️ **R7's arms since FR-167 D38.** `dc_sink` is new by default, so an OFF round is
`rc_media_legacy=dc_sink`, and an ON round is no key at all; clearing `rc_media_canary` no longer
gives the old path. An ON round then logs no paths line: its proof is the pump's own
`FR-135 R7 — dc_sink` line. The harness reads such a round by its build's version (`defaultOnFrom`),
so a session on a CI build made before the release number moves reads as that release's default: read
its own line instead. The self-test holds the registry to `Rules::THIS_BUILD`, so a later flip that
forgets it fails there.

### 3.3 Where the lines come from

| Source | What it reads | Its limit |
|---|---|---|
| `--api ORIGIN` or `--api env` | `GET /api/tenant/<tid>/agent/<aid>/logs?limit=500` (`list_for_agent`, `crates/modules/fleet/src/agent_log.rs:249`; `MANAGE_AGENTS`). `env` takes the origin from `RC_PAIR_API` or `VMTEST_SERVER`, so a key file's value never reaches argv. The bearer is `RC_PAIR_TOKEN`, or a sign-in with `RC_PAIR_EMAIL` and `RC_PAIR_PASSWORD` (or the `VMTEST_ADMIN_*` pair); the org is `--tenant`, `RC_PAIR_TENANT` or `VMTEST_TENANT_ID` | the **newest 500 batches** and no paging (the clamp, `agent_log.rs:262`), about 40 minutes of one session's uploads; 7 days' retention |
| `--save FILE` with `--api` | adds the lines the API answered to an NDJSON file, one copy of each line, and reads the pair from all of them | read after each round: a window longer than the API's reach is assembled read by read |
| `--rows FILE...` | saved lines, the API's own JSON answer, or raw `agent_logs` rows as mongosh prints them (EJSON: `$oid`, `$date`, `$numberLong`) | offline; reads what the file holds |

Each request prints its time and HTTP status to stderr (the logs read also its batch count and the agent
id's last six), never the bearer or a whole id, so a read made under a grant reports itself. One logs
request a run, no retry. A session's `remote_sessions.video.moving_s` (`crates/remote_control/src/models.rs:6694`)
is served by no API, so the harness counts moving windows from the heartbeats instead.

### 3.4 What it prints, and its exit codes

A pair's text output: the phase, host and window; the builds; the sessions in time order with their arm;
the rounds with each session's carrier and where its arm came from; a table of each metric's before,
after, change, %, better direction, spread and verdict; what else the pair owes; and a last line,
`VERDICT: a pair by FR-135 §14's method` or `VERDICT: NOT a pair:` with every reason. `--json` prints the
same as one object.

| Exit | Means |
|---|---|
| 0 | a pair by §14's method (or `--hours`, `--connects`, `--phases`, `--self-test` done) |
| 3 | read, and not a pair: the reasons are printed |
| 2 | a usage error: an unknown phase, a switch that is not the phase's, a host that is not 24 hex, a window without a date |
| 1 | a read failed: the sign-in or the logs request answered an error |

### 3.5 Moving hours

`--hours FROM..TO` sums a window's moving windows by session: each session's moving seconds against its
session seconds, its build, pump and carrier, its arm of `--switch` where given, and, with `--rig`, the
`painted_by` and rank from the rig's own log, joined by the session id's last six (`readHours`, `:702`;
`readRigLog`, `:803`). It prints the moving hours in all, the rig's share, and by arm, each summed by session
and on the clock (§4.2).

**A VP9 4:4:4 session's hours are an upper bound.** The FFmpeg DC heartbeat (`peer.rs:10775`) carries
`frames_keepalive` (`peer.rs:10734`), so its real fps leaves out the frames a still screen re-sends. The
VP9 4:4:4 heartbeat (`peer.rs:5573`) carries none, so a still desktop on that pump reads moving at its
keepalive rate: on the lab's Windows guest an idle session read every one of 198 windows as moving, at
about 13 fps. The harness says so whenever a VP9 session is in the window.

### 3.6 The self-test

`node scripts/rc-pair.cjs --self-test` (`:996`) runs every rule above on fixtures: four alternating sessions
read as a pair, two builds and one round of an arm do not, a reconnect stays inside its round, a session
with no arm is left out with a note, the paths line's arms, R7's verdict, the window's edges, the carrier
sets, EJSON values and the API's shape. Run from a checkout, it also reads the Rust source: every message
and field the harness reads must still be logged there, or a rename would read as "no reading", silently.
It ends `self-test: all ok`, or names each failure and exits 1. `node scripts/rc-rig.cjs --self-test`
(`scripts/rc-rig.cjs:302`) checks the rig's arguments and its lease, then runs a rig of fake runners
(`fakeRunner`, `:273`) on a schedule of seconds and signals it while a successor is pending: it must exit in
seconds, with no third session. CI runs both self-tests on every PR (job `rc-rig-self-tests` of
`.github/workflows/ci.yml`).

### 3.7 Its first real read, 2026-12-15

One logs read of the lab's Windows guest after the class sessions (R4a's switch, 04:00-04:25Z): four sessions
on agent 0.4.248, every one with `capture_wait` off, so one arm, and the harness said NOT a pair, as it
should. The daemon's real fps p50 per session read 13.1 to 13.5, against the viewer's own 10 s samples of 12
to 14 in the same sessions: two instruments, one at each end, agree. Encode p50 was about 3 ms.

### 3.8 The first-attempt rate (#5012)

> This section's anchors read at master `1e3bfbc2d`, and this lane's files as #5018 leaves them.

In #5012, one Connect to a 0.4.248 agent took two RC sessions and 16.6 s, because its first attempt never
nominated an ICE pair and the viewer's 15 s bound (`RC_SIGNALING_TIMEOUT_MS`,
`ui/src/composables/useRemoteControl.ts:305`) gave it up and asked for a new session. How often that happens
is a count over many Connects, and the rig makes many. So every session the spec runs records, per Connect:

| Field (`connect` in the rig's log) | Read from | Means |
|---|---|---|
| `click_to_connected_ms` | the spec's own clock, from the Connect click to the strip's `connected`, which is the peer connection's `connected` (ICE and DTLS, `useRemoteControl.ts:10886`), before the first frame | what the person waits for the link; the picture can come later |
| `attempts` | the `attempt` of the Connect's record that painted (`rcConnectTiming.ts:93`: 1-based within one Connect), and never fewer than the distinct sessions given up before it plus one: the page renumbers from 1 when it resets its counter inside a Connect (media waiting, a capture notice) | each attempt asks for an RC session of its own, so 2 = a second session |
| `attempts_inferred` | set when no painting record arrived: the attempt after the last one given up is taken | a softer count |
| `sessions_seen` | the distinct session ids on the Connect's records | an attempt that stalled at `requesting` has none |
| `gave_up` | each earlier attempt's `outcome`, `stalled_at`, `error_code`, session: a record of another session that arrived before the painting one, or numbered below it | where the first attempt died (`abandoned` at the 15 s bound, `retried`); printed `outcome:error_code@stalled_at`, so an `agent_busy` shows |
| `after_drop_records` | records with `after_drop`: reconnects after a drop | not the Connect's first attempt, kept apart |
| `overlapped` (on the line, beside `connect`) | `RC_CLASS_LIVE` above 0: the rig started this session while another was live (§4.2) | a warm device: a row of its own, never the rate |

`connectOf` (`ui/e2e/rc-browser-class.spec.ts:134`) builds it. A Connect that never reaches `connected`
(90 s, or a consent prompt) writes its line too, with `connected: null` and `connect_error`
(`logFailedConnect`, `:377`), so a hard failure is counted rather than lost. One the rig's own stop ended
while it connected says `connect_error: 'stopped'`; it tells nothing of the device, so the rate leaves it
out and counts it. The loop does not read the page's error text, so a refusal (`agent_busy`,
`consent_denied`) waits out the 90 s; its code is in `gave_up`.

```
node scripts/rc-pair.cjs --connects DIR/sessions.ndjson [--window FROM..TO] [--json]
```

`--connects` takes every argument up to the next option as a file, so the window is given only as
`--window`.

reads only the rig's log, with no host and no sign-in, and prints per device, build and browser: the
Connects, how many connected on the first attempt, how many needed a second session or more, how many never
connected, and the click-to-connected p50, p90 and max, then each retried or failed Connect with what its
earlier attempts recorded, and a last line `k of N needed a second session` (`readRigConnects`,
`scripts/rc-pair.cjs:823`; `connectRate`, `:874`; `printConnects`, `:904`). The `inferred` count beside a
second session counts only the retried Connects whose attempts were inferred. Overlapped Connects get rows
of their own, marked `overlapped`, and stay out of that last line: they met a device that held a live
session already. `--hours … --rig FILE` prints the
same table for the Connects that started in its window. The rate is data only: what the viewer should do
instead of a 15 s give-up is #5012's design question, not the rig's.

## 4. The rig: scheduled moving sessions

### 4.1 Why the motion has to be on the screen

A session whose screen does not change reads still on every arm, so it adds nothing to a moving-hours count
or to a pair's moving windows. A moving pointer is not enough:

- WGC bakes the cursor into the frame only under `ROOMLERD_WGC_CURSOR=1` (`capture/wgc_backend.rs:182`);
- DXGI duplication leaves the hardware cursor out of the frame;
- on X11, a pointer moving over a still desktop damages nothing.

So keep busy (FR-92) is not a motion source. The motion page is: `ui/e2e/rc-rig-motion.html`, opened full
screen on the device being read, repaints every animation frame with scrolling colour bars, a bouncing block
and a frame count, so no two frames share their content.

| Query | Default | What |
|---|---|---|
| `?hz=N` | every frame the browser draws | repaint at most N times a second |
| `?area=F` | 1 | animate this fraction of the screen's height, 0.1 to 1 |
| `?minutes=M` | 60 | stop after M minutes, so a forgotten window does not keep a host busy. A run longer than an hour passes it (at most 1440), or its screen goes still after the first hour |

The title shows the paint rate reached, every 2 s. On the viewer box, headless, it painted about 219 Hz
uncapped and 29.7 Hz under `?hz=30`.

### 4.2 The scheduler

```mermaid
stateDiagram-v2
    [*] --> Check
    Check --> Stopped: STOP file, max sessions, --until, two failures in a row, lease not ours
    Check --> Session: all clear
    Session --> Gap: the spec ends (its exit code counted)
    Session --> Session: overlapped, the successor starts --overlap-s before the end
    Gap --> Check: gap over (STOP read every 10 s)
    Gap --> Stopped: STOP file
    Session --> Stopped: SIGINT / SIGTERM writes STOP, the spec disconnects within 10 s, a pending successor is dropped
    Stopped --> [*]
```

`scripts/rc-rig.cjs` runs the spec's sessions one after another, each `--session-min` long (50 by default)
with a `--gap-min` gap (10), with the viewer's fps pinned (`--fps`, 60 by default, so no stored pick asks a
host above it). It writes `rig.log` (an event a line), `sessions.ndjson` (the spec's summary, a line a
session) and a log per session into `--log DIR`.

| Stop | How | Where |
|---|---|---|
| `DIR/STOP` exists | read before each session and every 10 s of a gap; inside a session the spec reads it (`RC_CLASS_STOP`) and ends with the page's Disconnect | `scripts/rc-rig.cjs:210` |
| `--until` | no session starts that would end after it | `main`, `:122` |
| `--max-sessions N` | after N sessions | `main` |
| Two failed sessions in a row | a device that refuses is not asked again and again | `:189` |
| The lease | a session starts only while the newest live claim is `--who`'s and covers the session's planned end, with 2 minutes to spare | `leaseHolder`, `:94` |
| SIGINT or SIGTERM | writes the STOP file, so the running session ends by its own Disconnect, and drops a pending successor (`stop`, `:150`), so the rig exits when its runners do; only a runner still alive a minute later is killed | `onSignal`, `:156` |
| A second SIGINT or SIGTERM | kills the runners at once | `onSignal`, `:158` |

A stop never kills the viewer first: a viewer killed outright can leave its browser behind and the session
open on the device. The STOP file then stays, so the rig does not start again until someone removes it.

**Overlapped sessions, for a device that locks** (anchors at master `1e3bfbc2d`, and this lane's files as
#5018 leaves them). A Windows service install is written with `lock_on_end = auto`
(`agents/roomlerd/src/lock_on_end.rs:5`), which locks the computer when its LAST live session ends if any
session since the last lock started on a locked screen or one nobody had touched for 5 minutes (`wants_lock`,
`lock_on_end.rs:56`; the decisions are OR-ed, `ended`, `:378`). On an unattended lab guest that is
every session, so with gaps each unlock lasts one session, and a locked screen shows no motion. The rig's
answer changes nothing on the device: `--overlap-s 60 --gap-min 0` starts each session 60 s before the one
running is due to end (`successor`, `scripts/rc-rig.cjs:219`), so the device always has a live session until
the rig stops, and locks once, at the end. A session that ends early starts its successor at once
(`:240`). The successor's timer is unref'd and a stop drops it, so it never holds the rig alive.

The overlap's conditions, checked where the rig can check them (`parseArgs`, `:80-85`):

| Condition | Why |
|---|---|
| `--gap-min 0` | the sessions overlap, they leave no gap |
| `--overlap-s` 30 s or more, and more than the successor's sign-in-to-live time plus one 15 s retry | a successor not yet live when its predecessor ends leaves the device without a session: it locks, and the next Connect meets "That device is locked" |
| a session at least `2 × overlap + 300 s` | a runner lives its session plus up to 2 minutes to connect and 15 s to end: a shorter session puts three on the device at once |
| the device's `rc_max_sessions` at 2 or more (2 by default, `crates/agent-core/src/config.rs:1784-1791`), and no org sessions-at-once cap | two sessions are live at every boundary: at a cap of 1 every successor reads as never connected. The rig cannot read either, so it is the operator's to know |

An overlapped session runs on a warm device. A DC successor joins the live session's capture and encoder as
a follower (`media_share.rs:13-16`), and a retry inside its Connect can meet `agent_busy` while an abandoned
attempt still holds the second slot. So the rig passes `RC_CLASS_LIVE` (`scripts/rc-rig.cjs:204`), the spec
marks the line `overlapped`, and the first-attempt rate keeps those Connects apart (§3.8).

| Mode | Sessions | When the device locks (`auto`, unattended) | Moving hours |
|---|---|---|---|
| gaps (`--gap-min 10`) | one at a time | at every session's end | each session's own |
| overlapped (`--overlap-s 60 --gap-min 0`) | two side by side for about 60 s | once, when the rig stops | the overlap counted once (below) |

`rc-pair.cjs --hours` prints the moving hours twice: summed by session, and on the clock, where the moving
windows of overlapping sessions count each instant once (`unionSeconds`, `scripts/rc-pair.cjs:773`;
`moving_h_wall`, `:762`), and by arm on the clock too (`moving_h_by_arm_wall`, `:764`). An overlapped rig's
count is the clock's. The sums count an overlap twice only where both sessions log heartbeats: a `<video>`
session, or `shared_encoder` off. A DC follower runs no pump of its own and logs none, so with the shared
encoder on (the default) the two figures differ little.

**The lease file** holds one claim a line, `<from> – <until> · <who> · <what>` in UTC, and
`released <UTC> · <who>`. A claim that does not cover the present changes nothing, so a reservation for later
does not hold the host now. A shared host runs the rig only under it.

### 4.3 The accounting

The moving hours are the daemon's, never the rig's own count. After a run:

```
node scripts/rc-pair.cjs --hours FROM..TO --host HEX --api env --save FILE --rig DIR/sessions.ndjson
```

Since the logs API answers its newest 500 batches only, a day's run is read with `--save` every 40 minutes
or so of streaming, or after each session, and the file accumulates the day.

### 4.4 Twenty moving hours a day: the plan

FR-167 D21 lets forced sessions supply any part of a delete gate's 20 moving hours. The rig's plan for
that, to run on the lab hosts once the release lab has them free:

| Choice | Plan | Why |
|---|---|---|
| Hosts | the lab's Windows and Linux guests | lab hosts, no person's screen |
| The viewer | on the device itself where it can be (a self-session), else a viewer box that is not the operator's | no viewer loads a daily driver |
| The motion | the motion page full screen in the device's session: on Windows by a scheduled task in the user's session, on Linux inside the session; `?hz=30&area=0.5` on a host with no GPU; always `&minutes=1440`, since the page stops itself after 60 minutes (on 2026-12-16 both lab hosts went still an hour into the run) | the capture must see motion; a software encoder must keep up |
| Sessions | 50 minutes; on a host whose `lock_on_end` is `auto` (the lab's Windows guest), overlapped by 60 s with no gap (`--overlap-s 60 --gap-min 0`, its conditions in §4.2), elsewhere a 10-minute gap | about 20 hours a day per host when the whole session moves; an unattended Windows guest locks at every session's end otherwise |
| Rate | `--fps 60` | no session above 60 fps where a lane's read needs the host's first higher-rate session |
| Yielding | `DIR/STOP`, or the lease | the release lab and the sittings come first |
| The count | `rc-pair --hours` with `--rig`, read by the server's own path, beside each session's `fps_samples` in `sessions.ndjson` (one every 10 s) | the daemon's moving windows, not the rig's clock; the viewer's samples show the screen really moved, since a VP9 4:4:4 session can read a still screen as moving (`rc-pair`'s note) |

## 5. The remote-config opt-in (D17)

FR-167 D17 and D21 want more devices opted in to remote config, each by its owner at the device, so that a
pushed `rc_media_legacy` or `rc_media_canary` reaches them. What that takes, from the source:

| Road | Takes effect | Anchor |
|---|---|---|
| `roomler config set remote_config_enabled true` at the device (`sudo` on a Linux root daemon, which writes `/etc/roomler/config.toml`) | **at once**: the key is live | `crates/agent-core/src/config_surface.rs:431`; the set re-seeds the live gate (`localapi_state.rs:1742`); each push reads it live (`signaling.rs:7024`) |
| The desktop companion's toggle | at once | the same LocalAPI call |
| A hand edit of `config.toml` | at the next daemon start only: the file is read at start (`app.rs:5133`) and not watched | — |
| `roomler config set remote_config_enabled false` | at once: the owner's revocation is never the slower path | as the first row |

- **It is never pushable.** `remote_config_enabled` is outside `DesiredConfig`'s allowlist, and a test
  fails the build if it is added (`crates/remote_control/src/models.rs:10853`). Opting in delegates gate 4
  ([remote-config.md](remote-config.md) §2): the control plane may then switch `exec_enabled`, `ssh_enabled`
  and the rest of the allowlist on that device, which is why D17 leaves it to each owner.
- **A fresh Linux enrollment writes the key off, explicitly;** `roomler config set` overrides it live.
- **The state is learned only from a push's report.** The server never hears the opt-in on its own: a
  push answers `applied` or `noop` from a device that has opted in, and `not_opted_in` from one that has not
  (`ConfigOutcome`, `models.rs:3542`). The admin view's `remote_config` (`crates/modules/fleet/src/agent.rs:1506`)
  exists only for a device that was pushed, and is as old as its last report. A device's own listing,
  `roomler devices` (`DeviceRowLite`, `crates/localapi/src/devices.rs:75`), carries no `remote_config`, so it
  cannot say. A no-op push of a row's current keys proves an opt-in without changing anything, but
  `PUT …/desired-config` is a full replace: it must resend every managed key.

## 6. Code map

| File | What to look for |
|---|---|
| `ui/e2e/rc-browser-class.spec.ts` | the session: `UNSET_KEYS`, `signIn`, `deviceRow`, `viewerFps`, `codecPill`, `connectOf`, `logFailedConnect`, `stoppedEarly`, the summary line (`RC_CLASS_OUT`), the stop (`RC_CLASS_STOP`), `OVERLAPPED` (`RC_CLASS_LIVE`) |
| `ui/playwright.browser-class.config.ts` | the four projects: `msedge`, `chrome`, `moz-firefox`, `firefox` |
| `scripts/rc-pair.cjs` | the instrument lines (`HB_FFMPEG`, `HB_VP9`, `PATHS_LINE`, `CARRIER_LINE`), `METRICS`, `PHASES` (`pairBy`, `meaningChanged`), `fold`, `runsOf`, `windowOf`, `CARRIER_DIRECT`, `CARRIER_RELAYED`, `readPair`, `readHours`, `unionSeconds`, `readRigLog`, `readRigConnects`, `connectRate`, `printConnects`, `fetchApi`, `readSource`, `selfTest`, `main` |
| `scripts/rc-rig.cjs` | `parseArgs` (the overlap's conditions), `leaseHolder`, `main`, `stop` (drops a pending successor), `onSignal`, `successor` (`--overlap-s`), `RC_CLASS_LIVE`, `playwrightRunner`, `selfTest` and `fakeRunner` |
| `ui/e2e/rc-rig-motion.html` | the query (`hz`, `area`, `minutes`), `draw` |
| `agents/roomlerd/src/peer.rs` | the two heartbeats the harness reads, and `frames_keepalive` on the FFmpeg one |
| `agents/roomlerd/src/media_paths.rs` | the per-session paths line; `THIS_BUILD`, `new_by_default` |
| `agents/roomlerd/src/session_carrier.rs` | the carrier line; `as_str`, the words the carrier sets mirror |
| `crates/modules/fleet/src/agent_log.rs` | `list_for_agent`, the logs API the harness reads |
| `ui/src/composables/rcConnectTimingUpload.ts` | `uaFamily`, `painted_by`: the record the spec reads |
