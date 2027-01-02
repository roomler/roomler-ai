# The remote-desktop media path: what FR-135 built

> **Scope.** The parts of the remote-desktop media path that [FR-135](fr/FR-135-one-rc-media-pipeline.md)
> (#3293) built between 2026-11-02 and its close on 2026-12-13: what each one does, where it
> lives, the PR and release that shipped it, the switch that sends it back, and its default.
> Then what FR-135 measured, and what [FR-167](fr/FR-167-rc-media-pipeline-finished.md) (#4958)
> and [FR-170](fr/FR-170-rc-media-pipeline-one-loop.md) (#5157) finish.
>
> This doc is the map. The detail stays where it was written:
> [`remote-control.md`](remote-control.md) §5.1g, §5.1h and §11 for the agent's pumps and the
> viewer, [`encoders.md`](encoders.md) for the cell table and the `gpu-cross` and `gpu-shared` proofs,
> [`remote-config.md`](remote-config.md) §6 for the pushed switch, and [`testing.md`](testing.md)
> for the L4 bench. The spec is the record of the decisions and the evidence.
>
> Anchors read at master `caad3c90e`. A `.rs` path with no directory is under `agents/roomlerd/src/`.

---

## 1. The path today, in one picture

FR-135 did not replace the media path. It added the instruments, the plan a session reports,
the capture's two new forms and the viewer's one worker and one rank, each **beside** the code
it will replace and behind a switch, so that a before and an after can still be read on one
build. The three pumps are all still there; one encode loop, one table that drives the open,
and the deletes of those pumps are FR-170's.

```mermaid
flowchart LR
    subgraph host["Host: roomlerd, one session"]
        direction TB
        CAP["Capture: the platform's backend<br/>DXGI, WGC, GDI, scrap, ..."]
        XAD["SYSTEM arm, AMD panel + NVIDIA<br/>copy_readback, cross_adapter (R17)"]
        STG["Capture stage, a thread of its own<br/>capture_stage (R4b), on capture_wait (R4a)"]
        PUMP["Pumps: FFmpeg DC, VP9 4:4:4 DC, RTP<br/>encode, heartbeat, summary (R0)"]
        PLAN["rc:media-plan (R2)<br/>what the session got, and why"]
        HELLO["Probe and hello<br/>the cell table beside it, shadow only (R9)"]
    end
    subgraph viewer["Viewer: a browser tab"]
        direction TB
        RANK["One codec rank and decodes() (R13)"]
        PAGE["Page<br/>reads the plan, says why a page is black"]
        WK["rc-dc-worker (R3)<br/>frame order, recovery (R1), freezes (N11), clock (N9)"]
        PAINT["Paint"]
    end
    SRV[("Server<br/>remote_sessions, agent_logs")]

    CAP --> STG
    XAD --> STG
    STG --> PUMP
    HELLO -- "the hello, through the server" --> RANK
    RANK -- "the cell it asks for" --> PUMP
    PUMP -- "video DataChannel, P2P" --> WK
    PUMP -- "RTP track, P2P" --> PAINT
    WK --> PAINT
    WK -- "its window" --> PAGE
    PAGE -- "rc:decodestat, rc:viewer-hz" --> PUMP
    PLAN -- "control DataChannel" --> PAGE
    PUMP -- "rc:session.stats, heartbeats" --> SRV
    PAGE -- "rc.l4 records" --> SRV
```

The server sees the session's summary and the heartbeat lines, never a frame: the plan and
`rc:decodestat` ride the session's own control channel (`dc.send_text`, `media_plan.rs:487`),
and the pixels ride the peer connection.

**What was built, and how each part ships today.** An agent part rides the agent release named;
a viewer part reaches a browser with the server image named, or at the promote after its merge.

| Phase | What | PR | Release | Switch | Default |
|---|---|---|---|---|---|
| R0 | Each session names its cell and how long it moved; the viewer reports what its frames cost; the FFmpeg DC heartbeat carries the R0 fields; the two switch lists | #3543, #3546, #3549 | agent 0.4.205; server and viewer `hosted-20261107-2671b82` | `rc_media_legacy=stats` | on |
| R0, N2 | A session's plan names the rate its encoder opened at, so an `rc.l4` record carries `target_fps` | #3554 | agent 0.4.206 | none | on |
| R0, N9 | A decode worker reads the page's timestamps through one measured offset, and a relay hop inside that error counts as 0 | #3568, #3598 | viewer, `hosted-20261108-4297002`, `hosted-20261109-9192b6d` | `roomler-rc-clock-cal=0` | on |
| N11 | A freeze is a paint gap that the host's own framing does not explain | #3877 | viewer, `hosted-20261114-a89adc2` | none | on |
| R1 | A decode error recovers in place | #3294 | viewer, `hosted-20261102-b8c6d1b` | `roomler-rc-decode-recover=0` | on |
| R2 | `rc:media-plan` and `rc:viewer-hz` | #3298 | agent 0.4.198; viewer `hosted-20261102-be06c70` | `rc_media_legacy=media_plan`, or `ROOMLERD_MEDIA_PLAN=0` | on; the grant cap is off |
| SPC-46 | The SYSTEM-context arm reads its display's refresh rate | #3555 | agent 0.4.206 | none | on |
| R3 | One data-channel worker for every codec | #3552 | viewer, `hosted-20261107-00d2a3d` | `roomler-rc-dc-worker=1` moves the channel into it | the move is off (D18) |
| R9 | The hello's encoder fields derived from one cell table, held byte-identical | #3545 | agent 0.4.206 | none: derive only | on |
| R4a | The DataChannel pumps wait in the capture | #4545 | agent 0.4.240 | `capture_wait` | off |
| R4b | The FFmpeg DC pump captures on a stage of its own | #4782 | agent 0.4.246 | `capture_stage`, with `capture_wait` | off |
| R17 PR 1 | The `gpu-cross` proof | #4824 | agent 0.4.244 | runs where `cross_adapter` or `copy_readback` is on | off |
| R17 PR 2 | The SYSTEM arm reads back through the COPY queue | #4836 | agent 0.4.245 | `copy_readback` | off |
| R17 PR 3 | The SYSTEM arm's frames land on NVENC's adapter | #4851 | agent 0.4.246 | `cross_adapter`, with `zero_copy` on | off |
| R13 PR 1 | One codec rank over the device's cells, and one `decodes()` | #4901 | viewer, promoted 2026-12-09 | none since R13 PR 2 (#4943) deleted `roomler-rc-rank-legacy`; a rollback is the previous web image | on |
| R12 PR 1 (FR-167) | The rate above 25 M on the session's own ladder, VideoToolbox's low delay, and the plan's `new` (§12) | #5001 | the agent release after its merge | `high_refresh`, which stands on `capture_wait`, `capture_stage` and R7's `dc_sink` | off |
| R5 PR 1 (FR-167) | The `gpu-shared` proof: a child proves each cell's GPU input on a second device, once per process, and an encoder on that device needs it (§13) | #5000 | the next agent release | `zero_copy_shared`: the first session with it on asks for the proof (PR 2) | off |
| R5 PR 2 (FR-167) | A session's frames cross to device B on the capture thread, copied into B's own pool (D29), where the proof covers every proven cell of the panel's vendor (§13) | #5010 | the agent release after its merge | `zero_copy_shared`; its canary is `rc_media_canary=capture_wait,zero_copy_shared` | off |
| R12 PR 2 (FR-167) | The capture's pace above 60: the stage's cadence is the capture's one gate, its last 2 ms on a high-resolution timer, a Mac woken by its stream's delivery, and N18's marker in the lock frame in bench mode (§12) | #5011 | the agent release after its merge | `high_refresh`, as its first PR | off |
| D34 (FR-167) | One clock wherever a stage paces the capture, at every rate: R12's handover moves to a path of its own, which `high_refresh` stands on and brings; a capture opened for a stage's pace that reaches a pump's own loop is let go there (§12) | #5040 | the agent release after its merge | `one_clock`, which stands on `capture_wait` and `capture_stage` | off |
| D36 (FR-167) | A data channel's SCTP packet sized for the smallest relayed path: at most 1,188 B, counted as it marshals, so a full DATA packet crosses a 1,280 B IPv6 path through TURN (#5043; `docs/remote-control.md` §11.25) | #5043's fix PR | the agent release after its merge | `dc_packet`, which stands on nothing | on, after its lab canary on the PR's build |
| D37 (FR-167) | On a relayed path, R7's park also waits out the frame on the wire, so no frame waits encoded behind a slow send; nothing dropped, no key frame asked (§9) | this decision's PR (#4958's lead) | the agent release after its merge | `fresh_park`, which stands on `dc_sink` | off |
| D35a (FR-167) | The viewer's frame-rate cap paces the capture, instead of dropping whole frames after it. Each viewer's own reports step it as they arrive, and it finds a limit by trying (§12) | #5551's PR | the agent release after its merge | `viewer_pace`, which stands on nothing | off |

FR-148's P4b-6 (#4626, #4644) is not FR-135's, and it moved R1's rule (§4).

---

## 2. The switches: `rc_media_legacy` and `rc_media_canary`

Every agent phase is a **media path**: a name, a new code path beside the old one, and a
default. Two keys of the device's config move a session between the two, as lists of names
(FR-135 §7.1, built by R0a, #3543).

| Key | What a name in it does | Who can set it | Where it is read |
|---|---|---|---|
| `rc_media_legacy` | sends that path back to its OLD code, and every path that stands on it | the device (`roomler config set rc_media_legacy <names>`), or a push from the dashboard with `MANAGE_AGENTS` alone, which the device applies only if it opted in to remote config | at each session's open, so live from the next session with no restart |
| `rc_media_canary` | turns that path's NEW code on before its default does | the device, or a push (FR-167 D23, from the release that carries #4991): a push that ADDS a name needs `ADMINISTRATOR` and a device whose hello says `media-canary`, one that takes names away `MANAGE_AGENTS` alone; the device applies either only if it opted in | the same, behind the crash guard |

**The rules** (`media_paths.rs:13-17`, `resolve_with`, `media_paths.rs:350-422`):

- **Legacy beats canary, which beats the built-in default.** A path legacy forces is refused to
  the canary as `legacy` (`media_paths.rs:390-394`).
- **Names match whole, by equality, never by prefix.** `none` names nothing. A name this build
  does not know is ignored and logged once, so a newer phase's name reaches an older agent as
  nothing (`parse`, `media_paths.rs:243-257`).
- **An old path forces the paths that stand on it** (`needed_by`, `media_paths.rs:129-137`):
  `capture_wait` in `rc_media_legacy` also sends back `capture_stage`, `encode_stage`,
  `one_clock` and `high_refresh`. A canary entry whose requirement is on the old path is refused as
  `requires:<path>` (`resolve_pass`). One path brings a path it stands on: `high_refresh`,
  by its entry or its flipped default, brings `one_clock` when it takes only with it (FR-167 D34,
  §12), listed `brought`, not `canary`.
- **What this build has and turns on** is one table (`THIS_BUILD`, `media_paths.rs:190-198`):
  fifteen paths built, and `stats`, `media_plan` and D36's `dc_packet` new by default. R7's `dc_sink` and
  D37's `fresh_park` (§9), R12's
  `high_refresh` and D34's `one_clock` (§12), R5's `zero_copy_shared` (§13), R8's `encode_stage`
  (§14), R10's `cell_table` (§15) and D35a's `viewer_pace` (§12) are eight of the twelve built and off.
- **The session says what the keys did**: its `rc:media-plan` lists `legacy` (named or implied)
  and `refused` (`path:why`), so a reader sees it without the device's file. Since R12's first
  PR it also lists `new`: every path the session runs on its new code, the defaults included.

| Entry | Phase | New code | Default | Sends a session back to |
|---|---|---|---|---|
| `stats` | R0 | the session's window and summary | on | today's heartbeat, no window |
| `media_plan` | R2 | `rc:media-plan` | on | no plan sent |
| `capture_wait` | R4a | the capture waits; no pump sleeps on an empty | off | the DC pumps' own sleeps |
| `capture_stage` | R4b | the capture on a stage of its own | off | the raw capturer on the pump's clock |
| `dc_sink` | R7 | the data-channel sink: no mutex on the encode path, the stamp at encode end (§9) | off | the mutex after encode, and the stamp after it |
| `fresh_park` | FR-167 D37 | on a relayed path, the pump takes its next frame only once the wire is empty, none queued and none on the wire (§9) | off; a canary takes it only with `dc_sink` (`dc_sink,fresh_park`), and `rc_media_legacy=dc_sink` sends it back too | `dc_sink`'s park, which ends once nothing is queued, one frame still on the wire |
| `copy_readback` | R17 | the COPY-queue readback on the SYSTEM arm | off | D3D11's `CopyResource` and `Map` |
| `cross_adapter` | R17 | the route across adapters | off | GPU frames on the panel's adapter, which NVENC refuses, so the CPU path |
| `one_clock` | FR-167 D34 | a capture a stage paces is paced by the stage's cadence alone, at every rate, on a high-resolution wait (§12) | off; a canary takes it only with `capture_wait` and `capture_stage`, and `high_refresh`'s entry brings it | the stage's cadence and, inside each ask, each backend's own gate: two clocks |
| `high_refresh` | R12, first and second PRs (FR-167) | the session's ladder above 25 M; VideoToolbox's low delay; a Mac woken by its stream; and, through `one_clock`, the capture paced by the stage's cadence alone | off; a canary takes it only with `capture_wait`, `capture_stage` and `dc_sink`, and brings `one_clock` (§12) | today's ladder, topping at 25 M, VideoToolbox's open as before, and each backend's own gate |
| `zero_copy_shared` | R5 (FR-167) | on the SYSTEM arm's DXGI-direct capture, a session's frames go out on device B, copied into B's own pool on the capture thread (§13) | off; its canary is `capture_wait,zero_copy_shared`, so such a session waits in the capture | one device: the capture's, which the encoder follows at every rebuild |
| `encode_stage` | R8, first part (FR-167) | the FFmpeg data-channel session's frame path on a stage thread, its rate law on the session controller (§14) | off; a canary takes it only with `capture_wait`, `capture_stage` and `dc_sink`, and a session with no capture stage or with a `bg_rebuild` knob at `0` keeps the old loop (§14) | `media_pump_ffmpeg_dc`'s own loop |
| `cell_table` | R10, first part (FR-167 D33) | the hello, the pick, the RTP bind and the RTP open read the cell table's rows, with no Media Foundation row (§15) | off; it stands on `encode_stage`, so a canary takes it only with the stage and the three under it; and a session runs it only when the last hello was rendered from the rows too, else `refused` names `cell_table:hello` | the request's pick, `rtp_track_codec`'s patch and `open_for_codec`'s cascades, Media Foundation included |
| `dc_packet` | FR-167 D36 (#5043) | the data channels' SCTP packet at 1,188 B, every DATA packet counted with its headers and padding (`rc_transport::Policy::for_paths`; `docs/remote-control.md` §11.25) | **on**; pushable back, since it only takes the new size away. The session's `rc ICE: overlay` line names it, `sctp_packet=1188` (0 on the old code) | webrtc-sctp's own 1,228 B packet and its upstream count, byte for byte, whose full packet no 1,280 B IPv6 path through TURN carries |
| `viewer_pace` | FR-167 D35a (#5551) | the viewer's frame-rate cap is the rate the capture runs at, on both data-channel loops, with a capture stage and without (§12) | off; it stands on nothing, so its canary is its name alone | rc.188's skip: every second, third… frame dropped after the capture, so a cap of 50 at 60 sends 30 |

The enum names three more (`sctp_rto`, `rtp_sink`, `recording_door`,
`media_paths.rs:37-76`): R14's, which is dropped (FR-167 §8), and R11's and R11b's, which are
FR-170's. A canary entry for one of them is refused as `not_built`.

**How a device gets them.**

- **On the device**, both keys: `roomler config set rc_media_canary capture_wait,capture_stage`,
  live from the next session, and `roomler config clear rc_media_canary` (`config_surface.rs:1796`,
  `:1804`, in `crates/agent-core/src/`).
- **By a push**, both keys: a spelling no device could read is a 400
  (`check_media_path_list`, `crates/remote_control/src/models.rs:3469`), a canary add by a
  caller below `ADMINISTRATOR` a 403 `cannot_add_media_canary`, one to a device whose agent
  predates D23 a 403 `media_canary_unsupported`, and a device that has not opted in answers
  `not_opted_in` (`signaling.rs:7024-7034`). The whole contract is
  [`remote-config.md` §6](remote-config.md#the-canary-list-pushable-inside-its-own-line-fr-167-d23).
- **The one read** is each session's open (`media_paths_with`, `remote_config.rs:332`, called at
  `signaling.rs:5983`; since FR-167 D23 the open calls `media_paths_for_session` in the same file,
  which puts the crash guard in front of it; since FR-167 D33 it runs before the session's pick,
  which with `cell_table` on is the cell table's, §15), so a session never changes path mid-flight. A
  supervised Mac's worker adds the legacy entries the daemon hands it with the session to its own,
  and never a canary entry. `ROOMLERD_MEDIA_PLAN=0` still reads as a `media_plan` entry
  (`media_plan.rs:78-81`).

> ⚠️ **A pushed canary needs the release that carries #4991 on both ends.** Before FR-167's D23
> (2026-12-15) turning a path's new code on was the device's decision or a release's, as FR-132
> decided for `zero_copy`, and a server before it still refuses the key as a device switch. On
> 2026-12-09 neo16 refused a pushed `rc_media_legacy=cross_adapter` as `not_opted_in`: a device
> that has not opted in can neither be sent back nor turned on by a push, and its real rollback is
> a forward release (FR-167's D20).

**The crash guard** (FR-167 D23, `agents/roomlerd/src/canary_guard.rs`). A session that runs a
canary entry beyond the build's default writes a record first, beside the config, with its rename
flushed so an OS crash cannot take it back (`CanaryGuard::open`). The session's paths carry its
mark (`MediaPaths::with_mark`): the peer, the pump and the capture stage each hold a clone, and
the record goes 30 s after the LAST of them drops (`RELEASE_GRACE`), so a crash while the
session's encoder and capture are released still counts. A clean stop clears it only once no
media code can run (`CanaryGuard::finish_clean_stop`, after the runtime's shutdown). A record the
daemon never closed, whatever ended it, holds its entries at the next start: every session
refuses them as `<path>:crashed` in its plan's `refused`, and the config report names them in
`held` until nothing names them any more: a push lifts what the last push named, and the device's
own list what only it names (`CanaryGuard::note_push`, `Inner::lift_unnamed`).

```mermaid
flowchart LR
  O["a session opens<br/>with capture_wait"] --> W["the record is written<br/>(write-ahead)"]
  W -->|"written"| R["the session runs<br/>the new code"]
  W -->|"not written"| U["refused unguarded:<br/>the old code"]
  R -->|"the last holder of its paths<br/>drops (+30 s), or a clean stop"| C["the record is cleared"]
  R -->|"a crash, a power loss,<br/>an OS restart"| H["next start: HELD,<br/>refused crashed"]
  H -->|"nothing names it: a kill push,<br/>or a local edit for an entry<br/>only the device's list names"| L["the hold lifts"]
  L -->|"named again: a new<br/>ADMINISTRATOR add"| O
```

⚠️ Unlike the crash bookkeeping of #3289, the guard reads an OS restart or a power loss as a
crash: a GPU path can take the operating system down with it, and a false hold costs one
re-add where a false clear risks a crash loop. The full line is in
[remote-config.md](remote-config.md#the-canary-list-pushable-inside-its-own-line-fr-167-d23).

**The viewer's switches** are stored per browser, in `localStorage`, and read when a session
starts (`ui/src/composables/useRemoteControl.ts:4543-4600`):

| Key | Phase | Set to | Does |
|---|---|---|---|
| `roomler-rc-decode-recover` | R1 | `0` | turns the in-place recovery off: an error waits for the watchdog |
| `roomler-rc-dc-worker` | R3 | `1` | moves the video channel into the worker; off by default (`DC_WORKER_DEFAULT`, `:4568`) |
| `roomler-rc-clock-cal` | R0, N9 | `0` | the worker reads the page's stamps raw again (`ui/src/workers/rc-clock-cal.ts:57`) |

---

## 3. R0: the instruments

R0 turned "what did this session run, and what did it cost" from log scraping into fields.
Its RED was a bounded query that found nothing: 0 of 974 sessions carried a cell (2026-11-07).

| Instrument | Made by | Lands in | Read it in |
|---|---|---|---|
| **The session summary and its cell**: `encoder` and `chroma`, the capture arm, the input path and its reason, moving and sparse seconds, frames encoded, kept alive and painted, freezes, the first frame | the pump's window, folded every 2 s (`session_telemetry.rs:251-276`, `MediaTally`, `VideoForm`); "moving" is 5 or more real frames a second (`media_window.rs:56`) | `video` on each `rc:session.stats` sample (`crates/remote_control/src/models.rs:6655`), checked and merged into `remote_sessions.video` (`crates/modules/remote/src/agent_socket.rs:87-91`, `crates/services/src/dao/remote_session.rs:146`) | [remote-control.md §11.13](remote-control.md#1113-what-a-session-did-and-each-window-of-it-fr-135-r0) |
| **The viewer's half**: decode, paint, the hop into the worker, backlog, arrival, the key-frame gate's wait, the framing's gaps, freezes, painted frames, the decoder's form | each DC worker's window (`ui/src/workers/rc-media-window.ts`), which the page sends on `rc:decodestat` | the agent, which parses it as untrusted and keeps it in the heartbeat (`viewer_*`) and the summary | [§11.13.1](remote-control.md#11131-the-viewers-half-r0c) |
| **`rc.l4`**: the L4 bench's input-to-paint record, joined to the session's form by 8 fields (`target_fps`, `width`, `height`, `codec`, `chroma`, `carrier`, `render`, `decoder_hw`) | the page (`RcL4Join`, `ui/src/composables/rcBench.ts:384-401`; `benchJoin`, `ui/src/composables/useRemoteControl.ts:7852`) | `agent_logs`, through `/api/log/browser` (`ingest_browser`, `crates/modules/fleet/src/agent_log.rs:207`) | [testing.md, L4 in the real viewer](testing.md#l4-in-the-real-viewer) |
| **Encode time** on the FFmpeg DC pump: `avg_encode_ms` per ~2 s window, beside N3, N7, N10 and N12, the IDR causes, the DC lock wait and `maxrate_bps` | `media_pump_ffmpeg_dc` (`peer.rs:10344`; the R0 block from `:10652`; the line `FFmpeg DC pump heartbeat (≈2s window)`, `:10699`) | `agent_logs` | FR-135 §13, 2026-11-08 and 2026-11-14 |
| **Qualified freezes** (N11, #3877): a paint gap that is more than 200 ms longer than the host's own longest pause in framing between the two frames | `isFreeze`, `ui/src/workers/rc-freeze.ts:66`, fed from the frames' wire stamps (`ui/src/workers/rc-dc-worker.ts:1195`) | `freezes` in the viewer's window and the summary | [§11.13.1](remote-control.md#11131-the-viewers-half-r0c), FR-135 §3.5 |
| **N9's clock**: the page measures each decode worker's clock against its own, once, as NTP does: it keeps the round trip with the lowest RTT and trusts none over 1 ms | `createClockCalibration`, `ui/src/workers/rc-clock-cal.ts:225`; a hop below zero by no more than the error counts as 0, and one further below is dropped (`calBandMs`, `:165`) | every worker-side age, arrival and `fwd_ms` (`HopStats`, `ui/src/workers/rc-hop-stats.ts:47`) | [§11.14.3](remote-control.md#11143-one-clock-for-the-page-and-its-worker-3566) |

> ⚠️ **`freezes` changed meaning at #3877.** Before it, the worker counted every paint gap over
> 200 ms, so the gap where motion stopped on the host counted too. A read across that build
> compares two rules, not two rates.

> ⚠️ **An `rc.l4` record carries no document agent id**: the target is the line's own
> `agent_id` field, and a read must filter on it, since another viewer may bench another device
> in the same minutes (FR-135 §13, 2026-11-09).

**The ratchet.** R0b (#3546) also added `scripts/rc-media-ratchet.sh`: the env-knob reads in the
agent's media path, the viewer's `roomler-rc-*` keys and the length of each of the three pumps
may only fall. A count rises only in a PR that raises its line in
`scripts/rc-media-ratchet.baseline` and names, on that line, the ledger row it adds to
`docs/plans/rc-media-debt.tsv` and when that row retires.

---

## 4. R1: a decode error recovers in place

Before R1 a decode error waited for the watchdog, which opened a new session: 9.1 to 11.5 s to
the next paint. Since R1 the worker rebuilds its decoder, asks for a key frame and paints again,
in the same session.

- **The budget:** three attempts in 10 s (`DECODE_RECOVER_MAX_ATTEMPTS`,
  `ui/src/workers/rc-decode-recovery.ts:49`); past it, the watchdog takes over
  (`onFailure`, `:89`; `onDecoderFailure`, `ui/src/workers/rc-dc-worker.ts:828-830`).
- **The record:** the worker posts `decode-recovered` with the time and the attempts
  (`ui/src/workers/rc-dc-worker.ts:973`), and the page logs `decode recovered in <ms> ms`
  (`ui/src/composables/useRemoteControl.ts:9308`).
- **The switch:** `roomler-rc-decode-recover=0` (`ui/src/composables/useRemoteControl.ts:4543-4552`).

**Where FR-148 moved its rule.** R1 also re-armed the key-frame gate when a gap reached the
decoder on an ordered channel. FR-148 P4b-6 moved that rule into the viewer's frame order, which
reads the frames across the two video channels (#4626: `createFrameOrder`,
`ui/src/workers/rc-frame-order.ts:166`; `lost`, `:254-270`). Its step 6b restarts the decode
path in place once a stall outlasts R1's budget, and tells a stalled decoder from a dead
transport (#4644: `ui/src/composables/rcDecodeRestart.ts:52`, `:108`; `restartDecode`,
`ui/src/workers/rc-dc-worker.ts:849`, which leaves R1's budget alone). Detail:
[remote-control.md §11.11](remote-control.md#1111-a-decode-error-recovers-in-place-fr-135-r1),
[§11.20.1](remote-control.md#11201-the-viewers-half-an-assembler-per-channel-and-the-frame-order-fr-148-p4b-6-step-6a)
and
[§11.20.2](remote-control.md#11202-a-decode-stall-restarts-the-decode-path-in-place-fr-148-p4b-6-step-6b).

---

## 5. R2: `rc:media-plan`, what a session got and why

Before R2 a page could be black with no word on it: 0 of 3 sessions named a reason. The plan is
one message the agent sends on the session's control channel, again at each change, its
`epoch` rising so the viewer keeps the newest (`Plan`, `media_plan.rs:143-180`; sent from
`start`, `:456`, which the session opens at `peer.rs:1706`). The server never sees it.

| Field | Says |
|---|---|
| `transport`, `codec`, `chroma`, `cell` | what the session negotiated; `cell` in `encoder_cells_deny`'s spelling, `name:chroma` |
| `input` | `gpu` or `cpu`, and why not GPU, in the heartbeat's words (`adapter_mismatch`, `unproven`, …) |
| `fps` | what the stream runs at, and an ask that was refused with its reason (`refresh`, `denied`, …: `encode/frame_rate.rs:82`) |
| `capture` | the capture arm as it names itself, and its frames' form |
| `ladder` | each fallback the session took: `from`, `to`, `why`, when, and `kind: "capture"` for a capture step (`Step`, `media_plan.rs:85`) |
| `stopped` | why there is no video: `no_encoder`, `encoder_fault` or `no_capture`, with the backend's own words |
| `legacy`, `refused` | what the two switch lists did (§2) |
| `new` | since R12's first PR: the paths the session runs on their new code, by a canary or a default, in FR-135 §7.1's order (`MediaPaths::new_wire`); a viewer's half of a phase follows it, and an agent before it sends none |
| `gpu_cross` | the R17 proof's state in this session (§10) |

The viewer parses it as untrusted (`parseMediaPlan`, `ui/src/composables/mediaPlan.ts:48`),
words a black page from it ("This device could not open a video encoder. It tried …";
`describeMediaStop`, `:148`; `noPictureWords`, `:201`; the overlay,
`ui/src/views/remote/RemoteControl.vue:1433`, `:5121`), and puts the ladder on the stats pill
(`mediaLadderLabel`, `mediaPlan.ts:246`; `RemoteControl.vue:274`).

`rc:viewer-hz` carries the viewer's refresh rate to the agent (`viewerHzWireMessage`,
`mediaPlan.ts:253`; `peer.rs:11482`). The **grant cap**, under which the grant reads that
refresh, is built and off: `ROOMLERD_VIEWER_HZ_CAP` (`viewer_hz_cap_enabled`,
`encode/frame_rate.rs:64-65`). Off, the refresh is only stored and logged. Its pair is owed once
it is on.

Detail: [remote-control.md §5.1h](remote-control.md#51h-a-session-says-what-it-got-fr-135-r2).

---

## 6. R3: one data-channel worker

`ui/src/workers/rc-dc-worker.ts` replaced `rc-vp9-444-worker.ts` and its copy for HEVC,
`rc-hevc-worker.ts`: one worker for every codec over the data channel, VP9, AV1, H.264 and HEVC.
It reassembles the frames, orders them, decodes, paints, recovers and keeps the viewer's window.
The data channel itself stays on the page by default, which relays each message to the worker.

- **The move**: with `roomler-rc-dc-worker=1` the page transfers the video channel into the
  worker (`moveVideoChannelToWorker`, `ui/src/workers/rc-video-channel.ts:126`;
  `attachVideoChannel`, `rc-dc-worker.ts:729`), and the main thread is out of the path. A browser
  that cannot transfer a channel throws `DataCloneError` and keeps the relay. A move the worker
  does not take in time reconnects at once, and that page relays for the rest of its sessions.
- **Why it is off (S11, D18).** On a fast viewer with a quiet page the move gained nothing
  outside run-to-run spread (§16). The operator chose on 2026-11-08 to keep it off, and in the
  code, until R13's per-browser reads; R15 deletes it if no browser class gains.

Detail: [remote-control.md §11.14](remote-control.md#1114-one-data-channel-worker-fr-135-r3) and
[§11.14.1](remote-control.md#11141-the-channel-in-the-worker-roomler-rc-dc-worker); the harness,
[testing.md](testing.md#the-data-channel-worker-harness-fr-135-r3).

---

## 7. R9: the hello, derived from one cell table

`encode/cell_table.rs` holds one row per cell the agent can advertise (`CellSpec`, `CELLS`,
`:233`, `:323`), and a pure derive turns the table and a host's probe findings into the hello's
probed fields (`derive`, `:1004`). **With `cell_table` off, its default, it drives nothing**: the
hello is still assembled as before, and a log-only shadow compares the two once per process
(`shadow`, `:1386`, called in the probe child, `encode/caps.rs:4428`). With it on, R10's first
part makes the hello, the pick, the RTP bind and the RTP open read the rows (§15).

The gate is its proof: the hellos of 17 host classes, written from fleet records or modelled,
held byte for byte against the derive
(`the_table_derives_every_recorded_hello_byte_for_byte`, `encode/cell_table/tests.rs:140`;
`agents/roomlerd/tests/fixtures/cell-table.hellos.json`). Making probe, hello, pick and open read
the table is R10, FR-170's. Detail:
[encoders.md, the cell table](encoders.md#the-cell-table-the-hellos-encoder-fields-from-one-table-fr-135-r9).

---

## 8. R4a and R4b: the capture waits, then runs on a stage

The DataChannel pumps were serial: ask for a frame, wait, encode, wait, so a frame cost capture
plus encode, and an empty capture slept on the runtime.

| | R4a, `capture_wait` (#4545) | R4b, `capture_stage` (#4782) |
|---|---|---|
| Pumps | the FFmpeg DC and the VP9 4:4:4 DC pumps | the FFmpeg DC pump |
| What changes | the pump opens its capture paced, so an empty comes back after a bounded wait inside the capture; where the pump slept on an empty it rests (`EmptyGuard::rest`), and it lets go of its capture before it reopens one (`dc_capture_wait`, `capture/pace.rs:72`; `EmptyGuard`, `:411`) | the capture runs on a thread of its own at one cadence and hands the newest frame over a one-frame slot, with the motion of every frame it replaced, so a frame costs the longer of capture and encode, not their sum (`dc_capture_stage`, `capture/stage.rs:91-92`; `FrameCadence`, `LatestSlot`, `StagedCapture`) |
| Stands on | nothing | `capture_wait`: a canary naming the stage without it is refused as `requires:capture_wait` |
| Never applies to | a Mac, and a session on GPU frames that do not land on the encoder's adapter: the pump keeps its sleeps and logs why (`dc_held_back`, `pace.rs:314`) | the same, and a capture that is unavailable at its open |
| In the heartbeat | `capture_wait=` (`peer.rs:5572`, `:10693`) | `capture_stage=` (`peer.rs:10698`) |
| Turn it on | `rc_media_canary=capture_wait` | `rc_media_canary=capture_wait,capture_stage` |

A lost capture is reopened on the stage, the old one dropped first; a reopen onto another backend
is one ladder step, and a reopen that finds no capture stops the stage with its reason
(`stopped: no_capture` in the plan). The pump branches on the stage beside its old code
(`peer.rs:7014-7035`).

> ⚠️ **On the lab's VP9 pump R4a bought nothing measurable** (2026-11-28, 0.4.240): no L4 move
> beyond spread, about one ask in eight fewer, no CPU saving. Its carrier cell, the FFmpeg DC
> pump on a CPU-form host, is still unread, and so is R4b's GREEN. Both stay off until they read.

Detail: [remote-control.md §5.1g, R4a](remote-control.md#the-datachannel-pumps-wait-behind-capture_wait-fr-135-r4a)
and [R4b](remote-control.md#the-ffmpeg-datachannel-pump-captures-on-a-stage-behind-capture_stage-fr-135-r4b).

---

## 9. R7: the data-channel sink takes the mutex out of the encode path

> R7 came after this doc's pin, so this section names its code by name and never by line. It reads
> at the master that carries R7 (#4994).

On the old path the FFmpeg DC pump's send task holds the `video-bytes` mutex through a frame's whole
chunked send (its lane's `Routed` keeps the guard), and the pump takes the same mutex after every
encode. So an encoded frame waits out the previous frame's send at the mutex, before it is stamped
and handed over, and that wait (`dc_lock_ms`, R0's instrument) is in neither `send_wait` nor the
viewer's age. R7 (`dc_sink`, #4985) gives the send side to a sink that owns the channel; the encode
stage never takes the mutex.

```mermaid
flowchart LR
  subgraph old["rc_media_legacy=dc_sink"]
    C1[capture] --> E1[encode] --> L1["mutex: wait out<br/>the previous send"] --> S1["stamp + hand over"] --> T1[send task]
  end
  subgraph new["rc_media_canary=dc_sink"]
    P2["park while a frame<br/>is queued (pass phase sink)"] --> C2[capture] --> E2[encode] --> S2["stamp + submit"] --> T2["sink task<br/>(the same lane)"]
  end
```

| | Old path | The sink |
|---|---|---|
| Where the encode stage waits | after encode, at the mutex (`dc_lock`) | before capture, while anything is queued (`DcSink::ready` in `media_sink.rs`; the pump parks right after its `send_tx.is_closed()` exit) |
| The stamp, and `send_wait`'s start | after the mutex | at encode end, so `send_wait`, the viewer's age and the direct gate's head age contain the wait |
| Depth | one frame on the wire, one waiting at the mutex | one on the wire, one queued: the same, so lag does not change. Under `fresh_park` on a relayed path, none queued (D37, below) |
| Who reads `video-bytes`' state | the pump after encode and its heartbeat, each under the mutex | the sink's task, between frames and at most `POLL` (5 ms) old, published lock-free (`Shared::publish`) |
| FR-35's stall input, the opener's probe, goodput | the frame's own send | the frame's own send, from the sink's dequeue (`Measured`), so no queue wait reaches the stall law or the pair memory |
| The AIMD's occupancy sample | depth − capacity, about 0 | the same channel and slots (4 relay, 6 direct), empty at the pre-encode tick because the park ran first: 0 |
| FR-79's stall verdict | the mutex wait overruns the pass | the park is pass work (`PassTiming::sink_us` in `encode/stall.rs`), so a blocked send stalls the pass on both arms (FR-167 D26) |

- **The send body is the old one.** The sink's task (`run`, `send_one`) is
  the old send task's: the lane (FR-148 P4b-3), the 16 KiB chunks and their framing, the epoch
  discard, the ledgers. The pump starts it instead of the old task (`DcSink::start`), and the old task
  stays as it was beside it.
- **What moves on purpose** is what FR-135 §6.6 says R7 moves: `send_wait`, the age, and with them
  the lane's road age (FR-148 P4b-6's D and its layering window), all from the stamp. A threshold
  tuned on the old numbers is re-read in the week's compare by switch.
- **What stays**: the sink's `Full` is never a gate skip and never an AIMD sample, and the byte gate
  and the plan's shadow read one `measured_wait_ms` (FR-167 D25's conditions).
- **Lock-free facts for R8** (`SinkFacts`): depth, queued, bytes in flight,
  the head's stamp, `send_wait`, frames and bytes sent, the opener's counters, and how often the
  channel opened; `DcSink::wake_when_ready` is the thread form of the park.
  The followers' congestion check still takes the pipeline's mutex each pass: R8 moves the
  followers onto sinks.
- **Not in R7**: the VP9 4:4:4 pump keeps its per-frame take of the mutex until R8's loop takes the
  sink.

| | |
|---|---|
| Pumps | the FFmpeg DC pump |
| Stands on | nothing; `encode_stage`, `high_refresh` and `fresh_park` stand on it |
| In the heartbeat | `sink_wait_ms` beside `dc_lock_ms`; each reads empty on the other's arm. The STALL line names `sink_ms` |
| Turn it on | `rc_media_canary=dc_sink`; `rc_media_legacy=dc_sink` keeps the old path |

Detail: [remote-control.md §11.13a](remote-control.md#1113a-the-data-channel-sink-fr-135-r7).

### `fresh_park`: an empty wire before the next frame, on a relayed path (FR-167 D37)

On both arms above, one frame waits, encoded, behind the one on the wire, and starts out one send
late: at the mutex on the old path, in the queue on the sink. On a relayed link whose sends block
for seconds, its picture is seconds old when it does. The old path stamps that frame after its
wait, so its age pill leaves the wait out; the sink stamps it at encode end, so its age holds it.
Comparing the two arms' age therefore reads R7's move, not a regression (D27's correction; the
lead on #4958 that D37 answers). `fresh_park` removes the waiting frame on a relayed path.

```mermaid
flowchart LR
  subgraph sink["rc_media_canary=dc_sink"]
    A1["park: nothing queued<br/>(k−1 on the wire)"] --> A2[gate] --> A3["capture k, encode k"] --> A4["queued behind k−1:<br/>waits out its send"]
  end
  subgraph fresh["rc_media_canary=dc_sink,fresh_park, relayed"]
    B1["park: nothing queued"] --> B2[gate] --> B3["wait: k−1's send ends<br/>(the wire is empty)"] --> B4["capture k, encode k"] --> B5["on the wire at once"]
  end
```

| | `dc_sink` | `dc_sink,fresh_park`, on a relayed path |
|---|---|---|
| Where the pass waits | before the gate, while a frame is queued (`DcSink::ready`) | the same, then, the gate open, while anything handed is unsent (`DcSink::wire_empty`) |
| Depth | one on the wire, one waiting encoded | one on the wire, none waiting |
| A frame's picture when its send starts | the previous frame's send old, plus capture and encode | capture and encode old |
| The byte-budget gate | reads the frame on the wire | the same, at the same instant, so its skip and its AIMD decrease fire as on `dc_sink` |
| Frames on a saturated link | capture and encode overlap the previous send | they do not: a cycle is the send plus capture and encode (about 13 % fewer frames at 100 ms sends and 15 ms of capture and encode, about 31 % at 33 ms sends [reasoned]) |
| What wakes the pass | each dequeue, and the task's exit | also each send's end (`DcSink::wake_at_send_end`, armed by the pump before its loop's first frame) |
| A direct session | `dc_sink`'s park | `dc_sink`'s park: the cost is largest where the link is fast |

- **It reads the sink's byte ledger** (`inflight_bytes`): the pump adds a frame's bytes at its
  hand-over, and the sink's task takes them away when the frame's send ends, sent or not, then
  wakes the pass (`Shared::send_ended`). The pump's add is behind it by the time it waits, so 0 is
  "nothing handed is unsent", and a send's end always comes with a wake: none is lost.
- **Nothing is dropped and no key frame is asked**, so the viewer's decoder sees the chain it saw.
- **The wait is the park's**: the pass's `sink` phase, pass work (FR-167 D26), so FR-79's proxy
  reads a blocked send as on `dc_sink`, and `sink_wait_ms` and the age hold it.
- **R7's pump only.** R8's encode stage parks by `DcSink::state`, which `fresh_park` does not
  change: on a session the stage runs, the pump says once that `fresh_park` does nothing there.
  The VP9-444 pump is not touched.

| | |
|---|---|
| Stands on | `dc_sink`; nothing stands on it |
| In the log | `FR-167 D37 — fresh_park: …` once a session, from the pump, before its first frame |
| Turn it on | `rc_media_canary=dc_sink,fresh_park`; `rc_media_legacy=fresh_park` keeps `dc_sink`'s park, and `rc_media_legacy=dc_sink` sends both back |

---

## 10. R17: SYSTEM on an AMD panel + NVIDIA

On a host whose panel is driven by one adapter while NVENC sits on another (neo16: a Radeon 610M
drives the panel, an RTX 5090 encodes), a SYSTEM session's GPU frames are on the panel's
adapter. NVENC refuses them there (`input_reason=adapter_mismatch`), and the session runs the
CPU path: D3D11's copy and `Map` on the panel's adapter, under a 3D engine the desktop keeps
busy. The operator chose a cross-adapter copy (D5 = B, 2026-12-02) on spike S2b's measurements.

| Form | Switch | What it does | Where it falls back |
|---|---|---|---|
| **`copy_readback`** (PR 2) | `copy_readback` | the SYSTEM arm reads its CPU frames back through the panel adapter's D3D12 COPY queue, off its 3D engine; the CPU waits at most 100 ms for the copy's fence, then releases the frame, and the rows go into a small pool (`Form`, `Gate`, `system_context/copy_readback.rs:101`, `:137`) | `Map` (`:112`): before the verdict, for 60 s after a refused step, and always for a scaled box, an FP16 desktop, GPU frames, scrap, GDI, WGC and the RTP pump |
| **`cross_adapter`** (PR 3) | `cross_adapter`, with `zero_copy` on | each BGRA8 frame of an output that is not rotated crosses to NVENC's adapter through a buffer in a heap both adapters open, by both COPY queues, into a landing texture on NVENC's D3D11 device; the encoder takes it as a GPU frame, and the landed frame enters R4b's stage. The arm reads `dxgi-direct-cross` (`arm_name`, `system_context/dxgi_direct.rs:1412-1416`) | today's path, `dxgi-direct-gpu` with `adapter_mismatch`, and the CPU path. It claims only a host in the class: the panel's adapter has no GPU-input cell and NVENC's adapter is another (`class`, `system_context/cross_adapter.rs:122`) |

**The proof, `gpu-cross` (PR 1).** Neither form runs on a host until a child process has proven
it on one real frame from that host's duplication, compared byte for byte with D3D11's copy of the
same frame (`prove`, `system_context/gpu_cross.rs:160`). The verdict is cached in `gpu-cross.json`
under a key of stable ids, never a LUID: both adapters' PCI ids and driver versions, the build,
and the OS build with its update revision (`CrossKey`, `encode/gpu_cross.rs:222`). The child runs
in the SYSTEM worker at the first consented session that asks for it after the key changes, on a
thread the session never waits for, and only where `cross_adapter` or `copy_readback` is on and no
`rc_media_legacy` entry names either (D19 = C; `wanted`, `encode/gpu_cross/trigger.rs:50`).

```mermaid
stateDiagram-v2
    [*] --> Waiting: a consented session with cross_adapter or copy_readback on
    Waiting --> Waiting: not on Default, the pair not read yet, another child running
    Waiting --> NoPair: no pair after the last key read, no child, no count
    Waiting --> Cached: a verdict holds for the key of this boot
    Waiting --> Running: no verdict under this key
    Running --> Proven: ran to its end, the forms matched the D3D11 copy byte for byte
    Running --> Refused: a form failed, or a fault or a timeout at a named step
    Running --> CouldNotTry: no bind, no duplication, no frame, or a frame of one colour
    Running --> Killed: killed by a security product or the OOM killer
    Running --> Stopped: the session ended first, nothing cached or counted
    Proven --> Cached: written under the key
    Refused --> Cached: written under the key
    CouldNotTry --> Cached: the third under one key
    Killed --> Cached: the third under one key, as refused killed
    Cached --> Waiting: a new key, from a driver, the build or the OS
    NoPair --> [*]
    Stopped --> [*]
```

| `gpu_cross` in the plan | Means | The session |
|---|---|---|
| `waiting:desktop:…`, `waiting:pair:…`, `waiting:child:…` | the input desktop is not `Default`; the key does not read yet; another session's child runs | stays on today's path; a wait is not a try |
| `running` | the child is proving | starts on today's path |
| `proven`, `cached:proven` | the forms matched | moves once the verdict is written: `copy_readback` from the next frame, `cross_adapter` with one encoder reopen and one key frame |
| `refused:<form>:<why>`, `cached:refused:…` | a form failed at a named step, or a fault or a timeout cost it; `gpu-cross-smoke --fault <step>` plants one (`app.rs:439-449`) | stays on today's path; a fault costs that form, never the daemon |
| `could_not_try:<step>:<why>`, `cached:could_not_try:…` | no frame that can tell a copy (a uniform frame proves nothing), no duplication, no bind; `could_not_try:pair:…` when the worker found no pair and ran no child | stays; counted under the key, and the third is cached (`cached_state`, `encode/gpu_cross.rs:776`), except the pair's, which counts nothing |
| `killed` | the child died another way | stays; counted, and the third death caches `refused: killed` |
| `stopped` | the session ended while its child ran | nothing cached, nothing counted |

Each move between forms is a `ladder` step with `kind: "capture"`, at most four a session.

> ⚠️ **On neo16 the route has not proven in a session yet.** On 0.4.244 the child proved every
> form in one run of 962 ms (2026-12-04). On 0.4.246 all three tries read a uniform frame and
> cached `could_not_try` (2026-12-09). One candidate: the child takes the duplication's first frame
> and reads no `LastPresentTime`. #4921 is the bug and #4923 its fix, in agents from 0.4.248
> on. No session with one of R17's switches on is on record since: its session reads are owed.

Detail: [encoders.md, the `gpu-cross` phase](encoders.md#the-gpu-cross-phase-one-frame-across-two-adapters-fr-135-r17)
(the child's steps, the key, what a run leaves, when it runs);
[remote-control.md, the proof](remote-control.md#the-cross-adapter-proof-fr-135-r17),
[the COPY-queue readback](remote-control.md#the-system-arms-readback-through-the-copy-queue-fr-135-r17)
and [the route across adapters](remote-control.md#the-system-arms-route-across-adapters-fr-135-r17)
(what a session says in each state).

---

## 11. R13: one codec rank, and one `decodes()`

The viewer's picker and its connect each had their own idea of what the browser decodes. R13's
RED was a truth table, 10 rows by 7 answer sets: 19 of 70 cells disagreed, in 9 of the 10 rows,
from six causes (FR-135 §13, 2026-12-06).

- **One table of the browser's own answers**, asked once a page (`probeDecodes`,
  `ui/src/composables/videoCells.ts:645`), and one `decodes(table, codec, chroma)` that the picker
  and connect share (`:680`). The profile asked comes from the codec and chroma, and comes back in
  the answer.
- **One rank over the device's cells** (`rankRows`, `:916`; `pickRow`, `:1026`): the picker's
  verdicts and connect's pick come from the same rows, so the picker, the request's chroma and the
  decoder's profile cannot disagree. `rc.connect` v3 records the rank, the pick and which path
  painted (`painted_by`).
- **The switch is gone.** `roomler-rc-rank-legacy=1` brought back the rank before R13, byte for
  byte, until R13's second PR deleted both. While both ranks ran, the truth table
  (`ui/src/__tests__/composables/useRemoteControl.rankTruthTable.spec.ts`) read all 70 cells
  agreeing with the switch unset, and exactly the 19 disagreeing with it set. It now asserts the
  70 on the one rank.

R13's second PR (#4943) deleted the old rank, its switch, the RTP transform worker and
`roomler-rc-render-path`. It merges under FR-167, behind three gates: a field session per
browser class with the switch unset, the transform's share of painted attempts (`painted_by`) at
zero for 7 days (held on 2026-12-16: 0 of 226), and R13's before and after in FR-135 §14. Detail:
[remote-control.md §11.23](remote-control.md#1123-one-codec-rank-over-the-devices-cells-fr-135-r13).

---

## 12. R12: the rate above 25 M, and the capture's pace above 60 (FR-167)

R12 makes 120 and 144 hold (FR-135 §6.11). FR-167 splits it in three (#4986): the switch, the
rate and the viewer's half (#4995), the capture's half (#4996), and the bench on macOS (#4997).
The first PR of #4995 builds `high_refresh` and leaves it **off**.

| What | Off: every session today | On: `high_refresh` |
|---|---|---|
| The ladder a rate move snaps to | 100 k … 25 M | the same rungs, then 32, 40, 50, 65, 80, 100, 130 and 160 M (`Ladder` in `encode/aimd.rs`) |
| Who snaps on it | the encoder, its replacements, FR-70's plan | the same three, on the same rungs, so the plan's shadow agrees with the pump above 25 M |
| VideoToolbox's open | `realtime`, `prio_speed` | above 60 fps, and `flags=+low_delay` in the tier above them, where FFmpeg applies it: H.264, and HEVC on arm64 |
| `rc:media-plan`'s `new` | `stats`, `media_plan` | and the paths it stands on, then `high_refresh` |

The ladder fixes #3050: a session that dipped climbed back to 25 M and stayed there, though its
direct ceiling at 144 can be near 100 M. Below 28.5 M, the midpoint of 25 and 32, the two
ladders snap alike, value for value.

```mermaid
flowchart LR
    SW["high_refresh, read once at the pump's start<br/>PlanKnobs::for_session"] --> PL["the plan's ladder<br/>PlanKnobs::ladder"]
    SW --> OP["a scope around each open<br/>encode::ffmpeg::opening"]
    OP --> EN["the encoder keeps it<br/>its moves, its replacements, VideoToolbox's flag"]
```

> ⚠️ **Only a device's canary runs it.** `high_refresh` stands on `capture_wait`, `capture_stage`
> and R7's `dc_sink` (FR-135 §7.1, §9 here), so a device turns it on with
> `rc_media_canary=capture_wait,capture_stage,dc_sink,high_refresh`. A canary that leaves one of
> the three out is refused `high_refresh:requires:<path>`, and `rc_media_legacy` naming any of the
> four sends it back. Since FR-167 D34 it stands on `one_clock` too, which its entry brings (below),
> so the same canary string keeps working. Its RED is read on the MacBook at 120
> (FR-167 §8, 2026-12-16) and owed on neo16. Its pair, on neo16's NVENC and the MacBook's VideoToolbox, is read off and on through
> those two entries, once R12's capture half (#4996) and viewer half are in.

Detail: [remote-control.md §5.4, the rate above 25 M](remote-control.md#the-rate-above-25-m-and-videotoolboxs-low-delay-fr-135-r12),
and [§5.1h](remote-control.md#51h-a-session-says-what-it-got-fr-135-r2) for `new`.

### The second part: the capture's pace above 60 (#4996)

The second PR (#5011) puts the capture under the same switch. On `high_refresh`, a data-channel
session whose capture runs on a stage (the FFmpeg pump's, §8) is paced by one clock, the stage's
`FrameCadence`. Each backend's own gate goes, and so do the two waits that could not hold a
period of 6.94 ms. A capture that no stage paces keeps its own gate, because nothing else would
pace it. The pump states `staged` at each open (`pace::dc_open`) from its stage decision, read
before its first open: the FFmpeg pump's `stage::dc_capture_stage`, and the VP9-444 pump's
`vp9_stage::Opens` on R8's `encode_stage` (#5033, §14). Each pump's stage-less reopens state
`false`, and a stage that cannot start lets a capture opened for its pace go
(`stage::no_stage`), so the pump reopens it with its gate. A Mac's hold lifts only in the FFmpeg
pump, which states its stage to R4a; the VP9-444 pump reads its stage after R4a's answer.

Since FR-167 D34 (below) the first four rows follow `one_clock`, at every rate, and `high_refresh`
brings it; the Mac's row stays on `high_refresh`.

| What | Off: every session today | On: `high_refresh` |
|---|---|---|
| Who paces the capture | the stage's cadence, and inside each ask the backend's own gate: WGC's legacy period or slot-first, scrap's bucket, GDI's bucket | the stage's cadence alone (`gate::Pacer::Stage`; `gate::pull_gates` for scrap's open and move) |
| `ROOMLERD_CAPTURE_GATE` | read once at WGC's open | not read |
| WGC's `MinUpdateInterval` after a move | set on the worker's 100 ms poll | set at once: the move wakes the worker |
| The stage's wait for a tick | tokio's timer, at a millisecond's grain | tokio to 2 ms before the tick, then a high-resolution waitable timer (`capture::hires_wait`) |
| A Mac with an empty stream slot | a 2 ms poll, and R4a holds it back; the slot's `put` signals a condvar nobody waits on, the one call the Off arm adds | in a pump with a stage, waits for the stream's delivery (the vendored scrap's `FrameSlot`), and R4a lets it through; the VP9-444 pump's Mac keeps the hold |
| The lock frame in bench mode | no marker | the frame-number marker bottom-left (N18), read as frame numbers only |

```mermaid
flowchart LR
    ST["the pump states staged<br/>its stage decision, or false"] --> OP
    OP["pace::dc_open<br/>Open.paced_by_stage = paced AND staged AND one_clock"] --> PA["gate::Pacer::at_open<br/>Stage: no gate, no env read"]
    PA --> PB["ScreenCapture::paced_by_stage"]
    PB --> FA["the stage's Facts"]
    FA --> HW["HiResWait::wait_until<br/>the last 2 ms"]
    OP --> MAC["a Mac: FrameSlot::wait_within"]
```

Two refactors ride with it, with no switch, since R8's first part (#5008) is on master:

| Copy | Was | Now |
|---|---|---|
| The overlay gate (CPY-16) | the lock's keyframe edge and its frame swap, copied in the RTP and VP9-444 pumps | `lock_overlay::gate`, which calls `lock_overlay::over`; R8's VP9-444 loop (#5009) takes `over` for its overlay and keeps its edge on the shell's `lock_gate` (below, as folded) |
| The cadence grid (C14) | the paced slot's arithmetic, copied in the RTP, VP9-444 and FFmpeg pumps and R8's encode stage | `capture::pace::PaceGrid`; each caller keeps its own wait, and a test holds the grid to the old copy at every rate to 240 |

The pumps' lines fell with them (`scripts/rc-media-ratchet.baseline`).

**The CPY-16 fold, as #5009 made it (after #5011).** R8's VP9-444 loop runs its lock edge on
the shell's side and its overlay on the capture reader's, so it cannot take `gate`, which does
both on one thread in one call: the stage takes `over`; its edge is the shell's (#5009's review
m1). `LockOverlay` hands the stage's pass `lock_overlay::over`'s answer, at the take and at the
keepalive, and `lock_overlay::warm` reads the bench switch before the stage's thread starts, so
the switch's first read and its line stay off the pass (FR-167 D28; the D28 scan cell reads
`over` and `produce_with` too). What the pumps' gate did, point by point:

| What the pumps' `gate` does | On the stage |
|---|---|
| 1. **The edge:** a key frame at both edges of either reading (desktop or console, `Observed::keyframe_edge` against the previous reading), the previous reading replaced on every pass | kept: the shell's `lock_gate` compares both readings with the last at every wake, each stage event and the 50 ms tick (`ShellState::key_frame_sources`) |
| 2. **Both side effects of an edge:** the key-frame ask and `session_telemetry::counters(session_id).note_keyframe()` | kept, from two places: the ask is the shell's (`IdrCause::Lock`), which counts nothing, as the FFmpeg pump never counted the lock edge; VP9's hooks count it (`LockEdge`, the same comparison at each overlay store, its first reading taken at the session's start, as the old pump's) |
| 3. **The order:** the edge before the overlay, in the same pass | differs, by design: in one wake the shell stores the reading (its hooks), then asks (`key_frame_sources`), then publishes the plan's `idr_epoch`, and the stage's pass reads the two apart. A pass that falls between them codes the first overlaid frame as a delta frame, and the key frame comes at the next pass |
| 4. **The overlay's geometry and clock:** `produce` with the width, height, `monotonic_us` and monitor of the frame it replaces | kept: `over` on the frame the reader took, before the stage's resample, as the pumps overlay before theirs; at the keepalive, the kept frame's |
| 5. **When "holds" is read:** in the same pass as the take | one frame off at most: the shell stores it into an `AtomicBool` at each stage event and each tick, so at most one frame crosses an edge un-overlaid or overlaid while frames flow, and the keepalive reads the store at most one tick (50 ms) after the watch |
| 6. **None under SystemContext** (FR-164 D1) | kept: `Observed::holds` answers false there |
| 7. **N18:** the marker and `Tracked([rect])` damage in bench mode | kept, so `offer_screen` and the idle rule see a locked bench session as changing: on the stage, a locked bench session never idles. That is expected |
| 8. **No copy on the pass-through arm** | kept: `Arc::new(frame)`, `over`, `Arc::try_unwrap`. `over` hands back the same `Arc` when the lock does not hold, and a fresh one when it does, while the capture beneath it is kept by its own `Arc`: the source holds the only reference either way |

The cells: `peer::vp9_stage::tests::a_lock_edge_counts_its_key_frame_once` (2), the three
overlay cells of §14 (4, 5, 8), and `vp9s_code_on_the_pass_takes_no_lock_and_writes_no_line` (the
warm-up before `EncodeStage::spawn`).

The pair at 120 and 144 on neo16's WGC and the MacBook's scrap reads the capture's delivered
rate and its period's spread, off and on.

Detail: [remote-control.md §5.4, the capture's pace above 60](remote-control.md#the-captures-pace-above-60-fr-135-r12-second-part)
(each arm, the timer's three kinds, the scrap patch, and N18).

### One clock at every rate: `one_clock` (FR-167 D34, #5035)

The second part handed the pace over only on `high_refresh`, so every other staged capture ran
two clocks: the stage's cadence and, inside each ask, its backend's own gate. #5033's reading
(§14) measured what that costs at 30 and 60, where R4b's FFmpeg sessions and every VP9-444 one
run. D34 (taken 2026-12-16) moves the handover to a media path of its own, `one_clock`, at every
rate: `pace::dc_open` sets `Open::paced_by_stage` (renamed from `high_refresh`) on a paced open
that a stage paces, where `one_clock` is new. `high_refresh` keeps the rate above 60 and a Mac's
wait on delivery, and stands on `one_clock`.

| | `one_clock` | `high_refresh` |
|---|---|---|
| Stands on | `capture_wait`, `capture_stage` | `capture_wait`, `capture_stage`, `dc_sink`, `one_clock` |
| Its canary | `capture_wait,capture_stage,one_clock` | `capture_wait,capture_stage,dc_sink,high_refresh`, as before: the entry brings `one_clock` |
| Its kill switch | `rc_media_legacy=one_clock`, which sends `high_refresh` back too; across a mixed fleet `one_clock,high_refresh`, since an agent older than D34 reads `one_clock` as an unknown entry and hands the pace over on `high_refresh` (R12) | `rc_media_legacy=high_refresh`, which leaves `one_clock` as its own entry says |
| What it turns on | the capture paced by the stage's cadence alone, and the stage's fine wait (`capture::hires_wait`) | the ladder above 25 M, VideoToolbox's low delay, and a Mac's wait on delivery |
| A Mac | still held back by R4a (`mac_wakes_on_delivery` reads `high_refresh`): it opens unpaced, and hands nothing over | woken by its stream, in a pump that states its stage |

**How `high_refresh` brings it** (`media_paths::resolve_guarded`, #5034's review n3). A path
whose prerequisite is old is refused, so `high_refresh` standing on `one_clock` would have
refused every R12 canary as `requires:one_clock`, and a release that flipped `high_refresh`'s
default alone would never have taken it. Instead, where `high_refresh` is asked, by a canary entry
or by its flipped default (#5040's review, m1), and the list does not name `one_clock`, the lists
resolve a second time with `one_clock` added, and that answer stands only if `high_refresh` is new
in it.

```mermaid
flowchart TD
    L["rc_media_legacy, rc_media_canary<br/>and the crash guard's holds"] --> P1["resolve_pass on the lists as they are"]
    P1 --> Q{"high_refresh asked, by its entry<br/>or its flipped default, one_clock<br/>not named, and high_refresh did not take?"}
    Q -- "no" --> A1["that answer"]
    Q -- "yes" --> P2["resolve_pass again,<br/>one_clock added"]
    P2 --> R{"high_refresh new in it?"}
    R -- "yes" --> A2["that answer: one_clock moves<br/>from canary to brought"]
    R -- "no" --> A1
```

- `brought` is never `canary`, so the crash guard records only the entries the list names, and a
  held `high_refresh` entry brings nothing while its default is off (with the default on, the held
  entry's path goes to that default, which brings, as D23's guard does with any path). The
  session's media-paths line names it last.
- A release that flips `high_refresh`'s default with `one_clock`'s still off takes it where the
  three under it are new, as before D34, and brings `one_clock` there
  (`a_flipped_high_refresh_default_brings_one_clock_where_the_three_under_it_are_new`); what held
  the default back holds it still: a sink still off, a legacy `one_clock`, `high_refresh` or a path
  under them, and the crash guard's hold on a `one_clock` entry. That last is the one exception
  to D23's "as with no entry", and it errs to the old code (#5040's review, n5): a held `one_clock`
  entry holds the flip back, where no entry would bring `one_clock` and run it.
- `one_clock` comes last of `high_refresh`'s requirements in `MediaPath::ALL`'s order and stands
  on a subset of them, so a list that names neither resolves as before D34, its refusals
  included; the one difference is `one_clock` among the paths a legacy `capture_wait` or
  `capture_stage` implies. The cell `every_list_without_one_clock_resolves_as_before_d34` holds
  every even subset of the other seventeen names to a model of the old resolve, under this build and
  under two that flip `high_refresh`'s default (alone, and with the three under it).

**A capture with no clock never reaches a pump's own loop** (#5034's review m2). Before D34 only a
`high_refresh` canary could open a capture with no gate of its own; under D34 every staged session
can, once the path is on. That "a capture that no stage paces keeps its gate" rested on the shape
of each pump between its first open and its loop. Each data-channel pump now hands its own loop
what `capture::stage::at_own_loop` gives back, on the line before the loop: a capture opened for a
stage's pace is let go there with a warning (`FR-167 D34: a capture opened for a stage's pace
reached the pump's own loop`), and the loop's error arm reopens it stage-less, on the hold it read
again (FR-167 D32), with its gate. A
`StagedCapture`, the R4b stage that FFmpeg's loop reads, answers `false` and passes as it was.

- **The let-go is counted** (#5040's review, n2): `at_own_loop` takes the pump's session and
  writes a capture rung into its `rc:media-plan`, `<backend> -> <backend>` marked `capture` with
  the reason `d34:let_go_at_own_loop` (`stage::LET_GO_AT_OWN_LOOP`), as D32's stage-held reopen
  writes `d32:held_at_stage_reopen`. A capture kept writes nothing.
- **What the let-go trusts is held** (#5040's review, m4). The let-go and `no_stage` read each
  capture's own `paced_by_stage()`; a capture that dropped its gate on `Open::paced_by_stage` and
  kept the trait's `false` would pass both with no clock. `pace`'s
  `every_capture_that_drops_its_gate_for_a_stage_answers_paced_by_stage_itself` reads every `.rs`
  file under `src`: each `impl ScreenCapture for` is in one of its two lists (scrap, WGC and the
  SYSTEM context's drop their gate; DRM, the portal, the synthetic, `NoopCapture`,
  `StagedCapture` and `Unstaged` keep `false`), and a new one fails until it is listed; each
  that drops its gate overrides `paced_by_stage`; one that takes its frames from another capture
  delegates it; and the product's reads of an `Open`'s `paced_by_stage` are the four it names.
- **The fine wait's cost and its timer's life** (#5035's risk 2, #5040's review m2), now that
  every staged session waits on it: `stage`'s
  `a_staged_session_at_30_makes_one_timer_waits_once_a_tick_and_does_not_spin` runs a stage at 30
  for a second, and reads a test-only ledger that `capture::hires_wait` keeps per thread. A stage
  that paces its capture makes ONE timer, on its own thread at its first fine wait, and drops it
  with its run; it waits at most once a tick, each wait within `FINE` and the timer's slack; and
  its thread is on the CPU for under a quarter of the time it ran, so it sleeps and never spins.
  A stage that does not pace its capture makes none. The cost on a real Windows timer is still the
  pair's to read (#5035's AC4).

**The GREEN** (`peer::vp9_stage::two_clocks::with_one_clock_every_staged_arm_reads_its_target`,
ignored, about three minutes). Each backend's gate is the product's own decision,
`pace::dc_open(true, true, ..)` under each canary. On master's code `one_clock` was an unknown
entry, so both arms ran their backend's gate, and the cell failed on all twelve: at 30 / 60 a
second, WGC's legacy gate handed 29.17 / 57.67-57.83, scrap on X11 29.00 / 57.67, scrap on DXGI
27.33-27.50 / 51.50-51.83, and SYSTEM GDI's bucket 30.00 / 60.00 on a second clock. On this
build (frames handed to the stage a second, and their interval's p90; a range spans the 60 and
144 Hz panels):

| Arm | 30 fps, off | 30 fps, `one_clock` | 60 fps, off | 60 fps, `one_clock` |
|---|---|---|---|---|
| WGC (off: the legacy gate) | 29.00-29.33, 34.8-35.0 ms | **30.00**, 33.4 ms | 57.67-57.83, 17.6-17.7 ms | **60.00**, 16.7 ms |
| scrap on X11, a 3 ms grab (off: the period from the ask) | 29.17, 35.0 ms | **30.00**, 33.4 ms | 57.67, 17.8 ms | **60.00**, 16.7 ms |
| scrap on DXGI, a 2 ms grab (off: the period from the arrival) | 27.50, 37.0 ms | **30.00**, 33.4 ms | 51.33-51.83, 19.6-19.7 ms | **60.00**, 16.7 ms |
| SYSTEM GDI, an 8 ms blit (off: its bucket) | 30.00, 34.2 ms | **30.00**, 33.4 ms | 60.00, 17.7 ms | **60.00**, 16.7 ms |

On `one_clock` every arm is on the stage's cadence alone (`Gate::Stage`), and the stage took
every frame it was handed. GDI's bucket already kept the rate; what it gains is the p90, part of
which is the fine wait's, not the clock's (§14's third caveat).

The cells: `media_paths`'s `one_clock_is_built_and_off_until_a_canary_asks_with_the_wait_and_the_stage`,
`r12_s_canary_strings_resolve_as_before_and_bring_one_clock` and the model above; `pace`'s
`only_a_paced_dc_open_that_a_stage_paces_hands_the_pace_to_the_stage`,
`with_one_clock_on_an_open_no_stage_paces_keeps_each_backend_s_gate`,
`with_one_clock_unnamed_every_open_hands_over_where_r12_s_did` and
`each_dc_pump_lets_a_capture_opened_for_a_stage_s_pace_go_at_its_own_loop`; `stage`'s two
`at_a_pump_s_own_loop_…` cells; and `vp9_stage`'s
`each_open_states_staged_from_one_decision_read_before_the_first` over `one_clock`. The pair, at
30 and 60 on the FFmpeg arms, is `scripts/rc-pair.cjs`'s `D34`; the reading's caveats are §14's.

### The counter: every frame captured and not encoded (#5036)

R12's read on the MacBook at 120 (#4986's diagnosis) found the FFmpeg data-channel pump capturing
far more frames than it encoded, with no field naming where the rest went. #5036 names them, with
no switch, since it only counts: the encode path reads none of it.

| Field on the FFmpeg DC heartbeat | Says |
|---|---|
| `frames_unencoded` | this window's frames captured, or held as a keepalive, and not encoded, by why: `[viewer, drain, stale, no_encoder, encode_error, replaced, reopened]` (`media_window::Unencoded`); `None` with `stats` old |
| `avg_capture_per_captured_ms` | every ask's time, empties included, over the frames captured (`0.0` over none), beside `avg_capture_ms`, which divides the same time by the frames encoded and keeps that denominator |

```mermaid
flowchart LR
    ST["the stage's slot<br/>replaced: Staged::replaced"] -->|"the take: Took::replaced"| C["the pump's capture<br/>frames_captured"]
    C --> X{"five ways out<br/>before the encode"}
    X -->|"viewer · drain · stale<br/>no_encoder · encode_error"| U["frames_unencoded<br/>media_window::unencoded"]
    X --> E["the encode<br/>frames_encoded"]
    ST -.->|"replaced"| U
    R["a reopen of the stage<br/>drains the slot"] -.->|"reopened: Stage::take_drained"| U
```

The first five slots close each window: Δ`frames_captured` + `frames_keepalive` = Δ`frames_encoded`
+ their sum. `replaced` and `reopened` count frames the pump never held, so a staged session's
captures are Δ`frames_captured` + `replaced` + `reopened`, up to the frames waiting in the slot at a
line's two edges. The three ways out that pause FR-119's trial count through
`media_window::dropped`, which pauses it first. A cell reads the pump's code, comments left out, and
holds every way out to its count
(`every_exit_between_the_ffmpeg_pump_s_capture_and_its_encode_counts_its_frame` in `peer.rs`), and
a second one proves that it fails on each form of a way out with no count: a one-line let-else's
`continue`, a labelled one, one where the pass already holds its frame, a count gone, commented
out or of another stage (`the_exit_cell_fails_on_each_uncounted_way_out`). What it does not cover:
the VP9 pump, the RTP pump, and R8's encode stage, whose three uncounted exits are R8's
(#5003). Detail: [remote-control.md §11.13](remote-control.md#1113-what-a-session-did-and-each-window-of-it-fr-135-r0).

### The viewer's cap paces the capture: `viewer_pace` (FR-167 D35a, #5551)

Once a second the browser says how many frames it decoded and whether it fell behind, and the
agent keeps a cap from it. Without this path the pump turns the cap into a whole number and drops
that share of its frames after the capture (`encode::viewer_rate`, rc.188). With it the capture is
asked at the cap itself and nothing is dropped behind it.

| The capture | The viewer's cap | Sent without the path | Sent with it |
|---|---|---|---|
| 60 | 50 | 30 | 50 |
| 120 | 96 | 60 | 96 |

```mermaid
flowchart LR
  V["rc:decodestat,<br/>one a second from each viewer"] -->|"as it arrives"| C["that viewer's own cap<br/>viewer_pace::Pace"]
  Q["the age and the queue<br/>on the link"] -->|"once a window"| D["the link's part, rc.188's divisor<br/>ViewerRateController"]
  C --> M["the lowest one<br/>RateGovernor::follow_viewers"]
  D --> M
  M -->|"a capture stage"| S["the stage's cadence<br/>Stage::viewer_cap"]
  M -->|"no stage"| P["the pump holds its asks<br/>ViewerPace::ask_at"]
  S --> K["the capture, at the cap"]
  P --> K
  K --> E["the encode:<br/>every frame captured"]
```

- **Two seams, one rate.** A stage takes the cap as one more limit on its cadence, beside the
  pump's own pace; the lowest holds. With no stage the pump waits for the cap's tick before it
  asks. The backend's own gate cannot take the cap: SYSTEM's DXGI arm and the portal have none that
  takes a rate, and at 60 and under the others count whole milliseconds. It stays at the session's
  rate, above the cap, where it holds nothing back.
- **A new cap restarts nothing.** The grid moves in place, so no frame is lost and none come in a
  burst. A cap moves once a report at most, and a move of one frame a second is passed on.
- **Each viewer's cap is stepped by that viewer's reports, once each, as they arrive**
  (`ViewerFeedback::store_report`), and not by the pump's own window. The page closes its second on
  its own clock and the pump on another, so a report was up to a second old by phase alone when the
  window read it, and a second with no report in it looked like a clean one. Several viewers of a
  stream step apart, each on its own clock, and the lowest cap counts.

What one report does to the cap:

| The report | The cap | Why |
|---|---|---|
| Behind | half the rate | room for the backlog, whatever the limit is |
| Behind at half too | a sixteenth under what the viewer decoded, and no lower than `ROOMLERD_VIEWER_RATE_MIN_FPS` sends | half was too much |
| Behind, and the first one after the cap moved | stays | it covers time before the move, and its `struggling` two windows. The next one covers none of it, if it is less than a second under way |
| Keeps up, and took three quarters of the cap | back to the rate | the backlog is gone |
| Keeps up with less, twice in a row | back to the rate | the screen is still. It says nothing about the viewer |
| Keeps up with less, 300 times in a row, under a limit | the full rate, on trial | the limit is old |
| None came | stays | a silent viewer has not said that it keeps up |

**What a viewer decodes while it drops frames is no measure of what it can take.** The web page drops
a frame at 67 ms of backlog and then waits for a key frame, so in the window that says so it decodes
half its limit or less. So no limit is read from such a number; it is found by trying:

| The viewer falls behind | Taken for | What follows |
|---|---|---|
| before three reports took this rate | a limit | the cap comes to rest at half the rate, and tries upwards from there |
| at a rate that had held for three | a stutter: a garbage collection, another tab, a busy laptop | the rate stays. Of the wait for the next try a quarter is left, and with none left the limit is forgotten |
| as a movement opens after a still screen, at the full rate | a slow start: the decoder wakes, a large key frame comes | the rate stays. The fourth such movement in a row is a limit; a report between them that the viewer got every frame ends the row |
| as a movement opens, at a rest | a stutter | it was offered no more than it takes |
| in a try above the rest | the limit it was | the rest goes down a sixteenth and the wait doubles, up to 48 reports |
| on trial at the full rate, after a long still screen | the old limit; as a movement opens, perhaps a slow start | nothing that was known changes. The slow start gets one more trial |
| for its link, not its decoder | no limit | rc.188's cut, window for window, since a queue has to drain |

A try comes after as many reports that took the rest as the wait says. It goes up by the gap to the
full rate over the wait, and by a sixteenth at least, so a limit that is sure is tried in small steps.
A try that holds for three reports is the new rest, and the next step is twice as large. Seconds of
a still screen count for none of this, so over short bursts of movement a wait lasts minutes.

**A limit does not outlive five still minutes.** After 300 reports in a row that did not take the cap, it
goes to the full rate at once, on trial. Three reports that take it end the limit. If it fails, the rest,
the wait and what of it had passed stand as they were, and a try that was under way starts anew. A trial
that fails as a movement opens may have met no more than a slow start: the decoder wakes, or a large key
frame comes. It gets one more, with the still screen after that movement. One that fails later in a movement
gets none, and two are all until the next long pause. So a limit that is still there costs one or two short
spells after such a pause and sinks no further. It is a count and no clock: a still screen has its report
each second too, since the last frame is sent again (`IDLE_KEEPALIVE`). While the capture waits, as with the
display off, no report comes and the count stands.

The old climb could not stay: it came back to the full rate about every six windows, which behind the
skip cost 30 frames a second, and with each step in the picture puts a viewer good for 50 of 60 over its
limit in a fifth of its windows or more (`the_climb_as_it_was_hunts_once_each_step_reaches_the_picture`).

**What a real browser showed** (#5553, 2027-01-01): a throwaway lab on hosted runners, a real daemon and a
headless Chrome, off and on in the same build. The encoder is x264 behind a VA-API stand-in, the
viewer's limit is made in front of the browser's decoder, and the page is #5612's in both arms, since on
the page before it one slow key frame stuck either arm (1.9 frames a second). Two passes an arm, four of
parts 4 and 5 at 120; the lowest and the highest stand here.

| The viewer | A second | Off | On |
|---|---|---|---|
| Good for 50 of 60 | sent | 31.0 to 33.0 | 45.8 to 48.0 |
| Good for 96 of 120 | sent | 69.7 to 71.8 | 87.2 |
| Stuck for 2 s in every 20 | sent, over ten minutes | 47.9 to 48.0 | 56.1 to 56.2 |
| Five seconds of motion a minute, slow in the first two, at 60 | decoded in motion | 13.4 | 30.9 to 31.0 |
| The same at 120 | decoded in motion | 17.1 to 18.9 | 61.7 to 62.4 |
| The same with a video in a corner, at 60 | decoded in motion | 12.3 to 13.6 | 29.9 to 30.7 |
| The same at 120 | decoded in motion | 17.7 to 21.1 | 62.1 to 63.3 |
| Good for 20 of 60, in motion without a pause | decoded; seconds that struggled | 9.6; 31 % | 17.9; 3 % |
| The same with its reports 500 and 900 ms late | decoded; seconds that struggled | 9.7 to 9.9; 34 to 35 % | 17.5 to 17.8; 4 to 5 % |
| One key frame of 120 ms, at 60 | decoded | 56.9 | 58.3 |

**What the lab did not run.** It had one form: the FFmpeg data-channel pump in H.264, one viewer, a direct
path, no capture stage and no encode stage. Every other form is held by cells alone. And five of its rows,
the one stuck for 2 s and the four with short movements, would also be met by a path that never caps.
They show that this cap does less harm than today's. That it is a good one is shown by the rows of a viewer
with a limit. On the cells' page, decoded a second and the windows that struggled:

| The viewer | Off | On | On, never a cap |
|---|---|---|---|
| Stuck for 2 s in every 20 | 43.8 | 53.0 | 54.8 |
| Five seconds of motion a minute, at 60 and at 120 | 14.3 and 19.6 | 32.2 and 63.0 | 39.7 and 77.2 |
| The same with a video in a corner | 13.2 and 17.2 | 32.5 and 63.4 | 39.7 and 77.3 |
| Good for 50 of 60 | 26.4; 22 % | 45.8; 2 % | 39.7; 100 % |
| Good for 96 of 120 | 56.2; 19 % | 84.2; 2 % | 73.9; 100 % |
| Good for 20 of 60 | 10.8; 32 % | 17.6; 4 % | 11.3; 100 % |

**Where it can be worse than off.** These come from a model of the page, over 1,148 viewers it was not
shaped on. Its figures for the lab's own cases are within 3 frames a second of the means above. The lab
did not read these.

- **Movements of 2 to 3 s with a slow start, most at 120 and above.** 37 of the 1,148 viewers decoded over
  1 frame a second less than off, by 10.6 at the worst, and 28 of them are such movements: the cut for the
  slow start falls into the one good second.
- **A viewer with a limit, in movements of seconds.** In 75 of the 1,148 over 5 points more of the windows
  struggled than off, 33 points at the worst. 60 of them decoded as much as off or more: a limit is found by
  trying, and a movement of a few seconds can be the try.
- **The half minute after a limit has ended.** Off is back at the full rate in 5 to 8 s; the path tries its
  way up, 27 s in the middle and 61 s at most. These are seconds of motion.
- **Work after a pause of less than five minutes.** The old limit is still there and its wait counts motion
  only, so in movements of 2 s it can hold for minutes. After a longer pause it does not: a viewer good for 20
  of 60 for a minute, then ten still minutes, then 2 s of scrolling in every 10 with nothing slow any more,
  got 18.5, 19.0 and 36.5 frames a second in the first three minutes of it, and gets 60 now, as off
  (`a_limit_from_before_a_long_pause_does_not_hold_the_work_after_it`). Where the first of those movements is
  slow for 1.5 s it gets 59.0 in the first minute, as off, and 60 after it
  (`a_slow_start_after_a_long_pause_does_not_bring_the_old_limit_back`).
- **A limit that is still there after such a pause** costs a failed trial, a spell of 2 to 3 s, and one more
  where the work after the pause has pauses too. In the mean of seven viewers, frames a second decoded in
  motion and windows that struggle, against no trial at all: a single movement of seconds after each pause,
  11 fewer, 33 at the worst, and 20 points more; a minute of short movements, 5 fewer and 8 points more, half
  of it for the second trial; a minute without a pause, 1 fewer and 2 points more. All three stay better than
  off in the mean. The worst against off is a viewer good for 96 of 120 in single movements of 2 s: 2.6
  frames under it.
- **An old limit, and a slow start of every movement after the pause.** In movements of 2 s that are slow for
  their first second no trial holds, and the limit goes by the ordinary tries alone. Once good for 20 of 60,
  the viewer sees 18.5 to 20.8 a second in the first three minutes against 28.4 to 30.2 off; once good for 50
  of 120, 45.1 and 45.7 in the second and third against 60.0 and 57.6, where it was 49.9 and 52.3 without the
  trials. In movements of 5 s it sees more than off from the second minute on.
- **A deep limit that comes and goes by the half minute**, in motion without a pause. On the cells' page a
  viewer good for 20 of 60 in 60 s of every 120 sees 25.2 a second against 32.7 off; good for 50 of 120, 54.9
  against 66.8. Fewer of its windows struggle.
- **A viewer of a shared stream that falls silent** holds the stream at its last cap, where off is back in 5
  to 9 s. A dead path is let go after about 4 s, and a cap under a third of the rate spills that viewer
  after 10 windows. At a third or more nothing ends it while its session lives. No ordinary way for a live
  page to fall silent is known.
- **A limit that wavers by a quarter of itself** struggles in 10 to 12 % of its windows, where a fixed one
  does in 3 to 5 %.
- **A slow key frame** needs #5612's page on either arm. Without it the viewer stays at 2 frames a second.
- **A floor set by hand** (`ROOMLERD_VIEWER_RATE_MIN_FPS`) over what the viewer takes leaves it struggling,
  as it does off.

So nobody turns it on, not as a canary either, before the same pairs are read on real hardware with a viewer
whose own decoder is the limit. At least one pair needs a capture stage, and #5612's page has to be on the
server by then.

- **The spill gate** reads each viewer's cap as the divisor that would send it.
- **FR-119's trial takes no frame the cap spaced.** Its gaps are the viewer's, and the verdict is
  kept as a fact about the host.
- **The keepalive waits for two frames of the paced capture**, where that is longer than its 60 ms
  (a cap under 34), or a moving screen would be sent twice.
- **A key frame** was never dropped by the skip, and now no frame is.
- **The encoder stays built for the session's rate**, so a frame gets the bits it got before.

| | |
|---|---|
| Turn it on | `rc_media_canary=viewer_pace`; `rc_media_legacy=viewer_pace` sends it back |
| In the log | `FR-167 D35a: the viewer's cap paces the capture`, with `from_fps`, `to_fps`, `own_cap_fps`, `followers_cap_fps` and `staged`, only when the rate moves |
| On the cap's own line | `skip_divisor=1`, and `frames_skipped_decode` standing still. The line ends in `viewer-rate fps cap` in each loop, and comes only in a window where the cap moved, the viewer or its link struggled, or a drain began |
| On the heartbeat | the `viewer` slot of `frames_unencoded` at 0. #5036's sum still closes |
| Off | every cap, skip, frame and log line as before (`off_every_cap_every_skip_and_every_frame_is_as_before`) |

The cells are `encode::viewer_pace_cells`, which takes each rule apart on short rows of reports and runs
the pump's clock against model viewers; `encode::viewer_pace_page_cells`, which runs a whole session
against the page's worker on a clock of its own, in the lab's scenes; and `capture::stage`'s
`a_viewer_s_cap_paces_the_cadence_and_moves_nothing_else` and
`a_cap_is_the_stage_s_clock_alone_and_its_end_is_heard_at_once`. Its pair in the field, off and on, is owed: a
person's devices and a real decoder that is too slow, which the lab stands in for.

---

## 13. R5: two D3D11 devices on one adapter (FR-167)

FR-135 designed R5 (its §6.3) and did not build it; FR-167 builds it (§3.1). A QSV cell's GPU
input is a pool derived from the capture's own D3D11 device. So a thread waiting in
`AcquireNextFrame` holds the device's lock in front of every encoder call, and a capture rebuild at
a lock edge reopens the encoder, 0.6-0.9 s on Iris Xe. R5 gives the encoder a device B of its own,
made by the capture adapter's LUID, and hands each frame across in a keyed-mutex texture shared by
NT handle.

**PR 1, the proof** (#5000). A form no child has opened never opens in the daemon, so the first
PR is the `gpu-shared` child and the process's one proof of it, and nothing a session sends:

| Part | Where | What |
|---|---|---|
| The hand-off | `capture/gpu_shared.rs`: `SharedSlots`, `device_on_luid`, `acquire_sync` | device B by A's adapter LUID; the slots made on A and opened on B at setup; `AcquireSync`'s answer read raw, so `WAIT_TIMEOUT` and `WAIT_ABANDONED` are no hold |
| The child | `encode/caps/shared.rs`: `prove` | the devices, the slots, then each cell opened on B and fed four frames A wrote, then the teardown. Its answer counts only from a child that ended clean |
| The process's proof | `encode/caps/shared.rs`: `ensure`, `Proof` | asked once per process, on a thread of its own; a crash, a kill or a timeout fails it for the process, logged once and never retried |
| The gate | `encode/ffmpeg/gpu_input.rs`: `shared_gate` | an encoder on a marked device B takes GPU frames only for a cell the proof admits; any other reads `input_reason=unproven`, `detail=gpu_shared:<why>` |
| The diagnostic | `roomlerd gpu-shared-smoke` | the child by hand, and a planted fault (`--fault <step>`) |

**When the child runs**, R5's own design under FR-167's D23, taken on 2026-12-15 with no decision
number of its own. D23 keeps a media path's one read site at a session's open, so
the child runs neither at the daemon's start nor in the probe, and `zero_copy_shared` stays a key
a push may turn on:

1. The child is the signed daemon binary in child mode: `roomlerd caps-probe` with
   `ROOMLERD_CAPS_PHASE=gpu-shared`, spawned from the first session whose paths say
   `zero_copy_shared`.
2. Once per process, behind a guard. A crash or a timeout fails the proof for the process: no
   retry, and no second child.
3. The session that triggers it never waits on the child, and stays on one device.
4. The result reaches the gate (PR 1) and the session's counters (PR 2); a failed proof is logged
   once, plainly.

A verdict file that outlives the process is left for later.

**PR 2, the hand-off** (#5010, built and off). The SYSTEM worker's DXGI-direct arm, for a session
whose `zero_copy_shared` is on. `dc_open` (`capture/pace.rs`) reads the path once into
`Open.zero_copy_shared`, and the worker makes the session's home from it (`home_for`,
`system_context/zero_copy_shared.rs`). With the path off it makes none, and no existing test
changes behaviour. Its anchors by line are in
[encoders.md](encoders.md#the-sessions-form-pr-2-fr-167-d29), which reads at master.

- **The claim**, once a capture, at its first DXGI-direct open, held for the capture's life, so
  a pump's reopen of its capture reads it again (`Home::at_open` and
  `claim`, `system_context/zero_copy_shared.rs`). The session takes device B only
  where the proof covers every proven GPU-input cell of the panel adapter's vendor, and at least
  one. Otherwise it keeps one device, and the claim's info line names why: `zero_copy_off`,
  `cross_adapter`, `no_cell`, `running` (the first session, whose open started the child),
  `failed` or `not_proven:<cell>`
  ([encoders.md](encoders.md#the-sessions-form-pr-2-fr-167-d29)).
- **The exclusion runs both ways** (#5010). Whichever of R5 and R17's route claims a session first
  holds it for its life: R5 refuses a session the route took (`cross_adapter`), and the route
  refuses one R5 holds (`zero_copy_shared`, read through `holds` at each of its opens). A held
  frame's branch order is one pure function, `route`: a shared claim wins, so a claimed session's
  misses and falls go to the CPU, never across.
- **The form: a copy into B's own pool, on the capture thread** (FR-167 D29). FR-135 §6.3 drew the
  encoder taking the slot on B. That would put a keyed-mutex wait into every consumer's frame path
  and hold the slot across convert and encode, which FR-70 M3 and D28 forbid. D29 amends that row
  of §6.3's diagram.

```mermaid
sequenceDiagram
  participant A as Capture thread, device A
  participant S as Slot n, keyed mutex
  participant B as Capture thread, device B
  participant E as Encode, device B
  A->>A: AcquireNextFrame, a real wait that holds only A's lock
  A->>S: AcquireSync(slot's key, 20 ms), copy the frame in, ReleaseSync(1), Flush A
  B->>S: AcquireSync(1, 0 ms), at once or a miss
  alt B has the slot
    B->>B: copy slot n into a texture of B's own pool, ReleaseSync(0), Flush B
    B->>E: an ordinary pooled frame on B
    E->>E: convert and encode on B, with no keyed mutex
  else a miss
    B->>E: this frame on the CPU, counted as sync_timeouts
    Note over A,E: three misses running, or B, its pool or the slots not made: CPU frames for 60 s, then a retry that makes the slots again
  end
```

- **B never waits** (`B_SYNC_MS`, `capture/gpu_shared.rs`). Measured on
  WARP in #5010's CI: an `AcquireSync` that waits holds the device's lock, and B is the encoder's
  device. B's acquire comes right after A's release and flush on the same thread, and on WARP it
  took 200 of 200 frames at 0 ms.
- **A claimed session never hands out a frame of A's own pool**, which the encoder on B would
  follow to A, not even with GPU frames turned off at a later open (those go out on the CPU). A
  new A makes the slots again, and so do a fall and A's timeout on a slot; a new LUID, or a
  removed B, rebuilds B make before break (a ladder entry, `device_b:rebuilt`), and the encoder
  follows it once.
- **The capture waits for real, where the claim takes B.** The session is not held to the poll
  for GPU frames only where its claim will take device B (`shares_with`, `capture/pace.rs`): the
  hold and the claim read one predicate, `covers` (`encode/caps/shared.rs`, FR-167 D31, #5014),
  and the hold is read at every capture (re)open, by one walk that R17's hold reads too (FR-167
  D32, #5025).
- **The child proves what runs.** Its `handoff:<cell>` step hands each frame over through the same
  `SharedSlots::hand_over` (`capture/gpu_shared.rs`), so the proof's key
  covers the B-side copy.

**The counters**: one INFO line every 30 s while claimed, beside the worker's `calls` line
(`window_line`, `system_context/zero_copy_shared.rs`):

| Field | What |
|---|---|
| `form` | `shared` while frames go out on B, `cpu` after a fall |
| `frames`, `cpu_frames` | the window's frames on B, and on the CPU |
| `handoff_p50_us`, `handoff_p90_us` | the whole hand-off on the capture thread |
| `a_us_p50` | A's acquire, copy, release and flush |
| `b_us_p50`, `b_us_p99`, `b_us_max` | B's acquire, copy, release and flush: a lock tail on B shows here |
| `sync_timeouts`, `abandoned`, `sync_failed` | the misses, by the keyed mutex's answer |
| `falls`, `b_rebuilds`, `slots_made` | the falls to the CPU, B rebuilt, the slots made again |

**The flip's shape** is `rc_media_canary=capture_wait,zero_copy_shared` on an Intel canary, which
#5006's pushable canary flips per device after agent 0.4.249. Its pair is FR-167 §9's R5 row:
about 15,500 calls per 30 s and a 0.6-0.9 s reopen at a lock edge, against at most 2,000 calls,
encode p90 within ±0.5 ms and no reopen. The session form's frame p50 and p90 are read against one
device on the same host, with the bar of §6.3's +0.3-0.5 ms plus B's copy (`b_us_p50`). Where
Intel reads worse with the copy, R5 stays on one device there, by cell.

The pair's run sheet reads the pace's `shares=` and `why=` beside the claim's info line. They
read one predicate (FR-167 D31, #5014): the hold reads the proof, then walks to the adapter that
owns the primary output, the one the capture's device A is made on, and asks what the claim
asks of that vendor's cells. Since FR-167 D32 (#5025) the hold is read again at each reopen of
the capture (a capture error, a persisted transport flip, R4b's stage), so each claim line
pairs with the `shares=` read just before its capture opened. The one exception is a capture
stage's reopen that the hold would now hold: it stays paced and says so
(`d32:held_at_stage_reopen` on the plan's ladder, one entry a reopen, up to four a session on a
cap of its own), and that capture is neither side of the pair. At such a reopen the hold's read
writes R4a's line first, `capture_wait is on, and this session's pump keeps its own sleeps`
(`dc_capture_wait_on`), and D32's line right after it, `the stage keeps its capture paced`: read
D32's. It overrides R4a's, and that capture waits paced, on CPU frames.
For each capture, `shares=true` comes with a
claimed session, and `shares=false` with a claim refusal, with no claim read at all
(`why=not_asked` before the first session's ask, or a capture on the scrap rung), or with a
claimed session where the proof answered between the pump's read and the capture's ask (sleeps
only). **`shares=true` beside a claim refusal** is now a panel that moved between the hold's
read and the capture's first DXGI-direct open, about a second at most on a healthy start and a
re-climb's 5 s or more after a fall to GDI: that session waits and keeps one device, so every
frame is read back, and it is neither side of the pair. Before #5014 the hold read only whether the proof
answered every cell it was asked, and a build without it can show that pairing on an NVIDIA
output after an Intel session, or for a cell adopted after the proof.

> ⚠️ **S13 is not measured on Intel.** Smart App Control on the Intel iGPU host refuses any
> unsigned program, read again on 2026-12-15 (FR-135 §13), so no bench runs there. R5's canary on
> that host answers S13 in the signed daemon, before any QSV cell moves to two devices (D2, D16).

Detail: [encoders.md, the `gpu-shared` phase](encoders.md#the-gpu-shared-phase-a-cells-gpu-input-on-a-second-device-fr-167-r5)
(the child's steps, the proof, the gate's words, the diagnostic).

---

## 14. R8, first part: the encode stage and the session controller (FR-167)

> R8 came after this doc's pin, so this section names its code by name and never by line. Its
> design is #4984's (FR-70's M3b, built inside R8 by FR-167 D25); its interface is #5003's.

R8 takes the FFmpeg DC pump's frame path off the runtime. The first PR of #5002 (#5003) builds it
behind `encode_stage` and leaves it **off**. Part 2 (#5004) puts the VP9 4:4:4 loop on the same
stage.

```mermaid
flowchart LR
    CAP["capture stage (R4b)<br/>LatestSlot"] --> ST["encode stage<br/>an OS thread: rc-enc-&lt;session&gt;"]
    ST -- "StageEvent, bounded try_send" --> CT["session controller<br/>a runtime task: RateGovernor, RateMove"]
    CT -- "publish" --> PC["PlanCell<br/>a seqlock over atomics"]
    PC -- "load, once a pass" --> ST
    ST -- "submit" --> SK["DcSink (R7)"]
    ST -- "try_send" --> FO["FanOutSink (I6)<br/>a task: the pipeline's lock"]
    ST -. "a replacement" .-> BL["builder thread<br/>rc-build-&lt;session&gt;"]
```

| | The old pump (`rc_media_legacy=encode_stage`) | The stage |
|---|---|---|
| Where the frame path runs | the pump's async task, on the runtime | `EncodeStage::run` on its own thread (`encode/stage.rs`): it never awaits |
| Who decides | the pump, inline: the governor's tick, the four roads of a rate move, the dims and frame-rate moves, the key frame's sources | the controller (`encode/controller.rs`), from the stage's events, in the pump's order. The stage applies the plan and decides nothing (FR-135 rule 3) |
| How the decision reaches the encoder | at once, in the same pass | through the plan: `PlanCell::publish`, read by `PlanCell::load` at the next pass. The AIMD samples the same fact (the sink's free places, read at the gate and carried in `Encoded`) at an instant earlier than the old pump's by the pace and the take (at most `TAKE_WAIT`, #5008 review m2), and its move lands one frame later |
| The capacity gate while shut | a 2 ms sleep and a skip a pass | a 2 ms pass and one `GateSkip` a pass, each at its own instant (design §3: a park would be a law change) |
| The sink's own `Full` | R7's park | the same park, on I1 (`wake_when_ready`, registered once at the thread's start) |
| The followers | `fan_out` and `followers_congested` under the pipeline's mutex, every pass | `FanOutSink` (`media_share.rs`): the stage `try_send`s each unit to a task that fans out under the lock, and reads the congestion as an atomic the task keeps. A unit lost to a full queue desyncs the followers, who wait for a key frame (I6) |
| A rebuild-bound rate move | a background swap, or inline when `bg_rebuild=0` | always a replacement off the thread (`spawn_build`), adopted at a frame boundary (make-before-break, FR-70 M2) |
| Log lines from the pass | written in the pass | none: the controller writes each from the event that carries its facts (FR-167 D28). The AIMD's move is `FR-135 R8: set_bitrate (AIMD)` at INFO with the old line's fields (`ceiling_bps`, `target_bps`, `why`, `deferred`), and FR-148's timeline reads both (#5008 review m5). The old loop's lines for a held target's landing ("deferred bitrate scheduled", "applied at quiet") have no line on this arm |

- **The plan the stage reads** (`StageFields` in `encode/plan.rs`): the target, the keepalive, the
  chroma, `idr_epoch` and `reopen_epoch` (an ask survives a republish), `skip_divisor`,
  `drain_until`, `rate_adopt_after` (FR-62's quiet), `gate_hold`, the pace, the open's and the
  swap's frame rates, `replace_bps` (design §4: a dims or frame-rate replacement opens under the
  NEW dims' ceiling), `encoder_seq`, and the open's answer (`open_ask`, `open_for`, `open_bps`).
- **`encoder_seq`.** The stage counts its encoders, one at each open and each adoption, and the
  controller mirrors the count from `Built` and `Adopted`. The stage applies a plan's rate, dims
  and frame-rate moves only when the plan names its own count, so a plan produced before the
  controller heard of a new encoder never re-rates it to the old dims' rate (FR-70 M3a.4).
- **A plan rate is acted on once.** A rate replacement that failed is not asked again until the
  controller moves the plan, and a rate equal to the one the encoder runs at makes no call, so
  no reconfigure and no key frame. The stage acts on it on a pass the gate shut too, as the old
  loop started its swap at its top, before its gate (#5008 review M5): a decrease taken in
  congestion does not wait for the gate to open.
- **A swap on the rung the encoder runs at is no swap** (`RateMove::schedule`, #5008 review M5).
  The old pump's tick hands out a target nearly every frame, changed or not, and on a
  rebuild-bound encoder each one is the wanted swap; its `rebuild_spec` started nothing when the
  target coarsened to the live rung. The controller keeps that rule by the session's ladder and
  leaves the run rate where it was. Without it, the stage was asked for the live rate (no call,
  no `Adopted`, and the swap pending for the rest of the session) or for a rate within the rung
  (no spec: a failed replacement and its warning every `SWAP_MIN_INTERVAL`).
- **The open asks first.** At `FrameStep::Open` the stage sends `OpenAsked` once per dims and
  drops the frame; the controller answers in the plan with `plan::open_rate` under the ceiling at
  those dims, ticking first on a rebuild (M3a.4). The stage opens on the answer, one pass later.
  ⚠️ That costs a frame at each open and about one frame interval of time to first frame, at the
  start and at each open; R8's pair reads both (time to first frame, and the dims change's stall,
  on both arms).
- **The drain** (FR-59 P4) runs before the take, not after it: the slot keeps only the newest
  frame, so the first frame after the drain is the freshest.
- **FR-148's hold** under `path_model on` (lab only) reaches the stage one frame late, through
  `gate_hold`. Under `off`, the fleet's, it is always false.

**The switch** sits in `media_pump_ffmpeg_dc`, after its setup and before its loop, and is read
once a session. A session it takes never enters the loop: the pump's task becomes the session
shell (`run` in `peer/encode_stage.rs`), handed the state the setup built (the governor, the pair
memory, FR-119's grant, the capture stage, the sink), so both arms open a session from the same
state. Off, the loop runs as it did, the switch's read apart. A session the stage cannot stand on
keeps the loop, logs one line naming why, and says it in `rc:media-plan` (`path_refused`: the
path leaves `new`, and `refused` gains `encode_stage:<why>`, #5008 review M1), so the viewer's
half and the pair read the arm the session runs:

| Refusal | When |
|---|---|
| `encode_stage:no_capture_stage` | R4b started no stage for the session (a Mac, GPU frames, a capture that is unavailable) |
| `encode_stage:requires:bg_rebuild` | `bg_rebuild=0` or `bg_rebuild_constrained=0`: the stage never rebuilds inline, so a device that turned either off keeps the loop that honours it |
| `encode_stage:requires:dc_sink` | no sink; `media_paths` already refuses the canary without `dc_sink`, so this one is defensive |

```mermaid
sequenceDiagram
    participant P as media_pump_ffmpeg_dc
    participant S as session shell (the pump's task)
    participant E as stage thread
    P->>P: its setup, as the loop has it
    P->>S: ShellState::new, FfmpegHooks (the pump's own state)
    S->>S: prime: the controller's first plan into the cell
    P->>E: EncodeStage::spawn
    loop each event, and each 50 ms tick
        E-->>S: StageEvent (try_send, bounded)
        S->>S: the controller's steps in the pump's order, FFmpeg's hooks
        S-->>E: PlanCell::publish, when the plan's epoch moved
    end
    E-->>S: Exited (why)
    S-->>P: run returns why
    P->>P: after_exit: a stopped capture ends as the old loop ended it
```

- **The shell is generic** (`ShellHooks`): the controller's drive, the key-frame sources, the
  transport recheck, `rc:video-info` and `rc:media-plan` are the shell's, and what one codec keeps
  beside the law is its hooks. FFmpeg's (`FfmpegHooks`, `peer/encode_stage_ffmpeg.rs`) carry
  FR-119's grant and its verdicts, idle refine and the settle key frame, the QP fold, FR-35's pair
  memory and opener line, and the heartbeat. Part 2's VP9 session runs the same shell with its own.
- **The first plan is the controller's.** The cell is made with `Plan::placeholder`, and the shell
  publishes the controller's plan (`ShellState::prime`) before the stage's thread starts, so the
  stage's first pass never runs under budgets that shut nothing.
- **The heartbeat reads alike on both arms**: the same line, message and fields, from the stage's
  2 s window. FR-70 M3a's shadow fields (`plan_divergences`, `plan_stale_*`, `plan_lags`) are left
  out, because the plan is the decision and nothing shadows it; `plan_epoch` stays, and
  `encode_stage = true` and `stage_events_lost` are added.
- ⚠️ **Two steps land one step later than on the old loop**, because the stage encodes before the
  shell hears of the frame: the settle key frame (rc.187) rides the keepalive after the first of a
  settle, 60 ms on, and idle refine's lift reaches the stage in the next plan, not in the
  keepalive that decided it. Both re-encode a still screen, so the picture is the same.
- **A stage that ends says why** (`ExitWhy`). An encoder past its rebuilds and an open that found
  no encoder reach `rc:media-plan` as on the old loop. A stopped capture ends through `after_exit`:
  the person's stop at the screen as their Disconnect (FR-93 P6c), any other stop with FR-80's
  notice to every viewer. A stage thread that cannot start is an encoder fault with its reason.
  The stage's last word is `Exited`, sent blocking; a channel that closes without it is a thread
  that unwound (a panic in the pass or in the FFI under it), and the shell ends the session's
  media as an encoder fault (`STAGE_UNWOUND`, #5008 review m1), never as a stop.
- **The event channel holds `EVENT_DEPTH` (2,048) events**: over four seconds of the shut gate's
  2 ms passes, and seventeen of frames at 120. Its events are of two kinds (#5008 review M2):

  | Kind | Events | On a full channel |
  |---|---|---|
  | Transitions (`StageEvent::must_deliver`) | `OpenAsked`, `Built`, `Adopted`, and every `Fault` but `EventsLost` | held in order on the stage, sent ahead of anything newer when room returns; never dropped while the stage runs. The one past `MUST_DEPTH` (256) held is not held: the stage ends at its next pass with the reason `MUST_OVERFLOW`, after sending the ones it held, so nothing runs on the state it carried (#5008 review P2-6) |
  | Samples | `Encoded`, `GateSkip`, `Dropped`, `Note`, `Stall`, `Window`, `Screen` | a counted loss, reported first when room returns (`stage_events_lost`), never silent |

  A lost transition would have left the controller on the old encoder: its plans would name an
  `encoder_seq` the stage no longer runs, and the stage would refuse every rate and dims move
  for the rest of the session. The shell takes at most `EVENT_BATCH` (the channel's depth) events
  a wake before the plan's publish and the tick get their turn, so a stage that keeps the
  channel full never starves them; the channel keeps its order across the cap. The tick's turn
  goes by the clock: one that is due at a batch's end runs there (#5377). Left to `select!`'s
  random order, a due tick got one turn in three, with no bound on its wait.

  rc.97's key frame does not hang on a sample. A pass that drops its frame because the sink's
  channel is not open sends `Dropped{NotOpen}`, which asks the controller for a key frame, and
  also sets the stage's own resync, as a shed does. So the first frame handed over after the
  channel opens is a key frame even when that event was a lost sample (#5008 review P2-5): the
  old loop's ask was an atomic, which nothing loses.
- **The stall verdict rides each event** (`stalls_total`), so FR-79's `AgentStalled` reads the
  stage's passes as it read the pump's.
- **What the old pump and its M1 thread did beside the encode, the stage does for every codec:**
  - *FR-101's screen leg.* The old pumps call `session_idle::note_frame` on each real capture, which
    takes the screen's lock and can write a line. The stage's pass takes the sample instead
    (`EncodeStage::offer_screen`: `session_idle::sample`, at most once a second and only while a
    live session has an idle limit, `session_idle::armed`) and hands it over as
    `StageEvent::Screen`; the shell notes it (`session_idle::note_sample`: the claim and the fold
    under the screen's lock, and the line). Without it, a session whose only activity is the
    screen would read idle and could be ended while someone watches it. Two costs move, both
    small against a limit counted in minutes: the claim that keeps a screen to one sample a
    second now comes after the grid's reads, so a screen two pumps share is read by each; and a
    drain takes no frame, so it takes no sample.
  - *FR-112 P1's clock.* The stage's thread asks for its clock first thing, before any open, by what
    encodes on it (`StageBackend::HARDWARE`, M1's `EncoderOps::HARDWARE`), as M1's encoder thread
    does (`encode::clock::ask_for_encoder_thread`). On Linux the threads it starts afterwards
    inherit the clamp: libvpx's workers, an FFmpeg open's own threads, and the builder's, which
    M1's thread did not start.

> ⚠️ **The locks in the frame path are named** (FR-167 D28), none held across a wait, and the pass
> writes no log line. Three source tests fail on any other: `the_stage_loop_decides_nothing_and_takes_no_lock`
> (the pass), `the_capture_reader_takes_only_the_named_short_locks` (R4b's reader), and
> `the_passs_callees_take_no_lock_and_write_no_line` (what the pass calls: the sink, the
> followers, the gate, the opener, the plan cell's read, the screen's sample, and the encoder's
> code under `Ops`, #5008 review M3).

| On the pass | What it takes | Why it may |
|---|---|---|
| R4b's slot and its `commands`, `facts`, `due` and `stopped` | a short mutex each | the capture stage's hand-off (R4b) |
| The sink's park (R7, I1) | tokio's `Notify` waiter list | the park is the wait; the list is held only to register |
| An open | `OpenTrail` | at an open only, for `rc:media-plan`'s trail |
| `PlanCell::load_or` | nothing: a seqlock read, at most 64 spins and 4 yields while a publish is under way, then the last plan (#5008 review m3) | a publish never holds the pass |
| A `try_send` to the shell or to `FanOutSink` | the channel's atomics; the wake of an idle task from outside the runtime takes tokio's scheduler queue lock | a short lock in tokio, never a wait |
| `set_bitrate` in place | two `tracing::debug!` lines (the reconfigure and its key frame) | debug only, off on the fleet; its rebuild arm never runs on the pass, as the stage replaces off the thread |
| The encoder's caps | nothing: read once at the open into `Ops::caps` (#5008 review M3) | `reconfig_forces_idr()` reads the environment (`node_env`), which takes the process's lock: it ran every pass, through `facts()` |
| GPU frames: `Frame::cpu()`'s readback warning, FR-118's device-move reopen lines in `encode_sync` | a log line | unreachable today: a session with GPU frames is refused `encode_stage:no_capture_stage`. They are D28 rows to answer before GPU frames reach the stage |

**The proofs** (#4984 §8), in the PR. Each test in an M6 row (#5008 review M6) was seen red by its own mutation, which its doc comment names with the CI job that showed it:

| Claim | Test |
|---|---|
| The loop decides nothing and takes no lock | `encode::stage::tests::the_stage_loop_decides_nothing_and_takes_no_lock`, `…::the_capture_reader_takes_only_the_named_short_locks` |
| The same targets, the applied rate one frame later | `encode::sim::tests::the_b0_cells_keep_their_law_through_the_controller_and_the_plan_cell`: the B0 cells' samples through two real governors, the pump's order and its own ceiling chain (`rate_plan`, `effective_ceiling`, the area floor, the split) against the controller and the plan cell, and each plan's frame rate against the pump's pace. Open-loop on purpose: closed, the lag feeds back, which the pair reads |
| The rate roads on a rebuild-bound encoder (#5008 review M5) | `encode::sim::tests::the_b0_cells_keep_their_rate_roads_on_a_rebuild_bound_encoder`: the same samples, constrained and direct, with motion coming and going, through the controller and a model of the stage's replacement, against `OldRoads`, the old loop's roads transcribed from its text (the loop top's adoption and schedule, the gate arm, the tick's arms, the quiet flush, `rebuild_spec`'s rung). The target, the held target, the swap in flight and the rate the encoder runs at agree after every sample. It must cross the live rung's road (`no_rung_move > 0`, #5008 review P2-7). Its one departure, B3 as one rule, is counted (`--nocapture`; at R8 part 1's head: 62 swaps, 6,341 held samples, 77 wanted swaps on the live rung, and 0 samples where B3 mattered). With `encode::stage::tests::a_rate_replacement_starts_and_lands_while_the_gate_is_shut` and the rung's cell in `…::controller::tests::a_held_target_never_survives_a_newer_one` |
| Transitions never drop; samples are a counted loss (#5008 review M2) | `encode::stage::tests::transitions_must_deliver_and_samples_may_be_lost`, `…::a_full_channel_holds_the_transitions_and_the_session_opens_and_moves`, `…::a_backlog_past_its_depth_ends_the_stage_with_a_reason_after_the_held_ones` |
| A full channel across the channel's open still hands a key frame first (rc.97, #5008 review P2-5) | `encode::stage::tests::a_full_channel_across_the_channels_open_still_hands_a_key_frame_first` |
| A publish under way costs the pass a bound (#5008 review m3) | `encode::plan::tests::a_publish_under_way_costs_the_stages_read_a_bound_and_the_last_plan` |
| What the pass calls takes no lock and writes no line (#5008 review M3) | `encode::stage::tests::the_passs_callees_take_no_lock_and_write_no_line` |
| The gate's cadence | `encode::stage::tests::the_gate_passes_every_two_ms_while_shut_one_skip_a_pass` |
| B3, one rule | `encode::controller::tests::a_held_target_never_survives_a_newer_one` |
| The dims rate (design §4) | `encode::controller::tests::a_dims_replacement_from_the_plan_is_not_re_rated_by_the_next_tick`, and the stage's `a_plan_for_another_encoder_moves_neither_its_rate_nor_its_dims` |
| The plan cell is read whole | `encode::plan::tests::a_plan_cell_load_is_always_one_plan_whole` |
| The FFmpeg loop's own code on the pass takes no lock and writes no line | `encode::stage::tests::ffmpegs_code_on_the_pass_takes_no_lock_and_writes_no_line`: its backend over M1's encoder and R4b's reader as its source |
| FR-101's screen leg on the on arm, for every codec | `encode::stage::tests::the_screen_leg_is_sampled_on_the_pass_once_a_second_while_a_limit_runs`, `…::every_codec_on_the_stage_notes_the_screen_leg_through_the_shell`, and the two halves against `note_frame` (#5008 review P2-2): `session_idle::tests::the_stages_two_halves_read_the_screen_as_note_frame_does` |
| FR-112 P1: the stage's thread asks for its clock | `encode::stage::tests::the_stage_thread_asks_for_its_clock_first_as_m1s_encoder_thread_does` |
| The shell's tick: one beat after a slow one, never a burst and no spin; a full channel and a steady stream never starve it; a publish, and a tick that is due, at least every `EVENT_BATCH` events (M6, P1; #5377) | `peer::encode_stage::m6_tests::a_slow_tick_is_followed_by_the_next_beat_not_a_burst_and_nothing_spins`, `…::a_full_channel_and_a_steady_stream_never_starve_the_tick`, `…::a_channel_kept_full_still_gets_a_publish_every_batch_and_the_tick` |
| The stage's end reaches the plan with its reason; a stage that ends without a word is an encoder fault, `STAGE_UNWOUND` (M6, P2, m1) | `peer::encode_stage::m6_tests::the_stages_end_reaches_the_plan_with_its_reason`, `…::a_stage_that_ends_without_a_word_is_an_encoder_fault_in_the_plan` |
| A hook that panics ends the shell and stops the stage (M6, P3) | `peer::encode_stage::m6_tests::a_hook_that_panics_ends_the_shell_and_stops_the_stage` |
| Lost samples are counted, and the transitions held ahead of them land: the plan names its encoder, `rc:media-plan` its cell (M6, P5, M2) | `peer::encode_stage::m6_tests::lost_samples_are_counted_and_the_transitions_held_ahead_of_them_land` |
| Every key-frame source asks one key frame and is consumed (the viewer, the lock edge both ways, a joiner, rc.97's `NotOpen`), and a viewer's ask reaches the stage's plan within a tick (M6, P4) | `peer::encode_stage::m6_tests::each_key_frame_source_asks_one_key_frame_and_is_consumed`, `…::a_viewers_ask_reaches_the_stages_plan_within_a_tick` |
| A capture that stopped tells the viewers (FR-80) and stops the plan; one stopped at the screen ends the session as `ShareStop` with no fault (FR-93 P6c) (M6, P6) | `peer::encode_stage::m6_tests::a_capture_that_stopped_tells_the_viewers_and_stops_the_plan`, `…::a_capture_stopped_at_the_screen_ends_the_session_and_tells_no_fault` |
| The FFmpeg hooks' heartbeat takes the old loop's steps in its order (M6, P7) | `peer::encode_stage_ffmpeg::m6_tests::the_ffmpeg_hooks_heartbeat_takes_the_old_loops_steps_in_its_order` |
| The opener gets the plan's open, its chroma and the session's `high_refresh` scope; a failed open is a fault with every candidate it tried, R2's trail in order (M6, P6) | `encode::stage_ffmpeg::m6_tests::the_cascade_gets_the_plans_open_its_chroma_and_the_sessions_scope`, `…::a_failed_open_is_a_fault_with_every_candidate_it_tried` |

| | |
|---|---|
| Pumps | the FFmpeg DC pump; part 2 the VP9 4:4:4 pump |
| Stands on | `capture_wait`, `capture_stage` and `dc_sink`, refused `encode_stage:requires:<path>` without them; on both `bg_rebuild` knobs, refused `encode_stage:requires:bg_rebuild` when either is `0`; and on a capture stage the session started, refused `encode_stage:no_capture_stage` without one |
| Turn it on | `rc_media_canary=capture_wait,capture_stage,dc_sink,encode_stage`; `rc_media_legacy=encode_stage` keeps the old pump |

### Part 2: the VP9 4:4:4 loop on the same stage (#5004)

> Part 2 came after this doc's pin too: its code is named by function, never by line.

The libvpx pump (`media_pump_vp9_444_dc`) reads `encode_stage` once, after its start has run
(the capture opened, the notices sent, the pipeline registered, the transport read). On, it
hands the session to `peer::vp9_stage::run` and returns when the stage ends. Off, or refused for
the session by `vp9_stage::capture_stage`, its own loop runs: the switch read is the only change
to it. A refusal writes one line in part 1's words and says it in `rc:media-plan` as part 1's
does (`vp9_stage::refused` → `path_refused`: the path leaves `new`, `refused` gains
`encode_stage:<why>`, #5008 review P2-9), so the plan names the stage only for a session the
stage runs. The reasons (`vp9_stage::refusal`):

| Refusal | When |
|---|---|
| `encode_stage:no_capture_stage` | R4a holds the host back (a Mac, GPU frames that do not land), so R4b's stage cannot run |
| `encode_stage:requires:bg_rebuild` | `bg_rebuild=0` or `bg_rebuild_constrained=0`: the stage never rebuilds inline, so a device that turned either off keeps the old loop, as on FFmpeg's switch |
| `encode_stage:capture_unavailable` | the capture the pump opened cannot capture (FR-80's notice went out at its start) |
| `encode_stage:capture_stage_not_started` | R4b's stage thread did not start |
| `encode_stage:rtp_track` | the session is on the RTP track, which the stage never runs: written where every RTP session's plan says so (`media_plan::on_rtp_track`), only when its keys named `encode_stage` |

A session that follows another's pipeline (`media_share::try_join`) reaches no switch of its own,
so its plan names what its leader runs (#5009 review m3, `media_plan::follow_leader`). At the join,
and again when the leader is refused after it, a follower whose keys named `encode_stage` drops it
from `new` and gains the leader's reason in `refused`: `encode_stage:<the leader's why>`, or
`encode_stage:leader_off` for a leader whose plan never named the stage. The second road is
`path_refused`, which reaches the leader's followers through `media_share::followers_of`, because
both pumps' switches come well after they own their pipeline. A follower of a leader on the stage
keeps it, and so does one that joined a leader still before its switch, until that switch refuses
it. The rule is the same on FFmpeg's pipelines. Its one named gap is the reverse case: a follower
whose own keys left the stage out, of a leader that runs it, is left as it is. One daemon's
sessions share their keys, so only a configuration change between the two sessions' starts can
part them, and it is the same change that `leader_off` covers.

The capture moves onto R4b's stage as the pump opened it. VP9-444 runs at 30 or 60
(`vp9_444_target_fps`), never above 60, so R12 buys it no rate: what R12 gives it is **one
clock** (#5033). R12's second part (#5011) drops the backend's gate only where the pump states
`staged` before its first open, so the VP9-444 pump decides its stage there, as FFmpeg's does
(`vp9_stage::Opens::decide`): the switch first, then the capture stage and both `bg_rebuild`
knobs (`vp9_stage::Staging`).

| Open | What it opens | On `one_clock` (`high_refresh` brings it), staged |
|---|---|---|
| The first | `Opens::first`: `staged` from the decision, on the hold read at that open (FR-167 D32's walk) | the stage's cadence alone |
| The stage's reopen (`vp9_stage::capture_stage`'s opener) | `Opens::restage`: the hold read again by that reopen's walk (`dc_restage`, FR-167 D32), then the first open's `Open`, so a reopen never gates otherwise than the first | the stage's cadence alone |
| The pump's own reopen, its capture-error arm's | `dc_open(<the hold read again>, false, ..)`, made at the reopen on the hold `dc_reopen` read (FR-167 D32): it runs only with no stage | the backend's gate |
| Any, with `encode_stage` or `one_clock` off | master's open (`staged: false`), the OFF arm unchanged | the stage's cadence and the backend's gate, as before R12 |

A capture that opens unavailable keeps the pump's loop (`capture_unavailable`, read after the
open), and so does a stage that does not start (`capture_stage_not_started`); `stage::no_stage`
lets a capture opened for the stage's pace go, and the pump's error arm reopens it with its
gate. Since FR-167 D34 the pump's own loop does the same at its entry (`stage::at_own_loop`,
§12), whatever road reached it. A Mac keeps R4a's hold, so it never reaches the stage.

**Why one clock (#5033's reading).** Each backend's `next_frame` was copied with its gate, put on
R4b's real stage and fed to libvpx at 30 and 60. The ignored cell is
`peer::vp9_stage::two_clocks`: a model over a synthetic panel, with the grab costs assumed.

| Arm | 30 fps: captured /s | 60 fps: captured /s |
|---|---|---|
| any backend, the stage alone | 30.00 | 60.00 |
| WGC, legacy gate (the default) | 29.17 | 57.7-58.0 |
| WGC, slot-first gate · SYSTEM GDI, its bucket | 30.00 | 60.00 |
| scrap on X11, the period from the ask | 29.17 | 57.2-58.0 |
| scrap on DXGI, the period from the arrival | 27.2-27.5 | 51.3-51.5 |

A gate's whole-millisecond period (33 ms at 30, 16 ms at 60) has 0.33 ms of slack under the
cadence at 30 and 0.67 ms at 60. Its sleep overshoots by about 1.5 ms, more than either, and is
stamped after the overshoot, so the lateness builds until `FrameCadence::admit` resets the grid,
and from then on the gate is the clock. With `high_refresh` off every staged capture, FFmpeg's
included, ran the two clocks; FR-167 D34 (taken 2026-12-16) gives one clock wherever a stage
paces, at every rate, behind `one_clock` (§12).

The reading has three caveats (#5034's review, n2):

- every arm ran in WSL, so the 1.5 ms overshoot is Linux tokio's timer, not Windows';
- WGC's own 16 ms `MinUpdateInterval` floor was left out of the model, and it is not neutral at
  144 Hz;
- the one-clock arm also turns on the stage's fine wait (`capture::hires_wait`), so part of its
  p90 gain is the timer's, not the clock's.

```mermaid
flowchart LR
    P["media_pump_vp9_444_dc<br/>its start, then the switch"] -- "encode_stage on" --> R["vp9_stage::run"]
    P -- "off, or refused" --> OLD["the old loop, unchanged"]
    R --> CAP["capture stage (R4b)<br/>LockOverlay around its reader"]
    R --> ST["encode stage<br/>VpxOpener, VpxBackend (libvpx)"]
    R --> SH["session shell<br/>Vp9Hooks: RateLaw::Vp9"]
    ST -- "submit" --> SK["DcSink (R7)<br/>the watermark as a fact"]
```

| | The old VP9 pump | On the stage |
|---|---|---|
| A dims change | `Vp9Encoder::new_with_fps_chroma` inline, the frame waiting out the open (R8's RED, FR-135 §7.5) | `VpxBackend::spec_for` always answers, so the replacement opens on the builder thread at the new dims and `VpxBackend::adopt` takes it at a frame boundary (make-before-break) |
| An open that fails | `Vp9Encoder::new failed — pump exits`, nothing to the viewer | `VpxOpener::open`'s `OpenFault`, its trail naming `libvpx-vp9` (`media_plan::note_candidate_failed`): `ExitWhy::NoEncoder`, and `rc:media-plan`'s `no_encoder` |
| An encode error | `VP9-444 encode error — pump exits`, nothing to the viewer | rc.443's ladder on the stage (retry, then a fresh open); past it `ExitWhy::EncoderFault`, and `rc:media-plan`'s `encoder_fault` |
| A rate move | `set_bitrate` in place | the same: `RateMoveCost::InPlace { idr: false }` |
| The ceiling | the pump's block before its tick | `RateLaw::Vp9` (`SessionController::vp9_ceiling_at`): the base by the area and the rate the encoder runs at, ×1.5 at 4:4:4, the quality pick's curve floor-merged across the pipeline, the relay cap, the area floor, the shared split; no learner, no deep-rung bias |
| The pace | `pace_software` at each heartbeat (30 access units) | the same step every 30 encoded frames (`Vp9Hooks::on_encoded`); the plan carries `paced_software_fps` (`law_paced_fps`) |
| The byte gate | none (`byte_gate` false): the channel's capacity and the followers only | the plan's triple unbounded (`unbounded_plan`), so only the capacity, the followers and FR-148's hold shut the gate |
| A transport flip | the cap, the watermark and the worst quality (`set_max_quantizer`, FR-74 P3) moved in place | the controller's `constrained`, the watermark on the shell's tick, and `StageBackend::apply_profile` told once per change of `plan.stage.constrained`: in place, no reopen |
| The send | the `video-bytes` mutex per frame (D26's scope) | R7's `DcSink` at the old depths (2 on a relay, 8 direct); the followers through `FanOutSink` |
| The watermark shed | `buffered_amount() > dc_buffered_high` → the frame shed, the AIMD's cut, a key frame for a referenced frame | `DcSink::set_watermark`: over it `submit` refuses `Full`, which is the stage's existing shed. 256 KiB on a relay, 1 MiB direct, none while FR-148's budget acts (`DeliverySampler::budget_acts`); counted apart (`SinkFacts::watermark_sheds`) |
| The lock overlay (rc.26) | substituted after the resample, on every frame it coded, the keepalive's re-encode included | `LockOverlay`, a `FrameSource` around R4b's reader, which decides the stage's keepalive too (`FrameSource::keepalive`, #5009 review M1): a lock with no new frame codes the overlay at the next keepalive, and an unlock onto a still screen codes the desktop beneath it, kept from the last frame taken under the lock. The shell stores the lock watch into an atomic at each event and at its tick (`SHELL_TICK`, 50 ms), so an edge reaches the pass at most one tick after the watch, against the lock's 2 s poll. The substitution is `lock_overlay::over`, the pumps' one gate (CPY-16, #5011; §12 lists what it keeps), and the edge's key frame is counted in the session's telemetry as the old pump counted it (`LockEdge`) |
| The idle limit's screen leg (FR-101 P4b-2) | `session_idle::note_frame` on each real capture: the screen's lock, and a line when the screen turns active | the stage's, as for every codec (part 1, FR-167 D28): the pass samples at most once a second while a limit runs (`EncodeStage::offer_screen`, `session_idle::sample`: the grid's reads, no lock) and hands the sample over as `StageEvent::Screen`; the shell notes it (`session_idle::note_sample`: the claim and the fold under the screen's lock, the line). VP9's hooks note nothing themselves. The pass samples what `LockOverlay` hands it: while the lock holds, the overlay |
| The capture-time steps | where the pump took the frame, upstream of its drops: the media window's real and keepalive counts, the settle gate's episode (rc.187) | the shell's `captured` for a frame encoded or dropped after the take: the window's counts in the shell, the settle gate in `Vp9Hooks::on_captured` |
| A capture error | stopped at the screen ends the session (FR-93 P6c); any other reopens the capture after a backoff, without end | R4b's stage reopens a lost capture through the pump's own open; when the stage ends, `encode_stage::after_exit`: stopped at the screen ends the session, a capture the stage stopped tells the viewers its reason (the unavailable notice, `rc:media-plan`'s `capture_stopped`) |
| The first frame's plan | read inline by the loop's first pass | `ShellState::prime` publishes the controller's first plan before the stage's thread starts, so no pass reads `Plan::placeholder`; the followers' fan-out task (`FanOutTask`) is aborted when the session ends |
| An odd side | the frame dropped | the encoder opens at the even crop and codes the frame at it (`Vp9Encoder::bgra_to_yuv` takes a frame one pixel over) |
| The scene change, the motion boost (rc.39/43/45) | INFO lines from the loop | inside `VpxBackend::encode`; counted in `VpxTelemetry` and written by the heartbeat (D28) |
| The key-frame asks in `keyframe_requests` (`rc:session.stats`) | `note_keyframe` at four asks: the lock edge, the settle, the scene change (rc.234's opt-in), and each shed of a referenced frame (`layering::on_shed` at the unopened channel's two arms, the watermark and the queue's `Full`) | the same four (#5031, #5009 review pass 2, N1). The lock edge (`LockEdge`) and the settle (`Vp9Hooks::on_captured`) count where the shell asks them. `KeyframeAsks` counts what the stage reports: each `Encoded::resync_asks` (a referenced shed, the watermark's included, and the chain rule's ask, which the old loop never made), each `DropWhy::NotOpen` drop, and the scene key frames read from `VpxTelemetry`'s atomic at each frame and each tick. So a pair reads `idr_count` against `keyframe_requests` alike on both arms. FFmpeg's old loop never counted a shed's ask, so its stage counts none either. Two residues: an `Encoded` lost on a full event channel loses its asks, as R0's `IdrCause::Resync` does (a stage fault, `stage_events_lost`); and under FR-148's layering (lab only) a discardable frame dropped before the open counts on the stage, where the old loop asked nothing for it |
| The heartbeat | every 30 access units (≈1 s): `VP9-444 DC pump heartbeat (≈1s window)`, its frame counters the session's totals | the stage's 2 s window under the old line's name, `VP9-444 DC pump heartbeat (encode stage, 2s window)`: every field of the old line with its old meaning (#5009 review m2): the counters as the session's totals, `frames_skipped_backpressure` every gate skip with the sheds, `scene_change_keyframes` and `dims_swaps` the session's; the governor's and the shadow's fields. The window's own numbers take new names (`frames_keepalive`, `scene_keyframes`, `dims_swaps_window`), the sheds count apart (`frames_shed`, `watermark_sheds`), the stage's stalled passes read `pump_stalls` as on FFmpeg's line, and its own `stage_events_lost`, with part 1's `encode_stage = true`, so a pair reads both arms alike and takes the arm from that field (`scripts/rc-pair.cjs`, whose self-test checks these fields) |
| FR-112 P1's clock | asked by FR-70 M1's encoder thread | the stage's, as for every codec (part 1): its thread asks before any open (`EncodeStage::spawn`), by `VpxBackend`'s `HARDWARE`, which is `false`. libvpx's opener asks none of its own, so the ask is one |

What part 2 added to the shared parts, each additive and inert on FFmpeg's law:

| Shared part | What | FFmpeg's arm |
|---|---|---|
| `encode/controller.rs` | `RateLaw` in `SessionFacts` (#5004 Q-A): the ceiling, the pace, the triple; `OpenerGrace::spent` | `RateLaw::Ffmpeg`: unchanged |
| `peer/encode_stage.rs` | `ShellHooks::law` and `ShellHooks::soft_cap` (the old pump's software cap, `sw_res_cap_long_edge`, in the dims plan's soft slot) | the defaults: FFmpeg's law, the governor's `auto_res_cap` |
| `encode/stage.rs` | `StageBackend::apply_profile` (Q-B); the hand-off records with `layering::record_bytes` and asks a key frame only for a shed of a referenced frame (Q-F) | a no-op; byte-identical off libvpx (`the_record_and_the_shed_ask_are_the_ffmpeg_pumps_off_libvpx`) |
| `media_sink.rs` | the watermark | 0: none |
| `encode/stage.rs` | `FrameSource::keepalive` (#5009 review M1): the source's say on what a keepalive codes, kept as the next keepalive's start | the default: R4b's reader hands the kept frame back, as before |
| `media_plan.rs`, `media_share.rs` | `follow_leader`, `followers_of` (#5009 review m3) | the same rule: a follower of a refused FFmpeg leader no longer names `encode_stage` either. The plan's words only; no road changes |
| `encode/sim.rs` (tests) | `SimOptions::depth` (#5009 review m4) | `None`: `CONSTRAINED_DEPTH`, as before |

- ⚠️ **The settle key frame (rc.187) lands one keepalive later.** The shell sees the keepalive
  after it was coded, so the key frame it asks is the next one (about 60 ms), where the old pump
  forced the keepalive itself.
- ⚠️ **FR-148 D51 B4g's charge is not on the stage** (#5004 Q-D). The old pump encodes through
  `encode_charged` where the budget acts (`path_model on`, lab only, held); everywhere else that
  is `encode_sync`, which the stage calls.
- ⚠️ **Under FR-148's budget the watermark is off**, so a frame over it is no longer counted as
  the watermark's firing in the budget's bounds; a shed over a set watermark counts as the
  channel's `Full` there.
- ⚠️ **The open asks first** (part 1): the session's first frame and a fresh open after an
  encoder fault each cost one frame. A dims change is not an open: it is a replacement.
- ⚠️ **Two things the VP9 session does on the stage that its old loop never did**, because the old
  loop had no capture stage: the shell folds R4b's capture rungs into R0's window
  (`MediaWindow::on_capture_rungs`) at each 2 s window, and a capture reopen that landed on the
  stage (`Stage::take_reopens`) sends `rc:video-info` again, with the new capture's arm (#3918).
  **Neither resets the viewer's decoder:** the rungs never leave the agent, and the viewer's
  `rc:video-info` handler replaces only the record its badge, its pointer's native size and its
  frame-rate answer read (`videoInfo` in `useRemoteControl.ts`). The worker configures its decoder
  from the stream itself (its `decoder-configured` message), so a second `rc:video-info` at the
  same codec and chroma configures nothing.
- ⚠️ **What the pass does not own stays below it** (FR-167 D28). VP9's own code on the pass, its
  frame source and its backend, takes no lock and writes no line
  (`vp9s_code_on_the_pass_takes_no_lock_and_writes_no_line`). Below the backend, libvpx's own
  lines stay where they were: a control that failed, and the worst-quality cap applied at a flip
  (`Vp9Encoder::set_max_quantizer`), as an FFmpeg open's are FFmpeg's. At an open, the session's
  own stall (FR-65), the encoder reads its environment, with its lines, as the old pump's open
  did. FR-112 P1's clock and FR-101's screen leg are the stage's, for every codec (part 1): the
  thread asks for its clock before any open, and the pass samples the screen and the shell notes
  it, so VP9's own blocks call neither `note_frame` nor `note_sample`, and its opener asks no clock.
- ⚠️ **While the host's screen is locked, the idle limit samples the overlay.** The stage's pass
  samples the frame its source hands it, and VP9's source is `LockOverlay`, so while the lock holds
  the sample is the overlay the viewer sees; the old pump's `note_frame` read the capture beneath
  it. A change behind the lock is not one a watcher is watching (`session_idle`'s rule), so on the
  stage it no longer keeps a locked session from reading idle. Input still counts while the lock
  screen suppresses it.

**The proofs** (#5004 AC3):

| Claim | Test |
|---|---|
| A dims change opens off the stage, never inline: one ask, one `Built`, no frame dropped | `encode::stage_vp9::tests::a_dims_change_opens_off_the_stage_and_never_inline` |
| A failed open ends the stage with its reason, and the trail names libvpx | `…::a_failed_open_ends_the_stage_with_its_reason`, `…::an_open_that_fails_names_libvpx_and_why` |
| The worst-quality cap follows the profile in place and across a replacement | `…::the_cap_follows_the_profile_in_place_and_across_a_replacement` |
| The boost rides the scene change and expires | `…::the_boost_rides_the_scene_change_and_expires` |
| An odd frame opens and codes at its even crop | `…::an_odd_frame_opens_and_codes_at_its_even_crop` |
| VP9's ceiling is the old pump's block | `encode::stage_vp9_cells::vp9s_ceiling_is_the_old_pumps_block` |
| The plan paces at the software pace, unbounded, its epoch held | `…::vp9s_plan_paces_at_the_software_pace`, `…::vp9s_plan_is_unbounded_and_its_epoch_holds` |
| A flip is told once, in place | `…::a_profile_flip_is_told_once_and_in_place` |
| The shed asks a key frame only for a referenced frame | `…::a_shed_asks_a_key_frame_only_for_a_referenced_frame` |
| The watermark refuses `Full` over it and counts apart | `media_sink::tests::the_watermark_refuses_full_over_it_and_counts_apart` |
| The switch's off arm: off by default, refused without the capture stage | `peer::vp9_stage::tests::off_by_default_and_refused_without_the_capture_stage` |
| Refused without a capture stage, under either `bg_rebuild` at `0`, or for a capture that is unavailable | `…::refused_without_a_capture_stage_under_either_bg_rebuild_or_unavailable` |
| A refused session's plan drops `encode_stage` from `new` and names why in `refused` (#5008 review P2-9) | `…::a_refused_session_takes_encode_stage_out_of_its_plan` |
| An RTP session's plan never names `encode_stage` in `new`, and a session its keys left off it gains no `refused` entry (P2-9) | `media_plan::tests::an_rtp_session_does_not_name_encode_stage_in_new` |
| The lock overlay replaces the frame only while the lock holds | `peer::vp9_stage::tests::the_lock_overlay_replaces_the_frame_only_while_the_lock_holds` |
| The lock overlay decides the keepalive too, from the frame kept beneath it (#5009 review M1) | `…::the_lock_overlay_decides_the_keepalive_too` |
| The lock edge's key frame counts in the session's telemetry once an edge, as the old pump's `gate` counted it (CPY-16, #5011) | `…::a_lock_edge_counts_its_key_frame_once` |
| `keyframe_requests` counts what the old pump counted, driven through the stage on libvpx: one per drop before the channel opens, one per referenced shed, one per scene key frame; and the hooks hand each of those events to `KeyframeAsks` (#5031; both red at master's count, which is 0) | `…::a_shed_and_a_scene_change_count_their_key_frames_as_the_old_pump_did`, `…::vp9s_hooks_count_the_stages_own_key_frame_asks` |
| On the stage, a lock with no new frame codes the overlay at the next keepalive, and an unlock onto a still screen codes the desktop (M1; each fails with the stage's keepalive taken off `FrameSource::keepalive`) | `…::a_lock_with_no_new_frame_shows_the_overlay_at_the_keepalive`, `…::an_unlock_onto_a_still_screen_shows_the_desktop_at_the_keepalive` |
| A follower's plan names what its leader runs: the leader refused before the join or after it, a leader whose plan never named the stage, a leader on it (m3; fails without `follow_leader`'s two calls) | `media_share::tests::a_followers_plan_names_what_its_leader_runs` |
| The B0 cells, recorded at the old loop's depths (2 on a relay, 8 direct), keep its law through `RateLaw::Vp9`'s controller and the plan cell: the target identical after every sample, the ceiling its block's, the open where its first tick put the encoder, each later frame at its rate of the sample before (part 1's one-frame lag) (m4) | `encode::sim::tests::the_b0_cells_keep_the_vp9_loops_law_through_the_stage` |
| VP9's own code on the pass takes no lock, writes no line and notes no screen sample (D28); libvpx's opener asks no clock: FR-101's screen leg and FR-112 P1's clock are the stage's (part 1's proofs above) | `…::vp9s_code_on_the_pass_takes_no_lock_and_writes_no_line` |
| The heartbeat's law is the old pump's: the software pace, FR-148's `note_plan` and `heartbeat`, no encode-pressure step | `…::vp9_takes_no_encode_pressure_step_on_either_arm` |
| The off arm's one shared touch: one `SCENE_KF` reader, read as the old pump read it | `encode::libvpx::tests::scene_kf_reads_as_the_old_pump_read_it` |

| | |
|---|---|
| Pumps | the libvpx VP9 4:4:4 pump. A VP9 session whose `vp9_qsv` opens runs on the FFmpeg pump, and part 1's switch |
| Stands on | the same paths as part 1's, read through the same entry; refused for a session (the old loop runs) where R4b's capture stage cannot run |
| Turn it on | the same canary as part 1's; `rc_media_legacy=encode_stage` keeps both old pumps |

---

## 15. R10, first part: the hello, the pick and the RTP track read the cell table (FR-167)

FR-135 §6.5 has one table of cells, and R9 built it beside the code (§7). R10 moves its readers
onto the rows in the order of [FR-167's D33](fr/FR-167-rc-media-pipeline-finished.md#d33-r10s-readers-in-the-order-they-flip-and-what-one-open-reports),
and retires Media Foundation under D3. Its first PR (#5029, #5028) flips the hello, the pick, the
RTP bind and the RTP open, behind `cell_table`, off by default. Its second (R10b, part 2 below)
flips the DataChannel's dispatcher and open. The GPU plan and the probe (R10c) and the hybrid rule
(R10d) come after them.

**What a session reads, by arm.**

| Reader | Off (the code as it was) | On |
|---|---|---|
| The hello's six probed fields | `caps::assemble` | `cell_table::hello_on`: `derive` over `rows_on` (every row but Media Foundation's) and the answer in force (`proofs_of_answer`, `knobs_of_answer`), written over the caps by `ProbedFields::write_into` in `Announcer::caps` |
| The pick | the request's (`peer::session_codec`: `pick_best_codec`'s union on a DataChannel, Dv1), read again at the offer by `picks_for_the_offer` | `cell_table::pick` at the offer, in `binding_at_the_offer`: a DataChannel binds its transport's codec, the RTP track H.264 first, then AV1 and HEVC, each only with a proven row the path opens, `encoder_preference` applied on the RTP track only (Dv14; its DataChannel half moves to R10b with the DataChannel's open and hello, D33's amendment) |
| The RTP bind | `rtp_track_codec`, then `rtp_track_unanswerable` refuses an offer without it | the same two, on the binding's codec; no row is the refusal `no_common_codec`, on both paths |
| The RTP open | `encode::open_for_codec`: Media Foundation's H.264 first, FFmpeg's HEVC cascade then Media Foundation's, AV1 on Media Foundation alone | `cell_table::open_rtp_rows`: the binding's rows in order, each one `Attempt` |

**When a session runs ON.** Its own arm, decided at its offer with its other paths
(`media_paths_for_session`), and the arm of the last hello the process sent
(`cell_table::arm::hello`), both on. The offer now decides the paths BEFORE the pick, since the
pick is the arm's. The hello's arm is read from the same two keys at each send, with no session's
mark (`RemoteConfigServices::cell_table_hello`), and a pushed change is news on the next beat. A
session the hello held back keeps the old readers, and `rc:media-plan` says so in `refused`
(`cell_table:hello`, `MediaPaths::with_hello_arm`), so a session never binds from rows no hello it
was offered rendered. A delegated GUI worker sends no hello of its own, so its sessions run the old
readers.

```mermaid
flowchart LR
  K["rc_media_canary names<br/>cell_table with the stage<br/>and the three under it"] --> H["the next hello or beat:<br/>rendered from the rows,<br/>no Media Foundation cell"]
  H --> A["arm::announced(on)"]
  O["a session's offer"] --> P["media_paths_for_session<br/>(own arm, crash guard)"]
  A --> P
  P -->|"both on"| B["cell_table::pick<br/>(the binding)"]
  P -->|"either off"| L["the request's pick,<br/>as before"]
  B -->|"no row"| R["refused:<br/>no_common_codec"]
  B -->|"RTP"| T["open_rtp_rows:<br/>the binding's rows in order"]
  T -->|"none opened"| N["a Noop: end_no_video<br/>ends it by name"]
```

**What one open reports.** Each row of the RTP binding ends in one `Attempt`: `Opened { hw }`
(the winner and the last attempt), `Refused { error }` (the backend's open failed) or
`Denied { list }` (`encoder_cells_deny` with the learned list refused it before any open, the one
predicate every entry point reads). Each is logged with its cell, and the walk goes to the
session's `rc:media-plan` (`media_plan::rtp_rows_tried`): each failed row an arrow by its cell's
name, to the cell that opened, or to `none` with `stopped`. With no row opened the pump gets a
Noop, and `end_no_video` ends the session before it paints (#3245), by the one name the wire
carries from a device for it, `no_common_codec`. D33 calls this end `no_cell`: a name of its own
needs the hub to forward it (`device_end_limit`) and the viewer to word it, a server and viewer
change outside R10a. A reopen that finds no row after the session painted keeps #3245's rule, the
viewer's stall watchdog, since that name tells the viewer its browser cannot decode. The binding is read again at each open from the session's codec and the answer
in force, so a row a later caps try withdrew is not an attempt; D33's `Unproven` comes with R10b,
whose opener carries the offer's binding.

**D3's cost, with it on.** No Media Foundation row is in the hello, the pick or an open. The
probe keeps opening Media Foundation in both arms until R10's delete PR, so an OFF session keeps
it exactly as before.

| Host | Loses | Runs instead |
|---|---|---|
| **every** Windows host, on the RTP track, NVENC, QSV and AMF hosts included: no FFmpeg H.264 row has the RTP path, and OFF's `auto` opens Media Foundation first | hardware H.264 (Media Foundation's) | OpenH264 on RTP, proven at L4 37 ms. The DataChannel's `data-channel-h264` is FFmpeg's, and unchanged |
| a session with `encoder_preference = hardware`, on the RTP track | hardware's meaning there: OFF opens Media Foundation first | OpenH264, as under `auto` |
| HEVC only through Media Foundation (`ROOMLERD_USE_FFMPEG=0`, or FFmpeg's HEVC denied) | `h265` in `codecs`, and HEVC on RTP | H.264 |
| any host, on RTP (AV1 opened through Media Foundation alone) | AV1 on RTP | a browser with neither H.264 nor HEVC is refused by name (`no_common_codec`) |

🛑 **`cell_table` is not canaried on a device whose sessions paint over RTP** (D33's canary hold,
#5029's review m3). D24's read failed on 2026-12-16, so R11 ports RTP and the hold stands. A
DataChannel-only device may take it.

**How it is held.**

| Cell | Holds |
|---|---|
| `a_session_binds_only_a_row_its_path_opens` (`encode/cell_table/tests.rs`) | R10a's RED, read in CI on #5029 with the pick wired to the old readers: 509 bindings on all 17 recorded hosts held a row their path does not open (437 Dv1 DataChannel binds, 64 RTP binds of Media Foundation's H.264, 8 with no row). Green on `pick`. Since the review it runs every preference, holds a chroma the path carries (4:2:0 alone on RTP, no 4:2:0 fallback for VP9 4:4:4), and fails a run where every pick refused |
| `every_advertised_transport_binds_under_every_preference` | its converse, R10's invariant (D33's amendment, #5029's review M1): under every preference and on every recorded hello, every transport the ON hello advertises binds at the offer, and the RTP track binds H.264 for a browser that lists it. Red before the fix, where `software` refused every FFmpeg DataChannel the hello advertised |
| `the_on_hello_is_recorded_and_rendered_byte_for_byte` | the fixtures' second column, `hello_cell_table`: the daemon's rendering from the answer and the table's from the findings, byte for byte, beside R9's gate over the OFF hello, whose column does not change |
| `the_on_hello_is_the_off_hello_less_media_foundation` | the ON hello is the OFF one less exactly Media Foundation's part (its `video_cells`, its `mf-*-hw` labels, a codec only it gave), and the same bytes on a host without it |
| `the_rtp_walk_reads_the_denylist_before_any_open_and_takes_the_first_that_opens`, `a_row_the_rtp_track_does_not_open_is_refused_by_name` (`encode/cell_table/open.rs`) | the RTP open's walk: a denied row is never opened, a refused one is an attempt, the first that opens wins; a family the track does not open is refused by name |
| `an_rtp_open_of_the_binding_names_each_row_it_tried` (`media_plan.rs`) | the RTP open's rows on the plan's ladder: each failed row an arrow by its cell, a later row a rebuild, none opened `stopped` |
| `an_on_offer_binds_the_rows_of_its_path` (`signaling.rs`) | the offer's binding: Dv1 closed, no Media Foundation row, a dropped transport, a GUI worker's session; since R10b `software` on both paths, where an FFmpeg DataChannel has no row, the ON hello does not carry it, and its offer runs OFF (`hello_on_carries`), while libvpx's binds |
| `cell_table_waits_for_a_hello_rendered_from_the_rows`, `cell_table_is_built_and_off_until_a_canary_asks_with_the_stage_below` (`media_paths.rs`) | the switch: built, off, standing on `encode_stage`, and held to the hello's arm |

| | |
|---|---|
| Entry | `cell_table` |
| Stands on | `encode_stage`, and through it `capture_wait`, `capture_stage` and `dc_sink`; refused `cell_table:requires:<path>` without them, and `cell_table:hello` while the hello's arm is off |
| Turn it on | `rc_media_canary=capture_wait,capture_stage,dc_sink,encode_stage,cell_table`; `rc_media_legacy=cell_table`, or `encode_stage`, keeps the old readers. Not on a device whose sessions paint over RTP until D24's read (above) |
| Its plan | an ON RTP session's `rc:media-plan` shows `cell_table` in `new` beside `encode_stage:rtp_track` in `refused`: correct, since the RTP track has no stage, and the stand exists for the DataChannel's opener |
| The hello's arm | per process, set when the caps are built (`cell_table::arm`), so a viewer can hold either arm's hello. A viewer of the ON hello whose session runs OFF is safe while the ON hello is a strict subset of the OFF one, which `the_on_hello_never_offers_what_the_off_one_lacks` holds under every preference since R10b; the arm goes per connection the day that cell fails. A viewer of the OFF hello whose session would run ON is safe because a DataChannel the ON hello lacks runs OFF (part 2). Since R10b it reads the crash guard too (below) |

### Part 2 (R10b): the DataChannel's dispatcher and its open read the binding (#5028)

R10's second PR flips D33's rows 4 and 5 for the DataChannel, behind the same `cell_table`, off
by default: the pump a session runs, and every open its stage makes, come from the binding its
offer made. The DataChannel's hello and the DataChannel half of `encoder_preference` (Dv14) move
in the same PR, as D33's amendment asked.

**What a DataChannel session reads, by arm.**

| Reader | Off (the code as it was) | On |
|---|---|---|
| The hello's DataChannel transports | `caps::assemble`, whatever the preference | `hello_on(caps, preference)`: a DataChannel transport only where `pick` binds it under the preference `run` resolved (`resolved_preference`); under `software` no FFmpeg DataChannel, and `data-channel-vp9-444` on libvpx's software rows. A transport goes with every `hw_encoders` name the viewer reads as it (`viewer_reads_as`: `ffmpeg-hevc_*`, `ffmpeg-av1_*`, `libvpx-vp9-444-sw`), which the viewer's `agentOffersDcTransport` turns back into the transport (the #5038 review's M1) |
| A DataChannel the ON hello lacks | (no such hello) | the session runs OFF, refused `cell_table:hello`: the hello's arm for a session is read once at its offer, and needs the ON hello for the process's preference to carry its transport (`hello_on_carries`). It was asked by a viewer of the OFF hello, and is served as that hello promised, never `no_common_codec` (M1 (c), m2) |
| The pick's preference | the RTP track's rows only | both paths: `software` keeps the rows the hello calls software. Dv6 calls FFmpeg's `vp9_vaapi` software where the build has no QSV, so under `software` a VA-API host keeps hardware VP9 in its binding and pre-opens it, as OFF does (n4) |
| The pump | `media_pump`'s four arms, by the negotiated transport, and `vp9_qsv`'s probe open in the daemon for `data-channel-vp9-444` | `peer::dc_on::run`, at the pump's spawn: the family of the binding's first row (`cell_table::dispatch`), with one pre-open where the binding mixes families |
| A pump this build lacks | falls through to the RTP track | never reached from a proven row; ends by name, `no_common_codec` (the review's n3) |
| The stage's open | each pump's cascade (`FfmpegDcCodec::open`, libvpx's inline open) | the binding's rows (`cell_table::bound::open_rows`): FFmpeg's through `encode_stage_ffmpeg::open_fn`, libvpx's through `VpxOpener::bound` |
| A VP9 ask that states no chroma | FFmpeg's 4:2:0 open first, then libvpx at its default (`ROOMLERD_VP9_CHROMA`, else 4:4:4) | the same, by rows: FFmpeg's 4:2:0 rows, then libvpx's at its default (`pick::unsaid_chroma`). R10a bound libvpx's default for both families, so an Intel or VA-API host lost hardware VP9 with `cell_table` on; R10b found and fixed it |

```mermaid
flowchart LR
  O["the offer:<br/>binding_at_the_offer"] -->|"cell_table on,<br/>a DataChannel"| D["dc_on::run<br/>at the pump's spawn"]
  O -->|"off, or RTP, or a DataChannel<br/>the ON hello lacks (cell_table:hello)"| M["media_pump<br/>(its four arms: OFF)"]
  D --> X{"rows mix<br/>families?"}
  X -->|"no"| A["the first row's family"]
  X -->|"yes"| P["pre-open the first row<br/>(480x270, the walk's gates)<br/>plan: pre_open"]
  P -->|"opened"| A
  P -->|"did not"| N["the next family's pump"]
  A --> H["bound::hold:<br/>the binding by session id"]
  N --> H
  H --> F["FFmpeg: encode_stage_ffmpeg::open_fn"]
  H --> V["libvpx: VpxOpener::bound"]
  F --> W["bound::open_rows:<br/>denylist, Unproven, one named open;<br/>each failed row on the trail by its cell"]
  V --> W
```

**The pre-open (the hub's q10b1 ruling (a)).** Only a binding that mixes families pre-opens, and
only its first row: today VP9's, FFmpeg's `vp9_qsv` or `vp9_vaapi` before libvpx. It runs on a
blocking thread, reads the walk's gates first (the denylist, then the answer in force), and opens
the row at the capability probe's 480×270, as OFF's `vp9_qsv` probe did. Opened, the session runs
FFmpeg's pump; anything else runs the next family's. Either way the plan's `pre_open` reads
`<kind>:<cell>` (`opened:vp9_qsv:yuv420`, `refused:vp9_qsv:yuv420`), and one that fell through is
also an arrow to the next family's first row, its `why` beginning `pre-open`. A host whose answer
proves two FFmpeg VP9 rows pre-opens the first alone, where OFF's `new_vp9` tries both; no recorded
host does. One open that walks a binding across families is R11's (`r10b:PREOPEN-1` in
`docs/plans/rc-media-debt.tsv`).

**One open of the binding's rows.** The binding is held by the session's id for its pump's life
(`cell_table::bound::hold`), taken before either pump starts. A hold removes only the binding it
put there (a token), so on a re-offer the old pump's late drop leaves the new session's binding
(the #5038 review's n2). The two old pumps' signatures and the four OFF arms stay as they were:
the openers read the binding where the stage builds them.
- FFmpeg's walks its FFmpeg rows in the cascades' order (`bound::ffmpeg_order`): at 4:4:4 the
  binding's own order, which holds HEVC's and H.264's 4:2:0 fallback after their 4:4:4 rows and
  none for VP9; at 4:2:0 its 4:2:0 rows, the backend that opened last first (rc.445), each by one
  named open (`FfmpegEncoder::open_row`).
- libvpx's walks its row at the plan's chroma.
- Each row ends in one `Attempt`. `Denied` reads the denylist before any open. `Unproven` (new here)
  is a row the answer in force no longer proves, a later caps try having withdrawn it after the
  offer bound it. `Refused` is the backend's own error. A row that did not open is on the open's
  trail by its cell (`media_plan::unrecorded` sets the FFmpeg dispatch's own note by encoder name
  aside), so the shell writes its arrows as it writes a cascade's, and a failed replacement keeps
  the live encoder as before.
- A session whose stage was refused (`encode_stage:<why>`) runs the old loop, whose open is the
  cascade: `cell_table` leaves `new` with it, as `cell_table:requires:encode_stage`
  (`media_plan::path_refused`). VP9-444's stage is decided before its first open since R12
  (`vp9_stage::Staging`, #5033), and every arm of it but `Staged` reaches that refusal
  (`vp9_stage::capture_stage`), so the binding is never read by a loop that did not build
  `VpxOpener`. A follower of a shared pipeline opens nothing: it runs its leader's encoder, as
  under OFF, and its plan follows its leader's (the #5038 review's m1). Refused the stage, at its
  join or later, it loses `cell_table` with it (`Plan::refuse_stage`, which both
  `media_plan::path_refused` and `follow_leader` call); beside a leader on the stage without
  `cell_table`, it takes the leader's word, `cell_table:leader_off`. The RTP track's own refusal
  of the stage (`encode_stage:rtp_track`) keeps `cell_table`, since that open walks its rows.

**The ladder's kinds (the #5029 review's n4).** An arrow whose `from` is a cell-table row, noted with
its attempt's words, carries `kind`: `refused`, `denied` or `unproven` (`cell_table::note_kind`),
on the RTP walk's arrows too. A cascade's candidate is named by its encoder and carries none, so an
OFF session's plan is byte-identical. The viewer leaves only `capture` arrows out of the cells it
names, so it reads the new kinds as cells.

**The hello's arm and the crash guard (n1, n2).** The arm stays per process: R10b's hello only
drops, and a cell holds that under every preference. It now reads the crash guard: a held
`cell_table`, or a held path under it, renders the OFF hello, as such a session runs OFF. The read
is `CanaryGuard::held_now`, which never waits on the record's flush and never writes, since the
hello is rendered on an org's control loop. A guard busy with a write that moment keeps the arm
the last hello was rendered with (the #5038 review's n3): rendering OFF there flapped the hello
for one beat whenever a session's open or release met the beat, and each flap re-sent both
hellos.

**How it is held.**

| Cell | Holds |
|---|---|
| `a_dc_session_runs_the_family_of_its_bindings_first_row` (`encode/cell_table/tests.rs`) | R10b's RED, 456 wrong on the stub (the OFF rule by transport): every recorded host × DataChannel transport × chroma ask × preference × both pre-open outcomes runs its binding's first family, pre-opens only a mixed binding's first row, and walks a non-empty run of its own family. The ON = OFF cell for both pre-open outcomes |
| `an_unsaid_vp9_ask_binds_what_the_off_dispatcher_opens`, `an_unsaid_vp9_ask_on_a_qsv_or_vaapi_host_binds_its_ffmpeg_420_row_first` | the unsaid VP9 ask binds OFF's order by rows; RED 10 wrong on the QSV and VA-API hosts. The second is the hub's pin: the FFmpeg 4:2:0 row first, libvpx after it, no chroma claimed |
| `a_software_dc_binding_holds_only_software_rows` | Dv14's DataChannel half: RED 136 wrong, where `admits` let every DataChannel row through |
| `every_advertised_transport_binds_under_every_preference` | R10's invariant, read through a port of the viewer's own derivation (`viewer_dc_transports`, `dcCodecsFromCaps` with its `agentOffersDcTransport`) at every chroma word a viewer sends: every DataChannel a viewer of the ON hello can ask for is in its `transports` and binds. Read through `transports` alone it was green by construction while the hello under `software` kept `ffmpeg-hevc_*` and `ffmpeg-av1_*` (the #5038 review's M1) |
| `the_viewer_port_reads_the_viewers_own_code` | the port is `ui/src/composables/videoCells.ts`'s code, read from its source, and `viewer_reads_as` agrees with it name by name |
| `a_viewer_of_the_off_hello_runs_on_or_off_and_is_never_refused` | m2, the per-process arm's other direction: every DataChannel the OFF hello lists, under every preference, binds ON at every chroma word or runs OFF (`hello_on_carries`); never `no_common_codec` |
| `the_on_hello_never_offers_what_the_off_one_lacks` | n1: the per-process arm's precondition, under every preference |
| `the_four_dc_arms_stand_verbatim_on_the_off_branch` | D33's source cell: `media_pump`'s four arms, from the AV1 arm's first line to `on_rtp_track`, by length and FNV-1a hash |
| `a_held_binding_is_read_by_its_session_alone_until_the_hold_drops`, `an_old_holds_late_drop_leaves_the_new_sessions_binding`, `an_ffmpeg_open_walks_the_cascades_order_by_rows`, `a_dc_open_notes_each_row_it_tried_once_by_its_cell` (`encode/cell_table/bound.rs`) | the registry and its token (n2), the FFmpeg order, and one note a row, by its cell |
| `the_binding_is_held_before_either_pump_and_for_its_life`, `the_ffmpeg_pump_takes_its_chroma_from_the_binding`, `a_binding_with_no_pump_ends_by_name_never_on_the_rtp_track` (`peer/dc_on.rs`) | m3, the ON dispatcher's wiring, over `run`'s source with the chroma's rule driven: red on `let _ = hold(..)` or a hold after a pump starts (the first), on a `chroma444` read from `chroma_pref` (the second), and on a `no_pump` that falls to the RTP track (the third) |
| `the_session_end_reaches_the_leader` (`media_probe.rs`) | the session's end reaches the FFmpeg leader through both arms of the pump's spawn: `media_pump` OFF, and `dc_on::run`'s one FFmpeg call ON |
| `a_trail_entry_names_its_kind_only_for_a_cell_table_row` (`open.rs`), `a_pre_open_and_a_rows_kind_reach_the_plan`, `an_unrecorded_note_is_set_aside_and_the_recording_goes_on` (`media_plan.rs`) | n4's kinds, the plan's `pre_open`, and the dispatch's own note set aside |
| `a_refused_stage_takes_cell_table_out_of_new`, `a_follower_names_cell_table_only_beside_a_leader_that_runs_it` (`media_plan.rs`) | every word a refused stage gives (VP9's four, R12's `Staging` among them, and FFmpeg's) takes `cell_table` out of `new`, once; a path refused that is not the stage leaves it; a follower's plan names `cell_table` only beside a leader that runs both (m1) |
| `the_hello_s_read_holds_what_a_session_s_does_and_never_waits` (`canary_guard.rs`), `the_hello_s_arm_reads_the_crash_guard` (`remote_config.rs`) | n2: the hello's read of the guard, with no wait and no write; a busy guard keeps the last arm (the #5038 review's n3) |

`encoder-smoke`'s mirror of the binding (D33 row 5) moves to R10c: a CLI process holds no probe
answer to bind from until the probe reads the rows (D33 row 7).

---

## 16. What it measured

FR-135 §14 holds each phase's before and after, read on one host, build, load and method, with
the change in absolute and relative terms. At the close four pairs are measured:

| Phase | Metric | Before | After | Change |
|---|---|---|---|---|
| R0 | DC sessions whose row names its cell | 0 of 974 | at least 684 of 693 (98.7 %) | +98.7 points |
| R0 | its cost: encode p90 on one office desktop on `hevc_qsv` | 7.79 ms | 7.76 ms | −0.4 %, inside spread |
| R1 | a forced decode error to the next paint, Chromium p50 | 10,217 ms | 188 ms | −98.2 % |
| R2 | sessions whose black page says why | 0 of 3 | 5 of 5 | +100 points |
| R3 | S11: a frame's arrival at the worker, max p95 | 36.6 ms | 34.1 ms | inside a 15.8 ms spread: no gain |

R9 has no pair by design. R1's tails stay over 500 ms in 4 of 22 Chromium rounds, so its
criterion moved partly met.

> ⚠️ **S2b's figures are a bench outside the daemon, not a gain.** The COPY-queue readback at
> 2.59 ms p50 against D3D11's 5.81, and the route handing NVENC a texture 5.55 ms after the acquire
> at 119.9 frames a second, were measured by a standalone program on neo16 (#4784). R17's own pairs
> are read in sessions, and none is read yet (FR-167 §3.4).

Every pair, its host, window and evidence, and the rows still owed:
[FR-135 §14](fr/FR-135-one-rc-media-pipeline.md#14-results-the-measured-gain).

---

## 17. What is next

FR-135 closed on 2026-12-13 on what it built. The rest is on FR-135's design (§6, §7), in two FRs
since the operator's split of 2026-12-23:

- [FR-167](fr/FR-167-rc-media-pipeline-finished.md) (#4958) carries the near work;
- [FR-170](fr/FR-170-rc-media-pipeline-one-loop.md) (#5157) carries the one loop, the one table and
  the deletions.

FR-167's §5.1 records the changes to §7's rules taken on 2026-12-15 (D21 to D26), the first of them
the operator's ruling on pace. They bind in both:

- shorter field times;
- R8 no longer waits for B2;
- a path may merge on;
- a push may turn a path on;
- R11 may delete RTP instead of porting it, if a read allows it. The read failed on 2026-12-16, so R11
  ports RTP;
- R7 no longer waits for FR-70's M3b, which R8 builds;
- R7 keeps FR-79's stall proxy, and FR-71 T2's discriminator goes to FR-148.

What FR-167 carries:

- **The owed reads, first**, in a sitting the operator names, none made yet: R4b's pair, and R17
  at 120 on neo16 under SYSTEM over a direct path (the route, the COPY-queue readback, the proof's
  states and the pushed switch). Two fixes they need are in agents from 0.4.248 on: #4923 (#4921, the
  uniform frame) and #4946 (#4945, the self-sessions that paired over the relay, where FR-119
  refuses 120). Their numbers go into FR-135 §14's rows.
- **Its phases**: R5 (two D3D11 devices; its two PRs, the proof and the hand-off, are §13), R7
  (`DcSink`, built off by default: §9; its D38 turns it on after three more reads), R12 (120 and 144; its first two PRs are §12), R13's second PR,
  and R16 (the docs). R14 is dropped: S5 did not read red.
- **The flips and deletes** of the paths in §2 but for `encode_stage` and `cell_table`, each on the
  delete gate as FR-167 §3 states it (7 days since the flip, by its D21).
- **19 of the 25 criteria** that moved from FR-135's §9 as open boxes. Seven of them are cut in two: the
  part that a phase below brings is FR-170's. Its AC18 extends this doc.

What FR-170 carries:

- **R8** (one encode loop, with FR-70's M3b; its two parts, the FFmpeg loop and the VP9 loop, are §14).
- **R10** (the readers flip to the cell table; its first part, the hello, the pick and the RTP track, and
  its second, the DataChannel's pump and open, are §15).
- **R11 and R11b** (the RTP sink, and one encoder door).
- **R15** (the remaining deletions), and then both switch lists, empty and removed.
- **The other six criteria**, its part of those seven, FR-70's open ones, and the docs: its AC9 takes
  this doc to the end state.

---

## 18. Code map

Names, not line numbers: search the file for the name. CI checks that each one is still in its
file (`scripts/code-map-audit.sh`).

| File | Owns |
|---|---|
| `agents/roomlerd/src/media_paths.rs` | the media paths: `MediaPath`, `THIS_BUILD` and `Rules`, `parse`, `resolve_with` and `resolve_guarded`, `MediaPaths`, `Refusal`, `new_wire`; R10's hold to the hello's arm, `with_hello_arm`; D34's `brought` path, in `resolve_guarded` over `resolve_pass` |
| `agents/roomlerd/src/canary_guard.rs` | FR-167 D23, the crash guard of `rc_media_canary`: the write-ahead record (flushed before the session runs), `CanaryMark` and its `RELEASE_GRACE`, the hold at start, `note_push`, `ask_clean_stop` and `finish_clean_stop`; the hello's read, `held_now` (R10b) |
| `agents/roomlerd/src/remote_config.rs` | the keys' live read at a session's open: `RemoteConfigServices`, `media_paths_with`, `media_paths_for_session` (behind the crash guard), `canary_held`, `adopt_local`; the hello's arm of `cell_table`, `cell_table_hello` |
| `crates/agent-core/src/config_surface.rs` | the local keys and their shape check: `validate_media_path_list` |
| `crates/remote_control/src/models.rs` | the pushed key and its shape: `DesiredConfig`, `check_media_path_list`; the summary, `SessionVideo` |
| `crates/modules/fleet/src/remote_config.rs` | the push's door, and the switches a push may not name: `DeviceSwitch`; FR-167 D23, the canary add in `decide` and `media_canary_supported` |
| `agents/roomlerd/src/session_telemetry.rs` | the session's summary and its cell: `MediaTally`, `VideoForm`, `note_media_fold` |
| `crates/services/src/dao/remote_session.rs` | the summary, merged into the session's row: `merge_live_stats` |
| `ui/src/composables/rcBench.ts` | the L4 record and its join: `RC_L4_LOG_TARGET`, `RcL4Join`, `buildL4Upload` |
| `ui/src/workers/rc-freeze.ts` | the qualified freeze: `FREEZE_GAP_MS`, `isFreeze`, `createFreezeCounter` |
| `ui/src/workers/rc-clock-cal.ts` | the page/worker clock: `CLOCK_CAL_STORAGE_KEY`, `createClockCalibration`, `calBandMs`, `fwdSampleMs` |
| `ui/src/workers/rc-decode-recovery.ts` | R1's budget: `DECODE_RECOVER_MAX_ATTEMPTS`, `createDecodeRecovery` |
| `ui/src/workers/rc-frame-order.ts` | FR-148's frame order, which holds R1's gap rule: `createFrameOrder` |
| `ui/src/composables/rcDecodeRestart.ts` | the restart in place: `classifyStall`, `DECODE_RESTART_WAITS_MS`, `createDecodeRestartLadder` |
| `agents/roomlerd/src/media_plan.rs` | `rc:media-plan`: `Plan`, `Step`, `Stopped`, `start`, `gpu_cross`, `new`; a refused path, `path_refused`, and a follower's word from its leader, `follow_leader` (#5009 review m3); R10's RTP open, `rtp_rows_tried`; R10b's `pre_open`, `unrecorded`, `failed_steps` |
| `ui/src/composables/mediaPlan.ts` | the viewer's reading of the plan: `RcMediaPlan`, `parseMediaPlan`, `noPictureWords`, `mediaLadderLabel`, `viewerHzWireMessage` |
| `ui/src/workers/rc-dc-worker.ts` | the one data-channel worker: `attachVideoChannel`, `onDecoderFailure`, `restartDecode`, `orderFrame` |
| `ui/src/workers/rc-video-channel.ts` | the channel's move into the worker: `moveVideoChannelToWorker` |
| `ui/src/composables/useRemoteControl.ts` | the viewer's switches: `DECODE_RECOVER_STORAGE_KEY`, `DC_WORKER_STORAGE_KEY`, `DC_WORKER_DEFAULT`; the bench's join, `benchJoin` |
| `agents/roomlerd/src/encode/cell_table.rs` | the cell table: `CellSpec`, `CELLS`, `ProbedFields`, `derive`, `shadow`; R10's ON hello: `rows_on`, `proofs_of_answer`, `knobs_of_answer`, `hello_on`, `write_into` |
| `agents/roomlerd/src/encode/cell_table/pick.rs` | R10's pick: `pick`, `Binding`, `SessionPath`, `NoCell`, `session_chroma`, `proven_here`; R10b's `unsaid_chroma` and `admits` on both paths |
| `agents/roomlerd/src/encode/cell_table/open.rs` | R10's RTP open: `RtpOpen` (the pump's one call, by `cell_table`), `open_rtp_rows`, `walk` (its result `Opened` or every row `Tried`, the vocabulary R10b's DataChannel open shares), `Attempt` (R10b: `Unproven`, `kind`), `note_kind` |
| `agents/roomlerd/src/encode/cell_table/dispatch.rs` | R10b's DataChannel dispatcher: `dispatch`, `DcArm`, `Dispatched`, `mixes_families`, `rows_of` |
| `agents/roomlerd/src/encode/cell_table/bound.rs` | R10b's binding, held for the pump's life, and its one open: `hold`, `Held`, `rows`, `ffmpeg_order`, `open_rows` |
| `agents/roomlerd/src/peer/dc_on.rs` | R10b's ON dispatch at the pump's spawn: `run`, `DcParts`, `pre_open`, `no_pump` |
| `agents/roomlerd/src/encode/cell_table/arm.rs` | the hello's arm the sessions follow: `announced`, `hello` |
| `agents/roomlerd/src/signaling.rs` | R10's offer and hello: `binding_at_the_offer`, `picks_for_the_offer`, `Announcer`, `Announced` |
| `agents/roomlerd/src/capture/pace.rs` | R4a: `dc_capture_wait`, `dc_open` (R12: its `staged`; D34: `Open::paced_by_stage` on `one_clock`), `EmptyGuard`; the hold as one pure read: `held_for`; R5's lifted hold, read by D31's one predicate: `shares_with`; FR-167 D32's hold at every capture (re)open: `hold_at_open`, `OneWalk`, `dc_reopen`, `dc_restage`, `Panel`; R17's: `lands_with`; R12's cadence grid: `PaceGrid` |
| `agents/roomlerd/src/capture/stage.rs` | R4b: `dc_capture_stage`, `FrameCadence`, `LatestSlot`, `StagedCapture`; R12's let-go where no stage runs, `no_stage`, and D34's at a pump's own loop, `at_own_loop`; the frames a take replaced and a reopen drained (#5036): `Staged`, `Took`, `Stage::take_drained` |
| `agents/roomlerd/src/encode/viewer_pace.rs` | D35a: one viewer's cap, `Pace`, with its `report` and `at`; the capture's pace, `ViewerPace`, with its `follow`, `ask_at`, `keepalive` and `under` |
| `agents/roomlerd/src/encode/viewer_rate.rs` | rc.188's cap: `ViewerRateController`, on `viewer_pace` the link's part alone; what a viewer reports, `ViewerFeedback`, whose `store_report` steps D35a's cap and whose `cap` reads it |
| `agents/roomlerd/src/media_window.rs` | R0's window: `MediaWindow`, `WindowReport`; the frames captured and not encoded (#5036): `Unencoded`, `unencoded`, `dropped`, `avg_ms` |
| `agents/roomlerd/src/media_sink.rs` | R7: `DcSink`, `SinkFacts`, `SinkState`, `Parts`, `Measured`, `POLL` |
| `agents/roomlerd/src/peer.rs` | the pumps that take them: `media_pump_ffmpeg_dc`, `media_pump_vp9_444_dc` |
| `agents/roomlerd/src/system_context/gpu_cross.rs` | the `gpu-cross` child: `prove`, `key_now`, `at_session_start`; FR-167 D32's one walk for the capture hold: `panel_in`, `panel_now` |
| `agents/roomlerd/src/encode/gpu_cross.rs` | its key and verdicts: `CrossKey`, `cached_state` |
| `agents/roomlerd/src/encode/gpu_cross/trigger.rs` | when the child runs: `wanted` |
| `agents/roomlerd/src/system_context/copy_readback.rs` | the COPY-queue readback: `Form`, `Gate` |
| `agents/roomlerd/src/system_context/cross_adapter.rs` | the route's class: `class` |
| `agents/roomlerd/src/system_context/dxgi_direct.rs` | the arm's name, `dxgi-direct-cross` and `dxgi-direct-shared` among them: `arm_name`; R5's frame: `try_shared_frame` |
| `ui/src/composables/videoCells.ts` | R13: `probeDecodes`, `decodes`, `rankRows`, `pickRow` |
| `agents/roomlerd/src/encode/aimd.rs` | R12's ladder: `Ladder`, `coarsen_bitrate`, `BITRATE_LADDER_HIGH_BPS` |
| `agents/roomlerd/src/encode/ffmpeg/high_refresh.rs` | the switch at an encoder's open: `opening`, `current`; the pump's one call under both scopes is `opening` in `encode/ffmpeg/mod.rs` |
| `agents/roomlerd/src/encode/ffmpeg/encoder.rs` | the encoder's side of R12: `throughput_options`, `vt_low_delay_applies`, `RebuildSpec` |
| `agents/roomlerd/src/encode/plan.rs` | the plan's side of R12: `PlanKnobs`, `for_session`, `Shadow`; and R8's plan: `Plan`, `StageFields`, `PlanCell`, `placeholder` |
| `agents/roomlerd/src/encode/stage.rs` | R8's encode stage: `EncodeStage`, `StageEvent`, `ExitWhy`, `StageWindow`, `EVENT_DEPTH`; its seams `StageBackend`, `StageOpener`, `FrameSource` (with `keepalive`, #5009 review M1), `PacketSink`, `Followers`; R7's sink as it takes it, `DcSinkPort` |
| `agents/roomlerd/src/encode/controller.rs` | R8's session controller: `SessionController`, `RateMove`, `OpenerGrace`, `SessionFacts`, `Stepped` |
| `agents/roomlerd/src/encode/stage_ffmpeg.rs` | the FFmpeg encoder on the stage: `FfmpegOpener`, `OpenFn` |
| `agents/roomlerd/src/peer/encode_stage.rs` | the session shell: `ShellHooks`, `ShellState`, `ShellParts`, `prime`, `run`, `after_exit`, `FanOutTask`, `SHELL_TICK` |
| `agents/roomlerd/src/peer/encode_stage_ffmpeg.rs` | FFmpeg's hooks into the shell: `FfmpegHooks`, `Counts`; R10b's opener by rows, `open_fn` |
| `agents/roomlerd/src/media_share.rs` | the followers as the stage reaches them (I6): `FanOutSink`, `desync_followers`; an owner's followers for its plan, `followers_of` (#5009 review m3) |
| `agents/roomlerd/src/capture/gpu_shared.rs` | R5's hand-off: `SharedSlots`, `hand_over`, `HandOff`, `B_SYNC_MS`, `SESSION_SYNC_MS`, `MAX_SYNC_MS`, `device_on_luid`, `acquire_sync`, `classify`, `mark_shared`, `shared_mark` |
| `agents/roomlerd/src/system_context/zero_copy_shared.rs` | R5's session: `home_for`, `claim`, `Home`, `Health`, `MISSES_TO_FALL`, `window_line` |
| `agents/roomlerd/src/encode/caps/shared.rs` | the `gpu-shared` child and the process's proof: `prove`, `ensure`, `current`, `Proof`, `admits`, `covers` (D31's one predicate), `proves_none`, `SettleOnUnwind`, `smoke` |
| `agents/roomlerd/src/encode/ffmpeg/gpu_input.rs` | the gate an encoder meets on a device B: `plan`, `shared_gate` |
| `agents/roomlerd/src/encode/stage_vp9.rs` | R8 part 2's libvpx on the stage: `VpxBackend`, `VpxOpener` (R10b: `bound`), `VpxSession`, `VpxTelemetry` |
| `agents/roomlerd/src/peer/vp9_stage.rs` | R8 part 2's VP9 session: `capture_stage`, `refusal`, `refused`, `run`, `Vp9Hooks`, `LockOverlay`, `LockEdge`, `KeyframeAsks`; R12's one stage decision before the first open, `Staging` and `Opens` (#5033), whose stage reopen reads FR-167 D32's walk again (`Opens::restage`) |
| `agents/roomlerd/src/session_idle.rs` | FR-101's screen leg in two halves, for the stage's pass, which takes no lock (R8 part 1, every codec): `sample`, `note_sample`, `armed`, `Sample` |
| `agents/roomlerd/src/encode/controller.rs` | R8 part 2's law: `RateLaw`, `vp9_ceiling_at`, `law_paced_fps`, `unbounded_plan`, `OpenerGrace`, `spent` |
| `agents/roomlerd/src/capture/gate.rs` | R12's one rule for who paces a capture: `Pacer`, `pull_gates` |
| `agents/roomlerd/src/capture/hires_wait.rs` | the stage's last wait before a tick: `HiResWait`, `Kind`, `split`, `FINE` |
| `agents/roomlerd/src/capture/wgc_backend.rs` | WGC under the stage: `primary_paced`, `for_monitor_paced`, `wait_for_a_move` |
| `agents/roomlerd/src/capture/scrap_backend.rs` | scrap under the stage: `primary_paced`, `capture_one_blocking` |
| `agents/roomlerd/src/system_context/capture_pump.rs` | GDI under the stage: `runs_a_gdi_bucket` |
| `crates/vendored/scrap/src/common/slot.rs` | the Mac's stream slot with a wake: `FrameSlot`, `wait_within` |
| `agents/roomlerd/src/lock_overlay.rs` | the one overlay gate and N18: `over`, `gate`, `produce`, `bench_mode` |
| `agents/roomlerd/src/capture/bench_marker.rs` | bench mode's one read: `bench_env` |
