// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2029 — the X11 consent panel as it is today, behind the interface that is
//! to open its connection for a question and close it after it: connected when
//! the daemon starts, holding that connection for its life, and `Ok` as soon
//! as it has taken the question. The cells below say what it must do instead,
//! and most are red against it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::{ConsentSender, NotShown, PromptView};

/// How long a question is to wait for its panel.
pub(super) const UP_WITHIN: Duration = Duration::from_secs(2);

/// Whether a question may connect to this process's X display. Today: to any.
pub(super) fn may_connect(
    _session_type: Option<&str>,
    _wayland_display: Option<&str>,
    display: Option<&str>,
    _xwayland_serves: impl FnOnce(&str) -> bool,
) -> Result<(), String> {
    display
        .map(drop)
        .ok_or("this process has no DISPLAY".into())
}

/// What puts a question on a screen.
pub(super) trait Surface: Send + Sync + 'static {
    /// The open connection. Dropping it closes it.
    type Screen;
    fn open(&self) -> Result<Self::Screen, String>;
    fn show(&self, screen: &Self::Screen, question: &Question) -> Result<(), String>;
}

/// The panel: connected from its start, one question at a time.
pub(super) struct Panel<S> {
    shared: Arc<Mutex<Option<PromptView>>>,
    alive: Arc<AtomicBool>,
    surface: std::marker::PhantomData<fn() -> S>,
}

impl<S> Clone for Panel<S> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            alive: self.alive.clone(),
            surface: std::marker::PhantomData,
        }
    }
}

impl<S: Surface> Panel<S> {
    pub(super) fn new(surface: S, consent_tx: ConsentSender) -> Self {
        let shared: Arc<Mutex<Option<PromptView>>> = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let (weak, up) = (Arc::downgrade(&shared), alive.clone());
        std::thread::spawn(move || {
            if let Ok(screen) = surface.open() {
                while let Some(shared) = weak.upgrade() {
                    let view = shared.lock().unwrap().clone();
                    let shown = view.map(|view| {
                        let consent_tx = consent_tx.clone();
                        let question = Question {
                            view,
                            shared,
                            consent_tx,
                        };
                        surface.show(&screen, &question)
                    });
                    if let Some(Err(_)) = shown {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            up.store(false, Ordering::SeqCst);
        });
        Self {
            shared,
            alive,
            surface: std::marker::PhantomData,
        }
    }

    pub(super) fn start(&self, view: PromptView) -> Asking {
        let alive = || self.alive.load(Ordering::SeqCst);
        Asking::Told(super::panel_takes(alive, &self.shared, view))
    }

    pub(super) fn dismiss(&self, session_hex: &str) {
        let mut shared = self.shared.lock().unwrap();
        if shared
            .as_ref()
            .is_some_and(|v| v.session_hex == session_hex)
        {
            *shared = None;
        }
    }
}

/// What [`Panel::start`] came to.
pub(super) enum Asking {
    Told(Result<(), NotShown>),
}

impl Asking {
    pub(super) async fn answer(self) -> Result<(), NotShown> {
        let Self::Told(answer) = self;
        answer
    }
}

/// One question, as its [`Surface`] sees it.
pub(super) struct Question {
    view: PromptView,
    shared: Arc<Mutex<Option<PromptView>>>,
    consent_tx: ConsentSender,
}

impl Question {
    pub(super) fn view(&self) -> Option<PromptView> {
        let shared = self.shared.lock().unwrap();
        shared
            .clone()
            .filter(|v| v.session_hex == self.view.session_hex)
    }
    pub(super) fn up(&self) -> bool {
        true
    }
    pub(super) fn answered(&self, allow: bool) {
        if let Some(view) = self.shared.lock().unwrap().take() {
            let _ = self.consent_tx.try_send((view.session_hex, allow));
        }
    }
}

/// A test's own X server behind a [`Panel`]: it counts the connections made
/// and open, says what is on its screen, and hangs, refuses, ends or has a
/// button clicked when the test says so.
#[cfg(test)]
pub(crate) mod stand_in {
    use super::*;

    #[derive(Default)]
    struct State {
        connects: usize,
        open: usize,
        drawn: Vec<String>,
        on_screen: Option<String>,
        hangs: bool,
        refuses: bool,
        ended: bool,
        click: Option<bool>,
    }

    #[derive(Clone, Default)]
    pub(crate) struct Screens(Arc<(Mutex<State>, Condvar)>);

    /// An open connection.
    pub(crate) struct Connected(Screens);

    impl Drop for Connected {
        fn drop(&mut self) {
            self.0.set(|s| {
                s.open -= 1;
                s.on_screen = None;
            });
        }
    }

    impl Screens {
        fn state(&self) -> MutexGuard<'_, State> {
            self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
        }
        fn set(&self, change: impl FnOnce(&mut State)) {
            change(&mut self.state());
            self.0.1.notify_all();
        }
        /// Whether a connect is left without an answer. A test that hangs one
        /// lets it go before it ends.
        pub(crate) fn hang(&self, hangs: bool) {
            self.set(|s| s.hangs = hangs);
        }
        pub(crate) fn refuse(&self, refuses: bool) {
            self.set(|s| s.refuses = refuses);
        }
        /// The server ends, and with it every connection to it.
        pub(crate) fn end(&self) {
            self.set(|s| s.ended = true);
        }
        pub(crate) fn click(&self, allow: bool) {
            self.set(|s| s.click = Some(allow));
        }
        /// How many connects there were.
        pub(crate) fn connects(&self) -> usize {
            self.state().connects
        }
        /// How many connections are open.
        pub(crate) fn open(&self) -> usize {
            self.state().open
        }
        /// Every question that was drawn, in order.
        pub(crate) fn drawn(&self) -> Vec<String> {
            self.state().drawn.clone()
        }
        /// The question on the screen now.
        pub(crate) fn on_screen(&self) -> Option<String> {
            self.state().on_screen.clone()
        }
    }

    impl Surface for Screens {
        type Screen = Connected;

        fn open(&self) -> Result<Connected, String> {
            self.set(|s| s.connects += 1);
            let mut s = self.state();
            while s.hangs {
                s = self.0.1.wait(s).unwrap_or_else(PoisonError::into_inner);
            }
            if s.refuses {
                return Err("the test's X server refuses the connection".into());
            }
            s.ended = false;
            s.open += 1;
            drop(s);
            Ok(Connected(self.clone()))
        }

        fn show(&self, _screen: &Connected, question: &Question) -> Result<(), String> {
            let Some(view) = question.view() else {
                return Ok(());
            };
            self.set(|s| {
                s.drawn.push(view.session_hex.clone());
                s.on_screen = Some(view.session_hex);
            });
            let stands = question.up();
            while stands && question.view().is_some() {
                let mut s = self.state();
                if s.ended {
                    return Err("the test's X server ended".into());
                }
                let click = s.click.take();
                drop(s);
                if let Some(allow) = click {
                    question.answered(allow);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            self.set(|s| s.on_screen = None);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stand_in::Screens;
    use super::*;

    /// How long a test waits for what another thread is about to do.
    const SOON: Duration = Duration::from_secs(10);
    /// What an answer that waits for nothing may take on a busy runner.
    const AT_ONCE: Duration = Duration::from_millis(500);

    fn view(id: &str) -> PromptView {
        PromptView {
            session_hex: id.into(),
            title: "Remote control request".into(),
            lead: "Alice is requesting to control this device.".into(),
            detail: String::new(),
            permissions: "VIEW|INPUT".into(),
            org: String::new(),
            expires_at: Instant::now() + Duration::from_secs(300),
        }
    }

    /// A panel on `screens`, and the answers a person gives on it.
    fn panel(screens: &Screens) -> (Panel<Screens>, tokio::sync::mpsc::Receiver<(String, bool)>) {
        let (tx, answers) = tokio::sync::mpsc::channel(4);
        (Panel::new(screens.clone(), tx), answers)
    }

    async fn soon(what: &str, holds: impl Fn() -> bool) {
        let by = Instant::now() + SOON;
        while !holds() {
            assert!(Instant::now() < by, "not within {SOON:?}: {what}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// Long enough for a thread to do what it must not.
    async fn a_while() {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    /// The table of #2029: which display a question connects to. On Wayland
    /// the server is an Xwayland that a connect would start, so only one that
    /// runs already. A check that fails answers `false`, as none running does.
    #[test]
    fn a_question_connects_only_where_it_starts_no_x_server() {
        for (session_type, wayland_display, display, xwayland, connects, row) in [
            (
                Some("wayland"),
                Some("wayland-0"),
                Some(":0"),
                true,
                true,
                "an app's Xwayland runs",
            ),
            (
                Some("wayland"),
                Some("wayland-0"),
                Some(":0"),
                false,
                false,
                "none runs",
            ),
            (
                Some("wayland"),
                None,
                Some(":0"),
                false,
                false,
                "the type alone says Wayland",
            ),
            (
                None,
                Some("wayland-0"),
                Some(":0"),
                false,
                false,
                "the socket alone says Wayland",
            ),
            (
                Some("tty"),
                Some("wayland-0"),
                Some(":0"),
                false,
                false,
                "started from a terminal",
            ),
            (
                Some("wayland"),
                Some("wayland-0"),
                Some("10.0.0.1:0"),
                true,
                false,
                "no Xwayland's",
            ),
            (
                Some("wayland"),
                Some("wayland-0"),
                None,
                true,
                false,
                "no DISPLAY on Wayland",
            ),
            (Some("x11"), None, Some(":0"), false, true, "an X11 session"),
            (
                Some("x11"),
                Some("wayland-1"),
                Some(":1"),
                false,
                true,
                "a compositor inside X11",
            ),
            (
                None,
                None,
                Some(":0"),
                false,
                true,
                "a session that says nothing",
            ),
            (Some("x11"), None, None, false, false, "no DISPLAY on X11"),
            (
                Some("x11"),
                None,
                Some(" "),
                false,
                false,
                "an empty DISPLAY",
            ),
            (None, None, None, false, false, "a root daemon"),
        ] {
            let may = may_connect(session_type, wayland_display, display, |_| xwayland);
            assert_eq!(may.is_ok(), connects, "{row}: {may:?}");
        }
    }

    /// The check is asked for the display's own number, and on X11 not at all.
    #[test]
    fn the_check_is_for_this_display_and_only_on_wayland() {
        let mut asked = Vec::new();
        for (session_type, display) in [("wayland", ":1.0"), ("wayland", "unix:3"), ("x11", ":0")] {
            let _ = may_connect(Some(session_type), None, Some(display), |number| {
                asked.push(number.to_string());
                true
            });
        }
        assert_eq!(asked, ["1", "3"]);
    }

    /// A start never connects: the panel is made when the daemon starts, and
    /// every start of a per-user daemon started an Xwayland on GNOME.
    #[tokio::test]
    async fn a_start_connects_to_nothing() {
        let screens = Screens::default();
        let (_panel, _answers) = panel(&screens);
        a_while().await;
        assert_eq!(screens.connects(), 0, "the start connected to the display");
    }

    /// The connection opens for the question and ends with it: answered on the
    /// panel, or taken down (withdrawn, answered elsewhere, out of time: each
    /// ends in `hide_prompt`). The next question connects anew.
    #[tokio::test]
    async fn the_connection_ends_with_the_question() {
        let screens = Screens::default();
        let (panel, mut answers) = panel(&screens);

        assert_eq!(panel.start(view("a")).answer().await, Ok(()));
        assert_eq!((screens.connects(), screens.open()), (1, 1));
        assert_eq!(
            screens.on_screen().as_deref(),
            Some("a"),
            "Ok is on the screen"
        );
        screens.click(true);
        soon("the answer's connection closes", || screens.open() == 0).await;
        assert_eq!(answers.try_recv(), Ok(("a".to_string(), true)));

        assert_eq!(panel.start(view("b")).answer().await, Ok(()));
        assert_eq!((screens.connects(), screens.open()), (2, 1));
        panel.dismiss("another");
        a_while().await;
        assert_eq!(
            screens.open(),
            1,
            "another question's end is not this one's"
        );
        panel.dismiss("b");
        soon("the ended question's connection closes", || {
            screens.open() == 0
        })
        .await;
        a_while().await;
        assert_eq!(screens.connects(), 2, "nothing connects between questions");
        assert!(answers.try_recv().is_err(), "nobody answered the second");
    }

    /// An X server that hangs costs the question [`UP_WITHIN`], and no more:
    /// it has no panel, and a connect that answers later shows nothing and
    /// closes. While it hangs no other question connects, and it does not wait
    /// for the hung one either.
    #[tokio::test]
    async fn a_server_that_hangs_costs_two_seconds_and_shows_nothing_later() {
        let screens = Screens::default();
        screens.hang(true);
        let (panel, _answers) = panel(&screens);
        let asked = Instant::now();
        assert_eq!(
            panel.start(view("a")).answer().await,
            Err(NotShown::NoPanel),
            "nothing is on the screen"
        );
        let took = asked.elapsed();
        assert!(took >= UP_WITHIN && took < UP_WITHIN + AT_ONCE, "{took:?}");

        let asked = Instant::now();
        assert_eq!(
            panel.start(view("b")).answer().await,
            Err(NotShown::NoPanel)
        );
        assert!(asked.elapsed() < AT_ONCE, "it waited for a hung server");
        assert_eq!(screens.connects(), 1, "a second connect to a hung server");

        screens.hang(false);
        a_while().await;
        assert_eq!(
            screens.drawn(),
            Vec::<String>::new(),
            "a late connect showed it"
        );
        assert_eq!(screens.open(), 0, "the late connection stayed open");
        assert_eq!(
            panel.start(view("c")).answer().await,
            Ok(()),
            "and it works again"
        );
        panel.dismiss("c");
    }

    /// One connect a question: refused, it is not tried again, since on
    /// Wayland the second try could start a second Xwayland. The next question
    /// tries for itself.
    #[tokio::test]
    async fn a_question_connects_once_and_the_next_one_tries_again() {
        let screens = Screens::default();
        screens.refuse(true);
        let (panel, _answers) = panel(&screens);
        assert_eq!(
            panel.start(view("a")).answer().await,
            Err(NotShown::NoPanel)
        );
        a_while().await;
        assert_eq!(screens.connects(), 1);
        screens.refuse(false);
        assert_eq!(panel.start(view("b")).answer().await, Ok(()));
        assert_eq!(screens.connects(), 2);
        panel.dismiss("b");
    }

    /// Two questions right behind each other: the first asked has the screen,
    /// however long its panel takes to come up and whichever is waited for
    /// first, and the second is busy once it is there (#4164). It never
    /// connects.
    #[tokio::test]
    async fn two_questions_right_behind_each_other_keep_their_order() {
        let screens = Screens::default();
        screens.hang(true);
        let (panel, _answers) = panel(&screens);
        let (first, second) = (panel.start(view("a")), panel.start(view("b")));
        let second = tokio::spawn(second.answer());
        a_while().await;
        assert!(
            !second.is_finished(),
            "whether the first comes up is not known yet"
        );
        screens.hang(false);
        assert_eq!(first.answer().await, Ok(()));
        assert_eq!(second.await.unwrap(), Err(NotShown::Busy));
        assert_eq!(screens.drawn(), ["a"]);
        assert_eq!(panel.start(view("c")).answer().await, Err(NotShown::Busy));
        assert_eq!(screens.connects(), 1);
        panel.dismiss("a");
        assert_eq!(panel.start(view("d")).answer().await, Ok(()), "free again");
        panel.dismiss("d");
    }

    /// A question behind one whose panel does not come up has none either, and
    /// is never called busy: no panel shows the other.
    #[tokio::test]
    async fn a_question_behind_one_that_never_came_up_is_not_busy() {
        let screens = Screens::default();
        screens.hang(true);
        let (panel, _answers) = panel(&screens);
        let (first, second) = (panel.start(view("a")), panel.start(view("b")));
        assert_eq!(second.answer().await, Err(NotShown::NoPanel));
        assert_eq!(first.answer().await, Err(NotShown::NoPanel));
        screens.hang(false);
        a_while().await;
        assert_eq!(screens.drawn(), Vec::<String>::new());
    }

    /// A question that ends before its panel is up, by a `hide_prompt` or with
    /// its asker gone, never comes up, and its asker hears so at once.
    #[tokio::test]
    async fn a_question_that_ends_before_its_panel_is_up_never_comes_up() {
        for hidden in [true, false] {
            let screens = Screens::default();
            screens.hang(true);
            let (panel, _answers) = panel(&screens);
            let asking = panel.start(view("a"));
            soon("the connect is on its way", || screens.connects() == 1).await;
            if hidden {
                panel.dismiss("a");
                let asked = Instant::now();
                assert_eq!(asking.answer().await, Err(NotShown::NoPanel));
                assert!(
                    asked.elapsed() < AT_ONCE,
                    "it waited for a question that is over"
                );
            } else {
                drop(asking);
            }
            screens.hang(false);
            a_while().await;
            assert_eq!(screens.drawn(), Vec::<String>::new(), "hidden: {hidden}");
            assert_eq!(screens.open(), 0);
            assert_eq!(
                panel.start(view("b")).answer().await,
                Ok(()),
                "the place is free"
            );
            panel.dismiss("b");
        }
    }

    /// An X server that ends under its panel gives no answer for the person:
    /// the question goes on without a panel, and the next one tries again.
    #[tokio::test]
    async fn a_server_that_ends_under_its_panel_answers_nothing() {
        let screens = Screens::default();
        let (panel, mut answers) = panel(&screens);
        assert_eq!(panel.start(view("a")).answer().await, Ok(()));
        screens.end();
        soon("its connection is gone", || screens.open() == 0).await;
        let by = Instant::now() + SOON;
        // Busy for the moment the thread takes to give the place up.
        while panel.start(view("b")).answer().await == Err(NotShown::Busy) {
            assert!(Instant::now() < by, "the dead panel keeps its place");
        }
        assert_eq!(
            screens.on_screen().as_deref(),
            Some("b"),
            "the next one tries again"
        );
        assert!(answers.try_recv().is_err(), "an answer nobody gave");
        panel.dismiss("b");
    }
}
