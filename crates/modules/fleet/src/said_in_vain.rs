// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5600 — what a device said of itself in vain, and the end of its connection for it.
//!
//! A device says most things once: its join, its relayed addresses, a changed capability.
//! While the database is away they are lost, and the device does not know, or is told
//! and does not ask again (a daemon up to 0.4.274 leaves a refused join alone until its
//! next connection). Until #5600 a longer outage ended every connection, since nobody
//! answered the device's pings, and the next connection said everything anew. A connection
//! that outlives the outage has to be ended for it, or the device stays out of its network.
//!
//! So each message whose loss nobody repairs within about a minute ([`Said::of`]) leaves a
//! mark when its handling met a database that is away
//! ([`away`](roomler_ai_services::dao::away)). Once the database answers again the
//! connection is ended, unless the device has said the same again with success by then.
//!
//! An end costs what lives on the connection, so it waits for that ([`ends_now`]).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::signaling::ClientMsg;
use roomler_core::AgentCtx;
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{debug, info};

use crate::FleetState;

/// What is lost for good when its handling meets a database that is away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Said {
    /// The hello: the row's version, capabilities and connection, and what the server
    /// reads to tell the device as it connects.
    Hello,
    Join,
    /// Its relayed addresses, said when they change.
    Addresses,
    /// Its public addresses. Most devices say them every 15 to 60 s, the others when they
    /// change.
    PublicAddresses,
    /// What it measured of its network, every 20 min.
    Measured,
    /// Its request for relay credentials, without which it does not measure again.
    Credentials,
    /// Changed capabilities on a heartbeat.
    Capabilities,
    ConfigStatus,
    KeyRotated,
    /// Its request for a relay to one peer: the pair waits for the answer as long as the
    /// connection lives.
    Relay,
    /// Its request for the ticket to a regional relay, asked once.
    Ticket,
}

impl Said {
    /// What `said` leaves when it is lost.
    pub(crate) fn of(said: &ClientMsg) -> Option<Said> {
        Some(match said {
            ClientMsg::AgentHeartbeat { caps: Some(_), .. } => Said::Capabilities,
            ClientMsg::ConfigStatus { .. } => Said::ConfigStatus,
            ClientMsg::KeyRotated { .. } => Said::KeyRotated,
            ClientMsg::OverlayJoin { .. } => Said::Join,
            ClientMsg::OverlayEndpoints { .. } => Said::Addresses,
            ClientMsg::OverlaySrflx { .. } => Said::PublicAddresses,
            ClientMsg::OverlayNetcheck { .. } => Said::Measured,
            ClientMsg::OverlayWarmRelayRequest {} => Said::Credentials,
            ClientMsg::OverlayRelayRequest { .. } => Said::Relay,
            ClientMsg::DerpTicketRequest {} => Said::Ticket,
            // Nothing: it is said again within a minute (a heartbeat, a session's
            // numbers) or kept in memory (the nearest relay); it is a row of an audit,
            // which a new connection does not say again; or it is a session's, a
            // tunnel's or a caller's own, who asks again.
            _ => return None,
        })
    }
}

/// What can wait for the device to say it again: no peer is cut off by its loss.
const UNHURRIED: [Said; 3] = [Said::PublicAddresses, Said::Measured, Said::Credentials];

/// How much later a connection is ended where only [`UNHURRIED`] things were lost: most
/// devices have said them again by then.
const UNHURRIED_LATER: Duration = Duration::from_secs(59);

/// How often a connection that waits for the end of what it carries is looked at.
const LOOK_AGAIN: Duration = Duration::from_secs(5);

/// How long a tunnel puts off the end where the device is out of its network: a forward
/// that is always open would keep it out for days, and dials again by itself.
const TUNNEL_WAITS: Duration = Duration::from_secs(5 * 60);

/// What one connection lost, and when it is ended for it.
pub(crate) struct InVain {
    /// `rc.said_in_vain_secs`: the least wait. Zero: nothing is ended.
    least: Duration,
    /// This connection's place between the least wait and the longest, 0 to 1: the devices
    /// of one outage do not come back in one second.
    place: f64,
    state: Mutex<State>,
    changed: Notify,
}

#[derive(Default)]
struct State {
    lost: Vec<Said>,
    /// Since when the database takes this device's heartbeats again.
    back: Option<Instant>,
    not_before: Option<Instant>,
}

impl InVain {
    pub(crate) fn new(least_secs: u64) -> Self {
        Self {
            least: Duration::from_secs(least_secs),
            place: rand::random(),
            state: Mutex::default(),
            changed: Notify::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A message was handled: what its loss leaves, whether it was a heartbeat (each of
    /// them is a write), and whether its handling met a database that is away.
    pub(crate) fn handled(&self, said: Option<Said>, heartbeat: bool, away: bool) {
        let mut state = self.state();
        // An answer about one peer is none about another.
        if away || said != Some(Said::Relay) {
            state.lost.retain(|lost| Some(*lost) != said);
        }
        if away {
            state.lost.extend(said);
            // Any message shows that it is away again.
            state.back = None;
        } else if heartbeat && state.back.is_none() {
            state.back = Some(Instant::now());
        }
        drop(state);
        self.changed.notify_one();
    }

    /// Not before `wait` is over, whatever was lost.
    pub(crate) fn not_for(&self, wait: Duration) {
        self.state().not_before = Some(Instant::now() + wait);
    }

    /// When the end is due, whatever puts it off.
    fn due_at(&self) -> Option<Instant> {
        let state = self.state();
        if state.lost.is_empty() || self.least.is_zero() {
            return None;
        }
        // 16 to 36 s by default.
        let mut wait = self.least + self.least.mul_f64(1.25 * self.place);
        if state.lost.iter().all(|lost| UNHURRIED.contains(lost)) {
            wait += UNHURRIED_LATER;
        }
        Some(state.back? + wait)
    }

    fn at(&self) -> Option<Instant> {
        let due = self.due_at()?;
        Some(self.state().not_before.map_or(due, |not| not.max(due)))
    }

    /// Whether the end goes before a tunnel: the join or the hello is lost, and the end
    /// has been due for [`TUNNEL_WAITS`] (less where the least wait is under 15 s, so
    /// that a test can wait for it).
    pub(crate) fn goes_before_a_tunnel(&self) -> bool {
        let out = |lost: &Said| matches!(lost, Said::Hello | Said::Join);
        let waits = TUNNEL_WAITS.min(20 * self.least);
        self.lost().iter().any(out) && self.due_at().is_some_and(|due| due.elapsed() >= waits)
    }

    /// Ends when the connection is due to be ended, and never while it is not.
    pub(crate) async fn due(&self) {
        loop {
            let at = self.at();
            tokio::select! {
                () = self.changed.notified() => {}
                () = async { tokio::time::sleep_until(at.unwrap_or_else(Instant::now)).await }, if at.is_some() => return,
            }
        }
    }

    /// For the log: for how long the database has taken this device's heartbeats.
    fn answers_for(&self) -> Option<Duration> {
        self.state().back.map(|back| back.elapsed())
    }

    /// For the log: what was lost.
    pub(crate) fn lost(&self) -> Vec<Said> {
        self.state().lost.clone()
    }
}

/// How long a device is left alone after the first end, the second in a row, and so on: a
/// database that comes and goes does not take its devices along.
const LEFT_ALONE: [Duration; 5] = [
    Duration::from_secs(5 * 60),
    Duration::from_secs(10 * 60),
    Duration::from_secs(20 * 60),
    Duration::from_secs(40 * 60),
    Duration::from_secs(60 * 60),
];
/// After this long without one, the next end is a first one again.
const FORGOTTEN: Duration = Duration::from_secs(2 * 60 * 60);
/// The most devices that are remembered. One more is not ended while there are as many.
const REMEMBERED: usize = 20_000;

/// The ends of this pod's connections, by device: they hold over its new connections.
#[derive(Default)]
pub struct Ends(Mutex<HashMap<ObjectId, (Instant, usize)>>);

impl Ends {
    /// Whether the device's connection may be ended now, which then counts. `Err` is how
    /// long it may not.
    pub(crate) fn may(&self, agent: ObjectId) -> Result<(), Duration> {
        let now = Instant::now();
        let mut ends = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        ends.retain(|_, (at, _)| now.duration_since(*at) < FORGOTTEN);
        let in_a_row = match ends.get(&agent) {
            Some((at, n)) => {
                let over = *at + LEFT_ALONE[(n - 1).min(LEFT_ALONE.len() - 1)];
                if now < over {
                    return Err(over - now);
                }
                n + 1
            }
            None if ends.len() >= REMEMBERED => return Err(LEFT_ALONE[0]),
            None => 1,
        };
        ends.insert(agent, (now, in_a_row));
        Ok(())
    }
}

/// Whether the connection that is due is ended now. Not while something lives on it that
/// would end with it, as far as this server sees it: a remote session (with its files and
/// its recording), a command, a tunnel ([`InVain::goes_before_a_tunnel`] is the one
/// limit). What the server keeps for the device's next connection does not count
/// (`rc.session_resume_secs`, `rc.tunnel_resume_secs`).
pub(crate) async fn ends_now(state: &FleetState, ctx: &AgentCtx, in_vain: &InVain) -> bool {
    let (agent, tunnels_kept) = (ctx.agent_id, ctx.tunnel.window.get() > 0);
    let mut lives = state.rc_hub.ends_with_the_connection(agent);
    if lives.is_none() && !in_vain.goes_before_a_tunnel() {
        let tunnel = state.hooks.a_tunnel_ends_with(agent, tunnels_kept).await;
        lives = tunnel.then_some("tunnel");
    }
    let lost = in_vain.lost();
    if let Some(what) = lives {
        debug!(agent_id = %agent, what, ?lost, "what the device said is lost, and something lives on its agent WS");
        in_vain.not_for(LOOK_AGAIN);
        return false;
    }
    if let Err(wait) = state.said_in_vain_ends.may(agent) {
        in_vain.not_for(wait);
        return false;
    }
    info!(agent_id = %agent, ?lost, answers_for = ?in_vain.answers_for(), "the agent WS is ended: the database was away as the device said this, and its next connection says it anew");
    true
}

#[cfg(test)]
#[path = "said_in_vain_tests.rs"]
mod tests;
