// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! #5339 — on a Mac, whether macOS opens this app again at the person's next
//! log-in.
//!
//! macOS opens the apps that ran at a log-out again at the next log-in, where
//! "Reopen windows when logging back in" was ticked, and it ticks that box
//! itself. It starts them with no argument. So an app the daemon had opened
//! for a consent question came back as if the person had opened it, with its
//! main window and the Welcome tour, and nobody had.
//!
//! An app that was started for a question or a banner
//! ([`crate::first_run::for_a_prompt`]) therefore tells macOS not to open it
//! again (`disableRelaunchOnLogin`), and takes that back
//! (`enableRelaunchOnLogin`) once the person opens its main window themselves:
//! from the menu-bar icon or its menu, by opening the app again, from the
//! Dock. From then on it is an app like any other, and macOS decides by its
//! box. The windows of the question and of the banner are the app's own doing
//! and change nothing here, and neither does the tour held back behind them.
//!
//! ⚠️ AppKit COUNTS the two calls, for the life of the process, and it opens
//! the app again only where the count is 0 at the log-out. One `enable` too
//! many raises an exception, which ends the app. So each is made once at
//! most, on the main thread, and only by [`next`].

use tauri::{AppHandle, Runtime};

#[cfg(any(target_os = "macos", test))]
pub use told::*;

/// The app starts, `for_a_prompt` or not. Called once, in `setup`.
#[cfg(target_os = "macos")]
pub fn at_start<R: Runtime>(app: &AppHandle<R>, for_a_prompt: bool) {
    start(app, for_a_prompt, Box::new(tell_macos));
}

/// The person opened the main window themselves. Every road by which they do
/// calls this: `tray::show_window`, `tray::check_updates` and
/// `show_main_window`. On any thread.
#[cfg(any(target_os = "macos", test))]
pub fn opened_by_the_person<R: Runtime>(app: &AppHandle<R>) {
    note(app, Event::OpenedByThePerson);
}

/// No other system is told anything.
#[cfg(not(target_os = "macos"))]
pub fn at_start<R: Runtime>(_app: &AppHandle<R>, _for_a_prompt: bool) {}

/// No other system is told anything.
#[cfg(not(any(target_os = "macos", test)))]
pub fn opened_by_the_person<R: Runtime>(_app: &AppHandle<R>) {}

/// AppKit's two calls, on its main thread. [`note`] runs this there.
#[cfg(target_os = "macos")]
fn tell_macos(word: Word) {
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        tracing::warn!(?word, "macOS was not told: not on the main thread (#5339)");
        return;
    };
    let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
    match word {
        Word::NotAgain => app.disableRelaunchOnLogin(),
        Word::AsBefore => app.enableRelaunchOnLogin(),
    }
}

/// What the app has told macOS, and when it says something new. Built on a Mac,
/// and in the tests of every system.
#[cfg(any(target_os = "macos", test))]
mod told {
    use std::sync::Mutex;

    use tauri::{AppHandle, Manager, Runtime};

    /// What the app tells macOS.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Word {
        /// Do not open this app again at the next log-in.
        NotAgain,
        /// The last word is taken back: decide as for any other app.
        AsBefore,
    }

    /// What happens to the app that can change that.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Event {
        /// It started for a question or a banner.
        StartedForAPrompt,
        /// The person opened its main window themselves.
        OpenedByThePerson,
    }

    /// Where the app stands with macOS.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum Stand {
        /// It has said nothing: macOS decides.
        #[default]
        Untold,
        /// It has said [`Word::NotAgain`].
        NotAgain,
        /// The person has opened its window. macOS decides, and nothing
        /// changes that while the app runs.
        ThePersons,
    }

    /// The whole decision. Each word is said once at most, and
    /// [`Word::AsBefore`] only after [`Word::NotAgain`].
    pub fn next(stand: Stand, event: Event) -> (Stand, Option<Word>) {
        match (stand, event) {
            (Stand::Untold, Event::StartedForAPrompt) => (Stand::NotAgain, Some(Word::NotAgain)),
            (Stand::NotAgain, Event::OpenedByThePerson) => {
                (Stand::ThePersons, Some(Word::AsBefore))
            }
            (Stand::Untold, Event::OpenedByThePerson) => (Stand::ThePersons, None),
            (Stand::NotAgain, Event::StartedForAPrompt) | (Stand::ThePersons, _) => (stand, None),
        }
    }

    /// Who hears the words: macOS, or a test.
    pub type Tell = Box<dyn Fn(Word) + Send + Sync>;

    /// The running app's stand, kept by the app itself (`AppHandle::manage`).
    pub struct Relaunch {
        stand: Mutex<Stand>,
        tell: Tell,
    }

    /// [`super::at_start`], and who hears the words.
    pub fn start<R: Runtime>(app: &AppHandle<R>, for_a_prompt: bool, tell: Tell) {
        app.manage(Relaunch {
            stand: Mutex::default(),
            tell,
        });
        if for_a_prompt {
            note(app, Event::StartedForAPrompt);
        }
    }

    /// `event`, taken on the main thread. A second launch reaches the app on
    /// another thread, and one that comes while `setup` still runs waits there
    /// behind the start's own word.
    pub fn note<R: Runtime>(app: &AppHandle<R>, event: Event) {
        let handle = app.clone();
        let queued = app.run_on_main_thread(move || {
            let Some(relaunch) = handle.try_state::<Relaunch>() else {
                return;
            };
            let mut stand = relaunch.stand.lock().unwrap_or_else(|p| p.into_inner());
            let (now, word) = next(*stand, event);
            *stand = now;
            let Some(word) = word else { return };
            (relaunch.tell)(word);
            tracing::info!(
                ?event,
                "macOS is told {} (#5339)",
                match word {
                    Word::NotAgain => "not to open this app again at the next log-in",
                    Word::AsBefore =>
                        "to decide again whether it opens this app at the next log-in",
                }
            );
        });
        if let Err(e) = queued {
            tracing::warn!(?event, %e, "the main thread did not take a word for macOS (#5339)");
        }
    }
}
