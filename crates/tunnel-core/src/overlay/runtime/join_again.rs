// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5582 — a join that brought no netmap goes out again, on the same connection.
//!
//! The server refuses a join that it cannot complete, and many of the ends of its join say
//! nothing at all: up to 0.4.273 a database that is away is mostly such an end. Nothing
//! else brings the netmap then: the control connection is well, so nobody dials it anew,
//! and the device stays out of the network until that connection ends for another reason.
//!
//! The runtime owns this, because it is the one that sends joins, and because the answer
//! and a new connection (`OverlayEvent::Reattach`) reach it through one channel, in their
//! order. So nothing here can run into a new connection, and nothing outlives the old one:
//! a send that fails asks for nothing more.
//!
//! ⚠️ One join is open at a time. The server takes a device's frames one after the other,
//! so a join sent beside one that it still works on is only work, and on a database that is
//! away it holds up everything else the device says by another 30 s.

use roomler_ai_remote_control::signaling::OverlayJoinRefusal;
use tokio::time::Instant as Clock;
use tracing::error;

use super::*;
use crate::localapi::JoinRefusalStatus;

/// A wait in seconds: a random point between the two. Devices that were refused together
/// do not come back together.
type Wait = (u32, u32);

/// From a refusal to the next join, for the first refusal in a row, the second, and so on;
/// the last one from then on. It stays below the longest wait, since the server says itself
/// that the fault passes.
const AFTER_A_REFUSAL: &[Wait] = &[(5, 15), (10, 30), (20, 60), (60, 120)];

/// From a join to the next one, where nothing came. Longer: the server's database driver
/// alone waits 30 s, a loaded server takes its time with the lists, and nothing says that
/// this silence ever ends. An organisation that was archived is silent for good, and so is
/// the server to a device whose key another live device holds.
const AFTER_SILENCE: &[Wait] = &[(60, 90), (90, 180), SLOWEST];

pub(super) const SLOWEST: Wait = (150, 300);

/// From a join on, the time after which a person is told that nobody has answered it. An
/// answer takes well under a second, and the next join goes out no earlier for it.
pub(super) const SAID_AFTER: Duration = Duration::from_secs(15);

/// A silence, and a refusal too, can be for good, and the join goes out again all the same.
/// So the log has the first ones of each reason, and from then on one in this time.
const LOUD_ONES: u32 = 3;
pub(super) const LOUD_AGAIN: Duration = Duration::from_secs(3600);

/// What [`JoinRefusalStatus::reason`] says for a join that got no answer.
pub(super) const NO_ANSWER: &str = JoinRefusalStatus::NO_ANSWER;

pub(super) struct JoinAgain {
    /// `ROOMLERD_OVERLAY_JOIN_AGAIN=0`: no join goes out again by itself, as before #5582.
    on: bool,
    /// Joins of this connection that nothing has answered yet.
    open: u32,
    /// Joins in a row that brought no netmap, on this connection.
    tries: usize,
    /// When the next one goes out: after a refusal, or because nothing came.
    at: Option<Clock>,
    /// When a join that is out is said to have no answer: only while one is out, so nothing
    /// wakes the runtime of a device that has its netmap.
    say_at: Option<Clock>,
    /// When the last join went out, for a person's clock.
    out_unix: i64,
    /// What `roomler status` says, until a netmap comes.
    trouble: Option<JoinRefusalStatus>,
    /// By reason, since the last netmap: how often, and when the log last had it. Each has
    /// its own count, so two that take turns are not loud for ever. A new connection does
    /// not clear it, or a connection that comes and goes would be.
    times: HashMap<String, (u32, Clock)>,
}

impl JoinAgain {
    pub(super) fn from_env() -> Self {
        Self {
            on: crate::env::flag("OVERLAY_JOIN_AGAIN", true),
            open: 0,
            tries: 0,
            at: None,
            say_at: None,
            out_unix: 0,
            trouble: None,
            times: HashMap::new(),
        }
    }

    /// Counts one more of `reason`: how many that makes, and whether the log has it at the
    /// level that is read.
    fn once_more(&mut self, reason: &str) -> (u32, bool) {
        let now = Clock::now();
        let (times, last) = self.times.entry(reason.to_string()).or_insert((0, now));
        *times += 1;
        let loud = *times <= LOUD_ONES || now.duration_since(*last) >= LOUD_AGAIN;
        if loud {
            *last = now;
        }
        (*times, loud)
    }

    /// A join was handed to the connection, or the connection was gone (`went_out` is
    /// false): then the next one brings the join with it, and nothing is asked for here.
    pub(super) fn sent(&mut self, went_out: bool) {
        if went_out {
            self.open += 1;
            self.out_unix = unix_now();
            self.say_at = self.on.then(|| Clock::now() + SAID_AFTER);
            self.next(nth(AFTER_SILENCE, self.tries));
        } else {
            self.open = 0;
            self.at = None;
            self.say_at = None;
        }
    }

    /// Another connection, or a netmap: the count starts anew. What was wrong on the last
    /// connection is still said until a netmap comes.
    pub(super) fn connected_anew(&mut self) {
        self.open = 0;
        self.tries = 0;
        self.at = None;
        self.say_at = None;
    }

    pub(super) fn refused(&mut self, reason: OverlayJoinRefusal, detail: String) {
        self.trouble = Some(JoinRefusalStatus {
            reason: wire_word(reason),
            detail,
            at_unix: unix_now(),
            retryable: reason.is_retryable(),
            next_try_unix: None,
        });
        self.open = self.open.saturating_sub(1);
        if self.open > 0 {
            // A later join is out, and its answer is still to come.
            return;
        }
        self.say_at = None;
        let wait = match reason {
            _ if !reason.is_retryable() => None,
            // A server up to 0.4.273 says this for a plain fault of its database too; a
            // newer one only for a record that somebody has to repair. So it is tried
            // again, and seldom.
            OverlayJoinRefusal::NetworkUnavailable => Some(SLOWEST),
            _ => Some(nth(AFTER_A_REFUSAL, self.tries)),
        };
        self.tries += 1;
        match wait {
            Some(wait) => self.next(wait),
            None => self.at = None,
        }
    }

    /// The time of the next join has come. One that is still open got no answer.
    fn is_due(&mut self) {
        self.at = None;
        self.say_at = None;
        if self.open > 0 {
            self.open = 0;
            self.tries += 1;
            self.has_no_answer();
        }
    }

    /// The join that is out has no answer. It may still come, and then this is over.
    pub(super) fn has_no_answer(&mut self) {
        self.say_at = None;
        self.trouble = Some(JoinRefusalStatus {
            reason: NO_ANSWER.to_string(),
            detail: "the server has not answered this device's request to join the network"
                .to_string(),
            at_unix: self.out_unix,
            retryable: true,
            next_try_unix: None,
        });
    }

    /// Whether the next join is due, and not only the word that the last one has no answer.
    fn is_time(&self) -> bool {
        self.at.is_some_and(|at| at <= Clock::now())
    }

    fn next(&mut self, (from, to): Wait) {
        self.at = self.on.then(|| {
            let range = f64::from(to - from);
            let wait = f64::from(from) + range * rand::random::<f64>();
            Clock::now() + Duration::from_secs_f64(wait)
        });
    }

    /// Ends when there is something to do ([`OverlayRuntime::join_due`]), and never while
    /// there is nothing. It holds nothing of this, so an arm of the loop's `select!` can
    /// have it.
    pub(super) fn due(&self) -> impl Future<Output = ()> + Send + use<> {
        let at = self.say_at.into_iter().chain(self.at).min();
        async move {
            match at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        }
    }

    /// What a person is told, with the time of the next try.
    pub(super) fn told(&self) -> Option<JoinRefusalStatus> {
        let mut told = self.trouble.clone()?;
        told.next_try_unix = self.at.map(|at| {
            let wait = at.saturating_duration_since(Clock::now());
            unix_now() + wait.as_secs_f64().ceil() as i64
        });
        Some(told)
    }
}

impl OverlayRuntime {
    /// Sends this node's join. `false`: the connection is gone.
    pub(super) async fn send_join(&mut self, endpoints: &[String]) -> bool {
        let join = self.make_join(endpoints.to_vec());
        let went_out = self.outbound.send(join).await.is_ok();
        self.join_went_out(went_out);
        went_out
    }

    /// A join was sent: every one is, whatever it was for.
    pub(super) fn join_went_out(&mut self, went_out: bool) {
        self.join_again.sent(went_out);
        self.tell_join();
    }

    /// A new connection is there, and the joins of the last one are over.
    pub(super) fn join_anew(&mut self) {
        self.join_again.connected_anew();
        self.tell_join();
    }

    /// A full netmap came: this node is in the network.
    pub(super) fn join_answered(&mut self) {
        let (tries, was) = (self.join_again.tries, self.join_again.trouble.take());
        self.join_again.connected_anew();
        let in_the_log = !std::mem::take(&mut self.join_again.times).is_empty();
        let Some(was) = was else { return };
        // Its end is in the log where its begin is: an answer that was only slow is not.
        if in_the_log {
            info!(tries, reason = %was.reason, "overlay: the server took the join; it did not before");
        }
        self.tell_join();
    }

    pub(super) fn join_refused(&mut self, reason: OverlayJoinRefusal, detail: String) {
        let (times, loud) = self.join_again.once_more(&wire_word(reason));
        let retryable = reason.is_retryable();
        self.join_again.refused(reason, detail.clone());
        let again_in_secs = self.join_again.secs();
        if loud {
            // ERROR: before the server said this at all, the same situation was a wait for
            // a netmap without an end, which looks like a slow server (FR-47).
            error!(
                ?reason,
                %detail,
                retryable,
                times,
                again_in_secs,
                "overlay: the server REFUSED our join — until it takes one, this node is not \
                 in the mesh for its peers"
            );
        } else {
            debug!(?reason, %detail, times, again_in_secs, "overlay: the server REFUSED our join");
        }
        self.tell_join();
    }

    /// Something is due. `true`: the next join, and the caller sends it.
    pub(super) fn join_due(&mut self) -> bool {
        if self.outbound.is_closed() {
            // Nobody can answer on it. The next connection brings its own join.
            self.join_again.sent(false);
            self.tell_join();
            return false;
        }
        if !self.join_again.is_time() {
            self.join_again.has_no_answer();
            self.tell_join();
            return false;
        }
        let no_answer = self.join_again.open > 0;
        self.join_again.is_due();
        if !no_answer {
            // The refusal said when.
            debug!("overlay: the join goes out again");
            return true;
        }
        let (times, loud) = self.join_again.once_more(NO_ANSWER);
        if loud {
            warn!(
                times,
                "overlay: the server has not answered our join; it goes out again"
            );
        } else {
            debug!(times, "overlay: the server has not answered our join");
        }
        true
    }

    /// `roomler status` reads the view, which has nothing in it before the first netmap.
    fn tell_join(&self) {
        let Some(view) = &self.peer_view else { return };
        let told = self.join_again.told();
        view.send_if_modified(|view| {
            let other = view.join_refusal != told;
            view.join_refusal = told;
            other
        });
    }
}

impl JoinAgain {
    /// For the log: how long until the next one.
    fn secs(&self) -> Option<u64> {
        let wait = self.at?.saturating_duration_since(Clock::now());
        Some(wait.as_secs())
    }
}

/// The `n`th wait of `waits`, or its last.
fn nth(waits: &[Wait], n: usize) -> Wait {
    waits[n.min(waits.len() - 1)]
}

/// The reason as the wire spells it.
fn wire_word(reason: OverlayJoinRefusal) -> String {
    let word = serde_json::to_value(reason).ok();
    let word = word.and_then(|v| v.as_str().map(str::to_string));
    // One that does not serialise is not worth losing the detail over.
    word.unwrap_or_else(|| "unknown".to_string())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
