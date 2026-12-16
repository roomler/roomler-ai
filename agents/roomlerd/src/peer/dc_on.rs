// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D33 row 4 (R10b) — the DataChannel dispatcher with `cell_table` on.
//!
//! A DataChannel session whose paths run `cell_table` is dispatched here, at
//! its pump's spawn (`AgentPeer::new`), never inside `media_pump`: that pump's
//! four DataChannel arms are the OFF branch, verbatim until R10's delete PR
//! (`cell_table::tests::the_four_dc_arms_stand_verbatim_on_the_off_branch`).
//! The arm is the family of the binding's first row (`cell_table::dispatch`).
//! A binding that mixes families (VP9's: FFmpeg's `vp9_qsv` or `vp9_vaapi`,
//! then libvpx) pre-opens its first row here, and the pre-open is on
//! `rc:media-plan` either way (`pre_open`; the hub's q10b1 ruling (a)). The
//! binding is then held for the pump's life (`cell_table::bound`), where the
//! stage's openers read it.
//!
//! | | OFF (`media_pump`'s four arms) | ON (here) |
//! |---|---|---|
//! | The pump | by the negotiated transport | by the family of the binding's first row |
//! | `data-channel-vp9-444` | `vp9_qsv`'s probe open in the daemon, then libvpx | the binding's first row pre-opened only when its rows mix families, then the next family |
//! | A pump this build lacks | falls through to the RTP track | never reached, since the binding holds rows this build proved; were it reached, the session ends by name (`no_common_codec`), as its RTP open would |
//! | The open | each pump's cascade | the stage's openers walk the binding's rows |

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64};

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::ChromaFormat;
use tokio::sync::mpsc;
use tracing::{info, warn};
use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;

use super::TargetResolution;
use crate::encode::cell_table::{self, Attempt, Binding, CellSpec, DcArm, Family};
use crate::lock_state;

type Stash = Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>;

/// What either DataChannel pump takes, as `media_pump` hands it to its arms.
pub(super) struct DcParts {
    pub session_id: ObjectId,
    pub video_bytes_dc: Stash,
    pub keyframe_requested: Arc<AtomicBool>,
    pub target_resolution: Arc<std::sync::Mutex<TargetResolution>>,
    pub lock_state_rx: tokio::sync::watch::Receiver<lock_state::Observed>,
    pub quality_state: Arc<AtomicU8>,
    pub chroma_pref: Option<String>,
    pub chunk_framing: bool,
    pub control_dc: Stash,
    pub pc: Arc<RTCPeerConnection>,
    pub capture_native_dims: Arc<AtomicU64>,
    pub encoded_dims: Arc<AtomicU64>,
    pub viewer_report: Arc<crate::encode::viewer_rate::ViewerFeedback>,
    pub priority: Arc<AtomicU8>,
    pub rc_sessions: crate::rc_sessions::RcSessionRegistry,
    /// #3245 — set before a session with no pump asks for its end.
    pub no_video: Arc<AtomicBool>,
    pub stats_now: mpsc::Sender<ObjectId>,
    pub media_paths: crate::media_paths::MediaPaths,
    pub session_end: tokio_util::sync::CancellationToken,
}

/// The DataChannel session `parts` describes, run on its binding's pump.
#[cfg_attr(
    not(all(feature = "ffmpeg-encoder", feature = "vp9-444")),
    allow(unused_variables)
)]
pub(super) async fn run(binding: Binding, parts: DcParts) {
    let DcParts {
        session_id,
        video_bytes_dc,
        keyframe_requested,
        target_resolution,
        lock_state_rx,
        quality_state,
        chroma_pref,
        chunk_framing,
        control_dc,
        pc,
        capture_native_dims,
        encoded_dims,
        viewer_report,
        priority,
        rc_sessions,
        no_video,
        stats_now,
        media_paths,
        session_end,
    } = parts;
    let rows: Vec<&str> = binding.rows.iter().map(|r| r.id.wire()).collect();
    let pre = match binding.rows.first() {
        Some(&first) if cell_table::mixes_families(&binding) => Some(
            tokio::task::spawn_blocking(move || pre_open(first))
                .await
                .unwrap_or_else(|e| Attempt::Refused {
                    error: format!("the pre-open's thread ended: {e}"),
                }),
        ),
        _ => None,
    };
    let dispatched = cell_table::dispatch(&binding, move |_| {
        pre.unwrap_or_else(|| Attempt::Refused {
            error: "no pre-open ran".to_string(),
        })
    });
    let Some(dispatched) = dispatched else {
        return no_pump(session_id, &rows, None, &rc_sessions, &no_video).await;
    };
    if let Some(tried) = &dispatched.pre_open {
        let next = cell_table::rows_of(&binding, dispatched.arm)
            .first()
            .map(|r| r.id.wire());
        info!(
            %session_id,
            cell = tried.cell,
            attempt = %tried.attempt,
            arm = ?dispatched.arm,
            "FR-167 D33: the dispatcher pre-opened the binding's first row (q10b1 (a))"
        );
        crate::media_plan::pre_open(session_id, tried, next);
    }
    info!(
        %session_id,
        arm = ?dispatched.arm,
        codec = binding.codec_name(),
        ?rows,
        "FR-167 D33: the DataChannel session runs its binding's pump"
    );
    let chroma444 = binding.chroma == Some(ChromaFormat::Yuv444);
    let codec = binding.codec;
    // The stage's openers read it by the session's id while the pump runs.
    let _held = cell_table::bound::hold(session_id, binding);
    match dispatched.arm {
        DcArm::Ffmpeg => {
            #[cfg(feature = "ffmpeg-encoder")]
            {
                if crate::encode::ffmpeg::available() {
                    return super::run_ffmpeg_dc_session(
                        ffmpeg_codec(codec),
                        session_id,
                        video_bytes_dc,
                        keyframe_requested,
                        target_resolution,
                        lock_state_rx,
                        quality_state,
                        control_dc,
                        pc,
                        capture_native_dims,
                        encoded_dims,
                        viewer_report,
                        priority,
                        // AV1 has no 4:4:4 row, and its OFF arm passes `false`.
                        chroma444 && codec != roomler_ai_remote_control::models::VideoCodec::Av1,
                        chunk_framing,
                        rc_sessions,
                        stats_now,
                        media_paths,
                        session_end,
                    )
                    .await;
                }
            }
        }
        DcArm::Libvpx => {
            #[cfg(feature = "vp9-444")]
            {
                return super::run_vp9_444_dc_session(
                    session_id,
                    video_bytes_dc,
                    keyframe_requested,
                    target_resolution,
                    lock_state_rx,
                    quality_state,
                    chroma_pref,
                    control_dc,
                    pc,
                    capture_native_dims,
                    encoded_dims,
                    viewer_report,
                    priority,
                    chunk_framing,
                    rc_sessions,
                    stats_now,
                    media_paths,
                )
                .await;
            }
        }
    }
    no_pump(
        session_id,
        &rows,
        Some(dispatched.arm),
        &rc_sessions,
        &no_video,
    )
    .await
}

/// A binding whose family has no pump in this build, or no row at all: the
/// session ends by name before anything is painted (#3245's road, the one end
/// a viewer does not retry), never on the RTP track (the #5029 review's n3).
async fn no_pump(
    session_id: ObjectId,
    rows: &[&str],
    arm: Option<DcArm>,
    rc_sessions: &crate::rc_sessions::RcSessionRegistry,
    no_video: &AtomicBool,
) {
    warn!(
        %session_id,
        ?arm,
        ?rows,
        "FR-167 D33: no DataChannel pump in this build serves the session's binding; \
         the session ends by name"
    );
    crate::media_plan::no_encoder(
        session_id,
        "no DataChannel pump in this build serves the session's binding",
        &[],
    );
    match super::end_no_video(session_id, rc_sessions, no_video).await {}
}

/// The pre-open of a mixed binding's first row (q10b1 (a)), on a blocking
/// thread: the row walk's gates first (the denylist, the answer in force),
/// then the row's own open at the capability probe's settings, as OFF's
/// `vp9_qsv` probe open was (480x270).
fn pre_open(row: &'static CellSpec) -> Attempt {
    let deny = crate::encode::cells::denied_cells();
    if crate::encode::cells::cell_denied(&deny, row.id.name(), row.chroma) {
        return Attempt::Denied {
            list: "encoder_cells_deny",
        };
    }
    if !cell_table::proven_here(row, &crate::encode::caps::answer_now()) {
        return Attempt::Unproven;
    }
    match row.family {
        Family::Ffmpeg => pre_open_ffmpeg(row),
        // Only an FFmpeg row leads a mixed binding today (VP9's).
        Family::Libvpx | Family::Openh264 | Family::MediaFoundation => Attempt::Refused {
            error: format!("{} has no pre-open", row.id.wire()),
        },
    }
}

#[cfg(feature = "ffmpeg-encoder")]
fn pre_open_ffmpeg(row: &'static CellSpec) -> Attempt {
    use crate::encode::VideoEncoder;
    let Some(name) = row.ffmpeg_name else {
        return Attempt::Refused {
            error: format!("{} names no FFmpeg encoder", row.id.wire()),
        };
    };
    if !crate::encode::ffmpeg::available() {
        return Attempt::Refused {
            error: "FFmpeg is switched off (ROOMLERD_USE_FFMPEG=0)".to_string(),
        };
    }
    match crate::encode::ffmpeg::FfmpegEncoder::new_named_probe(
        name,
        480,
        270,
        row.chroma == ChromaFormat::Yuv444,
    ) {
        Ok(encoder) => Attempt::Opened {
            hw: encoder.is_hardware(),
        },
        Err(e) => Attempt::Refused {
            error: format!("{e:#}"),
        },
    }
}

#[cfg(not(feature = "ffmpeg-encoder"))]
fn pre_open_ffmpeg(row: &'static CellSpec) -> Attempt {
    Attempt::Refused {
        error: format!("{}: this build carries no FFmpeg backend", row.id.wire()),
    }
}

/// The FFmpeg pump's codec for a binding's.
#[cfg(feature = "ffmpeg-encoder")]
fn ffmpeg_codec(codec: roomler_ai_remote_control::models::VideoCodec) -> super::FfmpegDcCodec {
    use roomler_ai_remote_control::models::VideoCodec;
    match codec {
        VideoCodec::Hevc => super::FfmpegDcCodec::Hevc,
        VideoCodec::Vp9 => super::FfmpegDcCodec::Vp9,
        VideoCodec::Av1 => super::FfmpegDcCodec::Av1,
        VideoCodec::H264 => super::FfmpegDcCodec::H264,
    }
}
