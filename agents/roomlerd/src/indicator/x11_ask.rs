// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2029 — the X11 consent panel's connection: opened for one question, and
//! closed after it.
//!
//! Until #2029 the panel connected once, when the daemon started, and held
//! that connection for its life. On GNOME Wayland the X server is an Xwayland
//! that starts for its first client, so every start of a per-user daemon
//! started one and kept it, and which surface a question got depended on how
//! the daemon last started.
//!
//! ## The rule
//!
//! - **A start connects to nothing.** The display is looked at when a question
//!   is asked ([`may_connect`]): in a Wayland session only an Xwayland that
//!   already runs is connected to, on X11 the session's own server.
//! - **One question, one thread, one connection.** It closes once the question
//!   is answered, withdrawn or out of time, so nothing the daemon holds keeps
//!   an Xwayland between questions. An Xwayland that ends between the look and
//!   the connect is started again by that connect, once: no question connects
//!   twice.
//! - **`Ok` says that the panel is on the screen**: the surface says
//!   [`Question::up`] after it drew the question, and nothing before that
//!   counts. Whoever asks waits [`UP_WITHIN`] at most, then goes on to the
//!   next surface.
//! - **The books decide, and nothing comes up late.** The place on the screen
//!   is taken when the question is asked ([`Panel::start`], which waits for
//!   nothing), so a question that ends meanwhile leaves the books at once, and
//!   the connect that answers afterwards finds nothing to show.
//!
//! What draws is a [`Surface`]: the X11 panel (`super::x11`), or a test's own,
//! so these cells run on every lane.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::{ConsentSender, NotShown, PromptView};

/// How long a question waits for its panel, from the look at the display to
/// the drawn window. An X server on this host answers in milliseconds, and one
/// that hangs must not hold the question from the next surface.
pub(super) const UP_WITHIN: Duration = Duration::from_secs(2);

/// Why a question that ended while its panel was coming up has none.
const ENDED: &str = "the question ended while its panel was coming up";

/// Whether a question may connect to this process's X display, or why not.
///
/// In a Wayland session the server is an Xwayland, which a connect can start:
/// only one that runs already is connected to (`xwayland_serves`, asked with
/// the display's number; a read of it that fails is `false`). Any other
/// session is taken for X11, whose server runs as long as the session does.
/// That holds for an environment that names neither: losing the panel there
/// would be worse than one Xwayland for one question.
pub(super) fn may_connect(
    session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
    xwayland_serves: impl FnOnce(&str) -> bool,
) -> Result<(), String> {
    let Some(display) = display.map(str::trim).filter(|d| !d.is_empty()) else {
        return Err("this process has no DISPLAY".into());
    };
    if !crate::xwayland::wayland_session(session_type, wayland_display) {
        return Ok(());
    }
    if crate::xwayland::display_number(display).is_some_and(xwayland_serves) {
        return Ok(());
    }
    Err(format!(
        "a Wayland session with no Xwayland running on DISPLAY {display}, and connecting would \
         start one"
    ))
}

/// What puts a question on a screen: one connection a question.
pub(super) trait Surface: Send + Sync + 'static {
    /// The open connection. Dropping it closes it.
    type Screen;
    /// Look at the display, and connect. On the question's own thread, which
    /// it may block.
    fn open(&self) -> Result<Self::Screen, String>;
    /// Draw the question on `screen`, say [`Question::up`] once it is there,
    /// and take it down when it is over ([`Question::view`] is `None`), or at
    /// once when `up` says that nobody waits for it any more.
    fn show(&self, screen: &Self::Screen, question: &Question) -> Result<(), String>;
}

/// How far a question's panel has come. It is settled once: `Up` or `Not`,
/// whichever is said first.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Coming {
    Yet,
    Up,
    Not(String),
}

/// The question that has the screen.
#[derive(Clone)]
pub(super) struct Held {
    view: PromptView,
    coming: Arc<watch::Sender<Coming>>,
}

impl Held {
    /// Settle it as `to`. `false`: it was settled before.
    fn settle(&self, to: Coming) -> bool {
        self.coming.send_if_modified(|now| {
            let yet = *now == Coming::Yet;
            if yet {
                *now = to;
            }
            yet
        })
    }
}

#[derive(Default)]
struct Slot {
    held: Option<Held>,
    /// When the connect that runs now began: one at a time, whichever
    /// question it was for.
    connecting: Option<Instant>,
}

impl super::Slot for Slot {
    fn holds(&self) -> bool {
        self.held.is_some()
    }
    fn fill(&mut self, view: PromptView) {
        self.held = Some(Held {
            view,
            coming: Arc::new(watch::Sender::new(Coming::Yet)),
        });
    }
}

#[derive(Default)]
struct Books {
    slot: Mutex<Slot>,
    /// Wakes a question that waits for an earlier one's connect to end.
    connected: Condvar,
}

impl Books {
    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether `held` still has the screen.
    fn asks(&self, held: &Held) -> bool {
        asks(&self.slot(), held)
    }

    /// Take `held` off the books, if it still has the screen.
    fn let_go(&self, held: &Held) -> bool {
        let mut slot = self.slot();
        let had = asks(&slot, held);
        if had {
            slot.held = None;
        }
        had
    }
}

fn asks(slot: &Slot, held: &Held) -> bool {
    slot.held
        .as_ref()
        .is_some_and(|now| Arc::ptr_eq(&now.coming, &held.coming))
}

/// The panel: at most one question on the screen (#4164's rule,
/// [`super::panel_takes`]), and no connection while there is none.
pub(super) struct Panel<S> {
    surface: Arc<S>,
    books: Arc<Books>,
    consent_tx: ConsentSender,
}

impl<S> Clone for Panel<S> {
    fn clone(&self) -> Self {
        Self {
            surface: self.surface.clone(),
            books: self.books.clone(),
            consent_tx: self.consent_tx.clone(),
        }
    }
}

impl<S: Surface> Panel<S> {
    /// Connects to nothing.
    pub(super) fn new(surface: S, consent_tx: ConsentSender) -> Self {
        Self {
            surface: Arc::new(surface),
            books: Arc::default(),
            consent_tx,
        }
    }

    /// Put `view` up. The place on the screen is taken here, in the order the
    /// questions are asked, and nothing here waits: the connect runs on a
    /// thread of the question's own, and [`Asking::answer`] says what came of
    /// it. From here on [`Self::dismiss`] keeps it off the screen, however far
    /// it has got.
    pub(super) fn start(&self, view: PromptView) -> Asking {
        let by = Instant::now() + UP_WITHIN;
        let session = view.session_hex.clone();
        let taken = super::panel_takes(|| true, &self.books.slot, view);
        let held = self.books.slot().held.clone();
        if let Err(refused) = taken {
            return match held {
                Some(first) => Asking::Behind { first, by },
                None => Asking::Told(Err(refused)),
            };
        }
        // Dismissed already, by another thread.
        let Some(held) = held.filter(|h| h.view.session_hex == session) else {
            return Asking::Told(Err(NotShown::NoPanel));
        };
        let claim = Claim {
            held: held.clone(),
            books: self.books.clone(),
            by,
        };
        let question = Question {
            held,
            books: self.books.clone(),
            consent_tx: self.consent_tx.clone(),
        };
        let surface = self.surface.clone();
        // A thread and not the blocking pool: the panel may stand for the
        // whole of a five-minute window.
        let started = std::thread::Builder::new()
            .name("roomler-consent-x11".into())
            .spawn(move || question.run(&*surface));
        if let Err(e) = started {
            claim
                .held
                .settle(Coming::Not(format!("its thread did not start: {e}")));
        }
        Asking::Coming(claim)
    }

    /// Take question `session_hex` off the screen, or keep it from coming up.
    pub(super) fn dismiss(&self, session_hex: &str) {
        let held = {
            let mut slot = self.books.slot();
            if slot
                .held
                .as_ref()
                .is_none_or(|h| h.view.session_hex != session_hex)
            {
                return;
            }
            slot.held.take()
        };
        if let Some(held) = held {
            held.settle(Coming::Not(ENDED.into()));
        }
    }
}

/// What [`Panel::start`] came to so far.
pub(super) enum Asking {
    /// Known already.
    Told(Result<(), NotShown>),
    /// The panel is coming up for this question.
    Coming(Claim),
    /// Another question has the screen, or its panel is still coming up.
    Behind { first: Held, by: Instant },
}

impl Asking {
    /// Whether the panel shows the question, within [`UP_WITHIN`] of its
    /// start. A question behind another is busy once that one is on the
    /// screen (#4164), and has no panel when it did not come up either: it is
    /// not tried a second time, and the words for its caller stay true.
    pub(super) async fn answer(self) -> Result<(), NotShown> {
        match self {
            Self::Told(answer) => answer,
            Self::Behind { first, by } => match settled(&first, by).await {
                Coming::Up => Err(NotShown::Busy),
                Coming::Yet | Coming::Not(_) => Err(NotShown::NoPanel),
            },
            Self::Coming(claim) => {
                let mut came = settled(&claim.held, claim.by).await;
                if came == Coming::Yet {
                    // Out of time, unless it came up just now.
                    let why = format!("the X server did not show it within {UP_WITHIN:?}");
                    claim.held.settle(Coming::Not(why));
                    came = claim.held.coming.borrow().clone();
                }
                match came {
                    Coming::Up => Ok(()),
                    Coming::Yet => Err(NotShown::NoPanel),
                    Coming::Not(why) => {
                        tracing::info!(
                            session = %claim.held.view.session_hex, %why,
                            "no x11 consent panel for this question: it goes to the next surface (#2029)"
                        );
                        Err(NotShown::NoPanel)
                    }
                }
            }
        }
    }
}

/// What `held` is settled as by `by`, or [`Coming::Yet`].
async fn settled(held: &Held, by: Instant) -> Coming {
    let mut coming = held.coming.subscribe();
    let settled = tokio::time::timeout_at(by.into(), coming.wait_for(|c| *c != Coming::Yet)).await;
    match settled {
        Ok(Ok(came)) => came.clone(),
        _ => Coming::Yet,
    }
}

/// The asker's hold on a question whose panel is coming up. Dropped with the
/// panel not up, by its asker going away too, it takes the question off the
/// books: nobody would take it down later.
pub(super) struct Claim {
    held: Held,
    books: Arc<Books>,
    by: Instant,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.held.settle(Coming::Not("nobody waits for it".into()));
        if *self.held.coming.borrow() != Coming::Up {
            self.books.let_go(&self.held);
        }
    }
}

/// One question, as its [`Surface`] sees it.
pub(super) struct Question {
    held: Held,
    books: Arc<Books>,
    consent_tx: ConsentSender,
}

impl Question {
    /// The question while it is asked, `None` once it is over.
    pub(super) fn view(&self) -> Option<PromptView> {
        self.books.asks(&self.held).then(|| self.held.view.clone())
    }

    /// The panel is on the screen. `false`: nobody waits for it any more, the
    /// question ended or went to the next surface, so it comes down at once.
    pub(super) fn up(&self) -> bool {
        self.books.asks(&self.held) && self.held.settle(Coming::Up)
    }

    /// The person's answer, once: the first one takes the question off the
    /// screen, so a double click cannot answer twice. Reported, never
    /// resolved: the broker is the single decision point.
    pub(super) fn answered(&self, allow: bool) {
        if self.books.let_go(&self.held) {
            let session = self.held.view.session_hex.clone();
            let _ = self.consent_tx.try_send((session, allow));
        }
    }

    /// The question's thread, from the look at the display to the close.
    fn run<S: Surface>(self, surface: &S) {
        // The connection closes with the closure, before the place is given up.
        let ended = self
            .open(surface)
            .and_then(|screen| surface.show(&screen, &self));
        let stood = self.books.let_go(&self.held);
        let Err(why) = ended else { return };
        if self.held.settle(Coming::Not(why.clone())) {
            return; // It never came up, and its asker hears why.
        }
        if stood && *self.held.coming.borrow() == Coming::Up {
            tracing::warn!(
                session = %self.held.view.session_hex, error = %why,
                "x11 consent panel exited while its question stood: nothing shows it now, and it \
                 stands its window for `roomlerd consent`"
            );
        }
    }

    /// Connect, one at a time: a question asked while an earlier one's connect
    /// still runs waits for its end, and one asked once that connect is
    /// [`UP_WITHIN`] old, on a server that hangs, waits for nothing.
    fn open<S: Surface>(&self, surface: &S) -> Result<S::Screen, String> {
        let mut slot = self.books.slot();
        while let Some(began) = slot.connecting {
            let left = UP_WITHIN.saturating_sub(began.elapsed());
            if left.is_zero() {
                return Err("an earlier connect to the X server has not answered yet".into());
            }
            slot = self
                .books
                .connected
                .wait_timeout(slot, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if !asks(&slot, &self.held) {
            return Err(ENDED.into());
        }
        slot.connecting = Some(Instant::now());
        drop(slot);
        let connect = Connect(&self.books);
        let screen = surface.open()?;
        drop(connect);
        if !self.books.asks(&self.held) {
            return Err(ENDED.into());
        }
        Ok(screen)
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        // Settled and off the books already, unless the thread unwound.
        self.held
            .settle(Coming::Not("its thread ended with no answer".into()));
        self.books.let_go(&self.held);
    }
}

/// The connect that runs now, over when dropped.
struct Connect<'a>(&'a Books);

impl Drop for Connect<'_> {
    fn drop(&mut self) {
        self.0.slot().connecting = None;
        self.0.connected.notify_all();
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
