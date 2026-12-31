# FR-170: The RC media pipeline's second half — one encode loop, one cell table, and the old paths and their switches gone

**Issue:** [#5157](https://github.com/roomler/roomler-ai/issues/5157) · **Status:** opened 2026-12-23, split out of FR-167 by the operator's decision of that day. R8 and half of R10 are built and off by default; R11, R11b and R15 are not built · **Split out of:** [FR-167](FR-167-rc-media-pipeline-finished.md) ([#4958](https://github.com/roomler/roomler-ai/issues/4958)), which closes on its near work · **Design:** [FR-135](FR-135-one-rc-media-pipeline.md) §6 and §7, read at FR-135's closing pin, with the decisions in FR-167 §5 · **Anchors:** master `06c49d20b1`, a doc-level pin for this spec's own `file:line` anchors; FR-135's text, quoted in §4, reads at FR-135's pins · **Owner:** the agent's encode and session path, its encoder table, and recording's encoder door · **Builds on:** [FR-70](FR-70-media-pipeline-leaves-the-runtime.md), [FR-148](FR-148-path-measured-plan-follows.md)

## Summary, for the operator

**What this is about.** When you control a machine from a browser, the agent on that machine captures the screen, encodes it as video and sends it. Today that work runs in one of three separate loops (the code calls them pumps), one for each way the video leaves:

- FFmpeg's encoders over a WebRTC data channel, which carry almost all of the session time;
- libvpx VP9 4:4:4 over the same channel, for a machine with no hardware encoder that fits;
- RTP into a plain `<video>` element, the rescue when the data channel cannot serve.

Each loop has its own copy of the pacing, rate and recovery rules, so a fix has to be made up to three times. The choice of encoder has the same problem: several places in the code each decide it, and a device can offer an encoder it then cannot open.

**What was done so far.** FR-135 designed the replacement. FR-135 and FR-167 built part of it beside the old code, switched off, so that old and new can be compared on one build.

**What this FR does.** It finishes the change and takes the old code away:

| Today | At this FR's close | Phase |
|---|---|---|
| Three loops | One encode loop. The data channel and RTP are two ways out of it | R8, R11 |
| Each reader decides which encoder a session gets | One table of encoder cells (codec, backend and chroma) that the probe, the offer, the pick and the open all read. Windows' Media Foundation encoder is retired | R10 |
| Two ways to open an encoder, and recordings use the old ones | One, for sessions, recordings and the bench | R11b |
| Old and new code side by side, chosen by two temporary configuration keys, `rc_media_legacy` and `rc_media_canary` | One path, and neither key | R15 |

**Why it matters.** This is where the code shrinks. FR-135 planned the media path to grow before it shrinks, and named stopping at that peak the one bad outcome (FR-135 §7.6). The path is near that peak now: the new code stands beside all three old loops.

**Why it is an FR of its own.** FR-167 held both the near work, which can be read in the field soon, and this work, which cannot start its deletes until that near work is on by default. The operator split them on 2026-12-23, so that FR-167 can close on what it reads.

**What it also closes.** Six of FR-167's criteria moved here whole. Seven more were cut in two, by the operator's decision: the part that one of these phases brings is an open box here (AC10 to AC16), and the rest closes in FR-167. The two halves together are the whole criterion, so no bar is lower.

**What it waits for (§3.3).** Three of FR-167's paths must be on by default before R8's loop can be. One of them, `dc_sink`, goes on by default once three reads in FR-167 are no worse than today (its D38, taken 2026-12-30).

**Words used below:**

| Word | Meaning |
|---|---|
| R8, R10, … | the phases of FR-135's plan. They keep their names in every FR that carries one |
| pump | one of today's three loops |
| hello | what a device tells the server it can encode |
| cell | one encoder with its codec, backend and chroma, such as HEVC on NVENC at 4:4:4 |
| canary | the new code turned on for one device |
| flip | the release that makes the new code the default |
| pair | a before and an after, read on the same host, build and load |
| RED, GREEN | the read that shows the fault, and the read that shows it gone |

## 1. Goal

Every remote-desktop session, on every encoder a host can run, goes through one encode loop, one cell table and one encoder door. The old loops, the old readers, Media Foundation and both temporary keys are deleted, and each delete has its proof first.

This is the second half of FR-135's goal (FR-135 §1). FR-167 keeps the first half: the capture stage, the data-channel sink, zero-copy, high refresh, the viewer, and the reads they owe.

## 2. Evidence

The evidence is FR-135's and FR-167's, and it is not repeated here:

| What | Where |
|---|---|
| Three pumps with three sets of answers | FR-135 §2.2 |
| Eight readers of "which encoder", and the twenty places where they disagree (Dv1 to Dv20) | FR-135 §2.6, §5.7 |
| The debt, row by row | FR-135 §4, and [`docs/plans/rc-media-debt.tsv`](../plans/rc-media-debt.tsv) |
| What `cell_table` costs a Windows host on RTP | FR-167 D33, "D3's cost, named" |
| Who still paints over RTP, so why R11 ports it | FR-167 D24, "The read" |

**Where it stands** on master `06c49d20b1`:

| Measure | Reading | Source |
|---|---|---|
| Lines in the three pumps | 1,292 (RTP), 1,596 (VP9) and 4,322 (FFmpeg): 7,210 | `scripts/rc-media-ratchet.sh` |
| Ledger rows whose `phase` is one of this FR's (R8, R10, R11, R11b, R15, and R6, which R8 builds by D25) | 489 of 1,118 | `docs/plans/rc-media-debt.tsv` |
| R8's fault on the old loop, read on agent 0.4.249 | A resize rebuilt VP9's encoder inside the loop 42 times of 42. An encoder forced to exit left the viewer with no reason | §8 |

## 3. The phases

### 3.1 The rules that bind them

FR-135 §7.1's rules bind every phase, as FR-167 §3's first table restates them with the operator's changes of 2026-12-15 (FR-167 D21 to D23). In short:

- **RED first**, in the field, on the release then current.
- **Merged off, then a flip, then a delete.** An arm whose lab canary read clean on the PR's own build may merge on instead.
- **The delete gate:** 7 days since the flip, 20 moving hours or forced sessions, no use of the old path, and the phase's pair in §9. R8 and R11 need one more proof, in the table below.
- **After a delete there is no way back.** A fault is then met by a forward fix.
- FR-135 §6.13's invariants and FR-148's holds bind as well.

### 3.2 What each phase does

A phase's kill switch is an entry in `rc_media_legacy`, which sends a session back to the old code. The same name in `rc_media_canary` turns the new code on for one device before its default does. The RED and the GREEN are FR-135 §7.5's row, in short.

| Phase | FR-135 | Kill switch | Its gate | RED → GREEN | Its delete, and the proof the delete needs |
|---|---|---|---|---|---|
| **R8** `EncodeStage`: one loop for both data-channel paths, with FR-70's M3b inside it (D25) | §6.1, §6.4 | `encode_stage` | R4b and R7, both built. FR-148's P5 is not waited for (D4, D21). The first canary waits for FR-70's owed driven reads (D25), and counts `d32:held_at_stage_reopen` (D32). Field time 2 weeks (D21) | VP9's rebuild stall and a silent encoder exit → neither. The loop decides nothing: the simulator's cells give the old pump's targets, skips and dims frame for frame | `media_pump_ffmpeg_dc` and `media_pump_vp9_444_dc`, and with them the old code behind `capture_stage` and `dc_sink`. Before it: each cell a session has proven is named on the new loop, or on a list the operator signs |
| **R10** the readers flip to `CellTable`, and Media Foundation goes (D3, D33) | §6.5 | `cell_table` | R9 (built) and R8. No canary on a device whose sessions paint over RTP (D33) | A session advertises what it cannot open → one row for probe, advertise, pick and open; a fleet week with no refused cell opened | The old readers, `pick_best_codec`'s two rungs that never fire, and `encode/mf/` |
| **R11** `RtpSink`: RTP as a way out of the loop (D24) | §6.7, §6.8 | `rtp_sink` | R8. W-1 (#3272) is closed | The receiver's bandwidth estimate reaches no controller, RTP's counters reach no store, and the sender does not slow down on loss (#5062) → the estimate and **a rate cut from the loss the receiver reports** both reach the controller, the counters are in `rc:session.stats`, and L4 is within spread on the RTP cell | `media_pump`. Before it: H.264 on `<video>`, forced on each OS |
| **R11b** one encoder door | §6.4 | `recording_door` | R11 | Recording opens encoders through both old doors → one; FR-85's recording read within spread | none of its own: the two doors go in R15 |
| **R15** the remaining deletions | §4.3, §7.1 | none: it runs only on a counter at zero | R10 and R11b here; R12 and R13's second PR in FR-167; every entry of the two keys retired | → the ledger's `delete outright` rows closed, both keys removed, and D18's channel transfer deleted if no browser class gained | is the delete |
| **R16b** the docs, and the close | §9 | none: docs only | R15 | → AC9 and AC15 | — |

**What is built, on master `06c49d20b1`.** Every one of these is off by default (`agents/roomlerd/src/media_paths.rs:298-314`).

| Phase | Built | Left |
|---|---|---|
| R8 ([#5002](https://github.com/roomler/roomler-ai/issues/5002)) | Part 1, the stage, the controller and the FFmpeg loop (#5008, [#5003](https://github.com/roomler/roomler-ai/issues/5003)). Part 2, the VP9 loop (#5009, [#5004](https://github.com/roomler/roomler-ai/issues/5004)). Its RED is read (§8) | #3334's fix in the new stage, the canary, the GREEN and the pair, the flip, the delete. Before it is on by default, a picture sent again while the capture is opened again must not count as a joiner's first picture (`whom_to_ask_for`, #5337) |
| R10 ([#5028](https://github.com/roomler/roomler-ai/issues/5028)) | R10a, the hello, the pick and the RTP track (#5029). R10b, the data channel's dispatcher and open (#5038) | R10c, the GPU plan, the probe and the bench. R10d, the hybrid rule. Then the canary, the fleet week, the flip, the delete |
| R11, R11b, R15 | nothing | all of it. None has an issue yet |

**Where the old code is:**

| What goes | Where |
|---|---|
| The three pumps | `media_pump` (`agents/roomlerd/src/peer.rs:2431`), `media_pump_vp9_444_dc` (`:4087`), `media_pump_ffmpeg_dc` (`:6808`) |
| The two encoder doors | the traits `VideoEncoder` (`agents/roomlerd/src/encode/mod.rs:1372`) and `EncoderOps` (`agents/roomlerd/src/encode/thread.rs:90`) |
| The request's own pick | `pick_best_codec` (`agents/roomlerd/src/encode/caps.rs:5257`) |
| Media Foundation | `agents/roomlerd/src/encode/mf/` |
| The two keys and their rules | `agents/roomlerd/src/media_paths.rs` |

### 3.3 The order, against FR-167's phases

```mermaid
flowchart TD
  subgraph F167["FR-167: the near work"]
    R4["R4a and R4b:<br/>capture_wait and capture_stage on by default"]
    R7["R7: dc_sink on by default<br/>(D38: after three reads)"]
    R12["R12: high_refresh on by default"]
    R13["R13's second PR, #4943"]
    REST["its other paths, each flipped and its old code deleted"]
  end
  F70["FR-70's owed driven reads"]
  F148["FR-148's P5: one controller"]
  subgraph F170["FR-170: this FR"]
    CAN["R8's first canary"] --> R8["R8 on by default"]
    R8 --> D8["R8's delete PR: two pumps,<br/>and the old code of R4b and R7"]
    R8 --> R10["R10: one table, then Media Foundation deleted"]
    R8 --> R11["R11: RTP on the loop, then the third pump deleted"]
    R11 --> R11b["R11b: one encoder door"]
    R10 & R11b & D8 --> R15["R15: the rest, and both keys"]
    R15 --> R16b["R16b: the docs, and the close"]
  end
  F70 --> CAN
  R4 & R7 --> R8
  R12 & R13 & REST --> R15
  F148 --> R16b
```

**What this FR waits for:**

| Here | Waits for | Why |
|---|---|---|
| R8's flip | `capture_wait`, `capture_stage` and `dc_sink` on by default, all FR-167's | `encode_stage` stands on all three, and a session with one of them on its old path takes the old loop too (`agents/roomlerd/src/media_paths.rs:154-169`). **By FR-167's D38, `dc_sink` flips once NVENC, VideoToolbox and QSV with motion read no worse than the old path, so this flip waits for those reads too** |
| R8's first canary | FR-70's owed driven reads: S1, S2, and the two driven moves | D25. B3's own read is taken on that canary, by FR-70's amended AC10 |
| R8's delete PR | R4b's pair in FR-135 §14, and R7's in FR-167 §9 | The same PR deletes those two phases' old code, and no old code goes before its pair is read (FR-167 AC25, AC26) |
| R15 | R12 and R13's second PR, and every entry of the two keys | FR-135 §7.3, and AC5 |
| AC4 and AC7 (d) | FR-148's P5 | Ledger rows and FR-70's count of estimators retire only with the one controller |

**What FR-167's close leaves here:**

- **An entry whose old code is still in the tree.** AC5 asks for both keys empty, so what FR-167 has not deleted by its close is owed here.
- **FR-167's AC12 (above 60 fps), only if it is still red then.** It is FR-167's today, and it has no box here. If it moves, it takes the next free number here.

Seven criteria of FR-167 are cut in two between the FRs: AC10 to AC16 in §4. FR-167 §4 maps the halves ("Where seven criteria were cut in two").

## 4. Acceptance criteria

**How to read a moved criterion.** AC1 to AC6 keep FR-135's text word for word. AC10 to AC16 are each a half of a criterion that stays in FR-167: the box quotes the words it comes from, and then says what is owed here, which phase brings it and what proves it.

- In FR-135's text, a §, ACk, Dn, Rn, Sn or Nn is FR-135's, read at FR-135's closing pin, and a bare path is under `agents/roomlerd/src/`.
- In AC10 to AC16, outside the quoted words, a § is FR-135's too unless it says "this spec's", and an ACk is this FR's.
- Where it cites FR-135 §7.1's steps or delete gate, they bind as §3.1 says.
- "The close" and "the closing PR" are this FR's.
- An `S` cell is one that a real session has proven (FR-135 §5).

| Here | In FR-167 | In FR-135 | Criterion | Built by |
|---|---|---|---|---|
| AC1 | AC8 | AC9 | one loop | R8, R11, R11b, R15 |
| AC2 | AC9 | AC10 | one table | R10 |
| AC3 | AC14 | AC15 | the code shrinks | every delete here and in FR-167 |
| AC4 | AC15 | AC16 | the debt | the same, and FR-148's P5 |
| AC5 | AC16 | AC17 | the switches go | R15 |
| AC6 | AC20 | AC22 | FR-77's P3 | none: a read the operator judges, on rows of R10's table |
| AC7 | — | — | FR-70's open criteria | R8 |
| AC8 | — | — | this FR's measured gain | every phase |
| AC9 | — | — | docs | R16b |
| AC10 | AC3, in part | AC4 | nothing silent | R8, R10, R11 |
| AC11 | AC5, in part | AC6 | capture owns pacing | R8, R11 |
| AC12 | AC10, in part | AC11 | a session proves a cell | R8, R11 |
| AC13 | AC11, in part | AC12 | the SLOs | R8, R10, R11 |
| AC14 | AC17, in part | AC18 | the field route | R8, R10, R11, R11b |
| AC15 | AC18, in part | AC19 | docs, beside AC9 | R16b, for all five |
| AC16 | AC25, in part | AC27 | the end-to-end headline | R8, R10, R11 |

- [ ] **AC1 (FR-167 AC8, moved here from #4958 on 2026-12-23; one loop):** one encode loop serves every transport. `media_pump`, `media_pump_vp9_444_dc` and `media_pump_ffmpeg_dc` no longer exist, each deleted on §7.1's gate, and the two encoder front doors are one. Each `S` cell is named on the new path or on the list the operator signed. Each `⚠️` and each FR or rc reference in those pumps is carried or named obsolete.
- [ ] **AC2 (FR-167 AC9, moved here from #4958 on 2026-12-23; one table):** probe, hello, pick and open derive from `CellTable`. Dv1-Dv20 each closed or named. A generated hello is byte-identical except where a PR names the change.
- [ ] **AC3 (FR-167 AC14, moved here from #4958 on 2026-12-23; the code shrinks):** the media path, counted by §4.4's method, is at most 68,220 non-test lines (today's 74,163 less the weakest reading, −5,940), and `peer.rs` at most 7,500. Measured in the closing PR.
- [ ] **AC4 (FR-167 AC15, moved here from #4958 on 2026-12-23; the debt):** every ledger row is retired by a named PR or marked `stays` with its reason. §4.3's end state holds: ≤ 40 env knobs, 0 read per frame, 1 table, 1 message.
- [ ] **AC5 (FR-167 AC16, moved here from #4958 on 2026-12-23; the switches go):** `rc_media_legacy` and `rc_media_canary` are empty and removed. The ratchet stays.
- [ ] **AC6 (FR-167 AC20, moved here from #4958 on 2026-12-23; FR-77's P3, first moved to FR-135 from #1470):** the FR-74 Notepad++ scroll on each cell FR-77 added, operator-judged, with the cell's ceiling factor recorded. HEVC 4:4:4 on QSV leaves the denylist only on a pass of §5.8's field test on an Iris Xe class host; on a fail it stays denied, and the result is recorded in §5.8 and §13. Carried from FR-77's field log: no cell's scroll is judged. One cell ran and has its factor: H.264 4:4:4 on `h264_nvenc`, a session end to end on 2026-09-08 with software decode, its ceiling at the direct ceiling × 150 % (H.264) × 150 % (the chroma column's built-in value). Owed: the scroll on that cell; HEVC 4:4:4 on QSV and on VAAPI and VP9 4:4:4 on QSV and on VAAPI, all four denied by default and none opened in a session. VP9 4:4:4 on QSV faulted in the probe's child at its first open on 2026-09-08, and §5.8 retires VP9 profile 1 hardware, so a VP9 cell owes its scroll only if it is kept.
- [ ] **AC7 (moved here from FR-70, #1330, on 2026-12-23, by the operator's ruling; R8 builds it):** on the path that R8 makes the default,
  - (a) capture, scale and encode run in one loop on its own thread, and the async runtime does no media work (FR-70 AC1);
  - (b) no encoder open runs on the frame path, the session's first one included (FR-70 AC2, whose rebuild half is met);
  - (c) no rate or geometry decision is left in the media loop: M3b, the plan's handoff, is on (FR-70 AC3; with AC1 here and FR-167's D25);
  - (d) at most 10 heuristics, 4 kill switches and 1 estimator are left of FR-70's count of 34, 11 and 8 (FR-70 AC4; with AC4 here);
  - (e) each phase has a before and an after from the same instrument (FR-70 AC7);
  - (f) before R8's first canary, FR-70's driven reads: S1, S2, B3's green, the dims move on QSV and the Priority move on a relayed path, each with `plan_divergences` at zero (FR-70 AC10, whose week is met: 0 of 129 sessions). By FR-70's amendment of 2026-12-15, B3 is the exception to "before": the lab cannot reach its shape, so its green is read on fleet devices during that canary.
- [ ] **AC8 (this FR's measured gain):** at the close, this spec's §9 states the measured gain of each phase this FR builds beside FR-135 §7.4's expected one: the instrument, a before and an after read on the same host, load and method in one window, and the change in absolute and relative terms, by FR-135 §14's method. A before is read while its old code still exists, by the path's `rc_media_legacy` entry, on the same build, so no `delete` PR merges before its path's pair is in §9. A phase with no pair says why.
- [ ] **AC9 (docs):** `docs/rc-media-pipeline.md` describes the end state, in house style: one loop with two ways out, one table and one door, its mermaid picture redrawn, and `file:line` anchors read at master. `docs/remote-control.md`, `docs/encoders.md`, `docs/rate-control.md` and `docs/remote-config.md` no longer describe the deleted loops, Media Foundation or the two keys as current. Each doc's row in `docs/README.md`'s index says what it now covers.
- [ ] **AC10 (the part of FR-167 AC3 that R8, R10 and R11 bring, moved here from #4958 on 2026-12-23; nothing silent):** from "every arrow in §6.9, forced, reaches the page with its reason. A stage's exit reaches the viewer. Nothing logs "hardware" for a software MFT." Owed here:
  - **on the VP9 loop (R8) and over RTP (R11):** every arrow of §6.9 that a session there can take, forced, reaches the page with its reason, the fall into a software cell and "nothing opens" among them. A stage's exit there, forced, reaches the viewer;
  - **on every path (R10):** nothing logs "hardware" for a software MFT;
  - **the proof:** the forced reads of R8's and R11's GREEN (§7.5), each in this spec's §8 with its build, and R10's PR that deletes Media Foundation.
- [ ] **AC11 (the part of FR-167 AC5 that R8 and R11 bring, moved here from #4958 on 2026-12-23; capture owns pacing):** from "no stage sleeps to pace, on any transport, with two named exceptions: GDI's timer at the cadence, and the floor on a cell S13 keeps on one device. `next_frame`'s six meanings of `Ok(None)` are gone." Owed here:
  - **on the VP9 loop (R8) and over RTP (R11):** both sentences, with the same two exceptions. Today each of those pumps sleeps to pace itself (`agents/roomlerd/src/peer.rs:4775`, `:2984`) and reads the bare `Ok(None)`;
  - **the proof:** a session on each path that the capture stage paces, in this spec's §8, and the two delete PRs, which name every sleep and every `Ok(None)` that goes with the pump.
- [ ] **AC12 (the part of FR-167 AC10 that R8 and R11 bring, moved here from #4958 on 2026-12-23; a session proves a cell):** from "§5's statuses come from one bounded query over N16. No cell reads `S` without a painted count on a named build on the loop then shipping." Owed here:
  - **R11:** an RTP session writes its cell and its painted count to its row, so that the one query covers RTP's cells too;
  - **R8 and R11:** at this FR's close, no cell reads `S` without a painted count on a named build on the one loop. AC1 asks that each `S` cell is named; this box asks for its painted count;
  - **the proof:** the query, run at the close, with its result in this spec's §8.
- [ ] **AC13 (the part of FR-167 AC11 that R8, R10 and R11 bring, moved here from #4958 on 2026-12-23; the SLOs):** from "each row of §3.4 and §3.5 on a reachable cell reads within its target, or a move the operator signed, with its measurement and never below today's baseline. A miss with no signed move stays open." Owed here, by the same rule:
  - **"Pump death", on the VP9 loop (R8) and over RTP (R11);**
  - **"Backpressure drops" and "Superseded frames", on the same two:** the sink and the capture stage that count them reach those paths only with the one loop;
  - **over RTP, each other row of §3.5 that is read from the session's own counters,** which reach no store before R11;
  - **"Colour", on Media Foundation's cells:** 20 today, against a target of 2. R10 retires them, and the row closes when no session can open one;
  - **the proof:** each row's read on the release that carries the flip, in this spec's §8, and R10's delete PR.
- [ ] **AC14 (the part of FR-167 AC17 that R8, R10, R11 and R11b bring, moved here from #4958 on 2026-12-23; the field route):** from "each cell of §12 and each row of §7.5's reach table is read, or names who owes it and why not." Owed here:
  - **the reach table's rows R8, R10, R11 and R11b:** the arms and sessions each row names are read before that phase's flip, or the row names who owes them and why not;
  - **the proof:** one line for each row in this spec's §8, with the build.
- [ ] **AC15 (the part of FR-167 AC18 that the five phases bring, moved here from #4958 on 2026-12-23; docs):** from "`docs/remote-control.md` (the graph, stages, ladder, `rc:media-plan`), `docs/encoders.md` (`CellTable` and proof), `docs/rate-control.md` (the order and the ceiling), `docs/testing.md` (the instruments), and `docs/rc-media-pipeline.md`, extended from what FR-135 built to the end state". AC9 carries `docs/rc-media-pipeline.md` and the index rows, and of the others it asks only that they no longer describe what was deleted. Owed here, what AC9 lacks: the other four describe the end state, in house style, with mermaid and `file:line` anchors:
  - `docs/remote-control.md`: the one loop's graph, its stages, and the ladder on both ways out;
  - `docs/encoders.md`: `CellTable` as what the probe, the offer, the pick and the open all read, and a cell's proof;
  - `docs/rate-control.md`: the order and the ceiling, as the one loop's controller applies them;
  - `docs/testing.md`: the instruments these phases add, RTP's counters among them;
  - **the proof:** R16b's PR.
- [ ] **AC16 (the part of FR-167 AC25 that R8, R10 and R11 bring, moved here from #4958 on 2026-12-23; the end-to-end headline):** from "Beside them, the end-to-end headline before and after the whole FR: §3.4's input to paint per reachable cell and tier, and §3.5's delivered rate against the granted." FR-167 reads its after when it closes. Owed here:
  - **the headline read again at this FR's close, on the one loop:** the same hosts, cells, tiers and method, so that the whole program has its after. A cell that nobody can reach then names who owes it. AC8 is each phase's own pair, and does not hold this;
  - **the proof:** the readings in this spec's §9, beside FR-135 §14's before and FR-167's after.

## 5. Open decisions

**This FR has none of its own.** The decisions these phases rest on stay in FR-167 §5 (and FR-135 §10), with their numbers, and bind here:

| # | What it decides for this FR |
|---|---|
| D3 | R10 retires Media Foundation, at the cost D33 names |
| D4, D21 | R8 does not wait for FR-148's P5 (there: B2). The pace, and the delete gate at 7 days |
| D22, D23 | A path may merge on after a clean lab canary, and a push may turn a path on |
| D24 | **R11 ports RTP.** Only a fresh 7-day read after #5043's fix, showing that no browser class paints through RTP, can bring the delete back, as a decision of its own |
| D25 | R8 builds FR-70's M3b |
| D26 | The VP9 loop's sends move onto R7's sink inside R8 |
| D28 | Which short locks R8's stage may take |
| D32 | What R8's stage does when the capture is held at a reopen |
| D33 | R10's readers, their order, and what one `open` reports |
| **D38** | **Taken 2026-12-30:** `dc_sink` goes on by default once three reads in FR-167 are no worse. R8's flip waits for that flip |

**A new decision takes the next number of the same sequence**, so that a Dn names one decision across FR-135, FR-167 and this FR. D38 is the last on master `06c49d20b1`. Read both open specs on master before taking one.

## 6. Out of scope

- **What stays in FR-167:** R5, R7, R12, R13's second PR, the flips, pairs and deletes of the paths FR-135 built, and their reads.
- **A rate-control law:** FR-148's. R8 moves today's law off the frame path and does not change it.
- **The rest of FR-135 §11:** conferencing and the overlay, splitting the rest of `peer.rs`, native viewers, and the alternatives already weighed.

## 7. Related

| | How it touches this FR |
|---|---|
| [FR-167](FR-167-rc-media-pipeline-finished.md) (#4958) | The other half. Its flips open R8's, its §5 holds the decisions, and §3.3 lists what waits for what |
| [FR-135](FR-135-one-rc-media-pipeline.md) (#3293) | The design, the evidence and the ledger |
| [FR-70](FR-70-media-pipeline-leaves-the-runtime.md) (#1330) | Its M3b is built inside R8 (D25), its open criteria are AC7, and its driven reads gate R8's first canary |
| [FR-148](FR-148-path-measured-plan-follows.md) (#3953) | It owns the rate law. Its P5, the one controller, lands on R8's loop, and AC4 and AC7 (d) wait for it |
| [FR-77](FR-77-encoder-chroma-matrix.md) (#1470) | Its P3, the text scroll on the 4:4:4 cells, is AC6 |
| [FR-85](FR-85-hq-screen-recording.md) (#1634) | Its recording read is R11b's proof |
| #3334 | The FFmpeg pump asks for a key frame on every frame until the channel opens, and R8's stage does the same today. It is folded into #5002, and R8 fixes it once, in the stage |
| #5062 | Over RTP the agent does not slow down on a lossy downlink: it held about 37 Mbit/s into a 256 kbit/s policer, and none of 5 opens painted. **R11's port needs a rate cut from the loss that the receiver reports.** It is folded here, because R11 has no issue yet |
| #1152 | On a Mac, H.264's viewer age reads 10 to 100 times HEVC's. FR-167's AC10 reads it. What it finds becomes a fact in the table that R10's readers use |
| #5043 | The data channel's failure behind the one RTP rescue in D24's read. Its fix, read in the field, is what a fresh D24 read waits for |

## 8. Field log

| Date | What | Result | Link |
|---|---|---|---|
| 2026-12-16 | R8's RED on agent 0.4.249, which has no `encode_stage`: a Linux lab guest with no GPU, libvpx VP9 over the data channel, seven sessions from one headless Edge over a direct path. A resize every 10 s, and an encoder forced to exit | **RED, both.** The encoder was rebuilt inside the loop at 42 of 42 changes, with an open of 18 / 32 / 37 ms at p50 / p90 / max against a 33 ms frame. After the forced exit the agent's log named the reason, and the page got none (`stopped: null`) and tried again without end. The viewer's box was at 91-100 % CPU, so the GREEN has to be read at a like viewer load | [#5004](https://github.com/roomler/roomler-ai/issues/5004#issuecomment-7754345892) |
| 2026-12-23 | The operator split FR-167: R8, R10, R11, R11b and R15 moved here, with FR-167's AC8, AC9, AC14, AC15, AC16 and AC20, the part of seven more that these phases bring (AC10 to AC16), and FR-70's open criteria | No code and no bar changed. The phases keep their names, their switches and their issues | [#4958](https://github.com/roomler/roomler-ai/issues/4958) |

## 9. Results: the measured gain

AC8 and AC16 close on this section. A pair is read by FR-135 §14's "How a pair is read", unchanged. The rows came from FR-167 §9 on 2026-12-23.

| Phase | Expected gain (FR-135 §7.4) | Pair, by its switch (FR-135 §14's row) | Before | After | Change |
|---|---|---|---|---|---|
| **R8** | −4,040 lines net; VP9's rebuild stall gone | `encode_stage`: the stall at a dims change on a VP9-only Linux host; N16 on an FFmpeg pair | owed | owed | — |
| **R10** | The #3245 class unreachable; −2,618 lines with D3 | `cell_table`: sessions advertising what they cannot open | owed | owed | — |
| **R11** | −978 lines net | `rtp_sink`: L4 on the RTP cell, no worse. R11 ports RTP (D24's ruling of 2026-12-16), so its pair is owed | owed | owed | — |
| **R11b** | One encoder door | `recording_door`: FR-85's recording read, no worse | owed | owed | — |
| **R15** | −500 lines; the knobs at §4.3's end state | no pair: deletions on counters at zero (AC3, AC4) | — | — | — |

**The end-to-end headline (AC16):** owed at the close. Its before is FR-135 §14's, and FR-167's after stands in the same rows.
