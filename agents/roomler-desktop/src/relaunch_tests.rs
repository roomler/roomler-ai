// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! #5339 — what the app tells macOS about the next log-in, on every system:
//! the decision, which starts are for a question, and the roads to the main
//! window, run on tauri's stand-in for the window library with a test in
//! macOS's place. AppKit's own calls, and what macOS then holds, are
//! `tests/relaunch_on_a_mac.rs`, on a Mac.

use std::sync::{Arc, Mutex};

use tauri::test::{MockRuntime, mock_builder, mock_context, noop_assets};

use crate::first_run::{self, LaunchArgs, SecondLaunch, StartupAction};
use crate::relaunch::{Event, Stand, Word, next, start};

/// The app with its main window, started for a question or not, and every word
/// macOS would have heard.
pub struct Started {
    pub app: tauri::App<MockRuntime>,
    heard: Arc<Mutex<Vec<Word>>>,
}

impl Started {
    pub fn new(for_a_prompt: bool) -> Self {
        let app = mock_builder()
            .build(mock_context(noop_assets()))
            .expect("a stand-in app");
        tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .expect("a stand-in main window");
        let heard = Arc::new(Mutex::new(Vec::new()));
        let ear = heard.clone();
        start(
            app.handle(),
            for_a_prompt,
            Box::new(move |word| ear.lock().unwrap().push(word)),
        );
        Self { app, heard }
    }

    pub fn heard(&self) -> Vec<Word> {
        self.heard.lock().unwrap().clone()
    }

    /// A launch forwarded to the running app, or a reopen, as `main.rs` takes
    /// both: with the tour done and none held back.
    fn launched_again(&self, args: &[&str]) {
        let decision = first_run::decide_second_instance(&launch(args), true, false);
        crate::show_main_window(self.app.handle(), decision);
    }
}

fn launch(args: &[&str]) -> LaunchArgs {
    let argv: Vec<&str> = ["roomler-desktop"].iter().chain(args).copied().collect();
    first_run::parse_launch_args(&argv)
}

/// The decision, cell by cell.
#[test]
fn what_the_app_says_and_when() {
    use Event::{OpenedByThePerson, StartedForAPrompt};
    use Stand::{NotAgain, ThePersons, Untold};
    let table = [
        // An app opened for a question is not opened again.
        (Untold, StartedForAPrompt, NotAgain, Some(Word::NotAgain)),
        // The person opens its window: that is taken back.
        (
            NotAgain,
            OpenedByThePerson,
            ThePersons,
            Some(Word::AsBefore),
        ),
        // An app the person opened themselves never said a word, so there is
        // none to take back: one `enable` too many ends the app.
        (Untold, OpenedByThePerson, ThePersons, None),
        // Nothing is said twice.
        (NotAgain, StartedForAPrompt, NotAgain, None),
        (ThePersons, OpenedByThePerson, ThePersons, None),
        // Once it is the person's, it stays theirs.
        (ThePersons, StartedForAPrompt, ThePersons, None),
    ];
    for (stand, event, then, word) in table {
        assert_eq!(next(stand, event), (then, word), "{stand:?}, {event:?}");
    }
}

/// AppKit counts the two calls, and raises at one `enable` too many. In
/// whatever order things happen, each word is said once at most, and the
/// second only after the first.
#[test]
fn each_word_is_said_once_at_most_and_in_its_order() {
    const LONG: u32 = 6;
    for order in 0..(1u32 << LONG) {
        let mut stand = Stand::default();
        let mut said = Vec::new();
        for i in 0..LONG {
            let event = if order & (1 << i) == 0 {
                Event::StartedForAPrompt
            } else {
                Event::OpenedByThePerson
            };
            let (now, word) = next(stand, event);
            stand = now;
            said.extend(word);
        }
        assert!(
            [Word::NotAgain, Word::AsBefore].starts_with(&said),
            "order {order:#b}: {said:?}"
        );
    }
}

/// Which starts are for a question: the daemon's, and on a Mac the bare one
/// `main` found a question behind. Every other start is not, whatever the tour
/// and the login-start switch say.
#[test]
fn which_starts_are_for_a_question() {
    let bare_with_a_question = LaunchArgs {
        for_prompt: true,
        ..LaunchArgs::default()
    };
    let cells = [
        (launch(&["--for-prompt"]), true),
        (bare_with_a_question, true),
        // Asked for a view, the app shows its window: no start for a question
        // alone.
        (launch(&["--for-prompt", "--view=devices"]), false),
        (launch(&[]), false),
        (launch(&["--autostart"]), false),
        (launch(&["--first-run"]), false),
        (launch(&["--view=devices"]), false),
    ];
    for (args, wanted) in cells {
        for (tour_done, opted_out) in [(false, false), (false, true), (true, false), (true, true)] {
            let action = first_run::decide_startup(&args, tour_done, opted_out);
            assert_eq!(
                first_run::for_a_prompt(&args, &action),
                wanted,
                "{args:?} tour_done={tour_done} opted_out={opted_out}: {action:?}"
            );
        }
    }
}

/// The start itself: an app opened for a question says so once, and any other
/// start says nothing.
#[test]
fn a_start_for_a_question_is_said_and_no_other_is() {
    assert_eq!(Started::new(true).heard(), [Word::NotAgain]);
    assert_eq!(Started::new(false).heard(), []);
}

/// What reaches an app that runs already. The daemon's next start for a
/// question and a login start show no window and change nothing. The person's
/// own takes the word back, once, however often they open the app.
#[test]
fn a_launch_forwarded_to_an_app_opened_for_a_question() {
    let it = Started::new(true);
    it.launched_again(&["--for-prompt"]);
    it.launched_again(&["--autostart"]);
    assert_eq!(
        it.heard(),
        [Word::NotAgain],
        "nobody opened the window, and the app is the person's"
    );
    it.launched_again(&[]);
    assert_eq!(it.heard(), [Word::NotAgain, Word::AsBefore]);
    it.launched_again(&[]);
    it.launched_again(&["--for-prompt"]);
    it.launched_again(&["--view=devices"]);
    assert_eq!(
        it.heard(),
        [Word::NotAgain, Word::AsBefore],
        "a word was said twice"
    );
}

/// An app the person opened themselves says nothing for as long as it runs, a
/// question among what it meets.
#[test]
fn an_app_the_person_opened_says_nothing() {
    let it = Started::new(false);
    for args in [
        &["--for-prompt"][..],
        &[],
        &["--for-prompt"],
        &["--view=devices"],
    ] {
        it.launched_again(args);
    }
    assert_eq!(it.heard(), []);
}

/// The view a launch opens on makes no difference: the held tour, shown by the
/// person's opening, is a window they opened.
#[test]
fn the_tour_the_person_opens_is_a_window_they_opened() {
    let it = Started::new(true);
    // Not through `decide_second_instance` with a held tour: that hold is the
    // whole process's, and `first_run::tests` hold it.
    crate::show_main_window(
        it.app.handle(),
        SecondLaunch::ShowView("onboarding".to_string()),
    );
    assert_eq!(it.heard(), [Word::NotAgain, Word::AsBefore]);
}

/// The question's own window comes up, comes to the front for a second
/// question and goes: none of that is the person opening the app. The stand-in
/// has no window handle off Linux, which `panels::show` asks for there.
#[cfg(target_os = "linux")]
#[test]
fn the_questions_own_window_changes_nothing() {
    let it = Started::new(true);
    let app = it.app.handle();
    crate::panels::show_consent(app);
    crate::panels::show_consent(app);
    crate::panels::hide(app, crate::panels::CONSENT);
    assert_eq!(it.heard(), [Word::NotAgain]);
}

/// The main window in the question's place, where the prompt cannot be made
/// (#2815), is the app's own doing too. Nothing in `panels.rs` says a word:
/// every window it shows is a question's or a session's.
#[test]
fn no_panel_says_a_word() {
    let panels = include_str!("panels.rs");
    assert!(panels.contains("falling back to the main window's modal"));
    assert!(
        !panels.contains("relaunch"),
        "a panel tells macOS something"
    );
}

/// An app told nothing at its start has nothing managed. The roads to its
/// window still open it: every other system, and a call before the start's.
#[test]
fn without_a_start_a_window_opens_and_nothing_is_said() {
    let app = mock_builder()
        .build(mock_context(noop_assets()))
        .expect("a stand-in app");
    crate::relaunch::opened_by_the_person(app.handle());
    assert_eq!(
        StartupAction::Tray,
        first_run::decide_startup(&launch(&["--for-prompt"]), false, false)
    );
}
