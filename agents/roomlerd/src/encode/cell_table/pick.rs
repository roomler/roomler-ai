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

use roomler_ai_remote_control::models::{AgentCaps, ChromaFormat, VideoCodec};

use super::{CELLS, CellSpec, DC_AV1, DC_H264, DC_HEVC, DC_VP9_444, MediaPath};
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
    /// The chroma the session asked for.
    pub chroma: ChromaFormat,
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
    /// No codec the browser decodes has a row the path opens here.
    NoCommonCodec,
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

/// The answer in force proves `row`: its encoder is a `video_cells` entry
/// with the row's chroma.
pub fn proven_here(row: &CellSpec, caps: &AgentCaps) -> bool {
    caps.video_cells.iter().any(|c| {
        c.codec == row.codec.wire()
            && c.backend == row.backend.wire()
            && c.chroma.iter().any(|ch| ch == row.chroma.wire())
    })
}

/// FR-135 §6.5's `pick`, run once the transport is known.
///
/// R10a's RED: the old readers behind the new seam. The codec is
/// `peer::session_codec`'s, and the rows are those the old open reaches for
/// the path: the transport's codec on a DataChannel, the picked codec on RTP.
pub fn pick(
    path: SessionPath,
    browser: &[String],
    preference: EncoderPreference,
    chroma: ChromaFormat,
    caps: &AgentCaps,
) -> Result<Binding, NoCell> {
    let _ = preference;
    let chosen = crate::peer::session_codec(browser, caps, path.transport());
    let codec = codec_of_name(&chosen).ok_or(NoCell::NoCommonCodec)?;
    let opens = path.dc_codec().unwrap_or(codec);
    let rows = CELLS
        .iter()
        .filter(|r| {
            r.codec == opens
                && r.has_path(path.media_path())
                && proven_here(r, caps)
                && (r.chroma == chroma || r.chroma == ChromaFormat::Yuv420)
        })
        .collect();
    Ok(Binding {
        path,
        codec,
        chroma,
        rows,
    })
}
