// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5337, #5345 — a notice belongs to the SESSION that sees the picture, not to
//! the session whose pump makes it.
//!
//! Sessions of one profile share a pump (`media_share`). What its capture finds
//! out holds for each of them, so the shared pipeline tells every session on it,
//! the one that runs the pump and the ones that joined, through what this module
//! keeps per session:
//!
//! - whether the desktop's own dialog still asks the person at the screen
//!   (`asking` in the device's list of live sessions, FR-93 P6h): the "Being
//!   viewed" banner stays away until it is answered;
//! - how far the session's input reaches (`rc:input-reach`, FR-93 P1), and what
//!   its viewer was told of it last, so nobody is told the same twice;
//! - its own notice on the screen (FR-93 P6g).
//!
//! Both data-channel dispatchers in `peer.rs` make a session's
//! [`SessionNotices`] before it joins a pipeline or owns one, and hold it for as
//! long as its media task runs. So it outlives each pipeline the session is on:
//! a session that takes the pump over knows what it was told before.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::Duration;

use bson::oid::ObjectId;
use tracing::{debug, warn};
use webrtc::data_channel::RTCDataChannel;

use crate::capture::CaptureArm;
use crate::input::reach::{InputReach, Reach};
use crate::rc_sessions::{AskingMark, RcSessionRegistry};

type ControlDc = Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>;

/// The sessions whose media task runs. Weak: only the dispatcher keeps one.
///
/// ⚠️ Lock order: a pipeline's lock, then this one, then a session's [`Told`],
/// then the list of the `asking` marks. The map of the sessions' facts
/// (`media_pair_memory::PairFacts`) is taken under a pipeline's lock too, and
/// nothing is taken under it. Nothing here waits, sends or asks the
/// desktop while it holds one of them. The one thing it starts under a `Told` is
/// the task that sends an answer, so that a newer answer finds it to stop.
static LIVE: LazyLock<Mutex<HashMap<ObjectId, Weak<State>>>> = LazyLock::new(Mutex::default);

/// One session's notices, held by its dispatcher. Its drop is the end of the
/// session's media task: no `asking` mark of it stays behind, and nothing is
/// told any more.
pub struct SessionNotices(Arc<State>);

struct State {
    session: ObjectId,
    control_dc: ControlDc,
    /// Puts up the notice at the screen (`peer::tell_the_screen`), which goes
    /// with the session.
    screen: Box<dyn Fn(CaptureArm) + Send + Sync>,
    /// How long an answer is sent again until the control channel takes it.
    sends_for: Duration,
    told: Mutex<Told>,
}

#[derive(Default)]
struct Told {
    /// The desktop's dialog asks, and this session sees nothing yet.
    asking: Option<AskingMark>,
    /// The last answer its viewer was told, or is being told.
    reach: Option<InputReach>,
    /// The sender of that answer: it retries until the control channel opens.
    sending: Option<tokio::task::AbortHandle>,
    ended: bool,
}

impl State {
    fn told(&self) -> MutexGuard<'_, Told> {
        self.told.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl SessionNotices {
    pub fn start(
        session: ObjectId,
        control_dc: &ControlDc,
        rc_sessions: &RcSessionRegistry,
    ) -> Self {
        let rc_sessions = rc_sessions.clone();
        Self::with_screen(session, control_dc, move |arm| {
            crate::peer::tell_the_screen(session, Some(arm), &rc_sessions);
        })
    }

    /// [`Self::start`], with what puts the notice up at the screen given.
    pub(crate) fn with_screen(
        session: ObjectId,
        control_dc: &ControlDc,
        screen: impl Fn(CaptureArm) + Send + Sync + 'static,
    ) -> Self {
        Self::that_sends_for(Duration::from_secs(30), session, control_dc, screen)
    }

    /// [`Self::with_screen`], with the time an answer is sent for given.
    pub(crate) fn that_sends_for(
        sends_for: Duration,
        session: ObjectId,
        control_dc: &ControlDc,
        screen: impl Fn(CaptureArm) + Send + Sync + 'static,
    ) -> Self {
        let state = Arc::new(State {
            session,
            control_dc: control_dc.clone(),
            screen: Box::new(screen),
            sends_for,
            told: Mutex::default(),
        });
        live().insert(session, Arc::downgrade(&state));
        Self(state)
    }
}

impl Drop for SessionNotices {
    fn drop(&mut self) {
        let mine = Arc::downgrade(&self.0);
        let mut sessions = live();
        if sessions
            .get(&self.0.session)
            .is_some_and(|s| s.ptr_eq(&mine))
        {
            sessions.remove(&self.0.session);
        }
        drop(sessions);
        let mut told = self.0.told();
        // Somebody may have looked this session up a moment ago: what they tell
        // it from now on is dropped.
        told.ended = true;
        told.asking = None;
        if let Some(sending) = told.sending.take() {
            sending.abort();
        }
    }
}

fn live() -> MutexGuard<'static, HashMap<ObjectId, Weak<State>>> {
    LIVE.lock().unwrap_or_else(|p| p.into_inner())
}

fn of(session: ObjectId) -> Option<Arc<State>> {
    live().get(&session)?.upgrade()
}

/// The desktop's own dialog asks the person at the screen (`true`), or whatever
/// `session` waited for is over. Its row in the device's list says so at once.
///
/// The pipeline calls this under its own lock, so no join can mark a session
/// after the picture that ends the dialog: whichever takes the lock first, the
/// mark goes with that picture. It is a count in memory, and waits for nothing.
pub(crate) fn asking(session: ObjectId, asks: bool) {
    let Some(state) = of(session) else {
        return;
    };
    let mut told = state.told();
    if !asks || told.ended {
        told.asking = None;
    } else if told.asking.is_none() {
        told.asking = Some(AskingMark::new(session));
    }
}

/// `session` sees a picture that `arm` captures. The DRM arm reads the screen
/// below the compositor, which then shows no sign of it, so the daemon says it at
/// the screen. Every other arm has the compositor's own sign, or none is due
/// (macOS and Windows have no arm at all).
pub(crate) fn sees_a_picture_of(session: ObjectId, arm: Option<CaptureArm>) {
    if let Some(arm @ CaptureArm::Drm) = arm
        && let Some(state) = of(session)
    {
        (state.screen)(arm);
    }
}

/// How far `session`'s input reaches. Its viewer is told once, and again only
/// with another answer. One that reaches everything is told nothing: a page of
/// today shows whatever it is told here as a warning. An older answer that is
/// still on its way then does not go out, and so was not told.
pub(crate) fn input_reaches(session: ObjectId, reach: &InputReach) {
    let Some(state) = of(session) else {
        return;
    };
    let mut told = state.told();
    if reach.reach == Reach::Full {
        if let Some(older) = told.sending.take_if(|older| !older.is_finished()) {
            older.abort();
            told.reach = None;
        }
        drop(told);
        debug!(%session, reason = %reach.reason, "input: this session's input reaches the whole desktop");
        return;
    }
    if told.ended || told.reach.as_ref() == Some(reach) {
        return;
    }
    told.reach = Some(reach.clone());
    let sending = tokio::spawn(send(
        Arc::downgrade(&state),
        state.control_dc.clone(),
        state.sends_for,
        reach.clone(),
    ));
    // An older answer still on its way would come after this one.
    if let Some(older) = told.sending.replace(sending.abort_handle()) {
        older.abort();
    }
    drop(told);
    warn!(
        session_id = %session,
        reach = reach.reach.wire(),
        reason = %reach.reason,
        "input: this session's input will not reach the whole desktop; telling the controller"
    );
}

/// Sends the session's viewer this answer, again until the control channel
/// takes it, for `sends_for` at the most.
async fn send(session: Weak<State>, control_dc: ControlDc, sends_for: Duration, reach: InputReach) {
    let sent = crate::peer::send_control_notice(
        &control_dc,
        &crate::input::reach::payload(&reach),
        Duration::from_millis(500),
        sends_for,
        Duration::from_secs(2),
    )
    .await;
    if sent {
        return;
    }
    // Not told after all: the next pipeline this session is on may.
    if let Some(state) = session.upgrade() {
        warn!(session_id = %state.session, "input-reach notice never reached the controller");
        let mut told = state.told();
        if told.reach.as_ref() == Some(&reach) {
            told.reach = None;
        }
    }
}
