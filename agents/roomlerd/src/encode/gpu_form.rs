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
//!
//! A form that hangs is more than a session's matter. The thread it hangs on is
//! left behind (#5115), and until its call returns it keeps a core busy and the
//! frame pool in memory, so a next session that tried the form again would leave
//! a second one. So the process counts the threads left behind in a GPU form
//! that have not ended ([`StuckThread`]), and while a cell has one, every open
//! of that cell takes CPU frames, with the reason [`HUNG`]. When the call does
//! return, the thread ends and the cell's GPU form is there again: a thread
//! given up by mistake (a laptop that slept in the middle of a call) costs
//! nothing later.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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

/// The heartbeat's `input_reason` of an encoder that takes CPU frames because
/// a thread of this process still hangs in this cell's GPU form.
// Read only where a GPU input exists, as [`GAVE_WAY`].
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
pub(crate) const HUNG: &str = "encode_hung";

/// What the encoder has given since its open: nothing asked of it yet.
const UNTRIED: u8 = 0;
/// It took a frame, and no packet has come out.
const SILENT: u8 = 1;
/// A packet came out.
const DELIVERED: u8 = 2;

#[derive(Debug, Default)]
struct Record {
    /// The session's encoder runs in its GPU form, or is trying to.
    in_use: AtomicBool,
    /// [`UNTRIED`], [`SILENT`] or [`DELIVERED`], from the encoder's open on.
    output: AtomicU8,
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
        self.0.output.store(UNTRIED, Ordering::Release);
        self.0.in_use.store(gpu, Ordering::Release);
    }

    /// The encoder took a frame, and `packets` came out or none did.
    pub(crate) fn encoded(&self, packets: bool) {
        let output = if packets { DELIVERED } else { SILENT };
        self.0.output.fetch_max(output, Ordering::AcqRel);
    }

    /// The session's encoder runs in its GPU form, or is trying to.
    pub(crate) fn in_use(&self) -> bool {
        self.0.in_use.load(Ordering::Acquire)
    }

    /// The ladder rebuilds the encoder after errors: a form in use gives way,
    /// for the rest of the session. At the first rebuild, not after a second
    /// try: the CPU form costs a session some milliseconds a frame, and a hang
    /// tried twice costs it another [`ANSWER_WITHIN`](super::thread::ANSWER_WITHIN).
    pub(crate) fn rebuilt_after_errors(&self) {
        if self.in_use() {
            self.0.gave_way.store(true, Ordering::Release);
        }
    }

    /// The encoder is rebuilt because a forced key frame never came
    /// (`kf_policy::KEYFRAME_FORCE_REBUILD_AFTER`), which no error told the
    /// ladder of. An encoder that took frames in its GPU form and gave no packet
    /// at all would be rebuilt into the same silence: its form gives way. One
    /// that did give packets only ignored the force, and keeps its form.
    pub(crate) fn rebuilt_for_a_key_frame(&self) {
        if self.in_use() && self.0.output.load(Ordering::Acquire) == SILENT {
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

/// Why an open of `encoder` on this thread must take CPU frames, if it must:
/// its session's form gave way, or a thread of this process still hangs in the
/// cell's GPU form. The second binds an open outside any session too; the probe
/// opens in child processes, which have a count of their own.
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
pub(crate) fn refusal(encoder: &str) -> Option<&'static str> {
    if must_give_way() {
        Some(GAVE_WAY)
    } else if stuck().contains_key(encoder) {
        Some(HUNG)
    } else {
        None
    }
}

/// How many threads of this process hang in each cell's GPU form now.
static STUCK: Mutex<BTreeMap<&'static str, usize>> = Mutex::new(BTreeMap::new());

fn stuck() -> MutexGuard<'static, BTreeMap<&'static str, usize>> {
    STUCK.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Default)]
enum ThreadIs {
    #[default]
    Running,
    /// Left behind in this encoder's GPU form, and counted in [`STUCK`].
    LeftBehind(&'static str),
    Ended,
}

/// One encoder thread, shared by the handle that may leave it behind and the
/// thread itself, which says when it ends (`encode::thread`). Either can be
/// first: a thread that ended is not counted, and each count is taken back once.
#[derive(Debug, Clone, Default)]
pub(crate) struct StuckThread(Arc<Mutex<ThreadIs>>);

impl StuckThread {
    fn state(&self) -> MutexGuard<'_, ThreadIs> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The handle let go of the thread while `encoder` hung in its GPU form.
    pub(crate) fn left_behind(&self, encoder: &'static str) {
        let mut state = self.state();
        if matches!(*state, ThreadIs::Running) {
            *state = ThreadIs::LeftBehind(encoder);
            *stuck().entry(encoder).or_default() += 1;
            tracing::warn!(
                encoder,
                "FR-132: this encoder hangs on GPU frames; until its thread ends, it opens on CPU frames"
            );
        }
    }

    /// The thread ends, its encoder dropped.
    pub(crate) fn ended(&self) {
        let was = std::mem::replace(&mut *self.state(), ThreadIs::Ended);
        if let ThreadIs::LeftBehind(encoder) = was {
            let mut stuck = stuck();
            if let Some(n) = stuck.get_mut(encoder) {
                *n -= 1;
                if *n == 0 {
                    stuck.remove(encoder);
                    drop(stuck);
                    tracing::info!(
                        encoder,
                        "FR-132: the call that hung on GPU frames came back; the encoder may take them again"
                    );
                }
            }
        }
    }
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

    /// A thread that hangs in a cell's GPU form keeps that cell, and no other,
    /// on CPU frames in every session, until the last such thread has ended.
    #[test]
    fn a_stuck_thread_keeps_its_cell_on_cpu_frames_until_it_ends() {
        let (a, b, early) = (
            StuckThread::default(),
            StuckThread::default(),
            StuckThread::default(),
        );
        assert_eq!(refusal("stuck_qsv"), None);
        a.left_behind("stuck_qsv");
        a.left_behind("stuck_qsv");
        b.clone().left_behind("stuck_qsv");
        assert_eq!(refusal("stuck_qsv"), Some("encode_hung"));
        assert_eq!(refusal("other_qsv"), None, "another cell's form is its own");
        opening(Some(GpuForm::default()), || {
            assert_eq!(refusal("stuck_qsv"), Some("encode_hung"), "a new session");
        });
        a.ended();
        a.ended();
        assert_eq!(refusal("stuck_qsv"), Some("encode_hung"), "one still hangs");
        b.ended();
        assert_eq!(refusal("stuck_qsv"), None, "its call came back");
        early.ended();
        early.left_behind("stuck_qsv");
        assert_eq!(refusal("stuck_qsv"), None, "it had ended already");
    }

    /// The rebuild for a key frame that never came: a GPU form that took frames
    /// and gave nothing gives way; one that gave packets, that was handed no
    /// frame yet, or that was not in use does not.
    #[test]
    fn a_silent_gpu_form_gives_way_when_a_key_frame_never_comes() {
        let rebuilt = |gpu: bool, frames: &[bool]| {
            let form = GpuForm::default();
            form.runs(gpu);
            frames.iter().for_each(|packets| form.encoded(*packets));
            form.rebuilt_for_a_key_frame();
            form.gave_way()
        };
        assert!(rebuilt(true, &[false, false]));
        assert!(!rebuilt(true, &[]), "nothing was asked of it");
        assert!(!rebuilt(true, &[false, true]), "it ignores the force");
        assert!(!rebuilt(true, &[true, false]), "it held one frame back");
        assert!(!rebuilt(false, &[false, false]), "it took CPU frames");
        let form = GpuForm::default();
        form.runs(true);
        form.encoded(true);
        form.runs(true);
        form.encoded(false);
        form.rebuilt_for_a_key_frame();
        assert!(form.gave_way(), "the packets were the encoder's before it");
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
