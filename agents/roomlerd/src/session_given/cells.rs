// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5345 — the cells of [`super`]: what the device's list of live sessions says
//! of a session that was given nothing yet, and what ends it. The pump's and the
//! joiners' are in `media_share/notice_tests.rs`, the input's in
//! `input/arbiter.rs`.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::DesktopBrief;

use super::{AT_MOST, acts, asks_first, moves, note, reaches_the_computer};
use crate::input::{Button, InputMsg, TouchPhase, WheelMode};
use crate::rc_sessions::{AskingMark, RcSessionRegistry};
use crate::session_telemetry::{self, SessionCounters};

thread_local! {
    /// Whether the desktop asks first, as a test has it on its own thread. The
    /// real answer hangs on the desktop and the home folder the tests run in.
    pub(crate) static ASKS_HERE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

thread_local! {
    /// Whether an X client's moves move the pointer on the screen, the same way.
    pub(crate) static X_MOVES_HERE: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// [`X_MOVES_HERE`] until this drops.
#[must_use]
pub(crate) fn x_clients_here_move_the_pointer(they_do: bool) -> Desktop {
    X_MOVES_HERE.with(|here| here.set(Some(they_do)));
    Desktop
}

/// [`ASKS_HERE`] and [`X_MOVES_HERE`] until this drops.
pub(crate) struct Desktop;

#[must_use]
pub(crate) fn the_desktop_here_asks_first(asks: bool) -> Desktop {
    ASKS_HERE.with(|here| here.set(Some(asks)));
    Desktop
}

impl Drop for Desktop {
    fn drop(&mut self) {
        ASKS_HERE.with(|here| here.set(None));
        X_MOVES_HERE.with(|here| here.set(None));
    }
}

fn listed(reg: &RcSessionRegistry, session: ObjectId) {
    let (kill, _) = tokio::sync::mpsc::channel(1);
    reg.insert(
        session,
        "viewer".into(),
        "VIEW | INPUT".into(),
        String::new(),
        kill,
    );
}

/// A device whose desktop asks first, and one session on its list.
fn one_listed() -> (Desktop, RcSessionRegistry, ObjectId) {
    let desktop = the_desktop_here_asks_first(true);
    let (reg, session) = (RcSessionRegistry::new(), ObjectId::new());
    listed(&reg, session);
    (desktop, reg, session)
}

/// What the only row says.
fn nothing_yet(reg: &RcSessionRegistry) -> bool {
    let rows = reg.list();
    assert_eq!(rows.len(), 1);
    rows[0].nothing_yet
}

/// Where the desktop asks the person at the screen first, a session is on the
/// list as given nothing until something is. Everywhere else its row is the one
/// it always was, and says nothing of it on the wire.
#[test]
fn a_session_is_listed_as_given_nothing_only_where_the_desktop_asks_first() {
    for asks in [true, false] {
        let _desktop = the_desktop_here_asks_first(asks);
        let (reg, session) = (RcSessionRegistry::new(), ObjectId::new());
        listed(&reg, session);
        assert_eq!(nothing_yet(&reg), asks);
        let row = serde_json::to_value(&reg.list()[0]).unwrap();
        assert_eq!(row.get("nothing_yet").is_some(), asks, "{row}");
        assert!(row.get("asking").is_none(), "it is not asking: {row}");
    }
}

/// Each thing that can be given ends it at once and for good: the session's row
/// does not go back, neither with a re-announce nor when a recording is over.
#[test]
fn whatever_is_given_ends_it_for_good() {
    type Gives = fn(&RcSessionRegistry, ObjectId, &SessionCounters);
    let gives: [(&str, Gives); 4] = [
        ("a picture, a sound, input", |_, session, _| {
            note(session, "a picture");
        }),
        ("a file", |_, _, counters| counters.note_transfer()),
        ("clipboard content that leaves", |_, _, counters| {
            counters.clipboard_from_host.add(3)
        }),
        ("a recording", |reg, session, _| {
            assert!(reg.set_recording(&session, true));
        }),
    ];
    for (what, give) in gives {
        let (_desktop, reg, session) = one_listed();
        assert!(nothing_yet(&reg), "{what}: before it");
        give(&reg, session, &session_telemetry::counters(session));
        assert!(!nothing_yet(&reg), "{what}");
        reg.set_recording(&session, false);
        listed(&reg, session);
        assert!(!nothing_yet(&reg), "{what}: and it stays so");
        session_telemetry::forget(session);
    }
}

/// What a page does by itself at every connect gives its viewer nothing: it
/// copies its own clipboard over, sends a heartbeat, asks for a key frame.
#[test]
fn what_a_page_does_by_itself_gives_nothing() {
    let (_desktop, reg, session) = one_listed();
    let counters = session_telemetry::counters(session);
    counters.clipboard_to_host.add(12);
    counters.note_input_seen();
    counters.note_input();
    counters.note_keyframe();
    assert!(nothing_yet(&reg));
    session_telemetry::forget(session);
}

/// Something can be given before the session is on the list: a viewer who joins
/// a pump that runs is on it before the answer to their offer is out.
#[test]
fn what_was_given_before_the_listing_counts() {
    let _desktop = the_desktop_here_asks_first(true);
    let (reg, session) = (RcSessionRegistry::new(), ObjectId::new());
    note(session, "a picture");
    listed(&reg, session);
    assert!(!nothing_yet(&reg));
    session_telemetry::forget(session);
}

/// A second offer builds a second peer for the session. The first one takes the
/// counters with it as it goes, after the session was announced again, and the new
/// pump makes new ones, in which nothing is noted. A viewer who had the picture
/// must not read as given nothing then, so a session that is announced again never
/// does.
#[test]
fn a_session_offered_again_never_reads_as_given_nothing() {
    let (_desktop, reg, session) = one_listed();
    assert!(nothing_yet(&reg), "its first offer");
    note(session, "a picture");
    listed(&reg, session);
    session_telemetry::forget(session);
    session_telemetry::counters(session).note_input_seen();
    assert!(!super::anything(&session), "the new counters know nothing");
    assert!(!nothing_yet(&reg));
    session_telemetry::forget(session);
}

/// Nothing is heard: after the bound the banner is there all the same. A
/// re-announce does not start it again, and `asking` has its own end.
#[test]
fn a_session_nothing_is_heard_of_is_given_nothing_for_so_long_at_most() {
    let (_desktop, reg, session) = one_listed();
    let registered = reg.registered_at(&session).expect("listed");
    let says = |after: Duration| {
        let row = &reg.list_at(registered + after)[0];
        (row.nothing_yet, row.asking)
    };
    let just_before = AT_MOST.saturating_sub(Duration::from_millis(1));
    assert_eq!(says(just_before), (true, false));
    assert_eq!(says(AT_MOST), (false, false));
    listed(&reg, session);
    assert_eq!(says(AT_MOST), (false, false), "announced again");
    let dialog = AskingMark::new(session);
    assert_eq!(says(AT_MOST), (false, true), "the dialog is up");
    drop(dialog);
    assert_eq!(says(AT_MOST), (false, false));
    session_telemetry::forget(session);
}

/// The session's peer is gone, and what was counted for it with it, while its
/// row still stands: nothing is known of it, so the banner is there.
#[test]
fn a_row_whose_counters_are_gone_reads_as_given() {
    let (_desktop, reg, session) = one_listed();
    assert!(nothing_yet(&reg));
    session_telemetry::forget(session);
    assert!(!nothing_yet(&reg));
    assert!(super::anything(&session));
    assert!(
        session_telemetry::peek(session).is_none(),
        "asking makes none"
    );
}

/// The list is read by two at once while the first picture goes out. Whoever
/// reads it once the picture was handed over reads that something was given.
#[test]
fn no_reader_finds_nothing_given_once_the_picture_was_handed_over() {
    let _desktop = the_desktop_here_asks_first(true);
    let mut read_before = 0;
    for _ in 0..500 {
        let (reg, session) = (RcSessionRegistry::new(), ObjectId::new());
        listed(&reg, session);
        let (handed_over, looks) = (AtomicBool::new(false), AtomicU32::new(0));
        let reader = || {
            let mut before = 0;
            loop {
                let after = handed_over.load(Ordering::Acquire);
                let nothing = nothing_yet(&reg);
                assert!(!(after && nothing), "a picture, and nothing given");
                before += u32::from(nothing);
                looks.fetch_add(1, Ordering::Relaxed);
                if after {
                    return before;
                }
            }
        };
        read_before += std::thread::scope(|s| {
            let readers = [s.spawn(reader), s.spawn(reader)];
            // Both are reading.
            while looks.load(Ordering::Relaxed) < 4 {
                std::thread::yield_now();
            }
            // As the pump does it: it says so, and then sends.
            note(session, "a picture");
            handed_over.store(true, Ordering::Release);
            readers
                .map(|r| r.join().expect("a reader"))
                .iter()
                .sum::<u32>()
        });
        session_telemetry::forget(session);
    }
    // The other half of the race was read too, or the rounds prove nothing.
    assert!(read_before > 0, "no reader was ever ahead of the picture");
}

/// Who asks first: the portal alone, without a stored permission. A stored one is
/// not looked for where nothing asks anyway.
#[test]
fn only_a_planned_portal_without_a_stored_permission_asks_first() {
    let desktop = |arm: &str| DesktopBrief {
        session: "user".into(),
        kind: "wayland".into(),
        desktop: Some("KDE".into()),
        capture_arm: arm.into(),
        input_reach: "full".into(),
    };
    assert!(asks_first(Some(&desktop("portal")), || false));
    assert!(!asks_first(Some(&desktop("portal")), || true), "stored");
    for arm in ["mutter", "drm", "x11", "none", "", "of a later build"] {
        assert!(
            !asks_first(Some(&desktop(arm)), || panic!("{arm}: it looks")),
            "{arm}"
        );
    }
    assert!(
        !asks_first(None, || panic!("no brief yet, or not Linux")),
        "nothing is known of the desktop"
    );
}

/// What of the input uses the computer, and what only moves the pointer.
#[test]
fn a_press_acts_a_release_does_not_and_a_move_only_moves() {
    let (x, y, mon) = (0.5, 0.5, 0);
    let btn = Button::Left;
    let key = |down| InputMsg::Key {
        code: 0x04,
        down,
        mods: 0,
    };
    let button = |down| InputMsg::MouseButton {
        btn,
        down,
        x,
        y,
        mon,
    };
    let finger = |phase| InputMsg::Touch {
        id: 1,
        phase,
        x,
        y,
        mon,
    };
    for msg in [
        key(true),
        button(true),
        InputMsg::MousePress { btn },
        InputMsg::MouseWheel {
            dx: 0.0,
            dy: 1.0,
            mode: WheelMode::Line,
        },
        InputMsg::KeyText { text: "a".into() },
        InputMsg::Sas,
        finger(TouchPhase::Start),
        finger(TouchPhase::Move),
    ] {
        assert!(acts(&msg) && !moves(&msg), "{msg:?}");
    }
    for msg in [
        InputMsg::MouseMove { x, y, mon },
        InputMsg::MouseRel { dx: 1, dy: 0 },
    ] {
        assert!(!acts(&msg) && moves(&msg), "{msg:?}");
    }
    for msg in [
        key(false),
        button(false),
        InputMsg::MouseRelease { btn },
        finger(TouchPhase::End),
        finger(TouchPhase::Cancel),
        InputMsg::Heartbeat { seq: 1, ts_ms: 1 },
    ] {
        assert!(!acts(&msg) && !moves(&msg), "{msg:?}");
    }
}

/// The control channel's messages that ask for something of this computer or change
/// something on it. A setting of the picture or a report do not, and neither does what
/// the page sends by itself at every connect: the stored display match is noted
/// where the screen's size is switched, once nothing refuses it.
#[test]
fn a_viewer_who_opens_an_app_reaches_the_computer_and_a_page_that_connects_does_not() {
    for message in [
        "rc:apps.list",
        "rc:logs-fetch",
        "rc:apps.focus",
        "rc:apps.launch",
        "rc:layout.set",
        "rc:keep-busy.set",
    ] {
        assert!(reaches_the_computer(message), "{message}");
    }
    let display_match = include_str!("../display_match.rs");
    let decides = &display_match[display_match.find("fn decide_request(").expect("it")..];
    let at = |text: &str| decides.find(text).unwrap_or_else(|| panic!("{text}"));
    let (refused, noted, switched) = (
        at("return Answer::Refused(r);"),
        at("session_given::note(session, "),
        at("match apply_for("),
    );
    assert!(refused < noted && noted < switched);
    for message in [
        "rc:display-match",
        "rc:priority",
        "rc:viewer-hz",
        "rc:quality",
        "rc:resolution",
        "rc:keyframe",
        "rc:decodestat",
        "rc:keep-busy.get",
        "rc:clock",
    ] {
        assert!(!reaches_the_computer(message), "{message}");
    }
}

/// The bound has to outlast the longest way from the listing to the word that the
/// dialog is up: the pump's peers find each other, a path that ranks last has its
/// time to move, the far end is read, the probe waits for the association and for
/// its channel, and then the open tells it waits. A longer step here needs a
/// longer [`AT_MOST`].
#[cfg(all(target_os = "linux", feature = "portal-capture"))]
#[test]
fn the_bound_outlasts_the_way_to_the_dialogs_word() {
    let peer = include_str!("../peer.rs");
    let detects = &peer[peer
        .find("async fn detect_constrained_transport(")
        .expect("the pump's read of its path")..];
    let detects = &detects[..detects.find("\n}").expect("its end")];
    assert_eq!(detects.matches("for _ in 0..30 {").count(), 1, "30 looks");
    assert_eq!(
        detects.matches("sleep(Duration::from_millis(100))").count(),
        1,
        "100 ms apart"
    );
    let nominated = Duration::from_millis(30 * 100);
    let way = nominated
        + crate::carrier_rank::OPENING_WAIT
        + crate::session_carrier::REMOTE_READ_BUDGET
        + crate::media_probe::NO_ASSOCIATION
        + crate::media_probe::NO_CHANNEL
        + crate::capture::portal::pending::TELL_AFTER;
    // What has no constant of its own (the probe's train, the settings read).
    let rest = Duration::from_secs(2);
    assert!(way + rest <= AT_MOST, "{way:?} and {rest:?}: {AT_MOST:?}");
}
