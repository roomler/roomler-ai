// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5345 — has a session been given anything of this computer yet?
//!
//! A session is on the device's list from the answer to its offer on. Its first
//! picture comes later: the peers find each other, the pump reads its path, the
//! capture opens. Where the desktop asks the person at the screen first, that is
//! as late as their answer. The list said "viewing" all that time, so the
//! companion's "Being viewed" banner came up with the desktop's own dialog, on it
//! where the desktop centres new windows (KDE), and went away 2 s later, when the
//! open told that it waits (`asking`, FR-93 P6h).
//!
//! So the list says what is true: such a session is `nothing_yet`
//! ([`tunnel_core::localapi::RcSessionInfo::nothing_yet`]).
//!
//! **Nobody has to end it.** It is no mark that somebody takes away again: the
//! list computes it as it is read, from what was noted here. What gives a session
//! something says so BEFORE it does ([`note`]), and it is never taken back. When
//! in doubt it was given something, and the banner is there: a session the daemon
//! keeps no count of ([`anything`]), one that records, and one that is on the
//! list for [`AT_MOST`].
//!
//! | What | Noted |
//! |---|---|
//! | the picture, on a shared pump | as its capture's first open returns, whatever it came to (`media_share::Pipeline::opened`), and as a viewer joins one that runs (`media_share::try_join`) |
//! | the picture, on the RTP track | as the pump's first open returns (`peer::tell_the_screen`) |
//! | input | at the first event that acts, or that moves the pointer on the screen, before it is injected (`input::arbiter::inject_all_of`) |
//! | sound | at the first packet |
//! | files | at the viewer's first message on their channel (`SessionCounters::note_transfer`) |
//! | clipboard | at the first content that LEAVES this computer (`SessionCounters::clipboard_from_host`). Not at the viewer's own, which its page copies over by itself at every connect |
//! | the list of the open apps, an app, the layout, keep busy, the daemon's log | as the viewer asks for it ([`reaches_the_computer`]) |
//! | the screen's size | right before it is switched (`display_match::decide_request`). Not as the page asks: it does by itself at every connect where the device says it can |
//! | a recording | as it is marked (`RcSessionRegistry::set_recording`) |
//!
//! Not noted: where the pointer is and how it looks. The cursor's channel says
//! that by itself from the connection on, so it would end `nothing_yet` at every
//! start, and it shows nothing of what is on the screen.

use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::DesktopBrief;

use crate::capture::CaptureArm;
use crate::input::{InputMsg, TouchPhase};
use crate::session_telemetry;

/// How long a session can be `nothing_yet`, whatever was noted: the bound for a
/// way to give it something that says nothing here. The banner is then there.
///
/// It has to outlast the longest way from the listing to the desktop's dialog,
/// and 2 s more, because an open tells that it waits only then
/// (`capture::portal::pending::TELL_AFTER`), and from there on `asking` keeps the
/// banner away. ⚠️ That way is about 13 s, summed in
/// `the_bound_outlasts_the_way_to_the_dialogs_word`: make a step of it longer and
/// this has to grow with it. Too short costs no more than the flash #5345 is
/// about, and only where a connection is that slow.
pub(crate) const AT_MOST: Duration = Duration::from_secs(15);

/// `session` is given something of this computer now, or something its viewer did
/// reaches it. Said before it happens, so nobody reads `nothing_yet` after it. The
/// first of a session says in the log what it was: with it the banner may come up,
/// so a banner that comes too early has its reason there.
pub(crate) fn note(session: ObjectId, what: &str) {
    if session_telemetry::counters(session).note_given() {
        tracing::info!(%session, what, "the session was given something of this computer");
    }
}

/// The one question: has `session` been given anything yet? A session with no
/// counters is one the daemon knows nothing of (its peer is gone): `true`.
pub(crate) fn anything(session: &ObjectId) -> bool {
    session_telemetry::peek(*session).is_none_or(|counters| counters.given_anything())
}

/// The session is on the list, and nothing was given to it so far as the daemon
/// knows: from here on [`anything`] has something to read.
pub(crate) fn counts_from_now(session: ObjectId) {
    let _ = session_telemetry::counters(session);
}

/// [`counts_from_now`], for a session that can be `nothing_yet`. Read here, once
/// and off the input's path: whether an X client's moves count in it ([`moves`]).
pub(crate) fn starts_with_nothing(session: ObjectId) {
    session_telemetry::counters(session).set_x_moves_count(an_x_client_moves_the_pointer());
}

/// [`note`], where the session may have ended meanwhile: an open can wait for
/// minutes. The peer took the counters along as it went, and nothing is given to
/// a viewer who is not there, so none are made again.
pub(crate) fn note_if_there(session: ObjectId, what: &str) {
    if session_telemetry::peek(session).is_some() {
        note(session, what);
    }
}

/// One event of `session`'s input is about to be injected. Asked first, so an
/// event that comes after the session's end leaves no counters behind.
pub(crate) fn note_input(session: Option<ObjectId>) {
    if let Some(session) = session.filter(|s| !anything(s)) {
        note(session, "input");
    }
}

/// Whether `msg` uses this computer whichever way it is injected: a press, the
/// wheel, text, a finger on the screen. A release only lets go of what a press
/// did, and a move is [`moves`]'s.
pub(crate) fn acts(msg: &InputMsg) -> bool {
    match msg {
        InputMsg::MouseButton { down, .. } | InputMsg::Key { down, .. } => *down,
        InputMsg::Touch { phase, .. } => matches!(phase, TouchPhase::Start | TouchPhase::Move),
        InputMsg::MousePress { .. }
        | InputMsg::MouseWheel { .. }
        | InputMsg::KeyText { .. }
        | InputMsg::Sas => true,
        InputMsg::MouseMove { .. }
        | InputMsg::MouseRel { .. }
        | InputMsg::MouseRelease { .. }
        | InputMsg::Heartbeat { .. } => false,
    }
}

/// Whether `msg` moves the pointer and nothing more. It counts where it moves the
/// pointer on the screen: through a portal's or mutter's route, and through what
/// injects it here where [`an_injectors_move_counts`] says so.
pub(crate) fn moves(msg: &InputMsg) -> bool {
    matches!(msg, InputMsg::MouseMove { .. } | InputMsg::MouseRel { .. })
}

/// Whether a move that an injector of this process makes for `session` moves the
/// pointer on the screen. uinput's does. An X client's XTest
/// ([`crate::input::InputInjector::is_an_x_client`]) does not.
///
/// ⚠️ That rests on Wayland: there such a move reaches Xwayland's own windows
/// alone, or none, and the pointer on the screen stays where it is. It holds
/// because a session is `nothing_yet` only where the desktop's portal is planned
/// ([`the_desktop_asks_first`]), which is a Wayland desktop. Counted, a hand that
/// rests on the mouse would bring the banner up over the dialog at nearly every
/// connect.
///
/// ⚠️ But for KWin 6.1 and later, where the person let roomlerd's X clients
/// through for good (Legacy X11 App Support): there it moves the real pointer. So
/// the session's start reads that setting ([`starts_with_nothing`]). Where KWin
/// asks the person each time, that question of its own says who is there.
pub(crate) fn an_injectors_move_counts(session: Option<ObjectId>, is_an_x_client: bool) -> bool {
    !is_an_x_client
        || session
            .and_then(session_telemetry::peek)
            .is_some_and(|counters| counters.x_moves_count())
}

fn an_x_client_moves_the_pointer() -> bool {
    #[cfg(test)]
    if let Some(here) = cells::X_MOVES_HERE.with(std::cell::Cell::get) {
        return here;
    }
    crate::input::reach::kwin_lets_our_xtest_through()
}

/// Whether this message on the control channel asks for something of this computer
/// or changes something the person at it meets: the titles of the open windows, a
/// window, their keyboard's layout, whether it goes idle, the daemon's log.
///
/// ⚠️ Only what a person asks for. What the page sends by itself as it connects
/// (the picture's settings, the stored `rc:display-match`) would end `nothing_yet`
/// at every start, before the dialog is up. The screen's size is noted where it is
/// switched.
pub(crate) fn reaches_the_computer(message: &str) -> bool {
    matches!(
        message,
        "rc:apps.list"
            | "rc:apps.focus"
            | "rc:apps.launch"
            | "rc:layout.set"
            | "rc:keep-busy.set"
            | "rc:logs-fetch"
    )
}

/// Whether a session that starts now begins with a question of the desktop's own:
/// the desktop brief plans the portal, the one arm that asks anybody
/// ([`CaptureArm::attended`]), and no permission of an earlier answer is stored.
/// Only such a session is ever `nothing_yet`. Elsewhere nothing asks, and the
/// banner is there from the session's start, as it always was.
///
/// With a stored permission too: its picture comes within a second, and the
/// banner, which the companion reads every 750 ms, would come after it.
pub(crate) fn the_desktop_asks_first() -> bool {
    #[cfg(test)]
    if let Some(here) = cells::ASKS_HERE.with(std::cell::Cell::get) {
        return here;
    }
    asks_first(
        crate::desktop_brief::current().as_ref(),
        a_permission_is_stored,
    )
}

/// [`the_desktop_asks_first`], with what it reads given. The stored permission
/// is looked for last, and only where the portal is planned.
fn asks_first(desktop: Option<&DesktopBrief>, stored: impl FnOnce() -> bool) -> bool {
    crate::rc_sessions::asking_marks_enabled()
        && desktop
            .and_then(|d| CaptureArm::from_wire(&d.capture_arm))
            .is_some_and(CaptureArm::attended)
        && !stored()
}

fn a_permission_is_stored() -> bool {
    #[cfg(all(target_os = "linux", feature = "portal-capture"))]
    {
        crate::capture::portal::screencast::TokenStore::any_stored()
    }
    #[cfg(not(all(target_os = "linux", feature = "portal-capture")))]
    {
        false
    }
}

#[cfg(test)]
#[path = "session_given/cells.rs"]
pub(crate) mod cells;
