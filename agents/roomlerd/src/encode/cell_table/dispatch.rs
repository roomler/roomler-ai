// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D33 row 4 (R10b) — the DataChannel dispatcher with `cell_table` on:
//! one arm, by the family of the binding's first row.
//!
//! The OFF dispatcher is `peer::media_pump`'s four arms, one per transport,
//! each with its `cfg`s, and an open of `vp9_qsv` in the daemon to choose
//! between FFmpeg's pump and libvpx's for `data-channel-vp9-444`. With
//! `cell_table` on, the session's binding already holds the rows its path
//! opens here, in order, so the pump is the family of its first row.
//!
//! A binding that mixes families (today only VP9's: FFmpeg's `vp9_qsv` or
//! `vp9_vaapi`, then libvpx) pre-opens its first row, under the row walk's own
//! rules, and runs the next family when that open fails: the OFF arm's choice,
//! by rows (the hub's q10b1 ruling (a), FR-167 D33's amendment). The pre-open
//! is an [`Attempt`] on `rc:media-plan`, so the field can count how often it
//! falls through. One open that walks a binding's rows across families is the
//! target, and its home is R11 (`docs/plans/rc-media-debt.tsv`, `r10b:PREOPEN-1`).

use super::{Attempt, Binding, CellSpec, Family, Tried};

/// The DataChannel pump a session's binding runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DcArm {
    /// `media_pump_ffmpeg_dc`, through `run_ffmpeg_dc_session`.
    Ffmpeg,
    /// `media_pump_vp9_444_dc`, through `run_vp9_444_dc_session`.
    Libvpx,
}

impl DcArm {
    /// The arm a row's family runs on, `None` for a family with no
    /// DataChannel pump (OpenH264 and Media Foundation serve the RTP track).
    pub fn of(family: Family) -> Option<Self> {
        match family {
            Family::Ffmpeg => Some(Self::Ffmpeg),
            Family::Libvpx => Some(Self::Libvpx),
            Family::Openh264 | Family::MediaFoundation => None,
        }
    }

    pub fn family(self) -> Family {
        match self {
            Self::Ffmpeg => Family::Ffmpeg,
            Self::Libvpx => Family::Libvpx,
        }
    }
}

/// What the dispatcher decided for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dispatched {
    pub arm: DcArm,
    /// The pre-open of a binding that mixes families: its first row, and how
    /// it ended. `None` for a binding of one family, which opens nothing here.
    pub pre_open: Option<Tried>,
}

/// The binding mixes families: its rows are not all its first row's.
pub fn mixes_families(binding: &Binding) -> bool {
    binding
        .rows
        .first()
        .is_some_and(|first| binding.rows.iter().any(|r| r.family != first.family))
}

/// FR-167 D33 row 4: the arm a DataChannel binding runs. `pre_open` opens one
/// row and says how it ended; it is called only for a binding that mixes
/// families, and only with its first row. `None` when the binding's first row
/// has no DataChannel pump, which a binding read from this build's proofs
/// never holds: the session then ends by name.
pub fn dispatch(
    binding: &Binding,
    pre_open: impl FnOnce(&'static CellSpec) -> Attempt,
) -> Option<Dispatched> {
    let first = *binding.rows.first()?;
    let arm = DcArm::of(first.family)?;
    if !mixes_families(binding) {
        return Some(Dispatched {
            arm,
            pre_open: None,
        });
    }
    let attempt = pre_open(first);
    let arm = if matches!(attempt, Attempt::Opened { .. }) {
        arm
    } else {
        // The next family's run: what OFF's libvpx arm was after a failed
        // `vp9_qsv` open.
        binding
            .rows
            .iter()
            .find(|r| r.family != first.family)
            .and_then(|r| DcArm::of(r.family))?
    };
    Some(Dispatched {
        arm,
        pre_open: Some(Tried {
            cell: first.id.wire(),
            attempt,
        }),
    })
}

/// The rows of `binding` that `arm`'s pump walks, in the binding's order.
pub fn rows_of(binding: &Binding, arm: DcArm) -> Vec<&'static CellSpec> {
    binding
        .rows
        .iter()
        .copied()
        .filter(|r| r.family == arm.family())
        .collect()
}
