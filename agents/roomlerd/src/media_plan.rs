// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R2 — `rc:media-plan`: what a session promised its viewer, and every
//! step it took down from there.
//!
//! Before this a viewer learned its encoder from `rc:video-info`, which only an
//! opened encoder sends. A pump that could not open one exited with a log line:
//! the page stayed black, read connected, and re-created the session every 10 s
//! with nothing on it to say why, while the host's log named the reason.
//!
//! So a session now states its plan on the p2p control channel when it starts
//! (the transport and the codec, known before any pump runs), and again on every
//! change. The FFmpeg data-channel pump writes the rest: the cell it opened, the
//! input form, the rate (the grant's, or without `fps-high` the one the encoder
//! opened at), and one `ladder` entry per step down. When nothing is left it
//! says `stopped`, and why.
//!
//! The server sees none of it, and needs no change. It is additive: an older
//! viewer drops an unknown `t`, and an older agent never sends it. The verb
//! [`roomler_ai_remote_control::models::RpcCap::MediaPlan`] tells a viewer this
//! agent will say, so it can read silence on it as a fault.
//!
//! ⚠️ The RTP pump and the VP9 pump are not instrumented, on purpose (FR-135
//! §7.5, the pumps its ratchet stops growing): their sessions carry the plan's
//! start only. Their fault ladders arrive with their stages (R8, R11).
//!
//! The kill switch is a `media_plan` entry in `rc_media_legacy` (FR-135 §7.1,
//! [`crate::media_paths`]), pushable and live from the next session.
//! `ROOMLERD_MEDIA_PLAN=0` still works, read as that entry. The plan names the
//! session's other key-chosen paths (`legacy`, `refused`), so a reader sees
//! what the keys did; the verb follows the env switch alone, because a hello
//! is not re-sent for a push and a viewer reads no fault into silence.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use dashmap::DashMap;
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::RTCDataChannel;

/// The most steps one plan carries. A cascade tries about a dozen cells, and a
/// session that keeps rebuilding must not grow a message without bound: past
/// this the steps are dropped, and `stopped` still says how it ended. FR-167
/// D32's stage-held arrows come past it, at most `MAX_HELD_STEPS` of them.
const MAX_LADDER: usize = 24;
/// The most characters of a backend's error text, in `why` and `detail`.
pub(crate) const MAX_WHY: usize = 160;
/// FR-135 R17 PR 2 — the most form moves ([`capture_step`]) one session's
/// ladder carries: the SYSTEM arm's readback (PR 2) and its route across
/// adapters (PR 3) together. A form refused at every retry moves twice a
/// minute, and must not fill the ladder the session's other steps need; the
/// capture's own line still names every refusal.
#[cfg(any(
    test,
    all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )
))]
const MAX_CAPTURE_STEPS: usize = 4;
/// FR-135 R4b — the most capture rungs ([`capture_rung`]) one session's ladder
/// carries, a stop's `-> none` among them. A cap of their own, so readback
/// moves never starve a rung's arrow, and a stage that flaps cannot fill the
/// ladder either; past it the arm still moves, and the window's
/// `capture_rungs` still counts every rung.
const MAX_CAPTURE_RUNGS: usize = 4;
/// FR-167 D32 — the most stage-held arrows (`Plan::stage_held`) one session's
/// ladder carries: a cap of their own, which lies past [`MAX_LADDER`], so R17's
/// readback and route moves never starve one and a full ladder never drops one.
/// Past it the stage's line still says every one.
#[cfg(any(
    test,
    all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )
))]
const MAX_HELD_STEPS: usize = 4;
/// FR-135 R17 PR 2 — the `kind` of an arrow the capture wrote, a form move's or
/// (R4b) a rung's. A viewer leaves such arrows out of the cells it names.
const CAPTURE_KIND: &str = "capture";
/// Between tries while the control channel is not open: it usually opens after
/// the pump starts, and on a relay well after.
const RETRY: Duration = Duration::from_millis(500);

/// `ROOMLERD_MEDIA_PLAN`, default on. Read at session open, and for the verb.
pub fn enabled() -> bool {
    tunnel_core::env::flag("MEDIA_PLAN", true)
}

/// One arrow in FR-135 §6.9's ladder: `at_ms` from the session's start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub from: String,
    pub to: String,
    pub why: String,
    pub at_ms: u64,
    /// FR-135 R17 — `capture` on an arrow the capture wrote ([`capture_step`],
    /// and R4b's [`capture_rung`]), which names no cell. Absent on every other
    /// arrow, so their wire is as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    /// FR-135 R4b — a capture arrow that is a rung, not a form move: each
    /// writer counts against its own cap. Never on the wire.
    #[serde(skip)]
    rung: bool,
    /// FR-167 D32 — a capture arrow that says a stage reopen the hold would
    /// hold (`stage_held`), on a cap of its own. Never on the wire.
    #[serde(skip)]
    held: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Input {
    /// `gpu` or `cpu`.
    pub form: &'static str,
    /// Why not GPU, in the words of the encoder's heartbeat.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fps {
    /// The ask, when it was refused. An ask that was granted is `granted`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked: Option<u32>,
    /// What the stream runs at: the grant's answer, or without `fps-high` the
    /// rate the encoder opened at.
    pub granted: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Capture {
    /// The capture backend, as it names itself.
    pub arm: &'static str,
    /// `gpu` or `cpu`: what its frames were when the encoder opened.
    pub form: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Stopped {
    /// `no_encoder`, `encoder_fault` or (FR-135 R4b) `no_capture`. A viewer
    /// shows an unknown word as it came, as it does an unknown FR-80 code.
    pub why: &'static str,
    /// The backend's own words.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// The message. `t`, like every control message, where FR-135 §6.7's sketch
/// says `type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    pub t: &'static str,
    /// Rises by one per change, so a viewer keeps the newest.
    pub epoch: u64,
    /// What the session negotiated: a `data-channel-*`, or `webrtc`.
    pub transport: String,
    pub codec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chroma: Option<&'static str>,
    /// `name:chroma`, the spelling `encoder_cells_deny` takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Input>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<Fps>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<Capture>,
    pub ladder: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<Stopped>,
    /// FR-135 §7.1 — the media paths this session runs on their OLD code
    /// because `rc_media_legacy` says so, listed or implied by a path they
    /// stand on. Absent when no key sent one back.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub legacy: Vec<&'static str>,
    /// FR-135 §7.1 — `rc_media_canary` entries this session did not honour,
    /// `path:why` (`legacy`, `not_built`, `requires:<path>`; FR-167 D23's
    /// crash guard: `crashed`, `unguarded`). Absent when none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
    /// FR-167 #4995 — the media paths this session runs on their NEW code, by
    /// a canary entry or a built-in default, in FR-135 §7.1's order. The
    /// viewer's half of a phase follows it: R12's viewer side runs only where
    /// it names `high_refresh`. Additive: an agent before it sends none, and a
    /// viewer reads an absent list as nothing on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub new: Vec<&'static str>,
    /// FR-135 R17 — the `gpu-cross` proof's state in this session: before a child,
    /// `waiting:<step>:<why>` (`desktop`, `pair` or `child`); then `running`, `proven`,
    /// `refused:<form>:<why>`, `could_not_try:<step>:<why>` (`pair` with no child),
    /// `killed` or `stopped`; or `cached:<...>`, a verdict read instead. Absent when
    /// the session asked for no proof (`encode::gpu_cross::trigger`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_cross: Option<String>,
    /// FR-167 D33 row 4 (R10b, the hub's q10b1 ruling (a)) — the DataChannel
    /// dispatcher's pre-open of a binding that mixes families, `<kind>:<cell>`
    /// (`opened:vp9_qsv:yuv420`, `refused:vp9_qsv:yuv420`): a field read counts
    /// how often it falls through. Absent everywhere else.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pre_open: Option<String>,
}

/// What a backend's error text may put on a page: one line, bounded.
fn bounded(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_WHY)
        .collect()
}

impl Plan {
    fn new(transport: Option<&str>, chosen_codec: &str) -> Self {
        // A data-channel transport names its own codec, and the session's
        // `chosen_codec` is the RTP track's, a different pick.
        let codec = match transport {
            Some("data-channel-hevc") => "h265",
            Some("data-channel-av1") => "av1",
            Some("data-channel-h264") => "h264",
            Some("data-channel-vp9-444") => "vp9",
            _ => chosen_codec,
        };
        Self {
            t: "rc:media-plan",
            epoch: 1,
            transport: transport.unwrap_or("webrtc").to_string(),
            codec: codec.to_string(),
            chroma: None,
            cell: None,
            input: None,
            fps: None,
            capture: None,
            ladder: Vec::new(),
            stopped: None,
            legacy: Vec::new(),
            refused: Vec::new(),
            new: Vec::new(),
            gpu_cross: None,
            pre_open: None,
        }
    }

    /// The session ends up on the RTP track. A session that negotiated it reads
    /// so already; one that negotiated a data channel its pump is not in this
    /// build fell here, and a page decoding that channel would stay black.
    ///
    /// FR-135 R8 part 2 (#5004, #5008 review P2-9) — the encode stage runs
    /// only the data-channel pumps, so a session its keys put on
    /// `encode_stage` does not keep it in `new` here: `encode_stage:rtp_track`
    /// goes into `refused`, as a refused data-channel session's reason does.
    fn on_rtp_track(&mut self, chosen_codec: &str, at_ms: u64) {
        if self.transport != "webrtc" {
            let from = std::mem::replace(&mut self.transport, "webrtc".to_string());
            self.step(&from, "webrtc", "no pump for it on this device", at_ms);
            self.codec = chosen_codec.to_string();
        }
        let stage = crate::media_paths::MediaPath::EncodeStage.wire();
        if self.new.contains(&stage) {
            self.refuse_path(stage, RTP_TRACK);
        }
    }

    /// The session's keys put the path `wire` on its new code and the session
    /// does not run it: `wire` leaves `new` and `refused` gains `wire:why`,
    /// once.
    fn refuse_path(&mut self, wire: &'static str, why: &str) {
        self.new.retain(|n| *n != wire);
        let entry = format!("{wire}:{why}");
        if !self.refused.contains(&entry) {
            self.refused.push(entry);
        }
    }

    /// A DataChannel session does not run the encode stage: `encode_stage`
    /// leaves `new` with `encode_stage:why`, and FR-167 D33 (R10b)
    /// `cell_table` with it, `cell_table:requires:encode_stage`, because its
    /// DataChannel open is the stage's opener: a session whose stage was
    /// refused opens by its cascade, and a follower opens nothing (the #5038
    /// review's m1). Its pump was still the binding's. Every refusal of a
    /// session's stage goes through here (`path_refused`, `follow_leader`),
    /// apart from the RTP track's ([`Self::on_rtp_track`]), whose rows are
    /// walked by its own open, never the stage's.
    fn refuse_stage(&mut self, why: &str) {
        self.refuse_path(crate::media_paths::MediaPath::EncodeStage.wire(), why);
        let cell_table = crate::media_paths::MediaPath::CellTable.wire();
        if self.new.contains(&cell_table) {
            self.refuse_path(cell_table, REQUIRES_STAGE);
        }
    }

    fn step(&mut self, from: &str, to: &str, why: &str, at_ms: u64) {
        self.step_of(from, to, why, None, at_ms);
    }

    fn step_of(&mut self, from: &str, to: &str, why: &str, kind: Option<&'static str>, at_ms: u64) {
        if self.ladder.len() < MAX_LADDER {
            self.ladder.push(Step {
                from: from.to_string(),
                to: to.to_string(),
                why: bounded(why),
                at_ms,
                kind,
                rung: false,
                held: false,
            });
        }
    }

    /// The candidates that failed before the next one was tried, as arrows:
    /// each to the one after it, the last to `end`. FR-167 D33 (R10b, n4): a
    /// row of the cell table, named by its cell, carries its attempt's kind
    /// (`refused`, `denied`, `unproven`); a cascade's candidate carries none.
    fn failed_steps(&mut self, failed: &[(String, String)], end: &str, at_ms: u64) {
        for (i, (name, why)) in failed.iter().enumerate() {
            let to = failed.get(i + 1).map_or(end, |(next, _)| next.as_str());
            let kind = crate::encode::cell_table::note_kind(name, why);
            self.step_of(name, to, why, kind, at_ms);
        }
    }

    /// FR-167 D33 row 4 (R10b) — the dispatcher pre-opened `tried`'s row of a
    /// binding that mixes families. It is the plan's `pre_open` either way; one
    /// that did not open is also an arrow to `next`, the first row of the
    /// family the session runs instead, marked with the attempt's kind.
    fn pre_opened(
        &mut self,
        tried: &crate::encode::cell_table::Tried,
        next: Option<&str>,
        at_ms: u64,
    ) {
        let kind = tried.attempt.kind();
        self.pre_open = Some(format!("{kind}:{}", tried.cell));
        if let (false, Some(next)) = (kind == "opened", next) {
            let why = format!("pre-open {}", tried.attempt);
            self.step_of(tried.cell, next, &why, Some(kind), at_ms);
        }
    }

    /// `rate` is the frame rate the encoder opened at, `None` while a
    /// `fps-high` grant runs, which [`Self::fps_answer`] alone then tells. A
    /// rate the session never asked to change is where it stands, not a step
    /// down, so it moves `granted` and adds no arrow.
    fn encoder_opened(
        &mut self,
        name: &str,
        chroma444: bool,
        rate: Option<u32>,
        capture: Capture,
        failed: &[(String, String)],
        at_ms: u64,
    ) {
        let chroma = if chroma444 { "yuv444" } else { "yuv420" };
        let cell = format!("{name}:{chroma}");
        if let Some(previous) = self.cell.take().filter(|c| *c != cell) {
            self.step(&previous, &cell, "rebuild", at_ms);
        }
        self.failed_steps(failed, name, at_ms);
        self.chroma = Some(chroma);
        self.cell = Some(cell);
        if let Some(granted) = rate {
            self.fps = Some(Fps {
                asked: None,
                granted,
                reason: None,
            });
        }
        self.capture = Some(capture);
        self.stopped = None;
    }

    /// `form` is `gpu` or `cpu`. The arrow is a fall, or a climb back: a form
    /// the session never had any other way (`switch_off`, `default_off`,
    /// `no_gpu_cell`) is where it stands, not a step down from anywhere.
    fn input_form(&mut self, gpu: bool, reason: &'static str, at_ms: u64) {
        let was = self.input.as_ref().map(|i| i.form);
        let form = if gpu { "gpu" } else { "cpu" };
        match (was, gpu) {
            (Some("cpu"), true) => self.step("cpu", "gpu", "reopened", at_ms),
            (Some("gpu"), false) => self.step("gpu", "cpu", reason, at_ms),
            (None, false) if !matches!(reason, "switch_off" | "default_off" | "no_gpu_cell") => {
                self.step("gpu", "cpu", reason, at_ms)
            }
            _ => {}
        }
        self.input = Some(Input { form, reason });
    }

    fn fps_answer(&mut self, granted: u32, refused: Option<(u32, &'static str)>, at_ms: u64) {
        let was = self.fps.as_ref().and_then(|f| f.asked.zip(f.reason));
        if let Some((asked, why)) = refused
            && asked != granted
            && was != Some((asked, why))
        {
            self.step(
                &format!("{asked} fps"),
                &format!("{granted} fps"),
                why,
                at_ms,
            );
        }
        self.fps = Some(Fps {
            asked: refused.map(|(asked, _)| asked),
            granted,
            reason: refused.map(|(_, why)| why),
        });
    }

    /// FR-167 D33 (R10a) — the RTP track's open walked the session's binding
    /// and `cell` opened: each row that failed before it is an arrow to the
    /// next, the last to `cell`. The RTP pump names no capture and no rate, so
    /// neither is said here.
    fn rtp_row_opened(&mut self, cell: &str, failed: &[(String, String)], at_ms: u64) {
        if let Some(previous) = self.cell.take().filter(|c| c != cell) {
            self.step(&previous, cell, "rebuild", at_ms);
        }
        self.failed_steps(failed, cell, at_ms);
        self.chroma = Some("yuv420");
        self.cell = Some(cell.to_string());
        self.stopped = None;
    }

    fn no_encoder(&mut self, error: &str, failed: &[(String, String)], at_ms: u64) {
        self.failed_steps(failed, "none", at_ms);
        self.cell = None;
        self.chroma = None;
        self.input = None;
        self.stopped = Some(Stopped {
            why: "no_encoder",
            detail: bounded(error),
        });
    }

    /// FR-135 R17 PR 2 (§6.9) — the capture moved its frames from one form to
    /// another: an arrow marked `capture`, while the session has written fewer
    /// than [`MAX_CAPTURE_STEPS`] of them.
    #[cfg(any(
        test,
        all(
            target_os = "windows",
            feature = "system-context",
            feature = "mf-encoder",
            feature = "scrap-capture"
        )
    ))]
    fn capture_step(&mut self, from: &'static str, to: &'static str, why: &str, at_ms: u64) {
        self.capture_arrow(false, MAX_CAPTURE_STEPS, from, to, why, at_ms);
    }

    /// The writer of an arrow marked `capture`: a form move's (R17 PR 2) or a
    /// rung's (R4b), each against the cap of its own writer, and none once the
    /// ladder is full. D32's stage-held arrows are written apart, on their own.
    fn capture_arrow(
        &mut self,
        rung: bool,
        cap: usize,
        from: &str,
        to: &str,
        why: &str,
        at_ms: u64,
    ) {
        let written = self
            .ladder
            .iter()
            .filter(|s| s.kind == Some(CAPTURE_KIND) && s.rung == rung && !s.held)
            .count();
        if written < cap && self.ladder.len() < MAX_LADDER {
            self.ladder.push(Step {
                from: from.to_string(),
                to: to.to_string(),
                why: bounded(why),
                at_ms,
                kind: Some(CAPTURE_KIND),
                rung,
                held: false,
            });
        }
    }

    /// FR-167 D32 (§6.9) — a capture stage's reopen that the hold would now
    /// hold (`capture::pace::dc_restage`): a `capture_stage -> capture_stage`
    /// arrow marked `capture`, while the session has written fewer than
    /// [`MAX_HELD_STEPS`] of them. A cap of its own, past [`MAX_LADDER`] too,
    /// so R17's moves never starve it and a full ladder never drops it.
    #[cfg(any(
        test,
        all(
            target_os = "windows",
            feature = "system-context",
            feature = "mf-encoder",
            feature = "scrap-capture"
        )
    ))]
    fn stage_held(&mut self, why: &str, at_ms: u64) {
        if self.ladder.iter().filter(|s| s.held).count() < MAX_HELD_STEPS {
            self.ladder.push(Step {
                from: "capture_stage".to_string(),
                to: "capture_stage".to_string(),
                why: bounded(why),
                at_ms,
                kind: Some(CAPTURE_KIND),
                rung: false,
                held: true,
            });
        }
    }

    fn encoder_fault(&mut self, error: &str, at_ms: u64) {
        let from = self.cell.take().unwrap_or_default();
        self.step(&from, "none", error, at_ms);
        self.chroma = None;
        self.input = None;
        self.stopped = Some(Stopped {
            why: "encoder_fault",
            detail: bounded(error),
        });
    }

    /// FR-135 R4b (§6.9) — the capture moved from one backend to another, or
    /// to `none`: an arrow marked `capture`, while the session has written
    /// fewer than [`MAX_CAPTURE_RUNGS`] rungs, and the arm it moved to either
    /// way, because the arm is where the capture stands now.
    fn capture_rung(&mut self, from: &'static str, to: &'static str, why: &str, at_ms: u64) {
        self.capture_arrow(true, MAX_CAPTURE_RUNGS, from, to, why, at_ms);
        if let Some(capture) = self.capture.as_mut() {
            capture.arm = to;
        }
    }

    fn no_capture(&mut self, detail: &str) {
        self.stopped = Some(Stopped {
            why: "no_capture",
            detail: bounded(detail),
        });
    }
}

/// One session's plan: written by its pump, read by [`start`]'s emitter.
struct SessionPlan {
    started: Instant,
    plan: Mutex<Plan>,
    changed: tokio::sync::Notify,
}

impl SessionPlan {
    /// Only a real change reaches the wire. A caller may report the same thing
    /// every heartbeat.
    fn update(&self, change: impl FnOnce(&mut Plan, u64)) {
        let at_ms = self.started.elapsed().as_millis() as u64;
        let mut plan = self.plan.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = plan.clone();
        change(&mut next, at_ms);
        if next != *plan {
            next.epoch = plan.epoch + 1;
            *plan = next;
            self.changed.notify_one();
        }
    }

    /// The epoch and its payload, or `None` if it cannot be written.
    fn snapshot(&self) -> (u64, Option<String>) {
        let plan = self.plan.lock().unwrap_or_else(|e| e.into_inner());
        (plan.epoch, serde_json::to_string(&*plan).ok())
    }
}

fn registry() -> &'static DashMap<ObjectId, Arc<SessionPlan>> {
    static REG: std::sync::OnceLock<DashMap<ObjectId, Arc<SessionPlan>>> =
        std::sync::OnceLock::new();
    REG.get_or_init(DashMap::new)
}

fn with(session_id: ObjectId, change: impl FnOnce(&mut Plan, u64)) {
    // The guard ends with this statement, so `update` never holds it.
    let plan = registry().get(&session_id).map(|p| p.clone());
    if let Some(plan) = plan {
        plan.update(change);
    }
}

/// Begin this session's plan, and keep the viewer told of it until `until`.
///
/// Called before the pump is spawned, when the stash of the control channel is
/// still empty, so the first message waits in the retry below. With
/// `media_plan` on the session's old path nothing is registered, and every
/// writer here does nothing.
pub fn start(
    session_id: ObjectId,
    transport: Option<&str>,
    chosen_codec: &str,
    control_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    until: CancellationToken,
    paths: &crate::media_paths::MediaPaths,
) {
    if !paths.is_new(crate::media_paths::MediaPath::MediaPlan) {
        return;
    }
    let mut first = Plan::new(transport, chosen_codec);
    first.legacy = paths.legacy_wire();
    first.refused = paths.refused_wire();
    first.new = paths.new_wire();
    let plan = Arc::new(SessionPlan {
        started: Instant::now(),
        plan: Mutex::new(first),
        changed: tokio::sync::Notify::new(),
    });
    registry().insert(session_id, plan.clone());
    tokio::spawn(async move {
        let run = async {
            let mut told = 0;
            loop {
                let (epoch, payload) = plan.snapshot();
                if epoch == told {
                    plan.changed.notified().await;
                    continue;
                }
                let dc = control_dc.lock().await.clone();
                let delivered = match (dc, payload) {
                    (Some(dc), Some(payload)) => dc.send_text(payload).await.is_ok(),
                    _ => false,
                };
                if delivered {
                    told = epoch;
                } else {
                    tokio::select! {
                        _ = plan.changed.notified() => {}
                        _ = tokio::time::sleep(RETRY) => {}
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = until.cancelled() => {}
            _ = run => {}
        }
        registry().remove(&session_id);
    });
}

/// This session is on the RTP track. Always compiled: it is what a build without
/// a data-channel pump reaches.
pub(crate) fn on_rtp_track(session_id: ObjectId, chosen_codec: &str) {
    with(session_id, |p, at| p.on_rtp_track(chosen_codec, at));
}

/// The encoder this session runs. `failed` is what the cascade tried first.
///
/// `rate` is the frame rate it opened at, or `None` when a `fps-high` grant
/// tells the plan its rate through [`fps_answer`]. FR-135 N2: without the
/// grant nothing else writes `fps`, and an `rc.l4` record reads its
/// `target_fps` from it.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn encoder_opened(
    session_id: ObjectId,
    name: &str,
    chroma444: bool,
    rate: Option<u32>,
    capture_arm: &'static str,
    capture_gpu: bool,
    failed: &[(String, String)],
) {
    let capture = Capture {
        arm: capture_arm,
        form: if capture_gpu { "gpu" } else { "cpu" },
    };
    with(session_id, |p, at| {
        p.encoder_opened(name, chroma444, rate, capture, failed, at)
    });
}

/// The encoder's input form. Safe to call every heartbeat.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn input_form(session_id: ObjectId, gpu: bool, reason: &'static str) {
    with(session_id, |p, at| p.input_form(gpu, reason, at));
}

/// The frame-rate answer, as `rc:video-info` carries it.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn fps_answer(session_id: ObjectId, granted: u32, refused: Option<(u32, &'static str)>) {
    with(session_id, |p, at| p.fps_answer(granted, refused, at));
}

/// FR-135 R17 — the `gpu-cross` proof's state, from the trigger's thread.
/// Bounded as an error's text is, since a refusal quotes a driver.
#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )),
    allow(dead_code)
)]
pub(crate) fn gpu_cross(session_id: ObjectId, state: &str) {
    let state = bounded(state);
    with(session_id, |p, _| p.gpu_cross = Some(state));
}

/// FR-135 R17 PR 2 (§6.9) — the capture moved its frames from one form to
/// another during the session: an arrow marked `capture`. Its two writers here
/// are the SYSTEM-context DXGI arm's CPU readback
/// (`system_context::copy_readback`), `from` and `to` `map` or `copy_readback`
/// and `why` `gpu_cross:proven`, `retry`, the step refused, or
/// `gpu_cross:<why not>`; and its route across adapters (R17 PR 3,
/// `system_context::cross_adapter`), between `cross_adapter` and the arm's CPU
/// form, with `why` `gpu_cross:proven`, `retry`, `cross_adapter:<step>`, or
/// `gpu_cross:<why not>`. Bounded per session ([`MAX_CAPTURE_STEPS`]), both
/// writers together, and as an error's text is.
#[cfg(all(
    target_os = "windows",
    feature = "system-context",
    feature = "mf-encoder",
    feature = "scrap-capture"
))]
pub(crate) fn capture_step(session_id: ObjectId, from: &'static str, to: &'static str, why: &str) {
    with(session_id, |p, at| p.capture_step(from, to, why, at));
}

/// FR-167 D32 (§6.9) — a capture stage's reopen that the hold would now hold
/// (`capture::pace::dc_restage`): a `capture_stage -> capture_stage` arrow
/// marked `capture`, with `why` `d32:held_at_stage_reopen`. Bounded per
/// session on a cap of its own ([`MAX_HELD_STEPS`]), so R17's moves never
/// starve it and a full ladder never drops it.
#[cfg(all(
    target_os = "windows",
    feature = "system-context",
    feature = "mf-encoder",
    feature = "scrap-capture"
))]
pub(crate) fn stage_held(session_id: ObjectId, why: &str) {
    with(session_id, |p, at| p.stage_held(why, at));
}

/// The ladder `f` leaves in a plan registered for `session_id` with no
/// emitter: for the tests of a writer's callers (the arm's, and FR-167 D34's
/// let-go at a pump's own loop, on every build).
#[cfg(test)]
pub(crate) fn test_ladder(session_id: ObjectId, f: impl FnOnce()) -> Vec<Step> {
    let plan = Arc::new(SessionPlan {
        started: Instant::now(),
        plan: Mutex::new(Plan::new(None, "h264")),
        changed: tokio::sync::Notify::new(),
    });
    registry().insert(session_id, plan.clone());
    f();
    registry().remove(&session_id);
    let ladder = plan.plan.lock().unwrap_or_else(|e| e.into_inner());
    ladder.ladder.clone()
}

/// Nothing opened, and the pump is exiting.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn no_encoder(session_id: ObjectId, error: &str, failed: &[(String, String)]) {
    with(session_id, |p, at| p.no_encoder(error, failed, at));
}

/// FR-167 D33 (R10a) — what the RTP track's open of the session's binding
/// tried: the cell that opened, or none, and each row that did not, by its
/// cell's name, in order ([`Tried`](crate::encode::cell_table::Tried)). The rows are the attempts of R2's ladder. Called from
/// the open's blocking thread, which records no `OpenTrail`: the walk holds the
/// attempts itself.
pub(crate) fn rtp_rows_tried(
    session_id: ObjectId,
    opened: Option<&str>,
    tried: &[crate::encode::cell_table::Tried],
) {
    let failed: Vec<(String, String)> = tried
        .iter()
        .map(|t| (t.cell.to_string(), t.attempt.to_string()))
        .collect();
    with(session_id, |p, at| match opened {
        Some(cell) => p.rtp_row_opened(cell, &failed, at),
        None if failed.is_empty() => {
            p.no_encoder("the RTP track's codec has no row here now", &failed, at)
        }
        None => p.no_encoder("no row of the session's binding opened", &failed, at),
    });
}

/// FR-167 D33 row 4 (R10b) — the DataChannel dispatcher's pre-open of a
/// binding that mixes families ([`Plan::pre_open`]): `next` is the first row
/// of the family the session runs when it did not open.
pub(crate) fn pre_open(
    session_id: ObjectId,
    tried: &crate::encode::cell_table::Tried,
    next: Option<&str>,
) {
    with(session_id, |p, at| p.pre_opened(tried, next, at));
}

/// The running encoder failed past its rebuilds, and the pump is exiting.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn encoder_fault(session_id: ObjectId, error: &str) {
    with(session_id, |p, at| p.encoder_fault(error, at));
}

/// FR-135 R4b (§6.9) — a capture rung: the stage reopened its capture onto
/// another backend, or onto none. Called from the stage's thread. Its arrow is
/// marked `capture` as a form move's is ([`capture_step`]), with a cap of its
/// own ([`MAX_CAPTURE_RUNGS`]), and the plan's arm moves to `to`.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn capture_rung(session_id: ObjectId, from: &'static str, to: &'static str, why: &str) {
    with(session_id, |p, at| p.capture_rung(from, to, why, at));
}

/// FR-135 R4b — the capture stage stopped for `reason`, and the pump is
/// exiting: `no_capture`, with the FR-80 code and the backend's words.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn capture_stopped(session_id: ObjectId, reason: &crate::capture::CaptureUnavailable) {
    let detail = format!("{}: {}", reason.code.wire(), reason.detail);
    with(session_id, |p, _| p.no_capture(&detail));
}

thread_local! {
    /// The open running on this thread, while a pump wants its failures.
    static RECORDING: RefCell<Option<Vec<(String, String)>>> = const { RefCell::new(None) };
}

/// The candidates one open tried and lost, in order. The cascade drops each
/// failure on its way to the next, and keeps only the last in the error it
/// returns: on a guest that read `no vulkan device opened on this host`, with
/// three other cells tried and unnamed.
///
/// Shared, because the open runs on the blocking pool and the pump reads it
/// after. The same shape as `gpu_hint::opening_on`.
#[derive(Clone, Default, Debug)]
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) struct OpenTrail(Arc<Mutex<Vec<(String, String)>>>);

#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
impl OpenTrail {
    /// Until the guard drops, keep what [`note_candidate_failed`] says on this
    /// thread. It drops on a panic too, so an open that dies in a driver still
    /// hands back what it tried, and this pool thread stops recording.
    pub(crate) fn recording(&self) -> Recording<'_> {
        RECORDING.with(|r| *r.borrow_mut() = Some(Vec::new()));
        Recording(self)
    }

    pub(crate) fn take(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// [`OpenTrail::recording`]'s guard.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) struct Recording<'a>(&'a OpenTrail);

impl Drop for Recording<'_> {
    fn drop(&mut self) {
        let failed = RECORDING
            .with(|r| r.borrow_mut().take())
            .unwrap_or_default();
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = failed;
    }
}

/// FR-167 D33 (R10b) — run `f` with this thread's recording set aside, and
/// put it back after, on a panic too. A cell-table open notes each row it
/// tried by its cell and its attempt (`cell_table::bound::open_rows`), so the
/// FFmpeg dispatch's own note of the same failure, by encoder name, would say
/// it twice.
#[cfg_attr(
    not(any(feature = "ffmpeg-encoder", feature = "vp9-444")),
    allow(dead_code)
)]
pub(crate) fn unrecorded<T>(f: impl FnOnce() -> T) -> T {
    struct Back(Option<Vec<(String, String)>>);
    impl Drop for Back {
        fn drop(&mut self) {
            let held = self.0.take();
            RECORDING.with(|r| *r.borrow_mut() = held);
        }
    }
    let _back = Back(RECORDING.with(|r| r.borrow_mut().take()));
    f()
}

/// A candidate failed to open. Does nothing unless a pump is listening, so the
/// probe's opens and a recording's cost one thread-local read.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn note_candidate_failed(name: &str, error: &dyn std::fmt::Display) {
    RECORDING.with(|r| {
        if let Some(failed) = r.borrow_mut().as_mut() {
            failed.push((name.to_string(), error.to_string()));
        }
    });
}

/// FR-135 R8 (#5003, review M1) — the session's keys put `path` on its new
/// code, and the session could not stand on it at its start: the path leaves
/// `new` and `refused` gains `path:why`, so the viewer's half and a field read
/// see the arm the session runs. Called from the point that decides it
/// (`peer::encode_stage::refused`; VP9-444's `peer::vp9_stage::refused`,
/// #5004), beside its line. An RTP session says it in [`on_rtp_track`].
#[cfg_attr(
    not(any(feature = "ffmpeg-encoder", feature = "vp9-444")),
    allow(dead_code)
)]
pub(crate) fn path_refused(session_id: ObjectId, path: crate::media_paths::MediaPath, why: &str) {
    with(session_id, |p, _| {
        // FR-167 D33 (R10b) — a refused stage takes `cell_table` with it.
        if path == crate::media_paths::MediaPath::EncodeStage {
            p.refuse_stage(why);
        } else {
            p.refuse_path(path.wire(), why);
        }
    });
    // #5009 review m3 — and the followers that joined this session's pipeline
    // before its switch refused it (FFmpeg's switch comes well after the
    // pipeline's registration).
    if path == crate::media_paths::MediaPath::EncodeStage {
        for follower in crate::media_share::followers_of(session_id) {
            follow_leader(follower, session_id);
        }
    }
}

/// #5009 review m3 — a follower's plan names what its leader runs. A session
/// that joins a shared pipeline reaches no switch of its own, so its keys can
/// leave `encode_stage` in its `new` while its leader runs the old loop. At
/// the join (`media_share::try_join`), and again when the leader is refused
/// after it (`path_refused`), such a follower takes the leader's verdict:
/// `encode_stage` out of `new`, and `encode_stage:<the leader's why>` into
/// `refused`, or `encode_stage:leader_off` for a leader whose plan never named
/// it. A leader that names it runs the stage, or has not reached its switch
/// yet, and the follower is left as it is; so is a follower whose own keys
/// leave it out.
///
/// FR-167 D33 (R10b, the #5038 review's m1) — `cell_table` follows too. A
/// follower opens nothing of its own binding: it runs its leader's encoder.
/// So a follower refused the stage loses `cell_table` with it
/// (`cell_table:requires:encode_stage`, [`Plan::refuse_stage`]), and one whose
/// leader runs the stage without `cell_table` takes the leader's word for it
/// (`cell_table:<the leader's why>`, or `cell_table:leader_off`).
pub(crate) fn follow_leader(follower: ObjectId, leader: ObjectId) {
    let stage = crate::media_paths::MediaPath::EncodeStage.wire();
    let cell_table = crate::media_paths::MediaPath::CellTable.wire();
    let stage_off = leader_off_stage(leader, stage);
    let table_off = leader_off_stage(leader, cell_table);
    if stage_off.is_none() && table_off.is_none() {
        return;
    }
    with(follower, |p, _| {
        if let Some(why) = &stage_off
            && p.new.contains(&stage)
        {
            p.refuse_stage(why);
        }
        if let Some(why) = &table_off
            && p.new.contains(&cell_table)
        {
            p.refuse_path(cell_table, why);
        }
    });
}

/// The leader's word for not running `wire`: its own reason when it was
/// refused, [`LEADER_OFF`] when its plan never named it. `None` while it
/// names it, or with no plan of its own.
fn leader_off_stage(leader: ObjectId, wire: &str) -> Option<String> {
    let plan = registry().get(&leader).map(|p| p.clone())?;
    let plan = plan.plan.lock().unwrap_or_else(|e| e.into_inner());
    let prefix = format!("{wire}:");
    if let Some(why) = plan.refused.iter().find_map(|r| r.strip_prefix(&prefix)) {
        return Some(why.to_string());
    }
    (!plan.new.contains(&wire)).then(|| LEADER_OFF.to_string())
}

/// #5009 review m3 — `refused`'s reason for a follower whose leader's plan
/// never named `encode_stage` (its keys did not, as a config change between
/// the two sessions' starts can leave them).
const LEADER_OFF: &str = "leader_off";

/// FR-167 D33 (R10b) — `refused`'s reason for `cell_table` on a DataChannel
/// session that does not run the encode stage, whose opener is the binding's
/// one open.
const REQUIRES_STAGE: &str = "requires:encode_stage";

/// FR-135 R8 part 2 (#5004, #5008 review P2-9) — `refused`'s reason for an
/// RTP session that its keys put on `encode_stage`: the stage runs only the
/// data-channel pumps.
const RTP_TRACK: &str = "rtp_track";

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> Plan {
        Plan::new(Some("data-channel-h264"), "h264")
    }

    fn cap() -> Capture {
        Capture {
            arm: "dxgi",
            form: "cpu",
        }
    }

    fn failed(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|n| (n.to_string(), format!("{n} would not open")))
            .collect()
    }

    /// The wire is a contract with viewers in the field: the first message has
    /// only what is known, and nothing absent is spelled `null`.
    #[test]
    fn the_start_of_a_plan_says_only_what_it_knows() {
        assert_eq!(
            serde_json::to_string(&plan()).unwrap(),
            r#"{"t":"rc:media-plan","epoch":1,"transport":"data-channel-h264","codec":"h264","ladder":[]}"#
        );
    }

    /// `chosen_codec` is the RTP track's pick. On a data-channel session it can
    /// name another codec, and the plan must say the one the transport carries.
    #[test]
    fn a_data_channel_names_its_own_codec_and_rtp_keeps_the_pick() {
        for (transport, codec) in [
            ("data-channel-hevc", "h265"),
            ("data-channel-av1", "av1"),
            ("data-channel-h264", "h264"),
            ("data-channel-vp9-444", "vp9"),
        ] {
            let p = Plan::new(Some(transport), "av1-not-this");
            assert_eq!((p.transport.as_str(), p.codec.as_str()), (transport, codec));
        }
        let p = Plan::new(None, "av1");
        assert_eq!((p.transport.as_str(), p.codec.as_str()), ("webrtc", "av1"));
    }

    /// A data channel whose pump is not there falls to the track. The plan says
    /// so, or the page goes on decoding a channel nothing will arrive on.
    #[test]
    fn a_session_that_fell_to_the_track_says_so_and_one_on_it_says_nothing() {
        let mut p = Plan::new(Some("data-channel-hevc"), "h264");
        p.on_rtp_track("h264", 5);
        assert_eq!((p.transport.as_str(), p.codec.as_str()), ("webrtc", "h264"));
        assert_eq!(p.ladder.len(), 1);
        assert_eq!(p.ladder[0].from, "data-channel-hevc");
        assert_eq!(p.ladder[0].to, "webrtc");

        let mut p = Plan::new(None, "h264");
        p.on_rtp_track("h264", 5);
        assert!(p.ladder.is_empty());
    }

    /// §7.5: the next hardware cell is an arrow, with the reason the one before
    /// it lost, and the winner is the end of the last arrow.
    #[test]
    fn the_next_cell_is_an_arrow_with_the_reason_the_last_one_lost() {
        let mut p = plan();
        p.encoder_opened(
            "h264_qsv",
            false,
            None,
            cap(),
            &failed(&["h264_nvenc", "h264_amf"]),
            40,
        );
        assert_eq!(p.cell.as_deref(), Some("h264_qsv:yuv420"));
        assert_eq!(p.chroma, Some("yuv420"));
        let arrows: Vec<_> = p
            .ladder
            .iter()
            .map(|s| (s.from.as_str(), s.to.as_str(), s.why.as_str(), s.at_ms))
            .collect();
        assert_eq!(
            arrows,
            [
                ("h264_nvenc", "h264_amf", "h264_nvenc would not open", 40),
                ("h264_amf", "h264_qsv", "h264_amf would not open", 40),
            ]
        );
    }

    /// The black page's reason. Every cell tried is on the ladder, the last one
    /// goes to `none`, and `stopped` carries the words the host's log has.
    #[test]
    fn nothing_opening_says_stopped_and_names_every_cell_it_tried() {
        let mut p = plan();
        p.no_encoder(
            "no vulkan device opened on this host",
            &failed(&["h264_nvenc", "h264_vulkan"]),
            7,
        );
        let s = p.stopped.as_ref().expect("stopped");
        assert_eq!(s.why, "no_encoder");
        assert_eq!(s.detail, "no vulkan device opened on this host");
        assert_eq!(p.ladder[1].from, "h264_vulkan");
        assert_eq!(p.ladder[1].to, "none");
        assert!(p.cell.is_none());
        let json = serde_json::to_string(&p).unwrap();
        assert!(
            json.contains(r#""stopped":{"why":"no_encoder","detail":"#),
            "{json}"
        );
    }

    /// FR-167 D33 (R10a) — an RTP session with `cell_table` on: the rows its
    /// open walked are the ladder's arrows, by cell, to the one that opened; a
    /// later open of another row is a rebuild; none opened says `stopped`.
    #[test]
    fn an_rtp_open_of_the_binding_names_each_row_it_tried() {
        let mut p = Plan::new(None, "h265");
        p.rtp_row_opened(
            "hevc_nvenc:yuv420",
            &failed(&["hevc_qsv:yuv420", "hevc_amf:yuv420"]),
            3,
        );
        let arrows: Vec<_> = p
            .ladder
            .iter()
            .map(|s| (s.from.as_str(), s.to.as_str()))
            .collect();
        assert_eq!(
            arrows,
            [
                ("hevc_qsv:yuv420", "hevc_amf:yuv420"),
                ("hevc_amf:yuv420", "hevc_nvenc:yuv420"),
            ]
        );
        assert_eq!(p.cell.as_deref(), Some("hevc_nvenc:yuv420"));
        assert_eq!(p.chroma, Some("yuv420"));
        assert!(
            p.capture.is_none() && p.fps.is_none(),
            "the RTP pump names neither"
        );

        p.rtp_row_opened("hevc_vaapi:yuv420", &[], 9);
        let last = p.ladder.last().unwrap();
        assert_eq!(
            (last.from.as_str(), last.to.as_str(), last.why.as_str()),
            ("hevc_nvenc:yuv420", "hevc_vaapi:yuv420", "rebuild")
        );

        let mut none = Plan::new(None, "h264");
        none.no_encoder(
            "no row of the session's binding opened",
            &failed(&["h264_openh264:yuv420"]),
            4,
        );
        assert_eq!(none.stopped.as_ref().map(|s| s.why), Some("no_encoder"));
        assert_eq!(none.ladder[0].to, "none");
    }

    /// FR-167 D33 (R10b) — a note made under `unrecorded` is set aside, and
    /// the recording goes on after it, as it was.
    #[test]
    fn an_unrecorded_note_is_set_aside_and_the_recording_goes_on() {
        let trail = OpenTrail::default();
        {
            let _recording = trail.recording();
            note_candidate_failed("hevc_qsv:yuv420", &"refused: first");
            unrecorded(|| note_candidate_failed("hevc_qsv", &"the dispatch's own"));
            note_candidate_failed("hevc_nvenc:yuv420", &"refused: second");
        }
        let names: Vec<String> = trail.take().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["hevc_qsv:yuv420", "hevc_nvenc:yuv420"]);
    }

    /// FR-167 D33 (R10b) — the dispatcher's pre-open is the plan's `pre_open`
    /// either way, and an arrow to the family the session runs only when it did
    /// not open. A cell-table row's arrow carries its attempt's kind (n4); a
    /// cascade's candidate, named by its encoder, carries none, as before.
    #[test]
    fn a_pre_open_and_a_rows_kind_reach_the_plan() {
        use crate::encode::cell_table::{Attempt, Tried};
        let mut opened = Plan::new(Some("data-channel-vp9-444"), "vp9");
        opened.pre_opened(
            &Tried {
                cell: "vp9_qsv:yuv420",
                attempt: Attempt::Opened { hw: true },
            },
            Some("vp9_libvpx:yuv444"),
            1,
        );
        assert_eq!(opened.pre_open.as_deref(), Some("opened:vp9_qsv:yuv420"));
        assert!(
            opened.ladder.is_empty(),
            "a pre-open that opened moves nothing"
        );

        let mut fell = Plan::new(Some("data-channel-vp9-444"), "vp9");
        fell.pre_opened(
            &Tried {
                cell: "vp9_qsv:yuv420",
                attempt: Attempt::Refused {
                    error: "no device".into(),
                },
            },
            Some("vp9_libvpx:yuv444"),
            2,
        );
        assert_eq!(fell.pre_open.as_deref(), Some("refused:vp9_qsv:yuv420"));
        let s = &fell.ladder[0];
        assert_eq!(
            (s.from.as_str(), s.to.as_str(), s.kind),
            ("vp9_qsv:yuv420", "vp9_libvpx:yuv444", Some("refused"))
        );
        assert_eq!(s.why, "pre-open refused: no device");
        let json = serde_json::to_string(&fell).unwrap();
        assert!(
            json.contains(r#""pre_open":"refused:vp9_qsv:yuv420""#),
            "{json}"
        );
        let plain = serde_json::to_string(&Plan::new(None, "h264")).unwrap();
        assert!(!plain.contains("pre_open"), "{plain}");

        let mut rows = Plan::new(Some("data-channel-hevc"), "h265");
        rows.encoder_opened(
            "hevc_amf",
            false,
            None,
            cap(),
            &[
                (
                    "hevc_qsv:yuv420".to_string(),
                    Attempt::Denied {
                        list: "encoder_cells_deny",
                    }
                    .to_string(),
                ),
                (
                    "hevc_nvenc:yuv420".to_string(),
                    Attempt::Unproven.to_string(),
                ),
                (
                    "hevc_vaapi".to_string(),
                    "refused: a cascade's own words".to_string(),
                ),
            ],
            3,
        );
        let kinds: Vec<_> = rows.ladder.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, [Some("denied"), Some("unproven"), None]);
    }

    /// An exit after frames names the cell it left.
    #[test]
    fn a_running_encoder_that_fails_past_its_rebuilds_says_which() {
        let mut p = plan();
        p.encoder_opened("h264_qsv", false, None, cap(), &[], 1);
        p.input_form(false, "switch_off", 2);
        p.encoder_fault("the driver went away", 900);
        assert_eq!(p.stopped.as_ref().unwrap().why, "encoder_fault");
        let last = p.ladder.last().unwrap();
        assert_eq!(last.from, "h264_qsv:yuv420");
        assert_eq!(last.to, "none");
        assert_eq!(last.at_ms, 900);
        assert!(p.cell.is_none());
        assert!(p.input.is_none());
    }

    /// FR-135 R4b (§6.9) — a capture rung is one arrow, marked `capture` as a
    /// form move's is, and the plan's capture is the one it moved to; a form
    /// move after it moves no arm. A stage that found no capture stops the plan
    /// with its own word, which the viewer shows as it came.
    #[test]
    fn a_capture_rung_is_one_arrow_and_no_capture_stops_the_plan() {
        let mut p = plan();
        p.encoder_opened("h264_qsv", false, None, cap(), &[], 1);
        let steps = p.ladder.len();
        p.capture_rung("dxgi", "scrap", "the duplication was lost", 500);
        assert_eq!(p.ladder.len(), steps + 1);
        let last = p.ladder.last().unwrap();
        assert_eq!((last.from.as_str(), last.to.as_str()), ("dxgi", "scrap"));
        assert_eq!(last.why, "the duplication was lost");
        assert_eq!(last.kind, Some("capture"));
        assert_eq!(p.capture.as_ref().unwrap().arm, "scrap");
        p.capture_step("map", "copy_readback", "gpu_cross:proven", 600);
        assert_eq!(p.ladder.len(), steps + 2);
        assert_eq!(p.capture.as_ref().unwrap().arm, "scrap", "a form is no arm");
        p.capture_rung("scrap", "none", "no display", 900);
        p.no_capture("no_display: no display");
        let stopped = p.stopped.as_ref().unwrap();
        assert_eq!(stopped.why, "no_capture");
        assert_eq!(stopped.detail, "no_display: no display");
    }

    /// A later open succeeds: the old reason must not stay on the page.
    #[test]
    fn an_encoder_that_opens_clears_a_stop() {
        let mut p = plan();
        p.no_encoder("busy", &[], 1);
        p.encoder_opened("h264_qsv", false, None, cap(), &[], 2);
        assert!(p.stopped.is_none());
    }

    /// A rebuild that lands on another cell is an arrow. The same cell again,
    /// which every dims change is, is not.
    #[test]
    fn a_rebuild_is_an_arrow_only_when_the_cell_moved() {
        let mut p = plan();
        p.encoder_opened("h264_nvenc", false, None, cap(), &[], 1);
        p.encoder_opened("h264_nvenc", false, None, cap(), &[], 2);
        assert!(p.ladder.is_empty());
        p.encoder_opened("h264_qsv", false, None, cap(), &[], 3);
        assert_eq!(p.ladder[0].from, "h264_nvenc:yuv420");
        assert_eq!(p.ladder[0].to, "h264_qsv:yuv420");
    }

    /// §7.5: GPU form to CPU form with its reason. A session that never had a
    /// GPU form to lose has no arrow: `switch_off` is an `off` host's,
    /// `default_off` (FR-132 P2) a host's that left the switch unset, and
    /// `no_gpu_cell` a cell's with no GPU form at all.
    #[test]
    fn a_fall_to_the_cpu_form_is_an_arrow_and_where_it_stands_is_not() {
        for reason in ["switch_off", "default_off", "no_gpu_cell"] {
            let mut p = plan();
            p.input_form(false, reason, 1);
            assert!(p.ladder.is_empty(), "{reason}");
            assert_eq!(p.input.as_ref().unwrap().reason, reason);
        }
        for reason in [
            "cpu_frames",
            "denied",
            "unproven",
            "adapter_mismatch",
            "open_failed",
        ] {
            let mut p = plan();
            p.input_form(false, reason, 1);
            assert_eq!(p.ladder.len(), 1, "{reason}");
            assert_eq!(p.ladder[0].why, reason);
        }
        // Mid-session: a GPU form lost, for any reason, and back.
        let mut p = plan();
        p.input_form(true, "", 1);
        assert!(p.ladder.is_empty());
        p.input_form(false, "cpu_frames", 2);
        p.input_form(false, "cpu_frames", 3);
        assert_eq!(p.ladder.len(), 1);
        p.input_form(true, "", 4);
        assert_eq!(p.ladder[1].from, "cpu");
        assert_eq!(p.ladder[1].to, "gpu");
    }

    /// §7.5: asked to granted. The same refusal told again is one arrow, and a
    /// granted ask none.
    #[test]
    fn a_refused_ask_is_one_arrow_with_its_reason() {
        let mut p = plan();
        p.fps_answer(60, None, 1);
        assert!(p.ladder.is_empty());
        assert_eq!(p.fps.as_ref().unwrap().asked, None);
        p.fps_answer(120, Some((144, "refresh")), 2);
        p.fps_answer(120, Some((144, "refresh")), 3);
        assert_eq!(p.ladder.len(), 1);
        assert_eq!(p.ladder[0].from, "144 fps");
        assert_eq!(p.ladder[0].to, "120 fps");
        assert_eq!(p.ladder[0].why, "refresh");
        let f = p.fps.as_ref().unwrap();
        assert_eq!(
            (f.asked, f.granted, f.reason),
            (Some(144), 120, Some("refresh"))
        );
        // Another reason for the same pair is news.
        p.fps_answer(120, Some((144, "pipe")), 4);
        assert_eq!(p.ladder.len(), 2);
    }

    /// FR-167 AC25 — a grant the viewer's screen took back is said on the wire
    /// twice, in the rate and as an arrow, in the word the page reads.
    #[test]
    fn a_grant_the_viewers_screen_took_back_is_in_the_plan() {
        use crate::encode::frame_rate::Reason;
        let mut p = plan();
        p.fps_answer(144, None, 1);
        p.fps_answer(60, Some((144, Reason::ViewerRefresh.wire())), 2);
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(
            v["fps"],
            serde_json::json!({ "asked": 144, "granted": 60, "reason": "viewer_refresh" })
        );
        let step = &v["ladder"][0];
        assert_eq!(step["from"], "144 fps");
        assert_eq!(step["to"], "60 fps");
        assert_eq!(step["why"], "viewer_refresh");
    }

    /// FR-135 N2 — without `fps-high` nothing else writes `fps`, so an open
    /// names the rate it opened at: `granted` alone, where the session stands,
    /// with no arrow. An `rc.l4` record reads its `target_fps` from it.
    #[test]
    fn an_open_without_a_grant_names_the_rate_it_opened_at() {
        let mut p = plan();
        p.encoder_opened("h264_qsv", false, Some(60), cap(), &[], 1);
        let f = p.fps.as_ref().expect("fps");
        assert_eq!((f.asked, f.granted, f.reason), (None, 60, None));
        assert!(p.ladder.is_empty());
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains(r#""fps":{"granted":60}"#), "{json}");
    }

    /// A persisted transport flip reopens at the new profile's rate. The plan
    /// follows it, and a rate the viewer never asked to change is no arrow.
    #[test]
    fn a_rebuild_at_a_new_rate_moves_it_with_no_arrow() {
        let mut p = plan();
        p.encoder_opened("h264_qsv", false, Some(60), cap(), &[], 1);
        p.encoder_opened("h264_qsv", false, Some(30), cap(), &[], 2);
        let f = p.fps.as_ref().expect("fps");
        assert_eq!((f.asked, f.granted, f.reason), (None, 30, None));
        assert!(p.ladder.is_empty());
    }

    /// While a grant runs it is the only writer: its open says `None`, and the
    /// answer it told, a refusal included, stays.
    #[test]
    fn an_open_during_a_grant_keeps_the_grants_answer() {
        let mut p = plan();
        p.fps_answer(120, Some((144, "refresh")), 1);
        p.encoder_opened("h264_qsv", false, None, cap(), &[], 2);
        let f = p.fps.as_ref().expect("fps");
        assert_eq!(
            (f.asked, f.granted, f.reason),
            (Some(144), 120, Some("refresh"))
        );
        assert_eq!(p.ladder.len(), 1);
    }

    /// A backend's words on a page: one line, bounded, whatever it wrote.
    #[test]
    fn a_backends_words_are_one_bounded_line() {
        let mut p = plan();
        p.no_encoder(&format!("line one\nline two\t{}", "x".repeat(400)), &[], 1);
        let d = &p.stopped.as_ref().unwrap().detail;
        assert_eq!(d.chars().count(), MAX_WHY);
        assert!(d.starts_with("line one line two "));
    }

    /// FR-135 R17 PR 2, red first: a readback refused at every retry, ten
    /// rounds, writes four capture arrows, and leaves the rest of the ladder to
    /// the session's other steps.
    #[test]
    fn a_readback_refused_at_every_retry_writes_four_ladder_entries() {
        let mut p = plan();
        p.capture_step("copy_readback", "map", "fence_late", 0);
        for round in 1..10u64 {
            p.capture_step("map", "copy_readback", "retry", round * 60_000);
            p.capture_step("copy_readback", "map", "fence_late", round * 60_000);
        }
        assert_eq!(MAX_CAPTURE_STEPS, 4);
        assert_eq!(p.ladder.len(), 4, "{:?}", p.ladder);
        assert_eq!(
            (p.ladder[0].from.as_str(), p.ladder[0].to.as_str()),
            ("copy_readback", "map")
        );
        assert_eq!(p.ladder[1].why, "retry");
        assert!(p.ladder.iter().all(|s| s.kind == Some("capture")));
        p.step("hevc_nvenc:yuv420", "h264_nvenc:yuv420", "rebuild", 600_001);
        assert_eq!(p.ladder.len(), 5, "the cap is the capture's alone");
    }

    /// FR-135 R17 PR 2, red first: a capture arrow says `"kind":"capture"` on
    /// the wire, so a viewer can leave it out of the cells it names, and every
    /// other arrow says nothing new. FR-135 R4b: a rung's arrow says the same,
    /// and which writer wrote it never reaches the wire.
    #[test]
    fn a_capture_arrow_is_marked_and_an_encoder_arrow_is_as_before() {
        let mut p = plan();
        p.step("hevc_nvenc:yuv420", "h264_nvenc:yuv420", "rebuild", 1);
        p.capture_step("map", "copy_readback", "gpu_cross:proven", 2);
        p.capture_rung("dxgi-direct", "gdi", "in place", 3);
        let json = serde_json::to_value(&p).unwrap();
        let ladder = json["ladder"].as_array().unwrap();
        assert_eq!(
            serde_json::to_string(&ladder[0]).unwrap(),
            r#"{"from":"hevc_nvenc:yuv420","to":"h264_nvenc:yuv420","why":"rebuild","at_ms":1}"#
        );
        assert_eq!(
            serde_json::to_string(&ladder[1]).unwrap(),
            r#"{"from":"map","to":"copy_readback","why":"gpu_cross:proven","at_ms":2,"kind":"capture"}"#
        );
        assert_eq!(
            serde_json::to_string(&ladder[2]).unwrap(),
            r#"{"from":"dxgi-direct","to":"gdi","why":"in place","at_ms":3,"kind":"capture"}"#
        );
    }

    /// FR-135 R4b with R17 PR 2, red first: each writer of capture arrows has a
    /// cap of its own. A readback refused at every retry spends its four and no
    /// rung's, rungs that flap spend theirs, and neither fills the ladder: an
    /// encoder's step still lands. The arm follows every rung, past the cap too,
    /// and never names a form.
    #[test]
    fn readback_moves_never_starve_a_rung_and_neither_writer_fills_the_ladder() {
        let mut p = plan();
        p.encoder_opened("h264_qsv", false, None, cap(), &[], 1);
        for round in 0..10u64 {
            p.capture_step("map", "copy_readback", "retry", round * 60_000);
            p.capture_step("copy_readback", "map", "fence_late", round * 60_000);
        }
        assert_eq!(p.ladder.len(), MAX_CAPTURE_STEPS);
        assert_eq!(p.capture.as_ref().unwrap().arm, "dxgi", "a form is no arm");
        p.capture_rung("dxgi", "scrap", "the duplication was lost", 600_000);
        assert_eq!(
            p.ladder.len(),
            MAX_CAPTURE_STEPS + 1,
            "the moves took no rung's"
        );
        assert_eq!(p.capture.as_ref().unwrap().arm, "scrap");
        // Ten more rungs flap between the two; the last lands on `scrap`.
        for flap in 1..=10u64 {
            let (from, to) = if flap % 2 == 1 {
                ("scrap", "dxgi")
            } else {
                ("dxgi", "scrap")
            };
            p.capture_rung(from, to, "the duplication was lost", 600_000 + flap);
        }
        let rungs: Vec<&Step> = p.ladder.iter().filter(|s| s.rung).collect();
        assert_eq!(MAX_CAPTURE_RUNGS, 4);
        assert_eq!(rungs.len(), MAX_CAPTURE_RUNGS, "{:?}", p.ladder);
        assert!(rungs.iter().all(|s| s.kind == Some("capture")));
        assert_eq!(rungs[3].to, "dxgi", "the ladder keeps the first four rungs");
        assert_eq!(
            p.capture.as_ref().unwrap().arm,
            "scrap",
            "the arm is the last rung's"
        );
        assert_eq!(p.ladder.len(), MAX_CAPTURE_STEPS + MAX_CAPTURE_RUNGS);
        p.step("h264_qsv:yuv420", "h264_nvenc:yuv420", "rebuild", 700_000);
        assert_eq!(p.ladder.len(), MAX_CAPTURE_STEPS + MAX_CAPTURE_RUNGS + 1);
        assert!(p.ladder.len() < MAX_LADDER);
    }

    /// FR-167 D32 (W-19's review of #5027, m2): a stage reopen the hold would
    /// hold writes its arrow on a cap of its own. R17's moves at their cap do
    /// not starve it, a full ladder does not drop it, a stage that keeps
    /// reopening held writes four, and none of them takes a move's slot.
    #[test]
    fn a_stage_held_arrow_has_a_cap_of_its_own() {
        const HELD: &str = "d32:held_at_stage_reopen";
        let mut p = Plan::new(None, "h264");
        for round in 0..5u64 {
            p.capture_step("map", "copy_readback", "retry", round);
        }
        assert_eq!(
            p.ladder.len(),
            MAX_CAPTURE_STEPS,
            "R17's moves are at their cap"
        );
        p.stage_held(HELD, 10);
        assert_eq!(
            p.ladder.len(),
            MAX_CAPTURE_STEPS + 1,
            "R17's moves do not starve it"
        );
        let held = p.ladder.last().unwrap();
        assert_eq!(
            (
                held.from.as_str(),
                held.to.as_str(),
                held.why.as_str(),
                held.kind
            ),
            ("capture_stage", "capture_stage", HELD, Some("capture"))
        );
        assert_eq!(
            serde_json::to_string(held).unwrap(),
            r#"{"from":"capture_stage","to":"capture_stage","why":"d32:held_at_stage_reopen","at_ms":10,"kind":"capture"}"#,
            "which cap it is on never reaches the wire"
        );
        while p.ladder.len() < MAX_LADDER {
            p.step("a", "b", "rebuild", 20);
        }
        p.stage_held(HELD, 30);
        assert_eq!(
            p.ladder.len(),
            MAX_LADDER + 1,
            "a full ladder does not drop it"
        );
        for at in 40..45u64 {
            p.stage_held(HELD, at);
        }
        assert_eq!(MAX_HELD_STEPS, 4);
        assert_eq!(p.ladder.iter().filter(|s| s.held).count(), MAX_HELD_STEPS);
        assert_eq!(p.ladder.len(), MAX_LADDER + MAX_HELD_STEPS - 1);
        let moves = p
            .ladder
            .iter()
            .filter(|s| s.kind == Some(CAPTURE_KIND) && !s.rung && !s.held)
            .count();
        assert_eq!(moves, MAX_CAPTURE_STEPS, "no held arrow took a move's slot");
    }

    /// A session that keeps rebuilding must not grow a control message.
    #[test]
    fn the_ladder_is_bounded() {
        let mut p = plan();
        for i in 0..200 {
            p.step("a", "b", "c", i);
        }
        assert_eq!(p.ladder.len(), MAX_LADDER);
    }

    /// Only a real change reaches the wire, because a heartbeat reports the
    /// input form every window and each message costs a viewer a re-render.
    #[test]
    fn the_same_report_again_does_not_raise_the_epoch() {
        let s = SessionPlan {
            started: Instant::now(),
            plan: Mutex::new(plan()),
            changed: tokio::sync::Notify::new(),
        };
        s.update(|p, at| p.input_form(false, "switch_off", at));
        assert_eq!(s.snapshot().0, 2);
        s.update(|p, at| p.input_form(false, "switch_off", at));
        s.update(|p, at| p.input_form(false, "switch_off", at));
        assert_eq!(s.snapshot().0, 2);
        s.update(|p, at| p.fps_answer(60, None, at));
        assert_eq!(s.snapshot().0, 3);
    }

    /// The first open, rate and all, is one change. An open at the same cell
    /// and rate again, which every dims rebuild is, raises nothing, and a new
    /// rate raises it once.
    #[test]
    fn the_same_open_again_does_not_raise_the_epoch() {
        let s = SessionPlan {
            started: Instant::now(),
            plan: Mutex::new(plan()),
            changed: tokio::sync::Notify::new(),
        };
        s.update(|p, at| p.encoder_opened("h264_qsv", false, Some(60), cap(), &[], at));
        assert_eq!(s.snapshot().0, 2);
        s.update(|p, at| p.encoder_opened("h264_qsv", false, Some(60), cap(), &[], at));
        s.update(|p, at| p.encoder_opened("h264_qsv", false, Some(60), cap(), &[], at));
        assert_eq!(s.snapshot().0, 2);
        s.update(|p, at| p.encoder_opened("h264_qsv", false, Some(30), cap(), &[], at));
        assert_eq!(s.snapshot().0, 3);
    }

    /// The writers' side of the registry: a session the switch left out has no
    /// plan, and a pump's report on it does nothing rather than start one.
    #[test]
    fn a_report_on_a_session_with_no_plan_does_nothing() {
        let id = ObjectId::new();
        fps_answer(id, 60, None);
        no_encoder(id, "x", &[]);
        gpu_cross(id, "running");
        assert!(registry().get(&id).is_none());
    }

    /// FR-135 R17: the `gpu-cross` state is one more field, absent until the
    /// trigger writes it, bounded, and a change only when it changes.
    #[test]
    fn the_gpu_cross_state_is_a_field_of_its_own() {
        let s = SessionPlan {
            started: Instant::now(),
            plan: Mutex::new(plan()),
            changed: tokio::sync::Notify::new(),
        };
        assert!(!s.snapshot().1.unwrap().contains("gpu_cross"));
        s.update(|p, _| p.gpu_cross = Some("running".into()));
        let (epoch, payload) = s.snapshot();
        assert_eq!(epoch, 2);
        let v: serde_json::Value = serde_json::from_str(&payload.unwrap()).unwrap();
        assert_eq!(v["gpu_cross"], "running");
        s.update(|p, _| p.gpu_cross = Some("running".into()));
        assert_eq!(s.snapshot().0, 2, "the same state again is no change");
        s.update(|p, _| p.gpu_cross = Some(bounded(&"x".repeat(500))));
        let (_, payload) = s.snapshot();
        let v: serde_json::Value = serde_json::from_str(&payload.unwrap()).unwrap();
        assert_eq!(v["gpu_cross"].as_str().unwrap().len(), MAX_WHY);
    }

    /// The trail: what failed on this thread during the open, and only that.
    #[test]
    fn the_trail_keeps_what_failed_during_its_own_open() {
        let e = anyhow::anyhow!("the first one");
        // Nobody is listening: a probe's open costs nothing and leaves nothing.
        note_candidate_failed("h264_nvenc", &e);
        let trail = OpenTrail::default();
        {
            let _recording = trail.recording();
            note_candidate_failed("h264_qsv", &e);
            note_candidate_failed("h264_amf", &"the second");
        }
        assert_eq!(
            trail.take(),
            [
                ("h264_qsv".to_string(), "the first one".to_string()),
                ("h264_amf".to_string(), "the second".to_string()),
            ]
        );
        assert!(trail.take().is_empty());
        // The open is over, so this thread is not recording any more.
        note_candidate_failed("h264_vulkan", &e);
        assert!(trail.take().is_empty());
    }

    /// An open that panics still hands back what it tried, and stops recording.
    #[test]
    fn the_trail_survives_a_panicking_open() {
        let trail = OpenTrail::default();
        let t = trail.clone();
        let hit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _recording = t.recording();
            note_candidate_failed("h264_qsv", &"before the panic");
            panic!("inside the driver");
        }));
        assert!(hit.is_err());
        assert_eq!(trail.take().len(), 1);
        note_candidate_failed("h264_amf", &"after");
        assert!(trail.take().is_empty());
    }

    /// On by default. Its off is read on a guest and not here: this switch gates
    /// a verb, and `the_daemon_assigns_every_config_list` compares two reads of
    /// the verb list on another test thread.
    #[test]
    fn the_switch_is_on_by_default() {
        let _saved = tunnel_core::env::test_env::Saved::cleared("MEDIA_PLAN");
        assert!(enabled());
    }

    /// A plan lives as long as its session: no channel ever opened here, so the
    /// emitter is still in its retry when the session ends, and it must go.
    #[tokio::test]
    async fn a_session_that_ends_leaves_no_plan_behind() {
        let id = ObjectId::new();
        let end = CancellationToken::new();
        start(
            id,
            Some("data-channel-h264"),
            "h264",
            Arc::new(tokio::sync::Mutex::new(None)),
            end.clone(),
            &crate::media_paths::MediaPaths::default(),
        );
        assert!(registry().get(&id).is_some());
        fps_answer(id, 60, None);
        end.cancel();
        for _ in 0..200 {
            if registry().get(&id).is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the plan outlived its session");
    }

    /// FR-135 §7.1 — `media_plan` on the session's old path registers no plan,
    /// so no writer reaches a viewer; and a plan that does start names the
    /// paths the keys sent back, and what they refused, with no fields at all
    /// when no key spoke.
    #[tokio::test]
    async fn the_keys_switch_the_plan_off_and_are_named_in_it() {
        use crate::media_paths::{MediaPath, parse, resolve};
        let off = resolve(&parse(Some("media_plan")), &parse(None));
        let id = ObjectId::new();
        let end = CancellationToken::new();
        let dc = Arc::new(tokio::sync::Mutex::new(None));
        start(
            id,
            Some("data-channel-h264"),
            "h264",
            dc.clone(),
            end.clone(),
            &off,
        );
        assert!(registry().get(&id).is_none(), "no plan on the old path");

        let keyed = resolve(&parse(Some("capture_stage")), &parse(Some("encode_stage")));
        assert!(keyed.is_new(MediaPath::MediaPlan));
        let id = ObjectId::new();
        start(
            id,
            Some("data-channel-h264"),
            "h264",
            dc.clone(),
            end.clone(),
            &keyed,
        );
        let (_, payload) = registry().get(&id).expect("a plan").snapshot();
        let v: serde_json::Value = serde_json::from_str(&payload.expect("a payload")).unwrap();
        assert_eq!(
            v["legacy"],
            serde_json::json!([
                "capture_stage",
                "encode_stage",
                "cell_table",
                "rtp_sink",
                "one_clock",
                "high_refresh"
            ])
        );
        assert_eq!(v["refused"], serde_json::json!(["encode_stage:legacy"]));
        assert_eq!(
            v["new"],
            serde_json::json!(["stats", "media_plan", "dc_packet"]),
            "FR-167 #4995 and D36 (#5043): what runs on new code, the defaults here"
        );

        let id = ObjectId::new();
        start(
            id,
            Some("data-channel-h264"),
            "h264",
            dc.clone(),
            end.clone(),
            &crate::media_paths::MediaPaths::default(),
        );
        let (_, payload) = registry().get(&id).expect("a plan").snapshot();
        let v: serde_json::Value = serde_json::from_str(&payload.expect("a payload")).unwrap();
        assert!(
            v.get("legacy").is_none() && v.get("refused").is_none(),
            "{v}"
        );
        assert!(
            !v["new"]
                .as_array()
                .expect("the defaults")
                .contains(&serde_json::json!("high_refresh")),
            "{v}"
        );

        // FR-167 #4995 — a session whose canary turned `high_refresh` on, with
        // the three paths it stands on, is told so, which is what R12's viewer
        // half follows. FR-167 D34: the entry brought `one_clock`, which `new`
        // names too.
        let on = crate::media_paths::resolve(
            &parse(None),
            &parse(Some("capture_wait,capture_stage,dc_sink,high_refresh")),
        );
        assert!(on.is_new(MediaPath::HighRefresh));
        let id = ObjectId::new();
        start(id, Some("data-channel-h264"), "h264", dc, end.clone(), &on);
        let (_, payload) = registry().get(&id).expect("a plan").snapshot();
        let v: serde_json::Value = serde_json::from_str(&payload.expect("a payload")).unwrap();
        assert_eq!(
            v["new"],
            serde_json::json!([
                "stats",
                "media_plan",
                "capture_wait",
                "capture_stage",
                "dc_sink",
                "one_clock",
                "high_refresh",
                "dc_packet"
            ])
        );
        end.cancel();
    }

    /// FR-135 R8 (#5003, review M1) — a session whose canary names
    /// `encode_stage` with the three paths below it, under `bg_rebuild=0`,
    /// reads `refused: ["encode_stage:requires:bg_rebuild"]` and no
    /// `encode_stage` in `new`, and the pump's switch hands it to the old
    /// loop: the one call that decides it writes the plan, and nothing in the
    /// switch's refused arm returns before the loop.
    #[tokio::test]
    async fn a_session_refused_encode_stage_reads_refused_and_runs_the_old_loop() {
        use crate::media_paths::{MediaPath, encode_stage_refusal, parse, resolve};
        let paths = resolve(
            &parse(None),
            &parse(Some("capture_wait,capture_stage,dc_sink,encode_stage")),
        );
        assert!(paths.is_new(MediaPath::EncodeStage), "this build has it");
        let id = ObjectId::new();
        let end = CancellationToken::new();
        let dc = Arc::new(tokio::sync::Mutex::new(None));
        start(
            id,
            Some("data-channel-h264"),
            "h264",
            dc,
            end.clone(),
            &paths,
        );
        let read = |id| {
            let (_, payload) = registry().get(&id).expect("a plan").snapshot();
            serde_json::from_str::<serde_json::Value>(&payload.expect("a payload")).unwrap()
        };
        assert!(
            read(id)["new"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("encode_stage"))
        );

        // `bg_rebuild=0`: the capture stage and the sink are there.
        let why = encode_stage_refusal(true, false, true).expect("refused");
        path_refused(id, MediaPath::EncodeStage, why);
        let v = read(id);
        assert_eq!(
            v["refused"],
            serde_json::json!(["encode_stage:requires:bg_rebuild"])
        );
        assert_eq!(
            v["new"],
            serde_json::json!([
                "stats",
                "media_plan",
                "capture_wait",
                "capture_stage",
                "dc_sink",
                "dc_packet"
            ]),
            "the paths it ran stay"
        );
        // Said twice, it is one entry and no new epoch.
        let (epoch, _) = registry().get(&id).unwrap().snapshot();
        path_refused(id, MediaPath::EncodeStage, why);
        assert_eq!(registry().get(&id).unwrap().snapshot().0, epoch);
        end.cancel();

        // The switch: the one call, with both knobs, and the loop after it. It
        // is read in FFmpeg's pump: R8 part 2 (#5004) gives the VP9-444 pump,
        // above it in peer.rs, a switch of the same words.
        let peer = include_str!("peer.rs").replace("\r\n", "\n");
        let pump = &peer[peer
            .find("\nasync fn media_pump_ffmpeg_dc(")
            .expect("the FFmpeg pump")..];
        // #5009 review n2: the pump only, never what follows it in the file.
        let pump = &pump[..pump.find("\n}\n").expect("the pump's end")];
        let at = pump
            .find("if media_paths.is_new(crate::media_paths::MediaPath::EncodeStage) {")
            .expect("the switch");
        let switch = &pump[at..];
        let call = switch
            .find("if !encode_stage::refused(session_id, codec_label, stands)")
            .expect("the one call");
        assert!(
            switch[..call].contains("let bg_rebuild_both = bg_rebuild && bg_rebuild_constrained;")
                && switch[..call].contains(
                    "let stands = (stage.is_some(), bg_rebuild_both, dc_sink.is_some());"
                ),
            "both bg_rebuild knobs, the stage and the sink"
        );
        // FR-167 D34 (#5035, m2): the line between the switch's arm and the loop is the
        // loop's let-go of a capture opened for a stage's pace.
        let arm_end = switch
            .find(
                "\n    }\n    capturer = capture::stage::at_own_loop(capturer, \"FFmpeg DC\", session_id);\n    loop {\n",
            )
            .expect("the loop follows the switch");
        assert!(call < arm_end);
        let shell = include_str!("peer/encode_stage.rs").replace("\r\n", "\n");
        let refused = &shell[shell.find("pub(crate) fn refused(").expect("refused")..];
        let refused = &refused[..refused.find("\n}\n").unwrap()];
        for step in [
            "crate::media_paths::encode_stage_refusal(capture_stage, bg_rebuild, dc_sink)",
            "crate::media_plan::path_refused(session_id, crate::media_paths::MediaPath::EncodeStage, why);",
        ] {
            assert!(refused.contains(step), "{step}");
        }
    }

    /// FR-167 D33 (R10b) with R12 for VP9-444 (#5033) — the binding is read
    /// only by the stage's openers, so a DataChannel session whose stage was
    /// refused opens by its cascade, and its plan must not name `cell_table`
    /// in `new`. Each word a refused stage gives (VP9's `Staging::Refused`,
    /// decided before the first open, and its two after-open words; FFmpeg's
    /// `encode_stage::refused`) takes `cell_table` out with it, once; a path
    /// refused that is not the stage leaves it.
    #[tokio::test]
    async fn a_refused_stage_takes_cell_table_out_of_new() {
        use crate::media_paths::{MediaPath, parse, resolve};
        let paths = resolve(
            &parse(None),
            &parse(Some(
                "capture_wait,capture_stage,dc_sink,encode_stage,cell_table",
            )),
        );
        assert!(paths.is_new(MediaPath::CellTable), "this build has it");
        let read = |id| {
            let (_, payload) = registry().get(&id).expect("a plan").snapshot();
            serde_json::from_str::<serde_json::Value>(&payload.expect("a payload")).unwrap()
        };
        let new_has = |v: &serde_json::Value, wire: &str| {
            v["new"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(wire))
        };
        for (transport, codec, why) in [
            ("data-channel-vp9-444", "vp9", "no_capture_stage"),
            ("data-channel-vp9-444", "vp9", "requires:bg_rebuild"),
            ("data-channel-vp9-444", "vp9", "capture_unavailable"),
            ("data-channel-vp9-444", "vp9", "capture_stage_not_started"),
            ("data-channel-h264", "h264", "requires:bg_rebuild"),
        ] {
            let case = format!("{transport} {why}");
            let id = ObjectId::new();
            let end = CancellationToken::new();
            let dc = Arc::new(tokio::sync::Mutex::new(None));
            start(id, Some(transport), codec, dc, end.clone(), &paths);
            assert!(new_has(&read(id), "cell_table"), "{case}: before");

            // Not the stage: `cell_table` stays.
            path_refused(id, MediaPath::DcSink, "test");
            assert!(new_has(&read(id), "cell_table"), "{case}: not the stage");

            path_refused(id, MediaPath::EncodeStage, why);
            path_refused(id, MediaPath::EncodeStage, why);
            let v = read(id);
            assert!(!new_has(&v, "encode_stage"), "{case}");
            assert!(!new_has(&v, "cell_table"), "{case}");
            assert_eq!(
                v["refused"],
                serde_json::json!([
                    "dc_sink:test",
                    format!("encode_stage:{why}"),
                    "cell_table:requires:encode_stage"
                ]),
                "{case}: once each"
            );
            end.cancel();
        }
    }

    /// FR-167 D33 (R10b, the #5038 review's m1) — a follower opens nothing of
    /// its own binding: it runs its leader's encoder. So its plan names
    /// `cell_table` only beside a leader that runs both. A leader refused the
    /// stage takes the follower's `cell_table` out with its `encode_stage`,
    /// once each; a leader on the stage without `cell_table` gives the
    /// follower its word for it; a leader on both leaves the follower as it
    /// is. Red before: `follow_leader` refused `encode_stage` alone, and only
    /// `path_refused` took `cell_table` with it.
    #[tokio::test]
    async fn a_follower_names_cell_table_only_beside_a_leader_that_runs_it() {
        use crate::media_paths::{MediaPath, parse, resolve};
        let both = resolve(
            &parse(None),
            &parse(Some(
                "capture_wait,capture_stage,dc_sink,encode_stage,cell_table",
            )),
        );
        let stage_alone = resolve(
            &parse(None),
            &parse(Some("capture_wait,capture_stage,dc_sink,encode_stage")),
        );
        assert!(both.is_new(MediaPath::CellTable));
        assert!(stage_alone.is_new(MediaPath::EncodeStage));
        assert!(!stage_alone.is_new(MediaPath::CellTable));
        let end = CancellationToken::new();
        let plan = |paths: &crate::media_paths::MediaPaths| {
            let id = ObjectId::new();
            let dc = Arc::new(tokio::sync::Mutex::new(None));
            start(
                id,
                Some("data-channel-h264"),
                "h264",
                dc,
                end.clone(),
                paths,
            );
            id
        };
        // What the plan says of the two: which are in `new`, and `refused`.
        let names = |id| {
            let (_, payload) = registry().get(&id).expect("a plan").snapshot();
            let v: serde_json::Value = serde_json::from_str(&payload.expect("a payload")).unwrap();
            let new: Vec<String> = v["new"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|w| w.as_str())
                .filter(|w| ["encode_stage", "cell_table"].contains(w))
                .map(String::from)
                .collect();
            // An empty `refused` is left off the wire.
            let refused = match &v["refused"] {
                serde_json::Value::Null => serde_json::json!([]),
                r => r.clone(),
            };
            (new, refused)
        };
        let new = |wires: &[&str]| wires.iter().map(|w| w.to_string()).collect::<Vec<_>>();

        // The leader refused the stage: at the join, and again after it.
        let (leader, follower) = (plan(&both), plan(&both));
        path_refused(leader, MediaPath::EncodeStage, "requires:bg_rebuild");
        follow_leader(follower, leader);
        follow_leader(follower, leader);
        assert_eq!(
            names(follower),
            (
                new(&[]),
                serde_json::json!([
                    "encode_stage:requires:bg_rebuild",
                    "cell_table:requires:encode_stage"
                ])
            ),
            "a follower of a refused leader, once each"
        );

        // The leader runs the stage without `cell_table`.
        let (leader, follower) = (plan(&stage_alone), plan(&both));
        follow_leader(follower, leader);
        assert_eq!(
            names(follower),
            (
                new(&["encode_stage"]),
                serde_json::json!(["cell_table:leader_off"])
            ),
            "a follower of a leader on the stage alone"
        );

        // The leader runs both: the follower keeps both.
        let (leader, follower) = (plan(&both), plan(&both));
        follow_leader(follower, leader);
        assert_eq!(
            names(follower),
            (new(&["encode_stage", "cell_table"]), serde_json::json!([]))
        );
        end.cancel();
    }

    /// FR-135 R8 part 2 (#5004, #5008 review P2-9) — the encode stage runs
    /// only the data-channel pumps. An RTP session its keys put on
    /// `encode_stage` reads no `encode_stage` in `new` once it is on the
    /// track, and `encode_stage:rtp_track` in `refused`, once; a session its
    /// keys left off it gains no such entry. Before it, the plan of every RTP
    /// session under the canary named a stage it never ran.
    #[tokio::test]
    async fn an_rtp_session_does_not_name_encode_stage_in_new() {
        use crate::media_paths::{parse, resolve};
        let read = |id| {
            let (epoch, payload) = registry().get(&id).expect("a plan").snapshot();
            let v: serde_json::Value = serde_json::from_str(&payload.expect("a payload")).unwrap();
            (epoch, v)
        };
        let new_has = |v: &serde_json::Value, path: &str| {
            v["new"]
                .as_array()
                .is_some_and(|a| a.contains(&serde_json::json!(path)))
        };
        let on = resolve(
            &parse(None),
            &parse(Some("capture_wait,capture_stage,dc_sink,encode_stage")),
        );
        for (paths, canary) in [(on, true), (resolve(&parse(None), &parse(None)), false)] {
            let id = ObjectId::new();
            let end = CancellationToken::new();
            let dc = Arc::new(tokio::sync::Mutex::new(None));
            start(id, Some("webrtc"), "h264", dc, end.clone(), &paths);
            assert_eq!(new_has(&read(id).1, "encode_stage"), canary);

            on_rtp_track(id, "h264");
            let (epoch, v) = read(id);
            assert!(!new_has(&v, "encode_stage"), "canary={canary}: {v}");
            if canary {
                assert_eq!(v["refused"], serde_json::json!(["encode_stage:rtp_track"]));
                assert!(new_has(&v, "dc_sink"), "only encode_stage leaves");
            } else {
                assert!(v.get("refused").is_none(), "{v}");
            }
            // Said again, nothing changes.
            on_rtp_track(id, "h264");
            assert_eq!(read(id).0, epoch);
            end.cancel();
        }
    }
}

/// FR-167 R8 part 1 (#5008, M6) — a session's plan for the encode stage's
/// shell tests.
#[cfg(test)]
pub(crate) mod m6_probe;
