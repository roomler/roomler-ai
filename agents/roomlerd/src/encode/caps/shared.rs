// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 R5 — the `gpu-shared` phase: the child that proves a cell's GPU
//! input on device B of the two-device hand-off (`capture::gpu_shared`), the
//! parent's run of it, and the process's one proof the gate reads.
//!
//! ## Why a child
//!
//! A form no child has opened never opens in the daemon (`encoder-cells` §1).
//! The two-device form is driver work no other phase does: a second D3D11
//! device on the capture's adapter, keyed-mutex textures shared between the
//! two by NT handle, and a QSV encoder whose frame pool is derived from device
//! B. A fault in any of it belongs in a process that can die. So this child
//! runs it first: the same binary as `caps-probe`, in its own phase
//! (`ROOMLERD_CAPS_PHASE=gpu-shared`), with the same spawn, bounds, job tie and
//! kill as every probe child ([`child::run_command`]).
//!
//! ## When it runs (FR-167 D23: design E)
//!
//! Not at the start, and not in the probe: a media path's one read site is a
//! session's open, so `zero_copy_shared` stays a path a push may turn on. The
//! first session whose paths say `zero_copy_shared` asks ([`ensure`]), once per
//! process, and the child runs on a thread of its own. That session never
//! waits on it, and it stays on one device; the sessions after the answer take
//! device B for the cells it proved.
//!
//! Whatever the child answers is final for the process. A fault, a kill, a
//! hang, no answer or no spawn is [`Proof::Failed`]: logged once, and not asked
//! again until the next start. Unlike the probe's phases, an answer counts only
//! from a child that ended clean. Its last step tears down the slots and both
//! devices, as the daemon would at a session's end, so a fault after its answer
//! is a fault of the form too.
//!
//! | The gate reads (`gpu_input::plan`) | When |
//! |---|---|
//! | `not_asked` | no session has asked for the form in this process |
//! | `running` | the child is running |
//! | `not_proven` | the child ended clean, without this cell in its answer |
//! | `failed` | the child did not end clean, or never started |

use super::child::{self, Bounds, Ending, Try};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;

/// `ROOMLERD_CAPS_PHASE`'s value for this phase.
pub(super) const PHASE: &str = "gpu-shared";
/// Marks the child's answer: one line, a JSON [`Answer`].
const MARKER: &str = "ROOMLER_CAPS_GPU_SHARED:";
/// The child's inputs, as ONE variable it reads once: a JSON [`Input`] of the
/// QSV cells whose two-device form it proves and, from the smoke only, its
/// planted fault. Every `caps-probe` spawn removes the variable unless its
/// caller names it (`child::child_command`), so a service whose environment
/// carries one plants nothing.
pub(super) const INPUT_ENV: &str = "ROOMLERD_CAPS_GPU_SHARED_INPUT";
/// The steps the child announces, in order, as its `PROGRESS` lines
/// (`gpu-shared:<step>`) and the planted fault name them: an `open:<cell>`
/// and a `handoff:<cell>` for each cell.
pub(super) const STEPS: [&str; 5] = [
    "devices",
    "slots",
    "open:<cell>",
    "handoff:<cell>",
    "teardown",
];

/// The child's inputs ([`INPUT_ENV`]).
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Input {
    /// The QSV cells whose two-device form the child proves.
    #[serde(default)]
    cells: Vec<String>,
    /// The step to abort at: the smoke's planted fault. Absent, none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fault: Option<String>,
}

impl Input {
    /// What the child reads. Unset or unreadable, it is no cell and no fault.
    fn parse(text: Option<&str>) -> Self {
        text.and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default()
    }
}

/// What the child answers, once it has tried every cell.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Answer {
    /// The cells proven: opened on device B with GPU input, and the frames A
    /// handed over through the slots encoded to bytes.
    #[serde(default)]
    pub(crate) proven: Vec<String>,
    /// Every other cell asked, with the step it stopped at and why.
    #[serde(default)]
    pub(crate) refused: BTreeMap<String, String>,
    /// Why the devices or the slots were not made, when they were not: then
    /// no cell was tried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) setup: Option<String>,
}

/// The process's one `gpu-shared` proof ([`ensure`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Proof {
    /// No session has asked for the form in this process.
    NotAsked,
    /// The child is running.
    Running,
    /// The child ended clean, with this answer.
    Answered(Answer),
    /// The child ended any other way, or never started. Final for this
    /// process.
    Failed(String),
}

impl Proof {
    /// Whether `name`'s two-device form may open: `Err` names why not, as the
    /// gate's `gpu_shared:<why>` detail ([module docs](self)).
    #[cfg_attr(
        not(all(
            target_os = "windows",
            feature = "system-context",
            feature = "mf-encoder",
            feature = "scrap-capture",
            feature = "ffmpeg-encoder"
        )),
        allow(dead_code)
    )]
    pub(crate) fn admits(&self, name: &str) -> Result<(), &'static str> {
        match self {
            Proof::NotAsked => Err("not_asked"),
            Proof::Running => Err("running"),
            Proof::Answered(answer) if answer.proven.iter().any(|c| c == name) => Ok(()),
            Proof::Answered(_) => Err("not_proven"),
            Proof::Failed(_) => Err("failed"),
        }
    }

    /// FR-167 D31 (#5014) — why this proof covers no cell list at all, or
    /// `None` when it proved a cell. A proof that proved none admits no cell,
    /// so [`covers`] refuses every list against it, the empty one included,
    /// and a reader may stop here: the capture hold reads it before it walks
    /// the adapters (`capture::pace::shares_with`).
    pub(crate) fn proves_none(&self) -> Option<&'static str> {
        match self {
            Proof::NotAsked => Some("not_asked"),
            Proof::Running => Some("running"),
            Proof::Failed(_) => Some("failed"),
            Proof::Answered(answer) if answer.proven.is_empty() => Some("none_proven"),
            Proof::Answered(_) => None,
        }
    }
}

/// FR-167 D31 (#5014) — THE predicate of the two-device form: does `proof`
/// cover every one of `cells`, the proven GPU-input cells of the panel
/// adapter's vendor, and at least one? Two readers ask it, of the same cells
/// read by the same rule:
///
/// | Reader | Where | The panel's vendor from |
/// |---|---|---|
/// | the claim | `system_context::zero_copy_shared::claim`, at the capture's first open | the capture's device A |
/// | the capture hold | `capture::pace::shares_with`, at each capture open (FR-167 D32) | the adapter that owns the primary output, which device A is made on |
///
/// Before #5014 the hold asked whether the proof answered every cell it was
/// asked, and the two disagreed in the direction that lifts the hold: on an
/// NVIDIA-driven panel after an Intel session answered the proof, and for a
/// cell adopted after the proof. Such a session waited in its capture but
/// kept one device, so every frame was read back on the CPU for its life.
///
/// `Err` is the claim's word: `no_cell`, `running`, `failed`, or
/// `not_proven:<cell>` (the first cell the proof does not admit, a proof no
/// session asked included).
pub(crate) fn covers(cells: &[String], proof: &Proof) -> Result<(), String> {
    if cells.is_empty() {
        return Err("no_cell".into());
    }
    match proof {
        Proof::Running => Err("running".into()),
        Proof::Failed(_) => Err("failed".into()),
        Proof::NotAsked | Proof::Answered(_) => {
            match cells.iter().find(|c| proof.admits(c).is_err()) {
                Some(cell) => Err(format!("not_proven:{cell}")),
                None => Ok(()),
            }
        }
    }
}

impl std::fmt::Display for Proof {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Proof::NotAsked => f.write_str("not asked"),
            Proof::Running => f.write_str("running"),
            Proof::Answered(answer) => {
                if answer.proven.is_empty() {
                    f.write_str("proven: none")?;
                } else {
                    write!(f, "proven: {}", answer.proven.join(", "))?;
                }
                if let Some(setup) = &answer.setup {
                    write!(f, "; setup: {setup}")?;
                }
                for (cell, why) in &answer.refused {
                    write!(f, "; {cell}: {why}")?;
                }
                Ok(())
            }
            Proof::Failed(why) => write!(f, "failed: {why}"),
        }
    }
}

/// This process's proof: one per process, asked at most once ([`ensure`]).
static PROOF: Mutex<Proof> = Mutex::new(Proof::NotAsked);

fn lock(state: &Mutex<Proof>) -> std::sync::MutexGuard<'_, Proof> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `name`'s two-device form may open in this process: what the gate
/// reads at every GPU-input open on a marked device B (`gpu_input::plan`).
#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture",
        feature = "ffmpeg-encoder"
    )),
    allow(dead_code)
)]
pub(crate) fn admits(name: &str) -> Result<(), &'static str> {
    lock(&PROOF).admits(name)
}

/// The proof as it stands, asking nothing: what a pump's open reads
/// (`capture::pace::dc_capture_wait`), never starting the child.
pub(crate) fn current() -> Proof {
    lock(&PROOF).clone()
}

/// Ask for the proof, for the QSV `cells` whose GPU-input form the probe
/// proved: once per process. The first ask with a cell starts the child on a
/// thread of its own and answers [`Proof::Running`]: the session that asked
/// never waits on it, and stays on one device. Every later ask answers the
/// proof as it stands, and starts nothing. An ask with no cell asks nothing.
/// The caller in the daemon is a session's open in the SYSTEM worker's DXGI
/// arm (`system_context::zero_copy_shared`, R5 PR 2).
#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )),
    allow(dead_code)
)]
pub(crate) fn ensure(cells: &[String]) -> Proof {
    ensure_with(&PROOF, cells, |cells| proof_of(&run(&cells, None)))
}

/// Settles the proof as [`Proof::Failed`] if the proof's thread unwinds
/// before it settled (#4987, the review of R5 PR 1, note 2): the proof never
/// stays [`Proof::Running`] for good, and the failure is logged once.
struct SettleOnUnwind {
    state: &'static Mutex<Proof>,
    armed: bool,
}

impl Drop for SettleOnUnwind {
    fn drop(&mut self) {
        if self.armed {
            settle(
                self.state,
                Proof::Failed("the proof's thread panicked".into()),
            );
        }
    }
}

/// [`ensure`] on `state`, with `prove` as the child's run.
fn ensure_with(
    state: &'static Mutex<Proof>,
    cells: &[String],
    prove: impl FnOnce(Vec<String>) -> Proof + Send + 'static,
) -> Proof {
    let mut proof = lock(state);
    if *proof != Proof::NotAsked || cells.is_empty() {
        return proof.clone();
    }
    *proof = Proof::Running;
    drop(proof);
    let cells = cells.to_vec();
    // A thread of its own, never the runtime's blocking pool: a runtime's
    // shutdown waits on those (`encoder-cells` §1).
    let spawned = std::thread::Builder::new()
        .name("gpu-shared-proof".into())
        .spawn(move || {
            let mut guard = SettleOnUnwind { state, armed: true };
            let proof = prove(cells);
            guard.armed = false;
            settle(state, proof);
        });
    match spawned {
        Ok(_) => Proof::Running,
        Err(e) => {
            let failed = Proof::Failed(format!("no thread for the child: {e}"));
            settle(state, failed.clone());
            failed
        }
    }
}

/// The child's run has ended: say so once, plainly, and keep the proof.
fn settle(state: &Mutex<Proof>, proof: Proof) {
    match &proof {
        Proof::Answered(answer) if !answer.proven.is_empty() => tracing::info!(
            proof = %proof,
            "FR-167 R5: the gpu-shared form is proven in this process; later sessions take device B for these cells"
        ),
        Proof::Answered(_) | Proof::Failed(_) => tracing::warn!(
            proof = %proof,
            "FR-167 R5: the gpu-shared form is not proven in this process; sessions keep one device until the next start, and the daemon is unaffected (rc_media_legacy=zero_copy_shared turns the path off)"
        ),
        Proof::NotAsked | Proof::Running => {}
    }
    *lock(state) = proof;
}

/// Run one `gpu-shared` child for `cells`. `fault` is the smoke's planted
/// fault; the daemon's ask passes none.
fn run(cells: &[String], fault: Option<&str>) -> Result<child::Run, String> {
    // #3280 — a second child would only pile onto the same stuck driver.
    if child::stuck_children() > 0 {
        return Err("a probe child is still stuck in a driver".into());
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot resolve our own path: {e}"))?;
    let command = child::child_command(exe, &crate::encode::cells::learned(), &extra(cells, fault));
    #[cfg(test)]
    child::SPAWNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    child::run_command(&try_for(), command, Some(PHASE)).ok_or_else(|| "the spawn failed".into())
}

/// The child's environment on top of the probe's own: the phase, and its
/// [`Input`] as one variable.
fn extra(cells: &[String], fault: Option<&str>) -> Vec<(&'static str, String)> {
    let input = Input {
        cells: cells.to_vec(),
        fault: fault.map(str::to_string),
    };
    vec![
        (child::PHASE_ENV, PHASE.to_string()),
        // Strings: serialising them cannot fail.
        (INPUT_ENV, serde_json::to_string(&input).unwrap_or_default()),
    ]
}

fn never() -> bool {
    false
}

/// A first probe's bounds. The session that asked never waits for the child,
/// and no session's end stops it: its answer serves the sessions after. It is
/// not a first probe, so a stuck child takes nothing from Media Foundation at
/// its hang (`stuck_reaches_the_daemon` is a first probe's rule).
fn try_for() -> Try<'static> {
    Try {
        bounds: Bounds::FIRST,
        denied: Vec::new(),
        stop: &never,
        first: false,
    }
}

/// The proof one run leaves: an answer only from a child that ended clean
/// ([module docs](self)).
fn proof_of(ran: &Result<child::Run, String>) -> Proof {
    let run = match ran {
        Ok(run) => run,
        Err(why) => return Proof::Failed(format!("not started: {why}")),
    };
    let at = child::last_progress(&run.stdout)
        .map(|step| format!(" at {step}"))
        .unwrap_or_default();
    match &run.ending {
        Ending::Clean if run.cut_off => {
            Proof::Failed(format!("out of time: its output had not ended{at}"))
        }
        Ending::Clean => match parse_answer(&run.stdout) {
            Some(answer) => Proof::Answered(answer),
            None => Proof::Failed("it ended with no answer".into()),
        },
        Ending::Died {
            status,
            fault: true,
        } => Proof::Failed(format!("fault ({status}){at}")),
        Ending::Died {
            status,
            fault: false,
        } => Proof::Failed(format!("killed ({status}){at}")),
        Ending::Hung { gone } => Proof::Failed(format!(
            "out of time{at}{}",
            if *gone { "" } else { ", and it would not die" }
        )),
        Ending::Stopped { .. } => Proof::Failed(format!("stopped{at}")),
        // No child ran, so nothing is proven or refuted: the next session asks.
        Ending::Held => Proof::NotAsked,
    }
}

/// The child's marked answer in its output.
fn parse_answer(out: &str) -> Option<Answer> {
    let line = out.lines().find_map(|l| l.trim().strip_prefix(MARKER))?;
    serde_json::from_str(line).ok()
}

/// How the child announces its steps: through the probe child's one writer
/// (`child::emit`), flushed, so a death inside one names it
/// (`gpu-shared:<step>`). The planted fault aborts as its step is announced:
/// on Windows that is `0xC0000409`, a status on `child::is_fault`'s list, as a
/// driver's fault would leave.
#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture",
        feature = "ffmpeg-encoder"
    )),
    allow(dead_code)
)]
struct Steps {
    fault: Option<String>,
}

#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture",
        feature = "ffmpeg-encoder"
    )),
    allow(dead_code)
)]
impl Steps {
    fn step(&self, step: &str) {
        child::emit(&format!("{}{PHASE}:{step}", child::PROGRESS));
        if self.fault.as_deref() == Some(step) {
            std::process::abort();
        }
    }

    /// The step announced last has ended.
    fn done(&self) {
        child::emit(&format!("{}{}", child::PROGRESS, child::NO_OPEN));
    }
}

/// The child: its steps, said as it goes, then its answer. `caps-probe` exits
/// 0 after.
pub(super) fn child_main() {
    let Input { cells, fault } = Input::parse(child::input(INPUT_ENV).as_deref());
    let steps = Steps {
        fault: fault.filter(|step| !step.is_empty()),
    };
    say_answer(&prove(&steps, &cells));
}

fn say_answer(answer: &Answer) {
    match serde_json::to_string(answer) {
        Ok(json) => child::emit(&format!("{MARKER}{json}")),
        Err(e) => {
            tracing::error!(%e, "caps probe: could not serialise the gpu-shared answer");
            std::process::exit(2);
        }
    }
}

/// The slots the child's hand-off cycles through.
#[cfg(all(
    target_os = "windows",
    feature = "system-context",
    feature = "mf-encoder",
    feature = "scrap-capture",
    feature = "ffmpeg-encoder"
))]
const SLOTS: usize = 3;

/// The frames each cell encodes across the hand-off: one more than the slots,
/// so a slot B has let go is written again, with key 0.
#[cfg(all(
    target_os = "windows",
    feature = "system-context",
    feature = "mf-encoder",
    feature = "scrap-capture",
    feature = "ffmpeg-encoder"
))]
const FRAMES: u64 = 4;

/// The child's body: device A where the DXGI arm captures (the device the
/// `gpu` phase proves QSV's GPU input on), device B by A's adapter LUID, the
/// slots between them, then each cell opened on B and fed frames A wrote, and
/// last the teardown of the slots and both devices.
#[cfg(all(
    target_os = "windows",
    feature = "system-context",
    feature = "mf-encoder",
    feature = "scrap-capture",
    feature = "ffmpeg-encoder"
))]
fn prove(steps: &Steps, cells: &[String]) -> Answer {
    use crate::capture::gpu_shared::{SharedSlots, device_on_luid, luid_of};
    let mut answer = Answer::default();
    if !crate::encode::ffmpeg::available() {
        answer.setup = Some("FFmpeg is not available in this process".into());
        return answer;
    }
    steps.step("devices");
    let devices = crate::system_context::dxgi_direct::primary_output_device()
        .ok_or_else(|| anyhow::anyhow!("no device on the adapter that owns the primary output"))
        .and_then(|a| Ok((device_on_luid(luid_of(&a)?)?, a)));
    steps.done();
    let (b, a) = match devices {
        Ok(devices) => devices,
        Err(e) => {
            answer.setup = Some(format!("devices: {e:#}"));
            return answer;
        }
    };
    steps.step("slots");
    let slots = SharedSlots::new(&a, &b, SLOTS, super::PROBE_WIDTH, super::PROBE_HEIGHT);
    steps.done();
    let mut slots = match slots {
        Ok(slots) => slots,
        Err(e) => {
            answer.setup = Some(format!("slots: {e:#}"));
            return answer;
        }
    };
    for cell in cells {
        let t = std::time::Instant::now();
        match prove_cell(steps, &mut slots, cell) {
            Ok(bytes) => {
                tracing::info!(
                    encoder = %cell,
                    bytes,
                    elapsed_ms = t.elapsed().as_millis(),
                    "caps probe: gpu-shared form proven"
                );
                answer.proven.push(cell.clone());
            }
            Err(e) => {
                tracing::info!(
                    encoder = %cell,
                    error = %format!("{e:#}"),
                    elapsed_ms = t.elapsed().as_millis(),
                    "caps probe: gpu-shared form not proven"
                );
                answer.refused.insert(cell.clone(), format!("{e:#}"));
            }
        }
    }
    // The daemon tears the same down at a session's end: a fault in it is a
    // fault of the form, and names this step.
    steps.step("teardown");
    drop(slots);
    drop(b);
    drop(a);
    steps.done();
    answer
}

/// One cell: opened on device B, where its pool derives from B, then
/// [`FRAMES`] frames across the slots. The encoder goes inside the step it
/// was last used in, so a fault in its teardown names that step.
#[cfg(all(
    target_os = "windows",
    feature = "system-context",
    feature = "mf-encoder",
    feature = "scrap-capture",
    feature = "ffmpeg-encoder"
))]
fn prove_cell(
    steps: &Steps,
    slots: &mut crate::capture::gpu_shared::SharedSlots,
    cell: &str,
) -> anyhow::Result<usize> {
    use crate::encode::ffmpeg::FfmpegEncoder;
    let name = FfmpegEncoder::static_name(cell)
        .ok_or_else(|| anyhow::anyhow!("open: not a cell this build opens"))?;
    let (width, height) = slots.dims();
    let b = slots.device_b().clone();
    steps.step(&format!("open:{name}"));
    let opened = crate::encode::ffmpeg::gpu_hint::opening_on(Some(b), || {
        FfmpegEncoder::new_named_probe(name, width, height, false)
    })
    .and_then(|encoder| {
        let input = encoder.rate_stats().input;
        if input.gpu {
            Ok(encoder)
        } else {
            Err(anyhow::anyhow!(
                "it opened on CPU frames ({})",
                input.reason
            ))
        }
    });
    steps.done();
    let mut encoder = opened.map_err(|e| e.context("open"))?;
    steps.step(&format!("handoff:{name}"));
    let encoded = hand_over(slots, &mut encoder);
    drop(encoder);
    steps.done();
    encoded.map_err(|e| e.context("handoff"))
}

/// [`FRAMES`] probe frames across, each in the session's own form (FR-167
/// D29, `SharedSlots::hand_over`): written on A, copied by B into a texture of
/// a pool on B with B's own bound, and encoded from there as a pooled frame
/// on B. So the proof covers the B-side copy a session's frame takes.
#[cfg(all(
    target_os = "windows",
    feature = "system-context",
    feature = "mf-encoder",
    feature = "scrap-capture",
    feature = "ffmpeg-encoder"
))]
fn hand_over(
    slots: &mut crate::capture::gpu_shared::SharedSlots,
    encoder: &mut crate::encode::ffmpeg::FfmpegEncoder,
) -> anyhow::Result<usize> {
    use crate::capture::gpu_frame::TexturePool;
    use crate::capture::gpu_shared::SESSION_SYNC_MS;
    use crate::capture::{Damage, Frame, FrameData, PixelFormat};
    let (width, height) = slots.dims();
    let pool = TexturePool::new(slots.device_b())?;
    let mut bytes = 0usize;
    for i in 0..FRAMES {
        let slot = (i % SLOTS as u64) as usize;
        let bgra = super::probe_gradient(width, height, i);
        let handed = slots
            .hand_over(
                slot,
                SESSION_SYNC_MS,
                |context, texture| {
                    // SAFETY: `bgra` holds the texture's `height` rows of
                    // `width × 4` bytes.
                    unsafe {
                        context.UpdateSubresource(
                            texture,
                            0,
                            None,
                            bgra.as_ptr().cast(),
                            width * 4,
                            0,
                        )
                    };
                    Ok(())
                },
                &pool,
                width,
                height,
            )
            .map_err(|e| anyhow::anyhow!("slot {slot}: {e}"))?;
        let frame = Frame {
            width,
            height,
            stride: width * 4,
            pixel_format: PixelFormat::Bgra,
            data: FrameData::Gpu(handed.frame),
            monotonic_us: i * 16_667,
            monitor: 0,
            damage: Damage::Unknown,
            source: None,
        };
        let encoded = encoder.encode_sync(&frame);
        drop(frame);
        bytes += encoded?.iter().map(|p| p.data.len()).sum::<usize>();
    }
    if bytes == 0 {
        anyhow::bail!("{FRAMES} frames across the hand-off encoded to nothing");
    }
    Ok(bytes)
}

/// A build without the two-device hand-off, or without FFmpeg's encoders,
/// tries nothing.
#[cfg(not(all(
    target_os = "windows",
    feature = "system-context",
    feature = "mf-encoder",
    feature = "scrap-capture",
    feature = "ffmpeg-encoder"
)))]
fn prove(_steps: &Steps, _cells: &[String]) -> Answer {
    Answer {
        setup: Some("this build has no two-device hand-off".into()),
        ..Answer::default()
    }
}

/// The QSV cells the smoke proves when `--cells` names none.
const SMOKE_CELLS: [&str; 3] = ["h264_qsv", "hevc_qsv", "av1_qsv"];

/// `roomlerd gpu-shared-smoke` (FR-167 R5): the daemon's run of the
/// `gpu-shared` child, by hand, with the same spawn, bounds, job tie and
/// reading of its end as a session's ask ([`ensure`]), outside the process's
/// guard. It prints the child's lines, how it ended and the proof it leaves,
/// and keeps nothing: the daemon asks in its own process.
///
/// - `cells`: the QSV cells to prove, comma-separated, or `none`. A cell takes
///   GPU frames only where `zero_copy` admits it, as in a session.
/// - `fault`: the planted fault's step ([`STEPS`]). This is the only place
///   that sets it.
pub fn smoke(cells: Option<&str>, fault: Option<&str>) -> anyhow::Result<()> {
    let cells: Vec<String> = match cells {
        None => SMOKE_CELLS.iter().map(|c| c.to_string()).collect(),
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|c| !c.is_empty() && *c != "none")
            .map(str::to_string)
            .collect(),
    };
    if let Some(step) = fault {
        fault_names_a_step(step, &cells)?;
    }
    let ran = run(&cells, fault);
    match &ran {
        Ok(run) => {
            println!(
                "child: {:?} after {} ms",
                run.ending,
                run.elapsed.as_millis()
            );
            for line in run.stdout.lines() {
                println!("  {line}");
            }
        }
        Err(why) => println!("child: not started: {why}"),
    }
    println!("proof: {}", proof_of(&ran));
    Ok(())
}

/// A planted fault must name a step the child announces ([`STEPS`], with one
/// of the run's cells for `<cell>`). Any other name never fires, and the run
/// would read as a fault that changed nothing.
fn fault_names_a_step(fault: &str, cells: &[String]) -> anyhow::Result<()> {
    let mut steps: Vec<String> = Vec::new();
    for step in STEPS {
        match step.strip_suffix("<cell>") {
            Some(prefix) => steps.extend(cells.iter().map(|cell| format!("{prefix}{cell}"))),
            None => steps.push(step.to_string()),
        }
    }
    if steps.iter().any(|step| step == fault) {
        return Ok(());
    }
    anyhow::bail!(
        "--fault `{fault}` names no step the child announces; one of: {}",
        steps.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn cells() -> Vec<String> {
        vec!["h264_qsv".to_string(), "hevc_qsv".to_string()]
    }

    /// A state of the test's own, as the process's [`PROOF`] is: `'static`.
    fn fresh() -> &'static Mutex<Proof> {
        Box::leak(Box::new(Mutex::new(Proof::NotAsked)))
    }

    /// The proof once the child's thread has settled it.
    fn settled(state: &Mutex<Proof>) -> Proof {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let proof = lock(state).clone();
            if proof != Proof::Running || std::time::Instant::now() > deadline {
                return proof;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn answer(proven: &[&str], refused: &[(&str, &str)]) -> Answer {
        Answer {
            proven: proven.iter().map(|c| c.to_string()).collect(),
            refused: refused
                .iter()
                .map(|(c, why)| (c.to_string(), why.to_string()))
                .collect(),
            setup: None,
        }
    }

    fn env_of<'a>(cmd: &'a std::process::Command, name: &str) -> Option<Option<&'a str>> {
        cmd.get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(name))
            .map(|(_, v)| v.and_then(|v| v.to_str()))
    }

    /// A parent whose own environment carries the child's inputs, a planted
    /// fault among them, hands a `gpu-shared` child only the inputs it built,
    /// and any other child none, unless the smoke's flag asked for a fault.
    /// Red first: without the removal, a child inherits them.
    #[test]
    fn the_planted_fault_reaches_a_child_only_from_the_smoke() {
        let _input = tunnel_core::env::test_env::Saved::cleared("CAPS_GPU_SHARED_INPUT");
        // SAFETY: the name is this test's own, restored by the guard above.
        unsafe {
            tunnel_core::env::test_env::set(
                "CAPS_GPU_SHARED_INPUT",
                r#"{"cells":["av1_qsv"],"fault":"slots"}"#,
            );
        }
        let input_of = |cmd: &std::process::Command| {
            env_of(cmd, INPUT_ENV)
                .flatten()
                .map(|text| Input::parse(Some(text)))
        };
        let exe = std::path::PathBuf::from("roomlerd.exe");
        let asked = child::child_command(exe.clone(), &[], &extra(&cells(), None));
        assert_eq!(
            input_of(&asked),
            Some(Input {
                cells: cells(),
                fault: None,
            }),
            "the inputs it built, though this process carries a fault"
        );
        assert_eq!(env_of(&asked, child::PHASE_ENV), Some(Some(PHASE)));
        let other =
            child::child_command(exe.clone(), &[], &[(child::PHASE_ENV, "gpu".to_string())]);
        assert_eq!(
            env_of(&other, INPUT_ENV),
            Some(None),
            "removed, though this process carries it"
        );
        let smoke = child::child_command(exe, &[], &extra(&cells(), Some("handoff:h264_qsv")));
        assert_eq!(
            input_of(&smoke),
            Some(Input {
                cells: cells(),
                fault: Some("handoff:h264_qsv".into()),
            })
        );
    }

    /// A child whose variable is unset or unreadable runs as an ask with no
    /// cell would: no cell and no fault.
    #[test]
    fn an_unset_or_unreadable_input_is_no_cell_and_no_fault() {
        for text in [
            None,
            Some(""),
            Some("slots"),
            Some(r#"{"cells":"h264_qsv"}"#),
        ] {
            assert_eq!(Input::parse(text), Input::default(), "{text:?}");
        }
    }

    /// The gate's words for each state of the proof.
    #[test]
    fn the_gate_reads_each_state_of_the_proof() {
        assert_eq!(Proof::NotAsked.admits("h264_qsv"), Err("not_asked"));
        assert_eq!(Proof::Running.admits("h264_qsv"), Err("running"));
        let answered = Proof::Answered(answer(&["h264_qsv"], &[("hevc_qsv", "open: x")]));
        assert_eq!(answered.admits("h264_qsv"), Ok(()));
        assert_eq!(answered.admits("hevc_qsv"), Err("not_proven"));
        assert_eq!(answered.admits("av1_qsv"), Err("not_proven"), "never asked");
        let failed = Proof::Failed("fault (exit code: 0xc0000409) at gpu-shared:slots".into());
        assert_eq!(failed.admits("h264_qsv"), Err("failed"));
        assert_eq!(
            Proof::Answered(Answer::default()).to_string(),
            "proven: none"
        );
        assert_eq!(answered.to_string(), "proven: h264_qsv; hevc_qsv: open: x");
    }

    /// FR-167 D31 (#5014) — the one predicate's words, and the rule a reader
    /// may stop on: a proof that proved no cell covers no list, whatever the
    /// panel's cells are, so a reader that has read [`Proof::proves_none`]
    /// needs no walk to answer. A proof that proved a cell covers a list only
    /// where it admits every cell of it.
    #[test]
    fn the_one_predicate_covers_a_panel_s_cells_only_where_the_proof_admits_each() {
        let strings = |cells: &[&str]| cells.iter().map(|c| c.to_string()).collect::<Vec<_>>();
        let lists = [
            strings(&[]),
            strings(&["h264_qsv"]),
            strings(&["h264_qsv", "hevc_qsv"]),
            strings(&["h264_nvenc", "hevc_nvenc"]),
            strings(&["h264_amf"]),
        ];
        let none = [
            (Proof::NotAsked, "not_asked"),
            (Proof::Running, "running"),
            (Proof::Failed("fault".into()), "failed"),
            (
                Proof::Answered(answer(&[], &[("h264_qsv", "open: x")])),
                "none_proven",
            ),
            (Proof::Answered(Answer::default()), "none_proven"),
        ];
        for (proof, word) in &none {
            assert_eq!(proof.proves_none(), Some(*word), "{proof}");
            for cells in &lists {
                assert!(covers(cells, proof).is_err(), "{proof} covers {cells:?}");
            }
        }
        let proven = Proof::Answered(answer(&["h264_qsv", "hevc_qsv"], &[("av1_qsv", "open: x")]));
        assert_eq!(proven.proves_none(), None);
        let words: Vec<Result<(), String>> = lists.iter().map(|c| covers(c, &proven)).collect();
        assert_eq!(
            words,
            [
                Err("no_cell".to_string()),
                Ok(()),
                Ok(()),
                Err("not_proven:h264_nvenc".to_string()),
                Err("not_proven:h264_amf".to_string()),
            ]
        );
        assert_eq!(
            covers(&strings(&["h264_qsv", "av1_qsv"]), &proven),
            Err("not_proven:av1_qsv".into()),
            "a cell the child refused"
        );
        assert_eq!(
            covers(&strings(&["h264_qsv"]), &Proof::Running),
            Err("running".into())
        );
        assert_eq!(
            covers(&strings(&["h264_qsv"]), &Proof::Failed("x".into())),
            Err("failed".into())
        );
        assert_eq!(
            covers(&strings(&["h264_qsv"]), &Proof::NotAsked),
            Err("not_proven:h264_qsv".into()),
            "the claim's word for a proof no session asked"
        );
    }

    fn ran(ending: Ending, stdout: &str, cut_off: bool) -> Result<child::Run, String> {
        Ok(child::Run {
            ending,
            stdout: stdout.to_string(),
            cut_off,
            elapsed: std::time::Duration::from_millis(5),
        })
    }

    /// Only a child that ended clean answers. One that printed its answer and
    /// then died, in its teardown or at its exit, leaves a failure: the
    /// teardown is the daemon's at a session's end.
    #[test]
    fn only_a_child_that_ended_clean_answers() {
        let said = answer(&["h264_qsv"], &[("hevc_qsv", "handoff: x")]);
        let line = format!("{MARKER}{}", serde_json::to_string(&said).unwrap());
        let progress = |step: &str| format!("{}{PHASE}:{step}", child::PROGRESS);
        let out = [
            "noise".to_string(),
            progress("devices"),
            "ROOMLER_CAPS_PROGRESS:-".to_string(),
            line.clone(),
        ]
        .join("\n");
        assert_eq!(
            proof_of(&ran(Ending::Clean, &out, false)),
            Proof::Answered(said.clone())
        );
        assert_eq!(
            proof_of(&ran(Ending::Clean, "noise", false)),
            Proof::Failed("it ended with no answer".into())
        );
        assert_eq!(
            proof_of(&ran(Ending::Clean, &out, true)),
            Proof::Failed("out of time: its output had not ended".into())
        );
        let in_teardown = [line.clone(), progress("teardown")].join("\n");
        let fault = Ending::Died {
            status: "exit code: 0xc0000409".into(),
            fault: true,
        };
        assert_eq!(
            proof_of(&ran(fault, &in_teardown, false)),
            Proof::Failed("fault (exit code: 0xc0000409) at gpu-shared:teardown".into()),
            "an answer, then a fault: a failure"
        );
        let killed = Ending::Died {
            status: "exit code: 1".into(),
            fault: false,
        };
        assert_eq!(
            proof_of(&ran(killed, &progress("slots"), false)),
            Proof::Failed("killed (exit code: 1) at gpu-shared:slots".into())
        );
        assert_eq!(
            proof_of(&ran(
                Ending::Hung { gone: false },
                &progress("open:h264_qsv"),
                false
            )),
            Proof::Failed("out of time at gpu-shared:open:h264_qsv, and it would not die".into())
        );
        assert_eq!(
            proof_of(&Err("the spawn failed".into())),
            Proof::Failed("not started: the spawn failed".into())
        );
    }

    /// Condition 2 of design E: the first ask starts the one child and answers
    /// `Running`; an ask while it runs starts nothing; its answer stands for
    /// every later ask. An ask with no cell asks nothing.
    #[test]
    fn the_proof_is_asked_once_per_process() {
        let state = fresh();
        assert_eq!(
            ensure_with(state, &[], |_| unreachable!("no cell, no child")),
            Proof::NotAsked
        );
        let started = std::sync::Arc::new(AtomicU32::new(0));
        let counted = std::sync::Arc::clone(&started);
        let (release, wait) = std::sync::mpsc::channel::<Proof>();
        let first = ensure_with(state, &cells(), move |asked| {
            counted.fetch_add(1, Ordering::SeqCst);
            assert_eq!(asked, cells());
            wait.recv().expect("the test's answer")
        });
        assert_eq!(first, Proof::Running, "the asking session does not wait");
        assert_eq!(
            ensure_with(state, &cells(), |_| unreachable!("a second child")),
            Proof::Running
        );
        let said = Proof::Answered(answer(&["h264_qsv"], &[]));
        release.send(said.clone()).unwrap();
        assert_eq!(settled(state), said);
        assert_eq!(
            ensure_with(state, &cells(), |_| unreachable!("asked again")),
            said
        );
        assert_eq!(started.load(Ordering::SeqCst), 1);
    }

    /// A failure is final for the process: no retry, no respawn.
    #[test]
    fn a_failed_proof_is_never_asked_again() {
        let state = fresh();
        let failed = Proof::Failed("out of time at gpu-shared:slots".into());
        let said = failed.clone();
        assert_eq!(ensure_with(state, &cells(), move |_| said), Proof::Running);
        assert_eq!(settled(state), failed);
        assert_eq!(
            ensure_with(state, &cells(), |_| unreachable!("no respawn")),
            failed
        );
        assert_eq!(lock(state).admits("h264_qsv"), Err("failed"));
    }

    /// A planted fault that names no announced step never fires, so the smoke
    /// refuses it before it spawns anything.
    #[test]
    fn a_planted_fault_must_name_a_step_the_child_announces() {
        let cells = cells();
        for step in [
            "devices",
            "slots",
            "open:h264_qsv",
            "handoff:hevc_qsv",
            "teardown",
        ] {
            assert!(fault_names_a_step(step, &cells).is_ok(), "{step}");
        }
        for step in [
            "device",
            "open:<cell>",
            "open:av1_qsv",
            "handoff",
            "gpu-shared:slots",
            "",
        ] {
            let refused = fault_names_a_step(step, &cells).expect_err(step);
            assert!(
                refused.to_string().contains("handoff:hevc_qsv"),
                "{refused}"
            );
        }
    }

    /// The environment variable that makes this test binary the child of the
    /// tests below, and in which mode ([`stand_in_child`]).
    #[cfg(windows)]
    const TEST_CHILD: &str = "ROOMLERD_TEST_GPU_SHARED_CHILD";

    /// Not a test of its own: the child half of the tests below, run in a
    /// process of its own, saying what the child says through the child's own
    /// [`Steps`] and answer. `fault` aborts at `handoff:h264_qsv` by the
    /// planted fault's own path; `answer` answers and ends.
    #[cfg(windows)]
    #[test]
    #[ignore = "the child half of the gpu-shared parent's tests"]
    fn stand_in_child() {
        let Ok(mode) = std::env::var(TEST_CHILD) else {
            return;
        };
        // libtest has printed `test <name> ... ` with no newline: end that
        // line, or the child's first line would follow it.
        child::emit("");
        let steps = Steps {
            fault: Some("handoff:h264_qsv".into()),
        };
        for step in ["devices", "slots", "open:h264_qsv"] {
            steps.step(step);
            steps.done();
        }
        if mode == "fault" {
            steps.step("handoff:h264_qsv");
            unreachable!("the planted fault aborts at its step");
        }
        say_answer(&answer(
            &["h264_qsv"],
            &[("hevc_qsv", "open: it opened on CPU frames (switch_off)")],
        ));
    }

    /// This test binary as the child, in `mode` ([`stand_in_child`]).
    #[cfg(windows)]
    fn stand_in(mode: &str) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "encode::caps::shared::tests::stand_in_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(TEST_CHILD, mode)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        command
    }

    /// R5's planted fault, red first: a fault in the child costs the form and
    /// not the daemon. The child aborts through the planted fault's own path
    /// ([`Steps::step`]), and the parent's own spawn and wait read its death.
    /// This process, standing in for the daemon, is still here to keep the
    /// failure, and no later ask runs the child again.
    #[cfg(windows)]
    #[test]
    fn a_planted_fault_costs_the_form_and_not_the_daemon() {
        let ran = child::run_command(&try_for(), stand_in("fault"), Some(PHASE))
            .ok_or_else(|| "the spawn failed".to_string());
        let stdout = ran.as_ref().map(|r| r.stdout.clone()).unwrap_or_default();
        let proof = proof_of(&ran);
        let Proof::Failed(why) = &proof else {
            panic!("{proof:?}\n{stdout}");
        };
        assert!(
            why.starts_with("fault (") && why.contains("0xc0000409"),
            "{why}\n{stdout}"
        );
        assert!(why.ends_with(" at gpu-shared:handoff:h264_qsv"), "{why}");
        let state = fresh();
        let kept = proof.clone();
        assert_eq!(ensure_with(state, &cells(), move |_| kept), Proof::Running);
        assert_eq!(settled(state), proof);
        assert_eq!(
            ensure_with(state, &cells(), |_| unreachable!("a second child")),
            proof
        );
        assert_eq!(proof.admits("h264_qsv"), Err("failed"));
    }

    /// A clean child's answer, through the same spawn and wait, is the proof:
    /// its cell is admitted, the one it refused is not.
    #[cfg(windows)]
    #[test]
    fn a_clean_child_s_answer_is_the_proof() {
        let ran = child::run_command(&try_for(), stand_in("answer"), Some(PHASE))
            .ok_or_else(|| "the spawn failed".to_string());
        let proof = proof_of(&ran);
        assert_eq!(
            proof,
            Proof::Answered(answer(
                &["h264_qsv"],
                &[("hevc_qsv", "open: it opened on CPU frames (switch_off)")]
            )),
            "{}",
            ran.map(|r| r.stdout).unwrap_or_default()
        );
        assert_eq!(proof.admits("h264_qsv"), Ok(()));
        assert_eq!(proof.admits("hevc_qsv"), Err("not_proven"));
    }

    /// #4987, the review of R5 PR 1, note 2: a run that panics on the proof's
    /// thread settles the proof as failed, never leaving it running for good,
    /// and the gate refuses with `failed`. Red first: without the guard the
    /// proof stays `Running`.
    #[test]
    fn a_proof_whose_thread_panics_is_failed_not_running_for_good() {
        let state = fresh();
        assert_eq!(
            ensure_with(state, &cells(), |_| panic!(
                "a planted panic in the proof's run"
            )),
            Proof::Running
        );
        let proof = settled(state);
        assert_eq!(proof, Proof::Failed("the proof's thread panicked".into()));
        assert_eq!(proof.admits("h264_qsv"), Err("failed"));
        assert_eq!(
            ensure_with(state, &cells(), |_| unreachable!("a second child")),
            proof,
            "final for the process"
        );
    }

    /// A child that was not started proves nothing and refutes nothing: the
    /// next session asks again.
    #[test]
    fn a_child_that_was_not_started_leaves_the_question_open() {
        assert_eq!(proof_of(&ran(Ending::Held, "", false)), Proof::NotAsked);
    }
}
