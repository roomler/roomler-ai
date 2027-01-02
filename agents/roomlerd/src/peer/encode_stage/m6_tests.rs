// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 R8 part 1 (#5003; #5008's review, M6) — the session shell's own
//! proofs: its loop (the events and the 50 ms tick), how the stage's end
//! reaches `rc:media-plan`, a hook's panic, the lost events, the key-frame
//! sources and `after_exit`'s two roads.
//!
//! They run [`run`] and [`ShellState`] over a fake [`ShellHooks`] and a
//! session's real parts: a peer connection that is never negotiated (#4500:
//! on loopback, and it binds nothing), a capture stage on a `NoopCapture`, a
//! shared pipeline under the registry's test guard, and a plan registered with
//! no emitter (`media_plan::m6_probe`). Each test's comment names the mutation
//! that turns it red, and where that was seen.

// The pipeline registry's test guard is held across awaits on purpose, as in
// `media_share`'s own tests: it serializes whole tests.
#![allow(clippy::await_holding_lock)]

use std::sync::Mutex;

use tokio::sync::mpsc;
use webrtc::peer_connection::configuration::RTCConfiguration;

use super::*;
use crate::capture::{Frame, ScreenCapture, WaitFor};
use crate::encode::stage::EVENT_DEPTH;
use crate::rc_sessions::{RcSessionRegistry, Via};

/// The codec the shell and its fake hooks name (`run` asserts they agree).
const LABEL: &str = "H.264";

/// What the fake hooks saw.
#[derive(Default)]
struct Seen {
    /// When each tick's hook ran: for the slow one, when its sleep ended.
    ticks: Mutex<Vec<Instant>>,
    /// The plans the shell produced. `refined` is read once for each, and the
    /// shell produces one at its start and one after every wake of its loop.
    produced: AtomicUsize,
    heartbeats: AtomicUsize,
    /// `events_lost` as each heartbeat read it.
    lost_at_heartbeat: Mutex<Vec<u64>>,
    /// Each `on_exit`'s reason.
    exits: Mutex<Vec<String>>,
    /// How many events had been stepped as each plan was produced (with only
    /// `Window` events, `refined` is read once per publish).
    stepped_at_publish: Mutex<Vec<usize>>,
    /// The same count as each tick's hook ran.
    stepped_at_tick: Mutex<Vec<usize>>,
}

struct Fake {
    seen: Arc<Seen>,
    /// The first tick's hook sleeps this long, on the shell's thread.
    slow_tick_once: Option<Duration>,
    panic_at_heartbeat: bool,
    /// A stage that keeps the channel full: each event the shell steps is
    /// replaced at once, this many times; then `Exited{Stopped}` goes in and
    /// the sender is dropped.
    refill: Option<(mpsc::Sender<StageEvent>, usize)>,
    /// What each event costs the shell, spun on its thread.
    cost_per_event: Option<Duration>,
}

impl Fake {
    fn new(seen: &Arc<Seen>) -> Self {
        Fake {
            seen: seen.clone(),
            slow_tick_once: None,
            panic_at_heartbeat: false,
            refill: None,
            cost_per_event: None,
        }
    }
}

impl ShellHooks for Fake {
    fn codec_label(&self) -> &'static str {
        LABEL
    }
    fn wire_codec(&self) -> &'static str {
        "h264"
    }
    fn wire_chroma(&self) -> &'static str {
        "yuv420"
    }
    fn delivery_pump(&self) -> crate::media_delivery::Pump {
        crate::media_delivery::Pump::FfmpegDc
    }
    fn profile_fps(&self, _: bool) -> u32 {
        30
    }
    fn refined(&self) -> bool {
        self.seen.produced.fetch_add(1, Ordering::Relaxed);
        let stepped = self.seen.heartbeats.load(Ordering::Relaxed);
        self.seen.stepped_at_publish.lock().unwrap().push(stepped);
        false
    }
    fn on_tick(&mut self, _: &mut ShellState) {
        if let Some(slow) = self.slow_tick_once.take() {
            std::thread::sleep(slow);
        }
        self.seen.ticks.lock().unwrap().push(Instant::now());
        let stepped = self.seen.heartbeats.load(Ordering::Relaxed);
        self.seen.stepped_at_tick.lock().unwrap().push(stepped);
    }
    fn heartbeat(&mut self, _: &StageWindow, st: &mut ShellState) {
        if self.panic_at_heartbeat {
            panic!("m6: a hook that panics");
        }
        self.seen.heartbeats.fetch_add(1, Ordering::Relaxed);
        self.seen
            .lost_at_heartbeat
            .lock()
            .unwrap()
            .push(st.events_lost);
        if let Some(cost) = self.cost_per_event {
            let until = Instant::now() + cost;
            while Instant::now() < until {
                std::hint::spin_loop();
            }
        }
        let last = match self.refill.as_mut() {
            Some((tx, left)) if *left > 0 => {
                *left -= 1;
                tx.try_send(window())
                    .expect("one place is free: the shell just took an event");
                false
            }
            Some((tx, _)) => {
                tx.try_send(stopped())
                    .expect("one place is free: the shell just took an event");
                true
            }
            None => false,
        };
        if last {
            self.refill = None;
        }
    }
    fn on_exit(&mut self, why: &ExitWhy, _: &mut ShellState) {
        self.seen.exits.lock().unwrap().push(format!("{why:?}"));
    }
}

/// A session's shell state on real parts, and the handles a test reads.
struct Rig {
    st: ShellState,
    session_id: ObjectId,
    pc: Arc<RTCPeerConnection>,
    cell: Arc<PlanCell>,
    pipeline: Arc<crate::media_share::Pipeline>,
    control_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    keyframe_requested: Arc<AtomicBool>,
    lock: tokio::sync::watch::Sender<crate::lock_state::Observed>,
    stop: Arc<AtomicBool>,
}

/// `key` is the test's own pipeline key: the registry is process-global, and
/// the caller holds `media_share::test_serial`.
async fn rig(key: &'static str) -> Rig {
    let session_id = ObjectId::new();
    let now = Instant::now();
    let governor = RateGovernor::new(
        30,
        8,
        crate::encode::governor::GovernorFlags::default(),
        20_000_000,
        None,
        now,
    );
    let controller = SessionController::new(
        governor,
        crate::encode::plan::PlanKnobs::from_env(),
        false,
        false,
        None,
    );
    let cell = Arc::new(PlanCell::new(crate::encode::plan::Plan::placeholder()));
    // #4500 — gathers on loopback only; never negotiated, so it binds nothing.
    let pc = Arc::new(
        crate::test_net::api()
            .new_peer_connection(RTCConfiguration::default())
            .await
            .expect("a peer connection"),
    );
    let control_dc = Arc::new(tokio::sync::Mutex::new(None));
    let keyframe_requested = Arc::new(AtomicBool::new(false));
    let (lock, lock_state_rx) =
        tokio::sync::watch::channel(crate::lock_state::m6_probe::observed(false));
    let pipeline = Arc::new(crate::media_share::Pipeline::register(
        crate::media_share::PipelineKey::FfmpegDc(key),
        session_id,
    ));
    let counters = Arc::new(crate::media_deadline::Counters::new(
        crate::media_deadline::Mode::Off,
    ));
    let lanes = crate::media_deadline::Pump::start(session_id, &pc, &counters).await;
    let opener: crate::capture::stage::Opener = Box::new(|_| {
        Box::pin(async {
            Box::new(crate::capture::NoopCapture::new()) as Box<dyn crate::capture::ScreenCapture>
        })
    });
    let (capturer, capture) = crate::capture::stage::start(
        Box::new(crate::capture::NoopCapture::new()),
        30,
        "m6",
        opener,
        Box::new(|_, _, _| {}),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let st = ShellState::new(ShellParts {
        session_id,
        codec_label: LABEL,
        controller,
        cell: cell.clone(),
        pc: pc.clone(),
        control_dc: control_dc.clone(),
        keyframe_requested: keyframe_requested.clone(),
        target_resolution: Arc::new(Mutex::new(TargetResolution::Native)),
        priority: Arc::new(AtomicU8::new(1)),
        viewer_report: Arc::new(crate::encode::viewer_rate::ViewerFeedback::new()),
        lock_state_rx,
        capture_native_dims: Arc::new(AtomicU64::new(super::super::pack_dims(1280, 720))),
        pipeline: pipeline.clone(),
        delivery: crate::media_delivery::DeliverySampler::new(false),
        lanes,
        capturer,
        capture: capture.expect("a capture stage on the test's runtime"),
        media_window: Some(crate::media_window::MediaWindow::new(now)),
        constrained: false,
        target_fps: 30,
        base_fps: 30,
        flip_tracker: crate::encode::rate_profile::FlipTracker::new(false),
        rate_profile_rebuild: false,
        shared_split: false,
        slow_link_cap: None,
        frames_sent: Arc::default(),
        bytes_written: Arc::default(),
        inflight: Arc::default(),
        send_stall_us: Arc::default(),
        in_opener_grace: Arc::default(),
        pump_started: now,
        stop: stop.clone(),
        cell_444: false,
    });
    Rig {
        st,
        session_id,
        pc,
        cell,
        pipeline,
        control_dc,
        keyframe_requested,
        lock,
        stop,
    }
}

/// A WebRTC peer is `close()`d, never only dropped (`docs/tunnels.md`).
async fn close(pc: Arc<RTCPeerConnection>) {
    let _ = pc.close().await;
}

fn window() -> StageEvent {
    StageEvent::Window(Box::default())
}

fn stopped() -> StageEvent {
    StageEvent::Exited {
        why: ExitWhy::Stopped,
    }
}

/// The shell's task, bounded: a shell that never ends fails the test.
async fn ended(shell: tokio::task::JoinHandle<ExitWhy>) -> ExitWhy {
    tokio::time::timeout(Duration::from_secs(10), shell)
        .await
        .expect("the shell's task ends")
        .expect("and does not panic")
}

/// Property 1 — the tick keeps its own beat (`MissedTickBehavior::Delay`): a
/// tick whose work overran by 500 ms is followed by one tick at once and then
/// its beat, 50 ms apart (at most 3 within 100 ms), never by the ten it missed
/// run back to back; the beat goes on after it; and with no event the loop
/// wakes for its tick only (one plan produced per wake, so nothing spins).
///
/// Red: the `set_missed_tick_behavior(Delay)` line removed (tokio's default is
/// `Burst`): the missed ticks run at once after the slow one.
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push, every M6 mutation at once): "11 ticks within 100 ms of the slow
/// one".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_tick_is_followed_by_the_next_beat_not_a_burst_and_nothing_spins() {
    let _serial = crate::media_share::test_serial();
    let r = rig("M6-TICK").await;
    let pc = r.pc.clone();
    let seen = Arc::new(Seen::default());
    let mut hooks = Fake::new(&seen);
    hooks.slow_tick_once = Some(Duration::from_millis(500));
    let (tx, rx) = mpsc::channel(EVENT_DEPTH);
    let shell = tokio::spawn(run(r.st, hooks, rx));
    tokio::time::sleep(Duration::from_millis(1100)).await;
    tx.send(stopped()).await.expect("the shell listens");
    assert!(matches!(ended(shell).await, ExitWhy::Stopped));

    let ticks = seen.ticks.lock().unwrap().clone();
    // An interval's first tick is at once: the slow one.
    let slow_ended = ticks[0];
    let burst = ticks[1..]
        .iter()
        .filter(|&&t| t <= slow_ended + Duration::from_millis(100))
        .count();
    assert!(
        burst <= 3,
        "{burst} ticks within 100 ms of the slow one: the missed ticks ran in a burst"
    );
    assert!(
        ticks.len() >= 6,
        "the beat goes on after the slow tick: {} ticks in ~1.1 s",
        ticks.len()
    );
    let produced = seen.produced.load(Ordering::Relaxed);
    assert!(
        produced <= ticks.len() + 2,
        "{produced} plans for {} ticks and no event: the loop woke for nothing",
        ticks.len()
    );
    close(pc).await;
}

/// Property 1 — a channel the stage filled (`EVENT_DEPTH` events unread) and
/// a stage that goes on sending, one event a millisecond for 600 ms: every
/// event is stepped, and the tick keeps its beat while they flow, because a
/// batch is drained to empty without an await and the loop then goes back to
/// its `select!`.
///
/// Red: the batch's `try_recv` made an awaiting `recv().await` (inside the
/// `EVENT_BATCH` cap): the batch waits for the stage's next events, up to the
/// cap, so no tick runs while they come in one a millisecond.
///
/// Seen red: CI run 49618305715, job 152806356452 (mutation vehicle #5016, its
/// third push, on #5008 with master merged): "1 ticks in 600.738319ms of
/// events: the stream starved the tick".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_channel_and_a_steady_stream_never_starve_the_tick() {
    let _serial = crate::media_share::test_serial();
    let r = rig("M6-FULL").await;
    let pc = r.pc.clone();
    let seen = Arc::new(Seen::default());
    let (tx, rx) = mpsc::channel(EVENT_DEPTH);
    for _ in 0..EVENT_DEPTH {
        tx.try_send(window()).expect("room for the stage's backlog");
    }
    let shell = tokio::spawn(run(r.st, Fake::new(&seen), rx));
    // The stage's thread: no runtime, `blocking_send` as the stage's `emit`
    // would wait if it waited.
    let stage = std::thread::spawn(move || {
        let from = Instant::now();
        let mut sent = 0usize;
        while from.elapsed() < Duration::from_millis(600) {
            tx.blocking_send(window()).expect("the shell listens");
            sent += 1;
            std::thread::sleep(Duration::from_millis(1));
        }
        let until = Instant::now();
        tx.blocking_send(stopped()).expect("the shell listens");
        (from, until, sent)
    });
    assert!(matches!(ended(shell).await, ExitWhy::Stopped));
    let (from, until, sent) = stage.join().expect("the stage's thread");

    assert_eq!(
        seen.heartbeats.load(Ordering::Relaxed),
        EVENT_DEPTH + sent,
        "every event was stepped"
    );
    let ticks = seen.ticks.lock().unwrap().clone();
    let while_sending = ticks.iter().filter(|&&t| t >= from && t <= until).count();
    assert!(
        while_sending >= 5,
        "{while_sending} ticks in {:?} of events: the stream starved the tick",
        until - from
    );
    close(pc).await;
}

/// Property 1, the batch's bound (#5008: `run`'s batch capped at
/// `EVENT_BATCH`) — a stage that keeps the channel full, so `try_recv` never
/// comes back empty (each event the shell steps is replaced at once), still
/// gets the plan published at least every `EVENT_BATCH` events and the tick
/// run at least as often; every event is stepped, and the session ends at the
/// stage's own end. A full batch takes longer than `SHELL_TICK` by the clock
/// (`COST` an event), so the tick is due at the end of each of the 8, on a
/// loaded host too, and #5377 gives it its turn there: the bound is one batch,
/// and no draw and no timer's thread decides it.
///
/// Red: the cap removed (the batch back to `while let Ok(ev) =
/// events.try_recv()`): one batch takes every event, so nothing is published
/// and no tick runs until the stage's end. And #5377: the batch's end not
/// asking whether the tick is due (the arm ends in `false`): the tick is left
/// to `select!`'s draw, which gave it one due turn in three.
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): "51200 events stepped with no publish between them (cap 2048,
/// 1 publishes)". #5377's: 40 of 40 runs on the loop before it, with 4096 to
/// 16384 events between two ticks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_channel_kept_full_still_gets_a_publish_every_batch_and_the_tick() {
    const REFILLS: usize = 7 * EVENT_BATCH;
    const COST: Duration = Duration::from_micros(30);
    const _: () = assert!(EVENT_BATCH as u128 * COST.as_micros() > SHELL_TICK.as_micros());
    let _serial = crate::media_share::test_serial();
    let r = rig("M6-BATCH").await;
    let pc = r.pc.clone();
    let seen = Arc::new(Seen::default());
    let (tx, rx) = mpsc::channel(EVENT_DEPTH);
    for _ in 0..EVENT_DEPTH {
        tx.try_send(window()).expect("room for the stage's backlog");
    }
    let mut hooks = Fake::new(&seen);
    hooks.refill = Some((tx, REFILLS));
    hooks.cost_per_event = Some(COST);
    let back = ended(tokio::spawn(run(r.st, hooks, rx))).await;
    assert!(matches!(back, ExitWhy::Stopped), "{back:?}");

    let stepped = seen.heartbeats.load(Ordering::Relaxed);
    assert_eq!(stepped, EVENT_DEPTH + REFILLS, "every event was stepped");
    // The most events stepped between two of `marks`, the stream's two ends in.
    let longest = |marks: &[usize]| {
        let from = std::iter::once(0).chain(marks.iter().copied());
        let to = marks.iter().copied().chain(std::iter::once(stepped));
        from.zip(to).map(|(a, b)| b - a).max().unwrap_or(0)
    };
    let publishes = seen.stepped_at_publish.lock().unwrap().clone();
    assert!(
        longest(&publishes) <= EVENT_BATCH,
        "{} events stepped with no publish between them: the batch has no bound \
         (cap {EVENT_BATCH}, {} publishes)",
        longest(&publishes),
        publishes.len()
    );
    let ticks = seen.stepped_at_tick.lock().unwrap().clone();
    assert!(
        longest(&ticks) <= EVENT_BATCH,
        "{} events stepped with no tick between them, and it was due at every batch's end: \
         the stream starved the tick (cap {EVENT_BATCH}, {} ticks in {} batches)",
        longest(&ticks),
        ticks.len(),
        stepped / EVENT_BATCH
    );
    close(pc).await;
}

/// The stage's end, run to its end with a plan registered: the reason `run`
/// hands back, the plan after it, and what `on_exit` heard.
async fn exits_with(
    key: &'static str,
    why: ExitWhy,
) -> (ExitWhy, crate::media_plan::Plan, Vec<String>) {
    let r = rig(key).await;
    let pc = r.pc.clone();
    let session_id = r.session_id;
    crate::media_plan::m6_probe::register(session_id);
    let seen = Arc::new(Seen::default());
    let (tx, rx) = mpsc::channel(8);
    tx.send(StageEvent::Exited { why })
        .await
        .expect("the shell listens");
    let back = ended(tokio::spawn(run(r.st, Fake::new(&seen), rx))).await;
    let plan = crate::media_plan::m6_probe::take(session_id).expect("the plan we registered");
    close(pc).await;
    let exits = seen.exits.lock().unwrap().clone();
    (back, plan, exits)
}

/// Property 2 — the stage's `Exited` reaches `rc:media-plan`: an encoder that
/// failed past its rebuilds stops the plan with `encoder_fault` and the
/// backend's words; nothing opening stops it with `no_encoder`, its words and
/// every cell the open tried; a plain stop writes no stop. `run` hands the
/// reason back, and the hooks' `on_exit` hears it once.
///
/// Red: `media_plan::encoder_fault(session_id, e)` removed from `run`'s arm
/// for the stage's own `EncoderFault` (the first case's plan has no stop).
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): "the plan says the session's media stopped" failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stages_end_reaches_the_plan_with_its_reason() {
    let _serial = crate::media_share::test_serial();

    let fault = "m6: the encoder failed past its rebuilds";
    let (back, plan, exits) =
        exits_with("M6-EXIT-FAULT", ExitWhy::EncoderFault(fault.into())).await;
    assert!(
        matches!(&back, ExitWhy::EncoderFault(e) if e == fault),
        "{back:?}"
    );
    let stop = plan
        .stopped
        .expect("the plan says the session's media stopped");
    assert_eq!(stop.why, "encoder_fault");
    assert_eq!(stop.detail, fault);
    assert_eq!(exits.len(), 1, "on_exit once: {exits:?}");

    let none = "m6: no cell opened";
    let trail = crate::media_plan::OpenTrail::default();
    {
        let _recording = trail.recording();
        crate::media_plan::note_candidate_failed("h264_nvenc", &"m6: no device");
    }
    let (back, plan, exits) =
        exits_with("M6-EXIT-NONE", ExitWhy::NoEncoder(none.into(), trail)).await;
    assert!(
        matches!(&back, ExitWhy::NoEncoder(e, _) if e == none),
        "{back:?}"
    );
    let stop = plan.stopped.expect("the plan says no encoder opened");
    assert_eq!(stop.why, "no_encoder");
    assert_eq!(stop.detail, none);
    assert!(
        plan.ladder.iter().any(|s| s.from == "h264_nvenc"),
        "the cell the open tried is on the ladder: {:?}",
        plan.ladder
    );
    assert_eq!(exits.len(), 1, "on_exit once: {exits:?}");

    let (back, plan, exits) = exits_with("M6-EXIT-STOP", ExitWhy::Stopped).await;
    assert!(matches!(back, ExitWhy::Stopped));
    assert!(plan.stopped.is_none(), "a plain stop is no fault: {plan:?}");
    assert_eq!(exits.len(), 1, "on_exit once: {exits:?}");
}

/// #5008 review m1 — a stage whose thread ends without its `Exited` (a panic
/// on the stage's thread, or in FFI under it, closes the channel and says
/// nothing) is an encoder fault in the plan, with `STAGE_UNWOUND`'s words, so
/// the viewer is told why its picture froze; `on_exit` hears it once.
///
/// Red: `run`'s closed-channel arm handing back `ExitWhy::Stopped`, as before
/// m1 (`run` returns `Stopped`, and the plan has no stop).
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): `run` handed back `Stopped`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stage_that_ends_without_a_word_is_an_encoder_fault_in_the_plan() {
    let _serial = crate::media_share::test_serial();
    let r = rig("M6-EXIT-SILENT").await;
    let pc = r.pc.clone();
    let session_id = r.session_id;
    crate::media_plan::m6_probe::register(session_id);
    let seen = Arc::new(Seen::default());
    let (tx, rx) = mpsc::channel(8);
    drop(tx);
    let back = ended(tokio::spawn(run(r.st, Fake::new(&seen), rx))).await;
    assert!(
        matches!(&back, ExitWhy::EncoderFault(e) if e == STAGE_UNWOUND),
        "{back:?}"
    );
    let plan = crate::media_plan::m6_probe::take(session_id).expect("the plan we registered");
    let stop = plan.stopped.expect("the plan says why the picture froze");
    assert_eq!(stop.why, "encoder_fault");
    assert_eq!(stop.detail, STAGE_UNWOUND);
    assert_eq!(seen.exits.lock().unwrap().len(), 1, "on_exit once");
    close(pc).await;
}

/// Property 3 — a hook that panics cannot leave the session hung: the shell's
/// task ends with the panic, and the stage's stop flag is set as it unwinds,
/// so the stage's thread leaves at its next pass.
///
/// Red: `run`'s `StopOnDrop` guard holding a fresh flag instead of the
/// stage's (the task still ends, and the stage's thread is never told to
/// stop).
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): "the stage's stop is set" failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hook_that_panics_ends_the_shell_and_stops_the_stage() {
    let _serial = crate::media_share::test_serial();
    let r = rig("M6-PANIC").await;
    let (pc, stop) = (r.pc.clone(), r.stop.clone());
    let seen = Arc::new(Seen::default());
    let mut hooks = Fake::new(&seen);
    hooks.panic_at_heartbeat = true;
    let (tx, rx) = mpsc::channel(8);
    tx.send(window()).await.expect("the shell listens");
    let shell = tokio::spawn(run(r.st, hooks, rx));
    let joined = tokio::time::timeout(Duration::from_secs(10), shell)
        .await
        .expect("the shell's task ends: a hung session never would");
    assert!(
        joined.expect_err("the hook's panic").is_panic(),
        "the task ended by the hook's panic"
    );
    assert!(
        stop.load(Ordering::Acquire),
        "the stage's stop is set: its thread leaves at its next pass"
    );
    drop(tx);
    close(pc).await;
}

/// Property 5 (#5008 review M2) — what a full channel costs, in the order the
/// stage sends it once room returns (`EncodeStage::emit`): the transitions it
/// held (`OpenAsked`, then `Built`), ahead of anything newer; then
/// `Fault{EventsLost}`, which counts lost SAMPLES only; then the next sample.
/// The shell takes the held transitions (the plan it publishes names the new
/// encoder, so #5003 A7 applies its next rate move, and `rc:media-plan` names
/// its cell), the heartbeat reads every lost sample (3, then 3 + 4 = 7), and
/// no event of either episode ends the session. Observable behaviour only: the
/// plans, and the shell's count, which the heartbeat's `stage_events_lost`
/// prints. That the stage holds a transition and never drops one is pinned on
/// the stage's side, in `encode::stage`'s
/// `a_full_channel_holds_the_transitions_and_the_session_opens_and_moves`.
///
/// It steps [`ShellState`] as `run` does (each event, then the publish), so
/// `run`'s own mutations leave it alone, and its three facts are read in one
/// assert, so each red names the one that broke.
///
/// Red: `self.events_lost += count` removed from `on_fault` (the heartbeat
/// reads 0, then 0); and `self.controller.on_built(b)` removed from the
/// shell's `on_built` (the published plan names no encoder: `encoder_seq` 0).
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push, both mutations at once): `(0, Some("h264_m6:yuv420"), [0, 0])`
/// against `(1, .., [3, 7])`, each fact red by its own mutation.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_samples_are_counted_and_the_transitions_held_ahead_of_them_land() {
    let _serial = crate::media_share::test_serial();
    let mut r = rig("M6-LOST").await;
    let (pc, cell, session_id) = (r.pc.clone(), r.cell.clone(), r.session_id);
    crate::media_plan::m6_probe::register(session_id);
    let seen = Arc::new(Seen::default());
    let mut hooks = Fake::new(&seen);
    let at = Instant::now();
    let facts = BackendFacts {
        name: "h264_m6",
        hw: true,
        chroma444: false,
        rate_move: crate::encode::stage::RateMoveCost::InPlace { idr: false },
        maxrate_bps: 4_000_000,
        fresh: true,
        dims: (1280, 720),
        fps: 30,
    };
    let lost = |count| StageEvent::Fault {
        at,
        what: StageFault::EventsLost { count },
    };
    // Room has returned: the held transitions in their order, the loss
    // report, then the sample that found room; one wake, then its publish.
    let first = [
        StageEvent::OpenAsked(OpenAsked {
            at,
            ask: 1,
            dims: (1280, 720),
            native: (1280, 720),
            capacity: 8,
            rebuild: false,
            real: true,
            stalled: false,
            stalls_total: 0,
        }),
        StageEvent::Built(Box::new(Built {
            at,
            facts,
            bps: facts.maxrate_bps,
            open_us: 9_000,
            trail: crate::media_plan::OpenTrail::default(),
            capture_backend: "m6",
            capture_gpu: false,
            cq_bias: 0,
            target: TargetResolution::Native,
            encoder_seq: 1,
            open_ask: 1,
        })),
        lost(3),
        window(),
    ];
    for ev in first {
        let what = format!("{ev:?}");
        assert!(
            r.st.on_event(ev, &mut hooks).is_none(),
            "{what} ends nothing"
        );
    }
    r.st.publish(&hooks);
    let published_seq = cell.load().stage.encoder_seq;
    // Later, a second episode: its report, then its sample.
    for ev in [lost(4), window()] {
        let what = format!("{ev:?}");
        assert!(
            r.st.on_event(ev, &mut hooks).is_none(),
            "{what} ends nothing"
        );
    }
    r.st.publish(&hooks);

    let plan = crate::media_plan::m6_probe::take(session_id).expect("the plan we registered");
    let lost_at_heartbeat = seen.lost_at_heartbeat.lock().unwrap().clone();
    assert_eq!(
        (published_seq, plan.cell.as_deref(), lost_at_heartbeat),
        (1, Some("h264_m6:yuv420"), vec![3, 7]),
        "(the plan's encoder after the held `Built` (#5003 A7), rc:media-plan's cell, \
         the lost samples each heartbeat read)"
    );
    assert!(plan.stopped.is_none(), "no fault in the plan: {plan:?}");
    drop(r.st);
    close(pc).await;
}

/// Property 4 (FR-135 §6.6) — the key-frame sources the shell reads after
/// every wake, each asking ONE key frame (the plan's `idr_epoch`) and each
/// consumed: the viewer's own ask, the lock edge both ways, a follower's (a
/// viewer joining the pipeline), and rc.97's, a pass dropped on a channel not
/// open. Nothing asked, nothing moves.
///
/// Red: the follower's source (`pipeline.take_keyframe_requested()`) removed
/// from `key_frame_sources` (a joiner's ask never moves the epoch).
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): "a follower's", epoch 3 against 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_key_frame_source_asks_one_key_frame_and_is_consumed() {
    let _serial = crate::media_share::test_serial();
    let key = "M6-KF";
    let mut r = rig(key).await;
    let pc = r.pc.clone();
    let seen = Arc::new(Seen::default());
    let mut hooks = Fake::new(&seen);
    let e0 = r.st.controller.idr_epoch;
    r.st.key_frame_sources();
    assert_eq!(r.st.controller.idr_epoch, e0, "nothing asked");

    r.keyframe_requested.store(true, Ordering::SeqCst);
    r.st.key_frame_sources();
    assert_eq!(r.st.controller.idr_epoch, e0 + 1, "the viewer's ask");
    assert!(!r.keyframe_requested.load(Ordering::SeqCst), "consumed");
    r.st.key_frame_sources();
    assert_eq!(r.st.controller.idr_epoch, e0 + 1, "asked once");

    r.lock
        .send_replace(crate::lock_state::m6_probe::observed(true));
    r.st.key_frame_sources();
    assert_eq!(r.st.controller.idr_epoch, e0 + 2, "the lock edge");
    r.st.key_frame_sources();
    assert_eq!(r.st.controller.idr_epoch, e0 + 2, "locked still is no edge");
    r.lock
        .send_replace(crate::lock_state::m6_probe::observed(false));
    r.st.key_frame_sources();
    assert_eq!(r.st.controller.idr_epoch, e0 + 3, "the unlock edge");

    let joiner = crate::media_share::try_join(
        crate::media_share::PipelineKey::FfmpegDc(key),
        crate::media_share::FollowerSink {
            session_id: ObjectId::new(),
            video_bytes_dc: Arc::new(tokio::sync::Mutex::new(None)),
            control_dc: Arc::new(tokio::sync::Mutex::new(None)),
            keyframe_requested: Arc::new(AtomicBool::new(false)),
            target_resolution: Arc::new(Mutex::new(TargetResolution::Native)),
            quality_state: Arc::new(AtomicU8::new(2)),
            viewer_report: Arc::new(crate::encode::viewer_rate::ViewerFeedback::new()),
            priority: Arc::new(AtomicU8::new(1)),
            capture_native_dims: Arc::new(AtomicU64::new(0)),
            encoded_dims: Arc::new(AtomicU64::new(0)),
            chunk_framing: false,
        },
        60,
    )
    .expect("a viewer joins the session's pipeline");
    r.st.key_frame_sources();
    assert_eq!(r.st.controller.idr_epoch, e0 + 4, "a follower's");
    r.st.key_frame_sources();
    assert_eq!(r.st.controller.idr_epoch, e0 + 4, "asked once");

    let dropped = StageEvent::Dropped {
        at: Instant::now(),
        why: DropWhy::NotOpen,
        real: true,
        motion: Vec::new(),
        damage_pm: None,
        stalled: false,
        stalls_total: 0,
    };
    assert!(r.st.on_event(dropped, &mut hooks).is_none());
    assert_eq!(
        r.st.controller.idr_epoch,
        e0 + 5,
        "rc.97: once the channel opens"
    );

    drop(joiner);
    drop(r.st);
    close(pc).await;
}

/// Property 4, through the loop — a viewer's ask that lands while the shell
/// waits reaches the plan the stage reads (its `idr_epoch`) at the next wake,
/// a tick at the latest, and is consumed.
///
/// Red: `st.key_frame_sources()` read only when an event wakes the loop, not
/// after every wake (with no event, the plan's epoch never moves).
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): the plan's epoch 0 against 1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewers_ask_reaches_the_stages_plan_within_a_tick() {
    let _serial = crate::media_share::test_serial();
    let r = rig("M6-KF-RUN").await;
    let (pc, cell, asked) = (r.pc.clone(), r.cell.clone(), r.keyframe_requested.clone());
    let seen = Arc::new(Seen::default());
    let (tx, rx) = mpsc::channel(8);
    let shell = tokio::spawn(run(r.st, Fake::new(&seen), rx));
    tokio::time::sleep(Duration::from_millis(150)).await;
    let before = cell.load().stage.idr_epoch;
    asked.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        cell.load().stage.idr_epoch,
        before + 1,
        "the stage's plan asks one key frame"
    );
    assert!(!asked.load(Ordering::SeqCst), "consumed");
    tx.send(stopped()).await.expect("the shell listens");
    assert!(matches!(ended(shell).await, ExitWhy::Stopped));
    close(pc).await;
}

/// #5632 — a capture that waits on its host (a display that is off): the stage
/// encodes nothing meanwhile, so the shell tells the viewers, after the quiet
/// spell every pump keeps (`CaptureWait`), and the next real frame ends it for
/// the viewers that join later. The owner's own notice goes out on its control
/// channel, which this rig has none of, so that send is not read here.
///
/// The wait ends at the frame's take, and the word of that frame comes after
/// its encode: with a first open between, many ticks later. Those ticks tell
/// nobody again, and until the frame is out a viewer that joins still hears
/// what there is to hear. A frame whose word comes while the capture waits
/// again (the other order) took the viewer's notice away, so the wait is told
/// anew. That the wait's end is known before its frame is the capture stage's
/// own cell (`the_frame_that_ends_a_wait_comes_after_the_wait_s_end`).
///
/// Red: the `capture_wait.hold` of `on_tick` removed (silence: nothing is
/// kept), `CaptureWait::took` removed from `captured` (kept for ever, and the
/// second wait is not told), or either half of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capture_that_waits_on_its_host_is_told_until_the_next_real_frame() {
    let quiet = super::super::CaptureWait::QUIET_BEFORE_TELL;
    let past_quiet = quiet + Duration::from_millis(600);
    let _serial = crate::media_share::test_serial();
    let mut r = rig("M6-CAPTURE-WAITS").await;
    let parked = Arc::new(AtomicBool::new(true));
    r.st.capturer = Box::new(Parked(parked.clone(), WaitFor::DisplayWake));
    let (pc, pipeline) = (r.pc.clone(), r.pipeline.clone());
    let seen = Arc::new(Seen::default());
    let (tx, rx) = mpsc::channel(8);
    let shell = tokio::spawn(run(r.st, Fake::new(&seen), rx));

    tokio::time::sleep(quiet / 2).await;
    assert_eq!(pipeline.kept_wait(), None, "the quiet spell");
    tokio::time::sleep(quiet).await;
    let (why, left) = pipeline.kept_wait().expect("the viewers are told");
    assert_eq!(why, WaitFor::DisplayWake);

    // The frame is taken, and its word is long in coming.
    parked.store(false, Ordering::SeqCst);
    tokio::time::sleep(past_quiet).await;
    let (_, now_left) = pipeline.kept_wait().expect("no live picture is out yet");
    assert!(now_left + quiet < left, "told again at a tick in between");
    tx.send(real()).await.expect("the shell listens");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pipeline.kept_wait(), None, "the next real frame ends it");
    tokio::time::sleep(past_quiet).await;
    assert_eq!(pipeline.kept_wait(), None, "nothing waits any more");

    // The other order: the capture waits again when the frame's word comes.
    parked.store(true, Ordering::SeqCst);
    tokio::time::sleep(past_quiet).await;
    assert!(pipeline.kept_wait().is_some(), "a new wait is told");
    tx.send(real()).await.expect("the shell listens");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pipeline.kept_wait(), None, "the frame took the notice away");
    tokio::time::sleep(past_quiet).await;
    assert!(pipeline.kept_wait().is_some(), "so the wait is told anew");

    tx.send(stopped()).await.expect("the shell listens");
    assert!(matches!(ended(shell).await, ExitWhy::Stopped));
    close(pc).await;
}

/// #5632 — in a wait over a picture the stage first sends that picture. While
/// it does, the viewers are told nothing, because a frame would take the notice
/// away, and once the stage is silent they are told at once, without the quiet
/// spell of the other waits: the picture would pass for live meanwhile. A
/// viewer that joins later has the stage send it again, and is told after it.
///
/// Red: `hold` not asked whether the stage still sends (told among the
/// frames), or the word only after the quiet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_a_picture_the_viewers_are_told_as_soon_as_it_is_out() {
    let quiet = super::super::CaptureWait::QUIET_BEFORE_TELL;
    let _serial = crate::media_share::test_serial();
    let mut r = rig("M6-CAPTURE-WAITS-OVER").await;
    let waits = Arc::new(AtomicBool::new(true));
    r.st.capturer = Box::new(Parked(waits, WaitFor::DisplayOld));
    let (pc, pipeline) = (r.pc.clone(), r.pipeline.clone());
    let seen = Arc::new(Seen::default());
    let (tx, rx) = mpsc::channel(8);
    let shell = tokio::spawn(run(r.st, Fake::new(&seen), rx));
    // The picture, and then its keepalives, for longer than the quiet.
    let sends = async |mut real: bool| {
        let from = Instant::now();
        while from.elapsed() < quiet + Duration::from_millis(500) {
            tx.send(StageEvent::Dropped {
                at: Instant::now(),
                why: DropWhy::ViewerSkip,
                real: std::mem::take(&mut real),
                motion: Vec::new(),
                damage_pm: None,
                stalled: false,
                stalls_total: 0,
            })
            .await
            .expect("the shell listens");
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    };
    sends(true).await;
    assert_eq!(pipeline.kept_wait(), None, "the picture still goes out");
    tokio::time::sleep(quiet / 2).await;
    let (why, first) = pipeline.kept_wait().expect("told before the quiet is over");
    assert_eq!(why, WaitFor::DisplayOld);
    // Once more after the quiet. The time left grew, so it was told again.
    tokio::time::sleep(quiet).await;
    let (_, second) = pipeline.kept_wait().expect("it stands");
    assert!(second + quiet / 2 > first, "{first:?}, {second:?}");

    sends(false).await;
    tokio::time::sleep(quiet * 2).await;
    let (_, third) = pipeline.kept_wait().expect("it stands");
    assert!(
        third + quiet > second,
        "told after it: {second:?}, {third:?}"
    );

    tx.send(stopped()).await.expect("the shell listens");
    assert!(matches!(ended(shell).await, ExitWhy::Stopped));
    close(pc).await;
}

/// The stage's word of a picture that is the capture's own.
fn real() -> StageEvent {
    StageEvent::Dropped {
        at: Instant::now(),
        why: DropWhy::ViewerSkip,
        real: true,
        motion: Vec::new(),
        damage_pm: None,
        stalled: false,
        stalls_total: 0,
    }
}

/// #5632 — a viewer that joins after another picture of the same dark went out
/// hears at once that it may be old, on this shell as on the pumps' clock
/// (`old_picture::tests::who_joins_in_the_dark_hears_the_word_at_once`). And it
/// hears nothing of a dark that is over.
///
/// Red: in `captured`, the pipeline's notice ended at every real frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_of_the_same_dark_keeps_the_word_for_who_joins() {
    let _serial = crate::media_share::test_serial();
    let mut r = rig("M6-CAPTURE-WAITS-JOIN").await;
    let waits = Arc::new(AtomicBool::new(true));
    r.st.capturer = Box::new(Parked(waits.clone(), WaitFor::DisplayOld));
    let (pc, pipeline) = (r.pc.clone(), r.pipeline.clone());
    let seen = Arc::new(Seen::default());
    let (tx, rx) = mpsc::channel(8);
    let shell = tokio::spawn(run(r.st, Fake::new(&seen), rx));
    tx.send(real()).await.expect("the shell listens");
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (why, _) = pipeline.kept_wait().expect("the viewers are told");
    assert_eq!(why, WaitFor::DisplayOld);

    for picture in 0..3 {
        tx.send(real()).await.expect("the shell listens");
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(60)).await;
            let (why, _) = pipeline
                .kept_wait()
                .unwrap_or_else(|| panic!("who joins at picture {picture} hears nothing"));
            assert_eq!(why, WaitFor::DisplayOld);
        }
    }
    waits.store(false, Ordering::SeqCst);
    tx.send(real()).await.expect("the shell listens");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pipeline.kept_wait(), None, "the display is on");

    tx.send(stopped()).await.expect("the shell listens");
    assert!(matches!(ended(shell).await, ExitWhy::Stopped));
    close(pc).await;
}

/// #5632 — a stage that is asked for a key frame again and again never falls
/// silent, as its own cell shows
/// (`the_picture_a_wait_lies_over_is_sent_until_it_is_out_and_no_longer`). The
/// viewers are told within 4 s all the same, and once: a second word would begin
/// the notice's hour anew.
///
/// Red: `owes_the_word` not asked at a tick at which the stage still sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_that_is_sent_on_and_on_gets_its_word() {
    let _serial = crate::media_share::test_serial();
    let mut r = rig("M6-CAPTURE-WAITS-ON").await;
    let waits = Arc::new(AtomicBool::new(true));
    r.st.capturer = Box::new(Parked(waits, WaitFor::DisplayOld));
    let (pc, pipeline) = (r.pc.clone(), r.pipeline.clone());
    let seen = Arc::new(Seen::default());
    let (tx, rx) = mpsc::channel(8);
    let shell = tokio::spawn(run(r.st, Fake::new(&seen), rx));
    let (from, mut real) = (Instant::now(), true);
    let mut told: Option<(Duration, Duration)> = None;
    while from.elapsed() < Duration::from_secs(30) {
        tx.send(StageEvent::Dropped {
            at: Instant::now(),
            why: DropWhy::ViewerSkip,
            real: std::mem::take(&mut real),
            motion: Vec::new(),
            damage_pm: None,
            stalled: false,
            stalls_total: 0,
        })
        .await
        .expect("the shell listens");
        tokio::time::sleep(Duration::from_millis(60)).await;
        let Some((why, left)) = pipeline.kept_wait() else {
            continue;
        };
        assert_eq!(why, WaitFor::DisplayOld);
        let (at, until) = (from.elapsed(), from.elapsed() + left);
        let (_, first) = *told.get_or_insert((at, until));
        assert!(
            until.abs_diff(first) < Duration::from_millis(500),
            "told again at {at:?}"
        );
    }
    let (at, _) = told.expect("the picture passes for live");
    assert!(at <= Duration::from_secs(4), "told at {at:?}");
    tx.send(stopped()).await.expect("the shell listens");
    assert!(matches!(ended(shell).await, ExitWhy::Stopped));
    close(pc).await;
}

/// The pump's end of a stage whose capture waits for `1` while `0` is set.
struct Parked(Arc<AtomicBool>, WaitFor);

#[async_trait::async_trait]
impl ScreenCapture for Parked {
    async fn next_frame(&mut self) -> anyhow::Result<Option<Frame>> {
        Ok(None)
    }
    fn monitor_count(&self) -> u8 {
        1
    }
    fn refresh_hz(&self) -> Option<u16> {
        None
    }
    fn waits_for(&self) -> Option<WaitFor> {
        self.0.load(Ordering::SeqCst).then_some(self.1)
    }
}

/// #5632 — `ROOMLERD_MEDIA_WAITING=0`: the shell tells nobody that its
/// capture waits. That the keepalives go on there is the encode stage's own
/// cell (`a_wait_that_nobody_is_told_of_keeps_the_keepalives`). In a child of
/// this test program, whose switch is off.
///
/// Red: the switch not asked in `CaptureWait::hold_while`.
#[test]
fn with_the_notice_switched_off_nobody_is_told() {
    const CHILD: &str = "ROOMLERD_TEST_SHELL_WAITS";
    const READ: &str = "told with the switch off:";
    if std::env::var_os(CHILD).is_none() {
        let module = module_path!().split_once("::").unwrap().1;
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(format!(
                "{module}::with_the_notice_switched_off_nobody_is_told"
            ))
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .env("ROOMLERD_MEDIA_WAITING", "0")
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{said}");
        assert!(said.contains(&format!("{READ} false")), "{said}");
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let _serial = crate::media_share::test_serial();
        let mut r = rig("M6-CAPTURE-WAITS-OFF").await;
        r.st.capturer = Box::new(Parked(
            Arc::new(AtomicBool::new(true)),
            WaitFor::DisplayWake,
        ));
        let (pc, pipeline) = (r.pc.clone(), r.pipeline.clone());
        let seen = Arc::new(Seen::default());
        let (tx, rx) = mpsc::channel(8);
        let shell = tokio::spawn(run(r.st, Fake::new(&seen), rx));
        tokio::time::sleep(super::super::CaptureWait::QUIET_BEFORE_TELL * 2).await;
        println!("{READ} {}", pipeline.kept_wait().is_some());
        tx.send(stopped()).await.expect("the shell listens");
        assert!(matches!(ended(shell).await, ExitWhy::Stopped));
        close(pc).await;
    });
}

/// Property 6 (FR-135 R4b, FR-80) — a capture that stopped for any other
/// reason than the person at the screen: `after_exit` returns, the plan stops
/// with `no_capture` and the capture's words, and the pipeline keeps FR-80's
/// notice for its followers and for the viewers that join later
/// (`tell_unavailable`). The owner's own viewer is told by a notice task on its
/// control channel, which this rig has none of, so that send is not read here.
///
/// Red: `pipeline.tell_unavailable(&reason)` removed from `after_exit` (the
/// pipeline keeps nothing).
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): no FR-80 notice kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capture_that_stopped_tells_the_viewers_and_stops_the_plan() {
    let _serial = crate::media_share::test_serial();
    let r = rig("M6-CAPTURE-STOPPED").await;
    let pc = r.pc.clone();
    let session_id = r.session_id;
    crate::media_plan::m6_probe::register(session_id);
    let why = ExitWhy::CaptureStopped(anyhow::anyhow!("m6: the capture died"));
    let reg = RcSessionRegistry::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        after_exit(&why, session_id, &r.control_dc, &r.pipeline, &reg),
    )
    .await
    .expect("it returns: only a stop at the screen holds");
    let plan = crate::media_plan::m6_probe::take(session_id).expect("the plan we registered");
    let stop = plan.stopped.expect("the plan says the capture stopped");
    assert_eq!(stop.why, "no_capture");
    assert!(stop.detail.contains("m6: the capture died"), "{stop:?}");
    let kept = crate::media_share::m6_probe::kept_unavailable(&r.pipeline)
        .expect("FR-80's notice, kept for the followers and the viewers that join later");
    assert!(
        kept.detail.contains("m6: the capture died"),
        "{:?}",
        kept.detail
    );
    drop(r.st);
    close(pc).await;
}

/// Property 6 (FR-93 P6c) — a capture the person at the screen stopped ends
/// the session as their Disconnect does: the session's kill channel gets
/// `ShareStop`, `after_exit` never returns (the teardown aborts it), and
/// nothing says the capture is unavailable: no `no_capture` in the plan, no
/// FR-80 notice kept.
///
/// Red: `after_exit`'s `crate::capture::stopped_at_screen(e)` made a check
/// that never holds (`e.is::<std::io::Error>()`): it returns at once with
/// FR-80's notice, and the session is never ended.
///
/// Seen red: CI run 49608585367, job 152771709236 (mutation vehicle #5016, its
/// second push): no Disconnect within 5 s (`Elapsed`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_capture_stopped_at_the_screen_ends_the_session_and_tells_no_fault() {
    let _serial = crate::media_share::test_serial();
    let r = rig("M6-AT-SCREEN").await;
    let pc = r.pc.clone();
    let session_id = r.session_id;
    crate::media_plan::m6_probe::register(session_id);
    let reg = RcSessionRegistry::new();
    let (kill, mut killed) = mpsc::channel(4);
    reg.insert(
        session_id,
        "viewer".into(),
        "view|input".into(),
        "org".into(),
        kill,
    );
    let ending = tokio::spawn({
        let (control_dc, pipeline, reg) = (r.control_dc.clone(), r.pipeline.clone(), reg.clone());
        async move {
            let why = ExitWhy::CaptureStopped(anyhow::Error::new(crate::capture::StoppedAtScreen));
            after_exit(&why, session_id, &control_dc, &pipeline, &reg).await;
        }
    });
    let order = tokio::time::timeout(Duration::from_secs(5), killed.recv())
        .await
        .expect("the session's Disconnect, in time");
    assert_eq!(order, Some((session_id, Via::ShareStop)));
    assert!(
        !ending.is_finished(),
        "it never returns: the session's teardown aborts it"
    );
    let plan = crate::media_plan::m6_probe::take(session_id).expect("the plan we registered");
    assert!(plan.stopped.is_none(), "no capture fault: {plan:?}");
    assert!(
        crate::media_share::m6_probe::kept_unavailable(&r.pipeline).is_none(),
        "no FR-80 notice"
    );
    ending.abort();
    let _ = ending.await;
    drop(r.st);
    close(pc).await;
}
