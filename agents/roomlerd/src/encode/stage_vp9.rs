// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R8 part 2 (FR-167 #5004) — libvpx's VP9 on the encode stage: the
//! backend seam (`stage::StageBackend`) and the session's opener
//! (`stage::StageOpener`), so `media_pump_vp9_444_dc`'s loop becomes the same
//! stage as the FFmpeg one (#5003 §7).
//!
//! What the old pump did inline, and where it is now:
//!
//! | The old pump (`peer.rs`, `media_pump_vp9_444_dc`) | Here |
//! |---|---|
//! | a dims change: `Vp9Encoder::new_with_fps_chroma` inline on the frame path, the frame waiting out the open (R8's RED) | [`VpxBackend::spec_for`] / [`VpxBackend::build`] on the builder thread, adopted at a frame boundary: make-before-break (FR-70 M2's shape) |
//! | an open that fails: `Vp9Encoder::new failed — pump exits`, silent to the viewer | [`VpxOpener::open`]'s [`OpenFault`], whose trail names `libvpx-vp9` and the reason, which the shell hands to `rc:media-plan` |
//! | FR-74 P3's worst-quality cap at each rebuild and each transport flip, in place | at the open and in [`VpxBackend::apply_profile`], in place (no IDR, no reopen) |
//! | rc.39/43's scene-change detector and rc.45's motion boost (`set_speed`), after each encode | [`Motion`], inside [`VpxBackend::encode`] |
//! | an odd frame dropped before the encoder | the open at its even crop, the frame coded at that crop (`Vp9Encoder::bgra_to_yuv`) |
//! | FR-112 P1's clock, asked by FR-70 M1's encoder thread | asked once by the stage's thread before its first open (`EncodeStage::spawn`, by [`VpxBackend`]'s `HARDWARE = false`), as for every backend on the stage |
//!
//! ⚠️ **No log in the pass (FR-167 D28).** The old pump wrote the scene
//! change and the boost's two edges as INFO lines from its loop. Here they are
//! counts in [`VpxTelemetry`], atomics the shell reads at its heartbeat and
//! writes the lines from. The encoder's own lines (`set_max_quantizer`'s at a
//! flip, a control that failed) stay where they were: they are libvpx's, as an
//! FFmpeg open's are FFmpeg's.
//!
//! ⚠️ **FR-148's charge is not here** (D51 B4g, #5004 Q-D). The old pump
//! encodes through `encode_charged` where the in-flight budget acts (`path_model
//! on`, lab only, held); everywhere else that is `encode_sync`, which this
//! calls. The PR names the gap beside the design's §7 lag, for FR-148's owner
//! to rule before `on` leaves the lab.

use std::collections::VecDeque;
use std::os::raw::c_int;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use roomler_ai_remote_control::models::ChromaFormat;

use super::charge::Gate;
use super::layering::Layering;
use super::libvpx::{VP9_MAX_Q_UNCAPPED, Vp9Chroma, Vp9Encoder};
use super::stage::{
    BackendFacts, BackendStats, OpenAt, OpenFault, RateApplied, RateMoveCost, StageBackend,
    StageOpener,
};
use super::thread::EncoderOps;
use super::{EncodedPacket, VideoEncoder};
use crate::capture::Frame;
use crate::media_plan::OpenTrail;

/// rc.39/43 — a delta this many times the rolling average, and at least
/// [`SCENE_CHANGE_MIN_BYTES`], is a scene change.
const SCENE_CHANGE_SPIKE_RATIO: usize = 8;
const SCENE_CHANGE_MIN_BYTES: usize = 150_000;
/// rc.43 — no second firing within this of the last.
const SCENE_CHANGE_MIN_INTERVAL: Duration = Duration::from_millis(1500);
/// rc.39 — the rolling window of delta sizes.
const SCENE_WINDOW: usize = 30;
/// rc.45 — the boost's cpu-used, and how many access units it lasts.
const MOTION_BOOST_CPU_USED: c_int = 8;
const MOTION_BOOST_DURATION_FRAMES: u64 = 60;

/// The `rc:media-plan` trail's name for a libvpx open that failed.
const TRAIL_NAME: &str = "libvpx-vp9";

/// What the session fixes once, at its start, for every libvpx encoder it
/// opens: the old pump read each of these once before its loop (the chroma at
/// each rebuild, from the session's pick or the environment; see
/// [`VpxOpener::new`]).
#[derive(Clone, Debug)]
pub(crate) struct VpxSession {
    /// FR-148 P4b-6 6d — the temporal-layer switch every encoder is handed,
    /// so a replacement keeps it.
    pub layering: Layering,
    /// rc.45 — `ROOMLERD_VP9_CPU_USED`, what a fresh encoder starts at
    /// (`apply_screen_content_controls` reads the same).
    pub base_cpu_used: c_int,
    /// FR-74 P3 — the worst-quality cap on a direct path.
    pub direct_max_q: u32,
    /// rc.234 — `ROOMLERD_SCENE_KF=1`: a scene change forces a key frame.
    pub scene_kf: bool,
}

impl VpxSession {
    /// The environment's, read once where the session starts.
    pub(crate) fn from_env(layering: Layering) -> Self {
        VpxSession {
            layering,
            base_cpu_used: super::libvpx::cpu_used_from_env(),
            direct_max_q: super::libvpx::vp9_direct_max_q_from_env(),
            scene_kf: super::libvpx::scene_kf_from_env(),
        }
    }

    /// FR-74 P3 — the worst-quality cap for a transport profile.
    fn max_q(&self, constrained: bool) -> u32 {
        if constrained {
            VP9_MAX_Q_UNCAPPED
        } else {
            self.direct_max_q
        }
    }
}

/// The heartbeat's view of the motion heuristics and the profile, kept by the
/// backend on the stage's thread and read by the shell (D28: the lines the old
/// pump wrote from its loop, written by the controller's side instead).
/// Atomics only; totals, so a reader takes deltas.
#[derive(Debug, Default)]
pub(crate) struct VpxTelemetry {
    /// rc.39 — scene changes detected (cooldown passed).
    pub scene_changes: AtomicU64,
    /// rc.234 — of those, the key frames forced (`ROOMLERD_SCENE_KF=1`).
    pub scene_keyframes: AtomicU64,
    /// rc.45 — the boost engaged, and expired.
    pub boosts: AtomicU64,
    pub boost_ends: AtomicU64,
    /// The cpu-used the live encoder runs at.
    pub cpu_used: AtomicI32,
    /// FR-74 P3 — the worst-quality cap the live encoder runs at.
    pub max_q: AtomicU64,
    /// Encoders adopted from a replacement (dims or frame rate moves).
    pub adopted: AtomicU64,
}

/// rc.39/43's detector and rc.45's boost, as the old pump kept them. The
/// detector's window and its cooldown are the session's (they outlive an
/// encoder, as the pump's did); the boost is the encoder's (an open starts at
/// the base cpu-used, as the pump's rebuild reset it).
#[derive(Debug)]
struct Motion {
    recent: VecDeque<usize>,
    last_fire: Option<Instant>,
    /// Access units this encoder coded: the boost's clock (the pump counted
    /// `frames_encoded += packets.len()`).
    coded: u64,
    boost_until: u64,
    cpu_used: c_int,
}

impl Motion {
    fn new(base_cpu_used: c_int) -> Self {
        Motion {
            recent: VecDeque::with_capacity(SCENE_WINDOW),
            last_fire: None,
            coded: 0,
            boost_until: 0,
            cpu_used: base_cpu_used,
        }
    }

    /// A new encoder: the boost ends with the old one (the pump's rebuild:
    /// `current_cpu_used = base_cpu_used; motion_boost_until_frame = 0`).
    fn fresh_encoder(&mut self, base_cpu_used: c_int) {
        self.coded = 0;
        self.boost_until = 0;
        self.cpu_used = base_cpu_used;
    }

    /// After one encode: the detector over its access units, then the boost's
    /// edges. Returns what the encoder must be told: a key frame for the next
    /// frame (`scene_kf` on), and a new cpu-used.
    fn after_encode(
        &mut self,
        packets: &[EncodedPacket],
        now: Instant,
        session: &VpxSession,
        tele: &VpxTelemetry,
    ) -> MotionMoves {
        let mut moves = MotionMoves::default();
        self.coded += packets.len() as u64;
        let mut spike = false;
        for pkt in packets {
            if pkt.is_keyframe {
                // rc.39: a key frame's size would skew the average for seconds.
                self.recent.clear();
                continue;
            }
            let size = pkt.data.len();
            if !self.recent.is_empty() {
                let avg = self.recent.iter().sum::<usize>() / self.recent.len();
                if avg > 0
                    && size >= SCENE_CHANGE_MIN_BYTES
                    && size > avg * SCENE_CHANGE_SPIKE_RATIO
                {
                    spike = true;
                }
            }
            self.recent.push_back(size);
            if self.recent.len() > SCENE_WINDOW {
                self.recent.pop_front();
            }
        }
        if spike {
            let cooling = self
                .last_fire
                .is_some_and(|t| now.saturating_duration_since(t) < SCENE_CHANGE_MIN_INTERVAL);
            if !cooling {
                tele.scene_changes.fetch_add(1, Relaxed);
                if session.scene_kf {
                    moves.key_frame = true;
                    tele.scene_keyframes.fetch_add(1, Relaxed);
                }
                self.last_fire = Some(now);
                if self.cpu_used != MOTION_BOOST_CPU_USED {
                    moves.cpu_used = Some(MOTION_BOOST_CPU_USED);
                    self.cpu_used = MOTION_BOOST_CPU_USED;
                    tele.boosts.fetch_add(1, Relaxed);
                }
                self.boost_until = self.coded + MOTION_BOOST_DURATION_FRAMES;
            }
        }
        if self.boost_until > 0
            && self.coded >= self.boost_until
            && self.cpu_used != session.base_cpu_used
        {
            moves.cpu_used = Some(session.base_cpu_used);
            self.cpu_used = session.base_cpu_used;
            self.boost_until = 0;
            tele.boost_ends.fetch_add(1, Relaxed);
        }
        moves
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct MotionMoves {
    key_frame: bool,
    cpu_used: Option<c_int>,
}

fn vp9_chroma(c: ChromaFormat) -> Vp9Chroma {
    match c {
        ChromaFormat::Yuv444 => Vp9Chroma::Yuv444,
        _ => Vp9Chroma::Yuv420,
    }
}

/// One libvpx encoder at `dims` (a frame's, odd allowed: it opens at the even
/// crop), `fps`, `bps`, with the session's layering and the profile's cap.
fn open_encoder(
    dims: (u32, u32),
    fps: u32,
    bps: u32,
    chroma: Vp9Chroma,
    session: &VpxSession,
    constrained: bool,
) -> Result<Vp9Encoder> {
    let (w, h) = (dims.0 & !1, dims.1 & !1);
    if w == 0 || h == 0 {
        bail!("vp9-444: no even crop of {}x{} to open at", dims.0, dims.1);
    }
    let mut enc =
        Vp9Encoder::new_with_fps_chroma(w, h, fps, chroma)?.with_layering(session.layering.clone());
    VideoEncoder::set_bitrate(&mut enc, bps);
    if !constrained {
        // FR-74 P3: relay keeps libvpx's 63, which a fresh encoder has.
        enc.set_max_quantizer(session.direct_max_q);
    }
    Ok(enc)
}

/// What a replacement is built from (FR-70 M2's `RebuildSpec`, for libvpx).
#[derive(Debug)]
pub(crate) struct VpxSpec {
    dims: (u32, u32),
    fps: u32,
    bps: u32,
    chroma: Vp9Chroma,
    constrained: bool,
    session: VpxSession,
}

/// A replacement opened on the builder thread.
pub(crate) struct VpxReplacement {
    enc: Vp9Encoder,
    dims: (u32, u32),
    fps: u32,
    constrained: bool,
}

/// libvpx as the stage drives it.
pub(crate) struct VpxBackend {
    enc: Vp9Encoder,
    /// The dims the stage opened it for: the frame's, which may be one pixel
    /// over the encoder's on an odd side.
    dims: (u32, u32),
    fps: u32,
    /// The transport profile the live encoder's cap is set for.
    constrained: bool,
    session: VpxSession,
    motion: Motion,
    tele: Arc<VpxTelemetry>,
    rate_moves: u64,
    idr_count: u64,
    adopted: u64,
}

impl VpxBackend {
    fn new(
        enc: Vp9Encoder,
        dims: (u32, u32),
        fps: u32,
        constrained: bool,
        session: VpxSession,
        tele: Arc<VpxTelemetry>,
    ) -> Self {
        let motion = Motion::new(session.base_cpu_used);
        tele.cpu_used.store(session.base_cpu_used, Relaxed);
        tele.max_q.store(u64::from(enc.max_quantizer()), Relaxed);
        VpxBackend {
            enc,
            dims,
            fps,
            constrained,
            session,
            motion,
            tele,
            rate_moves: 0,
            idr_count: 0,
            adopted: 0,
        }
    }
}

impl StageBackend for VpxBackend {
    type Replacement = VpxReplacement;
    type Spec = VpxSpec;
    /// libvpx codes on the CPU. The stage's thread asks for its clock by this
    /// before its first open (FR-112 P1, `EncodeStage::spawn`), and libvpx's
    /// workers, made at the first encode, inherit it: the one ask there is.
    const HARDWARE: bool = false;

    /// `gate` is not read: libvpx grants by its pts, and D51 B4g's charge is
    /// not here (the module docs).
    fn encode(
        &mut self,
        frame: &Frame,
        force_idr: bool,
        _gate: Option<Gate>,
    ) -> Result<Vec<EncodedPacket>> {
        if force_idr {
            VideoEncoder::request_keyframe(&mut self.enc);
        }
        let packets = self.enc.encode_sync(frame)?;
        self.idr_count += packets.iter().filter(|p| p.is_keyframe).count() as u64;
        let moves = self
            .motion
            .after_encode(&packets, Instant::now(), &self.session, &self.tele);
        if moves.key_frame {
            // rc.234's opt-in: the next frame is coded as a key frame.
            VideoEncoder::request_keyframe(&mut self.enc);
        }
        if let Some(cpu) = moves.cpu_used {
            self.enc.set_speed(cpu);
            self.tele.cpu_used.store(cpu, Relaxed);
        }
        Ok(packets)
    }

    /// libvpx's rate is a runtime setting (`vpx_codec_enc_config_set`): in
    /// place, the same stream, no key frame.
    fn apply_rate(&mut self, bps: u32) -> RateApplied {
        VideoEncoder::set_bitrate(&mut self.enc, bps);
        self.rate_moves += 1;
        RateApplied::InPlace
    }

    fn spec_for(&self, w: u32, h: u32, fps: u32, bps: u32) -> Option<VpxSpec> {
        Some(VpxSpec {
            dims: (w, h),
            fps,
            bps,
            chroma: self.enc.chroma(),
            constrained: self.constrained,
            session: self.session.clone(),
        })
    }

    fn build(spec: VpxSpec) -> Result<VpxReplacement> {
        let enc = open_encoder(
            spec.dims,
            spec.fps,
            spec.bps,
            spec.chroma,
            &spec.session,
            spec.constrained,
        )?;
        Ok(VpxReplacement {
            enc,
            dims: spec.dims,
            fps: spec.fps,
            constrained: spec.constrained,
        })
    }

    fn replacement_shape(replacement: &VpxReplacement) -> ((u32, u32), u32) {
        (replacement.dims, replacement.fps)
    }

    fn adopt(&mut self, replacement: VpxReplacement) -> bool {
        // A profile 0/1 change is a decoder reconfigure the viewer never asked
        // for (encoder-cells §5: a profile mismatch is a blank canvas).
        if replacement.enc.chroma() != self.enc.chroma() {
            return false;
        }
        let VpxReplacement {
            mut enc,
            dims,
            fps,
            constrained,
        } = replacement;
        // A flip while it was opening: the profile follows the live one.
        if constrained != self.constrained {
            enc.set_max_quantizer(self.session.max_q(self.constrained));
        }
        self.enc = enc;
        self.dims = dims;
        self.fps = fps;
        self.motion.fresh_encoder(self.session.base_cpu_used);
        self.adopted += 1;
        self.tele.adopted.fetch_add(1, Relaxed);
        self.tele
            .cpu_used
            .store(self.session.base_cpu_used, Relaxed);
        self.tele
            .max_q
            .store(u64::from(self.enc.max_quantizer()), Relaxed);
        true
    }

    fn facts(&self) -> BackendFacts {
        BackendFacts {
            name: VideoEncoder::name(&self.enc),
            hw: false,
            chroma444: matches!(self.enc.chroma(), Vp9Chroma::Yuv444),
            rate_move: RateMoveCost::InPlace { idr: false },
            maxrate_bps: EncoderOps::current_maxrate_bps(&self.enc),
            fresh: self.enc.is_fresh(),
            dims: self.dims,
            fps: self.fps,
        }
    }

    fn stats(&mut self) -> BackendStats {
        BackendStats {
            rate_moves: self.rate_moves,
            rebuilds: self.adopted,
            idr_count: self.idr_count,
            input_path: "cpu",
            ..BackendStats::default()
        }
    }

    /// FR-74 P3 at a transport flip, in place: the old pump's
    /// `set_max_quantizer` on the live encoder, no IDR, no reopen.
    fn apply_profile(&mut self, constrained: bool) {
        if constrained == self.constrained {
            return;
        }
        self.constrained = constrained;
        self.enc.set_max_quantizer(self.session.max_q(constrained));
        self.tele
            .max_q
            .store(u64::from(self.enc.max_quantizer()), Relaxed);
    }
}

/// The stage's opener for the libvpx loop: the old pump's inline open, at the
/// plan's answer, on the stage's thread.
pub(crate) struct VpxOpener {
    session: VpxSession,
    tele: Arc<VpxTelemetry>,
    /// FR-167 D33 row 5 (R10b) — the session's libvpx rows with `cell_table`
    /// on (`cell_table::bound`); `None` opens as before.
    bound: Option<Vec<&'static crate::encode::cell_table::CellSpec>>,
}

impl VpxOpener {
    /// `session`: read once where the pump starts. The chroma is the plan's
    /// (`StageFields::chroma`, the shell's `RateLaw::Vp9::chroma444`), which
    /// the shell resolves as the old pump did at each rebuild: the session's
    /// pick, else `ROOMLERD_VP9_CHROMA`, else 4:4:4.
    pub(crate) fn new(session: VpxSession, tele: Arc<VpxTelemetry>) -> Self {
        VpxOpener {
            session,
            tele,
            bound: None,
        }
    }

    /// FR-167 D33 row 5 (R10b) — with `cell_table` on, each open walks the
    /// session's libvpx row at the plan's chroma (`cell_table::bound::open_rows`):
    /// the denylist and the answer in force are read before the open, and a
    /// row that did not open is on the trail by its cell. `None`, a session
    /// that holds no binding, opens as before.
    pub(crate) fn bound(
        mut self,
        rows: Option<Vec<&'static crate::encode::cell_table::CellSpec>>,
    ) -> Self {
        self.bound = rows;
        self
    }
}

impl StageOpener for VpxOpener {
    type Backend = VpxBackend;

    fn open(&mut self, at: &OpenAt, _frame: &Frame) -> Result<(VpxBackend, OpenTrail), OpenFault> {
        let trail = OpenTrail::default();
        let open = || {
            open_encoder(
                at.dims,
                at.fps,
                at.bps,
                vp9_chroma(at.chroma),
                &self.session,
                at.constrained,
            )
        };
        let opened = {
            let _recording = trail.recording();
            match &self.bound {
                None => {
                    let opened = open();
                    if let Err(e) = &opened {
                        // R2 — the trail names the cell and why: the old pump's
                        // `Vp9Encoder::new failed — pump exits` reached no viewer.
                        crate::media_plan::note_candidate_failed(TRAIL_NAME, e);
                    }
                    opened.map_err(|e| e.to_string())
                }
                Some(rows) => {
                    let at_chroma: Vec<_> = rows
                        .iter()
                        .copied()
                        .filter(|r| r.chroma == at.chroma)
                        .collect();
                    crate::encode::cell_table::bound::open_rows(&at_chroma, |_| {
                        open().map_err(|e| crate::encode::cell_table::Attempt::Refused {
                            error: e.to_string(),
                        })
                    })
                    .map(|opened| opened.encoder)
                }
            }
        };
        match opened {
            Ok(enc) => Ok((
                VpxBackend::new(
                    enc,
                    at.dims,
                    at.fps,
                    at.constrained,
                    self.session.clone(),
                    Arc::clone(&self.tele),
                ),
                trail,
            )),
            Err(error) => Err(OpenFault { error, trail }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::stage::{ExitWhy, Replaced, StageEvent, StageNote};
    use super::super::stage_vp9_cells::{Harness, TestSource, frame, plan};
    use super::*;
    use crate::peer::TargetResolution;

    fn session(scene_kf: bool) -> VpxSession {
        VpxSession {
            layering: Layering::default(),
            base_cpu_used: 6,
            direct_max_q: 16,
            scene_kf,
        }
    }

    fn at(dims: (u32, u32), constrained: bool) -> OpenAt {
        OpenAt {
            dims,
            fps: 30,
            bps: 2_000_000,
            chroma: ChromaFormat::Yuv420,
            cq_bias: 0,
            constrained,
        }
    }

    fn pkt(size: usize, key: bool) -> EncodedPacket {
        EncodedPacket {
            data: vec![0; size],
            is_keyframe: key,
            duration_us: 0,
            qp: None,
            discardable: false,
        }
    }

    fn opener() -> VpxOpener {
        VpxOpener::new(session(false), Arc::new(VpxTelemetry::default()))
    }

    /// rc.39/43/45, as the old pump kept them: a delta 8× the rolling average
    /// and at least 150 KB is a scene change, at most one per 1.5 s; it raises
    /// cpu-used to 8 for 60 access units, then cpu-used goes back to the base;
    /// a key frame empties the window. A forced key frame only under rc.234's
    /// opt-in. Counted for the heartbeat, never logged in the pass (D28).
    #[test]
    fn the_boost_rides_the_scene_change_and_expires() {
        for scene_kf in [false, true] {
            let s = session(scene_kf);
            let t = VpxTelemetry::default();
            let mut m = Motion::new(6);
            let t0 = Instant::now();
            for _ in 0..10 {
                assert_eq!(
                    m.after_encode(&[pkt(10_000, false)], t0, &s, &t),
                    MotionMoves::default()
                );
            }
            let fired = m.after_encode(&[pkt(200_000, false)], t0, &s, &t);
            assert_eq!(
                fired,
                MotionMoves {
                    key_frame: scene_kf,
                    cpu_used: Some(MOTION_BOOST_CPU_USED),
                }
            );
            assert_eq!(t.scene_changes.load(Relaxed), 1);
            assert_eq!(t.scene_keyframes.load(Relaxed), u64::from(scene_kf));
            // Inside the cooldown a second spike changes nothing.
            let quiet = t0 + Duration::from_millis(1000);
            assert_eq!(
                m.after_encode(&[pkt(2_000_000, false)], quiet, &s, &t),
                MotionMoves::default()
            );
            assert_eq!(t.scene_changes.load(Relaxed), 1);
            // 60 access units after the firing, cpu-used goes back (one was
            // the spike inside the cooldown).
            for _ in 0..58 {
                assert_eq!(
                    m.after_encode(&[pkt(10_000, false)], quiet, &s, &t),
                    MotionMoves::default()
                );
            }
            assert_eq!(
                m.after_encode(&[pkt(10_000, false)], quiet, &s, &t),
                MotionMoves {
                    key_frame: false,
                    cpu_used: Some(6),
                }
            );
            assert_eq!(t.boosts.load(Relaxed), 1);
            assert_eq!(t.boost_ends.load(Relaxed), 1);
            // A key frame empties the window: the next delta has no average.
            m.after_encode(&[pkt(500_000, true)], quiet, &s, &t);
            let later = t0 + Duration::from_secs(5);
            assert_eq!(
                m.after_encode(&[pkt(400_000, false)], later, &s, &t),
                MotionMoves::default()
            );
        }
    }

    /// #5004 — an odd frame (the old pump dropped every one) opens libvpx at
    /// its even crop and is coded at it; the stage still sees the frame's dims.
    #[test]
    fn an_odd_frame_opens_and_codes_at_its_even_crop() {
        let f = frame(641, 361, 1);
        let (mut b, _) = opener()
            .open(&at((641, 361), false), &f)
            .expect("an odd frame opens");
        assert_eq!(b.facts().dims, (641, 361));
        let out = b.encode(&f, false, None).expect("an odd frame codes");
        assert!(
            out.iter().any(|p| p.is_keyframe),
            "the first frame is a key frame"
        );
        assert!(!b.facts().fresh);
    }

    /// R8's RED (b), its fix at the open: an open that fails is an `OpenFault`
    /// whose trail names `libvpx-vp9` and the reason, which the shell hands
    /// to `rc:media-plan` (the old pump's `Vp9Encoder::new failed — pump
    /// exits` reached no viewer).
    #[test]
    fn an_open_that_fails_names_libvpx_and_why() {
        let fault = match opener().open(&at((1, 1), false), &frame(2, 2, 0)) {
            Err(fault) => fault,
            Ok(_) => panic!("a 1x1 open has no even crop"),
        };
        assert!(fault.error.contains("even crop"), "{}", fault.error);
        let trail = fault.trail.take();
        assert_eq!(trail.len(), 1, "{trail:?}");
        assert_eq!(trail[0].0, TRAIL_NAME);
        assert_eq!(trail[0].1, fault.error);
    }

    /// FR-74 P3 at a flip, in place (no reopen, no key frame), and a
    /// replacement specced before a flip adopted after it: the cap follows the
    /// live profile. A replacement's first frame is a key frame.
    #[test]
    fn the_cap_follows_the_profile_in_place_and_across_a_replacement() {
        let (mut b, _) = opener()
            .open(&at((320, 180), false), &frame(320, 180, 1))
            .unwrap();
        assert_eq!(b.enc.max_quantizer(), 16);
        b.encode(&frame(320, 180, 2), false, None).unwrap();
        b.apply_profile(true);
        assert_eq!(b.enc.max_quantizer(), VP9_MAX_Q_UNCAPPED);
        let out = b.encode(&frame(320, 180, 3), false, None).unwrap();
        assert!(
            !out.iter().any(|p| p.is_keyframe),
            "a flip forced a key frame"
        );
        let spec = b
            .spec_for(480, 270, 30, 2_000_000)
            .expect("libvpx replaces");
        let r = VpxBackend::build(spec).expect("the replacement opens");
        assert_eq!(VpxBackend::replacement_shape(&r), ((480, 270), 30));
        b.apply_profile(false);
        assert!(b.adopt(r));
        assert_eq!(
            b.enc.max_quantizer(),
            16,
            "the cap follows the live profile"
        );
        assert_eq!(b.facts().dims, (480, 270));
        assert!(b.facts().fresh);
        let out = b.encode(&frame(480, 270, 4), false, None).unwrap();
        assert!(out.iter().any(|p| p.is_keyframe));
        assert_eq!(b.stats().rebuilds, 1);
    }

    /// AC3, R8's RED (a) fixed — a dims change on the VP9 loop opens its
    /// replacement off the stage and adopts it at a frame boundary: one ask
    /// and one open over the whole run (the session's first), the frames keep
    /// coming at the old dims while the replacement opens, then at the new
    /// ones, and none is dropped across the move. The old pump opened inline
    /// on the frame path, the frame waiting out the open.
    #[test]
    fn a_dims_change_opens_off_the_stage_and_never_inline() {
        let mut h = Harness::start(
            opener(),
            TestSource::new((1280, 720), Duration::from_millis(15)),
            plan((640, 360), 1),
        );
        let (mut asked, mut built, mut before, mut after) = (0, 0, 0, 0);
        let (mut replacing, mut adopted_us, mut moved) = (false, None, false);
        let mut last_at: Option<Instant> = None;
        let mut gap_max = Duration::ZERO;
        let until = Instant::now() + Duration::from_secs(60);
        while after < 10 && Instant::now() < until {
            let Some(ev) = h.next(Duration::from_millis(500)) else {
                continue;
            };
            match h.drive(ev, 2_000_000) {
                Some(StageEvent::OpenAsked(_)) => asked += 1,
                Some(StageEvent::Built(_)) => built += 1,
                Some(StageEvent::Note {
                    what: StageNote::Replacing { kind, to, .. },
                    ..
                }) => {
                    assert_eq!(kind, Replaced::Dims);
                    assert_eq!(to, (960, 540));
                    replacing = true;
                }
                Some(StageEvent::Adopted {
                    kind,
                    facts,
                    open_us,
                    ..
                }) => {
                    assert_eq!(kind, Replaced::Dims);
                    assert_eq!(facts.dims, (960, 540));
                    adopted_us = Some(open_us);
                }
                Some(StageEvent::Encoded(e)) => {
                    if let Some(prev) = last_at.replace(e.at_gate)
                        && moved
                    {
                        gap_max = gap_max.max(e.at_gate.saturating_duration_since(prev));
                    }
                    if adopted_us.is_none() {
                        assert_eq!(e.dims, (640, 360), "a frame at new dims before adoption");
                        before += 1;
                        if before == 10 && !moved {
                            moved = true;
                            h.publish(|p| {
                                p.stage.target = TargetResolution::Fixed {
                                    width: 960,
                                    height: 540,
                                };
                                p.dims = (960, 540);
                                p.stage.replace_bps = 3_000_000;
                            });
                        }
                    } else if e.dims == (960, 540) {
                        after += 1;
                    }
                }
                Some(StageEvent::Dropped { why, .. }) if built > 0 => {
                    panic!("a frame dropped ({why:?}) across the move")
                }
                Some(StageEvent::Fault { what, .. }) => panic!("a fault: {what:?}"),
                Some(StageEvent::Exited { why }) => panic!("the stage ended: {why:?}"),
                _ => {}
            }
        }
        h.finish();
        assert!(replacing, "no replacement was asked");
        let open_us = adopted_us.expect("the replacement was never adopted");
        assert_eq!((asked, built), (1, 1), "an open ran on the stage");
        assert!(after >= 10, "{after} frames at the new dims");
        eprintln!(
            "dims move 640x360 -> 960x540: the replacement opened in {open_us} us off the \
             stage; the largest gap between frames across the move was {gap_max:?}"
        );
    }

    /// The stage's exit for an open that fails carries the reason and the
    /// trail the shell hands to `rc:media-plan` (R2's `no_encoder`).
    #[test]
    fn a_failed_open_ends_the_stage_with_its_reason() {
        let mut h = Harness::start(
            opener(),
            TestSource::new((1, 1), Duration::from_millis(15)),
            plan((1, 1), 1),
        );
        let until = Instant::now() + Duration::from_secs(30);
        let mut why = None;
        while why.is_none() && Instant::now() < until {
            if let Some(ev) = h.next(Duration::from_millis(500))
                && let Some(StageEvent::Exited { why: w }) = h.drive(ev, 2_000_000)
            {
                why = Some(w);
            }
        }
        h.finish();
        match why {
            Some(ExitWhy::NoEncoder(error, trail)) => {
                assert!(error.contains("even crop"), "{error}");
                assert_eq!(trail.take()[0].0, TRAIL_NAME);
            }
            other => panic!("the stage ended {other:?}"),
        }
    }
}
