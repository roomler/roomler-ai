// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 #5033 — what a staged VP9-444 capture pays for two clocks: its
//! backend's own gate inside each ask of R4b's cadence (`Pacer::Own`, every
//! VP9-444 open today), against the cadence alone (`Pacer::Stage`, which
//! `high_refresh` would hand it). VP9-444 runs at 30 or 60
//! (`vp9_444_target_fps`), so R12 cannot buy it a rate above 60: one clock is
//! worth building only if two cost frames or spread.
//!
//! Each arm is a capture whose `next_frame` is its backend's, copied with its
//! gate as the backend runs it, over a screen that changes at every refresh of
//! a panel (a thread, as the compositor). The capture runs on R4b's stage
//! (`capture::stage::start`, its cadence and, paced by the stage, its fine
//! wait), and the stage's reader feeds the encode stage on libvpx
//! (`stage_vp9_cells::Harness`, VP9 4:4:4). Read three series: the frames the
//! capture handed the stage (the two clocks' own effect), the frames the
//! encoder took (their capture instants), and the records the sink took. The
//! frames are 320×180 so that a debug build's encoder keeps up at 60 and the
//! encoder's series reads the capture's; at 960×540 it ran 24 a second on
//! every arm, gate or none.
//!
//! | Arm | `next_frame`, copied from |
//! |---|---|
//! | WGC, stage / legacy / slot-first | `wgc_backend`: `next_frame`, `next_frame_slot_first` |
//! | scrap on X11, stage / the period from the ask | `scrap_backend::next_frame` (Linux, macOS); XShm always hands a frame |
//! | scrap on DXGI, stage / the period from the arrival | `scrap_backend::next_frame` (Windows), `capture_one_blocking`'s 2 ms poll for a new frame |
//! | SYSTEM GDI, stage / the bucket | `system_context::capture_pump::worker_main`'s `gdi_gate_at` |
//!
//! The grab costs are assumptions, named in each arm: XShm's copy 3 ms, DXGI's
//! copy 2 ms, GDI's BitBlt 8 ms. WGC's delivery is every refresh: Windows'
//! own 16 ms floor at 60 and below (`gate::min_update_interval_100ns`) is the
//! same on both arms, so it is left out.
//!
//! The second reading runs the same arms on the FFmpeg DataChannel pump's
//! staged path, with `high_refresh` off, where every staged FFmpeg session
//! runs two clocks today (R12 hands the pace to the stage only on
//! `high_refresh`): its consumer is the pump's own loop, which tells the
//! stage `pace(None)` and `due(None)` while its encoder keeps up, takes the
//! newest frame (`StagedCapture::next_frame`), and encodes it in a modelled
//! 4 ms. The capture side, the clocks, is the same code on either pump.
//!
//! `#[ignore]`d: each measures time for about eight minutes. Run one alone:
//! `cargo test -p roomlerd --features vp9-444,vp9-444-bindgen --lib --
//! two_clocks --ignored --nocapture --test-threads=1` (both), or name
//! `two_clocks_against_one_on_ffmpegs_staged_path`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use roomler_ai_remote_control::models::ChromaFormat;

use crate::capture::gate::{SlotFirst, legacy_period};
use crate::capture::{Frame, ScreenCapture};
use crate::encode::stage::{FrameSource, StageEvent, Taken};
use crate::encode::stage_vp9::{VpxOpener, VpxSession, VpxTelemetry};
use crate::encode::stage_vp9_cells::{Harness, frame, plan};

const DIMS: (u32, u32) = (320, 180);
/// The encoder's open and the first frames, left out of the reading.
const WARM: Duration = Duration::from_millis(1500);
const MEASURE: Duration = Duration::from_secs(6);
/// WGC's bounded wait for a delivery (`wgc_backend::NEXT_FRAME_TIMEOUT`), and
/// scrap's budget (`capture_one_blocking`).
const BUDGET: Duration = Duration::from_millis(100);
/// `capture_one_blocking`'s poll while DXGI has nothing new.
const POLL: Duration = Duration::from_millis(2);

/// The screen, changing at every refresh: the newest refresh's number, and
/// WGC's wake for its waiter (`notify_waiters`, as its handler's).
struct Panel {
    hz: u32,
    newest: AtomicU64,
    notify: tokio::sync::Notify,
    stop: AtomicBool,
}

impl Panel {
    fn start(hz: u32) -> (Arc<Self>, std::thread::JoinHandle<()>) {
        let panel = Arc::new(Panel {
            hz,
            newest: AtomicU64::new(0),
            notify: tokio::sync::Notify::new(),
            stop: AtomicBool::new(false),
        });
        let p = Arc::clone(&panel);
        let join = std::thread::spawn(move || {
            let (start, refresh_ns) = (Instant::now(), 1_000_000_000 / u64::from(hz));
            let mut seq = 0u64;
            while !p.stop.load(Ordering::Acquire) {
                seq += 1;
                let at = start + Duration::from_nanos(refresh_ns * seq);
                let now = Instant::now();
                if at > now {
                    std::thread::sleep(at - now);
                }
                p.newest.store(seq, Ordering::Release);
                p.notify.notify_waiters();
            }
        });
        (panel, join)
    }

    fn now(&self) -> u64 {
        self.newest.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Wgc,
    /// scrap on X11: XShm hands the framebuffer at every grab.
    ScrapX11,
    /// scrap on Windows: DXGI hands a frame only once the screen changed.
    ScrapDxgi,
    /// The SYSTEM-context GDI arm: a BitBlt at every ask.
    Gdi,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    /// `Pacer::Stage`: no gate of the backend's own.
    Stage,
    /// WGC's legacy gate, and scrap's period at 60 and below.
    Period,
    /// WGC's slot-first bucket (`ROOMLERD_CAPTURE_GATE=slot_first`), and
    /// GDI's bucket.
    Bucket,
}

#[derive(Clone, Copy, Debug)]
struct Arm {
    backend: Backend,
    gate: Gate,
}

impl Arm {
    fn name(self) -> String {
        let gate = match (self.backend, self.gate) {
            (_, Gate::Stage) => "stage alone",
            (Backend::Wgc, Gate::Period) => "+ legacy gate",
            (Backend::Wgc, Gate::Bucket) => "+ slot-first gate",
            (Backend::ScrapX11, _) => "+ period from the ask",
            (Backend::ScrapDxgi, _) => "+ period from the arrival",
            (Backend::Gdi, _) => "+ GDI bucket",
        };
        let backend = match self.backend {
            Backend::Wgc => "WGC",
            Backend::ScrapX11 => "scrap X11 (3 ms)",
            Backend::ScrapDxgi => "scrap DXGI (2 ms)",
            Backend::Gdi => "GDI (8 ms)",
        };
        format!("{backend} {gate}")
    }

    /// The copy a pull backend's grab costs.
    fn grab(self) -> Duration {
        match self.backend {
            Backend::Wgc => Duration::ZERO,
            Backend::ScrapX11 => Duration::from_millis(3),
            Backend::ScrapDxgi => Duration::from_millis(2),
            Backend::Gdi => Duration::from_millis(8),
        }
    }

    /// Whether the panel's rate reaches this arm: only a backend that waits
    /// for the screen to change.
    fn reads_the_panel(self) -> bool {
        matches!(self.backend, Backend::Wgc | Backend::ScrapDxgi)
    }
}

/// An arm's capture: its backend's `next_frame` with its gate.
struct Gated {
    arm: Arm,
    panel: Arc<Panel>,
    fps: u32,
    /// The legacy gate's last call (WGC), or scrap's last ask or arrival.
    last: Option<Instant>,
    bucket: Option<SlotFirst>,
    /// The newest refresh handed: WGC's slot, DXGI's "nothing new".
    taken: u64,
    ring: Arc<Vec<Frame>>,
    /// When each frame was handed to the stage.
    handed: Arc<Mutex<Vec<Instant>>>,
}

impl Gated {
    fn new(
        arm: Arm,
        panel: Arc<Panel>,
        fps: u32,
        ring: Arc<Vec<Frame>>,
        handed: Arc<Mutex<Vec<Instant>>>,
    ) -> Self {
        let taken = panel.now();
        Self {
            arm,
            panel,
            fps,
            last: None,
            bucket: (arm.gate == Gate::Bucket).then(|| SlotFirst::new(fps)),
            taken,
            ring,
            handed,
        }
    }

    fn frame(&self, seq: u64) -> Frame {
        let mut f = self.ring[(seq % self.ring.len() as u64) as usize].clone();
        f.monotonic_us = seq;
        f
    }

    /// WGC's slot: the newest delivery not yet taken.
    fn slot(&mut self) -> Option<Frame> {
        let newest = self.panel.now();
        (newest > self.taken).then(|| {
            self.taken = newest;
            self.frame(newest)
        })
    }

    /// WGC's wait for its handler's wake, bounded; then the slot.
    async fn delivery(&mut self) -> Option<Frame> {
        let panel = Arc::clone(&self.panel);
        let notified = panel.notify.notified();
        tokio::pin!(notified);
        if tokio::time::timeout(BUDGET, &mut notified).await.is_err() {
            return None;
        }
        self.slot()
    }

    /// The legacy period's sleep: the rest of a whole-millisecond period
    /// since `last`.
    async fn sleep_out_the_period(&self) {
        if let Some(last) = self.last {
            let (elapsed, period) = (last.elapsed(), legacy_period(self.fps));
            if elapsed < period {
                #[allow(
                    clippy::unchecked_time_subtraction,
                    reason = "elapsed < period, one read of the clock"
                )]
                tokio::time::sleep(period - elapsed).await;
            }
        }
    }

    /// A pull backend's grab, on its worker in the backend and here on the
    /// stage's thread, which awaits it either way.
    fn grab(&mut self) -> Option<Frame> {
        if self.arm.backend == Backend::ScrapDxgi {
            let deadline = Instant::now() + BUDGET;
            while self.panel.now() <= self.taken {
                if Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(POLL);
            }
        }
        std::thread::sleep(self.arm.grab());
        let seq = self.panel.now();
        self.taken = seq;
        Some(self.frame(seq))
    }

    async fn wgc(&mut self) -> Option<Frame> {
        if self.arm.gate == Gate::Period {
            // `next_frame`: the period first, then the slot.
            self.sleep_out_the_period().await;
            self.last = Some(Instant::now());
            return match self.slot() {
                Some(f) => Some(f),
                None => self.delivery().await,
            };
        }
        // `next_frame_slot_first`: the slot first, its bucket after.
        let mut got = self.slot();
        if got.is_none() {
            got = self.delivery().await;
        }
        let mut f = got?;
        if let Some(wait) = self.bucket.as_ref().map(|b| b.wait(Instant::now()))
            && !wait.is_zero()
        {
            tokio::time::sleep(wait).await;
            if let Some(newer) = self.slot() {
                f = newer;
            }
        }
        if let Some(b) = self.bucket.as_mut() {
            b.took(Instant::now());
        }
        Some(f)
    }

    async fn scrap(&mut self) -> Option<Frame> {
        if self.arm.gate == Gate::Period {
            self.sleep_out_the_period().await;
        }
        let asked = Instant::now();
        let got = self.grab();
        if self.arm.gate == Gate::Period {
            // FR-107 P2b: Linux and macOS time the period from the ask,
            // Windows from the arrival.
            self.last = Some(if self.arm.backend == Backend::ScrapX11 {
                asked
            } else {
                Instant::now()
            });
        }
        got
    }

    fn gdi(&mut self) -> Option<Frame> {
        if let Some(wait) = self.bucket.as_ref().map(|b| b.wait(Instant::now()))
            && !wait.is_zero()
        {
            std::thread::sleep(wait);
        }
        let got = self.grab();
        if let Some(b) = self.bucket.as_mut() {
            b.took(Instant::now());
        }
        got
    }
}

#[async_trait::async_trait]
impl ScreenCapture for Gated {
    async fn next_frame(&mut self) -> Result<Option<Frame>> {
        let got = match self.arm.backend {
            Backend::Wgc => self.wgc().await,
            Backend::ScrapX11 | Backend::ScrapDxgi => self.scrap().await,
            Backend::Gdi => self.gdi(),
        };
        if got.is_some() {
            self.handed.lock().expect("handed").push(Instant::now());
        }
        Ok(got)
    }

    fn monitor_count(&self) -> u8 {
        1
    }

    fn set_target_fps(&mut self, fps: u32) {
        if fps != self.fps {
            self.fps = fps;
            self.bucket = (self.arm.gate == Gate::Bucket).then(|| SlotFirst::new(fps));
        }
    }

    fn paced_by_stage(&self) -> bool {
        self.arm.gate == Gate::Stage
    }

    fn backend(&self) -> &'static str {
        "two-clocks"
    }

    fn refresh_hz(&self) -> Option<u16> {
        u16::try_from(self.panel.hz).ok()
    }
}

/// The reader, with the capture instant of each frame the encoder takes.
struct Recorded<F> {
    inner: F,
    took: Arc<Mutex<Vec<Instant>>>,
}

impl<F: FrameSource> FrameSource for Recorded<F> {
    fn take(&mut self, deadline: Instant) -> Taken {
        let taken = self.inner.take(deadline);
        if let Taken::Frame(_, Some(at), _) = &taken {
            self.took.lock().expect("took").push(*at);
        }
        taken
    }
    fn set_output_cap(&mut self, cap: Option<(u32, u32)>) {
        self.inner.set_output_cap(cap);
    }
    fn waits_for(&self) -> Option<crate::capture::WaitFor> {
        self.inner.waits_for()
    }
    fn hold(&self) {
        self.inner.hold();
    }
    fn pace(&self, paced: Option<u32>) {
        self.inner.pace(paced);
    }
    fn due(&self, due: Option<Instant>) {
        self.inner.due(due);
    }
    fn keepalive(&mut self, kept: Arc<Frame>) -> Arc<Frame> {
        self.inner.keepalive(kept)
    }
}

/// A series of instants, read as a rate and the spread of its intervals.
#[derive(Clone, Copy, Debug)]
struct Spread {
    rate: f64,
    p50: f64,
    p90: f64,
    p99: f64,
    max: f64,
}

impl Spread {
    fn of(stamps: &[Instant], from: Instant, to: Instant) -> Self {
        let s: Vec<Instant> = stamps
            .iter()
            .copied()
            .filter(|t| (from..to).contains(t))
            .collect();
        let mut gaps: Vec<f64> = s
            .windows(2)
            .map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0)
            .collect();
        gaps.sort_by(f64::total_cmp);
        let at = |q: f64| {
            gaps.get(((gaps.len() as f64 - 1.0) * q).round() as usize)
                .copied()
                .unwrap_or(f64::NAN)
        };
        Spread {
            rate: s.len() as f64 / (to - from).as_secs_f64(),
            p50: at(0.5),
            p90: at(0.9),
            p99: at(0.99),
            max: gaps.last().copied().unwrap_or(f64::NAN),
        }
    }

    /// The hub's bar: under 95 % of the target, or a p90 interval over 1.5
    /// periods.
    fn fails(&self, fps: u32) -> bool {
        let period = 1000.0 / f64::from(fps);
        self.rate < 0.95 * f64::from(fps) || self.p90 > 1.5 * period
    }
}

struct Reading {
    handed: Spread,
    took: Spread,
    sent: Spread,
}

/// Who takes the stage's frames.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Consumer {
    /// The encode stage on libvpx (VP9-444).
    Vp9EncodeStage,
    /// The FFmpeg DataChannel pump's loop with its stage
    /// (`media_pump_ffmpeg_dc`), its encode modelled.
    FfmpegPump,
}

/// The FFmpeg pump's encode, modelled: its encoder keeps up, so its governor
/// does not pace and the stage runs its own cadence.
const FFMPEG_ENCODE: Duration = Duration::from_millis(4);

/// The FFmpeg DataChannel pump's loop on a staged session, as it runs it
/// while its encoder keeps up: the stage's cadence follows no pace of its own
/// and no due (`s.pace(governor.paced_fps())`, `s.due(pace_grid.due())`), the
/// newest frame is taken, and encoded. When each frame was taken.
async fn ffmpeg_pump(
    staged: &mut Box<dyn ScreenCapture>,
    stage: &crate::capture::stage::Stage,
    until: Instant,
) -> Vec<Instant> {
    let mut took = Vec::new();
    while Instant::now() < until {
        stage.pace(None);
        stage.due(None);
        match staged.next_frame().await {
            Ok(Some(_)) => {
                took.push(Instant::now());
                tokio::time::sleep(FFMPEG_ENCODE).await;
            }
            Ok(None) => {}
            Err(e) => panic!("the stage ended: {e}"),
        }
    }
    took
}

fn run(arm: Arm, fps: u32, hz: u32, ring: &Arc<Vec<Frame>>, consumer: Consumer) -> Reading {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime");
    let _in = runtime.enter();
    let (panel, compositor) = Panel::start(hz);
    let handed = Arc::new(Mutex::new(Vec::new()));
    let capture = Gated::new(
        arm,
        Arc::clone(&panel),
        fps,
        Arc::clone(ring),
        Arc::clone(&handed),
    );
    let (mut staged, stage) = crate::capture::stage::start(
        Box::new(capture),
        fps,
        "two-clocks",
        Box::new(|_| {
            Box::pin(async {
                let none: Box<dyn ScreenCapture> = Box::new(crate::capture::NoopCapture::new());
                none
            })
        }),
        Box::new(|_: &'static str, _: &'static str, _: &str| {}),
    );
    let stage = stage.expect("a stage");
    if consumer == Consumer::FfmpegPump {
        let started = Instant::now();
        let (from, to) = (started + WARM, started + WARM + MEASURE);
        let took = runtime.block_on(ffmpeg_pump(
            &mut staged,
            &stage,
            to + Duration::from_millis(100),
        ));
        drop(staged);
        drop(stage);
        panel.stop.store(true, Ordering::Release);
        compositor.join().expect("the compositor");
        drop(_in);
        runtime.shutdown_timeout(Duration::from_secs(1));
        let handed = handed.lock().expect("handed").clone();
        let took = Spread::of(&took, from, to);
        return Reading {
            handed: Spread::of(&handed, from, to),
            sent: Spread::of(&[], from, to),
            took,
        };
    }
    let took = Arc::new(Mutex::new(Vec::new()));
    let source = Recorded {
        inner: stage.reader(),
        took: Arc::clone(&took),
    };
    let session = VpxSession {
        layering: crate::encode::layering::Layering::default(),
        base_cpu_used: 6,
        direct_max_q: 16,
        scene_kf: false,
    };
    let mut first = plan(DIMS, 1);
    first.fps = fps;
    first.stage.open_fps = fps;
    first.stage.swap_fps = fps;
    first.stage.chroma = ChromaFormat::Yuv444;
    let mut h = Harness::start(
        VpxOpener::new(session, Arc::new(VpxTelemetry::default())),
        source,
        first,
    );
    *h.sink.stamps.lock().expect("stamps") = Some(Vec::new());
    let started = Instant::now();
    let (from, to) = (started + WARM, started + WARM + MEASURE);
    while Instant::now() < to + Duration::from_millis(100) {
        let Some(ev) = h.next(Duration::from_millis(20)) else {
            continue;
        };
        match h.drive(ev, 2_000_000) {
            Some(StageEvent::Fault { what, .. }) => panic!("a fault: {what:?}"),
            Some(StageEvent::Exited { why }) => panic!("the stage ended: {why:?}"),
            _ => {}
        }
    }
    let sent = h
        .sink
        .stamps
        .lock()
        .expect("stamps")
        .take()
        .unwrap_or_default();
    h.finish();
    drop(staged);
    drop(stage);
    panel.stop.store(true, Ordering::Release);
    compositor.join().expect("the compositor");
    drop(_in);
    runtime.shutdown_timeout(Duration::from_secs(1));
    let took = took.lock().expect("took").clone();
    let handed = handed.lock().expect("handed").clone();
    Reading {
        handed: Spread::of(&handed, from, to),
        took: Spread::of(&took, from, to),
        sent: Spread::of(&sent, from, to),
    }
}

/// #5033's RED read: every arm at 30 and 60, the gate's arm beside the stage's
/// alone, two rounds (the second in reverse order), printed as a table.
#[test]
#[ignore = "measures time for about eight minutes: #5033's two-clock reading"]
fn two_clocks_against_one_for_a_staged_vp9_444_capture() {
    read(Consumer::Vp9EncodeStage);
}

/// The same reading on the FFmpeg pump's staged path, `high_refresh` off
/// (FR-167 D34's RED, proposed in §5.1): the gate's arm is what every staged
/// FFmpeg session runs today, the stage's alone what D34 would hand it.
#[test]
#[ignore = "measures time for about eight minutes: D34's two-clock reading"]
fn two_clocks_against_one_on_ffmpegs_staged_path() {
    read(Consumer::FfmpegPump);
}

/// FR-167 D34 (#5035) — each backend's gate as the product decides it for a
/// staged, paced open under the session's `rc_media_canary`
/// (`pace::dc_open`), never an arm picked by hand: the stage alone where the
/// open hands the pace over, and otherwise the gate the backend opens with
/// (WGC's `Pacer::at_open`, scrap's `pull_gates`, the GDI arm's bucket).
fn decided(backend: Backend, fps: u32, canary: &str) -> Arm {
    use crate::capture::gate::{GateMode, Pacer, pull_gates};
    let paths = crate::media_paths::resolve(
        &crate::media_paths::parse(None),
        &crate::media_paths::parse(Some(canary)),
    );
    let open = crate::capture::pace::dc_open(true, true, &paths, bson::oid::ObjectId::new());
    let handed = open.paced_by_stage;
    let gate = match backend {
        Backend::Wgc => match Pacer::at_open(handed) {
            Pacer::Stage => Gate::Stage,
            Pacer::Own(GateMode::Legacy) => Gate::Period,
            Pacer::Own(GateMode::SlotFirst) => Gate::Bucket,
        },
        Backend::ScrapX11 | Backend::ScrapDxgi => {
            if pull_gates(handed, fps).0.is_zero() {
                Gate::Stage
            } else {
                Gate::Period
            }
        }
        // `capture_pump::runs_a_gdi_bucket`: the bucket on every open the
        // stage does not pace.
        Backend::Gdi if handed => Gate::Stage,
        Backend::Gdi => Gate::Bucket,
    };
    Arm { backend, gate }
}

/// FR-167 D34 (#5035), red before `one_clock` and green after: with
/// `rc_media_canary=capture_wait,capture_stage,one_clock` a staged capture on
/// the FFmpeg pump's path is paced by its stage alone, so every backend hands
/// the stage its target, 30 and 60 a second, to within 1 %: the two-clock
/// arms of #5033's reading lost 2-15 % (WGC's legacy gate 96-98 %, scrap on
/// DXGI 85-92 %). Without `one_clock` each keeps its own gate, read beside it
/// for the gain and not asserted: that is the off arm, the decision of which
/// `pace`'s cells pin.
#[test]
#[ignore = "measures time for about three minutes: D34's one-clock reading"]
fn with_one_clock_every_staged_arm_reads_its_target() {
    const ON: &str = "capture_wait,capture_stage,one_clock";
    const OFF: &str = "capture_wait,capture_stage";
    let ring: Arc<Vec<Frame>> = Arc::new((0..4).map(|t| frame(DIMS.0, DIMS.1, t * 7919)).collect());
    let (mut rows, mut misses) = (Vec::new(), Vec::new());
    for fps in [30, 60] {
        for backend in [
            Backend::Wgc,
            Backend::ScrapX11,
            Backend::ScrapDxgi,
            Backend::Gdi,
        ] {
            for hz in [60, 144] {
                for (keys, canary) in [("one_clock", ON), ("off", OFF)] {
                    let arm = decided(backend, fps, canary);
                    if hz != 60 && !arm.reads_the_panel() {
                        continue;
                    }
                    let r = run(arm, fps, hz, &ring, Consumer::FfmpegPump);
                    let row = format!(
                        "| {keys} | {} | {fps} | {hz} | {:.2} | {:.1} / {:.1} | {:.2} | {:.1} |",
                        arm.name(),
                        r.handed.rate,
                        r.handed.p50,
                        r.handed.p90,
                        r.took.rate,
                        r.took.p90,
                    );
                    eprintln!("one-clock: {row}");
                    rows.push(row);
                    let floor = 0.99 * f64::from(fps);
                    if keys == "one_clock"
                        && (arm.gate != Gate::Stage
                            || r.handed.rate < floor
                            || r.took.rate < floor
                            || r.handed.fails(fps))
                    {
                        misses.push(format!(
                            "{} at {fps} on {hz} Hz: {:?} gate, {:.2} handed, {:.2} taken, p90 {:.1} ms",
                            arm.name(),
                            arm.gate,
                            r.handed.rate,
                            r.took.rate,
                            r.handed.p90
                        ));
                    }
                }
            }
        }
    }
    eprintln!(
        "\n| Keys | Arm | Target | Panel Hz | Captured /s | Captured p50 / p90, ms | The pump took /s | Took p90, ms |\n|---|---|---|---|---|---|---|---|"
    );
    for row in &rows {
        eprintln!("{row}");
    }
    assert!(
        misses.is_empty(),
        "with one_clock, each arm under its target or on a gate of its own:\n{}",
        misses.join("\n")
    );
}

fn read(consumer: Consumer) {
    let ring: Arc<Vec<Frame>> = Arc::new((0..4).map(|t| frame(DIMS.0, DIMS.1, t * 7919)).collect());
    let mut arms = Vec::new();
    for backend in [
        Backend::Wgc,
        Backend::ScrapX11,
        Backend::ScrapDxgi,
        Backend::Gdi,
    ] {
        let gates: &[Gate] = match backend {
            Backend::Wgc => &[Gate::Stage, Gate::Period, Gate::Bucket],
            Backend::ScrapX11 | Backend::ScrapDxgi => &[Gate::Stage, Gate::Period],
            Backend::Gdi => &[Gate::Stage, Gate::Bucket],
        };
        for &gate in gates {
            arms.push(Arm { backend, gate });
        }
    }
    let mut rows = Vec::new();
    for round in 0..2 {
        for fps in [30, 60] {
            for hz in [60, 144] {
                let order: Vec<Arm> = if round == 0 {
                    arms.clone()
                } else {
                    arms.iter().rev().copied().collect()
                };
                for arm in order {
                    if hz != 60 && !arm.reads_the_panel() {
                        continue;
                    }
                    let r = run(arm, fps, hz, &ring, consumer);
                    let row = format!(
                        "| {} | {fps} | {} | {:.2} | {:.1} / {:.1} / {:.1} / {:.1} | {:.2} | {:.1} / {:.1} | {} | {} |",
                        arm.name(),
                        if arm.reads_the_panel() {
                            hz.to_string()
                        } else {
                            "-".into()
                        },
                        r.handed.rate,
                        r.handed.p50,
                        r.handed.p90,
                        r.handed.p99,
                        r.handed.max,
                        r.took.rate,
                        r.took.p50,
                        r.took.p90,
                        match consumer {
                            Consumer::Vp9EncodeStage => format!("{:.2}", r.sent.rate),
                            Consumer::FfmpegPump => "-".into(),
                        },
                        if r.handed.fails(fps) || r.took.fails(fps) {
                            "**over the bar**"
                        } else {
                            "within"
                        },
                    );
                    eprintln!("two-clocks round {round}: {row}");
                    rows.push(row);
                }
            }
        }
    }
    let taker = match consumer {
        Consumer::Vp9EncodeStage => "Encoded",
        Consumer::FfmpegPump => "The pump took",
    };
    eprintln!(
        "\n| Arm | Target | Panel Hz | Captured /s | Captured interval p50 / p90 / p99 / max, ms | {taker} /s | {taker} p50 / p90, ms | Sent /s | The bar |\n|---|---|---|---|---|---|---|---|---|"
    );
    for row in &rows {
        eprintln!("{row}");
    }
}
