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
//! | Refusal | Why |
//! |---|---|
//! | `zero_copy_off` | GPU frames are off at the open (`gpu_frame::gpu_frames_at_open`) |
//! | `cross_adapter` | R17's route claimed the session first |
//! | `no_cell` | the panel's vendor has no proven GPU-input cell |
//! | `running` | the child is running (this session asked it) |
//! | `failed` | the child did not end clean, or never started |
//! | `not_proven:<cell>` | the child's answer lacks one of the vendor's cells |
//!
//! ## What lives where
//!
//! A [`Home`] lives on the capture thread, made by the worker for a session
//! whose `zero_copy_shared` is on, and every DXGI-direct backend the worker
//! builds shares it ([`Shared`]), as R17's `cross_adapter::Home` is shared: a
//! `reset`, a fall to GDI and the climb back keep device B and its pool. A new
//! A (the re-climb's fresh build, or a `reset` that could not keep A) makes
//! the slots again on it; a new LUID, or a removed B, rebuilds B, make before
//! break, which the encoder follows once.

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
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::core::Interface;

use super::dxgi_direct::VP_RETRY_AFTER;
use crate::capture::gpu_frame::{GpuFrame, TexturePool, cell_vendor};
use crate::capture::gpu_shared::{self, HandOff, SESSION_SYNC_MS, SharedSlots, SyncError};
use crate::encode::caps::GpuSharedProof as Proof;

/// The rung's name while frames go out on B: the ladder's and the arm's.
pub(crate) const SHARED: &str = "dxgi-direct-shared";

/// The slots a session's frames cycle through: one being copied on B's
/// queue while A writes the next.
const SLOTS: usize = 2;

/// Misses running that turn a session's frames to the CPU for
/// `VP_RETRY_AFTER`.
pub(crate) const MISSES_TO_FALL: u32 = 3;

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
        crate::encode::caps::gpu_shared_proof()
    } else {
        crate::encode::caps::gpu_shared_ensure(cells)
    }
}

/// The proven GPU-input cells of the vendor of `device`'s adapter.
fn vendor_cells(device: &ID3D11Device) -> Vec<String> {
    let Some(vendor) = vendor_of(device) else {
        return Vec::new();
    };
    crate::capture::gpu_input_cells()
        .into_iter()
        .filter(|c| cell_vendor(c) == Some(vendor))
        .collect()
}

fn vendor_of(device: &ID3D11Device) -> Option<u32> {
    let dxgi: IDXGIDevice = device.cast().ok()?;
    // SAFETY: plain COM calls on a live device and the adapter it returns.
    unsafe { dxgi.GetAdapter().and_then(|a| a.GetDesc()) }
        .ok()
        .map(|d| d.VendorId)
}

/// The claim rule ([module docs](self)): `Ok` takes device B; `Err` names why
/// not. `cells` are the panel vendor's proven GPU-input cells; their QSV ones
/// are asked of the proof.
pub(crate) fn claim(cells: &[String], ask: impl FnOnce(&[String]) -> Proof) -> Result<(), String> {
    if cells.is_empty() {
        return Err("no_cell".into());
    }
    let asked: Vec<String> = cells
        .iter()
        .filter(|c| c.ends_with("_qsv"))
        .cloned()
        .collect();
    let proof = ask(&asked);
    match &proof {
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
    /// claim; every one keeps device B on A's adapter. Whether the session is
    /// claimed.
    pub(crate) fn at_open(
        &mut self,
        a: &ID3D11Device,
        zero_copy: bool,
        cross_claimed: bool,
        cpu: &'static str,
    ) -> bool {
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
            Some(SyncError::Timeout) => self.window.sync_timeouts += 1,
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

    /// The session has fallen: one line, and the ladder's entry.
    fn fell(&mut self, cpu: &'static str, why: &str) {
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
    use crate::encode::caps::GpuSharedAnswer as Answer;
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
}
