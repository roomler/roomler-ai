// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 R8 part 1 (#5008's review, M6) — a monitor's reading made by hand,
//! for the encode stage's shell tests (`peer::encode_stage`): the shell's lock
//! edge is one of its three key-frame sources, and [`Observed`] keeps a field
//! of its own that nothing outside this module can set.

use super::*;

/// A User worker's reading: the input desktop locked or not, the console's
/// lock unread.
pub(crate) fn observed(desktop_locked: bool) -> Observed {
    Observed {
        desktop: if desktop_locked {
            LockState::Locked
        } else {
            LockState::Unlocked
        },
        console: ConsoleLock::UNREAD,
        system: false,
        desktop_failed: false,
    }
}
