// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2029 — the session on an X display, as logind knows it.
//!
//! An X server that root runs, as a login screen may start one, is the
//! session's own where logind names an active X11 session of the daemon's
//! account on exactly that display, and for a root daemon an active X11
//! session of anyone (`super::x11`, "Whose X server"). [`Logind`] asks for it
//! at each connect:
//!
//! - `loginctl show-user` names the account's sessions, `list-sessions`
//!   everyone's, and `show-session` says of each its type, its state and its
//!   display, one `key=value` a line.
//! - `State=active` counts, not `Active=yes`: a session with no seat reads
//!   `Active=yes` while it closes, too.
//! - One read runs at a time, on a thread of its own ([`OneInFlightPerKey`]).
//!   A question waits for it within the time it has, and a logind that hangs
//!   holds that one thread and nothing else.
//! - An answer is a yes or a no. Without one, as on a host with no logind, it
//!   is not known, and the log says why.
//!
//! #5299 — a server that the account itself runs needs no session to be the
//! account's own, and it runs on while the login screen or another person's
//! desktop is in front of it. [`Logind::is_behind`] asks for that.

#![cfg(all(target_os = "linux", feature = "viewer-indicator-x11"))]

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;

use crate::companion::{loginctl_show, session_ids, show_field};
use crate::one_in_flight::{Asked, OneInFlightPerKey};

/// What `loginctl <args>` prints, or why it printed nothing.
type Loginctl = Arc<dyn Fn(&[&str]) -> Result<String> + Send + Sync>;

/// What is asked about a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Asks {
    /// [`Logind::has_session`].
    HasSession,
    /// [`Logind::is_behind`], of `wayland` sessions or of X11 ones.
    IsBehind { wayland: bool },
}

/// The reads that run, one for each question, account, or anyone, and display.
type Reads = OneInFlightPerKey<(Asks, Option<u32>, u32), Result<bool, String>>;

/// logind, as the panel asks it.
pub(super) struct Logind {
    loginctl: Loginctl,
    reads: &'static Reads,
}

impl Logind {
    /// This host's.
    pub(super) fn ours() -> Self {
        static READS: Reads = OneInFlightPerKey::new("x11-session");
        Self {
            loginctl: Arc::new(loginctl_show),
            reads: &READS,
        }
    }

    /// Whether `whose` account, or anyone for `None`, has an active X11 session
    /// on `display`, or why that is not known by `by`. Nothing is asked once that
    /// time is over.
    pub(super) fn has_session(
        &self,
        whose: Option<u32>,
        display: &str,
        by: Instant,
    ) -> Result<bool, String> {
        self.ask(
            Asks::HasSession,
            whose,
            display,
            by,
            move |number, loginctl| has_session(whose, number, loginctl),
        )
    }

    /// #5299 — whether `uid`'s sessions on `display`, `wayland` ones or X11
    /// ones, are all behind another session, or why that is not known by `by`.
    /// An account with no session on it is behind nothing.
    pub(super) fn is_behind(
        &self,
        uid: u32,
        display: &str,
        wayland: bool,
        by: Instant,
    ) -> Result<bool, String> {
        let asks = Asks::IsBehind { wayland };
        self.ask(asks, Some(uid), display, by, move |number, loginctl| {
            is_behind(uid, number, wayland, loginctl)
        })
    }

    /// `read` of `display`'s number, on the thread of the one read that runs for
    /// what is asked, until `by`.
    fn ask(
        &self,
        asks: Asks,
        whose: Option<u32>,
        display: &str,
        by: Instant,
        read: impl FnOnce(u32, &dyn Fn(&[&str]) -> Result<String>) -> Result<bool> + Send + 'static,
    ) -> Result<bool, String> {
        const LATE: &str = "logind did not say in time whose session is on it";
        let Some(number) = number(display) else {
            return Ok(false);
        };
        let left = by.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(LATE.into());
        }
        let loginctl = self.loginctl.clone();
        let read = move || read(number, &*loginctl).map_err(|e| format!("{e:#}"));
        match self.reads.ask_blocking((asks, whose, number), left, read) {
            Asked::Answer(answer) => answer,
            Asked::Failed(why) => Err(format!("the read of its session ended: {why}")),
            Asked::OutOfTime => Err(LATE.into()),
        }
    }
}

/// The number of a display on this host, read only from a name that begins
/// with `:`.
fn number(display: &str) -> Option<u32> {
    let local = display.starts_with(':').then_some(display)?;
    crate::xwayland::display_number(local)?.parse().ok()
}

fn has_session(
    whose: Option<u32>,
    number: u32,
    loginctl: &dyn Fn(&[&str]) -> Result<String>,
) -> Result<bool> {
    let named = || -> Result<Vec<String>> {
        Ok(match whose {
            Some(uid) => {
                let user = loginctl(&["show-user", &uid.to_string()])?;
                let named = show_field(&user, "Sessions").unwrap_or_default();
                named.split_whitespace().map(str::to_owned).collect()
            }
            None => {
                let list = loginctl(&["list-sessions", "--no-legend"])?;
                session_ids(&list).into_iter().map(str::to_owned).collect()
            }
        })
    };
    let mut unread = false;
    for id in named()? {
        match loginctl(&["show-session", &id]) {
            Ok(session) if is_on(&session, whose, number) => return Ok(true),
            Ok(_) => {}
            // One that ended since it was named is none.
            Err(_) => unread = true,
        }
    }
    // Where one could not be read, the list is asked for once more: without an
    // answer it was logind that went away, and nothing is known.
    if unread {
        named()?;
    }
    Ok(false)
}

/// #5299 — whether `uid` has sessions on display `:number` and each is behind
/// another one. A Wayland session, and an X11 one that a display manager starts
/// without saying so to logind, names no display: it counts for the one asked
/// about. A session that cannot be read leaves it not known.
fn is_behind(
    uid: u32,
    number: u32,
    wayland: bool,
    loginctl: &dyn Fn(&[&str]) -> Result<String>,
) -> Result<bool> {
    let kind = if wayland { "wayland" } else { "x11" };
    let user = loginctl(&["show-user", &uid.to_string()])?;
    let mut behind = false;
    for id in show_field(&user, "Sessions")
        .unwrap_or_default()
        .split_whitespace()
    {
        let session = loginctl(&["show-session", id])?;
        let elsewhere = show_field(&session, "Display")
            .is_some_and(|display| self::number(&display) != Some(number));
        if show_field(&session, "Type").as_deref() != Some(kind) || elsewhere {
            continue;
        }
        // `online` is signed in and not in front; `closing` is on its way out.
        match show_field(&session, "State").as_deref() {
            Some("online" | "closing") => behind = true,
            _ => return Ok(false),
        }
    }
    Ok(behind)
}

/// Whether `session`, as `loginctl show-session` prints it, is an active X11
/// session of `whose` account, or of anyone for `None`, on display `:number`.
fn is_on(session: &str, whose: Option<u32>, number: u32) -> bool {
    let says = |key: &str, value: &str| show_field(session, key).as_deref() == Some(value);
    whose.is_none_or(|uid| says("User", &uid.to_string()))
        && says("Type", "x11")
        && says("State", "active")
        && show_field(session, "Display").and_then(|display| self::number(&display)) == Some(number)
}

/// A logind stood in, for this module's cells and the panel's.
#[cfg(test)]
pub(super) mod stand_in {
    use super::{Logind, OneInFlightPerKey};
    use crate::companion::loginctl_did_not_start;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// A session: its uid, its type, its state and its display.
    pub(crate) type Session<'a> = (u32, &'a str, &'a str, &'a str);

    impl Logind {
        /// A logind that `loginctl` asks as `answers` does.
        pub(crate) fn that(
            answers: impl Fn(&[&str]) -> anyhow::Result<String> + Send + Sync + 'static,
        ) -> Self {
            Self {
                loginctl: Arc::new(answers),
                reads: Box::leak(Box::new(OneInFlightPerKey::new("test-x11-session"))),
            }
        }

        /// A logind that has these sessions, `c1` the first, and how often one
        /// was asked for.
        pub(crate) fn with(sessions: &[Session<'_>]) -> (Self, Arc<AtomicUsize>) {
            let sessions: Vec<_> = sessions
                .iter()
                .zip(1..)
                .map(|((uid, kind, state, display), n)| {
                    // Not on the seat's screen is `online`. One that closes
                    // still reads `Active=yes` when it has no seat.
                    let active = if *state == "online" { "no" } else { "yes" };
                    let text = format!(
                        "Id=c{n}\nUser={uid}\nName=u{uid}\nVTNr=7\nSeat=seat0\n\
                         Display={display}\nRemote=no\nService=lightdm\nType={kind}\nClass=user\n\
                         Active={active}\nState={state}\nIdleHint=no\nLockedHint=no\n"
                    );
                    (*uid, format!("c{n}"), text)
                })
                .collect();
            let asked = Arc::new(AtomicUsize::new(0));
            let count = asked.clone();
            let logind = Self::that(move |args| {
                count.fetch_add(1, SeqCst);
                match args {
                    ["show-user", uid] => {
                        let theirs = sessions.iter().filter(|s| s.0.to_string() == *uid);
                        let ids: Vec<_> = theirs.map(|s| s.1.as_str()).collect();
                        Ok(format!(
                            "UID={uid}\nName=u{uid}\nState=active\nSessions={}\nLinger=yes\n",
                            ids.join(" ")
                        ))
                    }
                    ["list-sessions", "--no-legend"] => Ok(sessions
                        .iter()
                        .map(|s| format!("{} {} u{} seat0 tty7 active no -\n", s.1, s.0, s.0))
                        .collect()),
                    ["show-session", id] => sessions
                        .iter()
                        .find(|s| s.1 == *id)
                        .map(|s| s.2.clone())
                        .ok_or_else(|| anyhow::anyhow!("No session '{id}' known")),
                    other => panic!("unexpected loginctl {other:?}"),
                }
            });
            (logind, asked)
        }

        /// A host with no logind.
        pub(crate) fn none() -> Self {
            Self::that(|_| Err(loginctl_did_not_start(std::io::ErrorKind::NotFound.into())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Logind;
    use super::stand_in::Session;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    /// What logind says of `display` for uid 1000.
    fn asked(logind: &Logind, display: &str, within: Duration) -> Result<bool, String> {
        logind.has_session(Some(1000), display, Instant::now() + within)
    }

    const SOON: Duration = Duration::from_secs(5);

    /// A display has the account's session where logind names one of that
    /// uid, of type x11, in the state `active`, on that very number.
    #[test]
    fn a_session_counts_by_its_uid_its_type_its_state_and_its_display() {
        let ours = (1000, "x11", "active", ":0");
        let rows: [(&str, &[Session<'_>], &str, bool); 18] = [
            ("the account's", &[ours], ":0", true),
            ("its display with a screen", &[ours], ":0.0", true),
            ("its display with a host", &[ours], "unix:0", false),
            (
                "the session's with a screen",
                &[(1000, "x11", "active", ":0.0")],
                ":0",
                true,
            ),
            (
                "the second of two",
                &[(1000, "tty", "active", ""), ours],
                ":0",
                true,
            ),
            ("no session", &[], ":0", false),
            (
                "a session of another uid",
                &[(1001, "x11", "active", ":0")],
                ":0",
                false,
            ),
            (
                "a session of another uid, the account's on another display",
                &[(1001, "x11", "active", ":0"), (1000, "x11", "active", ":1")],
                ":0",
                false,
            ),
            (
                "not on the screen",
                &[(1000, "x11", "online", ":0")],
                ":0",
                false,
            ),
            ("closing", &[(1000, "x11", "closing", ":0")], ":0", false),
            ("opening", &[(1000, "x11", "opening", ":0")], ":0", false),
            (
                "of another type",
                &[(1000, "wayland", "active", ":0")],
                ":0",
                false,
            ),
            ("of type tty", &[(1000, "tty", "active", ":0")], ":0", false),
            (
                "a longer number",
                &[(1000, "x11", "active", ":10")],
                ":1",
                false,
            ),
            (
                "a host's display",
                &[(1000, "x11", "active", "a-host:0")],
                ":0",
                false,
            ),
            (
                "the session's with a host",
                &[(1000, "x11", "active", "unix:0")],
                ":0",
                false,
            ),
            (
                "with no display",
                &[(1000, "x11", "active", "")],
                ":0",
                false,
            ),
            (
                "a display that is no number",
                &[ours],
                "/tmp/.X11-unix/X0",
                false,
            ),
        ];
        for (whose, sessions, display, has) in rows {
            let (logind, _) = Logind::with(sessions);
            assert_eq!(asked(&logind, display, SOON), Ok(has), "{whose}");
        }
    }

    /// #5299 — an account is behind on a display where logind names sessions of
    /// its own on it, of the kind asked for, and none of them is in front. An
    /// X11 session that names no display counts for the one asked about.
    #[test]
    fn an_account_is_behind_where_none_of_its_sessions_there_is_in_front() {
        let rows: [(&str, &[Session<'_>], bool, bool); 14] = [
            ("in front", &[(1000, "x11", "active", ":0")], false, false),
            ("behind", &[(1000, "x11", "online", ":0")], false, true),
            ("closing", &[(1000, "x11", "closing", ":0")], false, true),
            ("coming", &[(1000, "x11", "opening", ":0")], false, false),
            (
                "behind, naming no display",
                &[(1000, "x11", "online", "")],
                false,
                true,
            ),
            (
                "behind, and in front with no display named",
                &[(1000, "x11", "online", ":0"), (1000, "x11", "active", "")],
                false,
                false,
            ),
            (
                "behind, and in front on another display",
                &[(1000, "x11", "online", ":0"), (1000, "x11", "active", ":1")],
                false,
                true,
            ),
            (
                "behind on another display",
                &[(1000, "x11", "online", ":1")],
                false,
                false,
            ),
            (
                "behind, with a text console in front",
                &[(1000, "x11", "online", ":0"), (1000, "tty", "active", "")],
                false,
                true,
            ),
            (
                "another account's behind",
                &[(1001, "x11", "online", ":0")],
                false,
                false,
            ),
            ("no session", &[], false, false),
            (
                "on Wayland, in front",
                &[(1000, "wayland", "active", "")],
                true,
                false,
            ),
            (
                "on Wayland, behind",
                &[(1000, "wayland", "online", "")],
                true,
                true,
            ),
            (
                "of the other kind",
                &[(1000, "wayland", "online", "")],
                false,
                false,
            ),
        ];
        for (whose, sessions, wayland, behind) in rows {
            let (logind, _) = Logind::with(sessions);
            let said = logind.is_behind(1000, ":0", wayland, Instant::now() + SOON);
            assert_eq!(said, Ok(behind), "{whose}");
        }
    }

    /// #5299 — with no logind, or with a session that it names and does not
    /// describe, it is not known.
    #[test]
    fn whether_an_account_is_behind_is_not_known_without_an_answer() {
        let gone = Logind::that(|args| match args[0] {
            "show-user" => Ok("Sessions=c1\n".into()),
            _ => Err(anyhow::anyhow!("No session 'c1' known")),
        });
        for (logind, words) in [
            (Logind::none(), "loginctl is not installed"),
            (gone, "No session 'c1' known"),
        ] {
            let why = logind
                .is_behind(1000, ":0", false, Instant::now() + SOON)
                .unwrap_err();
            assert!(why.contains(words), "{why}");
        }
    }

    /// Asked for anyone's, it is whoever is at that display: a person of any
    /// uid, or a login screen. The session counts by its type, its state and
    /// its display, as an account's does.
    #[test]
    fn anyones_session_counts_by_its_type_its_state_and_its_display() {
        let rows: [(&str, &[Session<'_>], bool); 10] = [
            ("a person's", &[(1000, "x11", "active", ":0")], true),
            ("another person's", &[(1001, "x11", "active", ":0")], true),
            (
                "the second of two",
                &[(1000, "x11", "online", ":0"), (1001, "x11", "active", ":0")],
                true,
            ),
            ("no session", &[], false),
            (
                "on another display",
                &[(1000, "x11", "active", ":1")],
                false,
            ),
            (
                "not on the screen, a login screen beside it",
                &[(1000, "x11", "online", ":0"), (111, "x11", "active", ":1")],
                false,
            ),
            ("closing", &[(1000, "x11", "closing", ":0")], false),
            (
                "of another type",
                &[(1000, "wayland", "active", ":0")],
                false,
            ),
            ("of type tty", &[(1000, "tty", "active", ":0")], false),
            ("with no display", &[(1000, "x11", "active", "")], false),
        ];
        let anyone = |logind: &Logind| logind.has_session(None, ":0", Instant::now() + SOON);
        for (whose, sessions, has) in rows {
            assert_eq!(anyone(&Logind::with(sessions).0), Ok(has), "{whose}");
        }
        let greeter = Logind::that(|args| {
            Ok(match args {
                ["list-sessions", ..] => "   c1  111 lightdm seat0 1021 greeter tty7 no -\n",
                ["show-session", "c1"] => {
                    "Id=c1\nUser=111\nName=lightdm\nVTNr=7\nSeat=seat0\nDisplay=:0\nRemote=no\n\
                     Service=lightdm-greeter\nType=x11\nClass=greeter\nActive=yes\nState=active\n"
                }
                other => anyhow::bail!("unexpected loginctl {other:?}"),
            }
            .into())
        });
        assert_eq!(anyone(&greeter), Ok(true), "a login screen's");
        let why = anyone(&Logind::none()).unwrap_err();
        assert!(why.contains("loginctl is not installed"), "{why}");
    }

    /// The session's own `User` is read too, the whole of it, and not only the
    /// list it is in.
    #[test]
    fn a_session_named_for_the_account_says_the_same_of_itself() {
        for (user, has) in [("1000", true), ("1001", false), ("10001", false)] {
            let logind = Logind::that(move |args| {
                Ok(match args {
                    ["show-user", "1000"] => "UID=1000\nSessions=c1\n".into(),
                    _ => format!("Id=c1\nUser={user}\nDisplay=:0\nType=x11\nState=active\n"),
                })
            });
            assert_eq!(asked(&logind, ":0", SOON), Ok(has), "{user}");
        }
    }

    /// Each question reads anew: a session that came since the last one counts,
    /// and one that closed since does not.
    #[test]
    fn each_question_reads_anew() {
        for whose in [Some(1000), None] {
            let on = Arc::new(AtomicBool::new(false));
            let is = on.clone();
            let logind = Logind::that(move |args| {
                let state = if is.load(SeqCst) { "active" } else { "closing" };
                Ok(match args[0] {
                    "show-user" => "Sessions=c1\n".into(),
                    "list-sessions" => "c1 1000 u1000 seat0\n".into(),
                    _ => format!("User=1000\nDisplay=:0\nType=x11\nState={state}\n"),
                })
            });
            for there in [true, false, true, false] {
                on.store(there, SeqCst);
                let said = logind.has_session(whose, ":0", Instant::now() + SOON);
                assert_eq!(said, Ok(there), "{whose:?}");
            }
        }
    }

    /// A session that ended between the two reads is none, and the next one is
    /// still read.
    #[test]
    fn a_session_that_ended_since_is_passed_over() {
        let logind = Logind::that(|args| match args {
            ["show-user", "1000"] => Ok("UID=1000\nSessions=c1 c2\n".into()),
            ["show-session", "c2"] => Ok("User=1000\nDisplay=:0\nType=x11\nState=active\n".into()),
            _ => Err(anyhow::anyhow!("No session 'c1' known")),
        });
        assert_eq!(asked(&logind, ":0", SOON), Ok(true));
    }

    /// A session that logind names and that cannot be read is none, the
    /// account's or anyone's.
    #[test]
    fn a_session_that_cannot_be_read_is_none() {
        for whose in [Some(1000), None] {
            let logind = Logind::that(|args| match args[0] {
                "show-user" => Ok("Sessions=c1\n".into()),
                "list-sessions" => Ok("c1 1000 u1000 seat0\n".into()),
                _ => Err(anyhow::anyhow!("No session 'c1' known")),
            });
            let said = logind.has_session(whose, ":0", Instant::now() + SOON);
            assert_eq!(said, Ok(false), "{whose:?}");
        }
    }

    /// Without an answer it is not known, and never a yes or a no: a host with
    /// no logind, and one that does not answer.
    #[test]
    fn without_an_answer_it_is_not_known() {
        let why = asked(&Logind::none(), ":0", SOON).unwrap_err();
        assert!(why.contains("loginctl is not installed"), "{why}");
        let bus = "Failed to connect to bus: Connection refused";
        let logind = Logind::that(move |_| Err(anyhow::anyhow!(bus)));
        assert_eq!(asked(&logind, ":0", SOON), Err(bus.into()));
        let logind = Logind::that(|_| panic!("a read that ends with no answer"));
        let why = asked(&logind, ":0", SOON).unwrap_err();
        assert!(why.contains("a read that ends with no answer"), "{why}");
    }

    /// So it is where logind names a session and goes away before it is read.
    #[test]
    fn a_logind_that_goes_away_between_the_reads_is_not_known() {
        for whose in [Some(1000), None] {
            let gone = AtomicBool::new(false);
            let logind = Logind::that(move |args| match args[0] {
                _ if gone.swap(true, SeqCst) => Err(anyhow::anyhow!("Connection refused")),
                "show-user" => Ok("Sessions=c1\n".into()),
                _ => Ok("c1 1000 u1000 seat0\n".into()),
            });
            let said = logind.has_session(whose, ":0", Instant::now() + SOON);
            assert_eq!(said, Err("Connection refused".into()), "{whose:?}");
        }
    }

    /// A logind that hangs holds no caller past its time and one thread for
    /// all of them. Nothing is asked once the time is over, and logind is
    /// asked anew when it answers again.
    #[test]
    fn a_logind_that_hangs_holds_nobody_past_their_time() {
        let (answer, wait) = mpsc::channel::<()>();
        let (wait, asks) = (Mutex::new(wait), Arc::new(AtomicUsize::new(0)));
        let count = asks.clone();
        let logind = Logind::that(move |args| {
            count.fetch_add(1, SeqCst);
            let _ = wait.lock().unwrap().recv();
            Ok(match args {
                ["show-user", _] => "Sessions=c1\n",
                _ => "User=1000\nDisplay=:0\nType=x11\nState=active\n",
            }
            .into())
        });
        const TIME: Duration = Duration::from_millis(200);
        for _ in 0..3 {
            let began = Instant::now();
            let why = asked(&logind, ":0", TIME).unwrap_err();
            assert!(why.contains("in time"), "{why}");
            let took = began.elapsed();
            assert!(took >= TIME - Duration::from_millis(20), "{took:?}");
            assert!(took < TIME + Duration::from_secs(1), "{took:?}");
        }
        assert_eq!(asks.load(SeqCst), 1, "one read runs at a time");
        drop(answer);
        assert_eq!(asked(&logind, ":0", SOON), Ok(true));
        let before = asks.load(SeqCst);
        assert!(asked(&logind, ":0", Duration::ZERO).is_err());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(asks.load(SeqCst), before, "asked after its time");
    }
}
