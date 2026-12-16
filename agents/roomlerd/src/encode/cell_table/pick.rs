// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 R10 (D33) — a session's binding: the rows its path opens, read from
//! the table once the transport is known (FR-135 §6.5's `pick`).
//!
//! A [`Binding`] is the codec a session binds and the rows its open walks, in
//! order. Its rows are the table's own: proven on this host by the answer in
//! force (`AgentCaps::video_cells`, which a learned deny and a withdrawn form
//! already leave out), serving the session's path, and never a Media
//! Foundation row (D3). So the codec a session binds is the codec of the rows
//! it opens, by construction.

use roomler_ai_remote_control::models::{AgentCaps, ChromaFormat, VideoCell, VideoCodec};

use super::{CELLS, CellSpec, DC_AV1, DC_H264, DC_HEVC, DC_VP9_444, Family, MediaPath};
use crate::encode::EncoderPreference;

/// The path a session's video takes, once its transport is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPath {
    /// The RTP track: no transport was negotiated.
    Rtp,
    /// A DataChannel pump, by its transport's wire name.
    Dc(&'static str),
}

impl SessionPath {
    /// The path of a negotiated transport. A name this build does not pump is
    /// the RTP track, as `peer::media_pump` falls through to it.
    pub fn of(transport: Option<&str>) -> Self {
        [DC_HEVC, DC_AV1, DC_H264, DC_VP9_444]
            .into_iter()
            .find(|t| transport == Some(*t))
            .map_or(Self::Rtp, Self::Dc)
    }

    /// The transport's wire name, `None` on the RTP track.
    pub fn transport(self) -> Option<&'static str> {
        match self {
            Self::Rtp => None,
            Self::Dc(t) => Some(t),
        }
    }

    /// The table's column for the path.
    pub fn media_path(self) -> MediaPath {
        match self {
            Self::Rtp => MediaPath::Rtp,
            Self::Dc(_) => MediaPath::Dc,
        }
    }

    /// The codec a DataChannel transport carries: its pump encodes nothing
    /// else, whatever was picked.
    pub fn dc_codec(self) -> Option<VideoCodec> {
        match self {
            Self::Rtp => None,
            Self::Dc(DC_HEVC) => Some(VideoCodec::Hevc),
            Self::Dc(DC_AV1) => Some(VideoCodec::Av1),
            Self::Dc(DC_H264) => Some(VideoCodec::H264),
            Self::Dc(_) => Some(VideoCodec::Vp9),
        }
    }
}

/// What a session binds: its codec, and the rows its open walks, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binding {
    pub path: SessionPath,
    pub codec: VideoCodec,
    /// The chroma the session asked for, `None` when it said none.
    pub chroma: Option<ChromaFormat>,
    pub rows: Vec<&'static CellSpec>,
}

impl Binding {
    /// The codec as the session's `chosen_codec` spells it (`h265`).
    pub fn codec_name(&self) -> &'static str {
        super::negotiation_name(self.codec)
    }
}

/// Why no row could be bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoCell {
    /// RTP: no codec the browser decodes has a row the RTP open walks here.
    NoCommonCodec,
    /// A DataChannel: its transport's codec has no row proven here.
    NoRow { transport: &'static str },
}

/// The chroma a session's request asked for, read as its pumps read
/// `chroma_pref`: the RTP track carries 4:2:0 alone; VP9 takes the session's
/// word (`yuv420` or `yuv444`); HEVC, AV1 and H.264 go 4:4:4 only when the
/// session says `yuv444`. `None` is no word, which each pump reads its own
/// way ([`pick`]).
pub fn session_chroma(path: SessionPath, chroma_pref: Option<&str>) -> Option<ChromaFormat> {
    match path {
        SessionPath::Rtp => Some(ChromaFormat::Yuv420),
        SessionPath::Dc(DC_VP9_444) => {
            chroma_pref.and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                "yuv420" | "420" => Some(ChromaFormat::Yuv420),
                "yuv444" | "444" => Some(ChromaFormat::Yuv444),
                _ => None,
            })
        }
        SessionPath::Dc(_) if chroma_pref == Some("yuv444") => Some(ChromaFormat::Yuv444),
        SessionPath::Dc(_) => Some(ChromaFormat::Yuv420),
    }
}

/// The chroma a `family`'s pump runs a session that said none at, as the OFF
/// arms read it: libvpx's VP9 pump reads `ROOMLERD_VP9_CHROMA`, then 4:4:4
/// (`peer::vp9_chroma_is_444`); FFmpeg's DataChannel pumps read no word as
/// 4:2:0 (`media_pump`'s `wants_444`), and the RTP track carries 4:2:0 alone.
/// So an unsaid VP9 binding is FFmpeg's 4:2:0 rows, then libvpx's at its
/// default (FR-167 R10b): the OFF dispatcher's `vp9_qsv` open, by rows.
pub fn unsaid_chroma(path: SessionPath, family: Family) -> ChromaFormat {
    match (path, family) {
        (SessionPath::Dc(DC_VP9_444), Family::Libvpx) => vp9_chroma_default(),
        _ => ChromaFormat::Yuv420,
    }
}

/// `ROOMLERD_VP9_CHROMA`, as libvpx's pump reads it.
#[cfg(feature = "vp9-444")]
fn vp9_chroma_default() -> ChromaFormat {
    match crate::encode::libvpx::vp9_chroma_from_env() {
        crate::encode::libvpx::Vp9Chroma::Yuv444 => ChromaFormat::Yuv444,
        crate::encode::libvpx::Vp9Chroma::Yuv420 => ChromaFormat::Yuv420,
    }
}

/// A build with no libvpx carries no `data-channel-vp9-444`, so nothing
/// reads this; 4:4:4 is the pump's own default.
#[cfg(not(feature = "vp9-444"))]
fn vp9_chroma_default() -> ChromaFormat {
    ChromaFormat::Yuv444
}

/// The codec of a `chosen_codec` spelling.
pub fn codec_of_name(name: &str) -> Option<VideoCodec> {
    match name.to_ascii_lowercase().as_str() {
        "h264" => Some(VideoCodec::H264),
        "h265" | "hevc" => Some(VideoCodec::Hevc),
        "av1" => Some(VideoCodec::Av1),
        "vp9" => Some(VideoCodec::Vp9),
        _ => None,
    }
}

/// The answer in force's cell for `row`: its encoder's `video_cells` entry,
/// when it holds the row's chroma.
fn cell_of<'a>(row: &CellSpec, caps: &'a AgentCaps) -> Option<&'a VideoCell> {
    caps.video_cells.iter().find(|c| {
        c.codec == row.codec.wire()
            && c.backend == row.backend.wire()
            && c.chroma.iter().any(|ch| ch == row.chroma.wire())
    })
}

/// The answer in force proves `row`: its encoder is a `video_cells` entry
/// with the row's chroma.
pub fn proven_here(row: &CellSpec, caps: &AgentCaps) -> bool {
    cell_of(row, caps).is_some()
}

/// `encoder_preference` as a filter (Dv14), on both paths: `software` keeps
/// the rows the hello calls software. `auto` and `hardware` keep the table's
/// order, which puts a codec's hardware rows before its software floor.
///
/// ⚠️ The DataChannel's half (R10b) moved together with the ON hello's
/// (`hello_on`, which drops a transport the preference leaves no row for) and
/// the DataChannel's open, which walks these rows (FR-167 D33's amendment,
/// #5029 review M1). Filtering here alone would refuse a transport the hello
/// advertises: every FFmpeg row is hardware.
/// `every_advertised_transport_binds_under_every_preference` holds the rule.
fn admits(preference: EncoderPreference, row: &CellSpec, caps: &AgentCaps) -> bool {
    match preference {
        EncoderPreference::Software => cell_of(row, caps).is_some_and(|c| !c.hw),
        EncoderPreference::Auto | EncoderPreference::Hardware => true,
    }
}

/// The chroma forms a binding walks, in order. RTP carries 4:2:0 alone. VP9
/// has no 4:2:0 fallback from 4:4:4, because the viewer configured its decoder
/// for the profile it asked for (`docs/encoders.md`); HEVC and H.264 fall back
/// to 4:2:0 and report it.
fn chroma_order(
    path: SessionPath,
    codec: VideoCodec,
    chroma: ChromaFormat,
) -> &'static [ChromaFormat] {
    use ChromaFormat::{Yuv420, Yuv444};
    match (path, codec, chroma) {
        (SessionPath::Rtp, _, _) | (_, _, Yuv420) => &[Yuv420],
        (_, VideoCodec::Vp9, Yuv444) => &[Yuv444],
        (_, _, Yuv444) => &[Yuv444, Yuv420],
    }
}

/// The rows `path` opens for `codec` on this host, in the order an open walks
/// them: by chroma, then the table's own order. A session that said no chroma
/// gets each family's row at the chroma its pump reads no word as
/// ([`unsaid_chroma`]), in the table's order. Never a Media Foundation row
/// (D3).
fn rows_for(
    path: SessionPath,
    codec: VideoCodec,
    chroma: Option<ChromaFormat>,
    preference: EncoderPreference,
    caps: &AgentCaps,
) -> Vec<&'static CellSpec> {
    let serves = move |r: &CellSpec| {
        r.codec == codec
            && r.family != Family::MediaFoundation
            && r.has_path(path.media_path())
            && proven_here(r, caps)
            && admits(preference, r, caps)
    };
    match chroma {
        Some(chroma) => chroma_order(path, codec, chroma)
            .iter()
            .flat_map(|c| CELLS.iter().filter(move |r| r.chroma == *c && serves(r)))
            .collect(),
        None => CELLS
            .iter()
            .filter(|r| r.chroma == unsaid_chroma(path, r.family) && serves(r))
            .collect(),
    }
}

/// FR-135 §6.5's `pick`, run once the transport is known: the codec a session
/// binds and the rows its open walks, read from the rows alone.
///
/// - A DataChannel binds its transport's codec, which its viewer chose to
///   decode: the pump encodes nothing else (Dv1).
/// - The RTP track binds H.264 first when the browser lists it or lists
///   nothing (Dv16), then AV1 and HEVC where the browser lists them. A codec
///   binds only with a row the RTP open walks here, so with Media Foundation
///   retired (D3) an RTP session never binds AV1.
/// - No such row is a refusal by name, never a track with no encoder behind it
///   (#3256's class).
pub fn pick(
    path: SessionPath,
    browser: &[String],
    preference: EncoderPreference,
    chroma: Option<ChromaFormat>,
    caps: &AgentCaps,
) -> Result<Binding, NoCell> {
    let decodes = |c: VideoCodec| {
        browser.is_empty()
            || browser
                .iter()
                .any(|b| b.eq_ignore_ascii_case(super::negotiation_name(c)))
    };
    let codecs: Vec<VideoCodec> = match path.dc_codec() {
        Some(codec) => vec![codec],
        None => [VideoCodec::H264, VideoCodec::Av1, VideoCodec::Hevc]
            .into_iter()
            .filter(|c| decodes(*c))
            .collect(),
    };
    codecs
        .into_iter()
        .map(|codec| Binding {
            path,
            codec,
            chroma,
            rows: rows_for(path, codec, chroma, preference, caps),
        })
        .find(|b| !b.rows.is_empty())
        .ok_or(match path {
            SessionPath::Rtp => NoCell::NoCommonCodec,
            SessionPath::Dc(transport) => NoCell::NoRow { transport },
        })
}
