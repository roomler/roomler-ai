// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-167 R5 PR 2 (FR-135 §6.3, FR-167 D29) — `zero_copy_shared`: a session's
//! frames go out on device B, made by the capture's adapter LUID, so a rebuild
//! of the capture's device A at a lock edge leaves the encoder where it is.
//!
//! ## The form (D29)
//!
//! Per frame, on the capture thread (`capture::gpu_shared::SharedSlots::hand_over`):
//! A copies the frame (the desktop, or the VideoProcessor's output) into a
//! keyed-mutex slot, releases it and flushes; B takes the slot at once
//! (`B_SYNC_MS`, 0), copies it into a texture of B's own pool, releases it and
//! flushes. What goes out is an ordinary pooled frame on B. A miss is that
//! frame on the CPU; [`MISSES_TO_FALL`] running, or anything B or the slots
//! could not make, is CPU frames for `VP_RETRY_AFTER`, then a retry that makes
//! again what failed. A claimed session never hands out a frame of A's own
//! pool: the encoder, open on B, would follow it to A (a 0.6–0.9 s reopen).
//!
//! ## The claim
//!
//! A session's form is decided at its first open and held for its life, as
//! R17's claim is. It takes device B only where the `gpu-shared` proof
//! (`encode::caps::shared`) covers EVERY proven GPU-input cell of the panel
//! adapter's vendor, and at least one: the capture opens before the codec is
//! known, and a session whose cell is unproven on B would read every frame
//! back. The first session that asks starts the child and keeps one device.
//!
//! The rule is ONE predicate with two readers (FR-167 D31, #5014):
//! `encode::caps::shared::covers`. This claim reads it of device A's adapter;
//! the pump's capture hold reads it at the pump's open, before any device
//! exists, of the adapter that owns the primary output, the one device A is
//! made on ([`panel_cells_now`]), so a session that waits in its capture is one
//! this claim takes.
//!
//! | Refusal | Why |
//! |---|---|
//! | `zero_copy_off` | GPU frames are off at the open (`gpu_frame::gpu_frames_at_open`) |
//! | `cross_adapter` | R17's route claimed the session first |
//! | `no_cell` | the panel's vendor has no proven GPU-input cell |
//! | `running` | the child is running (this session asked it) |
//! | `failed` | the child did not end clean, or never started |
//! | `not_proven:<cell>` | the child's answer lacks one of the vendor's cells |
//!
//! The mirror holds at each of R17's opens: the route refuses a session this
//! form holds (`zero_copy_shared`, read through [`holds`]). Whichever claims a
//! session first holds it for its life, so the two claims never hold
//! together, and [`route`] is a held frame's one branch order (#5010, M1).
//!
//! ## What lives where
//!
//! A [`Home`] lives on the capture thread, made by the worker for a session
//! whose `zero_copy_shared` is on, and every DXGI-direct backend the worker
//! builds shares it ([`Shared`]), as R17's `cross_adapter::Home` is shared: a
//! `reset`, a fall to GDI and the climb back keep device B and its pool. A new
//! A (the re-climb's fresh build, or a `reset` that could not keep A) makes
//! the slots again on it; a new LUID, or a removed B, rebuilds B, make before
//! break, which the encoder follows once (a ladder entry). A fall drops the
//! slots, and so does A's timeout on one, so a retry makes them again.

#![cfg(all(
    target_os = "windows",
    feature = "mf-encoder",
    feature = "scrap-capture"
))]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use bson::oid::ObjectId;
use windows::Win32::Graphics::Direct3D11::{D3D11_BOX, ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
use windows::core::Interface;

use super::dxgi_direct::VP_RETRY_AFTER;
use crate::capture::gpu_frame::{GpuFrame, TexturePool, cell_vendor};
use crate::capture::gpu_shared::{self, HandOff, SESSION_SYNC_MS, SharedSlots, SyncError};
use crate::encode::caps::shared::{Proof, covers};

/// The rung's name while frames go out on B: the ladder's and the arm's.
pub(crate) const SHARED: &str = "dxgi-direct-shared";

/// The slots a session's frames cycle through: one being copied on B's
/// queue while A writes the next.
const SLOTS: usize = 2;

/// Misses running that turn a session's frames to the CPU for
/// `VP_RETRY_AFTER`.
pub(crate) const MISSES_TO_FALL: u32 = 3;

// FR-167 D29, the hub's condition 1: B never waits for a slot (#5010, m5).
const _: () = assert!(gpu_shared::B_SYNC_MS == 0, "B takes a slot at once");

/// The most samples a window keeps of each timing.
const WINDOW_SAMPLES: usize = 8192;

/// A session's home, on the capture thread.
pub(crate) type Shared = Rc<RefCell<Home>>;

/// The session's home, when its `zero_copy_shared` is on. `None` otherwise,
/// which is all of this module with the switch off.
pub(crate) fn home_for(open: &crate::capture::pace::Open) -> Option<Shared> {
    open.zero_copy_shared
        .then(|| Rc::new(RefCell::new(Home::new(open.session, Seams::LIVE))))
}

/// FR-167 R5 PR 2 (#5010, M1) — whether this form holds the session whose
/// home is `shared`. R17's route reads it at every open and refuses such a
/// session (`zero_copy_shared`), as this form refuses one the route took
/// first (`cross_adapter`): whichever claims a session first holds it for its
/// life, so the two claims never hold together.
pub(crate) fn holds(shared: Option<&Shared>) -> bool {
    shared.is_some_and(|home| home.borrow().claimed())
}

/// Where a held frame goes ([`route`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    /// Device B, or the CPU: never the backend's own pool, never across.
    Shared,
    /// R17's route to NVENC's adapter, or the CPU.
    Cross,
    /// The backend's own GPU pool (FR-118 P2), or the CPU.
    PanelGpu,
    /// The CPU.
    Cpu,
}

/// FR-167 R5 PR 2 (#5010, M1) — the one branch order of a held frame
/// (`DxgiDirectBackend::read_acquired`). A session this form claims goes out
/// on device B or on the CPU, whatever else reads as claimed: never on the
/// backend's own pool, whose device the encoder would follow, and never
/// across. One R17's route claims crosses or is read on the CPU, and never
/// takes a GPU frame on the panel's adapter (`cross_adapter::panel_gpu`).
/// Otherwise GPU frames where the capture asked for them.
pub(crate) const fn route(shared_claimed: bool, cross_claimed: bool, gpu_frames: bool) -> Route {
    if shared_claimed {
        Route::Shared
    } else if cross_claimed {
        Route::Cross
    } else if gpu_frames {
        Route::PanelGpu
    } else {
        Route::Cpu
    }
}

/// What the claim reads, passed in so a test reads its own.
#[derive(Clone, Copy)]
pub(crate) struct Seams {
    /// The proven GPU-input cells of the vendor of the adapter `device` is on.
    pub(crate) cells_of: fn(&ID3D11Device) -> Vec<String>,
    /// The proof for the QSV cells asked: an ask with none reads it as it
    /// stands, and starts nothing.
    pub(crate) ask: fn(&[String]) -> Proof,
}

impl Seams {
    pub(crate) const LIVE: Seams = Seams {
        cells_of: vendor_cells,
        ask: live_ask,
    };
}

fn live_ask(cells: &[String]) -> Proof {
    if cells.is_empty() {
        crate::encode::caps::shared::current()
    } else {
        crate::encode::caps::shared::ensure(cells)
    }
}

/// The proven GPU-input cells of the vendor of `device`'s adapter: the
/// claim's read.
fn vendor_cells(device: &ID3D11Device) -> Vec<String> {
    match vendor_of(device) {
        Some(vendor) => cells_of_vendor(vendor, &crate::capture::gpu_input_cells()),
        None => Vec::new(),
    }
}

/// The cells of `cells` whose GPU input takes frames on `vendor`'s adapters:
/// both readers' filter (FR-167 D31).
fn cells_of_vendor(vendor: u32, cells: &[String]) -> Vec<String> {
    cells
        .iter()
        .filter(|c| cell_vendor(c) == Some(vendor))
        .cloned()
        .collect()
}

fn vendor_of(device: &ID3D11Device) -> Option<u32> {
    let dxgi: IDXGIDevice = device.cast().ok()?;
    // SAFETY: plain COM calls on a live device and the adapter it returns.
    unsafe { dxgi.GetAdapter().and_then(|a| a.GetDesc()) }
        .ok()
        .map(|d| d.VendorId)
}

/// FR-167 D31 (#5014) — the panel vendor's proven GPU-input cells now, for
/// the pump's capture hold (`capture::pace::shares`), which is read before any
/// capture device exists. The vendor is the adapter's that owns the primary
/// output, found by the rule the capture's own open binds device A by
/// (`dxgi_direct::find_primary_output`), so the hold and the claim read the
/// same cells. A walk, read at each pump's open, never a cache: a panel that
/// moved between two sessions with none live (a hybrid laptop docked to an
/// NVIDIA-driven screen) is read as it is now. `Err` when the walk failed:
/// the hold then stays.
pub(crate) fn panel_cells_now() -> Result<Vec<String>, String> {
    panel_vendor_now().map(|vendor| cells_of_vendor(vendor, &crate::capture::gpu_input_cells()))
}

/// The vendor of the adapter that owns the primary output: a factory and an
/// enumeration, no device and no duplication, so a thread bound to no desktop
/// reads it as the capture thread would.
fn panel_vendor_now() -> Result<u32, String> {
    // SAFETY: DXGI's factory and enumeration, then a plain query on the
    // adapter it returned; every out-value is owned by the interfaces.
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {e}"))?;
        let (adapter, _output, _name) = super::dxgi_direct::find_primary_output(&factory)
            .ok_or_else(|| "no hardware adapter owns the primary output".to_string())?;
        adapter
            .GetDesc1()
            .map(|d| d.VendorId)
            .map_err(|e| format!("GetDesc1: {e}"))
    }
}

/// The claim rule ([module docs](self)): `Ok` takes device B; `Err` names why
/// not. `cells` are the panel vendor's proven GPU-input cells; their QSV ones
/// are asked of the proof, and the answer is read by the one predicate
/// (`encode::caps::shared::covers`) that the pump's capture hold reads too.
pub(crate) fn claim(cells: &[String], ask: impl FnOnce(&[String]) -> Proof) -> Result<(), String> {
    if cells.is_empty() {
        return Err("no_cell".into());
    }
    let asked: Vec<String> = cells
        .iter()
        .filter(|c| c.ends_with("_qsv"))
        .cloned()
        .collect();
    covers(cells, &ask(&asked))
}

/// Where a claimed session's frames go out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// On device B.
    Shared,
    /// On the CPU: a miss, or the wait after a fall.
    Cpu,
}

/// What the misses decide ([module docs](self)).
#[derive(Debug, Default)]
pub(crate) struct Health {
    misses: u32,
    fell_at: Option<Instant>,
}

/// Whether a frame tries the hand-off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Try {
    Go,
    /// The wait after a fall ran out: try, and say so.
    Retry,
    /// Within the wait after a fall: the CPU.
    Cpu,
}

impl Health {
    pub(crate) fn may_try(&mut self, now: Instant) -> Try {
        match self.fell_at {
            None => Try::Go,
            Some(at) if now.saturating_duration_since(at) < VP_RETRY_AFTER => Try::Cpu,
            Some(_) => {
                self.fell_at = None;
                Try::Retry
            }
        }
    }

    /// A frame crossed: the misses start again.
    pub(crate) fn crossed(&mut self) {
        self.misses = 0;
    }

    /// A miss: this frame on the CPU. `true` when it is the
    /// [`MISSES_TO_FALL`]th running, and the session falls.
    pub(crate) fn missed(&mut self, now: Instant) -> bool {
        self.misses += 1;
        if self.misses >= MISSES_TO_FALL {
            self.fall(now);
            true
        } else {
            false
        }
    }

    /// CPU frames until `VP_RETRY_AFTER` from `now`.
    pub(crate) fn fall(&mut self, now: Instant) {
        self.misses = 0;
        self.fell_at = Some(now);
    }
}

/// Device B and its pool.
struct DeviceB {
    device: ID3D11Device,
    luid: (u32, i32),
    pool: TexturePool,
}

/// The slots, on the A they were made on.
struct Slots {
    on: usize,
    slots: SharedSlots,
    next: usize,
}

/// One 30 s window's counters ([`Home::window_line`]).
#[derive(Debug, Default)]
struct Window {
    handoff_us: Vec<u64>,
    a_us: Vec<u64>,
    b_us: Vec<u64>,
    frames: u64,
    cpu_frames: u64,
    sync_timeouts: u64,
    abandoned: u64,
    sync_failed: u64,
    falls: u64,
    b_rebuilds: u64,
    slots_made: u64,
}

impl Window {
    fn crossed(&mut self, handoff_us: u64, a_us: u64, b_us: u64) {
        self.frames += 1;
        if self.handoff_us.len() < WINDOW_SAMPLES {
            self.handoff_us.push(handoff_us);
            self.a_us.push(a_us);
            self.b_us.push(b_us);
        }
    }
}

/// The `p`th percentile of `samples` (0 for none), sorting them.
fn pct(samples: &mut [u64], p: usize) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    samples[((samples.len() - 1) * p / 100).min(samples.len() - 1)]
}

/// The session's two-device form, when its `zero_copy_shared` is on.
pub(crate) struct Home {
    session: Option<ObjectId>,
    seams: Seams,
    /// The claim, read at the first open and held for the session's life.
    claim: Option<Result<(), String>>,
    /// GPU frames at the last open (`gpu_frame::gpu_frames_at_open`): off, a
    /// claimed session's frames go out on the CPU, never on A's pool.
    zero_copy: bool,
    b: Option<DeviceB>,
    slots: Option<Slots>,
    health: Health,
    /// Where the last frame went out.
    form: Form,
    window: Window,
    opened: Instant,
}

impl Home {
    pub(crate) fn new(session: Option<ObjectId>, seams: Seams) -> Self {
        Self {
            session,
            seams,
            claim: None,
            zero_copy: false,
            b: None,
            slots: None,
            health: Health::default(),
            form: Form::Cpu,
            window: Window::default(),
            opened: Instant::now(),
        }
    }

    /// Whether the session is claimed: its frames never go out on A's pool.
    pub(crate) fn claimed(&self) -> bool {
        matches!(self.claim, Some(Ok(())))
    }

    /// Whether frames go out on device B now: the arm's name.
    pub(crate) fn shares(&self) -> bool {
        self.claimed() && self.form == Form::Shared
    }

    /// Why the claim was refused, once read.
    #[cfg(test)]
    pub(crate) fn refusal(&self) -> Option<&str> {
        self.claim
            .as_ref()
            .and_then(|c| c.as_ref().err().map(String::as_str))
    }

    /// At each backend open, each `reset`'s included. The first reads the
    /// claim; every one keeps device B on A's adapter, and reads `zero_copy`
    /// for the frames until the next. Whether the session is claimed.
    pub(crate) fn at_open(
        &mut self,
        a: &ID3D11Device,
        zero_copy: bool,
        cross_claimed: bool,
        cpu: &'static str,
    ) -> bool {
        self.zero_copy = zero_copy;
        if self.claim.is_none() {
            let claim = if !zero_copy {
                Err("zero_copy_off".to_string())
            } else if cross_claimed {
                Err("cross_adapter".to_string())
            } else {
                claim(&(self.seams.cells_of)(a), self.seams.ask)
            };
            match &claim {
                Ok(()) => tracing::info!(
                    "DXGI-direct: zero_copy_shared claims this session (FR-167 R5): its frames go out on device B, made by the capture's adapter LUID, and never on the capture's own pool"
                ),
                Err(why) => tracing::info!(
                    why = %why,
                    "DXGI-direct: zero_copy_shared does not claim this session (FR-167 R5): it keeps one device"
                ),
            }
            self.claim = Some(claim);
        }
        if !self.claimed() {
            return false;
        }
        if let Err(why) = self.keep_b(a) {
            self.fall(Instant::now(), cpu, &format!("device_b:{why}"));
        }
        // A new A: the slots were made on the old one.
        if self
            .slots
            .as_ref()
            .is_some_and(|s| s.on != a.as_raw() as usize)
        {
            self.slots = None;
        }
        true
    }

    /// Device B on `a`'s adapter: kept while it is alive and there, made
    /// before the old one goes otherwise.
    fn keep_b(&mut self, a: &ID3D11Device) -> Result<(), String> {
        let luid = gpu_shared::luid_of(a).map_err(|e| format!("{e:#}"))?;
        let key = (luid.LowPart, luid.HighPart);
        let alive = |b: &DeviceB| {
            // SAFETY: a plain query on a live device.
            b.luid == key && unsafe { b.device.GetDeviceRemovedReason() }.is_ok()
        };
        if self.b.as_ref().is_some_and(alive) {
            return Ok(());
        }
        let device = gpu_shared::device_on_luid(luid).map_err(|e| format!("{e:#}"))?;
        let pool = TexturePool::new(&device).map_err(|e| format!("{e:#}"))?;
        let rebuilt = self.b.is_some();
        self.b = Some(DeviceB {
            device,
            luid: key,
            pool,
        });
        // The slots were opened on the old B.
        self.slots = None;
        if rebuilt {
            self.window.b_rebuilds += 1;
            tracing::info!(
                "DXGI-direct: zero_copy_shared rebuilt device B on the capture's adapter (FR-167 R5); the encoder follows it once"
            );
            // FR-135 §6.3: the step is a ladder entry (#5010, m3).
            if let Some(session) = self.session {
                crate::media_plan::capture_step(session, SHARED, SHARED, "device_b:rebuilt");
            }
        }
        Ok(())
    }

    /// One held frame on A: `src` holds it in its top-left `width × height`
    /// (the desktop, or the VideoProcessor's output), and `native` is the
    /// duplication's size, which the slots are made at. The frame on B, or
    /// `None`: this frame takes the CPU path.
    pub(crate) fn hand_over(
        &mut self,
        a: &ID3D11Device,
        src: &ID3D11Texture2D,
        (width, height): (u32, u32),
        native: (u32, u32),
        cpu: &'static str,
    ) -> Option<GpuFrame> {
        if !self.claimed() {
            return None;
        }
        if !self.zero_copy {
            // GPU frames off since this backend's open (#5010, m4): the CPU,
            // still never A's pool.
            self.window.cpu_frames += 1;
            self.moved(Form::Cpu, cpu, "zero_copy_off");
            return None;
        }
        let now = Instant::now();
        match self.health.may_try(now) {
            Try::Cpu => {
                self.window.cpu_frames += 1;
                return None;
            }
            Try::Retry => tracing::info!(
                "DXGI-direct: zero_copy_shared retries device B after its wait (FR-167 R5)"
            ),
            Try::Go => {}
        }
        if let Err(why) = self.keep_b(a) {
            self.fall(now, cpu, &format!("device_b:{why}"));
            return None;
        }
        let on = a.as_raw() as usize;
        if self
            .slots
            .as_ref()
            .is_none_or(|s| s.on != on || s.slots.dims() != native)
        {
            self.slots = None;
            let b = self.b.as_ref()?;
            match SharedSlots::new(a, &b.device, SLOTS, native.0, native.1) {
                Ok(slots) => {
                    self.window.slots_made += 1;
                    self.slots = Some(Slots { on, slots, next: 0 });
                }
                Err(e) => {
                    self.fall(now, cpu, &format!("slots:{e:#}"));
                    return None;
                }
            }
        }
        let (Some(b), Some(slots)) = (self.b.as_ref(), self.slots.as_mut()) else {
            return None;
        };
        let i = slots.next;
        slots.next = (i + 1) % slots.slots.len().max(1);
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: width,
            bottom: height,
            back: 1,
        };
        let started = Instant::now();
        let handed = slots.slots.hand_over(
            i,
            SESSION_SYNC_MS,
            |context, slot| {
                // SAFETY: two BGRA8 textures on A; the box lies inside `src`,
                // and the slot is at least as large (checked by `hand_over`).
                unsafe { context.CopySubresourceRegion(slot, 0, 0, 0, 0, src, 0, Some(&region)) };
                Ok(())
            },
            &b.pool,
            width,
            height,
        );
        match handed {
            Ok(handed) => {
                self.health.crossed();
                self.window.crossed(
                    started.elapsed().as_micros() as u64,
                    handed.a_us,
                    handed.b_us,
                );
                self.moved(Form::Shared, cpu, "crossed");
                Some(handed.frame)
            }
            Err(e) => {
                self.missed(&e, now, cpu);
                None
            }
        }
    }

    /// A frame that did not cross: counted, and the session falls on a
    /// failure it cannot retry at the next frame or on the
    /// [`MISSES_TO_FALL`]th miss running.
    fn missed(&mut self, e: &HandOff, now: Instant, cpu: &'static str) {
        self.window.cpu_frames += 1;
        match e.sync() {
            Some(SyncError::Timeout) => {
                self.window.sync_timeouts += 1;
                // A waited `SESSION_SYNC_MS` for a slot B gave back on this
                // thread: a fault of the slot, made again (#5010, m2).
                if matches!(e, HandOff::OnA(_)) {
                    self.slots = None;
                }
            }
            Some(SyncError::Abandoned | SyncError::Retired) => {
                self.window.abandoned += 1;
                // A retired slot is undefined: the slots are made again.
                self.slots = None;
            }
            Some(SyncError::Failed(_)) | None => self.window.sync_failed += 1,
        }
        if matches!(e, HandOff::Pool(_)) {
            self.fall(now, cpu, &format!("{e}"));
        } else if self.health.missed(now) {
            self.fell(cpu, &format!("misses:{e}"));
        } else {
            self.moved(Form::Cpu, cpu, "miss");
        }
    }

    /// CPU frames for `VP_RETRY_AFTER`, with a line and a ladder entry.
    fn fall(&mut self, now: Instant, cpu: &'static str, why: &str) {
        self.health.fall(now);
        self.fell(cpu, why);
    }

    /// The session has fallen: one line, and the ladder's entry. The slots
    /// go, so the retry makes again what failed (D3; #5010, m2).
    fn fell(&mut self, cpu: &'static str, why: &str) {
        self.slots = None;
        self.window.falls += 1;
        tracing::warn!(
            why,
            retry_s = VP_RETRY_AFTER.as_secs(),
            "DXGI-direct: zero_copy_shared turned this session's frames to the CPU until the retry (FR-167 R5); the encoder stays on device B"
        );
        self.moved(Form::Cpu, cpu, why);
    }

    /// The form the frames go out in now. A move to the CPU's form that is a
    /// single miss changes nothing the ladder shows; a fall and a first frame
    /// across do, with a line.
    fn moved(&mut self, to: Form, cpu: &'static str, why: &str) {
        if self.form == to {
            return;
        }
        if to == Form::Cpu && why == "miss" {
            return;
        }
        self.form = to;
        let (from, to) = match to {
            Form::Shared => (cpu, SHARED),
            Form::Cpu => (SHARED, cpu),
        };
        tracing::info!(
            from,
            to,
            why,
            after_ms = self.opened.elapsed().as_millis() as u64,
            "DXGI-direct: zero_copy_shared moved this session's frames"
        );
        if let Some(session) = self.session {
            crate::media_plan::capture_step(session, from, to, why);
        }
    }

    /// The window's line, every 30 s from the capture worker, beside its
    /// `calls` line, only in a claimed session; the counters start again.
    pub(crate) fn window_line(&mut self) {
        if !self.claimed() {
            return;
        }
        let mut w = std::mem::take(&mut self.window);
        let b_us_max = w.b_us.iter().copied().max().unwrap_or(0);
        tracing::info!(
            form = if self.form == Form::Shared {
                "shared"
            } else {
                "cpu"
            },
            frames = w.frames,
            cpu_frames = w.cpu_frames,
            handoff_p50_us = pct(&mut w.handoff_us, 50),
            handoff_p90_us = pct(&mut w.handoff_us, 90),
            a_us_p50 = pct(&mut w.a_us, 50),
            b_us_p50 = pct(&mut w.b_us, 50),
            b_us_p99 = pct(&mut w.b_us, 99),
            b_us_max,
            sync_timeouts = w.sync_timeouts,
            abandoned = w.abandoned,
            sync_failed = w.sync_failed,
            falls = w.falls,
            b_rebuilds = w.b_rebuilds,
            slots_made = w.slots_made,
            "DXGI-direct: zero_copy_shared hand-off window (FR-167 R5)"
        );
    }

    #[cfg(test)]
    fn device_b(&self) -> Option<&ID3D11Device> {
        self.b.as_ref().map(|b| &b.device)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::pace::Open;
    use crate::encode::caps::shared::Answer;
    use std::time::Duration;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    fn warp() -> ID3D11Device {
        let mut device: Option<ID3D11Device> = None;
        // SAFETY: valid out-params; WARP needs no adapter.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        }
        .expect("a WARP device");
        device.expect("a WARP device")
    }

    /// A BGRA texture on `device` holding `bytes` (`width × 4` a row).
    fn filled(device: &ID3D11Device, width: u32, height: u32, bytes: &[u8]) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: a fully initialised desc, no initial data, a valid out-param.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.unwrap();
        let texture = texture.unwrap();
        // SAFETY: `bytes` holds the texture's rows; a new context reference.
        unsafe {
            let context = device.GetImmediateContext().unwrap();
            context.UpdateSubresource(&texture, 0, None, bytes.as_ptr().cast(), width * 4, 0);
        }
        texture
    }

    fn pattern(width: u32, height: u32, seed: u8) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(width as usize * 4 * height as usize);
        for y in 0..height {
            for x in 0..width {
                let (x, y) = (x as u8, y as u8);
                bytes.extend_from_slice(&[x.wrapping_add(seed), y, x ^ y, 0xff]);
            }
        }
        bytes
    }

    fn strings(cells: &[&str]) -> Vec<String> {
        cells.iter().map(|c| c.to_string()).collect()
    }

    fn answered(proven: &[&str], refused: &[&str]) -> Proof {
        Proof::Answered(Answer {
            proven: strings(proven),
            refused: refused
                .iter()
                .map(|c| (c.to_string(), "open: refused".to_string()))
                .collect(),
            setup: None,
        })
    }

    /// The hub's condition 3 — the claim rule: B only where the proof covers
    /// every proven GPU-input cell of the panel's vendor, and at least one;
    /// otherwise the reason, and the session keeps today's form. Only the QSV
    /// cells are asked of the proof.
    #[test]
    fn a_session_takes_b_only_where_the_proof_covers_every_cell_of_the_panel_s_vendor() {
        let qsv = strings(&["h264_qsv", "hevc_qsv"]);
        assert_eq!(
            claim(&qsv, |_| answered(&["h264_qsv", "hevc_qsv"], &[])),
            Ok(())
        );
        assert_eq!(
            claim(&qsv, |_| answered(&["h264_qsv"], &["hevc_qsv"])),
            Err("not_proven:hevc_qsv".into()),
            "one unproven cell keeps today's form"
        );
        assert_eq!(claim(&qsv, |_| Proof::Running), Err("running".into()));
        assert_eq!(
            claim(&qsv, |_| Proof::Failed("fault".into())),
            Err("failed".into())
        );
        assert_eq!(
            claim(&[], |_| unreachable!("no cell asks nothing")),
            Err("no_cell".into())
        );
        let asked = std::cell::RefCell::new(Vec::new());
        let nvenc = strings(&["h264_nvenc"]);
        assert_eq!(
            claim(&nvenc, |cells| {
                asked.borrow_mut().extend_from_slice(cells);
                Proof::NotAsked
            }),
            Err("not_proven:h264_nvenc".into()),
            "an NVIDIA panel keeps one device"
        );
        assert!(asked.borrow().is_empty(), "only QSV cells are asked");
    }

    /// D6 — with the switch off, no home: nothing of this module is read or
    /// made. A `bool` open (the RTP pump's, every open outside a pump) is off.
    #[test]
    fn the_switch_off_makes_no_home() {
        assert!(home_for(&Open::from(true)).is_none());
        assert!(home_for(&Open::default()).is_none());
        let other = Open {
            cross_adapter: true,
            copy_readback: true,
            ..Open::default()
        };
        assert!(home_for(&other).is_none());
        let on = Open {
            zero_copy_shared: true,
            ..Open::default()
        };
        assert!(home_for(&on).is_some_and(|h| !h.borrow().claimed()));
    }

    /// Misses cost their frame; [`MISSES_TO_FALL`] running turn the session's
    /// frames to the CPU for `VP_RETRY_AFTER`, then it retries; a frame across
    /// starts the count again. Nothing here ever waits.
    #[test]
    fn misses_cost_their_frame_and_three_running_fall_until_the_retry() {
        let t0 = Instant::now();
        let mut h = Health::default();
        assert_eq!(h.may_try(t0), Try::Go);
        assert!(!h.missed(t0));
        assert!(!h.missed(t0));
        h.crossed();
        assert!(
            !h.missed(t0) && !h.missed(t0),
            "a frame across starts again"
        );
        assert!(h.missed(t0), "the third running falls");
        assert_eq!(h.may_try(t0 + Duration::from_secs(1)), Try::Cpu);
        assert_eq!(h.may_try(t0 + VP_RETRY_AFTER), Try::Retry);
        assert_eq!(h.may_try(t0 + VP_RETRY_AFTER), Try::Go);
    }

    fn qsv_cells(_: &ID3D11Device) -> Vec<String> {
        strings(&["h264_qsv"])
    }

    fn proven(_: &[String]) -> Proof {
        answered(&["h264_qsv"], &[])
    }

    fn not_proven(_: &[String]) -> Proof {
        answered(&[], &["h264_qsv"])
    }

    /// The hub's condition 4 — a claimed session never yields a frame on A's
    /// pool: every frame goes out on device B, made by A's adapter LUID, with
    /// the bytes A held, whole or a smaller box. A new A (a re-climb's fresh
    /// build) keeps B, and its frames stay on B.
    #[test]
    fn a_claimed_session_never_yields_a_frame_on_a() {
        let a = warp();
        let mut home = Home::new(
            None,
            Seams {
                cells_of: qsv_cells,
                ask: proven,
            },
        );
        assert!(home.at_open(&a, true, false, "dxgi-direct"));
        assert!(home.claimed());
        let b = home.device_b().expect("device B").clone();
        assert_ne!(b.as_raw(), a.as_raw());
        let (w, h) = (48, 20);
        for (n, (bw, bh)) in [(w, h), (32, 12), (w, h)].into_iter().enumerate() {
            let bytes = pattern(bw, bh, n as u8);
            let src = filled(&a, bw, bh, &bytes);
            let frame = home
                .hand_over(&a, &src, (bw, bh), (w, h), "dxgi-direct")
                .unwrap_or_else(|| panic!("frame {n} crossed"));
            assert_eq!(frame.device().as_raw(), b.as_raw(), "frame {n} on B");
            assert_eq!(frame.cpu(), bytes.as_slice(), "frame {n}'s bytes");
        }
        assert!(home.shares());

        // A new A on the same adapter: B stays, the slots are made on the new A.
        let a2 = warp();
        assert!(home.at_open(&a2, true, false, "dxgi-direct"));
        let bytes = pattern(w, h, 7);
        let src = filled(&a2, w, h, &bytes);
        let frame = home
            .hand_over(&a2, &src, (w, h), (w, h), "dxgi-direct")
            .expect("a frame from the new A");
        assert_eq!(frame.device().as_raw(), b.as_raw(), "still on the same B");
        assert_eq!(frame.cpu(), bytes.as_slice());
    }

    /// A refused session takes nothing: no B, no frame, and its reason. The
    /// claim is read once, at the first open, and held for the session.
    #[test]
    fn a_refused_session_keeps_one_device_for_its_life() {
        let a = warp();
        let mut home = Home::new(
            None,
            Seams {
                cells_of: qsv_cells,
                ask: not_proven,
            },
        );
        assert!(!home.at_open(&a, true, false, "dxgi-direct"));
        assert_eq!(home.refusal(), Some("not_proven:h264_qsv"));
        assert!(home.device_b().is_none());
        let src = filled(&a, 8, 8, &pattern(8, 8, 1));
        assert!(
            home.hand_over(&a, &src, (8, 8), (8, 8), "dxgi-direct")
                .is_none()
        );
        // Held: a later open with a proof that would admit it changes nothing.
        home.seams.ask = proven;
        assert!(!home.at_open(&a, true, false, "dxgi-direct"));

        for (zero_copy, cross, why) in [
            (false, false, "zero_copy_off"),
            (true, true, "cross_adapter"),
        ] {
            let mut home = Home::new(
                None,
                Seams {
                    cells_of: qsv_cells,
                    ask: proven,
                },
            );
            assert!(!home.at_open(&a, zero_copy, cross, "dxgi-direct"));
            assert_eq!(home.refusal(), Some(why));
        }
    }

    /// A home claimed on `a`, with stand-in seams.
    fn claimed_home(a: &ID3D11Device) -> Home {
        let mut home = Home::new(
            None,
            Seams {
                cells_of: qsv_cells,
                ask: proven,
            },
        );
        assert!(home.at_open(a, true, false, "dxgi-direct"));
        home
    }

    /// #5010, M1 — the one branch order, every row: a shared claim wins over
    /// anything else read as claimed, so a claimed shared session never
    /// reaches the route's branch or the one-device form's; a claimed route
    /// never takes a GPU frame on the panel's adapter.
    #[test]
    fn a_shared_claim_wins_every_row_of_the_route() {
        let rows = [
            ((false, false, false), Route::Cpu),
            ((false, false, true), Route::PanelGpu),
            ((false, true, false), Route::Cross),
            ((false, true, true), Route::Cross),
            ((true, false, false), Route::Shared),
            ((true, false, true), Route::Shared),
            ((true, true, false), Route::Shared),
            ((true, true, true), Route::Shared),
        ];
        for ((shared, cross, gpu), want) in rows {
            assert_eq!(
                route(shared, cross, gpu),
                want,
                "shared {shared}, cross {cross}, gpu {gpu}"
            );
        }
    }

    /// #5010, M1 — what R17's route reads at every open: no home, a home
    /// before its first open, or one refused, holds nothing; a claimed one
    /// holds the session for its life.
    #[test]
    fn the_route_reads_whether_this_form_holds_the_session() {
        assert!(!holds(None));
        let a = warp();
        let seams = Seams {
            cells_of: qsv_cells,
            ask: proven,
        };
        let home: Shared = Rc::new(RefCell::new(Home::new(None, seams)));
        assert!(!holds(Some(&home)), "before its first open");
        assert!(home.borrow_mut().at_open(&a, true, false, "dxgi-direct"));
        assert!(holds(Some(&home)));
        assert!(home.borrow_mut().at_open(&a, true, true, "dxgi-direct"));
        assert!(holds(Some(&home)), "held: read at the first open only");
        let refused: Shared = Rc::new(RefCell::new(Home::new(None, seams)));
        assert!(!refused.borrow_mut().at_open(&a, true, true, "dxgi-direct"));
        assert!(!holds(Some(&refused)), "the route's first");
    }

    /// #5010, m2 — a fall drops the slots, so the retry after its wait makes
    /// again what failed (D3); the frames between go out on the CPU.
    #[test]
    fn a_fall_drops_the_slots_and_the_retry_makes_them_again() {
        let a = warp();
        let mut home = claimed_home(&a);
        let (w, h) = (16, 8);
        let src = filled(&a, w, h, &pattern(w, h, 1));
        let cpu = "dxgi-direct";
        assert!(home.hand_over(&a, &src, (w, h), (w, h), cpu).is_some());
        assert_eq!(home.window.slots_made, 1);
        let t0 = Instant::now();
        home.fall(t0, cpu, "test");
        assert!(home.slots.is_none(), "the fall drops the slots");
        assert!(!home.shares());
        assert!(
            home.hand_over(&a, &src, (w, h), (w, h), cpu).is_none(),
            "within the wait: the CPU"
        );
        // The wait runs out.
        home.health.fell_at = Some(t0.checked_sub(VP_RETRY_AFTER).expect("a minute's uptime"));
        let frame = home
            .hand_over(&a, &src, (w, h), (w, h), cpu)
            .expect("the retry crosses");
        assert_eq!(home.window.slots_made, 2, "made again at the retry");
        let b = home.device_b().expect("device B").as_raw();
        assert_eq!(frame.device().as_raw(), b);
        assert!(home.shares());
    }

    /// #5010, m2 and m5 — A's side timing out is a fault of the slot. Slot 0
    /// is held by B through a forgotten guard, as
    /// `neither_side_takes_a_slot_the_other_has_not_released` holds it: A's
    /// next frame on it waits `SESSION_SYNC_MS` and misses, and the slots are
    /// made again, so the frame after crosses instead of missing every other
    /// frame for the session's life.
    #[test]
    fn a_side_s_timeout_makes_the_slots_again() {
        let a = warp();
        let mut home = claimed_home(&a);
        let (w, h) = (16, 8);
        let bytes = pattern(w, h, 2);
        let src = filled(&a, w, h, &bytes);
        let cpu = "dxgi-direct";
        for _ in 0..2 {
            assert!(home.hand_over(&a, &src, (w, h), (w, h), cpu).is_some());
        }
        // Slot 0 is next: A writes it, B takes it and never gives it back.
        let slots = &mut home.slots.as_mut().expect("the slots").slots;
        slots.fill_on_a(0, SESSION_SYNC_MS, |_, _| Ok(())).unwrap();
        std::mem::forget(slots.hold_on_b(0, 0).expect("B takes it"));
        assert!(
            home.hand_over(&a, &src, (w, h), (w, h), cpu).is_none(),
            "A times out on it"
        );
        assert_eq!(home.window.sync_timeouts, 1);
        assert!(home.slots.is_none(), "the slots go");
        let frame = home
            .hand_over(&a, &src, (w, h), (w, h), cpu)
            .expect("the next frame crosses");
        assert_eq!(home.window.slots_made, 2);
        assert_eq!(frame.cpu(), bytes.as_slice());
    }

    /// #5010, m5 — what a miss maps to, by its kind: an abandoned or retired
    /// slot makes the slots again, and so does A's timeout, while B's does
    /// not; a failure is counted; three misses running fall; the pool's
    /// refusal falls at once.
    #[test]
    fn a_miss_maps_to_its_counter_and_its_remedy() {
        let a = warp();
        let (w, h) = (16, 8);
        let src = filled(&a, w, h, &pattern(w, h, 3));
        let cpu = "dxgi-direct";
        let cross = |home: &mut Home| {
            assert!(home.hand_over(&a, &src, (w, h), (w, h), cpu).is_some());
            assert!(home.slots.is_some());
        };
        let on_a = |sync: SyncError| HandOff::OnA(anyhow::Error::new(sync).context("A's acquire"));
        let now = Instant::now();
        let mut home = claimed_home(&a);

        cross(&mut home);
        home.missed(&HandOff::OnB(SyncError::Timeout), now, cpu);
        assert_eq!(home.window.sync_timeouts, 1);
        assert!(home.slots.is_some(), "B's timeout keeps the slots");
        cross(&mut home);
        home.missed(&HandOff::OnB(SyncError::Abandoned), now, cpu);
        assert_eq!(home.window.abandoned, 1);
        assert!(home.slots.is_none(), "abandoned: made again");
        cross(&mut home);
        home.missed(&HandOff::OnB(SyncError::Retired), now, cpu);
        assert_eq!(home.window.abandoned, 2);
        assert!(home.slots.is_none(), "retired: made again");
        cross(&mut home);
        home.missed(&on_a(SyncError::Timeout), now, cpu);
        assert_eq!(home.window.sync_timeouts, 2);
        assert!(home.slots.is_none(), "A's timeout: made again");
        cross(&mut home);
        home.missed(&HandOff::OnB(SyncError::Failed(-1)), now, cpu);
        assert_eq!(home.window.sync_failed, 1);
        assert!(home.slots.is_some());
        assert_eq!(home.window.falls, 0, "no three misses running yet");
        home.missed(&HandOff::OnB(SyncError::Timeout), now, cpu);
        home.missed(&HandOff::OnB(SyncError::Timeout), now, cpu);
        assert_eq!(home.window.falls, 1, "the third running falls");
        assert!(home.slots.is_none(), "a fall drops the slots");
        assert_eq!(home.health.may_try(now), Try::Cpu);
        assert_eq!(home.window.cpu_frames, 7);

        let mut home = claimed_home(&a);
        cross(&mut home);
        home.missed(&HandOff::Pool(anyhow::anyhow!("no texture")), now, cpu);
        assert_eq!(home.window.falls, 1, "the pool's refusal falls at once");
        assert_eq!(home.health.may_try(now), Try::Cpu);
    }

    /// #5010, m3 and m5 — device B on a new LUID is made again before the old
    /// one goes: counted, one ladder entry, the slots made on the new B, and
    /// the next frame on it. A removed B is the same `alive` test
    /// (`GetDeviceRemovedReason`), and no seam removes a WARP device, so that
    /// half is not reached here.
    #[test]
    fn a_new_luid_rebuilds_b_with_a_ladder_entry() {
        let a = warp();
        let (w, h) = (16, 8);
        let bytes = pattern(w, h, 4);
        let src = filled(&a, w, h, &bytes);
        let cpu = "dxgi-direct";
        let session = ObjectId::new();
        let ladder = crate::media_plan::test_ladder(session, || {
            let seams = Seams {
                cells_of: qsv_cells,
                ask: proven,
            };
            let mut home = Home::new(Some(session), seams);
            assert!(home.at_open(&a, true, false, cpu));
            assert!(home.hand_over(&a, &src, (w, h), (w, h), cpu).is_some());
            let old = home.device_b().expect("device B").clone();
            // B's adapter moved: its LUID is no longer A's.
            home.b.as_mut().expect("device B").luid.0 ^= 1;
            assert!(home.at_open(&a, true, false, cpu));
            let new = home.device_b().expect("a new B").clone();
            assert_ne!(new.as_raw(), old.as_raw(), "a new B");
            assert_eq!(home.window.b_rebuilds, 1);
            assert!(home.slots.is_none(), "the slots were opened on the old B");
            let frame = home
                .hand_over(&a, &src, (w, h), (w, h), cpu)
                .expect("a frame on the new B");
            assert_eq!(frame.device().as_raw(), new.as_raw());
            assert_eq!(frame.cpu(), bytes.as_slice());
        });
        let steps: Vec<(&str, &str, &str)> = ladder
            .iter()
            .map(|s| (s.from.as_str(), s.to.as_str(), s.why.as_str()))
            .collect();
        assert_eq!(
            steps,
            [
                (cpu, SHARED, "crossed"),
                (SHARED, SHARED, "device_b:rebuilt")
            ]
        );
    }

    /// #5010, m4 — GPU frames off at a later open: a claimed session's frames
    /// go out on the CPU (one move), never on A's pool, and on B again once an
    /// open has them on. Not a fall.
    #[test]
    fn zero_copy_off_at_a_later_open_is_cpu_frames_never_a_s_pool() {
        let a = warp();
        let mut home = claimed_home(&a);
        let (w, h) = (16, 8);
        let src = filled(&a, w, h, &pattern(w, h, 5));
        let cpu = "dxgi-direct";
        assert!(home.hand_over(&a, &src, (w, h), (w, h), cpu).is_some());
        assert!(home.at_open(&a, false, false, cpu), "still claimed");
        for _ in 0..3 {
            assert!(home.hand_over(&a, &src, (w, h), (w, h), cpu).is_none());
        }
        assert!(!home.shares());
        assert_eq!(home.window.cpu_frames, 3);
        assert_eq!(home.window.falls, 0, "not a fall");
        assert!(home.at_open(&a, true, false, cpu));
        assert!(home.hand_over(&a, &src, (w, h), (w, h), cpu).is_some());
        assert!(home.shares());
    }

    /// FR-167 D31 (#5014) — ONE predicate, two readers: on every row the
    /// pump's capture hold (`capture::pace::shares_with`) lifts exactly where
    /// this claim takes device B, given the same panel cells and proof. Red
    /// first: before #5014 the hold read whether the proof answered every cell
    /// it was asked, and the rows marked `#5014` disagreed, two of them in the
    /// direction that put a session on CPU frames for its life.
    #[test]
    fn the_capture_hold_lifts_exactly_where_the_claim_takes_device_b() {
        use crate::media_paths;
        let on = media_paths::resolve(
            &media_paths::parse(None),
            &media_paths::parse(Some("capture_wait,zero_copy_shared")),
        );
        let both: &[&str] = &["h264_qsv", "hevc_qsv"];
        let rows: [(&str, &[&str], Proof); 10] = [
            (
                "an Intel panel, every cell proven",
                both,
                answered(both, &[]),
            ),
            (
                "#5014 case 1: an NVIDIA panel after an Intel session's proof",
                &["h264_nvenc", "hevc_nvenc"],
                answered(both, &[]),
            ),
            (
                "#5014 case 2: a cell adopted after the proof",
                both,
                answered(&["h264_qsv"], &[]),
            ),
            (
                "#5014, the other way: a refused cell the panel no longer has",
                &["h264_qsv"],
                answered(&["h264_qsv"], &["hevc_qsv"]),
            ),
            (
                "a cell the child refused",
                both,
                answered(&["h264_qsv"], &["hevc_qsv"]),
            ),
            ("an AMD panel", &["h264_amf"], answered(both, &[])),
            ("a panel whose vendor has no cell", &[], answered(both, &[])),
            ("the first session", both, Proof::Running),
            ("a proof no session asked", both, Proof::NotAsked),
            ("a child that failed", both, Proof::Failed("fault".into())),
        ];
        let mut misses = Vec::new();
        for (row, cells, proof) in rows {
            let cells = strings(cells);
            let (read, walked) = (proof.clone(), cells.clone());
            let lifts = crate::capture::pace::shares_with(&on, move || read, move || Ok(walked));
            let takes_b = claim(&cells, |_| proof).is_ok();
            if lifts != takes_b {
                misses.push(format!(
                    "{row}: the hold lifts {lifts}, the claim takes device B {takes_b}"
                ));
            }
        }
        assert!(
            misses.is_empty(),
            "the hold and the claim read two predicates:\n{}",
            misses.join("\n")
        );
    }

    /// FR-167 D31 (#5014) — the hold's walk reads the vendor the claim reads:
    /// that of the adapter owning the primary output, which device A is made
    /// on (`dxgi_direct::find_primary_output`, then `create_device_on`).
    /// Where no device is made there (a runner with no hardware output),
    /// there is nothing to compare.
    #[test]
    fn the_hold_s_walk_reads_the_vendor_of_the_device_the_capture_makes() {
        let walked = panel_vendor_now();
        // SAFETY: DXGI's factory and enumeration, then a device on the live
        // adapter it found, as the capture's own open makes device A.
        let made = unsafe {
            CreateDXGIFactory1::<IDXGIFactory1>()
                .ok()
                .and_then(|factory| super::super::dxgi_direct::find_primary_output(&factory))
                .and_then(|(adapter, _, _)| {
                    super::super::dxgi_direct::create_device_on(&adapter).ok()
                })
        };
        match made {
            Some((device, _context)) => {
                assert_eq!(
                    walked.as_ref().ok().copied(),
                    vendor_of(&device),
                    "{walked:x?}"
                )
            }
            None => eprintln!("no device on the primary output's adapter here ({walked:x?})"),
        }
    }
}
