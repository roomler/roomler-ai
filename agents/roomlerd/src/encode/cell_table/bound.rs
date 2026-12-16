// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D33 row 5 (R10b) — a DataChannel session's binding, held for its
//! pump's life, and the one open that walks it on R8's stage.
//!
//! The binding is decided at the offer (`signaling::binding_at_the_offer`)
//! and handed to the ON dispatcher (`peer::dc_on`), which holds it here by the
//! session's id while the session's pump runs. The stage's openers read it
//! where they are built (FFmpeg's `peer::encode_stage_ffmpeg::open_fn`,
//! libvpx's `VpxOpener::bound`), so the old pumps' signatures and the four OFF
//! arms stay as they were (FR-167 D33's source cell). A session with no
//! binding held opens by its cascade, as before.
//!
//! ⚠️ The old loops do not read it: a session whose stage was refused
//! (`encode_stage:<why>`) opens by its cascade, and its plan says so
//! (`cell_table:requires:encode_stage`, `media_plan::path_refused`). A follower
//! of a shared pipeline (`media_share`) opens nothing: it runs its leader's
//! encoder, as under OFF.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::ChromaFormat;

use super::open::{Opened, walk};
use super::{Attempt, Binding, CellSpec, Family, proven_here};

/// Each binding held, by its session's id, with the token of the hold that
/// put it there.
fn registry() -> MutexGuard<'static, HashMap<ObjectId, (u64, Binding)>> {
    static BOUND: OnceLock<Mutex<HashMap<ObjectId, (u64, Binding)>>> = OnceLock::new();
    BOUND
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// A session's binding, held until this drops: the ON dispatcher keeps it
/// for as long as the session's pump runs.
///
/// The #5038 review's n2 — it removes only the binding its own hold put
/// there. Two holds of one session's id can overlap: a re-offer builds its
/// peer while the old pump, aborted, has not yet dropped its hold. The old
/// hold's late drop then leaves the new session's binding where it is.
#[must_use = "the binding leaves the registry when this drops"]
pub struct Held {
    session_id: ObjectId,
    token: u64,
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut bound = registry();
        if bound
            .get(&self.session_id)
            .is_some_and(|(token, _)| *token == self.token)
        {
            bound.remove(&self.session_id);
        }
    }
}

/// Hold `binding` for `session_id`'s openers, in place of any binding an
/// earlier hold of the same id left.
pub fn hold(session_id: ObjectId, binding: Binding) -> Held {
    static TOKENS: AtomicU64 = AtomicU64::new(0);
    let token = TOKENS.fetch_add(1, Ordering::Relaxed);
    registry().insert(session_id, (token, binding));
    Held { session_id, token }
}

/// The rows of `family` in the binding `session_id` holds, in its order;
/// `None` when it holds none (`cell_table` off, or an RTP session).
pub fn rows(session_id: ObjectId, family: Family) -> Option<Vec<&'static CellSpec>> {
    registry().get(&session_id).map(|(_, b)| {
        b.rows
            .iter()
            .copied()
            .filter(|r| r.family == family)
            .collect()
    })
}

/// The order one FFmpeg open walks a binding's FFmpeg rows, as the old
/// cascades did by name: at 4:4:4 the binding's own order, which holds
/// HEVC's and H.264's 4:2:0 fallback after their 4:4:4 rows and none for VP9
/// (`pick::chroma_order`); at 4:2:0 its 4:2:0 rows, the backend that opened
/// last first (rc.445's `preferred`, which a 4:4:4 open skips, as
/// `FfmpegDcCodec::open` does).
pub fn ffmpeg_order(
    rows: &[&'static CellSpec],
    chroma444: bool,
    preferred: Option<&str>,
) -> Vec<&'static CellSpec> {
    if chroma444 {
        return rows.to_vec();
    }
    let mut at_420: Vec<&'static CellSpec> = rows
        .iter()
        .copied()
        .filter(|r| r.chroma == ChromaFormat::Yuv420)
        .collect();
    if let Some(name) = preferred
        && let Some(i) = at_420.iter().position(|r| r.ffmpeg_name == Some(name))
    {
        let row = at_420.remove(i);
        at_420.insert(0, row);
    }
    at_420
}

/// FR-167 D33 row 5 — one open of a DataChannel session's `rows`, on the
/// stage's thread: each in order, the denylist read before any open (a gate
/// applies at every entry point, or it is a courtesy), a row the answer in
/// force no longer proves never opened ([`Attempt::Unproven`]), and the first
/// that opens wins. Each row that did not open is noted on the open's trail by
/// its cell and its attempt's words (`media_plan::note_candidate_failed`),
/// which the shell turns into the ladder's arrows, each with its kind
/// (`cell_table::note_kind`), as it does a cascade's candidates. `open`'s own
/// notes (FFmpeg's dispatch names its encoder) are set aside, so a row is said
/// once. `Err` holds the words for the shell's fault.
pub fn open_rows<E>(
    rows: &[&'static CellSpec],
    mut open: impl FnMut(&CellSpec) -> Result<E, Attempt>,
) -> Result<Opened<E>, String> {
    let deny = crate::encode::cells::denied_cells();
    let caps = crate::encode::caps::answer_now();
    let walked = walk(
        rows,
        |row| crate::encode::cells::cell_denied(&deny, row.id.name(), row.chroma),
        |row| {
            if !proven_here(row, &caps) {
                return Err(Attempt::Unproven);
            }
            crate::media_plan::unrecorded(|| open(row))
        },
    );
    let tried = match &walked {
        Ok(opened) => &opened.tried,
        Err(tried) => tried,
    };
    for t in tried {
        crate::media_plan::note_candidate_failed(t.cell, &t.attempt);
    }
    walked.map_err(|tried| match tried.last() {
        Some(last) => format!(
            "no row of the session's binding opened (the last, {}: {})",
            last.cell, last.attempt
        ),
        None => "the session's binding holds no row for this open".to_string(),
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

    fn wires(rows: &[&'static CellSpec]) -> Vec<&'static str> {
        rows.iter().map(|r| r.id.wire()).collect()
    }

    /// The registry holds a binding for its session alone, by family, and lets
    /// it go when the hold drops.
    #[test]
    fn a_held_binding_is_read_by_its_session_alone_until_the_hold_drops() {
        let id = ObjectId::new();
        let other = ObjectId::new();
        let binding = Binding {
            path: crate::encode::cell_table::SessionPath::Dc(crate::encode::cell_table::DC_VP9_444),
            codec: roomler_ai_remote_control::models::VideoCodec::Vp9,
            chroma: None,
            rows: vec![row("vp9_qsv:yuv420"), row("vp9_libvpx:yuv444")],
        };
        let held = hold(id, binding);
        assert_eq!(
            rows(id, Family::Ffmpeg).map(|r| wires(&r)),
            Some(vec!["vp9_qsv:yuv420"])
        );
        assert_eq!(
            rows(id, Family::Libvpx).map(|r| wires(&r)),
            Some(vec!["vp9_libvpx:yuv444"])
        );
        assert_eq!(rows(other, Family::Ffmpeg), None, "another session's");
        drop(held);
        assert_eq!(rows(id, Family::Ffmpeg), None, "gone with its hold");
    }

    /// The #5038 review's n2 — an old peer's late drop takes only its own
    /// hold. A re-offer's session holds its binding while the old pump's
    /// hold of the same id is still alive; that hold's drop leaves the new
    /// binding in place, and the new hold's drop takes it. Red before: the
    /// drop removed whatever the id held.
    #[test]
    fn an_old_holds_late_drop_leaves_the_new_sessions_binding() {
        let id = ObjectId::new();
        let binding = |rows: Vec<&'static CellSpec>| Binding {
            path: crate::encode::cell_table::SessionPath::Dc(crate::encode::cell_table::DC_HEVC),
            codec: roomler_ai_remote_control::models::VideoCodec::Hevc,
            chroma: None,
            rows,
        };
        let old = hold(id, binding(vec![row("hevc_nvenc:yuv420")]));
        let new = hold(id, binding(vec![row("hevc_qsv:yuv420")]));
        assert_eq!(
            rows(id, Family::Ffmpeg).map(|r| wires(&r)),
            Some(vec!["hevc_qsv:yuv420"]),
            "the re-offer's binding"
        );
        drop(old);
        assert_eq!(
            rows(id, Family::Ffmpeg).map(|r| wires(&r)),
            Some(vec!["hevc_qsv:yuv420"]),
            "the old hold's late drop leaves it"
        );
        drop(new);
        assert_eq!(rows(id, Family::Ffmpeg), None, "gone with its own hold");
    }

    /// The FFmpeg walk's order is the cascades', by rows: 4:4:4 keeps the
    /// binding's own order (its 4:2:0 fallback after); 4:2:0 its 4:2:0 rows,
    /// the backend that opened last first.
    #[test]
    fn an_ffmpeg_open_walks_the_cascades_order_by_rows() {
        let hevc = [
            row("hevc_nvenc:yuv444"),
            row("hevc_nvenc:yuv420"),
            row("hevc_qsv:yuv420"),
            row("hevc_amf:yuv420"),
        ];
        assert_eq!(
            wires(&ffmpeg_order(&hevc, true, Some("hevc_amf"))),
            wires(&hevc)
        );
        assert_eq!(
            wires(&ffmpeg_order(&hevc, false, None)),
            ["hevc_nvenc:yuv420", "hevc_qsv:yuv420", "hevc_amf:yuv420"]
        );
        assert_eq!(
            wires(&ffmpeg_order(&hevc, false, Some("hevc_amf"))),
            ["hevc_amf:yuv420", "hevc_nvenc:yuv420", "hevc_qsv:yuv420"]
        );
        assert_eq!(
            wires(&ffmpeg_order(&hevc, false, Some("h264_amf"))),
            ["hevc_nvenc:yuv420", "hevc_qsv:yuv420", "hevc_amf:yuv420"],
            "a preferred name no row holds changes nothing"
        );
    }

    /// One open of the rows: the denylist before any open, a row the answer
    /// no longer proves never opened, and the first that opens wins. Each row
    /// before it is on the open's trail by its cell, once, with its attempt's
    /// words; `open`'s own notes are set aside.
    #[test]
    fn a_dc_open_notes_each_row_it_tried_once_by_its_cell() {
        let rows = [row("hevc_qsv:yuv420"), row("hevc_nvenc:yuv420")];
        let trail = crate::media_plan::OpenTrail::default();
        let walked = {
            let _recording = trail.recording();
            open_rows(&rows, |r| {
                // What FFmpeg's dispatch says of its own failure: set aside.
                crate::media_plan::note_candidate_failed(r.ffmpeg_name.unwrap_or("?"), &"its own");
                Err::<(), _>(Attempt::Refused {
                    error: "no device".into(),
                })
            })
        };
        let failed = trail.take();
        // Unproven where the test's answer does not prove a row, refused where
        // it does: either way noted once, by its cell, never by its encoder.
        assert_eq!(
            failed.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["hevc_qsv:yuv420", "hevc_nvenc:yuv420"],
            "{failed:?}"
        );
        for (name, why) in &failed {
            assert!(
                crate::encode::cell_table::note_kind(name, why).is_some(),
                "{name}: {why}"
            );
        }
        let err = walked.err().expect("no row opened");
        assert!(err.contains("hevc_nvenc:yuv420"), "{err}");

        let none = open_rows(&[], |_| Ok::<(), Attempt>(()));
        assert_eq!(
            none.err().as_deref(),
            Some("the session's binding holds no row for this open")
        );
    }
}
