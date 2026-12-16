// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D33 (R10a) — the RTP track's open with `cell_table` on: the rows of
//! the session's binding, walked in order, each ending in one [`Attempt`].
//!
//! The binding is read again at each open from the session's bound codec and
//! the answer in force, through the same [`pick`], so a later caps try that
//! withdrew a row leaves it out (R10b's opener carries the offer's binding,
//! and reports such a row as unproven). No Media Foundation row is ever in it
//! (D3). With no row opened the pump gets a [`NoopEncoder`], and its
//! `end_no_video` ends the session by name before it paints (#3245): a
//! session never runs on with no encoder behind its track.

use std::fmt;

use roomler_ai_remote_control::models::ChromaFormat;

use super::{CellSpec, Family, SessionPath, codec_of_name, negotiation_name, pick};
use crate::encode::{EncoderPreference, NoopEncoder, VideoEncoder};

/// How one row of a binding ended (FR-167 D33).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attempt {
    /// The winner, and the last attempt. The RTP track's frames are CPU frames.
    Opened { hw: bool },
    /// The backend's open returned an error.
    Refused { error: String },
    /// The one predicate refused it before any open: `encoder_cells_deny`
    /// with the learned list (`cells::denied_cells`).
    Denied { list: &'static str },
    /// FR-167 D33 (R10b) — the answer in force no longer proves the row: a
    /// later caps try withdrew it after the offer bound it. Never opened.
    Unproven,
}

impl Attempt {
    /// The attempt's fixed word, the `kind` of its arrow on `rc:media-plan`
    /// (the #5029 review's n4): a reader counts each kind without parsing the
    /// backend's text.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Opened { .. } => "opened",
            Self::Refused { .. } => "refused",
            Self::Denied { .. } => "denied",
            Self::Unproven => "unproven",
        }
    }
}

/// The words each attempt that did not open begins with, in its
/// [`fmt::Display`] and so in a trail's entry: [`note_kind`] reads them back.
const REFUSED: &str = "refused: ";
const DENIED: &str = "denied by ";
const UNPROVEN: &str = "not proven by the answer in force";

impl fmt::Display for Attempt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Opened { hw: true } => f.write_str("opened (hardware)"),
            Self::Opened { hw: false } => f.write_str("opened (software)"),
            Self::Refused { error } => write!(f, "{REFUSED}{error}"),
            Self::Denied { list } => write!(f, "{DENIED}{list}"),
            Self::Unproven => f.write_str(UNPROVEN),
        }
    }
}

/// FR-167 D33 (R10b, the #5029 review's n4) — the kind word of one entry of an
/// open's trail, for its arrow on `rc:media-plan`: `Some` only for a row of the
/// table named by its cell, noted with its [`Attempt`]'s words, which is how a
/// cell-table open notes (the RTP walk's `media_plan::rtp_rows_tried`, the
/// DataChannel's `bound::open_rows`). A cascade's candidate is named by its
/// encoder, so an OFF session's arrows carry no kind and its wire is as it was.
pub fn note_kind(name: &str, why: &str) -> Option<&'static str> {
    if !super::CELLS.iter().any(|r| r.id.wire() == name) {
        return None;
    }
    if why.starts_with(REFUSED) {
        Some("refused")
    } else if why.starts_with(DENIED) {
        Some("denied")
    } else if why == UNPROVEN {
        Some("unproven")
    } else {
        None
    }
}

/// The RTP track's open for one session (FR-167 D33): `cell_table`'s arm,
/// read once at the pump's start, and the session its walk reports to.
#[derive(Debug, Clone, Copy)]
pub struct RtpOpen {
    cell_table: bool,
    session_id: bson::oid::ObjectId,
}

impl RtpOpen {
    pub fn of(paths: &crate::media_paths::MediaPaths, session_id: bson::oid::ObjectId) -> Self {
        Self {
            cell_table: paths.is_new(crate::media_paths::MediaPath::CellTable),
            session_id,
        }
    }

    /// With `cell_table` on, the binding's rows ([`open_rtp_rows`]); off,
    /// the cascades as before (`encode::open_for_codec`). No row opened is a
    /// Noop, which the pump's `end_no_video` ends before anything is painted.
    pub fn open(
        self,
        codec: &str,
        width: u32,
        height: u32,
        preference: EncoderPreference,
    ) -> (Box<dyn VideoEncoder>, &'static str) {
        if self.cell_table {
            open_rtp_rows(self.session_id, codec, width, height, preference)
        } else {
            crate::encode::open_for_codec(codec, width, height, preference)
        }
    }
}

/// The RTP track's encoder for the session's bound `codec`, with
/// `cell_table` on: the first row of its binding that opens, with the codec
/// the track is bound to. Each attempt is logged with its cell, and the walk
/// goes to the session's plan (`media_plan::rtp_rows_tried`): each failed row
/// an arrow by its cell's name, to the cell that opened or to `none`.
pub fn open_rtp_rows(
    session_id: bson::oid::ObjectId,
    codec: &str,
    width: u32,
    height: u32,
    preference: EncoderPreference,
) -> (Box<dyn VideoEncoder>, &'static str) {
    let wire = codec_of_name(codec).map_or("h264", negotiation_name);
    let caps = crate::encode::caps::answer_now();
    let binding = match pick(
        SessionPath::Rtp,
        &[wire.to_string()],
        preference,
        Some(ChromaFormat::Yuv420),
        &caps,
    ) {
        Ok(b) if b.codec_name() == wire => b,
        _ => {
            tracing::warn!(
                codec = wire,
                "FR-167 D33: the RTP track's codec has no row this host opens now; no encoder, \
                 and the session ends by name"
            );
            crate::media_plan::rtp_rows_tried(session_id, None, &[]);
            return (Box::new(NoopEncoder), wire);
        }
    };
    let deny = crate::encode::cells::denied_cells();
    let walked = walk(
        &binding.rows,
        |row| crate::encode::cells::cell_denied(&deny, row.id.name(), row.chroma),
        |row| open_row(row, width, height),
    );
    let tried = match walked {
        Ok(Opened {
            encoder,
            row,
            tried,
        }) => {
            tracing::info!(
                width,
                height,
                cell = row.id.wire(),
                attempt = %Attempt::Opened { hw: encoder.is_hardware() },
                "encoder selected from the session's binding (FR-167 D33)"
            );
            crate::media_plan::rtp_rows_tried(session_id, Some(row.id.wire()), &tried);
            return (encoder, wire);
        }
        Err(tried) => tried,
    };
    tracing::warn!(
        codec = wire,
        rows = ?binding.rows.iter().map(|r| r.id.wire()).collect::<Vec<_>>(),
        "FR-167 D33: no row of the session's binding opened; no encoder, and the session ends \
         by name"
    );
    crate::media_plan::rtp_rows_tried(session_id, None, &tried);
    (Box::new(NoopEncoder), wire)
}

/// The walk: each row in the binding's order, the denylist read before any
/// open (a gate applies at every entry point, or it is a courtesy), and the
/// first row that opens is the winner. Every row before it is one [`Tried`].
/// Pure over its two seams, so a cell holds it.
pub(super) fn walk<E>(
    rows: &[&'static CellSpec],
    denied: impl Fn(&CellSpec) -> bool,
    mut open: impl FnMut(&CellSpec) -> Result<E, Attempt>,
) -> Result<Opened<E>, Vec<Tried>> {
    let mut tried = Vec::new();
    for &row in rows {
        let opened = if denied(row) {
            Err(Attempt::Denied {
                list: "encoder_cells_deny",
            })
        } else {
            open(row)
        };
        match opened {
            Ok(encoder) => {
                return Ok(Opened {
                    encoder,
                    row,
                    tried,
                });
            }
            Err(attempt) => {
                tracing::warn!(
                    cell = row.id.wire(),
                    %attempt,
                    "a row of the session's binding did not open (FR-167 D33)"
                );
                tried.push(Tried {
                    cell: row.id.wire(),
                    attempt,
                });
            }
        }
    }
    Err(tried)
}

/// The row of a binding that opened (FR-167 D33): its encoder, the row, and
/// every row tried before it, in order.
pub struct Opened<E> {
    pub encoder: E,
    pub row: &'static CellSpec,
    pub tried: Vec<Tried>,
}

/// One row of a binding that did not open: its cell, by the denylist's
/// spelling, and its [`Attempt`]. `rc:media-plan` reads these as its ladder's
/// arrows (`media_plan::rtp_rows_tried`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tried {
    pub cell: &'static str,
    pub attempt: Attempt,
}

/// One row's open, by its family. A binding holds only rows the RTP track
/// opens; the other families are refused by name, never opened.
fn open_row(row: &CellSpec, width: u32, height: u32) -> Result<Box<dyn VideoEncoder>, Attempt> {
    match row.family {
        Family::Openh264 => open_openh264(width, height),
        Family::Ffmpeg => open_ffmpeg(row, width, height),
        Family::MediaFoundation | Family::Libvpx => Err(Attempt::Refused {
            error: format!("{} is not a row the RTP track opens", row.id.wire()),
        }),
    }
}

#[cfg(feature = "openh264-encoder")]
fn open_openh264(width: u32, height: u32) -> Result<Box<dyn VideoEncoder>, Attempt> {
    crate::encode::openh264_backend::Openh264Encoder::new(width, height)
        .map(|e| Box::new(e) as Box<dyn VideoEncoder>)
        .map_err(|e| Attempt::Refused {
            error: format!("{e:#}"),
        })
}

#[cfg(not(feature = "openh264-encoder"))]
fn open_openh264(width: u32, height: u32) -> Result<Box<dyn VideoEncoder>, Attempt> {
    let _ = (width, height);
    Err(Attempt::Refused {
        error: "this build has no OpenH264 (built without openh264-encoder)".to_string(),
    })
}

#[cfg(feature = "ffmpeg-encoder")]
fn open_ffmpeg(row: &CellSpec, width: u32, height: u32) -> Result<Box<dyn VideoEncoder>, Attempt> {
    let Some(name) = row.ffmpeg_name else {
        return Err(Attempt::Refused {
            error: format!("{} names no FFmpeg encoder", row.id.wire()),
        });
    };
    if !crate::encode::ffmpeg::available() {
        return Err(Attempt::Refused {
            error: "FFmpeg is switched off (ROOMLERD_USE_FFMPEG=0)".to_string(),
        });
    }
    crate::encode::ffmpeg::FfmpegEncoder::new_rtp_named(name, width, height)
        .map(|e| Box::new(e) as Box<dyn VideoEncoder>)
        .map_err(|e| Attempt::Refused {
            error: format!("{e:#}"),
        })
}

#[cfg(not(feature = "ffmpeg-encoder"))]
fn open_ffmpeg(row: &CellSpec, width: u32, height: u32) -> Result<Box<dyn VideoEncoder>, Attempt> {
    let _ = (width, height);
    Err(Attempt::Refused {
        error: format!("{}: this build carries no FFmpeg backend", row.id.wire()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::cell_table::CELLS;

    fn row(wire: &str) -> &'static CellSpec {
        CELLS
            .iter()
            .find(|r| r.id.wire() == wire)
            .unwrap_or_else(|| panic!("no row {wire}"))
    }

    /// FR-167 D33 — the RTP open's walk: a denied row is never opened, a
    /// refused one is an attempt, and the first that opens wins, with every
    /// row before it named in order.
    #[test]
    fn the_rtp_walk_reads_the_denylist_before_any_open_and_takes_the_first_that_opens() {
        let rows = [
            row("hevc_qsv:yuv420"),
            row("hevc_nvenc:yuv420"),
            row("hevc_amf:yuv420"),
            row("hevc_vaapi:yuv420"),
        ];
        let deny = vec!["hevc_qsv:yuv420".to_string()];
        let mut tried = Vec::new();
        let walked = walk(
            &rows,
            |r| crate::encode::cells::cell_denied(&deny, r.id.name(), r.chroma),
            |r| {
                tried.push(r.id.wire());
                if r.id.wire() == "hevc_nvenc:yuv420" {
                    Err(Attempt::Refused {
                        error: "no device".into(),
                    })
                } else {
                    Ok(r.id.wire())
                }
            },
        );
        assert_eq!(
            tried,
            ["hevc_nvenc:yuv420", "hevc_amf:yuv420"],
            "never the denied row"
        );
        let Ok(Opened {
            encoder,
            row: won,
            tried: failed,
        }) = walked
        else {
            panic!("a row opened")
        };
        assert_eq!(
            (encoder, won.id.wire()),
            ("hevc_amf:yuv420", "hevc_amf:yuv420")
        );
        assert_eq!(
            failed,
            [
                Tried {
                    cell: "hevc_qsv:yuv420",
                    attempt: Attempt::Denied {
                        list: "encoder_cells_deny"
                    },
                },
                Tried {
                    cell: "hevc_nvenc:yuv420",
                    attempt: Attempt::Refused {
                        error: "no device".into()
                    },
                },
            ]
        );

        let none = walk(
            &rows,
            |_| true,
            |_| -> Result<(), Attempt> { panic!("a denied row was opened") },
        );
        assert_eq!(none.err().map(|all| all.len()), Some(rows.len()));
    }

    /// FR-167 D33 (R10b, n4) — every attempt that did not open reads back as
    /// its own kind from a trail entry named by its cell; a cascade's
    /// candidate, named by its encoder, carries none, so OFF's arrows stay.
    #[test]
    fn a_trail_entry_names_its_kind_only_for_a_cell_table_row() {
        for attempt in [
            Attempt::Refused {
                error: "no device".into(),
            },
            Attempt::Denied {
                list: "encoder_cells_deny",
            },
            Attempt::Unproven,
        ] {
            let why = attempt.to_string();
            assert_eq!(
                note_kind("hevc_qsv:yuv420", &why),
                Some(attempt.kind()),
                "{why}"
            );
            assert_eq!(note_kind("hevc_qsv", &why), None, "{why}");
        }
        assert_eq!(note_kind("hevc_qsv:yuv420", "no device"), None);
    }

    /// A family the RTP track does not open is refused by name, never opened.
    #[test]
    fn a_row_the_rtp_track_does_not_open_is_refused_by_name() {
        let mf = CELLS
            .iter()
            .find(|r| r.family == Family::MediaFoundation)
            .expect("an MF row");
        match open_row(mf, 640, 480) {
            Err(Attempt::Refused { error }) => {
                assert!(error.contains("not a row the RTP track opens"), "{error}")
            }
            other => panic!("{:?}", other.map(|e| e.name())),
        }
    }
}
