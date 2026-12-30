// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-135 R12 (FR-167 #4995) — the session's `high_refresh` media path, named
//! to the encoder its open builds.
//!
//! The pump reads the switch once per session, into its plan knobs
//! (`PlanKnobs::for_session`), and opens every encoder of the session in its
//! scope ([`opening`], through `encode::ffmpeg::opening`, which sets
//! `gpu_hint`'s beside it). The one constructor a session's cascade builds
//! through reads it ([`current`]), and the encoder keeps it: the ladder
//! its rate moves snap to (`aimd::Ladder`), and VideoToolbox's low-delay rate
//! control at the open (`throughput_options`). A replacement built in the
//! background carries it in its spec, and a reopen on another device reads it
//! from the encoder, so it never changes underneath a session.
//!
//! Off is today's encoder: every probe, every recording, and every session
//! until R12's flip. A scope rather than a parameter for `gpu_hint`'s reason:
//! the word would otherwise pass through every codec's cascade of
//! constructors between the pump's one call and the place that opens the
//! codec.
//!
//! ⚠️ The scope is a thread-local, so it holds only while the open runs on the
//! thread that set it: the pump sets it inside its `spawn_blocking` closure,
//! around a synchronous open with no `.await` in it, as it does `gpu_hint`'s.

use std::cell::Cell;

thread_local! {
    static OPENING: Cell<bool> = const { Cell::new(false) };
}

/// Run `open` as an open of a session whose `high_refresh` path is `on`. The
/// previous value comes back afterwards, also when `open` panics.
pub(crate) fn opening<T>(on: bool, open: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            OPENING.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(OPENING.with(|c| c.replace(on)));
    open()
}

/// Whether the open running on this thread is for a session on `high_refresh`'s
/// new code: `false` outside a session's scope.
pub(crate) fn current() -> bool {
    OPENING.with(Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scope_names_the_path_and_restores_what_was_there() {
        assert!(!current(), "off outside a session's open");
        assert!(opening(true, current));
        assert!(!current());
        assert!(!opening(false, current));
        assert!(
            opening(true, || !opening(false, current) && current()),
            "an inner scope gives the outer one back"
        );
        assert!(!current());
    }

    #[test]
    fn an_open_that_panics_still_restores() {
        let r = std::panic::catch_unwind(|| opening(true, || panic!("the open failed")));
        assert!(r.is_err());
        assert!(!current());
    }
}
