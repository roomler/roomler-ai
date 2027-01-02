# FR-167: One RC media pipeline, finished — FR-135's unbuilt phases, its owed reads and its moved criteria

**Issue:** [#4958](https://github.com/roomler/roomler-ai/issues/4958) · **Status:** claimed 2026-12-13 on the operator's decision of that day, and **split by the operator on 2026-12-23**: R8, R10, R11, R11b and R15, with six criteria and a part of seven more, moved to [FR-170](FR-170-rc-media-pipeline-one-loop.md) ([#5157](https://github.com/roomler/roomler-ai/issues/5157)). Of the phases that stay, R5, R7 and R12 are built and off by default, except R12's viewer half: it is a draft, [#5527](https://github.com/roomler/roomler-ai/pull/5527), and not merged. FR-135's owed reads (§3.4) are not made yet. On 2026-12-30 the operator kept the scope whole: R5 and R12 stay here · **Successor of:** [FR-135](FR-135-one-rc-media-pipeline.md) ([#3293](https://github.com/roomler/roomler-ai/issues/3293)), which closes on what it built · **Design:** FR-135 §6 and §7, read at FR-135's closing pin (§3) · **Anchors:** master `02e46d392`, a doc-level pin for this spec's own `file:line` anchors; FR-135's text, quoted in §4, reads at FR-135's pins · **Owner:** the agent's capture, encode and session path, and the viewer's decode path, as in FR-135 · **Builds on:** [FR-70](FR-70-media-pipeline-leaves-the-runtime.md), [FR-98](FR-98-input-to-photon-budget.md), [FR-119](FR-119-high-refresh-streaming.md), [FR-132](FR-132-zero-copy-by-default.md), [FR-148](FR-148-path-measured-plan-follows.md)

## Summary, for the operator

**Decided.** On 2026-12-13 the operator picked "Close, pin, successor" and "Read at 0.4.248". FR-135 closes on what it built: Wave A (R0, R1, R2, R3 and R9), R4a, R4b and R17's three PRs, each behind its switch, and R13's first PR. This FR took the rest of what FR-135 designed: the phases it did not build, the flips and deletes of the ones it built, its owed reads, and 25 of its 27 criteria, which moved here as open boxes (§4). The design stays FR-135's §6 and §7, and a change to it is a decision recorded in §5.

**Split on 2026-12-23,** by the operator's decision of that day, so that this FR can close when its near work is read. The second half is [FR-170](FR-170-rc-media-pipeline-one-loop.md) ([#5157](https://github.com/roomler/roomler-ai/issues/5157)): one encode loop, one cell table, and the old paths deleted.

| | Stays here | Moved to FR-170 |
|---|---|---|
| Phases | R5, R7, R12, R13's second PR, R14's record, and R16, the docs | R8, R10, R11, R11b, R15 |
| Flips, pairs and deletes | those of the paths FR-135 built (§3.2), and of R5, R7 and R12 | only the deletion of R4b's and R7's old code, which goes in R8's delete PR |
| Criteria | AC1 to AC7, AC10 to AC13, AC17 to AC19, AC21 to AC26 | AC8, AC9, AC14, AC15, AC16, AC20 |

- **AC12 stays for now.** It moves to FR-170 only if it is still red when this FR closes.
- **Seven criteria that stay are cut in two,** by the operator's decision of the same day: AC3, AC5, AC10, AC11, AC17, AC18 and AC25. The part that a moved phase brings is an open box in FR-170, and the rest closes here. §4 maps the two halves. No text and no bar was changed.

**First, the owed reads,** in a sitting the operator names. They were planned for agent 0.4.248. The sitting of 2026-12-15 was not held (§3.4) and none has been held since, so they run on the release then current. They cover R4b's capture stage, and R17 at 120 fps on neo16 under SYSTEM over a direct path (AC21 to AC23). None of them could run on 0.4.246, for two reasons:

- the `gpu-cross` child read a uniform first frame and never proved (#4921, fixed by #4923);
- neo16's self-sessions paired over the relay, where FR-119 refuses 120, and one cause is a Windows ICE candidate that stops reading after one ICMP-driven error (#4945, fixed by #4946).

Both fixes shipped in agent 0.4.248. The numbers go into FR-135 §14's rows, and the boxes that track them are here.

**Then, in FR-135 §7.3's order:** R5, R7, R12, R13's second PR, R16. R14 was to follow R7 only if its RED read. S5 did not read red on 2026-12-15, so R14 is dropped (§8).

**Why it matters.** These phases are the near gains: capture that paces itself, numbers that count a blocked send, frames that stay on the GPU, and 120 and 144 fps that hold. The deletions stand on them: FR-170's one loop can be the default only when `capture_wait`, `capture_stage` and `dc_sink` are, and all three are flipped here. **The code shrinks there and not here.** FR-135 planned the media path to grow by about 1,600 lines before it shrinks, and named stopping at that peak the one bad outcome (FR-135 §7.6), so this FR's close does not finish the program. By FR-135 §7.4's figures the phases that stay hold about 42 engineer-days, and FR-170's about 40 [reasoned, ±50 %], before field time and soak.

**Decisions (§5).** They all stay here with their numbers. Where one decides R8, R10, R11, R11b or R15, it binds in FR-170.

- FR-135's D2, D7, D12, D14, D16 and D17 stand as FR-135 §10 left them. D3 is taken now, and D4 is amended.
- **D20**, taken at A on 2026-12-14: neo16 opts in to remote config for the sitting, so that AC23's pushed switch can be read. neo16 refused that push on 2026-12-09. The sitting of 2026-12-15 was not held and nothing was set, so the answer stands for the next one.
- **D21 to D27**, taken on 2026-12-15 (§5.1):
  - the operator's ruling on pace (D21): shorter field times, and R8 no longer waits for B2;
  - a path may merge on (D22);
  - a push may turn a path on (D23);
  - R11 may delete RTP instead of porting it (D24). **Its read failed on 2026-12-16, and by the operator's ruling that day R11 ports RTP**: a rescue through RTP counts, and the DataChannel failure behind it is fixed in #5043;
  - R7 lands before FR-70's M3b, and R8 builds M3b (D25);
  - R7 keeps FR-79's stall proxy, and FR-71 T2's discriminator goes to FR-148 with B2 (D26);
  - R7's pair reads R7's two claims, each red at its RED's figure, and four reads of what the user sees, none of which may regress (D27). The bar was set after the RED and before any GREEN.
- **D37**, taken at B by the operator on 2026-12-21 (§5.1): on a relayed path, the park also waits out the frame on the wire, so no frame waits encoded behind a slow send. It is behind its own media path, `fresh_park`, built and off, and costs frames on a saturated relayed link.
- **D38**, taken by the operator on 2026-12-30 (§5.1): R7's `dc_sink` goes on by default once NVENC, VideoToolbox and QSV with motion read no worse than the old path. AMF goes along unread. Until then it stays built and off. `fresh_park` stays off, since its read came out RED.

## 1. Goal

The operator's decision of 2026-12-13, as picked: **"Close, pin, successor (Recommended)"** and **"Read at 0.4.248 (Recommended)"**. It means:

- FR-135 (#3293) closes on what it built, with its spec pinned.
- Each unmet FR-135 criterion moves here in the repo's form (`docs/fr/README.md`, "Closing an FR"): a plain bullet there, an open box here, never a pin.
- The owed reads run in a sitting the operator names (§3.4), on the release then current: the one planned on 0.4.248 was not held. Their numbers go into FR-135 §14's rows, and their boxes are here.
- Bugs #4921, #4945 and #4947 close only after their fixes ship and are read in the field (§7). All three fixes shipped in agent 0.4.248. #4945 closed on 2026-12-26 and #4947 on 2026-12-27, each after its read. #4921 closed on 2026-12-30 without one: it was merged into #4958, whose steps carry its read.

FR-135's goal is this FR's and FR-170's together (FR-135 §1). Every session, on every cell a host can run, goes through one capture contract, one encode loop and one transport interface. Each decision has one owner, each fallback is seen, every stage reports the same typed numbers, and a stated budget holds per frame-rate tier and path. The one encode loop, the one table that decides the encoder, and the deletions are FR-170's part.

This FR carries:

- the phases FR-135 did not build, except the five that moved to FR-170 (§3.1);
- the flips and deletes its built phases still owe (§3.2);
- R13's second PR (§3.3);
- its owed reads (§3.4);
- its spikes still to run, each before the phase it unlocks (FR-135 §8.2);
- its unmet criteria, AC2-AC20 and AC22-AC27, except the six that moved on to FR-170 (§4);
- its open decisions (§5).

It does not carry what FR-135 built and read, nor AC1 and AC21, which are met there. Since 2026-12-23 it does not carry FR-170's phases and criteria either.

## 2. Evidence

FR-135's evidence is this FR's (FR-135 §2, §3, §5). What it measured is in two places:

- **FR-135 §13**, the field log: every read from 2026-11-02 to 2026-12-09, each with its build, host, method and link.
- **FR-135 §14**, the results: R0's, R1's, R2's and R3's pairs are measured (AC25 keeps their numbers), R9 has none by design, and the rest are owed (§4 names the box that tracks each).

Its last reads, on 0.4.246 on 2026-12-09, shape §3.4:

- R17's child read a uniform first frame in all three tries and cached `could_not_try` (#4921).
- AC23's cell was unread. The self-sessions paired over TURN, and FR-119 refused 120 before any trial (`Constrained`).
- The push of `rc_media_legacy=cross_adapter` was refused, `not_opted_in`.

neo16's own logs hold two findings behind the relayed self-session:

- in 11 sessions a browser on the same machine never paired directly through the agent's host candidate (#4945);
- the agent offered no IPv6 host candidate, which would be another direct path (#4947).

## 3. The phases left

**The design is FR-135's.** FR-135 §6 (the architecture) and §7 (the migration), as they read at FR-135's closing pin, are this FR's design.

- Its §7.1 binds every phase here, except where a decision in §5 changes it.
- FR-135 §6.13's invariants bind as well.
- A change to any of this is a decision, recorded in §5 before the PR that makes it.
- The order is FR-135 §7.3's graph, with two changes: R7 no longer waits for M3b, which R8 builds (D25), and R16 no longer waits for R15, which is FR-170's. FR-170 §3.3 has the order between the two FRs.

**FR-135 §7.1's rules, as they bind here.** The table gives each rule and what binds here. A row that names no decision binds as FR-135 states it.

- A row that names R8 or R11 binds in FR-170, which takes this table as its own.
- D21 records the operator's ruling of 2026-12-15.
- D22 and D23 record two of the ways to finish sooner approved with it (§5.1).

| FR-135's rule | As it binds here | By |
|---|---|---|
| RED first in the field, on the release then current, before the PR merges | unchanged | — |
| Three steps for an agent change: (a) merged off, on for canary hosts; (b) a one-line flip once the canary reads clean, arm by arm; (c) a delete on the gate | Unchanged, or two steps. An arm whose lab canary read clean on the PR's own build merges **on**, so its merge is its flip; then (c). An arm no lab host could read merges off and takes all three | D22 |
| Canary hosts | A lab host may run several phases' canaries at once. Each phase's read still moves only its own switch | D21 |
| The delete gate, its time: 14 days since the flip | **7 days** since the flip. A flip counts from the publication of the release that carries it, and for an arm merged on, that is the release with its merge | D21, D22 |
| The delete gate, its traffic: 20 moving hours since the flip, or the forced sessions on a path that never gets there | 20 moving hours, of which forced sessions may supply any part, on every path | D21 |
| The delete gate's no use, its proof for R8 and R11, and the forced sessions FR-135 names | unchanged | — |
| R8's field time: 3 weeks, then the delete gate (FR-135 §7.4) | **2 weeks**, then the delete gate | D21 |
| `rc_media_legacy`, pushable with `MANAGE_AGENTS` | unchanged | — |
| `rc_media_canary`, local only | Pushable to a device that opted in. An entry added needs `ADMINISTRATOR`, and an entry taken away needs `MANAGE_AGENTS`. Built in #5006, from agent 0.4.249 on; on an older agent the key is local only | D23 |
| The precedence (legacy, then canary, then the built-in default), live from the next session | unchanged | — |
| The rollback: the switch where it reaches, else a forward release | Unchanged. D21 accepts that a device that has not opted in rolls back only by a forward release | D21 |
| The version skew, and the ratchet | unchanged | — |

A phase's steps under these rules:

```mermaid
flowchart TD
  RED["RED, on the release then current"] --> PR["The phase's PR, with its rc_media_legacy entry"]
  PR --> Q{"Can a lab host run the PR's own build<br/>on this arm?"}
  Q -->|"yes, and its canary reads clean,<br/>stacked with others if need be (D21)"| ON["The arm merges ON (D22):<br/>its merge is its flip"]
  Q -->|"no"| OFF["The arm merges OFF<br/>(FR-135 §7.1, step a)"]
  OFF --> CAN["Its canary on the release: a local entry,<br/>or a push to a device that opted in (D23)"]
  CAN --> FLIP["A one-line flip in a later release<br/>(step b)"]
  ON --> GATE["The delete gate (D21): 7 days from the release with the flip,<br/>20 moving hours or forced sessions, no use, R8's and R11's proof"]
  FLIP --> GATE
  GATE --> DEL["The delete PR (step c): from here a fault is met<br/>by a forward fix, never by the old path"]
```

### 3.1 The phases FR-135 did not build

A phase's kill switch is the `rc_media_legacy` entry FR-135 §7.1 names. A device turns the new path on with the same name in `rc_media_canary`, which a push may set on a device that opted in, from agent 0.4.249 on (D23), and a viewer phase's switch is stored per browser. The RED and the GREEN are FR-135 §7.5's row, shown here in short.

| Phase | FR-135 | Kill switch | Gate (FR-135 §7.3) | RED → GREEN, in short |
|---|---|---|---|---|
| **R5** `gpu-shared` child, then two D3D11 devices | §6.2, §6.3 | `zero_copy_shared` | S13, unread on Intel: R5's own Intel canary answers it before a QSV cell moves. Its `hevc_qsv` and `h264_qsv` flips wait for D2 and D16 | About 15,500 calls per 30 s and a 0.6-0.9 s reopen at a lock edge → ≤ 2,000 calls, encode p90 within ±0.5 ms, no reopen, a planted fault costing the form and not the daemon |
| **R7** `DcSink`, the DC mutex out | §6.6, §6.7 | `dc_sink`, built and off until D38's three reads come out no worse, then on by default; on a relayed path, `fresh_park` beside it (D37), which stays off | R0's first week, met. Not M3b: R7 lands before it, and M3b is built inside R8 (D25), FR-170's | `dc_lock_ms` shows the wait `send_wait` misses → `send_wait` and age contain it; FR-79's replay holds, by its proxy (D26); a week's compare. Under `fresh_park` no frame waits encoded behind the one on the wire: the age falls by that wait on a relayed path, at a cost in frames (D37) |
| **R14** SCTP RTO floor, cursor class: **dropped 2026-12-15** | §6.8 | `sctp_rto` | R7, and S5's RED. If S5 does not read red, R14 is dropped, and §8 says why. **S5 did not read red (§8)**: a lossy UDP relay's freezes are sub-second waits behind a fast retransmit, and on a TCP-carried relay a lower floor fires spuriously | A lost chunk's stall on S5's rig → the freeze SLO, a lower floor only on an arm that reads clean |
| **R12** high refresh, 120 and 144 | §6.11 | `high_refresh` | R4b (built) and R7; R5 for hosts on the GPU form; S12 | 0.9-42.1 % of windows at 90 % of target → §3.5's delivered rate; L4 at 25 / 35 and 23 / 32 ms on neo16 and the MacBook |
| **R16** docs, and the close | §9, AC19 | none: docs only | R5, R7, R12 and R13's second PR. Not R15, which is FR-170's | → AC18 |

**Moved to FR-170 on 2026-12-23:** R8 (`encode_stage`), R10 (`cell_table`), R11 (`rtp_sink`), R11b (`recording_door`) and R15, the remaining deletions. Their rows are in FR-170 §3.2, with their gates and what each delete needs.

- **R7's old code goes in R8's delete PR** (FR-135 §7.1), as R4b's does. That PR waits for R7's pair in §9.

### 3.2 The steps FR-135's built phases still owe

On the master of 2026-12-13, six entries had code, and only `stats` and `media_plan` were on by default (`agents/roomlerd/src/media_paths.rs:190-198`). On the master of 2026-12-30, 14 of the 17 names have code, and `stats`, `media_plan` and D36's `dc_packet` are on by default (`agents/roomlerd/src/media_paths.rs:298-314`, anchors at `27bab9d354`).

| Phase built in FR-135 | Entry | Left here |
|---|---|---|
| R0, instruments | `stats` | its delete, on FR-135 §7.1's gate |
| R2, `rc:media-plan` | `media_plan` | its delete; the grant cap shipped off, so its turn-on and its pair are left (FR-135 §14) |
| R4a, the capture wait (#4545) | `capture_wait` | #3275's A/B on FR-98 cells 3 and 4, its flip in a release of its own, and its delete. #3275 is FR-98's C7; it closes with FR-135 on 2026-12-13, and AC5 and AC25 carry its boxes here |
| R4b, the capture stage (#4782) | `capture_stage`, which stands on `capture_wait` | its pair (§3.4), a canary, and its flip. Before it is on by default, a picture sent again while the capture is opened again must not count as a joiner's first picture (`whom_to_ask_for`, #5337; built in #5543). **And a pair over a relay** on a host with the SYSTEM capture, off and on: the stage paces at the grant, so a session that gets about 55 fps today could fall to 30. If it does, the flip goes to the operator first. Its old code goes in R8's delete PR, FR-170's, which waits for this pair |
| R17 PR 2, the COPY-queue readback (#4836) | `copy_readback` | AC22's read, a clean fleet week per panel-adapter vendor, its flip, and its delete, with `Map` kept as the fallback |
| R17 PR 3, the route across adapters (#4851) | `cross_adapter` | AC21's and AC23's reads, the class's other hosts read or named, its flip, and its delete on forced sessions on neo16 |
| NVENC's GPU form by default, part of AC6. Not FR-135's: it was FR-132's P4 (#3141) until 2026-12-31 | none of its own: `zero_copy`, by cell | after `cross_adapter`'s flip, a clean week each for `hevc_nvenc`, `h264_nvenc` and `av1_nvenc`, then their entry in `capture::DEFAULT_CELLS` |

**An entry whose old code is still in the tree when this FR closes** is owed by FR-170's AC5, which asks for both keys empty and removed.

### 3.3 R13's second PR

R13's first PR (#4901, in FR-135) put one codec rank in front of the picker and connect, and kept the older rank behind the per-browser switch `roomler-rc-rank-legacy`. The second PR, **#4943**, merged on 2026-12-31 as `380439687e`, deleted that older rank, its switch, the RTP transform worker and `roomler-rc-render-path`. It was to merge here once three gates held, and **all three held on 2026-12-31**:

1. One field session per browser class in FR-135 §12, with the switch unset, phones and Firefox included. **It HOLDS (2026-12-31):** the table below has each class.
2. The transform's share of painted attempts, in `rc.connect` v3's `painted_by`, reads zero for 7 days. **It HOLDS (read on 2026-12-16):** 0 `transform` of 226 painted attempts (225 `dc`, 1 `video`) over [2026-12-09T11:50:20Z, 2026-12-16T11:50:20Z), every record v3 on `rank` = `one` ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-7769729640), §8).
3. FR-135 §14's delete gate: R13's row there holds its before and its after. **It HOLDS (2026-12-31):** the row is written, in #4943 itself. The pair is the truth table: 19 of 70 cells disagreed with `decodes()` on the older rank, and 0 of 70 do on the new one.

The merge makes nothing live. The web roll that carries #4943 does, and it is dispatched on its own.

**Gate 1, by class, on 2026-12-31.** Every session counted here ran on the new rank's web builds, live since 2026-12-09.

| Class (FR-135 §12) | State | What is on record |
|---|---|---|
| Edge on Windows | read | 2026-12-15, Edge 158: rank `one`, painted by `dc` ([#4989](https://github.com/roomler/roomler-ai/issues/4989#issuecomment-7723450462)) |
| Firefox on Windows, with H.264 on RTP | read | 2026-12-15, Firefox 160: `one`, `dc` (the same comment) |
| Firefox on Windows, without it | read | 2026-12-15, Playwright's Firefox 153: `one`, `dc` (the same comment) |
| Chrome on Android | read, on two kinds of evidence | Production's records of 2026-12-09 to 2026-12-16, filed as Chromium on a mobile (a record names no device): 19 painted attempts, 18 by `dc` and 1 by `video`, all on rank `one` ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-7769729640)). And an emulator, not a phone, on 2026-12-26, Android 17 with Chrome 149, its rank not noted: over the data channel, 12 of 12 connects painted on H.264 and 15 of 15 on VP9, the controls not counted ([#5041](https://github.com/roomler/roomler-ai/issues/5041#issuecomment-8085116519), [#5043](https://github.com/roomler/roomler-ai/issues/5043#issuecomment-8085389048)) |
| Chrome on Windows | read | 2026-12-30, 07:05Z to 07:40Z, Chrome 159, hosts with hardware encoders: all 43 records of that window read `one` and `dc`, 23 on AV1 and 20 on HEVC ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8253791530)) |
| Chrome on macOS, Safari on macOS | read | 2026-12-31, a person on a MacBook, relayed: three sessions each, `one`, `dc`, Chrome on AV1 and Safari on VP9 4:2:0. A record names no operating system, so each was matched to the host's own log by its minute ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8253791530)) |
| Chrome on Linux | read | 2026-12-31, 15:43Z and 15:44Z, Chrome 158 on a GitHub runner without a GPU, the published agent and the live server image, direct: two sessions, `one`, `dc`, `dc:vp9:yuv444`. Two more on #4943's own build, not counted here, read the same ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8258688832)) |
| Safari on iOS | read | 2026-12-31, a person on an iPhone, relayed: five sessions, `one`, `dc`, VP9 4:2:0, matched the same way ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8253791530)) |

**No session with the switch set is asked for.** FR-135 §7.5's row for R13 asks for one session per class "with the switch unset". §14's row reads the pair by the switch on the truth table's rows, and names the sessions beside it without asking for a second arm.

Until the web roll that carries #4943, its kill switch is `roomler-rc-rank-legacy`. From that roll on, a rollback is the previous image.

### 3.4 The owed reads

Agent 0.4.248 carries the two fixes these reads need, both merged on 2026-12-14:

- **#4923** (#4921): the `gpu-cross` child takes frames until one can tell a copy.
- **#4946** (#4945): a Windows ICE candidate keeps reading after an ICMP-driven receive error.

**None of these reads is made.** They were planned for 0.4.248. The sitting of 2026-12-15 was not held: the operator was not at neo16, and other work held its CPU at 91-100 % ([#4988](https://github.com/roomler/roomler-ai/issues/4988#issuecomment-7719745906)). Nothing was changed on neo16, so there is nothing to set back. No later sitting is on record. The reads run on the release current at the next sitting, and §8 records that build.

**The sitting:**

- neo16 under the SYSTEM service, with `zero_copy` on, at 120 with the field's motion window.
- A viewer on neo16 itself: a self-session, by the operator's ruling of 3 December.
- A direct path, with its carrier read and named, because FR-119 refuses 120 on a relay.
- AC21's read is the build's first 120 session on neo16, or one more than an hour after a `Failed` verdict on that build. A failed trial is a RED read, never a skip.
- Each switch is read off and on, alternating, two rounds of each at least (FR-135 §14's method).

| Read | Switch | FR-135 §14 row | Box here |
|---|---|---|---|
| R4b's pair: fps in moving windows on the CPU form, and L4 | `capture_stage`, on with `capture_wait` | R4b | AC5, AC25 |
| The route across adapters: the delivered rate at p50 and p5 of moving windows, encode p90, roomlerd's share of the Radeon's 3D engine per process, and the 5090's P-state and link | `cross_adapter` | R17 PR 3 | AC21, AC25 |
| The COPY-queue readback: p50 and p90 against `Map`, and the rate, with R4b's stage on and off | `copy_readback` | R17 PR 2 | AC22, AC25 |
| The proof, the states and the switch: the child proves, the move within N s, a lock, Ctrl+Alt+Del and UAC with no reopen, `Winlogon`, a reboot, VP9 and 4:4:4, and the pushed switch (D20) | — | R17 PR 1 | AC23 |

The RED for `cross_adapter` is FR-135 §13's of 2026-12-03, on 0.4.243. R4b's before is its off arm on the build its pair runs on.

## 4. Acceptance criteria

**How to read a moved criterion.** Its text is FR-135's, verbatim, except AC18, which is reworded as it says.

- Its §, ACk, Dn, Rn, Sn and Nn are FR-135's, read at FR-135's closing pin, and a bare path is under `agents/roomlerd/src/`.
- Where it cites FR-135 §7.1's steps or delete gate, they bind as §3 here states them, with D21's and D22's changes.
- "The close" and "the closing PR" are this FR's.
- A line after the text that opens **Read in FR-135** or **Owed here** is added here. It holds what FR-135 read of the criterion, so that nothing measured is lost, or what is still owed.
- A criterion that moved to FR-170 on 2026-12-23 is a plain bullet that names its box there, with its text kept after it.
- **Since 2026-12-23** opens the line that says where a criterion was cut in two: which part is a box in FR-170, and what closes here. The table below maps the halves. The text itself is not changed.

**FR-135 ACk → FR-167 ACj**

| FR-135 | FR-167 | Criterion | At the move |
|---|---|---|---|
| AC1 | — | instruments | met; stays in FR-135 |
| AC2 | AC1 | `hevc_qsv` proven | not met |
| AC3 | AC2 | recovery | partly met |
| AC4 | AC3 | nothing silent | not met |
| AC5 | AC4 | the viewer's path | not met |
| AC6 | AC5 | capture owns pacing | not met |
| AC7 | AC6 | zero-copy | not met |
| AC8 | AC7 | the sink | not met |
| AC9 | AC8 | one loop | not met; moved on to FR-170 AC1 on 2026-12-23 |
| AC10 | AC9 | one table | not met; moved on to FR-170 AC2 on 2026-12-23 |
| AC11 | AC10 | a session proves a cell | not met |
| AC12 | AC11 | the SLOs | not met |
| AC13 | AC12 | above 60 | partly met |
| AC14 | AC13 | relays | not met |
| AC15 | AC14 | the code shrinks | not met; moved on to FR-170 AC3 on 2026-12-23 |
| AC16 | AC15 | the debt | not met; moved on to FR-170 AC4 on 2026-12-23 |
| AC17 | AC16 | the switches go | not met; moved on to FR-170 AC5 on 2026-12-23 |
| AC18 | AC17 | the field route | not met |
| AC19 | AC18 | docs: this FR's docs criterion, extending `docs/rc-media-pipeline.md` | not met |
| AC20 | AC19 | idle spend | not met |
| AC21 | — | a roll | met; stays in FR-135 |
| AC22 | AC20 | FR-77's P3 | not met; moved on to FR-170 AC6 on 2026-12-23 |
| AC23 | AC21 | R17, the class at 120 | not met; its read is owed (§3.4) |
| AC24 | AC22 | R17, the CPU path's readback | not met; its read is owed (§3.4) |
| AC25 | AC23 | R17, the proof, the states and the switch | partly read; the rest is owed (§3.4) |
| AC26 | AC24 | R17's docs | not met |
| AC27 | AC25 | the measured gain | partly read |
| — | AC26 | this FR's measured gain | new |

**FR-135 §14's owed rows, and the box here that tracks each:**

| FR-135 §14 row | Box here |
|---|---|
| FR-148 P4b-6 step 6b (#4644): R1's GREEN read again | AC2 |
| R4a: #3275's A/B | AC5, AC25 |
| R4b: §3.4 | AC5, AC25 |
| R17 PR 1: §3.4 | AC23 |
| R17 PR 2: §3.4 | AC22, AC25 |
| R17 PR 3: §3.4 | AC21, AC25 |
| R2's grant cap (R13's pair is read, §3.3) | AC25 |
| The headline, input to paint and the delivered rate, at this FR's close | AC25 |
| R5, R7, R12, R14 (dropped 2026-12-15, §8), R16: this FR's own, in §9 | AC26 |
| R8, R10, R11, R11b, R15: FR-170's since 2026-12-23, in its §9 | FR-170 AC8 |

**Where seven criteria were cut in two.** Seven criteria that stay name something only a moved phase brings. On 2026-12-23 the operator decided it: "yes, move those parts to FR-170 as open checkboxes". No bar is lower for it: the two halves together are the whole criterion.

| Here | The half that closes here | The half in FR-170 | Phase | Box there |
|---|---|---|---|---|
| AC3 | On the FFmpeg data-channel path: every arrow of §6.9, the capture rungs among them, and every stage's exit | The same on the VP9 loop and over RTP, the fall into a software cell and "nothing opens" there among them. On every path, nothing logs "hardware" for a software MFT, because Media Foundation goes | R8, R11; R10 | AC10 |
| AC5 | On the FFmpeg data-channel path: no pacing sleep, and no `Ok(None)` with six meanings. R4b's GREEN | The same two on the VP9 loop and over RTP. Each of those pumps still paces itself with a sleep | R8, R11 | AC11 |
| AC10 | The query over every data-channel cell, and a painted count for each `S` cell on the loop that ships when this FR closes | The query over RTP's cells, whose sessions write no cell to their row until R11. Then every `S` cell again, on the one loop | R11, R8 | AC12 |
| AC11 | Every other row of §3.4 and §3.5, on every reachable cell | Four things of §3.5: "Pump death", "Backpressure drops" and "Superseded frames" on the VP9 loop and over RTP; the rows read from an RTP session's own counters; and "Colour" on Media Foundation, 20 against a target of 2 | R8, R11; R10 | AC13 |
| AC17 | §12's cells, and the reach table's rows R4a, R4b, R5, R17, R7 and R12. R14's row says why not: it was dropped | The reach table's rows R8, R10, R11 and R11b | R8, R10, R11, R11b | AC14 |
| AC18 | The five docs, as the path stands when this FR closes | The five docs at the end state: `docs/rc-media-pipeline.md` by FR-170's AC9, the other four by the new box | all five | AC15, AC9 |
| AC25 | The pairs, and the end-to-end headline read when this FR closes | The headline read again when FR-170 closes, on the one loop | R8, R10, R11 | AC16 |

**Three were checked and are not cut:**

- **AC4.** It is the other way round: R15 deletes D18's channel transfer only once AC4's reads show that no browser class gains from it.
- **AC7.** R7's sink is the FFmpeg pump's (D26), and that is where its GREEN is read. VP9's sends move onto the sink inside R8.
- **AC26.** It covers the phases this FR builds, and FR-170 has a box of the same kind.

- [ ] **AC1 (FR-135 AC2, moved here from #3293 on 2026-12-13; `hevc_qsv` proven):** FR-132's decision 9 is answered. If yes, FR-132's AC5 and AC6 on that class. Either way the cell's direct L4 in sparse-update mode reads 37 / 50 or a signed move (§3), or a named person owes it (§12). Whatever it shows, §2.1's line on that class reads as measured. **Read 2026-11-08, not met (§13):** on a corporate laptop's CPU form, direct, p50 45.6 / raw p95 103.5 ms. Decision 9 is answered since 2026-11-02: hold (FR-135 §10, D16). The office-desktop class itself is unread. **The PC for its week, by the operator's word of 2026-12-31** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8247555898)): any of our own with Intel graphics may run it, and the device is not chosen yet. One week serves FR-132 and this box.
- [ ] **AC2 (FR-135 AC3, moved here from #3293 on 2026-12-13; recovery):** a forced decode error recovers in ≤ 500 ms, shown RED first at 9.4-10.2 s. **Partly met, on production 2026-11-02:** Firefox 62-116 ms in all 12 rounds; Chromium median 188 ms, 18 of 22 rounds met it, and the worst read 1264 ms. See §13's R1 GREEN row for why it is the typical read and not a bound. **HEVC on a real GPU, 2026-11-07:** Chrome's hardware decoder in the one DC worker, median 149.5 ms, 10 of 12 rounds met it, and the two over waited behind a page stall of about 1 s (§13). Safari is unread. **Owed here, also:** R1's GREEN read again on a build that carries #4644 (FR-148 P4b-6 step 6b), as FR-135 §14's row for it says. **The bar, by the operator's word of 2026-12-31** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8247555898)): "typically under 500 ms" is enough, with the worst case beside it. Of the 34 Chromium rounds above 28 met it, and the slowest took 2.1 s. The box stays open for the two reads: Safari, and the one on a build with #4644.
- [ ] **AC3 (FR-135 AC4, moved here from #3293 on 2026-12-13; nothing silent):** every arrow in §6.9, forced, reaches the page with its reason. A stage's exit reaches the viewer. Nothing logs "hardware" for a software MFT. **Since 2026-12-23 the part that R8, R10 and R11 bring is FR-170's AC10, by the operator's decision; this box closes on the rest:** every arrow and every stage's exit on the FFmpeg data-channel path.
- [ ] **AC4 (FR-135 AC5, moved here from #3293 on 2026-12-13; the viewer's path):** one DC worker for every codec, the main thread out of the DC path where the browser allows it, measured and not assumed.
- [ ] **AC5 (FR-135 AC6, moved here from #3293 on 2026-12-13; capture owns pacing):** no stage sleeps to pace, on any transport, with two named exceptions: GDI's timer at the cadence, and the floor on a cell S13 keeps on one device. `next_frame`'s six meanings of `Ok(None)` are gone. R4b's GREEN. **Owed here, in part a read:** R4b is FR-135's phase, built behind `capture_stage` (#4782), and its GREEN is not read yet (§3.4 here). The rest is R4a's flip and delete (#3275) and R4b's flip (§3.2 here). **Since 2026-12-23 the part that R8 and R11 bring is FR-170's AC11, by the operator's decision; this box closes on the rest:** the FFmpeg data-channel path, and R4b's GREEN.
- [ ] **AC6 (FR-135 AC7, moved here from #3293 on 2026-12-13; zero-copy):** on each OS and backend in §6.3 the form is used where proven, and the reason is reported where it is not. R5's GREEN, or a per-cell record of why a cell stays on one device. **Part of it here since 2026-12-31, by the operator's decision** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8247555898)): NVENC's GPU form goes on by default in this FR and not in [FR-132](FR-132-zero-copy-by-default.md)'s P4 (#3141). Under a SYSTEM service no host of ours gives NVENC GPU frames without `cross_adapter` (FR-132 §8, 2026-12-30), and that path is this FR's. The steps are in §3.2. FR-132 keeps QSV and VideoToolbox.
- [ ] **AC7 (FR-135 AC8, moved here from #3293 on 2026-12-13; the sink):** R7's GREEN. `send_wait` and age contain the wait, and FR-79's replay holds.
- **AC8 (FR-135 AC9; one loop)** moved to [FR-170](FR-170-rc-media-pipeline-one-loop.md) ([#5157](https://github.com/roomler/roomler-ai/issues/5157)) AC1 on 2026-12-23, not met. The criterion: one encode loop serves every transport. `media_pump`, `media_pump_vp9_444_dc` and `media_pump_ffmpeg_dc` no longer exist, each deleted on §7.1's gate, and the two encoder front doors are one. Each `S` cell is named on the new path or on the list the operator signed. Each `⚠️` and each FR or rc reference in those pumps is carried or named obsolete.
- **AC9 (FR-135 AC10; one table)** moved to [FR-170](FR-170-rc-media-pipeline-one-loop.md) ([#5157](https://github.com/roomler/roomler-ai/issues/5157)) AC2 on 2026-12-23, not met. The criterion: probe, hello, pick and open derive from `CellTable`. Dv1-Dv20 each closed or named. A generated hello is byte-identical except where a PR names the change.
- [ ] **AC10 (FR-135 AC11, moved here from #3293 on 2026-12-13; a session proves a cell):** §5's statuses come from one bounded query over N16. No cell reads `S` without a painted count on a named build on the loop then shipping. **Since 2026-12-23 the part that R8 and R11 bring is FR-170's AC12, by the operator's decision; this box closes on the rest:** every data-channel cell, on the loop that ships when this FR closes. #1152's read, H.264 against HEVC on a Mac, is part of it.
- [ ] **AC11 (FR-135 AC12, moved here from #3293 on 2026-12-13; the SLOs):** each row of §3.4 and §3.5 on a reachable cell reads within its target, or a move the operator signed, with its measurement and never below today's baseline. A miss with no signed move stays open. Rows owned elsewhere close with their owner: FR-22, FR-38, the endings FR. Unreachable cells name who owes them (§12). **Since 2026-12-23 the part that R8, R10 and R11 bring is FR-170's AC13, by the operator's decision; this box closes on the rest:** every row and cell that AC13 there does not name. **Owners, since 2026-12-23:** FR-38 closed that day, and its row is FR-148's AC35.
- [ ] **AC12 (FR-135 AC13, moved here from #3293 on 2026-12-13; above 60):** R12's GREEN on neo16 and the MacBook, and the first L4 at 120 and at 144. **The first L4 at 120 and at 144, read 2026-11-08** (§13, N1): on the dev box at 1080p in motion, 120 at p50 21.3 / p95 29.6 ms and 144 at 21.5 / 38.1 ms, in a session to the same host. At 2560×1600 its CPU form cannot run 120 (58.1 fps). On the MacBook 120 holds in motion: 46 of 46 windows on `hevc_videotoolbox` at 3024×1964, read 2026-11-08 (§13). **On 2026-12-16 it read RED there**, on agent 0.4.249 with `high_refresh` off, direct: a delivered p50 of 86.6 % and p5 of 30.6 % of 120 (§8; the cause is in §5.1, D35). Its L4 at 120 is unread; `probe-target` runs on macOS from agent 0.4.249 on (#5015). neo16's RED and R12's GREEN on both are not read. **Since the split of 2026-12-23:** it stays here, and it moves to FR-170 only if it is still red when this FR closes.
- [x] **AC13 (FR-135 AC14, moved here from #3293 on 2026-12-13; relays):** R14's GREEN or S5's recorded reason. D12 answered. **S5's reason, recorded 2026-12-15 (§8):** S5 did not read red, so R14 is dropped and has no GREEN to read. **D12 is answered at A** (FR-135 §10, amended 2026-12-04). Its build, FR-148's P3-5, is not started, and the operator parked it with the rest of FR-148 on 2026-12-23 (its D99). **Met by its own text, on the operator's word of 2026-12-31** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8247555898)). **The price, corrected on 2026-12-31** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8254570248)): with that build parked, a relay's grant stays at 30. The capture under the SYSTEM service does not follow that grant today: 15 sessions with a target of 30 delivered 52.6 to 55.9 fps (0.4.271, `av1_qsv`). With `capture_stage` on it would.
- **AC14 (FR-135 AC15; the code shrinks)** moved to [FR-170](FR-170-rc-media-pipeline-one-loop.md) ([#5157](https://github.com/roomler/roomler-ai/issues/5157)) AC3 on 2026-12-23, not met. The criterion: the media path, counted by §4.4's method, is at most 68,220 non-test lines (today's 74,163 less the weakest reading, −5,940), and `peer.rs` at most 7,500. Measured in the closing PR.
- **AC15 (FR-135 AC16; the debt)** moved to [FR-170](FR-170-rc-media-pipeline-one-loop.md) ([#5157](https://github.com/roomler/roomler-ai/issues/5157)) AC4 on 2026-12-23, not met. The criterion: every ledger row is retired by a named PR or marked `stays` with its reason. §4.3's end state holds: ≤ 40 env knobs, 0 read per frame, 1 table, 1 message.
- **AC16 (FR-135 AC17; the switches go)** moved to [FR-170](FR-170-rc-media-pipeline-one-loop.md) ([#5157](https://github.com/roomler/roomler-ai/issues/5157)) AC5 on 2026-12-23, not met. The criterion: `rc_media_legacy` and `rc_media_canary` are empty and removed. The ratchet stays.
- [ ] **AC17 (FR-135 AC18, moved here from #3293 on 2026-12-13; the field route):** each cell of §12 and each row of §7.5's reach table is read, or names who owes it and why not. **Since 2026-12-23 the part that R8, R10, R11 and R11b bring is FR-170's AC14, by the operator's decision; this box closes on the rest:** §12's cells, and the reach table's other rows.
- [ ] **AC18 (FR-135 AC19, moved here from #3293 on 2026-12-13; docs):** `docs/remote-control.md` (the graph, stages, ladder, `rc:media-plan`), `docs/encoders.md` (`CellTable` and proof), `docs/rate-control.md` (the order and the ceiling), `docs/testing.md` (the instruments), and `docs/rc-media-pipeline.md`, extended from what FR-135 built to the end state, in house style, with mermaid and `file:line` anchors, with its row in `docs/README.md`'s index saying what it now covers. *Reworded at the move: FR-135 AC19 asked for a new `docs/rc-media-pipeline.md`, and FR-135's close creates it for what FR-135 built, so this criterion extends it.* **Since 2026-12-23 the part that its five phases bring is FR-170's AC15 and AC9, by the operator's decision; this box closes on the rest:** the five docs describe the path as it stands when this FR closes.
- [x] **AC19 (FR-135 AC20, moved here from #3293 on 2026-12-13; idle spend):** §3.5's idle row reads within its target on every session-proven cell, or D14's answer names who owes it and until when. Time to crisp no worse. **The owner, since 2026-12-23:** D14 named FR-38, which closed that day; its criteria are FR-148's AC35. **Met by its own text, on the operator's word of 2026-12-31** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8247555898)): FR-148's AC35 owes the idle spend, by 2027-01-31. The gain, and the time to crisp with it, is proven there and not here.
- **AC20 (FR-135 AC22; FR-77's P3, moved to FR-135 from #1470)** moved to [FR-170](FR-170-rc-media-pipeline-one-loop.md) ([#5157](https://github.com/roomler/roomler-ai/issues/5157)) AC6 on 2026-12-23, not met. The criterion: the FR-74 Notepad++ scroll on each cell FR-77 added, operator-judged, with the cell's ceiling factor recorded. HEVC 4:4:4 on QSV leaves the denylist only on a pass of §5.8's field test on an Iris Xe class host; on a fail it stays denied, and the result is recorded in §5.8 and §13. Carried from FR-77's field log: no cell's scroll is judged. One cell ran and has its factor: H.264 4:4:4 on `h264_nvenc`, a session end to end on 2026-09-08 with software decode, its ceiling at the direct ceiling × 150 % (H.264) × 150 % (the chroma column's built-in value). Owed: the scroll on that cell; HEVC 4:4:4 on QSV and on VAAPI and VP9 4:4:4 on QSV and on VAAPI, all four denied by default and none opened in a session. VP9 4:4:4 on QSV faulted in the probe's child at its first open on 2026-09-08, and §5.8 retires VP9 profile 1 hardware, so a VP9 cell owes its scroll only if it is kept.
- [ ] **AC21 (FR-135 AC23, moved here from #3293 on 2026-12-13; R17, the class at 120):** on neo16 under SYSTEM with `zero_copy` on, at 120 with the field's motion window and a viewer on neo16 itself (a self-session, the operator's ruling of 3 December), and `capture_wait`, `capture_stage` and `cross_adapter` on, with FR-119's trial at 120 concluded `Proven` and 120 granted through the session: §3.5's delivered rate, ≥ 95 % of the granted fps at p50 of moving windows and ≥ 90 % at p5, over all windows and again outside viewer-rate cap episodes. The capture rung `dxgi-direct-cross` in `rc:media-plan`, and the SYSTEM worker's 30 s `backend=` line reading `dxgi-direct-cross` (the heartbeat's `capture_backend` names the arm `system-context`). `input_path=gpu` and no `input_reason`, where the RED reads `adapter_mismatch`. Encode p90 at or below the same day's session with `cross_adapter` off. roomlerd's own share of the Radeon's 3D engine, read per process (the service host and its SYSTEM worker), under 1 %, against 13.5-16.7 % in S2b part 2a and 11.3-14.6 % in the release's RED [M #4812]. The 5090's P-state and link read beside the rate. AC23's read is the build's first 120 session on neo16, or one that comes more than an hour after a `Failed` verdict on that build (`encode/fps_class_cache.rs:35-40` at agent-v0.4.243). A failed trial is a RED read, never a skip. Shown RED first on the release then current. **Owed here, a read only:** R17 is FR-135's phase, built (#4824, #4836, #4851) with `cross_adapter` off by default, and this criterion is not read yet (§3.4 here). Its RED is FR-135 §13's of 2026-12-03, on 0.4.243. On 0.4.246 it was unread: the self-sessions paired over TURN, and FR-119 refused 120 before any trial (FR-135 §13, 2026-12-09).
- [ ] **AC22 (FR-135 AC24, moved here from #3293 on 2026-12-13; R17, the CPU path's readback):** on neo16 under SYSTEM at 120 with `copy_readback` on, the readback's p50 and p90 below D3D11's on the same day and the rate at or above it, with R4b's stage on and off, and the service's copies off the Radeon's 3D engine. Each other panel-adapter vendor stays on `Map` until a read on it, or names who owes it. **Owed here, a read only:** R17's PR 2 (#4836) is built, with `copy_readback` off by default, and the read on neo16 is not made yet (§3.4 here). It did not run on 0.4.246 (FR-135 §13, 2026-12-09).
- [ ] **AC23 (FR-135 AC25, moved here from #3293 on 2026-12-13; R17, the proof, the states and the switch):** `gpu-cross`'s verdict per pair and cell, under stable ids: a planted fault in the child costs that form and not the daemon, a reboot keeps the verdict, and a driver change asks again. On neo16 under SYSTEM, the first session after a build change moves to the route within N seconds, N being the child's p90 run time measured in PR 1 plus the encoder's reopen, with one encoder reopen, one key frame, and no freeze longer than the reopen. A lock, Ctrl+Alt+Del and a UAC prompt in a session cost no encoder reopen, and the route comes back after the unlock; the `Winlogon` desktop runs on the route, or on the CPU path with its reason. One VP9 and one 4:4:4 session with R17 on and off: fps and encode p90 no worse with it on beyond run-to-run spread, or the pump tells the capture its encoder's form, in its own PR, before the flip. No other host class changes, and no User worker's session, cell by cell: the cross step runs only where the panel's adapter has no GPU-input cell and NVENC's adapter is another, with a unit test per class. A pushed `rc_media_legacy=cross_adapter` puts neo16's next session back on today's path (`dxgi-direct-gpu`, `adapter_mismatch`). **Read in FR-135 (§13):** on 0.4.244 (2026-12-04) the child proved every form for the pair in one run of 962 ms, under a key of the pair's PCI ids and driver versions, the build and the OS build, but before it checked for a uniform frame, so that run does not show the frame held a picture (#4921). A fault planted at each of its seven steps cost the forms naming that step and not the daemon. A session on a locked console waited (`waiting:desktop:the console is locked`), with no child and nothing stored. On 0.4.246 (2026-12-09) all three tries read a uniform first frame and cached `could_not_try`, so the move to the route is unread, and the pushed `rc_media_legacy=cross_adapter` was refused: neo16 has not opted in to remote config (D20 here). Unread: a lock, Ctrl+Alt+Del and UAC in a session on the route, `Winlogon`, a driver change, a reboot, and the VP9 and 4:4:4 sessions. **Owed here, reads only:** R17 is FR-135's phase, built, and these are not made yet (§3.4 here). They need #4923's fix for #4921, which every agent from 0.4.248 on carries.
- [ ] **AC24 (FR-135 AC26, moved here from #3293 on 2026-12-13; R17's docs):** `docs/encoders.md` (`gpu-cross` and its key), `docs/remote-control.md` (the SYSTEM arm's route, its switches, its states and what a session says), and FR-135's field log for every read above. **Owed here:** the two docs carry R17 on master (`docs/encoders.md`'s "The `gpu-cross` phase", and `docs/remote-control.md`'s three R17 sections). What is owed is FR-135's field log for the reads of AC21 to AC23, and a doc's correction wherever a read changes what it says.
- [ ] **AC25 (FR-135 AC27, moved here from #3293 on 2026-12-13; the measured gain):** at the close, §14 states each phase's measured gain beside §7.4's expected one: the instrument, a before and an after read on the same host, load and method in one window, and the change in absolute and relative terms. Beside them, the end-to-end headline before and after the whole FR: §3.4's input to paint per reachable cell and tier, and §3.5's delivered rate against the granted. A before is read while its old code still exists, by the path's `rc_media_legacy` entry, or a viewer phase's stored switch, on the same build, so no `delete` PR merges before its path's pair is in §14. A phase with no pair says why. **Read in FR-135 (§14):** pairs for R0 (coverage from 0 of 974 sessions to at least 684 of 693 DC sessions, 98.7 %; encode p90 −0.03 ms, −0.4 %, inside spread), R1 (Chromium p50 −10,029 ms, −98.2 %; Firefox's worst −11,356 ms, −99.0 %), R2 (a black page names its reason in 5 of 5 sessions, from 0 of 3) and R3 (no gain outside spread, so the transfer stays off, D18). None for R9, by design. R13's is read here (§3.3): 19 of 70 truth-table cells before, 0 of 70 after. Owed, into FR-135 §14's rows: R4a's (#3275's A/B), R4b's and R17's (§3.4 here), R2's grant cap once it is on, and the headline's after, at this FR's close. This FR's own phases go into §9 here (AC26). **Since 2026-12-23 the part that R8, R10 and R11 bring is FR-170's AC16, by the operator's decision; this box closes on the rest:** the pairs, and the headline read when this FR closes.
- [ ] **AC26 (this FR's measured gain):** at the close, this spec's §9 states the measured gain of each phase this FR builds beside FR-135 §7.4's expected one: the instrument, a before and an after read on the same host, load and method in one window, and the change in absolute and relative terms, by FR-135 §14's method. A before is read while its old code still exists, by the path's `rc_media_legacy` entry, or a viewer phase's stored switch, on the same build, so no `delete` PR merges before its path's pair is in this spec's §9. A phase with no pair says why. FR-135's owed pairs go into FR-135 §14's rows (AC25), not here. **Since the split of 2026-12-23** its phases are R5, R7 and R12, and FR-170's AC8 is the same box for the five that moved.

## 5. Open decisions

FR-135 §10 holds each of its questions, with its options, its recommendation and its reasons, and they are not repeated here.

- The decisions taken there bind here unchanged: D1, D5, D6, D8, D9, D10, D13, D15, D18 and D19.
- A new decision continues FR-135's numbers from D20, so that a Dn names one decision across every spec that uses the sequence: FR-135, this FR and FR-170. Read both open specs on master before taking one.
- **Since the split of 2026-12-23, every decision stays here, with its number.** Those that decide R8, R10, R11, R11b or R15 (D3, D4, D24, D25, D28, D33, and the parts of D21, D26 and D32) bind in FR-170. In their text, AC9 is FR-170's AC2, and the §9 row of a moved phase is in FR-170 §9.
- D21 to D27, taken on 2026-12-15, are written in full in §5.1. A phase PR that relies on one of them cites it.
- D29, taken on 2026-12-15 for R5's second PR, is written in full in §5.1 too.
- D31, taken on 2026-12-15 for #5014 (R5's capture hold and its claim), is written in full in §5.1 too.
- D32, taken on 2026-12-16 for #5025 (the capture hold at every capture (re)open, by one walk), is written in full in §5.1 too.
- D33, taken on 2026-12-16 for R10 (#5028: its readers' order, its PRs, what one `open` reports, D3's cost and the OFF arm), is written in full in §5.1 too.
- D34, proposed on 2026-12-16 from #5033's reading, was **taken on 2026-12-16 at B** by the hub under D21 (the operator was told and may veto), and is built behind `one_clock` (#5035). It is written in full in §5.1 too.
- D35, from R12's RED at 120 on the MacBook (#4986), is written in §5.1 in two parts, and the operator answered both on 2026-12-31. **D35a is taken as proposed:** the viewer's cap paces the capture. It is #5551, behind a media path of its own, `viewer_pace`, off by default, and it is built in #5553 (draft). **D35b is answered "not now"** (option A): a 120 session keeps its resolution. #5036's counter of the frames that RED lost landed on 2026-12-16 (#5039).
- D36, from #5043's cause (a data channel's full SCTP packet is 37 B too large for a 1,280 B IPv6 path through TURN), was **taken on 2026-12-17 at A, with the packetizer at b(ii)**, by the hub under D21 after an independent design review (the operator was told and may veto). It is built behind `dc_packet`, on by default once its lab canary reads clean on the PR's own build, else merged off (C). It is written in full in §5.1. **Its canary ran on 2026-12-17: bar 1 failed on its letter** (TURN Data indications of a 1,188 B packet crossed the capped path), and the hub ruled it **met in substance**, so `dc_packet` merges on (§8; the edge is #5067).
- D37, from R7's latency lead on #4958, was **taken on 2026-12-21 at B by the operator**: on a relayed path, the park also waits out the frame on the wire, behind the media path `fresh_park`, built and off. It gives up R7's claim of the old path's depth and lag, and costs frames on a saturated relayed link. It is written in full in §5.1.
- D38 was **taken on 2026-12-30 by the operator**: `dc_sink` goes on by default once NVENC, VideoToolbox and QSV with motion read no worse than the old path, AMF goes along unread, and `fresh_park` stays off. It had been on hold since 2026-12-22. It is written in full in §5.1.

| # | The question, in short (D2 to D17: FR-135 §10's) | State on 2026-12-15 | Waits for; holds |
|---|---|---|---|
| D2 | Do FR-132's flips wait for two devices? | taken at A, by cell: `hevc_qsv` and `h264_qsv` wait | D16, then R5 or a read of the floor; holds those two cells' GPU form, AC1 |
| D3 | Retire Media Foundation? | **Taken at A, now** (2026-12-15, by D21's ruling): R10 retires it without waiting for #3278's reach read. Its cost, stated exactly at #5029's review (m3): with `cell_table` on, **every** Windows host loses hardware H.264 on RTP, NVENC, QSV and AMF hosts included, because no FFmpeg H.264 row has the RTP path, and runs OpenH264 there (D24's delete, which would have left no RTP at all, was ruled out on 2026-12-16). `encoder_preference = hardware` gets OpenH264 on RTP too. D33 holds `cell_table`'s canary off devices whose sessions paint over RTP; D24's read has settled (RTP is ported), and the hold stands | R10's own gate (R9 and R8). It no longer waits for #3278's reach read, nor for the #3275 soak listed with it. Holds R10's MF delete, AC9 |
| D4 | The order of M3b, R7 and B2 | Taken at A. **Amended 2026-12-15 by D21: R8 does not wait for B2**, which lands on the new loop, **and by D25: R7 does not wait for M3b**, which R8 builds | nothing, for R7. R7's shadow week still comes before B2, which FR-148 owns; holds B2 |
| D7 | Thread priorities | taken at A: measure first | S4; holds any stage priority |
| D12 | Grant relays by measured capacity? | A, amended 2026-12-04 to FR-148's path model (its D94) | FR-148 P3-5: not started, and parked by the operator on 2026-12-23 (FR-148 D99); holds nothing here since AC13 is met (2026-12-31) |
| D14 | Who owns the idle cut? | taken at A: FR-38, which closed on 2026-12-23; its criteria are FR-148's AC35 | FR-148's AC35, by 2027-01-31 (the operator, 2026-12-31); holds nothing here since AC19 is met |
| D16 | Do the office desktops flip, and how? | hold, as FR-132's decision 9 proposes | FR-132's decision 9; holds D2, AC1 |
| D17 | How corporate and office hosts opt in to a push | A where the owner agrees, else a forward release. D21 asks for more devices opted in, each by its owner | each owner; holds a flip's rollback on those classes |
| **D20** | AC23 asks for a *pushed* `rc_media_legacy=cross_adapter`, and neo16 refused one on 2026-12-09 (`not_opted_in`). Does neo16 opt in to remote config for the 0.4.248 sitting? **A:** yes. `remote_config_enabled` is set at the device for the sitting and set back after, both recorded in §8. **B:** no. The switch is read by a local `rc_media_legacy` entry put in by a restart, and AC23 records that this is not the push it asks for | **Taken at A on 2026-12-14**, as recommended. Opting in delegates gate 4 (`docs/remote-config.md` §2), which D17 leaves to each owner, and the operator owns the device. The sitting of 2026-12-15 was not held and nothing was set, so the answer stands for the next one | the next sitting, which reads AC23's pushed switch |
| **D21** | The pace: how fast may this FR's phases go through FR-135 §7.1? | **taken 2026-12-15**, the operator's ruling (§5.1) | nothing; every phase after it may cite it |
| **D22** | May a path merge on? | **taken 2026-12-15**, arm by arm, on its conditions (§5.1) | a clean lab canary on the PR's own build, for each arm it turns on |
| **D23** | May a push turn a path on? | **taken 2026-12-15**, with its security line (§5.1) | nothing: the code of #4991 shipped in agent 0.4.249 (#5006). Its field read is owed (#4958's steps) |
| **D24** | Does R11 port RTP, or delete it? | **taken 2026-12-15: delete**, if its read shows that no browser class paints through RTP (§5.1). **Read on 2026-12-16: FAILED** (one rescue paint by `video` over `rtp:h264` on a phone). **The operator's ruling, 2026-12-16:** "let it count for now, but also fix the data-channel failure". So **R11 ports RTP**, and the data-channel failure is #5043 | #5043's fix, landed and field-read, then a fresh 7-day D24 read: only that can reopen the delete. Holds R11's shape (a port), and the `cell_table` canary's D24/RTP hold stands |
| **D25** | May R7 land before M3b, and may M3b be built inside R8 instead of on the pump R8 deletes? | **taken 2026-12-15: yes to both** (§5.1), on the design check of #4984 | R7: nothing. R8's first canary: FR-70's owed driven reads. Holds R8's scope, which now carries M3b |
| **D26** | How does FR-79's stall verdict read a blocked send once R7 takes the DC mutex out? | **taken 2026-12-15 at A: keep FR-79's proxy** (§5.1). T2's discriminator goes to FR-148, with B2 | nothing; holds R7 (#4985), whose PR merges after this record. FR-148 (#3953) carries T2 with B2 |
| **D27** | What does R7's pair read, now that its RED missed the bar set before the run? | **taken 2026-12-15** (§5.1): R7's two claims, each red at its RED's figure and nothing on the new arm, and four reads of what the user sees, none of which may regress. Set after the RED, before any GREEN | nothing; holds R7's pair (AC5 of #4985), which is read after this record is on master |
| **D29** | FR-135 §6.3 draws R5's encoder acquiring the shared slot on device B. Does R5 build that, or a copy into B's own pool on the capture thread? | **taken 2026-12-15: the copy** (§5.1). It amends §6.3's diagram. The drawn form is reopened only on the Intel pair's evidence, as a decision of its own | nothing; holds R5's second PR (#4987), which builds it. Its cost is read by R5's pair |
| **D31** | R5's capture hold and its claim read one predicate. The hold is read before any capture device exists: where does it learn the panel's vendor? | **taken 2026-12-15: a walk at the pump's open** (§5.1), by the rule the capture binds device A by, never a cache the claim writes | nothing; holds #5014's PR, which builds it. R5's pair reads `shares=` with the claim of the pump's first capture: a reopen reads the claim again and the hold not, until D32 |
| **D32** | The hold is read once a pump and the claims once a capture, and R17's class cache is never cleared. Which rule names the panel, do both gates stay, and does the cache stay as a fallback? | **taken 2026-12-16** (§5.1): one walk at every capture (re)open, by `find_primary_output`'s rule, both gates in front of it, the cache dropped. A capture stage's reopen the hold would hold stays paced and says so | nothing; holds #5025's PR, which builds it. The stage's residual (`d32:STAGE-HELD-1`) retires only when the stage runs a held session, proven by a lab cell; R8's canary counts `d32:held_at_stage_reopen` with its denominator |
| **D33** | R10 moves FR-135 §6.5's readers onto the cell table and retires Media Foundation (D3). In what order, in how many PRs, what does one `open` report per attempt, and how do the OFF arm and the hello stay byte-identical? | **taken 2026-12-16** (§5.1): hello, pick, RTP bind and RTP open in R10a; the DataChannel's dispatcher and its open through one `open(binding, …)` on R8's opener in R10b; the GPU plan and the probe in R10c; the hybrid rule in R10d. Each attempt ends `Opened`, `Refused`, `Denied` or `Unproven`. The ON hello is recorded beside the OFF one and differs only by Media Foundation's part | nothing for R10a. R10b waits for #5009's merge. R10d's RED waits for the field week |
| **D34** | Without `high_refresh`, every staged capture runs two clocks: the stage's cadence and its backend's own gate. Does `staged` alone hand the pace to the stage, at every rate, with `high_refresh` lifting only the rate cap above 60? | **taken 2026-12-16 at B** (§5.1), by the hub under D21, the operator told: #5033's reading is RED for two clocks on FFmpeg's staged path at 30 and 60 (scrap on DXGI 85-92 %, X11 94 % at 60 in one round, WGC's default gate 96-98 %). Built behind `one_clock`, off (#5035): `high_refresh` stands on it, and its canary entry brings it | a pair at 30 and 60 on the FFmpeg arms before `one_clock` merges on. Holds nothing |
| **D35** | R12's RED at 120 lost a quarter of its captured frames (19,302 of 76,776), nearly all to rc.188's viewer-rate skip, whose integer divisor sends 60 for every viewer cap from 61 to 119. **a:** how does the viewer's cap reach the rate? **b:** does a 120 session hold its rate by sizing the stream to the viewer's decoder? | **a: yes, taken 2026-12-31 by the operator** as proposed on 2026-12-16 (§5.1): the viewer's cap is an input to the capture clock's rate, with no divisor and no skip after the capture. **b: not now, answered 2026-12-31 by the operator** (§5.1, option A): a 120 session keeps its resolution | a: #5551, behind `viewer_pace`, off, built red first in #5553; its field pair, off and on, is owed. #5036's counter landed on 2026-12-16 (#5039). b: a second viewer that shows the decoder to be the limit reopens it; until then nothing sizes a stream to the viewer's decoder |
| **D36** | #5043: a data channel's SCTP packet is fixed at 1,228 B, a 1,265 B DTLS record, so every full DATA packet is lost on a 1,280 B IPv6 path through TURN while everything small passes. How does a session size it, and behind what switch? | **taken 2026-12-17 at A + b(ii)** (§5.1), by the hub under D21 after a design review: 1,188 B, counted exactly, behind the media path `dc_packet`, on by default; `rc_media_legacy=dc_packet` is webrtc-sctp's own packet and count, byte for byte | its lab canary on the PR's build, both arms, before it merges on (else C: merged off); FR-148's owner told first. Holds nothing. **The canary ran on 2026-12-17:** bar 1 failed on its letter, ruled met in substance by the hub (§8), so it merges on; the Data-indication edge is #5067 |
| **D37** | R7's latency lead (#4958): on both arms one frame waits, encoded, behind the one on the wire, and the old arm's age leaves that wait out. Does a relayed session keep the waiting frame? | **taken 2026-12-21 at B by the operator** (§5.1): on a relayed path, behind the media path `fresh_park` (built, off, standing on `dc_sink`), the park also waits out the frame on the wire; nothing dropped, no key frame asked. It gives up R7's claim of the old path's depth and lag, and costs frames on a saturated relayed link | its three-arm read (off, `dc_sink`, `dc_sink,fresh_park`), against the bar D37 sets, before any default. **Read on 2026-12-21 and 2026-12-22 (§8): RED** where the relay blocked, so it stays off (D38). Holds nothing |
| **D38** | Does `dc_sink` become new by default, and does `fresh_park`? | `fresh_park`: no, it stays built and off (the operator, 2026-12-22). `dc_sink`: **yes, taken 2026-12-30** (§5.1), once NVENC, VideoToolbox and QSV with motion read no worse than the old path by D27's clauses. AMF goes along unread, an exception to D22's condition 3. One worse read stops the flip and brings the decision back | the three reads; QSV's has two parts: the first is read (2026-12-31), and the flip waits for the second, `hevc_qsv` with motion on CORPLAP-1, not before 2027-01-07 (§5.1). Also a comparison over a relay on TLS, added to the plan on 2026-12-31 and read the same day: worse on the frame rate alone ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8261817363)). **The operator accepted that one miss the same day** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8262093534)), and D27's limits stay as they are. Then #5101. R7's delete gate (D21) counts from the release that carries the flip |

### 5.1 Taken on 2026-12-15: the pace, the ways to finish sooner, R7's stall verdict and its pair's bar

On 2026-12-15 the operator approved every proposal to bring this FR's end forward, the looser field rules included, and then six ways to finish sooner, each to go ahead with the operator told as it starts. R7's stall verdict (D26) was decided the same day, with the operator informed, and R7's pair's bar (D27) was set that day after R7's RED, before any GREEN data existed. Each is recorded here before the PR that uses it, read with anchors at `50ae77a54`:

| Way | Recorded |
|---|---|
| The pace | D21 |
| A path may merge on | D22 |
| A push may turn a path on | D23 |
| RTP deleted, not ported | D24 |
| Media Foundation retired now | D3's row, taken now |
| R7 before M3b, or M3b folded into R8 | D25: both. R7 lands first, and R8 builds M3b |
| A slimmer release lab, for a release whose only change is a default flip | the release owner's, outside this FR |

#### D21: the pace

**The ruling.** This FR goes for its earliest finish. A phase PR cites these as D21's:

| What | The rule here | It changes |
|---|---|---|
| R8 and B2 | R8 does not wait for B2 (FR-148's P5). B2 lands on the new loop | D4's four-week date, and FR-135 §7.3's dotted edge from B2 to R8 |
| Stacked canaries | A lab host may run several phases' canaries at once. Each phase's pair still moves only its own switch, with the others held as they are | FR-135 §7.1's canary hosts |
| R8's field time | 2 weeks, then the delete gate | FR-135 §7.4's 3 weeks |
| The delete gate's time | 7 days since the flip | FR-135 §7.1's 14 days |
| The delete gate's traffic | 20 moving hours on the new path since the flip, of which forced sessions may supply any part, on every path | FR-135 §7.1, which took forced sessions only on a path that never reaches 20 moving hours |

**Why R8 stops waiting for B2.**

- B2 had no date, so D4's wait of up to four weeks after R7's shadow week was likely to run in full.
- What following B2 bought was attribution: a regression could be told from B2 by its order alone (FR-135 §7.3, point 6).
- Attribution now rests on R8's own switch, `encode_stage`.

**The cadence that goes with it:**

- **Lanes build ahead.** A phase is built and merged off while the phases before it in FR-135 §7.3 are still in the field, and it flips in the graph's order.
  - The switches hold that order: a canary entry whose requirement is on the old path is refused (`requires:<path>`, `agents/roomlerd/src/media_paths.rs:403`).
  - What may merge before what in code stays the graph's.
- **FR-70's owed driven reads start at once**, beside R7, and its M3b is built inside R8 (D25).
- **An agent release every 2-3 days.** A flip, or a path merged on, waits at most that long for its release.
- **A weekly field sitting with the operator**, for the reads only the operator can run.
- **More devices opt in to remote config**, by D17's rule: each by its owner, at the device.
- **A forced-load rig of moving sessions on the lab hosts** (#4989). It supplies the forced sessions above and the phases' pairs.

**What it does not change:**

- RED first in the field.
- A kill switch per phase.
- At least one stack of lab canaries before any flip.
- Wire changes stay additive (FR-135 §6.13).
- The security baseline.
- FR-148's holds, which bind every phase and every read here.
- The delete gate's no use, and its proof for R8 and R11.

**The risk accepted, and why.**

- The shorter field times give a fault less time to show before a step that cannot be undone.
  - After R8's delete, every FFmpeg and libvpx cell runs a new loop and the updater cannot go back (FR-135 §7.1).
  - So a fault found after a delete is met by a forward fix, never by the old path.
- A device that has not opted in to remote config rolls back only by a forward release.
- The operator accepted that because the enrolled fleet is today mostly internal, and its devices can be told to update after a fix. A failure costs a forward fix and a notice.

#### D22: a path may merge on

**What it changes.**

- FR-135 §7.1's steps (a) and (b) may fold into one PR.
- An arm whose lab canary read clean on the PR's own build merges with its default **on**. Its merge is its flip, and the release that carries the merge dates the flip for the delete gate.
- Step (c), the delete on D21's gate, is unchanged.
- This drops the separate flip release per phase.
- D22 is for an agent path. A viewer phase keeps its per-browser switch, and rolls back by the previous image.

**Its conditions:**

1. **The canary runs before the merge, on the PR's own build, on a lab host for each arm the new default turns on.**
   - Canaries may stack (D21).
   - A Windows lab host installs the branch's MSIs. `installer-smoke.yml` builds them unsigned and uploads them on a dispatch (`.github/workflows/installer-smoke.yml:1901-1920`), as FR-133's field cell did on 2026-10-31.
   - The canary's record names the PR's commit, because such a build reports the version of the newest release (FR-133's field log, 2026-10-31).
2. **It reads the code that merges.** A later push that changes the path's code reads the canary again.
3. **An arm no lab host can run merges off**, because its hardware, its OS or its session state is not in the lab.
   - It takes FR-135 §7.1's three steps.
   - Its canary runs on the release that carries it, by a local entry or by a push under D23.
   - Its flip comes in a later release.
   - That is what stands in for the lab canary where the lab cannot read it.
   - FR-135 §7.1's per-arm default holds: an arm nobody has read stays on the old path.
4. **The kill switch is the path's `rc_media_legacy` entry.**
   - A push sends a device that opted in back from its next session; D17 decides who opts in.
   - Every other device rolls back by a forward release with the default off, the risk D21 accepts.
5. **RED first is unchanged.** It is read on the release then current before the merge.
   - A pair's before is read on the release that carries the merge, through the same entry, while the old code still exists (AC25, AC26).

#### D23: a push may turn a path on

**What it changes.**

- `rc_media_canary` becomes pushable to a device that opted in to remote config, so a canary can start without a person at the device and without a release.
- It overturns FR-135 §7.1's "`rc_media_canary`, local only", and, for this key alone, FR-132's decision 1. `zero_copy` stays local.
- Before the code of #4991, the server refused the key by its whole name (`crates/modules/fleet/src/remote_config.rs:380-384`). This decision's anchors at `50ae77a54`, the master it was decided on, as all of §5.1's; the line as built is anchored in [remote-config.md](../remote-config.md#the-canary-list-pushable-inside-its-own-line-fr-167-d23).

**The security line:**

| A push that | Needs | Why |
|---|---|---|
| adds an entry to the list, turning a path on | `ADMINISTRATOR` | it puts code not yet proven in the field into a SYSTEM or root process |
| leaves a shorter list, `none`, or a clear | `MANAGE_AGENTS` alone, as `rc_media_legacy` does | it can only take new code away |
| leaves the list as it is | nothing beyond the write's own bit | `decide`'s rule for a family left unchanged (`crates/modules/fleet/src/remote_config.rs:206-231`) |

**Why `ADMINISTRATOR`**, bit 23 (`crates/db/src/models/role.rs:56`), the bit every check passes for (`has`, `:246-248`):

- **FR-132's decision 1 has two halves.**
  - Taking a path away is safe for every `DEFAULT_ADMIN` row, which holds `MANAGE_AGENTS` but not `ADMINISTRATOR` (`role.rs:152-177`).
  - Turning one on is the half to narrow. Its worst case is a path that crashes a daemon nothing restarts: an orphan `roomlerd run`, a container's PID 1, or a per-user Scheduled Task (`agents/roomlerd/src/supervision.rs:8-22`).
  - Such a device leaves the control plane. No push, no forward release and no SSH reaches it until a person does, since the updater runs in the daemon.
  - A supervised daemon comes back, and a kill push stored meanwhile applies from its next session.
- **Not `MANAGE_AGENTS` alone, as for `ice_host_ipv6` On (2026-12-14).** That push restores a proven default.
- **Not a new permission bit.**
  - The key is temporary: AC16 removes it at R15.
  - A bit stored in role masks is never reused (`role.rs:102-116`), and a new one would ride the additive reconcile of the managed roles.
  - `ADMINISTRATOR` already sits outside every managed role below it, so the line needs no new bit, no reconcile and no migration.

**What the device keeps**, as the code of #4991 requires:

1. **The gates stay.** Only the primary org's push is taken (`agents/roomlerd/src/signaling.rs:7005-7014`), and only on a device whose opt-in, read live, is on (`:7024-7036`). The server can never set the opt-in.
2. **The one read site stays a session's open** (`agents/roomlerd/src/remote_config.rs:324-355`).
   - A path whose new code runs before a session opens, at start, in the probe or in the hello, is not one a push may turn on.
   - So a fault comes after the device has connected and can take its next push.
3. **A crash guard.** An entry whose session the daemon did not survive is dropped at its next start and reported, as a probe's fault costs the cell it died in (#3267). A crash then costs the canary, never the device's reach.
4. **On a one-row Mac**, the root daemon's entries reach the GUI worker only as legacy entries, which can only send a path back (`remote_config.rs:335-341`). A pushed canary is not delegated that way. On a two-row Mac it goes to the worker's own row.
5. **`zero_copy` stays local** (FR-132's decision 1), so a pushed `zero_copy_shared` turns nothing on where `zero_copy` is off.
6. **Revoking the opt-in does not undo an entry already written.**
   - A push is written to the device's file before it is held (`remote_config.rs:746-794`).
   - The way back is a kill push sent while the opt-in holds, the crash guard, or the owner's `roomler config clear rc_media_canary`.

Every push, taken or refused, is audited as every desired-config write is (`config_audit`, `crates/modules/fleet/src/remote_config.rs:389-403`).

**As built (2026-12-15, #4991).** The hub approved the design with conditions, and the code follows them:

- **"Dropped" is built as HELD, and no new decision number is taken** (D27 is R7's AC5 bar).
  - An entry the daemon died under is held, never deleted from the file: every session refuses it as `<path>:crashed`, in its plan's `refused`, until the list stops naming it.
  - The desired config is re-sent at every reconnect, so a deleted entry would come straight back; the hold is what makes the drop stick.
  - The config report names it in `held`, and the server's state is `held`, never `applied`.
  - Re-adding it is a new add, so an `ADMINISTRATOR`'s.
- **The crash verdict is conservative, and deviates from #3289 on purpose.** A record left by a canary session that did not end cleanly holds its entries even across an unclean OS restart (a bugcheck, a power loss, a hard reset). Only a clean stop, a deliberate end, or the session's real end clears it, and the real end is the session's peer gone plus 30 s, since the media code's teardown runs after the peer. A GPU path can take the operating system down; a false hold costs one re-add, a false clear risks a crash loop on a fleet device.
- **An add is a set difference of whole names against the STORED request**, and from not managed every name is one. `none` and not managed stay two requests on the wire, in the store, on the device and in the dialog.
- **An add also needs the device's last hello to say `media-canary`**, matched by equality only: an agent before #4991 would drop the field unread and report the push applied, with no guard. A take-away needs nothing but `MANAGE_AGENTS`, on any agent.
- **No role definition, and no bit, changed.** One audit call site records every arm.
- **2026-12-15, the review's fixes (#5006), under the hub's ruling on its q2 (A for F4 and F3), with no new decision.**
  - The record's open is durable before the session runs the entry: its rename is flushed, so an OS crash cannot take it back.
  - Once a push named a held entry, only a push lifts its hold (`CanaryGuard::note_push`); a local edit lifts only an entry no push names. The reverse holds too (the hub's second review, P1): an entry only the device's own list names stays held while that list names it, whatever a push once named, and a record that cannot be read counts the list as pushed (P3).
  - **A false hold, on the conservative side:** a removal and a re-add the device never saw, because it was offline in between, leave the entry held. The way out: with the device online, a removal push (the hold lifts), then the `ADMINISTRATOR`'s add.
  - The store is a compare-and-swap on the revision the verdict read (409 on a lost race, audited `stale_revision`).
  - On an agent before #4991 the stored list does nothing either way; the listing notes it (`remote_config.ignored`), and the kill there is `rc_media_legacy`.
  - The record is released the grace after the LAST holder of the session's paths drops, and a clean stop clears it only once no media code can run (after the runtime's shutdown within its budget, or just before a deliberate exit).

The line as built, with its anchors, the version skew and the guard's diagram: [remote-config.md](../remote-config.md#the-canary-list-pushable-inside-its-own-line-fr-167-d23) and [rc-media-pipeline.md §2](../rc-media-pipeline.md#2-the-switches-rc_media_legacy-and-rc_media_canary).

#### D24: RTP deleted in R11, not ported, if no browser class paints through it

**What it changes.**

- R11 deletes the RTP transport, the agent's `media_pump` and the viewer's RTP paint paths, instead of porting it to an `RtpSink` on the new loop (FR-135 §6.7).
- RTP carries about 0.7 h a week (FR-135 §7.1), so a port earns nothing that the deletion does not.

**The read that decides it.** `rc.connect` v3's records and every later version's (`ui/src/composables/rcConnectTimingUpload.ts:143-145`; select `v` ≥ 3, since v4, #5043, is v3 plus four optional fields and a match on `v` = 3 drops it), on R13's rank (`rank` = `one`):

- no attempt whose `pick` is `rtp:h264` (`:79-81`), and none whose `painted_by` is `video` or `transform`, RTP's two paint paths (`:92-96`);
- by browser class, `ua` and `mobile` (`:87-89`, `:102`);
- over **14 days, ending in the week before R11's PR opens**, which run beside R8's two field weeks and cost the chain nothing;
- every browser class of FR-135 §12 seen in the window, or read by a field session of its own that paints by `dc`.

**If it holds, R11 deletes RTP.**

- R11 is then a deletion, like R13's second PR. Its §9 row has no pair, with this read in its place.
- The proof that FR-135 §7.1 asks of R11 names the RTP cell as downgraded, by D24 and its read.
- FR-135 §7.1's forced RTP sessions, H.264 on `<video>` on each OS, are owed by no gate after it.

**If it does not hold,** R11 ports RTP as FR-135 §6.7 designs it, and the class that painted through RTP is named here.

**The read (2026-12-16): FAILED. R11 ports RTP, by the operator's ruling the same day.**

> [!IMPORTANT]
> **The operator's ruling, 2026-12-16:** "let it count for now, but also fix the data-channel failure".
> - The RTP rescue below **counts**, so D24 stays **failed**, and **R11 ports RTP** (FR-135 §6.7's `RtpSink`) instead of deleting it.
> - The `cell_table` canary's D24/RTP hold (§5.1, D33's table) stands.
> - The data-channel failure behind the rescue is [#5043](https://github.com/roomler/roomler-ai/issues/5043): Android Chrome on a Windows host that offers only VP9 4:4:4 on the data channel.
> - It is D24's own ruling, so it takes no new D-number.

- **Only 7 days can be read at once.** `rc.connect` lives in `agent_logs` as a `browser` batch, and every batch expires 7 days after its `created_at` (`AgentLogBatch::TTL_SECONDS`, `crates/db/src/models/agent_log.rs:115`; the TTL index, `crates/modules/fleet/src/lib.rs:950`; both on master `4736551492`). The production database never holds the 14 days the read above asks for, so this read covered 7, and the re-run below is a 7-day read too.
- **The window:** [2026-12-09T11:50:20Z, 2026-12-16T11:50:20Z), read-only, on the production database. 368 `rc.connect` records, all v3 on `rank` = `one`; 226 painted.

| Class (`ua` / `mobile`) | Attempts | `rtp:h264` picks | Painted by `video` | Painted by `transform` |
|---|---|---|---|---|
| `chromium` / desktop | 295 | 1, **not painted** | 0 | 0 |
| `chromium` / mobile | 57 | 1 | **1** | 0 |
| `webkit` / desktop | 12 | 0 | 0 | 0 |
| `firefox` / desktop | 4 | 0 | 0 | 0 |
| `webkit` / mobile | **0: not seen** | — | — | — |

- **The rescue paint.** A `chromium` phone painted one attempt by `video` over `rtp:h264`. It was the ladder's sixth attempt, after four unpainted `dc:vp9:yuv420` attempts against a Windows device whose only data-channel transport is VP9 4:4:4 (`data-channel-vp9-444`). RTP was the rescue rung there, not the first pick: without it, that pair had no picture that evening. `chromium` / mobile painted by `dc` 18 times on other devices in the same window.
- **The unpainted pick.** A `chromium` desktop picked `rtp:h264` first once, on a device of the same shape. The device never answered, and the same browser then painted by `dc` on it. It painted nothing over RTP.
- **An adjacent finding that does not bear on D24.** In the same window one phone picked `dc:h264:yuv420` 18 times against one device, within three minutes, and painted none ([#5041](https://github.com/roomler/roomler-ai/issues/5041)). Every one stopped before `rc:session.created` reached the phone, so before any offer, and no H.264 reached a decoder. The rescue above followed `dc:vp9:yuv420` attempts, not H.264 ones ([#5041's findings](https://github.com/roomler/roomler-ai/issues/5041#issuecomment-7770454242)).
- **Coverage, owed by field sessions that paint by `dc`:**
  - Safari on iOS: not seen in the window.
  - Edge on Windows, Chrome on Linux and Chrome on macOS: the record carries the engine and `mobile` but no OS field, so each reads as `chromium` / desktop beside Chrome on Windows and cannot be told apart. Each needs a session of its own.

**What could reopen the delete.** Only a fresh D24 read that holds, and it runs only after #5043's fix has landed and been field-read:

1. #5043's fix lands, and a field session reads that pair painting by `dc`.
2. D24 re-runs over a **fresh** 7-day window that starts after that field read, by the rule above and on the same classes.
3. If that read holds, deleting RTP is proposed again as a decision of its own. Until then R11 ports RTP.

> [!WARNING]
> The re-run is one 7-day window, and the records live exactly 7 days. A record made at the window's start expires 7 days later, so the read runs at the window's end, and each minute it runs late loses a minute from the window's start.

#### D25: R7 before M3b, and M3b built inside R8

**The decision.** Both halves of the way the table above names. R7 lands without waiting for FR-70's M3b, and M3b is not built on `media_pump_ffmpeg_dc`: R8 builds it. The design check behind it is on #4984, and the operator was told as it started.

**What it changes.**

| What | The rule here | It changes |
|---|---|---|
| R7's gate | R7 waits for no M3b. It lands as its own RED, build and lab canary allow | FR-135 §7.3's edge from M3b to R7, and D4's first step |
| M3b, FR-135's R6 | Not built on `media_pump_ffmpeg_dc`. R8 builds it once: a `SessionController` that holds today's rate governor off the frame path, ticks it once per frame that reaches the encoder and publishes FR-70's `Plan` (`agents/roomlerd/src/encode/plan.rs:142-178`), and an `EncodeStage` that reads the plan and decides nothing | FR-135 §7.4's R6 row, and FR-70's phase line, which now points here |
| FR-70's owed driven reads | S1 and S2 of FR-70 §"M3a.5", B3's driven green and the two driven moves of §"The restarted week" run beside R7, on lab hosts. S1 and S2 read red first on the release before M3a.5 (0.4.239, by #4984's read), and every read reads green on the release then current. They gate R8's first canary, the first session whose loop reads the plan | FR-70's gate "M3b does not start before the week holds", which now holds R8's canary |
| R8's proof | Also M3's acceptance (FR-70 §"M3 — the plan handoff, as designed"): a source test that the stage's loop holds no governor tick, budget arithmetic, `merged_target` or lock; the B0 cells give the old pump's targets, skips and dims frame for frame in the simulator; and in the field, R8's pair within spread | FR-70's field gate for M3b, "a session whose heartbeat is indistinguishable from the release before it" |
| The ledger | R6's three rows, `peer:E37`, `peer:C23` and `enc:I253`, burn in R8's PRs. The 26 rows whose `retire_when` names M3b read it as R8's plan read | `docs/plans/rc-media-debt.tsv`, edited by R8's PRs as they burn |

**Why.**

- **M3b's pump is the one R8 deletes.** M3b replaces the inline arithmetic of `media_pump_ffmpeg_dc` (`agents/roomlerd/src/peer.rs:6715-10741`; the budget and the gate at `:8257-8330`, the governor's ticks at `:9614` and `:9792-9798`). R8's delete PR removes that pump (FR-135 §7.1, the `encode_stage` row). M3b's one lasting part, a controller off the frame path that publishes the `Plan`, is R8's own `SessionController` (FR-135 §6.1).
- **R7 needs nothing M3b builds.** R7 changes how two facts are measured: the DC wait, and the channel occupancy that the governor samples each frame (`agents/roomlerd/src/peer.rs:9796`, `agents/roomlerd/src/encode/governor.rs:1367-1371`). M3b changes who computes the decisions over them, and FR-70 keeps both inputs with the loop as facts (FR-70 §"M3a — the plan in SHADOW, as built"). The code holds the order R8 needs: `encode_stage` requires `dc_sink`, and no path requires M3b (`agents/roomlerd/src/media_paths.rs:133`).
- **D4's reason stands.** D4 put R7 before B2, so that B2's signal stops moving under it (FR-135 §6.6). That order is kept: R7, its week's compare, the shadow week, then B2, now FR-148's P5.
- **The chain gets shorter.** M3b has no estimate (FR-135 §7.4). By §7.4's costs and D21's rules, R8's field time starts 2-3 weeks sooner if M3b also takes the governor's tick off the frame path, as FR-135 §6.6 counted it, and about half a week sooner if M3b were only the plan read. R12, R14 and B2's shadow week hang off R7 and move up with it (FR-135 §7.3). The arithmetic is on #4984.

**What it costs.**

- R8 grows by the controller, about 3-5 engineer-days [reasoned], and becomes the head of the chain. Its design starts from R7's interface (#4985).
- R8's pair carries M3b's field proof together with R8's other changes, within spread. The frame-for-frame proof is the simulator's. Byte-identity in the field was not available on either path: a controller off the frame path keeps the per-frame cadence and not the instant of each sample [reasoned].
- The frame path keeps the governor's tick until R8 flips. FR-135 §7.4's R6 row names that move's gain without a number.

**What R7 keeps, so that FR-70's AC10 stays readable.** On the `dc_sink` arm, the sink's own "full" stays out of the byte-budget verdict that M3a's shadow judges, and the inline gate and the shadow read the same wait (`agents/roomlerd/src/peer.rs:8344-8348`, `:8362`). The governor's occupancy sample keeps its meaning: a depth less the free capacity, full at none (`agents/roomlerd/src/encode/governor.rs:1367-1371`).

**If an owed read finds a bug in the plan's producer**, it is fixed in `encode::plan`, which both loops share, before R8's first canary.

#### D26: R7's stall verdict keeps FR-79's proxy

**The question.** How does FR-79's stall verdict read a blocked send once R7 takes the data-channel mutex out?

- Today a send that blocks makes the FFmpeg data-channel pump wait at the `video-bytes` mutex inside its pass (`agents/roomlerd/src/peer.rs:10152`). The pass overruns, and the window is rejected as `AgentStalled` (`agents/roomlerd/src/encode/evidence.rs:66`).
- That stalled pass is what keeps the cut of 2026-09-08 12:15 away (6.60 → 0.68 Mbit/s in 36 s).
- FR-135 §6.7 asks R7 for FR-71 T2's real discriminator instead, "next window still blocked" (`docs/fr/FR-135-one-rc-media-pipeline.md:1158`, `docs/fr/FR-71-transport-stall-classification.md:142-188`).

| Option | What it does |
|---|---|
| **A, taken** | Keep FR-79's proxy. On the `dc_sink` arm the encode stage waits before capture while the sink is full, and that wait counts in its pass as the mutex wait does. So the 12:15 shape reads `AgentStalled` on both arms, and no rate law changes |
| B | T2's deferred verdict in the governor, on the `dc_sink` arm only. That is a change to the rate law, which is FR-148's |
| C | T2 on both arms. It changes the old path, so `dc_sink` would no longer be a kill switch |

**Taken on 2026-12-15 at A**, from R7's design (#4985), with the operator informed. If the operator says wait, D26 reads "the operator's; recommend A", and R7's PR waits for it.

**What it changes.**

- FR-135 §6.7's "a real discriminator in the same phase" no longer binds R7.
- FR-135 §7.2's "a discriminator and an honest wait" (`docs/fr/FR-135-one-rc-media-pipeline.md:1404`) reads "an honest wait".
- R7's GREEN for FR-79's replay (AC7) is the replay staying up because the wait makes a stalled pass, as the mutex did.

**Why.**

- FR-148 owns the rate law.
- The proxy keeps today's verdict on both arms. A send blocked for longer than a pass's budget makes one stalled pass, because the encode stage waits for it once: before capture on the new arm, after encode on the old one. FR-35's ×0.5 and the goodput fold see the same facts on both arms. **Corrected 2026-12-23: FR-79's evidence gate does not.** It reads `send_wait`, which holds the queue wait on the sink alone, so it rejects fewer windows there: 42 a session against 65 with the old path's inputs given back (D38, the stamp lead).
- So the week's compare by switch reads only what R7 moves: `send_wait` and the frame's age, which now contain the wait. The inputs of the law that R7 does not mean to move stay as they are on both arms: the blocked-send stall, the opener's probe, goodput and the send queue's occupancy.

**What FR-148 carries:** T2's discriminator, with B2 (its P5) or later, tuned on R7's numbers as D4 orders.

**Scope.** R7 puts the sink in the FFmpeg data-channel pump only, as R4b put the capture stage there. The VP9-444 pump keeps its per-frame take of the mutex (`agents/roomlerd/src/peer.rs:5332`) until R8's loop takes the sink. R7 also keeps what D25 asks of it.

#### D27: R7's pair reads R7's two claims, and what the user sees

**Why a bar now.** R7's RED on agent 0.4.248 (#4985, two relayed self-sessions on neo16, TURN over TCP and over UDP) read red per frame and missed the bar set before the run:

| | The bar set before the run | What the RED read |
|---|---|---|
| Each frame's wait at the mutex (`dc_lock`) | p50 ≥ 5 ms or p90 ≥ 20 ms over the moving windows | p50 and p90 under 1 ms, p99 32-64 ms; 1.7-2.0 % of frames waited 4 ms or more. **Missed** |
| What those waits add up to | none set | 26-47 % of the sender-side wait sits outside `send_wait` and the age: the heartbeat buckets' lower bound to the STALL lines' exact waits |
| A window's time at the mutex | none set | p90 32.5-32.7 % of the window, at most 55-59 % |

- **The wait is episodic, not steady.**
  - It comes when what the pump makes outruns what the pipe drains (`pipe_state` reads `overproduced` or `transit-stalled`).
  - A pass then waits out a send of hundreds of ms, up to 12.8 s, and its frame rate falls under the bar's moving threshold.
  - Between episodes 98 % of frames wait under 1 ms, so a per-frame percentile cannot see it.
- **It is outside the waiting frame's own numbers.** The pump takes the mutex (`agents/roomlerd/src/peer.rs:10152`) before it stamps the frame for the viewer's age (`:10211`) and for `send_wait` (`:10238-10240`). `send_wait` runs from that stamp (`:7647`).
- **In wall time it lies inside the previous frame's send.** So a window's `send_wait_max` shows the episode (in 247 of the 311 windows that had a wait). What no number shows is the waiting frame's own share.

**This bar was set after the RED's data was seen.** That is allowed for the GREEN only because it is fixed here, before any GREEN data exists. A GREEN read against another bar is no GREEN.

**R7's two claims.** Both are true by construction once the mutex is gone. So they prove that the change did what it says, not that the field got better:

| Claim | How it is read | RED (0.4.248) | GREEN |
|---|---|---|---|
| 1. No sender-side wait outside `send_wait` | Σ `dc_lock` ÷ (Σ `dc_lock` + Σ `send_wait`) over an arm's frames. The STALL lines give the exact waits of passes over budget, and the heartbeat buckets' lower bound gives the rest | 26-47 % | 0 on the `dc_sink` arm, where `dc_lock_ms` reads empty |
| 2. No time at the mutex | A window's time at the mutex, as a share of the window: p90 of the arm's windows | about 32 % | 0 on the `dc_sink` arm. Its `sink_wait_ms` share is recorded beside it: the same wait, moved before capture |

- **The pair counts only if its old arm met the condition.** The old arm reads at least 10 % on both claims, or the pair is read again.

**What the user sees, none of which may regress.** Each read follows FR-135 §14's pair method: the new arm against the old, and the change in its sense.

| Read | Statistic | No regression means |
|---|---|---|
| Viewer age | p50, p90 and p99 of the round's windows, corrected as below | the new arm at most 10 % above the old at p50, and at most 20 % above at p90 and at p99 |
| Delivered fps | the mean of the round's windows | the new arm at most 5 % below the old |
| Stall episodes | a run of STALL lines no more than 4 s apart, from the start of its first pass to the end of its last. Their count per 5 min, and the longest | the count at most 10 % above the old (rounded up to a whole episode), and the longest at most 25 % above |
| `frames_dropped_backpressure` | its count per arm | 0 where the old arm reads 0, else no more than the old |

- **The age needs one correction, because R7 moves it on purpose.**
  - The `dc_sink` arm's `viewer_age_ms` contains the queue wait, and the old arm's leaves out its wait at the mutex.
  - So the old arm is read as its `viewer_age_ms` plus its mean wait at the mutex in the same window, counted as in claim 1. Where the buckets' lower bound is used, the test is stricter on the new arm.
  - Where FR-98's L4 bench runs on the relay cell, its p50 and p95 are read as well, with no correction.
- **The week's compare by switch is unchanged** (FR-135 §14's R7 row: freezes, IDRs and L4).

**The setup:**

- **Interleaved arms:** off, on, off, on, at least two rounds of each (FR-135 §14's conditions). Off is `rc_media_legacy=dc_sink`; on is `rc_media_canary=dc_sink`.
- **Every round on the same host, path type and content:**
  - a relay forced in the viewer by FR-98 cell 4's method;
  - the same relay transport on both arms (the browser's pick, recorded);
  - a 60 Hz motion window, or N0's motion page.
- **The host's CPU load is recorded beside each round.**
- **A quieter host than neo16 was on 2026-12-15 is preferred,** or neo16 at a quiet hour.
- **A self-session's viewer decodes on the same host, so its decode is part of the pipe.** A round in which the viewer's tab stops answering ends there, and is read again.

**Where it is read.** Under D22 the pair may be read on #4994's own build before R7 merges, so D27 is on master first. R7's PR does not carry it.

#### D28: the frame path's locks, by name

**The question.** FR-70 M3's acceptance 1 says "no lock taken in the frame path". R8's encode stage takes the newest frame from R4b's slot, which is a `std::sync::Mutex`, and tells the capture stage its pace through R4b's command cell. Does the stage meet the acceptance, and how is it kept met?

**Taken on 2026-12-15** by the hub, from R8 part 1's build (#5003). The acceptance reads:

> No lock that can be held across a wait, an await or another task's I/O is taken in the frame path. The named short locks are R4b's slot and its `commands`, `facts`, `due` and `stopped`, tokio's `Notify` waiter list, and `OpenTrail` at an open. The locks M3 removes (the data-channel mutex, the pipeline's mutex) are gone from the pass.

| Lock | Where the stage's pass takes it | Every holder, and what it does under it | Held across a wait? |
|---|---|---|---|
| R4b's slot, `value` (`capture::stage::LatestSlot`) | `StageReader::take_blocking`, `StageReader::pace` (its `withhold`) | `publish_with` (a pure fold, `Staged::absorb`), `try_take`, `withhold`, `refresh`, `drain`, `take_until_async`, `take_blocking`, `close`: a swap, a fold, or the parked thread registered | No. `take_blocking` releases it before its `park_timeout`, and `take_until_async` before its await |
| `commands` | `StageReader::set_output_cap`, only when the cap moves | `Shared::command` (a closure writes fields), the capture loop's take (one statement) | No |
| `facts` | `StageReader::waiting` | `Shared::facts` (a copy), the capture loop's write | No |
| `due` | `StageReader::due` | a replace, the capture loop's read | No |
| `stopped` | `StageReader::stopped`, at the capture's end only | statement-scoped sets and takes | No |
| tokio `Notify`'s waiter list | `notify_one` from `StageReader::pace`, `due` and `set_output_cap` | tokio's own, never held across an await | No |
| `media_plan::OpenTrail` | an open, on the stage's thread | the open's candidate failures; the controller's `take()` | No. An open is the session's own stall (FR-65), as on the old pump |
| R7's sink registration (`DcSink::wake_when_ready`) | once, at the thread's start, outside the pass | the sink's wake clones the `Thread` | Not in the pass |
| The Mac's capture slot, `value` (the vendored scrap's `FrameSlot`; FR-135 R12, #4996) | Not the encode stage's pass: the scrap capture's worker thread, which the capture stage's ask awaits, in `scrap_backend`'s take on the `high_refresh` path (`wait_within`, then `try_take`) | `put` (the stream's handler: a store, then a notify), `try_take` (a take that never waits for the lock), `wait_within` (a look, then the condvar's wait) | No. `Condvar::wait_timeout` releases it while it waits, a wait bounded by the take's 100 ms budget; no I/O and no log line under it |

- **The locks M3 removes are gone from the pass.** The sink's `state`, `submit` and `facts` are atomics and a tokio `try_send` (R7's I2, I3). The followers' congestion is an atomic that the fan-out task keeps (`media_share::FanOutSink`, I6), and the fan-out itself runs on that task under the pipeline's lock.
- **The pass writes no log line.** A log layer can take a lock (the console's, the upload's) and wait on another task's I/O. Every line the old pump wrote from its pass is written by the controller, from the event that carries its facts.
- **Below the crate, the same on both arms:** the GPU device's `ID3D11Multithread` lock that FR-118's GPU frames share between capture and encoder, and FFmpeg's open-time lookups.

**How it is kept.** `the_stage_loop_decides_nothing_and_takes_no_lock` (`agents/roomlerd/src/encode/stage.rs`) fails on any lock, await, log line or blocking send in the functions the pass runs. `the_capture_reader_takes_only_the_named_short_locks` fails on any lock in R4b's reader other than these, by name. `the_mac_s_frame_slot_holds_its_lock_for_a_swap_only` (the same file) reads every method of every `FrameSlot` impl, signatures included, and fails on any lock but `value`, any wait but the condvar's, any I/O or log line, a guard or borrow handed out, a caller's closure run under the lock, or a public `value`, and the slot's own tests (`crates/vendored/scrap/src/common/slot.rs`, on every OS's lane) prove that its wait returns within its budget with nothing put and that a put wakes it. A new lock in the frame path is a change to this decision, made here first.

**Where it is written.** Here, and as FR-70 M3's acceptance 1 (`docs/fr/FR-70-media-pipeline-leaves-the-runtime.md`, "Acceptance for M3").

#### D29: R5's hand-off copies into device B's own pool, on the capture thread

**The question.** FR-135 §6.3 draws R5's hand-off with the encode stage taking the shared slot on device B: it acquires the slot's keyed mutex with key 1, converts and encodes from the slot, and releases it with 0. Building R5's second PR (#4987) showed what that form asks of the frame path: a frame that holds a keyed mutex from the capture stage until its last consumer lets go. Does R5 build the drawn form, or a copy into B's own pool on the capture thread?

**Taken on 2026-12-15** by the hub, on R5 PR 2's plan: **the copy.** Each frame crosses on one thread, the capture's:

1. A copies the frame into a keyed-mutex slot, releases it with key 1 and flushes A's context.
2. B takes the slot at once, copies it into a texture of B's own pool, releases it with key 0 and flushes B's context.
3. What leaves the capture stage is an ordinary pooled frame on B. The encoder takes it as it takes a frame on A today.

**It amends FR-135 §6.3's diagram.** FR-135 is pinned, so its §6.3 is not edited. Read its rows `E->>P: AcquireSync(1, timeout) on B` and `E->>P: ReleaseSync(0)` as the capture stage's B-side copy:

```mermaid
sequenceDiagram
  participant A as Capture stage, device A
  participant P as Shared slot, keyed mutex
  participant B as Capture stage, device B, same thread
  participant E as Encode stage, device B
  A->>A: AcquireNextFrame(timeout), a real wait that holds only A's lock
  A->>P: AcquireSync(slot's key, 20 ms), copy the frame into slot n, ReleaseSync(1), Flush A
  B->>P: AcquireSync(1, 0 ms), at once or a miss
  B->>B: copy slot n into a texture of B's own pool, ReleaseSync(0), Flush B
  B->>E: publish a pooled frame on B
  E->>E: convert and encode on B, with no keyed mutex
```

**Why.**

- **D28 and FR-70 M3.** The drawn form puts a keyed-mutex acquire, a lock with a wait, in the path of every consumer of a frame: the encoder's conversion, the CPU read, the pump's keepalive clone and the recorder. It holds the slot across convert and encode. FR-70 M3's acceptance 1, as D28 words it, allows no lock in the frame path that can be held across a wait, an await or another task's I/O. The copy keeps the cross-device protocol in one module (`capture::gpu_shared`) on one thread, and `GpuFrame` stays a plain value on one device.
- **The blast radius.** The daemon runs as SYSTEM on every enrolled host. A keyed-mutex state machine inside `GpuFrame` (refcounts, timeouts on the encode thread, a slot the keepalive pins) would be a hang surface in every consumer. The copy has one, on the capture thread, and every wait in it is bounded.
- **The child proves what runs.** The `gpu-shared` child (R5's first PR, #5000) hands a frame over through the function the session runs (`SharedSlots::hand_over`), so the proof's key covers the B-side copy.
- **The cost is measured, not assumed** (below).

**What it costs, and the bar.** One more GPU copy a frame, on B's queue. R5's pair (S13's bar) reads the session form's frame p50 and p90 against the one-device form on the same host. The bar is §6.3's +0.3-0.5 ms a frame plus the B copy's own GPU time, which the window line reads as `b_us_p50`.

- **On Intel,** QSV's population, which S13 never read, B's copy costs shared memory bandwidth. If the session form reads worse there than one device, R5 stays on one device there, by cell. That is §6.3's own rule, so there is no new switch.
- **The drawn form is reopened only on that evidence,** as a decision of its own, never inside R5's second PR.

**B's device lock is never held across a wait.** That is the hazard §6.3 removes, and the copy must not bring it back on B, where the encoder lives.

- **Does `IDXGIKeyedMutex::AcquireSync` on a texture opened on B take B's multithread lock while it waits? Yes, on WARP.** The D3D11 and DXGI references say nothing on it, so it was measured (`how_long_b_s_lock_waits_on_an_acquire_that_waits`, #5010's CI on 2026-12-15). An acquire on B waited out its 600 ms bound (611 ms, a timeout). Another thread asked for B's device lock 150 ms into that wait, and got it only 460 ms later, when the acquire ended. So a wait in B's acquire is a wait with the encoder's lock held. A hardware driver is read by the Intel canary.
- **So B never waits.** B's acquire comes right after A's release and flush on the same thread, so it is bounded at 0 ms (`B_SYNC_MS`). On WARP, B took 200 of 200 frames at 0 ms, and B's side read p50 20 µs, p99 48 µs and max 120 µs (`b_takes_at_once_every_frame_a_just_released`, the same run). The 1 ms fallback the hub allowed was not needed.
- **A miss costs its frame, never the encoder.** It counts as `sync_timeouts` and that frame goes out on the CPU. Three running turn the session's frames to the CPU for 60 s (`VP_RETRY_AFTER`), then it retries. A claimed session never hands out a frame of A's own pool, which the encoder on B would follow to A with a 0.6-0.9 s reopen.
- **A lock tail on B shows in the field.** The 30 s window line reads `b_us_p99` and `b_us_max` beside `b_us_p50`.

**Where it is written.** Here, in `docs/rc-media-pipeline.md`'s R5 section, and in the module docs of `capture::gpu_shared` and `system_context::zero_copy_shared`.

#### D31: the capture hold and the claim read one predicate

**The question.** R5's session form has two readers of the `gpu-shared` proof (#5014, from the review of #5010):

| Reader | Where, and when | Asked before #5014 |
|---|---|---|
| the capture hold | `capture::pace::shares`, at the pump's open | did this process's proof answer every cell it was asked, with at least one? |
| the claim | `system_context::zero_copy_shared::claim`, at the capture's first open | does the proof cover every proven GPU-input cell of this panel's vendor, with at least one? |

They disagreed in the direction that lifts the hold: on a panel of another vendor than the proof's (an NVIDIA-driven output on a hybrid laptop after an Intel session answered the proof), and for a GPU-input cell adopted after the proof (`caps::arm_retry`'s ladder). Such a session waited in its capture and kept one device. A capture that waits hands out no GPU frame of its own device, so every frame was read back on the CPU for the session's life, the cost the claim exists to avoid. One predicate needs the panel's vendor at the pump's open, before any capture device exists. Where does the hold learn it?

| Option | How the hold learns the panel's vendor |
|---|---|
| A | from a cache the claim writes at the capture's first open, as R17's class cache does (`pace::note_class`), with a walk while it is empty |
| B | from a walk at the pump's open, to the adapter that owns the primary output, by the rule the capture's own open binds device A by (`dxgi_direct::find_primary_output`) |

**Taken on 2026-12-15** for the hub, on #5014's PR: **B, the walk**, and ONE predicate, `encode::caps::shared::covers`, which both readers call. The claim reads the vendor off device A's adapter; the hold walks to the adapter device A is made on.

```mermaid
flowchart TD
  O["a pump's open: zero_copy_shared on, GPU frames at the open, R17's route not landing"] --> P{"the proof, read and never asked: did it prove a cell?"}
  P -->|"no: not_asked, running, failed, none_proven"| H["the hold stays: the pump keeps its sleeps, and walks no adapter"]
  P -->|"yes"| W{"walk to the adapter that owns the primary output"}
  W -->|"the walk failed"| H
  W -->|"its vendor"| C{"covers: the proof admits every proven GPU-input cell of that vendor, and one at least"}
  C -->|"no"| H
  C -->|"yes"| L["the hold lifts: the capture waits, and the claim takes device B"]
```

**Why B.**

| Case | A, a cache | B, a walk |
|---|---|---|
| A hybrid laptop docked, or a screen plugged in, between two sessions with none live | the cache holds the last capture's vendor until the next capture opens, so the next session's hold reads the old panel: #5014's first case again, with CPU frames for the session's life | reads the panel as it is at the pump's open |
| The first session after a start | no cache yet, so it walks anyway | the same walk. Its proof reads `not_asked` (its own open starts the child), which covers nothing, so it walks nothing |
| The SYSTEM worker | the claim's write, on the capture thread | a DXGI factory and an output enumeration on the pump's thread: no device, no duplication and no desktop to bind, as R17's `class_now` already walks at a pump's open |
| A User worker | never written | its proof is never asked (only the SYSTEM worker's DXGI arm asks it), so it walks nothing |
| A display change during a session | the hold is read once a pump and the claim once a capture, and a pump reopens its capture with the hold it read at its open (a capture error, a persisted transport flip, R4b's stage). So the two can drift apart mid-session: a panel that moved before such a reopen is #5014's first case again, with CPU frames for the rest of the session | the same: B changes only where the hold learns the vendor, not when it is read. #5025 reads the hold again at every capture (re)open |

**What it costs.** One factory and one enumeration of adapters and outputs at a pump's open, and only with `zero_copy_shared` on, GPU frames at the open, R17's route not landing, and a proof that proved a cell. A walk that fails keeps the hold.

**What is left.** A panel that moves between the hold's read and a claim's: the two then read two panels, and the session loses speed. Never a stall. #5025 takes it up ([D32](#d32-the-capture-hold-is-read-at-every-capture-reopen-by-one-walk)): the hold read again at every capture (re)open, by one walk that answers R5's and R17's questions alike.

| Window | How long | What the pair reads |
|---|---|---|
| The pump's open to its capture's first claim | The claim is read at the capture's first DXGI-direct open: about a second at most on a healthy start (`DXGI_INIT_MAX_ATTEMPTS`, 8 tries 120 ms apart), and a re-climb's 5 s or more after a start that fell to GDI (`DXGI_RECLIMB_INTERVAL`). A capture on the scrap rung reads no claim at all, and its frames are CPU frames anyway | `shares=true` beside a claim refusal, or beside no claim line |
| The pump's open to any reopen of its capture | Each `capture::open_async` starts a new capture worker, with a new home and a new claim, while the pump keeps the hold it read at its open. A pump reopens at a capture error, at a persisted transport flip (or its stage's `reopen_at`), and in R4b's stage on a capture error. A hybrid laptop docked to a screen on its NVIDIA GPU, then a flip: the new claim reads `not_proven:<an NVENC cell>` while the pump still waits, so every frame is read back on the CPU for the rest of the session | a later claim line that differs from the first. The other way, a hold that read `not_asked` beside a reopen that claims device B, costs sleeps only |

**The other way.** The one predicate also lifts the hold where the old one kept it while the claim took device B: a refused cell the panel no longer has. That cost the session only its pump's sleeps.

**How it is kept.** `the_capture_hold_lifts_exactly_where_the_claim_takes_device_b` (`system_context::zero_copy_shared`) reads both readers on the same cells and proof, row by row, and was red on the old hold. `capture::pace` holds a cell for each of #5014's two cases, the rows where the two already agreed (unchanged), the other way (the hold now lifts), and the walk's rules. With `zero_copy_shared` off neither the proof nor the adapters are read.

**Where it is written.** Here, in `docs/encoders.md`'s session form, in `docs/rc-media-pipeline.md`'s R5 section, and in the docs of `covers`, `capture::pace::shares` (`shares_with` since D32) and `system_context::zero_copy_shared`.

#### D32: the capture hold is read at every capture (re)open, by one walk

Taken on 2026-12-16 for #5025, read with anchors at `58487d6589`, the PR's code (with #5034 merged).

**The question** (#5025, with #5022's review m1). Two claims are read once per capture. Each capture open makes a new capture worker, with a new home for each claim (`agents/roomlerd/src/system_context/capture_pump.rs:690-692`):

- R5's claim: `system_context::zero_copy_shared::home_for` (`agents/roomlerd/src/system_context/zero_copy_shared.rs:103`).
- R17's route: `system_context::cross_adapter::home_for` (`agents/roomlerd/src/system_context/cross_adapter.rs:382`).

Their capture hold was read otherwise:

| Hold | Read before D32 | What went stale |
|---|---|---|
| R5's, `capture::pace::shares` | once per pump, by D31's walk | A reopen's capture reads its claim anew: after a capture error, a persisted transport flip, or R4b's stage. The pump kept the hold it read at its open |
| R17's, `capture::pace::lands` | once per pump, from a class cache (`pace::note_class`) and walked only while the cache was empty. Every SYSTEM capture's backend open wrote the cache, and nothing cleared it | The same, and across sessions as well: after the process's first capture, no hold walked again |

So a laptop docked to a screen on another vendor's adapter could leave the hold lifted while the new capture's claim refused. That happens mid-session before a reopen, or between two sessions. Such a capture waits on the panel's device, which then hands out no GPU frame of its own, so every frame is read back on the CPU for the capture's life.

Three things were settled first, and the hub accepted all three on 2026-12-16:

1. **One rule names the panel.** R17's walk named it by `encode::gpu_cross::pair_at` (`agents/roomlerd/src/encode/gpu_cross.rs:199`). D31's walk named it by `dxgi_direct::find_primary_output` (`agents/roomlerd/src/system_context/dxgi_direct.rs:1780`). They are the same rule:
   - `pair_at` takes the hardware adapter with `owns_panel`.
   - `gpu_cross::adapters` sets `owns_panel` from `find_primary_output`'s LUID (`agents/roomlerd/src/system_context/gpu_cross.rs:83-106`).
   - `find_primary_output` already skips a software adapter (`dxgi_direct.rs:1794`).
   - So on every host the panel is `find_primary_output`'s adapter. On a hybrid laptop whose primary output is on the NVIDIA adapter, both name that adapter.
   - Both claims bind by that adapter. Device A is made on it (`dxgi_direct.rs:565`). R5's claim reads device A's vendor, and R17's route reads its LUID.
   - The two walks were two enumerations at two instants. One walk ends even that race.
2. **Both gates stay in front of the one walk.**
   - R17's role gate, `walk_in` (`agents/roomlerd/src/capture/pace.rs:526`): a User worker reads no class and walks nothing.
   - R5's proof gate, `Proof::proves_none` inside `shares_with` (`pace.rs:446`): a proof that proved no cell covers nothing, so it needs no walk.
3. **The cache goes, with no fallback.**
   - A cache kept for a failed walk would serve the stale class exactly where the walk fails. That is where no output sits at the desktop's origin: a display off, or a mode change.
   - A failed walk that holds costs only the pump's sleeps.

**Taken.** The hold is read at every capture (re)open, by ONE walk that answers both questions:

```mermaid
flowchart TD
  O["a DataChannel pump opens a capture: its first open, or a reopen with zero_copy_shared or cross_adapter on"] --> G{"capture_wait on, and GPU frames at this open?"}
  G -->|"no"| N["no hold: nothing read past the switch, as before"]
  G -->|"yes"| R{"R17: cross_adapter on, and the SYSTEM worker?"}
  R -->|"yes"| W["ONE walk for this open: the adapter that owns the primary output, one enumeration"]
  W -->|"Panel.class"| L{"in R17's class?"}
  L -->|"yes"| U["the hold lifts: the capture waits"]
  R -->|"no"| S{"R5: zero_copy_shared on, and the proof proved a cell?"}
  L -->|"no"| S
  S -->|"yes"| W2["the same walk, read again, never made twice"]
  W2 -->|"Panel.cells"| C{"covers"}
  C -->|"yes"| U
  C -->|"no"| H["held: the pump keeps its sleeps"]
  S -->|"no"| H
```

| Where | What D32 does | Anchor |
|---|---|---|
| A pump's first open | `dc_capture_wait` (`pace.rs:80`) is `hold_at_open` with its reads passed in (`pace.rs:105`), the build's platform among them (`macos_build`, as `held_for` takes it), so its cells read the walk on the macOS lane too. The walk is made at most once for the open, by whichever hold asks first (`OneWalk`, `pace.rs:145`), and is never kept past the open. The VP9-444 pump decides its stage once on that answer (#5033) and opens `Opens::first`, made on it (`agents/roomlerd/src/peer/vp9_stage.rs:217`) | `agents/roomlerd/src/peer.rs:4147` (VP9-444), `:7049` (FFmpeg) |
| An inline reopen: a capture error, or the FFmpeg pump's transport flip | `dc_reopen` (`pace.rs:229`), only with `zero_copy_shared` or `cross_adapter` on (`rereads`, `pace.rs:210`). The old capture is set aside and let go of first where the old or the new capture waits. The hold is read again after the backoff, right before the open. The empty guard is armed again on a change (`EmptyGuard::arm`, `pace.rs:830`). Each such reopen makes its `Open` there, on the hold it read again (`dc_open(pace_capture, false, ..)`): the VP9-444 error arm keeps none from #5033's first read | `peer.rs:4867` (VP9-444 error, its open at `:4875`), `:8270` (FFmpeg flip), `:9083` (FFmpeg error) |
| Each capture stage's reopen: the FFmpeg pump's, and since #5009 the VP9-444 pump's on `encode_stage` | `dc_restage` (`pace.rs:273`), the hub's answer A to q1, with the `staged` its pump passed at its open (`true`, `false`). The hold is read again. Where it would now hold, the stage's capture stays paced and says so: the info line always, and one ladder entry a reopen with its own reason, `d32:held_at_stage_reopen` (`HELD_AT_STAGE_REOPEN`, `pace.rs:289`), up to four a session on a cap of its own (R17's moves never starve it, a full ladder never drops it) | `peer.rs:7094` (FFmpeg); VP9-444 by `Opens::restage` (`vp9_stage.rs:228`), which its stage's opener opens (`vp9_stage.rs:302`) |
| The walk | `system_context::gpu_cross::panel_in` and `panel_now` (`agents/roomlerd/src/system_context/gpu_cross.rs:127`, `:141`): one enumeration answers R5 (`Panel::cells`) and R17 (`Panel::class`, through `cross_adapter::class_in`, `cross_adapter.rs:135`) | |
| R17's hold | `lands_with` (`pace.rs:496`), with no cache: its source is `walk` or `walk_failed`. The route's open writes no cache any more | `cross_adapter.rs:486-489` |

**Why the stage's capture stays paced (q1 = A).**
- R4b runs no held session (`a_session_on_gpu_frames_never_enters_the_stage`, `agents/roomlerd/src/capture/stage.rs:3793`).
- With `encode_stage` (R8) on, the stage is the session's only frame source. A held capture inside it would be a form no stage has carried.
- So the stage's capture keeps the pace it opened with, and the residual is counted rather than hidden.

**What it costs.**
- At each open that asks for the walk: one DXGI factory and one enumeration of adapters and outputs. That is an open with GPU frames, and a gate that lets the walk through.
- At a reopen with both switches off: nothing.
- The field reads `walk_us` on the open's line: `FR-167 D32: one walk at this capture open read the panel's adapter for both holds`, or `… failed, so both holds hold`.
- `the_one_walk_is_cheap_at_an_open` bounds it in CI: p90 under 50 ms and the worst under 500 ms, over 32 walks.

**What is left.**

| Residual | What it costs | Where it ends |
|---|---|---|
| A capture stage's reopen that the hold would now hold (q1 = A) | That capture reads CPU frames until a later reopen that the hold lifts. Counted in `rc:media-plan` as `d32:held_at_stage_reopen`: one ladder entry a reopen, up to four a session on a cap of its own (R17's moves never starve it, a full ladder never drops it); the info line always | Only in the stage itself: the row retires when the stage learns to run a held session (its capture paced on CPU frames, or reopened off the stage), proven by a lab cell that docks a laptop to a screen on another vendor's adapter mid-session. The fleet count on R8's canary is read with its denominator stated (stage reopens on a multi-adapter host with either claim on), and a week that reads none retires nothing. Ledger row `d32:STAGE-HELD-1` in `docs/plans/rc-media-debt.tsv` |
| A panel that moves inside one capture's life: an in-place re-climb, or a `reset` | Each claim belongs to its capture for that capture's life. R17's: `claimed \|=` (`cross_adapter.rs:511`). R5's: from its first DXGI open on. A capture R17 claimed reads CPU frames until its route opens, which is R17's own rule. R5's rebuilds device B on the new adapter, and its misses fall to the CPU | That capture's next reopen, which D32 reads |

**OFF arm.** With `zero_copy_shared` and `cross_adapter` both off, or sent back by `rc_media_legacy`:
- A reopen reads nothing new and says nothing (`with_both_claims_off_a_reopen_reads_nothing_new`).
- The pump's first answer stands.
- The pumps' let-go, backoff and open run in their old order.

**How it is kept.** The red cells ran on master's code first, in #5025's PR's first commit:

| Cell | Module |
|---|---|
| `a_reopen_after_the_panel_moved_reads_the_hold_again` | `capture::pace` |
| `a_reopen_after_the_route_s_class_went_reads_the_hold_again` | `capture::pace` |
| `one_walk_at_an_open_answers_both_holds_and_the_next_open_walks_again` | `capture::pace` |
| `a_stage_reopen_the_hold_would_hold_stays_paced_and_says_so` | `capture::pace` |
| `every_dc_pump_reopen_reads_the_hold_again` | `capture::pace` |
| `a_panel_that_moved_between_sessions_is_read_as_it_is_now` | `system_context::cross_adapter`, through the capture open that wrote the cache |
| `the_vp9_stage_s_reopen_reads_the_hold_again` | `capture::pace`, after #5009 gave the VP9-444 pump a capture stage (red locally at `413705e1ca` (`left: 0, right: 1`), on the merge with it) |
| `each_vp9_444_open_from_one_decision_reads_the_walk` | `capture::pace`, after #5034 gave the VP9-444 pump one stage decision before its first open (`vp9_stage::Opens`): each of its three opens reads the walk where its capture opens. Red locally at `59a0a71de3`, the merge with it as text, with eight misses: `Opens` kept a stage-less `Open` from the first read, the error arm opened it, and the stage's opener opened `first` with no `dc_restage` |

Six more cells pin the rest:
- `the_one_walk_names_the_panel_the_capture_binds` pins the one rule.
- `both_gates_stand_in_front_of_the_one_walk` pins the gates.
- `the_one_walk_is_cheap_at_an_open` pins the cost.
- `a_stage_held_arrow_has_a_cap_of_its_own` (`media_plan`, every lane) pins the stage-held entry's own cap.
- `a_stage_held_reopen_writes_its_own_ladder_entry` (`capture::pace`, the capture-cells lane only, where its writer compiles) pins the entry the stage writes.
- `the_stage_s_reopen_reads_the_hold_again_and_opens_the_first_open` (`peer::vp9_stage`, the vp9-444 lane) pins that the VP9-444 stage's reopen reads the hold again with either claim on, and opens the first open at either pace.

**Where it is written.** Here, and in:
- `docs/encoders.md`'s session form;
- `docs/rc-media-pipeline.md`'s R5 section;
- `docs/remote-control.md`'s R17 lines;
- the docs of `capture::pace`.

#### D33: R10's readers, in the order they flip, and what one `open` reports

**The question.** R10 (#5028) moves the readers of FR-135 §6.5's table onto R9's `CELLS`, behind `cell_table`, and retires Media Foundation under D3. In what order do they flip, in how many PRs, what does the one `open(binding, …)` report per attempt, what does D3 cost, and how do the OFF arm and the hello stay byte-identical? This decision's anchors are at `a3a98fc04`, the master it was decided on.

**Taken on 2026-12-16** for the hub, on R10's first PR.

**The readers, in order, and the PR each lands in.**

| # | Reader | On master `a3a98fc04` | With `cell_table` on | PR |
|---|---|---|---|---|
| 1 | Hello | `caps::assemble` (`encode/caps.rs:4655`) writes the six probed fields; `cell_table::derive` only beside it | rendered from the rows by `derive`, Media Foundation's rows left out (D3) | R10a |
| 2 | Pick | `peer::session_codec` (`peer.rs:15292`) at the request: `pick_best_codec`'s union on a DataChannel (Dv1), `rtp_opener_opens` on RTP | `cell_table::pick` at the offer, once the transport and the session's arm are known: the proven rows of the session's path that the browser decodes, in the path's order, with `encoder_preference` applied on both paths (Dv14) | R10a |
| 3 | RTP bind | `rtp_track_codec` and `rtp_track_unanswerable` (`peer.rs:15324`, `:15346`) patch the track (Dv3) | the track takes the binding's codec; a DataChannel binding's placeholder by rule; no row in common is the refusal `no_common_codec` | R10a |
| 4 | DC dispatcher | `media_pump`'s four arms, each with its `cfg`s, and an open of `vp9_qsv` in the daemon to choose between two of them (`peer.rs:2495-2736`) | one arm, by the family of the binding's first row | R10b, after #5009 |
| 5 | DC open, RTP open, the bench's mirror | each codec's own cascade (`FfmpegDcCodec`, `encode::open_for_codec`, `encode/mod.rs:1833`) | one `open(binding, at, input)` on R8's `StageOpener` (`encode/stage.rs:203`), walking the binding's rows; RTP's opener and `encoder-smoke` walk the same binding | R10b; the RTP open in R10a, because the hello may stop advertising Media Foundation only in the PR whose RTP open stops opening it (the hub, 2026-12-16) |
| 6 | GPU plan | `gpu_input::plan`, by encoder name | the row's `input_forms` and the `gpu` child's proof, keyed by arm and cell | R10c |
| 7 | Probe | the cascade tables (`*_ENCODER_NAMES`) | its open list read from the rows. Both arms run this one probe: `the_ffmpeg_rows_are_the_cascade_tables_in_their_order` already proves the two lists equal, in order | R10c |
| — | The hybrid rule (FR-135 §6.3: the panel adapter's cell on the CORPLAP-2 class) | none | in `pick`, from the predicted capture adapter, which is when §6.5's `capture` argument joins `pick` | R10d. Its RED is an `agent_logs` read, so it waits for the field week |

R10's delete PR comes after the flip and D21's gate: the old readers, `pick_best_codec`'s `vp9` and `vp8` rungs, and `encode/mf/`.

**Why this order.** A reader flips only once every reader upstream of it reads rows, so no session reads a row that its upstream did not offer. The hello offers. The pick chooses from what was offered. The bind and the dispatcher follow the pick, and the open walks only what the pick chose. The GPU plan and the probe change what proves a row, not which row a session gets, so they go last. Splitting at #5009 keeps R10a out of `peer.rs`'s DataChannel pumps, which #5009 rewrites; R10a touches only the RTP pump's one open.

**The switch.** `cell_table`, FR-135 §7.1's name. `Rules::THIS_BUILD` builds it, and `new_by_default` does not hold it, so it is off by default.
- A session decides it at the offer with its other paths (`media_paths_for_session`, `signaling.rs:6042`), and the pick runs after that. The request still makes the old pick, and an OFF session keeps it.
- The hello is rendered at each send, for the process. Its arm is read from the same two keys, with no session's mark, and kept. A session runs ON only when its own arm and the arm of the last hello sent are both on. Otherwise it runs OFF, and `rc:media-plan` says which one said no.
- `cell_table` stands on `encode_stage` (§7.1's second table), because its DataChannel open is the stage's opener. `rc_media_legacy=encode_stage` sends `cell_table` back too, and a canary of `cell_table` without `encode_stage` is refused.

**What `open` reports, per attempt.** Each row the binding holds, in order, ends in one of these:

| Outcome | Means | Opens anything in the daemon? |
|---|---|---|
| `Opened { hw, input }` | the winner, and the last attempt | yes |
| `Refused { error }` | the backend's open returned an error | it tried |
| `Denied { list }` | the one predicate refused it before any open: `encoder_cells_deny` with the learned list, `zero_copy_deny` or `fps_deny` | no |
| `Unproven` | no probe child opened this row, or this input form of it | no |

- The attempts are R2's trail (`media_plan::OpenTrail`), named by `CellId`, so `rc:media-plan`'s ladder shows them. The session's summary names the cell that opened (N16).
- With no row opened, the session ends by name (`no_cell`) on both paths, never on a `NoopEncoder` (#3256's class).
  - **R10a's reading (2026-12-16, the RTP open):** the attempts go to the plan through `media_plan::rtp_rows_tried`, since the RTP pump records no `OpenTrail`. No row opened is a Noop that `end_no_video` ends before it paints (#3245), under the one name the wire carries from a device for it, `no_common_codec`: `no_cell` needs the hub to forward it (`device_end_limit`) and the viewer to word it, a server and viewer change that comes with its own PR. A reopen with no row after the session painted keeps #3245's rule (the viewer's stall watchdog), because that name ends the session as final. The viewer's text for `no_common_codec` names both sides since R10a (#5029's review m2): the browser cannot decode what the device sends, or the device cannot send what the browser decodes.
- What `pick` filtered out (browser, chroma, preference, path) is not an attempt: the binding names it once.
- **Amendment (2026-12-16, #5029's review M1): the hello never advertises what the pick refuses.**
  - R10a applies `encoder_preference` (Dv14) to the RTP track's rows only, and Dv14's DataChannel half moves to R10b, where the DataChannel's open and its hello move together.
  - Why: R10a's ON hello applies no preference, and its DataChannel still opens through the old pumps, which never read one. Every FFmpeg row is hardware, so under `software` a DataChannel filter refused each FFmpeg transport the hello advertised, as `no_common_codec`, where the OFF arm serves it.
  - `every_advertised_transport_binds_under_every_preference` holds the rule for every preference and every recorded hello, with the RTP track's H.264 for a browser that lists it. R10's RED runs every preference too. R10b keeps both green.
- **R10b item (#5029's review n1): the hello's arm is per process,** set when the caps are built, not when a viewer read them. A secondary org's session can run ON before that org's own beat re-sent an ON hello, and a viewer page opened on the OFF hello can start a session after the ON beat. That is safe only while the ON hello is a strict subset of the OFF one (`the_on_hello_is_the_off_hello_less_media_foundation`), which `arm.rs` states as its precondition. R10b, or any later reader, makes the arm per connection before an ON hello advertises what the OFF one lacks.
- **R10b's reading (2026-12-16, the DataChannel's dispatcher and open, #5028).**
  - **The dispatcher** runs at the pump's spawn (`peer::dc_on::run`), never inside `media_pump`, whose four DataChannel arms stay the OFF branch byte for byte (`the_four_dc_arms_stand_verbatim_on_the_off_branch` pins the span's length and its FNV-1a hash). One arm, by the family of the binding's first row.
  - **q10b1, the hub's ruling (a):** a binding that mixes families (VP9's: FFmpeg's `vp9_qsv` or `vp9_vaapi`, then libvpx) pre-opens its first row, under the walk's gates, at the probe's 480×270, and a failed pre-open runs the next family. That is OFF's `vp9_qsv` probe open, by rows.
    - The pre-open is the plan's `pre_open` (`<kind>:<cell>`) whichever way it ends, and an arrow to the next family's first row when it falls through, so the field can count both.
    - The ruling's three conditions hold: an ON = OFF cell for both outcomes (`a_dc_session_runs_the_family_of_its_bindings_first_row`), the pre-open countable on `rc:media-plan`, and the invariant cell green at every commit.
    - The residual: a host whose answer proves two FFmpeg VP9 rows pre-opens only the first, where OFF's `new_vp9` tries both. None of the 17 recorded hosts does.
    - One open that walks a binding across families is R11's, ledger row `r10b:PREOPEN-1`. Its trigger is the first field case where an in-session FFmpeg open fails after the pre-open passed.
  - **The unsaid VP9 ask, found here** (R10a's pick, live only once the DataChannel's open reads the binding): R10a bound a VP9 session that states no chroma to libvpx's default, 4:4:4, for every family, so with `cell_table` on an Intel or VA-API host lost its hardware VP9.
    - The binding is now each family's rows at the chroma its pump reads no word as (`pick::unsaid_chroma`): FFmpeg's 4:2:0 rows, then libvpx's at its default.
    - `an_unsaid_vp9_ask_on_a_qsv_or_vaapi_host_binds_its_ffmpeg_420_row_first` pins it. Until R10b merges, the hub holds every `cell_table` canary.
  - **The open.** The binding is held by the session's id for its pump's life (`cell_table::bound`), and the stage's openers read it where they are built:
    - FFmpeg's (`encode_stage_ffmpeg::open_fn`) walks the binding's FFmpeg rows in the cascades' order: at 4:4:4 the binding's own, with HEVC's and H.264's 4:2:0 fallback after; at 4:2:0 its 4:2:0 rows, rc.445's last backend first.
    - libvpx's (`VpxOpener::bound`) walks its row at the plan's chroma.
    - Each row reads the denylist, then `Unproven` against the answer in force, then one named open. A row that did not open is on the open's trail by its `CellId`, and its arrow carries the attempt's kind (n4 below).
    - A session whose stage was refused (`encode_stage:<why>`) opens by its cascade, and `cell_table:requires:encode_stage` says so. A follower of a shared pipeline opens nothing, as under OFF.
  - **The review's four items.**
    - n1: the arm stays per process. R10b's hello only drops, and `the_on_hello_never_offers_what_the_off_one_lacks` holds the precondition under every preference.
    - n2: the hello's arm reads the crash guard, with no wait and no write (`CanaryGuard::held_now`). A held `cell_table`, or a held path under it, renders the OFF hello.
    - n3: an ON DataChannel session never falls through to the RTP track. A family with no pump in the build, unreachable from a row this build proved, ends by name, `no_common_codec`.
    - n4: each cell-table row's arrow carries `kind`, `refused`, `denied` or `unproven` (`cell_table::note_kind`). A cascade's arrow carries none, so OFF's wire is unchanged.
  - **The bench's mirror moves to R10c.** `encoder-smoke` walks the binding once the probe reads the rows (row 7). A CLI process holds no probe answer to bind from before that.
  - **The #5038 review, folded in before the merge.**
    - M1: "advertised" is what the viewer reads. Its `agentOffersDcTransport` offers `data-channel-hevc` for an `ffmpeg-hevc_*` encoder name, and `-av1` for `ffmpeg-av1_*`, whatever `transports` says, so the ON hello drops those names with their transport (`viewer_reads_as`), and the invariant cell reads the hello through a port of the viewer's code, pinned to its source.
    - M1 (c) and m2: the hello's arm for a session is read once at its offer, and needs the ON hello for the process's preference to carry its transport (`hello_on_carries`). A DataChannel it lacks was asked by a viewer of the OFF hello, and that session runs OFF (`cell_table:hello`), served as the OFF hello promised. The per-process arm is then safe in both directions, and `arm`'s doc names both.
    - m1: a follower's plan names `cell_table` only beside a leader that runs both (`Plan::refuse_stage`, `follow_leader`).
    - m3: the ON dispatcher's wiring is held over `run`'s source, one cell for each regression the review named.
    - n2: a hold removes only its own binding. n3: a guard busy with a write keeps the hello's last arm. n4: under `software` a VA-API host keeps `vp9_vaapi`, which Dv6 calls software, as OFF does.
- The fleet week's bar (FR-135 §7.5) reads these: no `Opened` of a row the hello did not advertise, and none after a `Denied` or an `Unproven` of the same row.

**D3's cost, named.** With `cell_table` on, no Media Foundation row is in the hello, the pick or an open:

| Host | Loses | Runs instead |
|---|---|---|
| **every** Windows host, on RTP, NVENC, QSV and AMF hosts included: no FFmpeg H.264 row has the RTP path (`DC_REC`), and OFF's `auto` tries Media Foundation first (`open_default`) | hardware H.264 on RTP | OpenH264 on RTP, proven at L4 37 ms. The DataChannel's `data-channel-h264` is FFmpeg's, and unchanged |
| a session with `encoder_preference = hardware`, on RTP | hardware's meaning there: OFF opens Media Foundation first | OpenH264, as under `auto`: `pick` keeps the table's order for `hardware`, and the RTP track's H.264 row is OpenH264's alone |
| HEVC only through Media Foundation (`ROOMLERD_USE_FFMPEG=0`, or FFmpeg's HEVC denied) | `h265` in `codecs`, and HEVC on RTP | H.264 |
| any host, on RTP (`open_for_codec_av1` is Media Foundation's alone) | AV1 on RTP | a browser with neither H.264 nor HEVC is refused by name (`no_common_codec`), never given a silent track |

- D24's read failed on 2026-12-16, and by the operator's ruling that day R11 ports RTP (§5.1), so these RTP rows stay.
- **Canary hold (2026-12-16, #5029's review m3).** The first statement of this table named only hosts with no FFmpeg hardware cell, and D3's ruling rested on that narrower cost. So `cell_table` is **not** canaried on a device whose sessions paint over RTP until D24's read (due 2026-12-16 11:44Z) settles whether RTP is deleted or ported (R11). A DataChannel-only device may take it. **The read failed on 2026-12-16, and by the operator's ruling R11 ports RTP (§5.1, D24); this hold stands.**
- The probe keeps running Media Foundation in both arms until R10's delete PR, so an OFF session keeps it exactly as today. That PR deletes `encode/mf/` (2,118 lines).
- The release notes of the release that carries R10a name the cost, and the fixtures name it per host (below).

**The OFF arm, and the hello, byte for byte.**
- Each reader's ON arm is a new branch, taken only when the session (or, for the hello, the process) is on. The OFF branch is the code as it is, and a cell per reader pins it:
  - R9's gate over the recorded `hello`, whose fixtures do not change;
  - the pick and bind cells, which read the old functions and every recorded divergence (Dv1, Dv2, Dv3, Dv4 and Dv7 still read on the OFF arm);
  - and, in R10b, a source cell that the four arms stand verbatim on the OFF branch.
- The ON hello gets a second recorded column in `tests/fixtures/cell-table.hellos.json`, `hello_cell_table`, recorded only by intent (`CELL_TABLE_UPDATE=1`, with D3 as the reason). A cell holds it to the OFF hello less exactly Media Foundation's part: its `video_cells`, its `mf-*-hw` labels, and a codec in `codecs` that only Media Foundation gave. On a fixture with no Media Foundation row the two are the same bytes. `data-channel-vp9-444` stays on the wire in both.

**How it is kept.** R10a's RED is `a_session_binds_only_a_row_its_path_opens`. It runs the 17 fixtures × the hello's transports and no transport × three browser classes × both chroma requests × every preference (since #5029's review m1) through the arm the switch selects.
- With the ON arm wired to the old readers it is red: `data-channel-h264` bound to AV1 on the dev box's class (Dv1), and a `pick_best_codec` rung, `vp9` or `vp8`, that no recorded hello can reach.
- `divergences` still reads Dv4 on the guest class: `mf-h264-hw` over Microsoft's software MFT, #3256's class, which the ON hello no longer carries.
- With `pick` the cell is green, and the OFF arm still reads every recorded divergence.

#### D34: one clock wherever a stage paces the capture

**Taken on 2026-12-16 at B**, by the hub under D21's inform-only ruling: the operator was told, and may veto. It was proposed from #5033's reading, since it changes R4b's and R12's shipped semantics, and is built behind a media path of its own, `one_clock`, off (#5035). #5033 (VP9-444's part) landed on the rule before it.

**The question.** R12's second part (#5011) handed a staged capture's pace to its stage only on `high_refresh` (`pace::dc_open`: `paced && staged && high_refresh`). Every other staged capture ran **two clocks**: the stage's `FrameCadence`, and inside each ask its backend's own gate (`gate::Pacer::Own`):
- WGC's legacy period or slot-first gate;
- scrap's period, timed from the ask on Linux and macOS and from the arrival on Windows;
- the SYSTEM-context GDI bucket.

That covers R4b's FFmpeg sessions at 30 and 60, and a VP9-444 session's on `encode_stage` without `high_refresh`. Should `staged` alone hand the pace to the stage, at every rate, with `high_refresh` only lifting the rate cap above 60?

**The RED (#5033's reading on the FFmpeg pump's staged path, `high_refresh` off).** The same arms and the same bar as VP9-444's (`docs/rc-media-pipeline.md` §14, R12 for VP9-444): each backend's `next_frame` copied with its gate, on R4b's real stage, with the FFmpeg pump's own loop as the consumer. The bar is under 95 % of the target, or a p90 interval over 1.5 periods.

| Arm (frames the capture handed the stage) | 30 fps: /s, p90 ms | 60 fps: /s, p90 ms |
|---|---|---|
| any backend, the stage alone (B) | 30.00, 33.4 | 60.00, 16.7 |
| WGC + legacy gate (the default) | 29.33 (98 %), 34.7-34.8 | 57.67-58.00 (96-97 %), 17.6-17.7 |
| WGC + slot-first gate | 30.00, 34.1-34.2 | 60.00, 17.6-17.7 |
| scrap X11 + the period from the ask | 29.33 (98 %), 34.7-34.8 | **56.17 (94 %)** in one round, 57.83 in the other; 17.8 |
| scrap DXGI + the period from the arrival | **27.00-27.50 (90-92 %)**, 37.0-37.1 | **50.83-51.83 (85-86 %)**, 19.6-19.7 |
| SYSTEM GDI + its bucket | 30.00, 34.2 | 60.00, 17.7-17.8 |

The pump took what the capture handed it, to within 0.2 a second. Two rounds ran, the second in reverse order: the ignored cell `peer::vp9_stage::two_clocks::two_clocks_against_one_on_ffmpegs_staged_path`, posted on #5033. VP9-444's reading on the encode stage agrees to within about half a frame a second, because the clocks sit upstream of either encoder.

**Why.** A gate's whole-millisecond period (33 ms at 30, 16 ms at 60) sits under the cadence's (33.33 ms, 16.67 ms) by 0.33 ms at 30 and 0.67 ms at 60: that is all its slack. Its sleep overshoots by about 1.5 ms, more than either, and is stamped after the overshoot, so at both rates the lateness builds until `FrameCadence::admit` resets the grid (a frame two intervals late), and from then on the gate is the clock. For scrap on Windows, whose period runs from the frame's arrival (FR-107 P2b), the grab comes on top as well. The buckets have two frames of credit and never bind at the target, so they cost about a millisecond of p90 and no frames.

This may be part of R12's own RED, "0.9-42.1 % of windows at 90 % of target" (§3.1), on the sessions R4b stages. The model cannot say how much. That is the pair's read.

| Option | What hands the pace to the stage | `high_refresh` |
|---|---|---|
| A (#5011, before D34) | `paced && staged && high_refresh` | the pace and the rate above 60 |
| **B (taken)** | `paced && staged && one_clock`, a switch of its own | the rate above 60 only (`aimd::Ladder::of`, `PlanKnobs`), and a Mac's wait on delivery; it stands on `one_clock`, which its canary entry or its flipped default brings |

**As built (#5035).** A media path of its own, `one_clock`: off by default, turned on by `rc_media_canary` and sent back by `rc_media_legacy`, standing on `capture_wait` and `capture_stage` (FR-135 §7.1's second table), with `high_refresh` standing on it. Its canary is `rc_media_canary=capture_wait,capture_stage,one_clock`; `rc_media_legacy=one_clock` sends `high_refresh` back with it. Across a mixed fleet the kill switch is `rc_media_legacy=one_clock,high_refresh`: an agent older than D34 reads `one_clock` as an unknown entry and hands the pace over on `high_refresh`, as R12 did (#5040's review, n3).
- `pace::dc_open` reads `paced && staged && one_clock` for the handover, in `Open::paced_by_stage` (renamed from `high_refresh`, to what it now means).
- The stage's fine wait (`capture::hires_wait`) follows the handover, as it did.
- A Mac's hold stays on `high_refresh` (`mac_wakes_on_delivery`), so with `one_clock` alone a Mac is still held back, opens unpaced and hands no pace over.
- The OFF arm is the one before D34: with `one_clock` unnamed, every open hands the pace over exactly where R12's did (`pace`'s `with_one_clock_unnamed_every_open_hands_over_where_r12_s_did`, over 128 canary lists × four legacy entries × paced × staged).

**R12's canary strings keep working (#5034's review, n3).** `media_paths` refuses a path whose prerequisite is old, so once `high_refresh` stands on `one_clock` a canary that names `high_refresh` and not `one_clock` would lose R12, refused `requires:one_clock`. So an entry `high_refresh` **brings** `one_clock` (`media_paths::resolve_guarded`): the lists resolve again with `one_clock` added, and that answer stands only if `high_refresh` is new in it.
- The brought path is listed `brought` (the session's media-paths line, its last field), never `canary`, so the crash guard records only the entries the list names: a held `high_refresh` entry brings nothing while its default is off.
- **A flipped default brings it too** (#5040's review, m1). Without that, a release that flipped `high_refresh`'s default alone would never take it, since `one_clock`'s default is off. So `resolve_guarded` resolves again wherever `high_refresh` is asked, by its canary entry or by its default: a release that flips `high_refresh`'s default takes it where the three under it are new, as before D34, and brings `one_clock` there. What held the default back holds it still: a sink still off, a legacy `one_clock`, `high_refresh` or a path under them, and the crash guard's hold on a `one_clock` entry. A held `high_refresh` entry goes to its default, as D23's guard sends any withheld path, and that default brings. Its cell is `a_flipped_high_refresh_default_brings_one_clock_where_the_three_under_it_are_new`, and the model cell below runs under two flipped builds as well.
- `one_clock` comes last of `high_refresh`'s requirements in `MediaPath::ALL`'s order, and stands on a subset of them, so a list that names neither resolves as it did, its refusals included. The one difference: `one_clock` is among the paths a legacy `capture_wait` or `capture_stage` implies.
- `media_paths`'s `every_list_without_one_clock_resolves_as_before_d34` holds every subset of the other fourteen names, as the canary against no legacy and as the legacy against none and against R12's canary, to a model of the resolve before D34; and the first two under two builds that flip `high_refresh`'s default with `one_clock`'s off (alone, and with the three under it). `every_combination_keeps_the_rules` walks a fifth build, the second of those with every path built.

| `rc_media_canary` (no legacy) | `high_refresh` | `one_clock` | `refused` |
|---|---|---|---|
| `capture_wait,capture_stage,dc_sink,high_refresh` (R12's) | new | new, `brought` | none |
| `capture_wait,capture_stage,high_refresh` | old | old | `high_refresh:requires:dc_sink`, as before |
| the same as R12's, with `high_refresh` held by the crash guard | old | old | `high_refresh:crashed` |
| `capture_wait,capture_stage,one_clock` | old | new, `canary` | none |
| none, on a build that flips the defaults of `high_refresh` and the three under it, `one_clock`'s off (m1) | new | new, `brought` | none |

**A capture with no clock never reaches a pump's own loop (#5034's review, m2).** Under B the handover reaches every staged session once the path is on. That "a capture no stage paces keeps its gate" rested on the shape of the code between a pump's first open and its loop, pinned by source-text counts. So each data-channel pump now hands its own loop what `capture::stage::at_own_loop` gives back, on the line before the loop: a capture opened for a stage's pace is let go there, with a warning, and the loop's error arm reopens it stage-less, on the hold it read again (D32), with its gate. A `StagedCapture` (the R4b stage FFmpeg's loop reads) answers `false` and passes as it was. It was built before the handover, in the same PR. The let-go is a capture rung in the session's `rc:media-plan` too, `<backend> -> <backend>` with the reason `d34:let_go_at_own_loop`, counted from the ladder as D32's stage-held reopen is (#5040's review, n2).

**The GREEN (the stage harness, `one_clock` on beside off).** The arm is the product's own decision, `pace::dc_open(true, true, ..)` under each canary, never one picked by hand: `peer::vp9_stage::two_clocks::with_one_clock_every_staged_arm_reads_its_target`, ignored, about three minutes. Its RED on master's code ran every arm on its own gate, because `one_clock` was an unknown entry there, and failed on all twelve. Its GREEN, on #5035's build (frames handed to the stage a second, and their interval's p90; a range spans the 60 and 144 Hz panels):

| Arm | 30 fps, off | 30 fps, `one_clock` | 60 fps, off | 60 fps, `one_clock` |
|---|---|---|---|---|
| WGC (off: the legacy gate) | 29.00-29.33, 34.8-35.0 ms | **30.00**, 33.4 ms | 57.67-57.83, 17.6-17.7 ms | **60.00**, 16.7 ms |
| scrap on X11, a 3 ms grab (off: the period from the ask) | 29.17, 35.0 ms | **30.00**, 33.4 ms | 57.67, 17.8 ms | **60.00**, 16.7 ms |
| scrap on DXGI, a 2 ms grab (off: the period from the arrival) | 27.50, 37.0 ms | **30.00**, 33.4 ms | 51.33-51.83, 19.6-19.7 ms | **60.00**, 16.7 ms |
| SYSTEM GDI, an 8 ms blit (off: its bucket) | 30.00, 34.2 ms | **30.00**, 33.4 ms | 60.00, 17.7 ms | **60.00**, 16.7 ms |

On `one_clock` every arm is on `Gate::Stage`, and the stage took every frame it was handed. It is the model's GREEN, not the field's: the caveats below hold for it.

**Its risk.**
- **A capture with no clock at all**, if `staged` is ever stated wrongly. That is #5011's M1:
  - WGC hands over every delivery;
  - scrap grabs at every ask;
  - SYSTEM GDI blits with no bucket (it ran 58-61 frames a second at a 30 target, #3272).

  Before D34 only a `high_refresh` canary could reach it. Under B every staged session can, once the path is on. Its guards: `stage::no_stage` lets go of a capture opened for a stage that did not start; `stage::at_own_loop` lets go of one that reaches a pump's own loop (m2); each pump's stage-less reopen states `false` (made at the reopen, on the hold it read again: D32); and each pump's cells pin every open kind. The let-go and `no_stage` trust each capture's own `paced_by_stage()`, so a source cell (`pace`'s `every_capture_that_drops_its_gate_for_a_stage_answers_paced_by_stage_itself`, #5040's review m4) holds every `impl ScreenCapture` under `src` to one of two lists: the three that drop their gate on `Open::paced_by_stage` (scrap, WGC, the SYSTEM context's) override it; a capture that takes its frames from another delegates it; a new one fails until listed; and the product reads an `Open`'s `paced_by_stage` in the four places it names.
- **The stage's fine wait on every staged session**, not just on a `high_refresh` canary. That is a high-resolution waitable timer on Windows for the last 2 ms before each tick: one more wake a frame, at 30 and 60 as well. Its timer's life and its cost on Linux are a cell (#5040's review, m2): `stage`'s `a_staged_session_at_30_makes_one_timer_waits_once_a_tick_and_does_not_spin` reads a test-only ledger that `capture::hires_wait` keeps per thread. ONE timer a stage run, made on its thread at its first fine wait and dropped with the run; at most one fine wait a tick, each within `FINE` and the timer's slack; the stage's thread on the CPU for under a quarter of the second it ran; and no timer on a stage that does not pace its capture. Its cost on Windows' timer is read on the pair, on the GDI and WGC arms (#5035's AC4).
- **What else moves with the handover** (`docs/rc-media-pipeline.md` §12's table):
  - WGC's `MinUpdateInterval` after a move is set at once, not on the worker's 100 ms poll;
  - `ROOMLERD_CAPTURE_GATE` is no longer read;
  - scrap's period goes (it runs no bucket at 60 and under), and a capture slower than the cadence is asked again at once by the cadence (`FrameCadence::admit`, a frame two intervals late), as #5011's cells read above 60.

  Each is on every staged session under B, and it was read only on R12's canary.
- **The reading is a model**, with three caveats (#5034's review, n2):
  - it uses a synthetic panel and assumed grab costs (XShm 3 ms, DXGI 2 ms, GDI 8 ms), and every arm ran in WSL, so the 1.5 ms overshoot is Linux tokio's timer, not Windows';
  - WGC's own 16 ms `MinUpdateInterval` floor was left out of the model, and it is not neutral at 144 Hz;
  - the one-clock arm also turns on the stage's fine wait, so part of its p90 gain is the timer's, not the clock's.

  A field pair reads B's gain before it merges on: R12's pair, at 30 and 60, on the FFmpeg arms (`scripts/rc-pair.cjs`'s `D34`).

**Where it is written.** Here, in `docs/rc-media-pipeline.md` §2, §12 and §14, and in `docs/remote-control.md`'s R12 section and its `staged` table.

#### D35: the viewer's cap at 120 (a taken, b not now)

> **Answered by the operator on 2026-12-31** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8247555898)). **D35a: yes**, as the hub proposed it on 2026-12-16, in D34's direction. By D34's own rule a change to R4b's or R12's shipped semantics is the operator's, and D35a replaces rc.188's shipped skip with a capture pace. Its issue is [#5551](https://github.com/roomler/roomler-ai/issues/5551), built in [#5553](https://github.com/roomler/roomler-ai/pull/5553) as `viewer_pace`, off by default. **D35b: not now**, option A below. #5036, which counts the frames the RED lost, landed on 2026-12-16 (#5039). Anchors at `9320126025`.

**The RED.** R12's RED at 120 on the MacBook (#4986, agent 0.4.249, R12's OFF arm: 3024×1964, `hevc_videotoolbox` over the DataChannel, scrap, direct) captured 120 frames a second and encoded about 104 at p50. Over the session the pump captured 76,776 frames and encoded 57,474. The governor's own count of the frames it skipped for the viewer, `frames_skipped_decode`, read 19,176, two seconds before the last heartbeat: 99.3 % of the gap.

| Step | Code | What it does |
|---|---|---|
| The viewer's report | `ui/src/composables/useRemoteControl.ts`, `rc:decodestat` | two bad windows in a row (frames dropped to a decode backlog, or a backlog that stayed deep) send `struggling` |
| The cap | `encode/viewer_rate.rs:165-175` | struggling clamps the cap to what the viewer decoded, less a step |
| The divisor | `encode/viewer_rate.rs:209-212` | `ceil(capture_fps / cap_fps)`: at a 120 capture, **every cap from 61 to 119 sends 60** |
| The skip | `encode/governor.rs:2169-2179` | the pump drops every delta frame but one in `divisor`, after it captured it |

67 of the session's 147 cap lines say `struggling`, and none says age or link: the driver is the viewer's decoder in this pair. The skip counted its frames, but only on the "viewer-rate fps cap" line, which prints only on a window that moved the cap. #5036 puts them on the heartbeat.

**D35a, taken on 2026-12-31: the viewer's cap is an input to the capture clock's rate.**
- No integer divisor, and no second skip after the capture.
- Where a stage paces the capture, its cadence runs at the smaller of the target and the viewer's cap. Where the backend's own gate is the clock, the gate takes that rate.
- It buys at 60 as well: there, every cap from 31 to 59 sends 30 today.
- Its upper bound on this session: the mean rate from 89.9 to about 96.4 a second. The cap is already the viewer's figure less a step, so the gain is the quantisation, not the cause.
- A paced capture also stops copying and converting the frames the skip would throw away: about 23.8 MB a frame copied, and about 2.5 ms of conversion, at this size.
- Built in #5553 behind its own media path, `viewer_pace`, off by default and red first, in #5551 (part of #4958, `Refs #4986`). It holds with D34's `one_clock` (#5035) on and off: where no stage paces the capture, the pump holds its own asks either way, and the backend's gate stays at the session's rate, above the cap.
- **As built:** a capture stage takes the cap as one more limit on its cadence, and with no stage the pump holds its own asks to the same kind of cadence. The climb does not serve it, on this path only: each viewer's decoder has a cap of its own, stepped by that viewer's reports as they arrive. It halves when the viewer falls behind and finds a limit by trying, never from what the viewer decoded while it dropped frames. A stutter and a slow start to a movement leave no limit, and after five still minutes an old one is tried at the full rate, a second time where the work after them begins slowly. rc.188's loop keeps the link's part. The slowest viewer of a stream counts. With the switch off nothing changes. Detail: [rc-media-pipeline.md §12](../rc-media-pipeline.md).
- Its risk: rc.188 settles on the quantised rate by design, so the change moves its climb and settle, and FR-119's trial stretch (`TrialMeter::pause`, which the skip ends).

**D35b, answered "not now" on 2026-12-31 (option A): does a 120 session size the stream to the viewer's decode budget?**

3024 × 1964 × 120 = 712.7 M luma samples a second. HEVC level 5.1, the 4K60 class, guarantees 534.8 M, and this size at 90 fps is 534.5 M. A decoder held to level 5.1 has no headroom at 120 at this size. This is a hypothesis: the viewer's host and its load were not recorded, so the read cannot split the decoder's ceiling from its host's load.

| Option | At 120 on this pair | At 60 | Cost |
|---|---|---|---|
| **A** keep the resolution: the rate falls to what the viewer decodes, delivered without the divisor's loss by D35a | about 96 a second at 3024×1964 | unchanged (356 M samples a second is inside 5.1) | nothing beyond D35a |
| **B** size the stream to the viewer's decode budget: a pixel-rate check before the viewer struggles (the MediaCapabilities query R12's first part plans, `view:S33`; R12's viewer half is the draft [#5527](https://github.com/roomler/roomler-ai/pull/5527), not merged) | 120 at fewer pixels | unchanged | the viewer and the plan; MediaCapabilities' "smooth" is a browser's claim, not a measurement |

It trades sharpness for rate, a product choice, so it was the operator's. D21 rules the pace of rollout, not this.

**The answer is A:** the resolution stays. On this pair that leaves about 96 frames a second, under AC12's bar at 120. The cause rests on one read. B is the lever on the cause if a second viewer shows that the decoder, not its host, is the limit, and such a read reopens the question.

#### D36: the data channels' SCTP packet, sized for the smallest relayed path

> **Taken on 2026-12-17 at A, with the packetizer at b(ii)**, by the hub under D21 (q10 of #5043's worker), after an independent design review whose verdict was "proceed with changes". The operator was told and may veto. Anchors are at #5043's fix PR.

**The cause** (#5043, `docs/remote-control.md` §11.25). The vendored webrtc-sctp fixed its packet at `INITIAL_MTU` = 1,228 B (`crates/vendored/webrtc-sctp/src/association/mod.rs:62`), and nothing let a caller set another. Under AES-128-GCM DTLS that packet is a 1,265 B UDP payload, 37 B over what a 1,280 B IPv6 path through TURN's ChannelData carries (1,228). On such a path every full DATA packet is dropped and retransmitted at the same size, while DTLS, DCEP and SACKs, all small, pass: the channel opens and never delivers a key frame, and only an RTP rescue paints. Lab read A-M reproduced it (0 of 5 on the data channel, the TCP and RTP arms painting); `rc_transport`'s `the_first_key_frame_crosses_a_1280_byte_relayed_path` is its RED.

**The rule.** A session's SCTP packet is the largest that fits the smallest path a relayed session may ride, and every DATA packet is counted as it marshals.

| Part | Bytes | Where |
|---|---|---|
| The smallest path: IPv6's minimum link MTU | 1,280 | `SMALLEST_PATH`, `agents/roomlerd/src/rc_transport.rs` |
| Less IPv6 (40), UDP (8), TURN's ChannelData header (4) | 1,228 left | `PATH_HEADERS` |
| Less the DTLS record under AES-128-GCM: header 13, nonce 8, tag 16 | 1,191: libwebrtc's `kSctpMtu` | `DTLS_GCM_RECORD`, `SCTP_BUDGET` (`:56`) |
| Rounded down to whole 4-byte words, since every SCTP packet is | **1,188**: a full chunk of 1,160 B of data | `SCTP_PACKET` (`:62`) |

- **The packet.** `Config::max_packet_size` (`association/mod.rs:247`) sets the association's packet. Set, it is held to `MIN_PACKET_SIZE` (512)..=`INITIAL_MTU` and stored rounded down to whole words (`association_internal.rs:142-147`), so one full packet is `max_payload` + 28 at every size, and a T3 leaves the window at the session's own packet. `SettingEngine::set_sctp_max_packet_size` carries it (`crates/vendored/webrtc/src/api/setting_engine/mod.rs:138`, read at `sctp_transport/mod.rs:180`).
- **The count (b(ii)).** With a size set, the bundler and fast retransmit count each chunk's header and its padding (`exact_packets`, `association_internal.rs:57`; `:552`, `:2281`; `data_chunk_wire_size`, `association/mod.rs:75`). Upstream's count reads the next chunk's data alone, so a bundle can pass its limit by that chunk's 16 B header and up to 3 B of padding a chunk (1,150 + 50 B marshal to 1,248). At 1,188 that over-bundle would be lost on the very path the size is for. **Unset, both predicates are upstream's, verbatim**, so every association that sets no size, tunnel peers among them, sends byte for byte what it sent before: FR-148 P4b-1's golden (`deadline_test.rs:977`) holds it, untouched, and `test_an_unset_size_keeps_upstreams_over_bundle` pins the over-bundle that stays there (the tunnel side's own issue, #5063).
- **The switch.** The media path `dc_packet` (`agents/roomlerd/src/media_paths.rs:88`), built and **on by default** (`:295`). The session's paths give the packet, never the environment: `Policy::for_paths` (`rc_transport.rs:130`) after `Policy::from_env` (`peer.rs:523`), so a forced test policy cannot carry it either, and the policy's default and its parse from the environment set none: only the switch gives it. The session's `rc ICE: overlay` line names it (`sctp_packet`, `peer.rs:537`): 1188 on the new code, 0 on the old.
- **What legacy restores.** `rc_media_legacy=dc_packet` sets no size: webrtc-sctp's own 1,228 B packet and upstream's count, byte for byte (true only under b(ii)). It is pushable, since it only takes the new size away. It stands on nothing and nothing stands on it. `legacy_dc_packet_sends_the_old_packet_which_the_path_drops` keeps it as the negative control: on the same path it holds the viewer at 0 B, and the largest datagram the path drops is 1,265 B.
- **The mask was full,** and D37's `fresh_park`, the seventeenth name, has widened it to `u32` since. As written for D36: `dc_packet` is the sixteenth name and fills `MediaPath::bit()`'s `u16`; the next name widens `bit()`, `Rules` and `MediaPaths::old` to `u32` (`media_paths.rs:182`). The cells that walk every subset now walk 65,536.
- **D21's delete gate** retires the old arm as any path's: 7 days from the release that carries the merge, 20 moving hours or forced sessions, and no use.

**What it costs.** 1,160 B of data a packet against 1,200: −0.25 % goodput, +3.4 % packets a byte. The initial window is 4,380 B at both sizes; the `ssthresh` floor goes from 4,912 to 4,752. A session's receiver is unchanged: the size is the sender's, and both browsers have sent 1,191 B packets since 2021.

**What it does not cover.** Before TURN binds a channel, data rides Send and Data indications, 36 B or more instead of ChannelData's 4, and 1,188 + 37 + 48 does not fit 1,280 on IPv6 (libwebrtc's 1,191 has the same gap). The canary saw it at a session's start, and **again mid-session under loss, for a cause not yet known** (#5067). An IPv4 path under 1,257 B (nested VPNs) still leans on fragmentation, and `ROOMLERD_DTLS_LEGACY_SUITES=1`'s CBC suite adds 50 to 65 B, not 37. The general cure is path MTU discovery (PLPMTUD), later. Control chunks are not bounded by the packet (a SACK's gap blocks), unchanged and far from it in practice.

**The tests.** `rc_transport`'s relayed-path cells: the RED, now GREEN with no datagram over the path's size; the legacy arm's negative control; a second channel's 50 B messages between video messages whose last chunk is 1,100 B, with one fitting datagram in 40 lost, so fast retransmit and T3 re-bundle under the size, and the agent association's own count shows that fast retransmit ran (`a_second_channel_and_loss_keep_every_packet_within_the_path`); and the open path. The crate's own cells are at `association_internal_test.rs:1928-2015`. Each of the count's two pairs is one that upstream's count puts in one packet past the size: 1,100 + 50 B bundle to 1,196, and 1,101 + 43 B retransmit to 1,192. So each cell fails with its half of the count reverted.

**FR-148's instruments.** Its path timeline reads a T3's one-packet window as the session's own packet (`packetOf`, `scripts/rc-path-timeline.cjs:319`): `sctp_packet` from the rc ICE line, else the open line's `max_payload` + 28, else 1,228; its self-test ties both arms to the source. D42's conversion stays FR-148's: it converts `message_len=1200` and says why per line for a `dc_packet` session's 1,160 (0.923 would be its factor). FR-148's owner is told on its issue before the default flips.

**Its canary, before it merges on (D22).** A-M's shape against the PR's CI-built agent, both arms on that one build: the default must paint, `rc_media_legacy=dc_packet` must stall as on master, and the path's drop counter must read zero on the default arm. If it cannot run before the merge, the PR flips the default off (C) and the canary decides the flip.

**Its canary's read (2026-12-17; §8 has the numbers).** Bars 2 to 4 passed: the default painted every open on its first attempt with no recreate, the legacy arm stalled as on master, and every open's `sctp_packet` named its arm. **Bar 1 failed on its letter.** The capped path dropped a few default-arm datagrams of 1,300 B, and a diagnostic drive classified all of them as TURN **Data indications**, none as ChannelData. That is the edge "What it does not cover" names, measured: a 1,188 B packet framed 40 B larger than in ChannelData, in the first key-frame burst before a bound channel is in use. The hub ruled bar 1 **met in substance**:
- the agent's own packets never passed 1,188 B, and that is what D36 controls;
- every default open painted on attempt 1, in the clean opens' time band;
- 1,228 B fails these paths 0 of 5, and 1,188 B paints them;
- `rc_media_legacy=dc_packet` is a pushable way back.

`dc_packet` therefore merges on. Two items stay open:
- **#5067** owns the Data-indication edge: a size that covers it, PLPMTUD, and the agent's own TURN client, whose failed binding is never retried.
- **The held lossy session's over-size datagrams came mid-session.** That drive had no class rules, but the code leaves one reading: they were Data indications of 1,188 B packets. No SCTP packet is 1,231 B, since every one is whole words, and the relay does not pad ChannelData (the legacy control's was 1,297 B). So the Data-indication phase can recur mid-session under loss, for a cause not yet known. #5067 covers it. AC4's field read counts paints and recreates on a held session.

#### D37: on a relayed path, the park waits for an empty wire (`fresh_park`)

> **Taken on 2026-12-21 at B by the operator**, on R7's latency lead (#4958, the two reads of 2026-12-19 on CORPLAP-1). Its line anchors read at master `b019cc4bb1`, the master the lead was read against; the code this decision adds came after that pin and is named by name.

**The lead.** Two sessions on one corporate laptop over TURN/UDP, H.265 on `hevc_qsv` at 1920×1200, n = 1 each: the `dc_sink` arm's age pill read ~3,577, ~410, ~1,180 and ~42 ms, the old arm's ~98 and ~71 ms, with the same total stall time (Σ ≈ 23.4 s and ≈ 24.6 s) and the gate's skips at 0 against 357. The reading offered was that the park comes before the byte-budget gate, so the gate never skips and frames that waited behind the slow link go out late. The code reads it otherwise:

| Claim | What the code does |
|---|---|
| The park comes before the gate, so the gate never skips | The gate runs after the park, in the same pass, every pass (`agents/roomlerd/src/peer.rs:8513`, then `:8601`, `:8637` and `:8679`). The park ends when nothing is queued, at the dequeue of the frame now going out (`agents/roomlerd/src/media_sink.rs:326`, `:487`), so the gate reads the ledger of that one frame, as the old arm's gate does after its hand-over (`peer.rs:10572-10580`). 357 against 0 is a difference of inputs (a frame on the wire larger than the budget), not of code |
| Frames that waited behind the slow link go out late | True on both arms, and nothing drops or supersedes such a frame on either. The old arm holds it encoded at the mutex (`peer.rs:10483`) and stamps it after (`agent_epoch_us()`, `:10545`), so its age leaves the wait out. The sink stamps at encode end, so its age holds the wait. The seconds are the honest number, which D27's correction names |
| The 4-deep sink holds up to four stale frames | The park lets one access unit queue behind the wire; the other slots take an AU's extra packets |

So on both arms one frame waits, encoded, behind the one on the wire, and starts out one send late. On a relayed link whose sends block for seconds, its picture is seconds old when it does.

| Option | What it does |
|---|---|
| A | No change: correct the reading (D27), and decide `dc_sink`'s default on D27's pair |
| **B, taken** | On a relayed path, behind a path of its own, the park also waits out the frame on the wire. No frame waits encoded, none is dropped, and no key frame is asked |
| C | The sink drops a queued delta older than the path's queue window, and the chain rule asks for a key frame: the largest frame, on the slowest link (rc.111's shape) |

**The rule.** Under `fresh_park`, on a session whose transport is relayed (the pump's `constrained`), R7's pump takes the next frame only once nothing it handed to the sink is unsent: none queued, none on the wire.

| Part | What it does | Where |
|---|---|---|
| Where it waits | After the byte-budget gate opens and before the capture. The gate keeps `dc_sink`'s verdict, on the same facts at the same instant, so its skip and its AIMD decrease fire as on `dc_sink` while a frame larger than the budget is on the wire | `media_pump_ffmpeg_dc`, after the gate's `continue` and before `delivery.on_frame` |
| What it reads | The sink's byte ledger, `inflight_bytes`: the pump adds a frame's bytes at its hand-over, and the sink's task takes them away when the frame's send ends, sent or not. The pump's add is behind it by the time it waits, so 0 is "nothing handed is unsent" | `DcSink::wire_empty` |
| What wakes it | The sink's task, after each send ends, on a session with `fresh_park` only. `dc_sink` alone wakes the park at each dequeue, as before | `Shared::send_ended`, armed by `DcSink::wake_at_send_end` |
| How it counts | The pass's `sink` phase, as the park is (D26): pass work, so FR-79's proxy reads a blocked send as on `dc_sink`. `sink_wait_ms` and the age hold it | `PassTiming::sink_us` |
| Where it acts | Relayed sessions only. A direct session keeps `dc_sink`'s park, since the cost below is largest where the link is fast | the pump's `constrained`, read each pass |

**What it gives up.**

- **R7's claim that the depth, and so the lag, are the old path's** (`docs/rc-media-pipeline.md` §9). On this arm one frame is on the wire and none waits.
- **Frames on a saturated relayed link.** The capture and the encode no longer run while the previous frame is sent, so a frame's cycle is its send plus its capture and encode, not its send alone [reasoned]. At 15 ms of capture and encode, that is about 13 % fewer frames where a send takes 100 ms, and about 31 % where it takes 33 ms. D27's fps read ("at most 5 % below") does not bind this arm against `dc_sink`: its loss is read and stated beside its gain.

**What it gains.** A frame's picture is at most its capture and encode old when its send starts, whatever the send before it took [reasoned].

**The switch.** `fresh_park`, the seventeenth media path, built and off.

- It stands on `dc_sink`. A canary takes it only beside it (`rc_media_canary=dc_sink,fresh_park`), and `rc_media_legacy=dc_sink` sends it back too. `rc_media_legacy=fresh_park` keeps `dc_sink`'s park.
- It is matched by equality, as every name is, and is neither a prefix of another name nor prefixed by one.
- The masks widen to `u32` (`MediaPath::bit`, `Rules`, `MediaPaths::old`), and the cells that walk every subset now walk 131,072.

**Scope.** R7's FFmpeg data-channel pump. R8's encode stage parks by `DcSink::state`, which is unchanged: on a session the stage runs, `fresh_park` does nothing, and the pump says so once. The VP9-444 pump is not touched.

**Its read: the bar, set before any data.** Three arms on CORPLAP-1 over TURN/UDP, interleaved: off, `dc_sink`, and `dc_sink,fresh_park`, at least three sessions each, on the same screen (the plan is in the PR that builds this). GREEN, against `dc_sink` and against the old arm's age corrected as D27 says:

- `viewer_age_ms` at p50 and at p90 below both;
- STALL episodes per 5 min, counted as D27 counts them, no more than `dc_sink`'s;
- `frames_dropped_backpressure` 0 where the other arms read 0;
- the delivered fps read and stated beside the cost above.

**The tests.**

- `media_sink`: `wire_empty` waits for the send's end, not the dequeue; the send's end wakes the park only under `fresh_park`; and a simulated pump takes its next frame only once the wire is empty, or at the dequeue with `dc_sink` alone.
- `media_paths`: the word, its requirement, and the widened masks.
- `peer`, on the pump's text: the wait's place after the gate and before the capture, on `fresh_park` and a relayed path only, with `dc_sink`'s park and the old arm's mutex where they were.

**Its outcome (2026-12-22): RED, and it stays off (D38).** Three reads, on agent 0.4.252 (§8):

| Read | Did a relayed send block? | By the bar |
|---|---|---|
| CORPLAP-1, a screen that hardly moved, 2026-12-21 | no | RED on equal numbers: 37 against 37 ms at p50 |
| CORPLAP-1, a window dragged throughout, 2026-12-21 | no: every one of 88,090 waits was under 1 ms | GREEN by 0.5-2.5 ms, inside one arm's spread, on a cell where its case did not occur |
| The lab, a throttled relay, 2026-12-22 | yes, in every session | **RED**: age p50 496 ms against `dc_sink`'s 303, and 19.7 STALL episodes per 5 min against 14.2 |

- **Why it could not help: its wire is not the wire.** A send ends when SCTP has taken the bytes into its own queue, up to 128 KiB (`QUEUE_BYTES_LIMIT`, `crates/vendored/webrtc-sctp/src/queue/pending_queue.rs`). At the 1.5 Mbit/s that path drained, that is about 0.7 s, and the age is there. The park can save at most one frame's send, about 50 ms.
- **What to read next on that cell** is FR-148's in-flight budget (its D46), which bounds what SCTP holds.

#### D38: `dc_sink` goes on by default after three reads; `fresh_park` stays off

> **Taken by the operator on 2026-12-30** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8237785150)), after a hold since 2026-12-22. `dc_sink` goes on by default once three reads are no worse than the old path. No default has changed yet. The flip is built in [#5101](https://github.com/roomler/roomler-ai/pull/5101), a draft. This section names its code by name.

**The decision.**

| Encoder | Before the flip |
|---|---|
| VAAPI | nothing more |
| NVENC | one read of `dc_sink` against the old path |
| VideoToolbox | one read of `dc_sink` against the old path |
| QSV | the read with motion again, in two parts (below) |
| AMF | nothing: it goes on with the others, unread. The operator accepted it as an exception to D22's condition 3, on the word that no enrolled device has it. **That word was wrong:** the dev box opens `hevc_amf` and `h264_amf` on its second graphics chip, and NVENC stands before them. So a read is possible there, and the operator agreed to one on 2026-12-31 ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8262093534)). The flip does not wait for it |

- **"No worse" is D27's four reads of what the user sees:** the age at p50, p90 and p99, the frame rate, the STALL episodes, and the drops, each inside its limit.
- **One worse read stops the flip** and brings the decision back to the operator.
- **The comparison over TLS is read: worse on one clause, and the operator accepted that miss** (2026-12-31, [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8261817363); it was added to the plan that day and is not the operator's wording). On a TLS leg too narrow for the picture, `dc_sink` delivers 9.4 % fewer frames than the old path, where 5 % is allowed. It halves the age at the median and has a third of the STALL episodes. **The operator's answer, 2026-12-31** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8262093534)): this one miss, on a TLS leg that is too narrow, does not hold the flip. It is no new limit for D27: every other read keeps the 5 %, and one worse read there still stops the flip. The case that raised the question, about 8 Mbit/s at 88 ms, is not read: this cell's picture never needs that much.
- **The QSV read has two parts.** This is the plan of the read, fixed on 2026-12-30 before any data, and not the operator's wording, which asks for QSV with motion. Part 2 was moved to another laptop on 2026-12-31 and moved back the same day, before any session of it counted ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8249283450)).
  - Part 1 runs on a second Intel laptop, on the format its normal session opens. It has no HEVC encoder.
  - Part 2, which decides, is `hevc_qsv` with motion on the corporate laptop whose cell missed on 2026-12-21. The viewer is relayed over UDP, eight pairs of 180 s run in a drawn order, and `zero_copy` is on for both arms. It is not read yet.
  - It runs not before 2027-01-07, because FR-132's canary week holds that laptop until then (#3141). The flip waits for it.
  - **What a pass there says:** it is an older office laptop, so a pass speaks for that class, which the newer laptop would not have done.
  - Part 1 is extra evidence and never stands in for part 2. The flip waits for part 2.
- **Part 1 was read on 2026-12-31** (`av1_qsv` with motion on agent 0.4.271, relayed over UDP, eight randomised pairs; §8, [the read](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8244067615)). At the measured values `dc_sink` is no worse: every clause of D27 is inside its limit. It has two limits:
  - **The old arm did not meet D27's condition,** 28.6 % on claim 1 and 4.4 % on claim 2, where it needs at least 10 % on both. The relay seldom blocked. The pairs ran all the same, as fixed before the run.
  - **p99 is undecided:** the ratio is 1.10, its 95 % interval 0.73-1.64, and the limit 1.20.
- **One void session decides part 1's outcome.** In it the device's own relay leg came up over TLS, where every other session had UDP. The void rule was written before the first session, but applied after that session's figures were seen. Counted in place of its repeat, the read would miss.
- **`fresh_park` stays off,** as decided on 2026-12-22.

What follows is the evidence as it stood when the decision was taken.

**The question.** R7's sink merged off on every arm (#4994, agent 0.4.249), as D22 condition 3 asks where the lab cannot run an arm. Its reads on 0.4.252 are in. Does its default flip, and does D37's `fresh_park` flip with it?

| | Where it stands |
|---|---|
| `fresh_park` | **Stays built and off** (the operator, 2026-12-22). It read RED where its case occurred (D37's outcome, above) |
| `dc_sink` | **Built and off; it flips after the three reads above.** The operator first took it on 2026-12-22 on [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-7932562755)'s three-arm read. The canary on the flip's own build then missed a clause in its planned read, and a longer read came out undecided on the same clause. It was then held until the stamp lead (below) was tested. That was done on 2026-12-23, and the operator decided on 2026-12-30 |

**What each encoder was read on.** The flip acts in one pump, `media_pump_ffmpeg_dc`, so its arms are FFmpeg's encoders. Every read is `dc_sink` against the old path by D27's four "none may regress" reads.

| Encoder (OS) | Read | Verdict | What it does not show |
|---|---|---|---|
| VAAPI (Linux) | the lab, a throttled relay that blocked in every session: three sessions an arm on 0.4.252; the canary, two an arm and two extra; the longer read, 16 an arm. All 2026-12-22 | The 0.4.252 read **passes every clause**. The canary's planned read **misses p99 by 3 ms**. The longer read is **undecided on p99**, and inside every other limit | how often a real user's relay blocks: the throttle was synthetic |
| QSV (Windows) | CORPLAP-1, 0.4.252, 2026-12-21, three sessions an arm, twice | **static screen: passes** (37 against 37.5 ms, 46 against 50.5, 71 against 92.5). **Motion: misses, pooled**, at p90 (67 against 64.2 ms allowed), p99 (101 against 79.8) and fps (5.9 % below against 5 %), through one session | the relay never blocked there. The miss is one `dc_sink` session (59 / 81 / 118 ms) on a slower path, its sink waits all under 1 ms; the other two pass every clause, and pool at 40 / 53 / 66 ms |
| VideoToolbox (macOS) | none. The viewer's own box was too busy for a fair read: between 10:37Z and 13:48Z on 2026-12-22, 3 of 356 CPU samples were under 60 %, never two minutes running. The one session tried before that is void for the same reason | **unread** | everything about the sink on this encoder |
| NVENC (Windows) | none with `dc_sink` on. R7's RED of 2026-12-15 (neo16, agent 0.4.248) is the old path alone | **unread** | everything about the sink on this encoder |
| AMF (Windows) | none. No enrolled device advertised an FFmpeg AMF cell on 2026-12-22, but the dev box has one behind NVENC | **unread** | everything about the sink on this encoder |

- **The sink does not know the encoder.** `media_sink.rs` names none, and it starts before the session's first encoder opens. What an arm can differ in is when it returns a frame: the old path waits after the encode, the sink before the capture, so on the sink an encoder is given its next frame only once the queue is empty.
- **R7's two claims (D27) are 0 on the new arm** in every lab read, against 36.5-36.8 % and 40.7-42.4 % on the old.

**The canary, on the flip's own build.** `h264_vaapi` at 1920×1080, a lab TURN over UDP throttled to 1.7 Mbit/s, 180 s a session, the arms interleaved. Commit `433e35e9d5`: the relay flag it read is the one before #5103.

- **The arms resolve as designed.** With no key the sink ran in every session. `rc_media_legacy=dc_sink` gave the old path. `fresh_park` alone in the canary list took.
- **D27's "none may regress"** (read / limit):

| | Age p50, ms | p90, ms | p99, ms | fps | STALL episodes per 5 min | Longest, s | Drops |
|---|---|---|---|---|---|---|---|
| **The planned read**, two rounds | 296 / 441 | 941 / 1,096 | **1,401 / 1,398: misses** | 14.76 / 14.41 | 17.8 / 26 | 1.36 / 1.88 | 0 |
| Two extra rounds, decided after that miss, alone | 322 / 399 | 941 / 1,052 | **1,378 / 1,282: misses** | 14.98 / 14.32 | 14.4 / 24 | 1.46 / 1.88 | 0 |
| All four rounds: a second look, not the planned read | 304 / 435 | 941 / 1,072 | 1,396 / 1,398: inside by 2 ms | 14.87 / 14.36 | 16.1 / 25 | 1.46 / 1.88 | 0 |

- **What p99 can tell at this size:** little. Its value in each session, in ms:

| Run | The old path | `dc_sink` | Largest gap inside one arm |
|---|---|---|---|
| The read on 0.4.252 | 1,005 / 1,396 / 1,142 | 1,204 / 1,375 / 1,025 | 39 % and 34 % |
| The canary, all four rounds | 1,165 / 1,071 / 1,033 / 1,128 | 1,673 / 1,082 / 1,072 / 1,379 | 13 % and 56 % |

- Two sessions of one arm differ by more than the clause's 20 % in 8 of the 36 ordered pairs, so a few ms either way say nothing. The canary's miss stands as it was read.

**The longer read, its size fixed beforehand.** The same cell and setting, commit `96732973db` (with #5103; #5102, #5104 and #5105 are later and touch none of the sink's code). 16 sessions an arm of 180 s in randomised pairs; the void rule, the verdict and one secondary test were written down before the first session. None was void, and every heartbeat read constrained.

| D27, the default against legacy | Read | Limit | |
|---|---|---|---|
| Age p50 / p90, ms | 297 / 920 | 362.6 / 1,086.5 | inside |
| Age p99, ms | 1,374 | 1,668 | inside at the point, **undecided**: the ratio is 0.99 with a 95 % interval of 0.79-1.22 by session, and the limit is 1.20 |
| fps | 14.71 | 14.25 | inside |
| STALL episodes per 5 min; longest, s | 17.8; 1.66 | 22; 3.04 | inside |
| Drops | 0 | 0 | inside |

- **The secondary test: delivery stops.** In both arms most of the slowest windows follow a stop in the delivery. The stops go with SCTP's retransmission timeouts; the frames then arrive in a burst, and the viewer sheds deltas and asks for a key frame. The earlier 14 sessions had shown more stops on the sink (3.7 a session against 2.1), which is why this was tested on new sessions only.
- **Result: no difference shown at 5 %.** 3.69 stops a session on the sink against 2.75, one-sided exact p = 0.0715 over the 16 pairs. That is not proof of no difference: the interval of the gap, computed afterwards, is −0.25 to +2.13 stops a session.

**The stamp lead (tested 2026-12-23: not the explanation).** A frame's header timestamp is set after the mutex wait on the old path, and before the queue wait on the sink. The viewer's queue-growth figure (`QueueDrift`), which the controller turns into a "link" rate cut (`LinkLoop::observe`), is counted from that timestamp.

- So that figure is the path's queue on the old path, and the path's queue plus the sender's wait on the sink. D26's sentence that the law's inputs stay as they are on both arms does not hold for this one.
- Whether it makes the sink cut less, overshoot and stop more often is a guess. The code does not settle the direction. Link cuts a session read 4.3 on the sink against 6.2 in the longer read, looked at afterwards.
- **Tested on 2026-12-23, together with the second input that differs, `send_wait`: they do not explain the gap.** A lab branch, never merged, gave the sink both of the old path's inputs back. 32 randomised pairs on the lab cell, the size, the measures and the void rule written down first, none void. The gate held (rejected windows +22.3 a session, up in all 32 pairs), so the inputs reached the law. The main measure, all rate cuts a session, rose by 1.03 (95 % interval −0.30 to 2.37) where the gap to explain was 3. Both leads are dropped, and why the sink cuts less is open. Not shown: that the effect is zero, or anything of each input alone; and the 3 came from 16 pairs, looked at afterwards.

**D22's conditions, for the flip.**

| Condition | Where it stands |
|---|---|
| 1, 2: the canary on the PR's own build, for each arm a lab host can run | VAAPI: run, with the results above |
| 3: an arm no lab host can run merges off, canaries on the release that carries it, and flips in a later one | QSV is read on a release, with the motion miss above. **VideoToolbox, NVENC and AMF have had no canary.** By the decision, the first two are read before the flip, and QSV with motion again. AMF is the exception: it flips unread |
| 4: the kill switch | `rc_media_legacy=dc_sink`, pushed to a device that opted in; every other device by its own setting, or a forward release |
| 5: RED first | R7's RED of 2026-12-15 (§8) |

**What a flip would move by construction** (built and tested in #5101, not merged).

| | Today | With the flip |
|---|---|---|
| A session with no key | the mutex | the sink, with no `FR-135 media paths` line: the pump's `FR-135 R7 — dc_sink` line says it ran |
| A canary list that leaves `dc_sink` out (`capture_wait,capture_stage,encode_stage`, or `high_refresh`, or `fresh_park`) | refused, `requires:dc_sink` | takes, as the same list with `dc_sink` in it does today |
| `rc_media_legacy=dc_sink` | the old path, and with it `encode_stage`, `cell_table`, `rtp_sink`, `high_refresh` and `fresh_park` | the same |
| A `dc_sink` entry that D23's crash guard holds | the old path | the sink: the guard takes an entry away, never a release's default |

**What is still owed on R7.** The reads above: NVENC, VideoToolbox, and part 2 of QSV, on CORPLAP-1; the flip (#5101) in a release; the week's compare by switch (freezes, IDRs and L4); and the delete, on D21's gate, which starts only with a release whose default is the sink.

## 6. Out of scope

FR-135 §11 binds here unchanged, and one line is new:

- **One encode loop, one cell table, one encoder door and the deletions:** FR-170's, since 2026-12-23.
- **Conferencing and the overlay,** except where the RC media path rides them. The ICE fixes (#4946, #4949) are bugs with issues of their own, and this FR reads only their effect on a session's path.
- **Splitting the rest of `peer.rs`:** another FR.
- **A rate-control law:** FR-148's.
- **The alternatives already weighed** (FR-135 §5.8, §6.14).
- **WGC on the person's token for a SYSTEM install:** a later FR, on FR-135 §11's trigger.
- **Native viewers, host-side consent, the macOS native panel and input injection,** beyond what `rc:media-plan` says about them.
- **What FR-135 built and read.**

## 7. Related

| | How it touches this FR |
|---|---|
| [FR-135](FR-135-one-rc-media-pipeline.md) (#3293) | Its design, evidence and results are this FR's base. It closes on what it built, its unmet criteria move here, and its owed pairs are still read into its §14 |
| [FR-170](FR-170-rc-media-pipeline-one-loop.md) (#5157) | The other half since 2026-12-23: R8, R10, R11, R11b and R15, with AC8, AC9, AC14, AC15, AC16 and AC20. Its first flip waits for `capture_wait`, `capture_stage` and `dc_sink` here (its §3.3) |
| [FR-70](FR-70-media-pipeline-leaves-the-runtime.md) (#1330) | Closed 2026-12-23. Its M3b is built inside R8 (D25), so its open criteria are FR-170's AC7. The driven reads its AC10 still owes run beside R7, and gate R8's first canary |
| [FR-98](FR-98-input-to-photon-budget.md) (#2090) | Closed 2026-12-23. R4a is its C7 (#3275), whose A/B, flip and delete are left here. Its cells 3 and 4 are the L4 cells of R4a's and R4b's pairs and of AC11 |
| [FR-132](FR-132-zero-copy-by-default.md) (#3141) | D2 and D16 hold its `hevc_qsv` and `h264_qsv` flips, and those flips wait for R5 |
| [FR-119](FR-119-high-refresh-streaming.md) (#2670) | AC21 needs its 120 trial to conclude `Proven`, and it runs none on a relay. R12's GREEN includes its default-on criteria |
| [FR-148](FR-148-path-measured-plan-follows.md) (#3953) | It owns the rate-control law: B2 and B3 are its P5, FR-71 T2's stall discriminator comes with B2 (D26), D12's grant is its P3-5 (parked since 2026-12-23), the idle spend of AC19 is its AC35, R7 moves what its controller reads, and R12's rungs land on its ceiling. Its holds bind every phase and read here: none turns on a path FR-148 holds off |
| [FR-164](FR-164-one-lock-state.md) (#4853) | Closed 2026-12-29. One lock state: every part of the agent reads the console's lock from the session's own lock state. AC23's lock and `Winlogon` reads read that state |
| [FR-108](FR-108-display-follows-the-viewer.md) (#2322) | Closed 2026-12-31. Display match changes the host's mode, and only on an unattended screen, a locked one among them. A mode change reopens capture, so R4b's reopen rule and AC23's lock reads are read with its decision lines beside them |
| #4921 | R17's child took the duplication's first frame, which is uniform on neo16, so the route never proved there. Fixed by #4923, in agents from 0.4.248 on. Closed 2026-12-30 into #4958 with its field read still owed, and AC21 and AC23 wait for that read |
| #4945 | On Windows, one ICMP port-unreachable ends an ICE candidate's receive loop, so a browser on the same LAN fell to the relay, where FR-119 refuses 120. Fixed by #4946, in agents from 0.4.248 on. Closed 2026-12-26 after its read on a lab guest: on 0.4.260 the session stayed direct for 10 min through the errors that sent 0.4.246 to the relay |
| #4947 | The Windows interface list byte-reversed every IPv6 address, so a Windows agent offered no IPv6 host candidate, another direct path on the same LAN. Fixed by #4949, in agents from 0.4.248 on. Closed 2026-12-27 |
| #3334 | The FFmpeg DC pump forces a key frame per frame until the channel opens. R8 replaces that pump, so it went to FR-170 with R8 (#5002) |
| #4664 | The L4 bench's last batch never reached the server at Disconnect. Fixed by #4668 on 2026-11-29, before this FR opened, so an L4 read here (AC11, AC12 and the pairs) carries its last batch |
| #1152 | On the MacBook, `h264_videotoolbox` reads 10-100 times the viewer age of `hevc_videotoolbox`. Closed into this FR on 2026-12-23. It was last measured on 0.4.43, so the first step is a new read of H.264 against HEVC on a Mac, and AC10 takes it. What it finds is a cell fact for R10's table (FR-170) |
| PR #4923 | #4921's fix, merged 2026-12-14, in agent 0.4.248 |
| PR #4943 | R13's second PR, merged 2026-12-31 as `380439687e`; its three gates are in §3.3. It is live from the web roll that carries it |
| PR #4946 | #4945's fix, merged 2026-12-14, in agent 0.4.248 |
| PR #4949 | #4947's fix, merged 2026-12-14 after #4946, in agent 0.4.248 |

## 8. Field log

The first rows are R7's and S5's. FR-135's owed reads (§3.4) are not made yet. Their numbers go into FR-135 §14's rows and its §13, and a row here will name each one, with its build.

| Date | What | Result | Link |
|---|---|---|---|
| 2026-12-15 | R7's RED on agent 0.4.248: two relayed self-sessions on neo16, TURN over TCP (17 min) and over UDP (9 min), AV1 at 30 fps, a 60 Hz motion window | Red per frame: 26-47 % of the sender-side wait is outside `send_wait` and the age. The bar set before the run missed it, because the wait comes in episodes (D27) | [#4985](https://github.com/roomler/roomler-ai/issues/4985#issuecomment-7723235860) |
| 2026-12-15 | R7's first field RED, on agent 0.4.248 with `dc_sink` off: a held session to CORPLAP-1, the corporate laptop, in the release's field reads after 0.4.248 published | One STALL line with `dominant=dc_lock` and `dc_lock_ms=614.288` at +79 s into the session; beside it a STALL line with `open_ms=912` and `dominant=open`. One pass waited 614 ms at the mutex, outside its own `send_wait` and age | [#4985](https://github.com/roomler/roomler-ai/issues/4985), [D27](#d27-r7s-pair-reads-r7s-two-claims-and-what-the-user-sees) |
| 2026-12-15 | R7's second field RED, on agent 0.4.248 with `dc_sink` off: CORPLAP-1 again, in the field reads after the server's promote | One STALL line with `dominant=dc_lock` and `dc_lock_ms=224` at +124 s into the session | [#4985](https://github.com/roomler/roomler-ai/issues/4985), [D27](#d27-r7s-pair-reads-r7s-two-claims-and-what-the-user-sees) |
| 2026-12-15 | S5 on agent 0.4.248, R14's RED: a Linux lab guest's VP9-444 DC pump (ordered, reliable `video-bytes`) through the control's relay to a headless viewer. A UDP arm at RTT 80 ms with 1 % loss (13 min of loss runs), and a TURN-over-TLS arm with 1 % loss and a 2 Mbit/s queue (11 min) | **Not red, so R14 is dropped.**<br>**UDP arm NOT RED.** T3 expiries run 5.8 per 5 min, as predicted, but only 6 of the 13 gaps of 1 s or more fall in a delivery line that counts one, against a bar of 2/3. 96 % of the 113.5 paint gaps over 200 ms per 5 min are sub-second waits behind a fast retransmit (250 per 5 min), and no RTO floor touches them. A floor that caught every long gap would still leave each one a freeze.<br>**TCP-carried arm NOT CLEAN.** It had no T3 at today's 1 s floor, but acks reached 832 ms and gaps of 256 ms to 1 s ran 12.3 per 5 min above the control, so a lower floor fires spuriously there.<br>A lossy relay's sub-second waits belong to FR-148 D55's deadline-limited channel (`video-deadline`), which this read did not run. The viewer's box sat at 100 % CPU through every run, control and loss alike | [#4990](https://github.com/roomler/roomler-ai/issues/4990#issuecomment-7751935562) |
| 2026-12-15 | The sitting for §3.4's owed reads, planned for that evening on neo16, agent 0.4.248 | **Not held.** At its cutoff, 19:15Z, the operator was not at neo16, and other work had held its CPU at 91-100 % since 17:30Z. No read was made and nothing on neo16 was changed | [#4988](https://github.com/roomler/roomler-ai/issues/4988#issuecomment-7719745906) |
| 2026-12-16 | R12's RED at 120 on the MacBook, 05:06-05:17Z, agent 0.4.249 with `high_refresh` off: 3024×1964, `hevc_videotoolbox` over the data channel, direct, FR-119 granted 120 | **RED:** the delivered rate was 86.6 % of 120 at p50 and 30.6 % at p5, against §3.5's 95 % and 90 %. The encoder sent at most 8.6 Mbit/s, so the 25 M cap did not cost the frames. The viewer-rate skip dropped nearly all of those lost (§5.1, D35). 144 is unread: this panel stops at 120. neo16's RED is still owed | [#4988](https://github.com/roomler/roomler-ai/issues/4988#issuecomment-7719745906), [the diagnosis](https://github.com/roomler/roomler-ai/issues/4986#issuecomment-7760509388) |
| 2026-12-16 | R7's D27 pair on agent 0.4.249, on the lab Mac (a macOS VM on Apple silicon): VideoToolbox H.264 on the FFmpeg DC pump, relayed over UDP to one headless Edge on the dev box. Each arm set by the device's own local `rc_media_legacy`, with `rc_media_canary = dc_sink`; rounds R2 on, R3 off, R4 on, 10 min each (R1 aborted by the harness, not counted) | **NOT REACHED: the viewer set the device's rate.** The viewer's decode sat in the 512-1023 ms bucket, `struggling` held in 1,925 of 1,926 reports, and 96-98 % of windows read `viewer-late` at viewer-box loads from 57 % to 100 %. So the device sent about 10.6 fps against its 30 fps target, and the DC path idled on both arms: Σ`send_wait` about 0.3 s per round against the RED's 350-364 s, and Σ`dc_lock` = 0 on the off arm. **D27's old-arm condition is NOT MET.** Age, fps, STALL episodes and drops were equal on the two arms, a guard rail only.<br>**What would make the old arm pay:** a cell whose pump outruns its drain, as in the RED, with `overproduced` or `transit-stalled` windows and `send_wait` a sizeable share of wall time. The RED's relayed AV1/NVENC self-sessions at a 30 fps target, and the corporate laptop's held QSV session, are such cells. A better viewer is necessary, so the device runs at its target, but it is not sufficient: H.264 at 1.5 Mbit/s may still not fill the channel. The viewer's bar is in [`docs/rc-field-rig.md` §2.4](../rc-field-rig.md#24-a-viewer-that-sets-the-devices-rate) | [#4985](https://github.com/roomler/roomler-ai/issues/4985#issuecomment-7757200804) |
| 2026-12-16 | R13 gate 2 and D24's read, one read-only pass of `rc.connect` v3 on the production database (`scripts/prod-mongo-read.sh`, read only, nothing written), over the 7 days [2026-12-09T11:50:20Z, 2026-12-16T11:50:20Z) that the records' TTL leaves. 368 records, all v3 on `rank` = `one`, 226 painted | **R13 gate 2 HOLDS:** 0 `transform` of 226 painted (225 `dc`, 1 `video`), so #4943 waits on gates 1 and 3 only (§3.3).<br>**D24 FAILS, by the rule as written:** one `chromium` phone painted by `video` over `rtp:h264`, RTP as the rescue rung after four unpainted `dc:vp9:yuv420` attempts on a device whose only data-channel transport is VP9 4:4:4; one `chromium` desktop picked `rtp:h264` and painted nothing. Every other class: 0 RTP. Safari on iOS not seen. The operator ruled the same day: "let it count for now, but also fix the data-channel failure". So D24 stays failed, R11 ports RTP, and the failure is #5043 (§5.1, D24) | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-7769729640) |
| 2026-12-16 | #5043 A1 (lab): random loss on the viewer's relay leg, both ways. A lab guest with no GPU on agent 0.4.249, whose only data-channel transport is libvpx VP9 4:4:4, and a headless desktop Chromium on the production web build, relay-only; every open picked `dc:vp9:yuv444` | **NOT RED:** every open painted | [#5043](https://github.com/roomler/roomler-ai/issues/5043#issuecomment-7781129770) |
| 2026-12-16 | #5043 A-C (lab, A1's rig) with path C forced (the agent's SCTP INIT dropped on its egress, so the browser's COOKIE ECHO established the agent's end), at 0, 2 and 5 % loss, a path-I control; and the agent cell's seeded-loss grids | **NOT RED:** path C painted 10/10, 10/10 and 9/9, first frame p50 1.3-1.4 s. Path C is a cost (FR-148 O10), not the stall | [#5043](https://github.com/roomler/roomler-ai/issues/5043#issuecomment-7784149745) |
| 2026-12-16 | #5043's field attempts of 2026-12-13, from the host's own log (a read-only production read): a Windows host on agent 0.4.246 whose only data-channel transport is VP9 4:4:4, an Android Chrome; and 7 days of relayed opens on agents 0.4.246 to 0.4.249 | Attempts 4 and 5 opened their data channels on the phone's TURN-over-UDP leg and never carried a frame; attempt 6 rode TURN over TCP and painted. Path C opened 27.7 % of relayed VP9 4:4:4 data-channel opens (57 of 206) | [#5043](https://github.com/roomler/roomler-ai/issues/5043#issuecomment-7784149745) |
| 2026-12-16 | #5043 A-U (lab, A1's rig): the UDP relay leg policed both ways, down to 128 kbit/s | **NOT RED:** every open painted on its first attempt, within 4 s. The suspect moved to the agent's SCTP packet size | [#5043](https://github.com/roomler/roomler-ai/issues/5043#issuecomment-7809506233) |
| 2026-12-17 | #5043 A-M (lab, A1's rig with a headless Chrome 159, no policer): the viewer guest drops UDP from the relay above an IP length of 1,260 B (a 1,280 B IPv6 path on the lab's IPv4 wire), with a 1,320 B control, a TCP arm and two RTP arms; bar and prediction written before the first open | **RED:** at 1,260 B 0 of 5 painted (15 attempts, each opening its channels in 0.25-0.45 s and carrying 0 B, `stall: transport`); at 1,320 B 5 of 5 within 1 s; over TCP 5 of 5; RTP 3 of 3; the controls 5 of 5. The rule's drops average 1,298 B, the agent's full DATA packet. The fix sizes it to 1,188 B behind `dc_packet` (D36, [remote-control.md §11.25](../remote-control.md#1125-a-data-channels-packet-fits-the-smallest-relayed-path-5043-fr-167-d36)) | [#5043](https://github.com/roomler/roomler-ai/issues/5043#issuecomment-7810730862) |
| 2026-12-17 | D36's canary (D22), A-M's shape on #5064's CI-built agent, both arms on that one build. A lab guest whose only data-channel transport is libvpx VP9 4:4:4, and a headless Chrome 159 on the production web build, relay-only over UDP. The viewer guest drops UDP from the relay above an IP length of 1,260 B. Cells: unshaped, capped (5 opens an arm), and capped with 1 % loss held 3 min. A diagnostic drive added count-only rules ahead of the drop, which class each over-size datagram as TURN ChannelData or a Data indication. Bar written before the first open: the default paints, legacy stalls as on master, and the drop counter reads zero on the default arm; a fail flips the default off (C) | **Bar 1 FAILED on its letter; bars 2 to 4 PASS; the hub ruled bar 1 met in substance, so `dc_packet` merges on, not off (C) as the bar's letter would have it.**<br>**Default arm:** unshaped 5/5 twice; capped 5/5 with **1** datagram dropped over 1,260 B; the diagnostic drive 15/15 with **13**; capped with loss, held 3 min with no stall and no recreate, with **15**. Every dropped datagram was 1,300 B. Every open painted on attempt 1 within 0.95 s. Every default open's `sctp_packet` read 1188, every legacy open's 0.<br>**Legacy arm:** capped 0/5 (retried, retried, closed each), as on master.<br>**Classified:** the diagnostic drive's 13 were all TURN **Data indications**, a 1,188 B packet framed 40 B larger than in ChannelData, and none was ChannelData. They rode 4 of 15 opens, 0.86 to 0.91 s after the click, in the first key-frame burst before a bound channel was in use, and those opens painted on attempt 1 in the clean opens' spread. The legacy control's rules counted ChannelData at 1,297 B and Data indications at 1,340 B.<br>**The ruling's reason:** the agent's own packets never passed 1,188 B, which is what D36 controls; legacy fails as #5043 does; 1,228 B fails these paths 0/5 where 1,188 B paints them; and `rc_media_legacy=dc_packet` is a pushable way back.<br>**Open:** the lossy session's 15 came mid-session, with no class rules, but the code leaves one reading. In ChannelData, 1,300 B would carry a 1,231 B SCTP packet, which no association builds, since every packet is whole 4-byte words, and the relay does not pad ChannelData (the legacy control's was 1,297 B). So they were Data indications of 1,188 B packets, and that phase can recur mid-session under loss, for a cause not yet known. AC4's field read counts paints and recreates on a held session. The Data-indication edge is #5067 | [#5064](https://github.com/roomler/roomler-ai/pull/5064), [#5043](https://github.com/roomler/roomler-ai/issues/5043), [#5067](https://github.com/roomler/roomler-ai/issues/5067) |
| 2026-12-21 | `dc_sink` and `fresh_park` against the old path, on agent 0.4.252: CORPLAP-1, `hevc_qsv` at 1920×1200, relayed over UDP, three sessions of about 210 s an arm, order rotated, a screen that hardly moved | **`dc_sink` passes D27:** age 37 / 46 / 71 ms against 37.5 / 50.5 / 92.5, 0 drops. **`fresh_park` RED** on equal numbers. No arm had a frame behind a slow send, so D37's case did not occur | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-7925679637) |
| 2026-12-21 | The same cell and arms with a window dragged through every session | **`dc_sink` misses D27, pooled**, at p90 (67 against 64.2 ms allowed), p99 (101 against 79.8) and fps (5.9 % below against 5 %), through one session on a slower path; the other two pass every clause. **`fresh_park` GREEN by the bar's numbers** (38 / 51 ms), with its case still absent: all 88,090 waits were under 1 ms | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-7928210781) |
| 2026-12-22 | The same three arms on the lab's hardware cell: `h264_vaapi`, 1920×1080, the viewer forced onto a lab TURN over UDP throttled to 1.7 Mbit/s, 180 s a session, three an arm. The off arm met D27's condition (claim 1 at 36.5 %, claim 2 at 41.8 %) | **`dc_sink` passes every clause of D27**, pooled and in each round: age 303 / 946 / 1,333 ms against 331 / 872 / 1,142, fps −1.3 %, 14.2 STALL episodes per 5 min against 17.4, 0 drops. **`fresh_park` RED:** p50 496 ms, 19.7 episodes. D38 was asked on it | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-7932562755) |
| 2026-12-22 | D38's canary (D22) on the flip's own build (`433e35e9d5`), the same cell, throttle and session length: no key against `rc_media_legacy=dc_sink`, two rounds planned. Two more rounds were added after the planned read missed. One run before it is void: installing the package had closed the test page, and the screen was still (11 kbit/s) | **Planned read: `dc_sink` misses D27 on the age's p99**, 1,401 ms against 1,398 allowed, and passes every other clause: age 296 / 941 ms against 401 / 913, fps −2.7 %, 17.8 STALL episodes per 5 min against 22.8, 0 drops. **The extra rounds, a second look:** alone they miss p99 too (1,378 against 1,282); all four pooled are inside it by 2 ms. One arm's own sessions differ by up to 56 % at p99 (§5.1, D38) | [#4958](https://github.com/roomler/roomler-ai/issues/4958) |
| 2026-12-22 | D38's longer read, on commit `96732973db`: the same cell, throttle and session length, no key against `rc_media_legacy=dc_sink`, 16 sessions an arm in randomised pairs. Its size, void rule, verdict and one secondary test were written down before the first session; the 14 sessions before it are not pooled in | **Undecided on p99:** `dc_sink` is inside every limit of D27 at the point read (age 297 / 920 / 1,374 ms against 330 / 905 / 1,390, fps −1.9 %, 17.8 STALL episodes per 5 min against 19.1, 0 drops), and the p99 ratio's 95 % interval, 0.79-1.22, spans the limit of 1.20. **Delivery stops: no difference shown** (3.69 a session against 2.75, one-sided exact p = 0.0715). The flip is held; the stamp lead was unproven then, and is tested in the next row (§5.1, D38) | [#4958](https://github.com/roomler/roomler-ai/issues/4958) |
| 2026-12-23 | D38's stamp lead, on the sink alone: `dc_sink` against `dc_sink` with the old path's timestamp and `send_wait` given back (a lab branch on `6628f4e090`, not merged). The same cell, throttle and session length, 32 randomised pairs of 180 s, size and rules written down first | **NO: no more cuts shown, and the rise is under the gap seen.** Age, link and transit-stall cuts together 31.3 a session against 30.3: +1.03, 95 % interval −0.30 to 2.37, one-sided p = 0.068. The gate held (rejected windows 64.6 against 42.3), 0 sessions void. Looked at afterwards, untested: fewer stops with the inputs back (3.2 against 4.1). Other guests loaded the host in the last 12 pairs, on both arms | [#4958](https://github.com/roomler/roomler-ai/issues/4958) |
| 2026-12-23 | **The operator split this FR**, so that it can close when its near work is read | R8, R10, R11, R11b and R15 moved to [FR-170](FR-170-rc-media-pipeline-one-loop.md), with AC8, AC9, AC14, AC15, AC16 and AC20. AC12 stays, and moves only if it is still red at this FR's close. AC3, AC5, AC10, AC11, AC17, AC18 and AC25 are cut in two: the part that a moved phase brings is an open box there, AC10 to AC16 ("yes, move those parts to FR-170 as open checkboxes"), and §4 maps the halves. No code, bar or decision changed | [#5157](https://github.com/roomler/roomler-ai/issues/5157) |
| 2026-12-26 | #5043's field pair with `dc_packet`, on production's page: Chrome 149 on Android 17 in an emulator, not a phone, and a lab Windows 11 host on agent 0.4.260 whose only data-channel transport is VP9 4:4:4, relayed over UDP | **GREEN:** the pick `dc:vp9:yuv420` painted in 12 of 12 connects on the first attempt, 5 of them with every datagram above 1,260 B dropped, the limit that gave 0 of 5 on 0.4.249. A control at 1,000 B failed as the field did. No real phone and no mobile network was read | [#5043](https://github.com/roomler/roomler-ai/issues/5043#issuecomment-8085389048) |
| 2026-12-30 | **D38 is decided by the operator,** and the scope is kept whole | `dc_sink` goes on by default once NVENC, VideoToolbox and QSV with motion read no worse than the old path; AMF goes along unread; `fresh_park` stays off (§5.1). R5 and R12 stay in this FR. No default has changed yet | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8237785150) |
| 2026-12-31 | This spec was read against the code, the tags and the issues, and corrected | What it said of 0.4.248, the merged fixes, the closed issues, D38 and gate 1 now reads as it stands. No criterion's demand, no bar and no box changed | [#4958](https://github.com/roomler/roomler-ai/issues/4958) |
| 2026-12-31 | D38's QSV read, part 1 of 2: `dc_sink` against the old path on a second Intel laptop, `av1_qsv`, on agent 0.4.271, the viewer forced onto a relay over UDP, a full-screen 60 Hz noise page as the motion, eight randomised pairs of about 187 s a session. Order, void rules and verdict written down before the first session | **No worse at the measured values, and undecided on p99:** age 53 / 85 / 207 ms against 53 / 89 / 187.6, 54.3 fps against 54.8, 4.82 STALL episodes per 5 min on both, the longest 2.20 s against 6.08, 0 drops. The p99 ratio is 1.10 (95 % interval 0.73-1.64, limit 1.20). **D27's condition was not met:** the old arm read 28.6 % and 4.4 %, and needs 10 % on both. One `dc_sink` session is void, its relay leg on TLS, and counting it would turn the read to a miss. The flip still waits for part 2, and for a comparison over a relay on TLS (§5.1, D38). **Part 2 moved the same day, before its first session** ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8247791938)): `hevc_qsv` with motion runs on a 2880×1800 laptop with a current Intel chip, and CORPLAP-1's read becomes a confirmation after 2027-01-07 | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8244067615) |
| 2026-12-31 | **The operator answered D35, AC13, AC19, AC2's bar, where NVENC's GPU form goes on by default, and AC1's PC** | **D35a: yes**, the viewer's cap paces the capture (#5551, `viewer_pace`, off, not built yet). **D35b: not now**, a 120 session keeps its resolution. **AC13 is ticked:** its text is met, and a hardware session over a relay stays at 30 fps. **AC19 is ticked:** FR-148's AC35 owes the idle spend by 2027-01-31. **AC2:** "typically under 500 ms" is enough, with the worst case beside it; its box stays open for Safari and for a read on a build with #4644. **AC6:** NVENC's GPU form moves here from FR-132's P4 (#3141), after `cross_adapter`'s flip (§3.2). **AC1:** any PC of our own with Intel graphics may run its week; the device is not chosen yet | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8247555898) |
| 2026-12-31 | **D35a built: `viewer_pace`** (#5551, #5553, draft) | The viewer's cap paces the capture on both data-channel loops and on the encode stage, with a capture stage and without one: 50 of 60 and 96 of 120 where 30 and 60 were sent, in the tests. Off by default. Red first: run 52925692353, twelve cells; green: run 52936066099. Then the rest took a stutter for a limit and held such a viewer at half of today's frames: red run 52941432501, four cells; green: run 52943813173. Owed: the pair in the field | [#5551](https://github.com/roomler/roomler-ai/issues/5551) |
| 2026-12-31 | D38's QSV read, part 2, on a newer Intel laptop: **not read** | 0 sessions counted. That laptop is out for a reason that is not the sink's, so part 2 is back on the corporate laptop, not before 2027-01-07 | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8249283450) |
| 2026-12-31 | **R13's second PR merged** (#4943, 380439687e), after gate 1's last class, Chrome on Linux | Chrome 158, agent 0.4.271, a GitHub runner, direct, the browser-class spec as on master: 2 of 2 sessions on the live page and 2 of 2 on #4943's own build painted, `one`, `dc`, `dc:vp9:yuv444`, one attempt each. Live from the web roll that carries it | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8258688832) |
| 2026-12-31 | Three small fixes, each against the build without it, two passes that agree, on GitHub runners | #5540: a canary entry is no longer held after a normal stop whose start could not save its mark, and still is after a kill. #5541: the VP9 4:4:4 heartbeat carries `viewer_freezes`. #5543: no false "input does not reach" warning for a second viewer after a reopened capture, on the VP9 pump; the FFmpeg pump's half rests on unit tests. All three are drafts | [#5540](https://github.com/roomler/roomler-ai/pull/5540#issuecomment-8255851527), [#5541](https://github.com/roomler/roomler-ai/pull/5541#issuecomment-8255851998), [#5543](https://github.com/roomler/roomler-ai/pull/5543#issuecomment-8255852501) |
| 2026-12-31 | **`dc_sink` against the old path over a relay leg on TLS: worse on one clause, the frame rate** (`h264_vaapi`, agent 0.4.271, a Linux lab guest, 16 randomised pairs of 180 s, D27's clauses, condition met at 48.0 % and 48.2 %) | fps 16.29 against 17.98, 9.4 % below where 5 % is allowed, lower in 16 of 16 pairs. Inside: age p50 1,091 against 2,153 ms, p90 2,267 against 2,712, p99 2,940 against 3,183, STALL episodes per 5 min 8.66 against 24.62, the longest 37.8 against 109.6 s, drops 0 and 0. The rate control cuts 29.8 against 1.3 times a session. The leg was slowed to 87 ms and 1.7 Mbit/s, for a picture that takes 2.5 | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8261817363) |
| 2026-12-31 | **The operator accepts the frame-rate miss over the narrow TLS leg** | #5101 is not stopped by that read. It still waits for D38's own: NVENC, VideoToolbox, and QSV with motion, part 2, not before 2027-01-07. The verdict stays as it was read, and D27's limits do not change. A `dc_sink` read on AMF on the dev box is agreed too; the flip does not wait for it | [#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8262093534) |

- **The two field REDs show D27's episode on a host outside the lab.** neo16's self-sessions are not the only place a pass waits hundreds of ms at the mutex: a held session to a corporate laptop does it too.
- **They are single STALL lines, not an arm's totals.** So they set no figure for D27's two claims, and D27's bar stands as written. They are recorded here, with their build and switch state, before any GREEN read exists. D27's pair was read on 2026-12-22, on agent 0.4.252 and a Linux lab host (the row above).
- **The lab Mac's pair of 2026-12-16 did not reach a verdict** (the row above). The next pair passes two gates in its smoke round before any round counts: the viewer's bar (`docs/rc-field-rig.md` §2.4), and an off-arm smoke whose `send_wait` shows the pump outrunning the drain.

## 9. Results: the measured gain

AC26 closes on this section, in AC25's form. A pair is read by FR-135 §14's "How a pair is read", unchanged. That section sets the conditions, the statistic, the change, attribution, and the delete gate.

- The rows below are this FR's own phases. R8, R10, R11, R11b and R15 are FR-170's since 2026-12-23, and their rows are in its §9.
- FR-135's owed pairs go into FR-135 §14, and so does the headline's after, at this FR's close.
- The flips and deletes in §3.2 have no row here. Their pairs are FR-135 §14's R4a, R4b and R17 rows, and a delete waits for its row there.

| Phase | Expected gain (FR-135 §7.4) | Pair, by its switch (FR-135 §14's row) | Before | After | Change |
|---|---|---|---|---|---|
| **R5** | About 1.5 ms mean net wake; no reopen at a lock edge; 15,500 → 2,000 calls per 30 s [reasoned] | `zero_copy_shared`: calls per 30 s, encode p90, a reopen across a lock edge | owed | owed | — |
| **R7** | Numbers the controller can trust; lag unchanged | `dc_sink`, by D27: the share of the sender-side wait outside `send_wait` (RED 26-47 %) and a window's time at the mutex (RED p90 about 32 %), with D27's four reads of what the user sees; a week's freezes, IDRs and L4 | D27's pair, on the lab's throttled relay (`h264_vaapi`, 0.4.252, 2026-12-22, §8): 36.5 % outside `send_wait`, and 41.8 % of a window at the mutex. The week: owed | 0 % and 0 %. The week: owed, with the switch on a class | −36.5 and −41.8 points (−100 %). What the user sees did not regress: age −9 % / +8 % / +17 % at p50 / p90 / p99, fps −1.3 % |
| **R14** | Fewer and shorter relay freezes [unmeasured] | `sctp_rto`: freezes per 5 min relayed, on S5's rig | dropped: S5 did not read red (§8, 2026-12-15) | none: not built | — |
| **R12** | §3.5's delivered rate at 120 and 144 | `high_refresh`: the delivered rate at p50 and p5 of moving windows, L4 at 120 and 144, on neo16 and the MacBook | The MacBook at 120: 86.6 % at p50 and 30.6 % at p5 of 120, RED (0.4.249, 2026-12-16, §8). neo16 at 120 and 144, and L4 on both: owed | owed; the viewer's half is the draft [#5527](https://github.com/roomler/roomler-ai/pull/5527), not merged | — |
| **R13** PR 2 | −1,559 lines, with PR 1 | no pair: a deletion. R13's pair is FR-135 §14's, the truth table: 19 of 70 cells before and 0 of 70 after, both read (§3.3) | — | — | — |
| **R16** | The docs criterion | no pair: docs only | — | — | — |

## 10. The record of the field route, 2026-12-31

What was read, where, and what nobody has read, gathered from the field logs and the issues. It ticks no box. Corporate laptops 1, 2 and 3 are the ones the specs call CORPLAP-1, CORPLAP-2 and CORPLAP-3.

### 10.1 AC17, the field route

**AC17, the field route: the record on 2026-12-31.** "Stand-in" is an emulator or a headless browser. "By production's records" means no session of ours made the read. A read on an old agent is a read, with its version said.

**The cells of FR-135 §12.** Of 25: 19 read, 3 read in part, 1 unread, 2 out of a worker's reach.

| Axis | Cell | State | The read, or who owes it and why |
|---|---|---|---|
| Host | Unmanaged laptop | read | The dev box, 2026-11-08, agent 0.4.205, a session to the same host: 21.3 ms p50 at 120 fps, 1080p ([#3293](https://github.com/roomler/roomler-ai/issues/3293#issuecomment-6715126440)). The MacBook, 2026-12-16, 0.4.249, direct: 86.6 % of 120 fps at p50, a miss (FR-167 §8) |
| Host | GPO-locked corporate desktop | read, on laptops | 2026-11-09, 0.4.206, direct: `hevc_qsv` in motion 54.8 / 139.6 ms (FR-135 §13). Corporate laptop 1, 2026-12-19, 0.4.250, TURN over UDP: one session of 177 s, 19 fps near its end, 11 stall lines ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-7874955069)). S13 is not read: R5's row below |
| Host | Intel office desktop | read, by production's records | 2026-11-07 to 2026-11-14, 0.4.205 to 0.4.220, direct: 27 sessions on `hevc_qsv`, encode p90 7.76 ms ([#3293](https://github.com/roomler/roomler-ai/issues/3293#issuecomment-6878507607)). **Its L4 and its canary are owed** by a person with the owner's agreement (D8, D16) |
| Host | Bare server | read | 2026-09-08, 0.4.94, relayed: a headless Linux server with no virtual desktop tells the viewer `no_display`; with one it streams `hevc_vaapi` at 1600×900 (FR-80, field log) |
| Host | VM | read | A Windows guest, 2026-12-21 to 2026-12-22, 0.4.252, direct, sessions to itself: 26 of 26, 21.25 moving hours ([#4989](https://github.com/roomler/roomler-ai/issues/4989#issuecomment-7964768030)). An Ubuntu guest, 2026-12-31, 0.4.271, a headless viewer (stand-in): 57 of 57 samples with a picture (FR-132 §8) |
| Network | Home NAT | read, on the home LAN | 2026-10-30, 0.4.187, direct, the dev box to corporate laptop 3: 40.0 / 90.1 ms (FR-98 §9, cell 3) |
| Network | CGNAT | **out of a worker's reach** | The operator has it, from a phone on mobile data. No record found names the kind of network, the iPhone sessions of 2026-12-31 included |
| Network | Symmetric-NAT corporate LAN | read in part, by production's records | 2026-12-25 to 2026-12-30, 0.4.259 to 0.4.267: 68 connects to the corporate laptops, none needed a second attempt, 44 relayed; 44 of the 68 were our own series ([#5012](https://github.com/roomler/roomler-ai/issues/5012#issuecomment-8214318689)). No record says which had a symmetric NAT. **L4 is owed** by a person |
| Network | Consumer VPN | **unread** | No session on one was found. A worker can read it on a guest that carries one; nobody has set one up |
| Network | Enterprise full-tunnel VPN | read | Corporate laptop 2 behind its VPN, 2026-11-23, 0.4.234, TURN over TLS: 20 of 20 sessions, 5 of 509 windows stalled (FR-148 AC22, [#3953](https://github.com/roomler/roomler-ai/issues/3953#issuecomment-7117079873)). It ran with `rc_carrier_rank=route`, which is off by default. L4 is not read there |
| Network | Forced relay, TURN and DERP | read | TURN: 2026-10-30, 0.4.187, 131.3 / 206.0 ms at RTT 80 ms (FR-98 §9, cell 4). DERP: 2026-11-20, 0.4.229, 10 sessions, 29 of 187 windows stalled (FR-148 §15) |
| Platform | Windows | read | The rows above, up to 0.4.271 on 2026-12-31 |
| Platform | Linux X11 | read | 2026-10-27, 0.4.179, X11 capture in WSL, relayed: streamed at its usual rate (FR-119 §8) |
| Platform | Linux Wayland | read, for the picture | A GNOME guest: the live picture of its Wayland login screen, 2026-10-31, 0.4.190 (`docs/remote-apps.md`). Ubuntu 24.04 with GNOME, 2026-12-27, 0.4.262: sessions that lock and come back (FR-164, field log). **KDE's L4: nobody can yet,** since `probe-target` cannot place its window there (N17) |
| Platform | macOS | read | The MacBook, 2026-11-08, 0.4.206, direct: 46 of 46 windows at 120 fps; 2026-12-16, 0.4.249: a miss, above. **Its L4 is owed:** the operator or an OK, with `probe-target` (on macOS from 0.4.249) |
| Platform | Headless, containers, WSL, k8s nodes | read in part | Headless says so: the bare-server row. WSL streams: the X11 row. **Not found:** a container or a cluster node with no session, and the CPU that proves it does not spin. A worker can, on a guest |
| Session | Attended desktop | read | The dev box in the signed-in user's session, 2026-10-29, 0.4.183 and 0.4.184, direct: 57.1 to 57.9 fps on GPU frames (FR-118 §9.7) |
| Session | Locked screen | read | A Windows 11 guest, 2026-12-26, 0.4.260: a session started on the locked screen (FR-164, field log). The dev box, 2026-12-04, 0.4.244: 3 min 22 s on a locked console (FR-135 §13) |
| Session | SYSTEM or root service | read | The dev box under SYSTEM, 2026-12-04, 0.4.244, relayed, 3 min 16 s (FR-135 §13) |
| Session | Nobody logged in | read in part | Linux: the live picture of a GNOME login screen, 2026-10-31, 0.4.190 (`docs/remote-apps.md`). **Windows: the picture at the sign-in screen is not found as read.** A worker can, on a guest with the SYSTEM install |
| Viewer | Chrome and Edge on Windows, Chrome on Linux | read | Edge 158, headless (stand-in), 2026-12-15, 0.4.248 ([#4989](https://github.com/roomler/roomler-ai/issues/4989#issuecomment-7723450462)). Chrome 159, 2026-12-30: 43 of 43 on rank `one`, painted by `dc` ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8253791530)). Chrome 158 on Linux, headless (stand-in), 2026-12-31, 0.4.271, direct: 2 of 2 on rank `one`, painted by `dc` ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8258688832)) |
| Viewer | Firefox, with and without OpenH264 | read, by a stand-in | 2026-12-15, 0.4.248, headless: Firefox 160 first painted after 3,484 ms, and Playwright's Firefox 153, without H.264, after 3,727 ms, both by `dc` (the same #4989 comment). **Not found:** the comparison that says whether Firefox should leave RTP. A worker can |
| Viewer | Chrome and Safari on macOS | read | 2026-12-31, relayed, driven by a person: 3 of 3 each, `one` and `dc` (the same #4958 comment, which does not give the agent's version) |
| Viewer | Chrome on Android, Safari on iOS | read | iOS: 2026-12-31, an iPhone, relayed, driven by a person: 5 of 5 (the same comment). Android, by production's records: 2026-12-09 to 2026-12-16, 19 painted ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-7769729640)); an emulator (stand-in), 2026-12-26, 0.4.260: 15 of 15 on VP9 ([#5043](https://github.com/roomler/roomler-ai/issues/5043#issuecomment-8085389048)) |
| Measure | Display delay, D | **out of a worker's reach** | The operator has the 240 fps camera (N14, D9). It has never been measured |

**The reach table of FR-135 §7.5, without R8, R10, R11 and R11b** (FR-170's AC14). Of 7 rows: 1 read, 4 in part, 2 unread.

| Phase | State | The read, or who owes it and why |
|---|---|---|
| R4a, `capture_wait` | read in part | A Windows guest, 2026-11-28, 0.4.240, direct, a headless viewer (stand-in), DXGI, VP9 4:4:4 in software: L4 p50 80.9 ms off and 80.2 ms on, no move beyond the spread ([#3275](https://github.com/roomler/roomler-ai/issues/3275#issuecomment-7247645891)). **Unread:** the FFmpeg pump on CPU frames, which is the bar's own cell, and the GDI, WGC, X11, DRM, portal and mutter arms. A person for the Intel laptops (FR-98 cells 3 and 4), a worker for the dev box and guests |
| R4b, `capture_stage` | read in part: RED only | The dev box, 2026-12-02, 0.4.242, direct, 120 asked: 58.3 fps. The 2880×1800 laptop, 0.4.242, 60 asked: 37.4 fps, direct (FR-135 §13). **GREEN unread.** The dev box: a worker. This FR reads nothing on that laptop since 2026-12-31 (#5554). The Mac: the operator or an OK |
| R5, `zero_copy_shared` | **unread** | S13's bench cannot run on the Intel laptop: Smart App Control blocks unsigned programs, read on 2026-12-15, 0.4.247 ([#4987](https://github.com/roomler/roomler-ai/issues/4987#issuecomment-7720250164)). So it is read in the signed agent, on an own Intel PC. A person at a lock edge owes it. A panel driven by NVIDIA: no host we hold has one |
| R17, `cross_adapter` and `copy_readback` | **unread in a session** | The dev box under SYSTEM. The proof passed on 2026-12-04, 0.4.244. On 2026-12-09, 0.4.246, it read `could_not_try` three times and the relay refused 120 (FR-135 §13). The fix (#4923) is in 0.4.248. A worker owes it on the dev box; `copy_readback` on another vendor's panel, a person |
| R7, `dc_sink` | read in part | TURN over UDP: `h264_vaapi`, 2026-12-22, 0.4.252, passes; `hevc_qsv` on corporate laptop 1, 2026-12-21, 0.4.252, passes still and misses in motion; `av1_qsv`, 2026-12-31, 0.4.271, no worse, undecided at p99 (FR-167 §5.1). TURN over TLS, too narrow for the picture: `h264_vaapi`, 2026-12-31, 0.4.271, worse on the frame rate alone (§8). **Unread:** direct, DERP, overlay direct, two viewers, NVENC and VideoToolbox. A worker for all but VideoToolbox (the operator or an OK) and `hevc_qsv` (corporate laptop 1, after 2027-01-07) |
| R12, `high_refresh` | read in part: one RED | The MacBook, 2026-12-16, 0.4.249: RED, above. **Unread:** the dev box's RED on WGC, a worker; GREEN on both, after R12's PRs |
| R14, `sctp_rto` | read, and dropped | A Linux guest, 2026-12-15, 0.4.248, a relay over UDP and one over TLS, with loss: not red on either, so nothing was built (FR-167 §8) |

**Still missing for the box**
1. One cell has no read and no date: a consumer VPN. A worker can do it.
2. Two gaps a worker can close on guests: the Windows sign-in screen, and a container or cluster node with no session.
3. Two cells only the operator has: CGNAT and the display delay. Named, so the box's text is met for them.
4. In the reach table, R5 and R17 have no session read. R4b and R12 have no GREEN. R7 lacks six paths and encoders.
5. The L4 owed by a person: the office desktop, the symmetric NAT, the MacBook.

### 10.2 AC6, zero-copy per backend

**AC6, zero-copy per OS and backend: the record on 2026-12-31.** The form in use by default is the CPU form on every row. The list of cells that take GPU frames by default is empty (`DEFAULT_CELLS`, `agents/roomlerd/src/capture/mod.rs:174`), and a host with no setting reports `input_reason=default_off` (FR-132 §8, 2026-12-30). "GPU" below means a host where `zero_copy` was set by hand.

| OS | Backend | By default | The GPU form's proof on record | Why it stays on the CPU form or on one device |
|---|---|---|---|---|
| Windows | QSV, `av1_qsv` | CPU | In sessions: corporate laptop 3, 2026-10-28, 0.4.181: capture and encode 14.70 to 12.30 ms (FR-118 §9.3). The 2880×1800 laptop, 2026-10-30, 0.4.187: 0 of 564 windows at 50 fps or more, then 594 of 596 (§9.10). Corporate laptop 3 over eight weeks: 130 sessions, 25.9 video hours, no decode error (FR-132 §8) | Ruled clean on 2026-12-31 (FR-132 decision 10). The flip waits for #5515, #5539 and #5518. **One device: owed to R5's read** |
| Windows | QSV, `hevc_qsv` | CPU | One short session on GPU frames on the 2880×1800 laptop, 2026-12-31, 0.4.271, and the probe on corporate laptop 1 (FR-132 §8) | Corporate laptop 1's canary week runs until 2027-01-06T23:16Z. The flip also waits for R5, or a read that the floor costs nothing (D2). **One device: owed to R5's read** |
| Windows | QSV, `h264_qsv` | CPU | Sessions on GPU frames: corporate laptop 3, 2026-10-31, 0.4.191, and the 2880×1800 laptop, 2026-12-31, 0.4.271 (FR-132 §8) | The same week and the same wait. At 1800 rows it paints the last row green until #5539. **One device: owed to R5's read** |
| Windows | QSV, `vp9_qsv`, and any 4:4:4 form | CPU | none | Not in the list of GPU cells: `gpu_cell` admits six names, 4:2:0 only (`gpu_input.rs:111-117`). It reports `no_gpu_cell`, "until it is measured" |
| Windows | NVENC, the user's session (WGC) | CPU | `av1_nvenc` in a session: the dev box, 2026-10-29, 0.4.183 and 0.4.184: readback and encode 18.26 to 5.14 ms (FR-118 §9.7). `hevc_nvenc` and `h264_nvenc`: the probe only, 0.4.183 (§9.6) | Goes on in this FR after `cross_adapter`'s flip and a clean week each (§3.2). One device by design: WGC has no wait to share (FR-135 §6.3) |
| Windows | NVENC under SYSTEM, the panel on AMD | CPU | None in a session. Outside one, `gpu-cross` proved all three encoders on the dev box, 2026-12-04, 0.4.244 (FR-135 §13) | NVENC cannot take a frame from the Radeon: `adapter_mismatch` in all 10 heartbeats, 2026-10-29, 0.4.186 (FR-118 §9.8). `cross_adapter` is off by default and unread in a session (AC21, AC23) |
| Windows | NVENC, the panel on NVIDIA | CPU | none | The code allows it. No host we hold has such a panel |
| Windows | Intel and NVIDIA in one laptop | CPU | none | FR-135 §6.3 gives it the panel adapter's encoder, by R10, which is FR-170's |
| Windows | AMF | CPU | none | Not a GPU cell in the code (`no_gpu_cell`). FR-118 lists it as "not yet" (§5.6). The dev box opens `hevc_amf` and `h264_amf` on its second graphics chip, behind NVENC (`docs/encoders.md`) |
| Windows | D3D12VA, Vulkan, Media Foundation | CPU | none | Not GPU cells in the code (`no_gpu_cell`) |
| Windows, Linux, macOS | libvpx, OpenH264 | CPU | does not apply | The encoder works in memory |
| Linux | VAAPI | CPU | none. A guest on 0.4.271 reported `cpu`, `no_gpu_cell` on `vp9_libvpx`, 2026-12-31 (FR-132 §8) | Deferred by FR-118's decision 6: conversion and upload are 1.2 of 4.1 ms, on one virtual desktop (§9.5) |
| Linux | NVENC, QSV, Vulkan | CPU | none | The GPU form is built for Windows' D3D11 frames. The Linux form is the deferred one above |
| macOS | VideoToolbox, `hevc_videotoolbox` | CPU | In a session: the MacBook, 2026-10-29, 0.4.187: the encode stage 4.18 to 0.12 ms, the worker's CPU per frame 14.58 to 2.55 ms (FR-118 §9.9) | The MacBook's canary week runs until 2027-01-07T01:02Z, then the flip, FR-132's P5. The question of two D3D11 devices does not exist there |
| macOS | VideoToolbox, `h264_videotoolbox` | CPU | The probe only, 2026-10-29, 0.4.187 (§9.9) | The same week |
| Windows, any | Rotated panel, FP16, GDI, a denied cell | CPU | does not apply | By design, with the reason in the plan (FR-135 §6.3) |

**Still missing for the box**
1. **Intel's two-device form is unread.** R5's read is owed on an own Intel PC. S13's control ran on the dev box only (2026-12-02: 0.27 to 0.30 ms more a frame).
2. NVENC's three cells: `cross_adapter` read in a session, its flip, then a clean week each.
3. No cell is on by default yet, so "used where proven" holds on no host without a setting. QSV and VideoToolbox are FR-132's flips.
4. AMF: production's records of 2026-11-07 to 2026-11-14 hold 10 `hevc_amf` sessions ([#3293](https://github.com/roomler/roomler-ai/issues/3293#issuecomment-6878507607)). Whose they were was not looked up. The dev box opens AMF today, behind NVENC.
5. Not found: a read of the reason on a rotated or FP16 panel.

### 10.3 AC11, the SLOs

**AC11, the SLOs: the record on 2026-12-31.** No move is signed here. A miss is written as a miss. L4 is input to paint, p50 / p95.

**FR-135 §3.4, input to paint.** 36 cells: 9 refused by design, 27 live. Of the 27, 5 have an L4 figure on a real host: 2 inside, 3 miss. 22 have none, 4 of them on tiers §3.4 does not commit to.

| Tier, size, path | SLO, ms | Newest on record | State |
|---|---|---|---|
| 60, 1080p, LAN | 37 / 50 | **61.8 to 62.4 / 114 to 125**, `av1_qsv` on GPU frames, corporate laptop 3, 2026-11-29, 0.4.240, three runs ([#3275](https://github.com/roomler/roomler-ai/issues/3275#issuecomment-7253683024)). Before: 40.0 / 90.1 on 2026-10-30, 0.4.187. `hevc_qsv` 45.6 / 103.5 still and 54.8 / 139.6 in motion, 2026-11-08 and 2026-11-09, 0.4.206 | **miss**, and the newest is worse than the baseline. All raw; the comment gives no figure outside Wi-Fi bursts |
| 30, 1080p, relay | RTT+45 / RTT+90 | **113.7 to 115.3 / 149 to 187**, `hevc_qsv`, corporate laptop 1, 2026-11-29, 0.4.240, at about 65 ms (the same comment). So the SLO is about 110 / 155. Before: 131 / 206 at 80 ms, SLO 125 / 170 | **miss**: 4 to 5 ms at p50; p95 on both sides of the limit |
| 144, 1080p, LAN | 23 / 32 | 21.5 / 38.1, the dev box to itself, 2026-11-08, 0.4.205 | **miss** at p95 |
| 120, 1080p, LAN | 25 / 35 | 21.3 / 29.6, the same day and host | inside, with no network in the path |
| 60, 1440p and 1600p, LAN | 37 / 50 | 33.9 / 47.4, the same day and host | inside, with no network in the path |
| 120, 1440p and 1600p, LAN | 25 / 35 | No L4 at the tier. The dev box cannot run it on CPU frames: 58.3 fps, 2026-12-02, 0.4.242 (FR-135 §13). The MacBook: 86.6 % of 120 at p50, 2026-12-16, 0.4.249 | unread; owner AC12 (R12, R17) |
| 144, 1440p and 1600p, LAN | 23 / 32 | No L4. A trial on the dev box held 141.4 fps, 2026-10-26, 0.4.177 (FR-119 §8) | unread; owner AC12 |
| 30, 1080p, LAN | 55 / 80 | Only a stand-in: 80.9 / 150.0, a guest without a GPU, 1280×800, software encode and a headless viewer, 2026-11-28, 0.4.240 ([#3275](https://github.com/roomler/roomler-ai/issues/3275#issuecomment-7247645891)) | unread on hardware; no owner named |
| 30, 1440p and 1600p: LAN, WAN direct, relay | by path | not found | unread; no owner named |
| 30 and 60, 4K: LAN, WAN direct; 30, 4K, relay | by path | not found | unread; no owner named, no 4K panel named |
| WAN direct at 1080p (30, 60, 120, 144) and at 1440p and 1600p (60, 120, 144) | +RTT / +1.5×RTT | not found | unread; no owner named. A worker can, with a delayed link |
| 120 and 144, 4K: LAN, WAN direct | not committed | not found | no SLO |
| 60 on a relay (1080p, 1440p and 1600p, 4K) | none, D12 | D12 is answered at A; its build is parked (AC13). But see line 3 below | refused |
| 120 and 144 on a relay | refused | nothing to read | refused |

**FR-135 §3.5, everything else.** 15 rows: 1 met, 4 met in part, 6 miss, 4 with no number.

| Metric | SLO | Newest on record | State and owner |
|---|---|---|---|
| Delivered rate | ≥ 95 % of the grant at p50, ≥ 90 % at p5 | The MacBook at 120: 86.6 % and 30.6 %, 2026-12-16, 0.4.249 (FR-167 §8). The dev box, 120 asked: 58.3 fps, 2026-12-02, 0.4.242. The 2880×1800 laptop, 60 asked: 37.4 fps, 0.4.242 | **miss**. AC12 for 120; R4b's GREEN (AC5) for the CPU form |
| Idle spend | ≤ 0.2 Mbit/s | `hevc_qsv` with `qsv_rate_mode=qvbr`: 0.07 to 0.19, 2026-11-20, 0.4.229 (FR-148 §15). With the default setting nothing newer was found | **miss** by default. FR-148 AC35, by 2027-01-31 |
| Backpressure drops | 0 | 0 with `dc_sink` on: 2026-12-22, 0.4.252, and 2026-12-31, 0.4.271 (FR-167 §5.1) | met in part: the figure means something only with `dc_sink`, which is off by default. AC7 (R7); the VP9 and RTP loops are FR-170's |
| Superseded frames | reported | not found; it needs `capture_stage`, off by default | no number. R4b (AC5) |
| Freezes | ≤ 1 per 10 min direct, ≤ 1 per 5 min relay | Relay: median 1, p90 4, most 10 in 26 sessions of 1.7 to 5 min, 0.4.251 to 0.4.259; 2 and 2 in two controlled 3-minute sessions, 0.4.260, 2026-12-25 ([#3953](https://github.com/roomler/roomler-ai/issues/3953#issuecomment-8079789506)). Direct: 1.97 per 10 min, one host, 2026-11-15, 0.4.221 | **miss** on both. R7's flip and its week; the path is FR-148's |
| Jitter | ≥ 90 % of 60 s windows | 65 of 104 windows, 2026-10-24, 0.4.162 (FR-119 §8.1); nothing newer | **miss**. AC12 (R12) |
| Recovery after a key-frame ask | ≤ 150 ms LAN | not found | no number; no owner named |
| Recovery after a decode error | ≤ 500 ms | Median 188 ms (Chromium), 62 to 116 ms (Firefox), 149.5 ms (HEVC); 28 of 34 Chromium rounds inside, the slowest 2.1 s ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8247555898)) | met in part. The operator accepted "typically under 500 ms" on 2026-12-31. Safari, and a build with #4644: AC2 |
| Time to first frame | 800 / 2,000 ms | p50 1.45 s, n 232 (FR-22, status line) | **miss** of this SLO. FR-22 closed on 2026-12-07 on its own reworded bar, so the row has no open owner |
| Session ended, host healthy | 0 on a server roll | 0 at both rolls read, 2026-11-13 (FR-138 AC7) | met |
| Reconnects after a drop | ≤ 0.2 a session-hour | 0.71, the week read on 2026-11-02; nothing newer | **miss**, and old. A production read; no owner named |
| Pump death | every exit has a reason | not found as a rate | no number. AC3 here; the VP9 and RTP loops are FR-170's |
| Colour | ≤ 2 | 1 on NVENC, QSV, VideoToolbox, libvpx and OpenH264, 2026-10-30, 0.4.188 (FR-130 §8) | met in part. VAAPI unread: a worker can, on the lab's Linux host. AMF: unread here; the dev box opens it, behind NVENC. Media Foundation (20) retires with FR-170's R10 |
| Text, settled | 4:4:4 ≥ 95 %, 4:2:0 ≥ 70 % | libvpx 4:4:4 96.8 %; `av1_qsv` 4:2:0 73 %, 2026-09-07, 0.4.83 (FR-74) | met in part. Hardware 4:4:4: not found, no owner named |
| Text, in motion | not set | no instrument (N15 is not built) | no number |

**Still missing for the box**
1. Nine misses with no signed move: 3 in §3.4, 6 in §3.5.
2. 18 committed cells of §3.4 have no L4. Two belong to AC12; the other 16 name nobody. Not one WAN direct cell has a read on record.
3. **A relayed hardware session does not stay at 30 fps.** `av1_qsv` over TURN ran at a target of 30 fps and delivered 52.6 to 55.9, 2026-12-31, 0.4.271, 15 sessions at 1920×1200 ([#4958](https://github.com/roomler/roomler-ai/issues/4958#issuecomment-8244067615)). The SYSTEM capture is not paced by the grant ([#3293](https://github.com/roomler/roomler-ai/issues/3293#issuecomment-6715126440)).
4. The direct cell's newest L4 (62 / 114 to 125) is unexplained, and later than the 40.0 ms on which FR-98's goal was declared met.
5. Three rows lost their owner when FR-22 closed or never had one: first frame, reconnects, recovery after a key-frame ask.
