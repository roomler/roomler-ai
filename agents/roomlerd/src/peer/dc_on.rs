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
    let chroma444 = ffmpeg_chroma444(&binding);
    let codec = binding.codec;
    // The stage's openers read it by the session's id while the pump runs:
    // taken before either pump starts, and dropped when `run` returns.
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
                        chroma444,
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

/// Whether the FFmpeg pump opens a binding at 4:4:4: the binding's chroma,
/// never the request's `chroma_pref` again, which the binding already read
/// (`session_chroma`). AV1 has no 4:4:4 row, and its OFF arm passes `false`.
/// For each spelling a viewer sends this is the OFF arms'
/// `chroma_pref == Some("yuv444")`.
fn ffmpeg_chroma444(binding: &Binding) -> bool {
    binding.chroma == Some(ChromaFormat::Yuv444)
        && binding.codec != roomler_ai_remote_control::models::VideoCodec::Av1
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

#[cfg(test)]
mod tests {
    //! FR-167 D33 (R10b, the #5038 review's m3) — the ON dispatcher's wiring.
    //! `run` needs a peer connection and a live pump, so the four regressions
    //! the review named are held over its source, one cell each as its name
    //! says, and the chroma's rule is driven besides.
    use super::*;
    use crate::encode::cell_table::{
        DC_AV1, DC_H264, DC_HEVC, DC_VP9_444, SessionPath, session_chroma,
    };
    use roomler_ai_remote_control::models::VideoCodec;

    const SRC: &str = include_str!("dc_on.rs");

    /// No whitespace, and no trailing comma before a `)`, as rustfmt may
    /// write either way.
    fn squeezed(src: &str) -> String {
        let src: String = src.split_whitespace().collect();
        src.replace(",)", ")")
    }

    /// This file's code, above its cells.
    fn code() -> String {
        let src = SRC.replace("\r\n", "\n");
        src[..src.find("#[cfg(test)]\nmod tests").expect("the cells")].to_owned()
    }

    /// The body of the one fn whose head is `head`, to its closing brace at
    /// the start of a line, squeezed.
    fn body(head: &str) -> String {
        let code = code();
        assert_eq!(code.matches(head).count(), 1, "one {head:?}");
        let rest = &code[code.find(head).unwrap()..];
        squeezed(&rest[..rest.find("\n}\n").expect("its end")])
    }

    /// m3 (1) and (2): the binding is held for the pump's whole life. Red on
    /// `let _ = hold(..)` (the guard drops at once, `#[must_use]` does not
    /// fire, and every open then walks its cascade under a plan that says
    /// `cell_table`), on a hold that is a bare statement, and on a hold taken
    /// after either pump starts (its first open would find nothing held).
    #[test]
    fn the_binding_is_held_before_either_pump_and_for_its_life() {
        let run = body("pub(super) async fn run(");
        let hold = "let_held=cell_table::bound::hold(session_id,binding);";
        assert_eq!(run.matches(hold).count(), 1, "{run}");
        assert_eq!(run.matches("bound::hold(").count(), 1, "one hold");
        assert!(!run.contains("drop(_held)"), "held until `run` returns");
        let at = run.find(hold).unwrap();
        for after in [
            "matchdispatched.arm{",
            "returnsuper::run_ffmpeg_dc_session(",
            "returnsuper::run_vp9_444_dc_session(",
        ] {
            let p = run.find(after).unwrap_or_else(|| panic!("{after}"));
            assert!(at < p, "the hold comes before {after}");
        }
    }

    /// m3 (3): the FFmpeg pump's chroma is the binding's. Driven over every
    /// DataChannel transport and each spelling a viewer sends, it is the OFF
    /// arms' `chroma_pref == Some("yuv444")`, AV1 never 4:4:4. And `run`
    /// reads `chroma_pref` only to hand it to libvpx's pump, which parses its
    /// own as OFF's arm does: red on a `chroma444` read from `chroma_pref`.
    #[test]
    fn the_ffmpeg_pump_takes_its_chroma_from_the_binding() {
        for transport in [DC_HEVC, DC_AV1, DC_H264, DC_VP9_444] {
            let path = SessionPath::Dc(transport);
            let codec = path.dc_codec().expect("a DataChannel's codec");
            for ask in [None, Some("yuv420"), Some("yuv444")] {
                let binding = Binding {
                    path,
                    codec,
                    chroma: session_chroma(path, ask),
                    rows: Vec::new(),
                };
                assert_eq!(
                    ffmpeg_chroma444(&binding),
                    ask == Some("yuv444") && codec != VideoCodec::Av1,
                    "{transport} {ask:?}"
                );
            }
        }
        let run = body("pub(super) async fn run(");
        assert!(run.contains("letchroma444=ffmpeg_chroma444(&binding);"));
        assert_eq!(
            run.matches("chroma_pref").count(),
            2,
            "the destructure, and libvpx's pump: {run}"
        );
        let call = |head: &str| {
            let call = &run[run.find(head).unwrap_or_else(|| panic!("{head}"))..];
            call[..call.find(".await;").expect("its end")].to_owned()
        };
        let ffmpeg = call("returnsuper::run_ffmpeg_dc_session(");
        assert!(
            ffmpeg.contains(",priority,chroma444,chunk_framing,"),
            "{ffmpeg}"
        );
        let vpx = call("returnsuper::run_vp9_444_dc_session(");
        assert!(
            vpx.contains(",quality_state,chroma_pref,control_dc,"),
            "{vpx}"
        );
    }

    /// m3 (4): a binding that no pump in this build serves ends by name,
    /// never on the RTP track, where a viewer holding a DataChannel transport
    /// ignores the track and paints black (#3167). The dispatcher is handed
    /// no track and names no RTP road; each pump's arm returns its pump; and
    /// `no_pump` writes `no_encoder` and ends the session through
    /// `end_no_video`, whose answer is uninhabited, so it never returns into
    /// a fall-through. Red on a `no_pump` that falls to RTP.
    #[test]
    fn a_binding_with_no_pump_ends_by_name_never_on_the_rtp_track() {
        let code = squeezed(&code());
        for rtp in [
            "media_pump(",
            "on_rtp_track",
            "video_track",
            "TrackLocal",
            "open_rtp_rows",
            "RtpOpen",
        ] {
            assert!(!code.contains(rtp), "the ON dispatcher names {rtp}");
        }
        let no_pump = body("async fn no_pump(");
        assert!(no_pump.contains("crate::media_plan::no_encoder(session_id,"));
        assert!(
            no_pump.ends_with("matchsuper::end_no_video(session_id,rc_sessions,no_video).await{}"),
            "{no_pump}"
        );
        let run = body("pub(super) async fn run(");
        assert!(run.contains(
            "letSome(dispatched)=dispatchedelse{\
             returnno_pump(session_id,&rows,None,&rc_sessions,&no_video).await;};"
        ));
        assert!(
            run.ends_with(
                "no_pump(session_id,&rows,Some(dispatched.arm),&rc_sessions,&no_video).await"
            ),
            "{run}"
        );
    }
}
