// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R8 — the FFmpeg encoder on the encode stage (#5003 §2, A5): the
//! backend seam over FR-70 M1's [`EncoderOps`], which the FFmpeg encoder
//! already implements whole, and the session's opener.
//!
//! The opener is the old pump's inline open moved onto the stage's thread
//! (`peer.rs`, `media_pump_ffmpeg_dc`): the capture device of a GPU frame
//! (FR-118 P2-2) and R12's `high_refresh` scope around one constructor call,
//! with R2's trail recorded on the thread that opens. The constructor itself
//! is the session's codec cascade, which stays `peer`'s (`FfmpegDcCodec`), so
//! the shell hands it in as [`OpenFn`].

use anyhow::Result;

use super::ffmpeg::FfmpegEncoder;
use super::ffmpeg::encoder::{RateStats, RebuildSpec, RebuiltEncoder};
use super::stage::{BackendStats, OpenAt, OpenFault, Ops, Rebuilds, StageOpener};
use crate::capture::Frame;
use crate::media_plan::OpenTrail;

impl Rebuilds for FfmpegEncoder {
    fn open_rebuilt(spec: RebuildSpec) -> Result<RebuiltEncoder> {
        FfmpegEncoder::open_rebuilt(spec)
    }

    fn rebuilt_shape(rebuilt: &RebuiltEncoder) -> ((u32, u32), u32) {
        (rebuilt.dims(), rebuilt.fps())
    }

    /// The counts are the live encoder's own totals, as the old pump's line
    /// printed them; the four stage averages are this window's (FR-118 P0),
    /// zero across an encoder change, as `StageTimes::window_ms_since` reads.
    fn window_stats(now: &RateStats, base: &RateStats) -> BackendStats {
        BackendStats {
            rate_moves: u64::from(now.rate_moves),
            rebuilds: u64::from(now.rebuilds),
            swaps: u64::from(now.swaps),
            idr_count: now.idr_count,
            input_gpu: now.input.gpu,
            input_reason: now.input.reason,
            input_path: now.input.path(),
            stage_ms: now.stage.window_ms_since(&base.stage).unwrap_or([0.0; 4]),
            given_bps: now.stage.given_bps_since(&base.stage),
        }
    }
}

/// The session's codec cascade: `(w, h, fps, maxrate, cq_bias, chroma444,
/// constrained, the backend that opened last)`, the old pump's
/// `FfmpegDcCodec::open`.
pub(crate) type OpenFn = Box<
    dyn FnMut(u32, u32, u32, usize, i32, bool, bool, Option<&'static str>) -> Result<FfmpegEncoder>
        + Send,
>;

/// The stage's opener for the FFmpeg loop.
pub(crate) struct FfmpegOpener {
    open: OpenFn,
    /// R12 — the open's `high_refresh` scope, read once per session.
    high_refresh: bool,
    /// rc.445 — the backend that opened last: the next rebuild tries it first,
    /// skipping the cascade's dead prefix.
    last_encoder_name: Option<&'static str>,
    /// FR-132 — the session's record of its GPU form, the stage's ladder's too.
    gpu_form: super::gpu_form::GpuForm,
}

impl FfmpegOpener {
    pub(crate) fn new(open: OpenFn, high_refresh: bool) -> Self {
        FfmpegOpener {
            open,
            high_refresh,
            last_encoder_name: None,
            gpu_form: super::gpu_form::GpuForm::default(),
        }
    }
}

impl StageOpener for FfmpegOpener {
    type Backend = Ops<FfmpegEncoder>;

    fn gpu_frame(&self, frame: &Frame) -> bool {
        super::ffmpeg::gpu_hint::device_of(frame).is_some()
    }

    fn gpu_form(&self) -> super::gpu_form::GpuForm {
        self.gpu_form.clone()
    }

    fn open(
        &mut self,
        at: &OpenAt,
        frame: &Frame,
    ) -> Result<(Ops<FfmpegEncoder>, OpenTrail), OpenFault> {
        // FR-118 P2-2 — a GPU frame names its capture device, and a QSV
        // encoder opened in its scope takes GPU frames from it, until the
        // session gives that form up (FR-132).
        let on = super::ffmpeg::gpu_hint::OpenOn::of(frame, self.gpu_form.clone());
        let trail = OpenTrail::default();
        let chroma444 = matches!(
            at.chroma,
            roomler_ai_remote_control::models::ChromaFormat::Yuv444
        );
        let preferred = self.last_encoder_name;
        let open = &mut self.open;
        let opened = {
            // R2 — what this open tries before its answer: recorded on THIS
            // thread, the one that opens (a thread-local guard).
            let _recording = trail.recording();
            super::ffmpeg::opening(on, self.high_refresh, || {
                open(
                    at.dims.0,
                    at.dims.1,
                    at.fps,
                    at.bps as usize,
                    at.cq_bias,
                    chroma444,
                    at.constrained,
                    preferred,
                )
            })
        };
        match opened {
            Ok(encoder) => {
                self.last_encoder_name = Some(crate::encode::VideoEncoder::name(&encoder));
                Ok((Ops::new(encoder, at.dims, at.fps), trail))
            }
            Err(e) => Err(OpenFault {
                error: e.to_string(),
                trail,
            }),
        }
    }
}

/// FR-167 R8 part 1 (#5008, M6) — the opener's proofs.
#[cfg(test)]
mod m6_tests;
