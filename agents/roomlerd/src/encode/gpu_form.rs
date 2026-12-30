// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-132 — whether a session's encoder may still open in its GPU form.
//!
//! An encoder on GPU frames (FR-118) that keeps failing is rebuilt by
//! [`EncodeErrorLadder`](super::EncodeErrorLadder), and every open of a session
//! read the same gates, so each rebuild opened in the same GPU form and failed
//! again: nine errors, the pump's exit, the viewer's next session, and the same
//! once more. With the switch set by hand that was the owner's experiment. On
//! the default list it is a device with no picture and nobody at it who knows
//! of `zero_copy_deny`.
//!
//! So the session keeps one record, shared by the ladder and by every encoder it
//! opens. The encoder writes whether it runs in its GPU form; the ladder's first
//! rebuild of an encoder that did makes the form give way, and from then on
//! every open of the session takes CPU frames, today's path, with the reason
//! [`GAVE_WAY`]. The next session tries the GPU form again.
//!
//! ⚠️ The record is shared rather than asked of the encoder: a hang (#5115)
//! leaves the encoder on a thread that answers nothing, and that is the one
//! failure where the next open must not repeat it.
//!
//! ⚠️ It reaches an open through a thread-local scope ([`opening`]), as the
//! capture's device does (`ffmpeg::gpu_hint`), with the same rule: set on the
//! thread that opens, around a synchronous open.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The heartbeat's `input_reason` of an encoder that takes CPU frames because
/// this session's GPU form kept failing.
// Read only where a GPU input exists (`gpu_input::plan`, `vt_input::plan`).
#[cfg_attr(
    not(any(
        all(
            target_os = "windows",
            any(feature = "mf-encoder", feature = "wgc-capture")
        ),
        all(target_os = "macos", feature = "scrap-capture")
    )),
    allow(dead_code)
)]
pub(crate) const GAVE_WAY: &str = "encode_failed";

#[derive(Debug, Default)]
struct Record {
    /// The session's encoder runs in its GPU form, or is trying to.
    in_use: AtomicBool,
    /// The form gave way: never cleared, the session keeps CPU frames.
    gave_way: AtomicBool,
}

/// One session's record. A clone is the same record.
#[derive(Debug, Clone, Default)]
pub(crate) struct GpuForm(Arc<Record>);

impl GpuForm {
    /// The session's encoder is about to take GPU frames, or its form is now
    /// `gpu`. Said before a reopen that may hang as well as after it.
    pub(crate) fn runs(&self, gpu: bool) {
        self.0.in_use.store(gpu, Ordering::Release);
    }

    /// The ladder rebuilds the encoder after errors: a form in use gives way,
    /// for the rest of the session. At the first rebuild, not after a second
    /// try: the CPU form costs a session some milliseconds a frame, and a hang
    /// tried twice costs it another [`ANSWER_WITHIN`](super::thread::ANSWER_WITHIN).
    pub(crate) fn rebuilt_after_errors(&self) {
        if self.0.in_use.load(Ordering::Acquire) {
            self.0.gave_way.store(true, Ordering::Release);
        }
    }

    /// Whether this session's opens take CPU frames from now on.
    pub(crate) fn gave_way(&self) -> bool {
        self.0.gave_way.load(Ordering::Acquire)
    }
}

thread_local! {
    static OPENING: RefCell<Option<GpuForm>> = const { RefCell::new(None) };
}

/// Run `open` as an open of the session `form` is the record of. The previous
/// value comes back afterwards, also when `open` panics.
pub(crate) fn opening<T>(form: Option<GpuForm>, open: impl FnOnce() -> T) -> T {
    struct Restore(Option<GpuForm>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            OPENING.with(|f| *f.borrow_mut() = previous);
        }
    }
    let _restore = Restore(OPENING.with(|f| f.replace(form)));
    open()
}

/// The record of the session whose open runs on this thread: `None` in a probe
/// and a recording, which no ladder rebuilds.
pub(crate) fn current() -> Option<GpuForm> {
    OPENING.with(|f| f.borrow().clone())
}

/// Whether the open running on this thread must take CPU frames.
// Read only where a GPU input exists (`gpu_input::plan`, `vt_input::plan`).
#[cfg_attr(
    not(any(
        all(
            target_os = "windows",
            any(feature = "mf-encoder", feature = "wgc-capture")
        ),
        all(target_os = "macos", feature = "scrap-capture")
    )),
    allow(dead_code)
)]
pub(crate) fn must_give_way() -> bool {
    OPENING.with(|f| f.borrow().as_ref().is_some_and(GpuForm::gave_way))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failing_gpu_form_gives_way_and_a_failing_cpu_form_does_not() {
        let form = GpuForm::default();
        form.rebuilt_after_errors();
        assert!(!form.gave_way(), "no encoder ran in its GPU form");
        form.runs(true);
        form.runs(false);
        form.rebuilt_after_errors();
        assert!(!form.gave_way(), "the encoder that failed took CPU frames");
        form.runs(true);
        form.rebuilt_after_errors();
        assert!(form.gave_way());
        form.runs(false);
        assert!(form.gave_way(), "for the session, whatever opens next");
        assert!(
            !GpuForm::default().gave_way(),
            "another session tries again"
        );
    }

    #[test]
    fn the_scope_names_the_session_and_restores_what_was_there() {
        assert!(current().is_none() && !must_give_way());
        let form = GpuForm::default();
        form.runs(true);
        form.rebuilt_after_errors();
        opening(Some(form.clone()), || {
            assert!(must_give_way());
            opening(None, || assert!(!must_give_way(), "a probe inside it"));
            assert!(must_give_way());
        });
        assert!(current().is_none());
        let r = std::panic::catch_unwind(|| opening(Some(form), || panic!("the open failed")));
        assert!(r.is_err());
        assert!(current().is_none(), "a panic restores too");
    }
}
