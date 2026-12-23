// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-168 Part A — `roomler update push`, the CLI leg of the existing update
//! push, and the record both roads leave.
//!
//! The root CLI asks its own daemon over the system socket, and the daemon
//! asks here over its own control socket (`rc:update.request`), so the CLI
//! holds no user credential. This is `roomler exec`'s shape
//! ([`crate::socket`]'s `handle_agent_exec_request`): the principal is the
//! origin device's owner, read from its live row, and a flag on the origin
//! ([`CliOrigin::update_push`]) blesses it, as `can_originate` blesses an
//! exec origin.
//!
//! ## The gates, in order
//!
//! 1. `rc.update_request`, off by default: `disabled`, and no row.
//! 2. The rate: one request per origin per 60 s, charged to every request
//!    the switch admits, before anything in it is read. The key is the
//!    origin device, which its socket authenticated, so the refusal is
//!    attributable. Every inbound frame is a task of its own, so a refused
//!    one writes its `rate_limited` row only when it is the origin's first
//!    refusal of the window ([`RequestLimiter`]): one row a
//!    window, however many frames.
//! 3. The request as sent: at most [`MAX_TARGETS`] named
//!    (`too_many_targets`), and a pin in the release grammar
//!    ([`is_release_tag`]; else `pin_unordered`). From here on the pin is
//!    its release tag, `agent-vN.N.N[-rc.N]` ([`canonical_release_tag`]):
//!    the ordering checks, every row and the frame read that one form.
//! 4. The origin, LIVE in the socket's org: else `origin_not_allowed`.
//! 5. Its owner a member holding `MANAGE_AGENTS` there, read now: else
//!    `forbidden` (FR-163's rule: an owner who left the org is no principal).
//! 6. The origin's flag: else `origin_not_allowed`.
//! 7. Each target, named, resolved LIVE within the org (`not_found` for a
//!    foreign id), the request's ids in one read and its names against one
//!    listing ([`resolve_all`]); the origin only as the request's sole
//!    target (`self_not_alone`); FR-2's pin guard with no `force` and
//!    stricter (`pin_unordered`); a pin the device already runs, answered
//!    `up_to_date` with nothing sent ([`pin_up_to_date`]: not a refusal);
//!    FR-67 P7's device refusal; and the live-work rule: the push goes only
//!    where the device will wait (`rc.update_wait` on and `update-wait`
//!    advertised), else `would_cut`.
//!
//! Every gate after the rate runs at most once per origin per window, so
//! the rate bounds what a request can write.
//!
//! No permission bit is added (AC7): the right is `MANAGE_AGENTS`, the one
//! the web route asks.
//!
//! ## The record
//!
//! `update_audit` (P1): one row per target per attempt, refusals included,
//! from both roads; a CLI target already on the pin has one too, decided
//! when written (`refused_code: up_to_date`, nothing sent). Every row of a
//! request is written in ONE write BEFORE any frame is sent, a push's with
//! `not_delivered: pending`, and completed after the sends ([`push_all`]),
//! so a push that left no row cannot happen even when the pod dies between
//! the two. A CLI request refused as a whole
//! (gates 2 to 6) writes ONE row naming the request (`(N named) a, b, …`),
//! never a row per name: its targets were never resolved, so a row each held
//! only the caller's strings. `disabled` writes none. Nothing a frame carries
//! reaches a row or a log line unbounded: the request id is kept to 64
//! characters (in the answer too), a name to 128, a pin to 32.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use axum::{
    Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
};
use bson::oid::ObjectId;
use roomler_ai_db::models::{UpdateAuditEvent, role::permissions};
use roomler_ai_remote_control::{
    models::{Agent, AgentCaps, CliOrigin, HeldRelease, RpcCap, UpdatePushResult},
    signaling::ServerMsg,
};
use roomler_ai_services::dao::{
    base::{DaoError, PaginationParams},
    update_audit::UpdateAuditFilter,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use roomler_core::{
    ApiError, extractors::auth::AuthUser, guards::require_permission, rate_limit::WindowLimiter,
};

use crate::FleetState;
use crate::agent::{
    PUSH_DEADLINE_MAX_SECS, Push, TriggerUpdateResult, device_refusal, newest_for_the_held,
    release_ord,
};

/// One request per origin per this window (the spec's rate). A test sets
/// `rc.update_request_window`.
pub const REQUEST_WINDOW: Duration = Duration::from_secs(60);

/// The most targets one request may name, as sent: the bulk route's page.
pub const MAX_TARGETS: usize = 1000;

/// The CLI leg's deadline: the periodic budget, 7 × 3600 s, always (D2). A
/// CLI push is never harsher than the device's own updater, only sooner when
/// the device is idle. A test sets `rc.update_request_deadline_secs`.
pub const CLI_PUSH_DEADLINE_SECS: u32 = PUSH_DEADLINE_MAX_SECS;

/// How many origins a pod remembers the `rate_limited` row of within a
/// window. A refusal from an origin it cannot remember writes no row: the
/// safe direction for "we cannot tell whether this origin has its row" is
/// to write nothing more, not to write without limit (pairing's F4).
pub(crate) const RATE_AUDIT_MAX_KEYS: usize = 50_000;

/// The leg's rate, per origin device, and the origins whose `rate_limited`
/// row this window has been written. Every inbound frame is a task of its
/// own, so without the second a refused origin wrote a row a frame.
pub struct RequestLimiter {
    rate: WindowLimiter<ObjectId>,
    audited: WindowLimiter<ObjectId>,
}

impl RequestLimiter {
    /// Both over `window` (60 s; `rc.update_request_window` in a test).
    pub fn new(window: Duration) -> Self {
        Self {
            rate: WindowLimiter::new(window),
            audited: WindowLimiter::new(window),
        }
    }
}

/// The newest live devices a name is looked for among: the listing
/// `crate::socket::resolve_exec_target` reads, so a name resolves here as
/// it does for `roomler exec`.
const NAME_LISTING: u64 = 500;

/// The stable codes a caller branches on. A target's refusal from FR-67 P7
/// keeps that refusal's own code (`primary_org`, `auto_update_off`, `held_back`).
pub mod code {
    pub const DISABLED: &str = "disabled";
    pub const FORBIDDEN: &str = "forbidden";
    pub const ORIGIN_NOT_ALLOWED: &str = "origin_not_allowed";
    pub const NOT_FOUND: &str = "not_found";
    pub const SELF_NOT_ALONE: &str = "self_not_alone";
    pub const PIN_DOWNGRADE: &str = "pin_downgrade";
    pub const PIN_UNORDERED: &str = "pin_unordered";
    pub const WOULD_CUT: &str = "would_cut";
    pub const RATE_LIMITED: &str = "rate_limited";
    pub const TOO_MANY_TARGETS: &str = "too_many_targets";
    /// Not a refusal: the device already runs the pinned release, so nothing
    /// is sent ([`super::pin_up_to_date`]). It rides the result's `refused`
    /// and the row's `refused_code`, the fields a 0.4.251 CLI prints.
    pub const UP_TO_DATE: &str = roomler_ai_db::models::UpdateAuditEvent::UP_TO_DATE;
    /// `not_delivered`: no pod holds the device's socket.
    pub const OFFLINE: &str = "offline";
    /// `not_delivered`: a pod holds it, not the one that answered.
    pub const OTHER_POD: &str = "other_pod";
}

// ────────────────────────────────────────────────────────────────────────────
// The decisions, pure
// ────────────────────────────────────────────────────────────────────────────

/// Review r1 — the CLI leg's pin grammar: `(agent-)?v?N.N.N(-rc.N)?`, ASCII
/// digits, at most [`UpdateAuditEvent::MAX_PIN`] characters. A release tag
/// and nothing else. [`release_ord`] reads more than that: it drops what
/// follows a `-` that is not `rc.N`, strips a repeated prefix and takes a
/// `+` sign, so `0.4.251-<anything>` ordered as 0.4.251, and the pin went
/// verbatim into the device's by-tag release URL. The web route keeps
/// `release_ord`'s reading, with its `force`, for an admin's judgement.
pub(crate) fn is_release_tag(pin: &str) -> bool {
    if pin.len() > UpdateAuditEvent::MAX_PIN {
        return false;
    }
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let s = pin.strip_prefix("agent-").unwrap_or(pin);
    let s = s.strip_prefix('v').unwrap_or(s);
    let (core, pre) = match s.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (s, None),
    };
    let mut parts = core.split('.');
    let three = (0..3).all(|_| parts.next().is_some_and(digits)) && parts.next().is_none();
    three && pre.is_none_or(|p| p.strip_prefix("rc.").is_some_and(digits))
}

/// FR-168 (Part A's field read, 2026-12-20) — a pin in the release grammar
/// as its release is tagged: `agent-vN.N.N`, or `agent-vN.N.N-rc.N`, each
/// number in decimal with no leading zero. `None` for a pin outside the
/// grammar ([`is_release_tag`]), one whose numbers do not fit a `u64`, or one
/// whose tag would pass [`UpdateAuditEvent::MAX_PIN`].
///
/// A device looks a pinned release up by its exact tag: the update feed's
/// `tag_name`, then GitHub's by-tag endpoint (`pin_version` and
/// `fetch_release_from`, `agents/roomlerd/src/updater.rs`), and every agent
/// release is tagged `agent-vN.N.N`. So a bare `0.4.251` the grammar
/// accepted went out as asked, was delivered and waited, and then the device
/// dropped it: no source names a release `0.4.251`. The numbers are the
/// ones [`release_ord`] orders, so the ordering checks read the same release
/// before and after; and the tag is the same for a tag already canonical.
pub(crate) fn canonical_release_tag(pin: &str) -> Option<String> {
    if !is_release_tag(pin) {
        return None;
    }
    let s = pin.strip_prefix("agent-").unwrap_or(pin);
    let s = s.strip_prefix('v').unwrap_or(s);
    let (core, rc) = match s.split_once('-') {
        Some((core, pre)) => (core, Some(pre.strip_prefix("rc.")?.parse::<u64>().ok()?)),
        None => (s, None),
    };
    let mut n = core.split('.').map(|p| p.parse::<u64>().ok());
    let (major, minor, patch) = (n.next()??, n.next()??, n.next()??);
    let tag = match rc {
        Some(rc) => format!("agent-v{major}.{minor}.{patch}-rc.{rc}"),
        None => format!("agent-v{major}.{minor}.{patch}"),
    };
    (tag.len() <= UpdateAuditEvent::MAX_PIN).then_some(tag)
}

/// The web road's pin as it goes out (FR-168): a pin in the release grammar
/// as its release tag ([`canonical_release_tag`]), so the ordering check,
/// the row and the frame read the tag the device fetches; any other pin as
/// asked, as before, for an admin's judgement (the web route keeps
/// `release_ord`'s reading and its `force`).
pub(crate) fn web_pin(pin: Option<String>) -> Option<String> {
    pin.map(|p| canonical_release_tag(p.trim()).unwrap_or(p))
}

/// The CLI leg's pin as its release tag ([`canonical_release_tag`]), or the
/// refusal `pin_unordered`, naming at most [`UpdateAuditEvent::MAX_PIN`]
/// characters of the pin.
fn cli_release_tag(pin: &str) -> Result<String, (&'static str, String)> {
    canonical_release_tag(pin).ok_or_else(|| {
        (
            code::PIN_UNORDERED,
            format!(
                "the pin {:?} is not a release version (N.N.N or N.N.N-rc.N, as its release \
                 tag names it, at most {} characters), so it is refused",
                UpdateAuditEvent::clamp(pin, UpdateAuditEvent::MAX_PIN),
                UpdateAuditEvent::MAX_PIN
            ),
        )
    })
}

/// [`cli_release_tag`]'s refusal alone.
fn pin_grammar_refusal(pin: &str) -> Option<(&'static str, String)> {
    cli_release_tag(pin).err()
}

/// FR-2's pin guard as the CLI leg reads it: no `force`, and stricter than
/// the web route's [`crate::agent`] `pin_refusal`. A pin outside the release
/// grammar ([`is_release_tag`]), a pin [`release_ord`] cannot order, or a
/// device whose reported version it cannot order (or that has reported
/// none), is refused `pin_unordered`: the web route lets an unknown ordering
/// through for an admin's judgement, and a CLI must not, because a daemon
/// that installs in process honours a pin and a Linux package installs over
/// a newer one. An older pin is `pin_downgrade`. The same release is not
/// refused here: [`pin_up_to_date`] answers it, and sends nothing.
pub(crate) fn cli_pin_refusal(pin: &str, reported: Option<&str>) -> Option<(&'static str, String)> {
    if let Some(r) = pin_grammar_refusal(pin) {
        return Some(r);
    }
    let Some(p) = release_ord(pin) else {
        return Some((
            code::PIN_UNORDERED,
            format!("the pin {pin:?} is not a release this server can order, so it is refused"),
        ));
    };
    let Some(current) = reported else {
        return Some((
            code::PIN_UNORDERED,
            format!(
                "this device has not reported its version, so the pin {pin} cannot be ordered \
                 against it"
            ),
        ));
    };
    let Some(c) = release_ord(current) else {
        return Some((
            code::PIN_UNORDERED,
            format!(
                "this device's version {current:?} cannot be ordered against the pin {pin}, so \
                 the pin is refused"
            ),
        ));
    };
    (p < c).then(|| {
        (
            code::PIN_DOWNGRADE,
            format!(
                "the pin {pin} is older than this device's version {current}: a downgrade is an \
                 admin's act in a browser, never the CLI's"
            ),
        )
    })
}

/// FR-168 (the operator's ruling of 2026-12-21) — a pin that is the release
/// the device already reports is answered `up_to_date`, and nothing is sent.
/// A daemon takes a pinned push without its own up-to-date check: it fetches
/// the pinned release and installs it, so `--pin 0.4.251` to a device on
/// 0.4.251 restarted it for a re-install of the same release (field read,
/// 2026-12-21: twice, about 6 s offline each). A release script that pins
/// the fleet must restart nobody who is current.
///
/// The two are ordered as [`release_ord`] orders them, the tuple the
/// daemon's own `parse_version` reads: `0.4.251`, `v0.4.251` and
/// `agent-v0.4.251` all equal a reported `0.4.251`, and an `-rc.N` pin
/// equals only the same rc. `None` (no answer here) for a pin or a version
/// it cannot order, or no version: [`cli_pin_refusal`] has refused those
/// already, and they never reach this. Not a refusal of anything: the code
/// rides the result's `refused` because a 0.4.251 CLI prints that field
/// with its reason, and drops a field it does not know.
pub(crate) fn pin_up_to_date(pin: &str, reported: Option<&str>) -> Option<(&'static str, String)> {
    let current = reported?;
    (release_ord(pin)? == release_ord(current)?).then(|| {
        (
            code::UP_TO_DATE,
            format!(
                "this device already runs {current}, the pinned release {pin}: there is nothing \
                 to install, so nothing was sent"
            ),
        )
    })
}

/// The live-work rule: the push goes only where it will wait. `update_wait`
/// is the server's `rc.update_wait`; the device must advertise
/// `update-wait`, matched by equality (`AgentCaps::has_rpc`). Otherwise the
/// push would install at once over everything, or forward to a Mac's root
/// helper, which forces over both halves (FR-151), so it is refused
/// `would_cut` and nothing is sent. No override in v1 (D3).
pub(crate) fn live_work_refusal(
    update_wait: bool,
    caps: &AgentCaps,
) -> Option<(&'static str, String)> {
    if !update_wait {
        return Some((
            code::WOULD_CUT,
            "the server's update wait is off (rc.update_wait), so a push would install at once \
             over live work"
                .to_string(),
        ));
    }
    if !caps.has_rpc(RpcCap::UpdateWait) {
        return Some((
            code::WOULD_CUT,
            "this device does not wait for its live work (no update-wait): a push would cut it; \
             it updates on its own periodic check"
                .to_string(),
        ));
    }
    None
}

/// Every reason one resolved target is sent nothing, in order: the origin as
/// one of several targets, the pin's refusals, a pin the device already runs
/// (`up_to_date`, not a refusal), the device's own word (FR-67 P7), and the
/// live-work rule. `None`: push it.
///
/// `self_not_alone` stays first: it is a rule about the request's shape, so
/// it answers the same whatever the versions, and a script that names its
/// own origin among others hears it on every run, not only on the runs where
/// the origin is behind. `up_to_date` comes after the pin's own refusals,
/// which it needs (an ordered pin, an ordered version, no downgrade), and
/// before the device's word and the live-work rule, which decide whether a
/// push would be honoured or would cut live work: nothing is sent to a
/// device that is current, so neither applies, and the answer that is true
/// whatever the device does is that it is up to date.
pub(crate) fn target_refusal(
    origin: ObjectId,
    distinct_named: usize,
    agent: &Agent,
    pin: Option<&str>,
    newest: Option<&str>,
    update_wait: bool,
) -> Option<(&'static str, String)> {
    if agent.id == Some(origin) && distinct_named > 1 {
        return Some((
            code::SELF_NOT_ALONE,
            "the origin itself is pushed only as a request's only target: its daemon restarts \
             under the caller"
                .to_string(),
        ));
    }
    if let Some(pin) = pin
        && let Some(r) = cli_pin_refusal(pin, agent.reported_version())
            .or_else(|| pin_up_to_date(pin, agent.reported_version()))
    {
        return Some(r);
    }
    if let Some((refused, reason)) = device_refusal(&agent.capabilities, pin, newest) {
        // #5125 — the pin is the way past a held release from here, and only where this
        // very request, with it, would be sent: a Mac, or a Linux device whose root helper
        // installs, takes no push from the CLI at all.
        let by_pin = agent
            .capabilities
            .held_release
            .as_ref()
            .filter(|_| refused == HeldRelease::CODE)
            .and_then(|held| cli_release_tag(&held.version).ok())
            .filter(|tag| {
                let named = Some(tag.as_str());
                target_refusal(origin, distinct_named, agent, named, newest, update_wait).is_none()
            });
        let reason = match by_pin {
            Some(tag) => format!(
                "{reason}, or name it from here: `roomler update push <device> --pin {}`",
                tag.trim_start_matches("agent-v")
            ),
            None => reason,
        };
        return Some((refused, reason));
    }
    live_work_refusal(update_wait, &agent.capabilities)
}

/// The named targets with a repeat dropped (exact strings), in order.
fn distinct(targets: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    targets
        .into_iter()
        .filter(|t| seen.insert(t.clone()))
        .collect()
}

/// What a request refused as a whole named, for its one row: how many, then
/// the names as far as [`UpdateAuditEvent::MAX_NAMED`] characters reach.
/// Reads no further than that, so a request of a thousand names costs what
/// the row keeps.
fn named_summary(named: &[String]) -> String {
    let mut s = format!("({} named)", named.len());
    for (i, n) in named.iter().enumerate() {
        if s.chars().count() > UpdateAuditEvent::MAX_NAMED {
            break;
        }
        s.push_str(if i == 0 { " " } else { ", " });
        s.push_str(&UpdateAuditEvent::clamp_named(n));
    }
    UpdateAuditEvent::clamp_named(&s)
}

// ────────────────────────────────────────────────────────────────────────────
// The record, the send and the directory
// ────────────────────────────────────────────────────────────────────────────

/// Where `update_audit` rows go. Best-effort: a failed write is logged and
/// the push goes on, as for every other audit collection.
pub(crate) trait Ledger {
    /// Write a request's rows in one write, each with its `_id` set.
    async fn write(&self, rows: &[UpdateAuditEvent]);
    /// Complete the pending rows of `ids` after their sends, all with one
    /// outcome.
    async fn complete(&self, ids: &[ObjectId], outcome: Delivery);
}

/// How a frame reaches a device, and where the devices are that it did not
/// reach.
pub(crate) trait Courier {
    /// Whether a live socket of the device's on this pod took the frame.
    fn send(&self, target: ObjectId, frame: ServerMsg) -> bool;
    /// Of `targets`, frames no socket here took, the ones whose presence
    /// another pod holds ([`code::OTHER_POD`]), in one read; the rest are
    /// [`code::OFFLINE`].
    async fn on_other_pods(&self, targets: &[ObjectId]) -> HashSet<ObjectId>;
}

/// The org's devices, as a request's names are looked up in them.
pub(crate) trait Devices {
    /// The live rows of `ids` in the org, in one read.
    async fn live_by_ids(&self, ids: &[ObjectId]) -> Vec<Agent>;
    /// The org's newest live rows ([`NAME_LISTING`]), the ones a name is
    /// looked for among.
    async fn newest(&self) -> Vec<Agent>;
}

/// Review r1 — a request's named targets, resolved as
/// `crate::socket::resolve_exec_target` resolves one (a live hex id of the
/// org first, then an exact, then a case-insensitive name among the newest
/// live devices), with its reads once a request instead of once a name: the
/// ids in one read, and one listing, read the first time a name needs it.
/// Before, every name read its own listing of 500 rows, so a request of
/// 1,000 names could outrun the daemon's 60 s wait. One answer a name, in
/// order: `None` is `not_found`.
pub(crate) async fn resolve_all<D: Devices>(devices: &D, named: &[String]) -> Vec<Option<Agent>> {
    let ids: Vec<ObjectId> = named
        .iter()
        .filter_map(|n| ObjectId::parse_str(n).ok())
        .collect();
    let by_id: HashMap<ObjectId, Agent> = if ids.is_empty() {
        HashMap::new()
    } else {
        devices
            .live_by_ids(&ids)
            .await
            .into_iter()
            .filter_map(|a| Some((a.id?, a)))
            .collect()
    };
    let mut listing: Option<Vec<Agent>> = None;
    let mut out = Vec::with_capacity(named.len());
    for n in named {
        if let Ok(id) = ObjectId::parse_str(n)
            && let Some(a) = by_id.get(&id)
        {
            out.push(Some(a.clone()));
            continue;
        }
        if listing.is_none() {
            listing = Some(devices.newest().await);
        }
        let rows = listing.as_deref().unwrap_or_default();
        out.push(
            rows.iter()
                .find(|a| a.name == *n)
                .or_else(|| rows.iter().find(|a| a.name.eq_ignore_ascii_case(n)))
                .cloned(),
        );
    }
    out
}

/// What one push did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Delivery {
    pub delivered: bool,
    pub not_delivered: Option<&'static str>,
    pub waits: bool,
}

/// One row of a request, decided or about to be pushed.
pub(crate) struct Planned {
    pub row: UpdateAuditEvent,
    /// A push: its target, and whether the target advertises `update-wait`.
    /// `None`: the row is a refusal, and nothing is sent.
    pub send: Option<(ObjectId, bool)>,
}

/// The record gate, for a whole request on either road: every row FIRST, in
/// one write (the refusals as decided, the pushes pending), then each push's
/// frame, then ONE read of where the devices are that no socket here took,
/// then the pending rows completed, one write per outcome. The order is the
/// point (the spec's record gate): a push that left no row cannot happen,
/// even when the pod dies between the two writes. Each row's `_id` is set
/// here, before the write, so its completion never waits on the write's
/// answer. Review r1: a row, a send, a Redis read and a completion per
/// target, one after another, was 1,000 round trips each on a fleet push.
///
/// Each planned row's delivery, in order: `None` for a refusal.
pub(crate) async fn push_all<L: Ledger, C: Courier>(
    ledger: &L,
    courier: &C,
    planned: Vec<Planned>,
    frame: &ServerMsg,
) -> Vec<Option<Delivery>> {
    let (mut rows, sends): (Vec<UpdateAuditEvent>, Vec<Option<(ObjectId, bool)>>) =
        planned.into_iter().map(|p| (p.row, p.send)).unzip();
    for (row, send) in rows.iter_mut().zip(&sends) {
        row.id = Some(ObjectId::new());
        if send.is_some() {
            row.not_delivered = Some(UpdateAuditEvent::PENDING.to_string());
        }
    }
    ledger.write(&rows).await;
    let took: Vec<Option<bool>> = sends
        .iter()
        .map(|s| s.map(|(target, _)| courier.send(target, frame.clone())))
        .collect();
    let missed: Vec<ObjectId> = sends
        .iter()
        .zip(&took)
        .filter_map(|(s, t)| match (s, t) {
            (Some((target, _)), Some(false)) => Some(*target),
            _ => None,
        })
        .collect();
    let elsewhere = if missed.is_empty() {
        HashSet::new()
    } else {
        courier.on_other_pods(&missed).await
    };
    let mut outcomes: Vec<(Delivery, Vec<ObjectId>)> = Vec::new();
    let mut out = Vec::with_capacity(rows.len());
    for ((row, send), took) in rows.iter().zip(&sends).zip(took) {
        let (Some((target, waits_if_delivered)), Some(delivered), Some(id)) = (send, took, row.id)
        else {
            out.push(None);
            continue;
        };
        let d = Delivery {
            delivered,
            not_delivered: (!delivered).then(|| {
                if elsewhere.contains(target) {
                    code::OTHER_POD
                } else {
                    code::OFFLINE
                }
            }),
            waits: delivered && *waits_if_delivered,
        };
        match outcomes.iter_mut().find(|(o, _)| *o == d) {
            Some((_, ids)) => ids.push(id),
            None => outcomes.push((d, vec![id])),
        }
        out.push(Some(d));
    }
    for (d, ids) in &outcomes {
        ledger.complete(ids, *d).await;
    }
    out
}

/// The ledger, the courier and the directory of a running server, for one
/// org.
pub(crate) struct Live<'a> {
    pub state: &'a FleetState,
    pub tenant_id: ObjectId,
    /// The CLI leg sends within the org (`send_to_agent_in_tenant`); the web
    /// routes send as they always have (`send_to_agent`), to a target they
    /// resolved live in the org.
    pub in_tenant: bool,
}

impl<'a> Live<'a> {
    pub(crate) fn cli(state: &'a FleetState, tenant_id: ObjectId) -> Self {
        Self {
            state,
            tenant_id,
            in_tenant: true,
        }
    }

    pub(crate) fn web(state: &'a FleetState, tenant_id: ObjectId) -> Self {
        Self {
            state,
            tenant_id,
            in_tenant: false,
        }
    }
}

impl Ledger for Live<'_> {
    async fn write(&self, rows: &[UpdateAuditEvent]) {
        if !self.state.settings.rc.update_audit || rows.is_empty() {
            return;
        }
        if let Err(e) = self.state.update_audit.record_many(rows).await {
            warn!(tenant = %self.tenant_id, rows = rows.len(), %e,
                alert = "update_audit_write", "update push: the audit rows could not be written; the push goes on");
        }
    }

    async fn complete(&self, ids: &[ObjectId], d: Delivery) {
        if !self.state.settings.rc.update_audit {
            return;
        }
        if let Err(e) = self
            .state
            .update_audit
            .complete_many(ids, d.delivered, d.not_delivered, d.waits)
            .await
        {
            warn!(tenant = %self.tenant_id, rows = ids.len(), %e,
                alert = "update_audit_write", "update push: the audit rows could not be completed");
        }
    }
}

impl Courier for Live<'_> {
    fn send(&self, target: ObjectId, frame: ServerMsg) -> bool {
        if self.in_tenant {
            // Tenant-scoped: a device another org borrowed is not reachable
            // from this org's request because both know its id.
            self.state
                .rc_hub
                .send_to_agent_in_tenant(target, self.tenant_id, frame)
                .is_ok()
        } else {
            self.state.rc_hub.send_to_agent(target, frame).is_ok()
        }
    }

    async fn on_other_pods(&self, targets: &[ObjectId]) -> HashSet<ObjectId> {
        let Some(redis) = &self.state.redis_pubsub else {
            return HashSet::new();
        };
        let hexes: Vec<String> = targets.iter().map(|t| t.to_hex()).collect();
        let here = redis.instance_id();
        match tokio::time::timeout(
            Duration::from_millis(200),
            redis.agent_presence_get_many(&hexes),
        )
        .await
        {
            Ok(Ok(owners)) => targets
                .iter()
                .zip(owners)
                .filter_map(|(t, owner)| owner.filter(|o| !o.starts_with(here)).map(|_| *t))
                .collect(),
            _ => HashSet::new(),
        }
    }
}

impl Devices for Live<'_> {
    async fn live_by_ids(&self, ids: &[ObjectId]) -> Vec<Agent> {
        match self
            .state
            .agents
            .find_live_many_in_tenant(self.tenant_id, ids)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                warn!(tenant = %self.tenant_id, %e,
                    "update push (cli): the named ids could not be read; each is looked for by name");
                Vec::new()
            }
        }
    }

    async fn newest(&self) -> Vec<Agent> {
        match self
            .state
            .agents
            .list_for_tenant(
                self.tenant_id,
                &PaginationParams {
                    page: 1,
                    per_page: NAME_LISTING,
                    before: None,
                },
            )
            .await
        {
            Ok(page) => page.items,
            Err(e) => {
                warn!(tenant = %self.tenant_id, %e,
                    "update push (cli): the org's devices could not be listed; a name resolves to none");
                Vec::new()
            }
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// The web road's record (P1)
// ────────────────────────────────────────────────────────────────────────────

/// A web push's row for one target, before anything is decided about it. The
/// record keeps at most [`UpdateAuditEvent::MAX_PIN`] characters of the pin,
/// as the CLI road's does: the push itself carries the pin as [`web_pin`]
/// made it, which is the row's too wherever it fits the bound.
pub(crate) fn web_row(
    tenant_id: ObjectId,
    admin: ObjectId,
    target: ObjectId,
    pin: Option<&str>,
    force: bool,
) -> UpdateAuditEvent {
    let mut row = UpdateAuditEvent::new(tenant_id, UpdateAuditEvent::WEB);
    row.caller = Some(admin);
    row.target = Some(target);
    row.pin = pin.map(|p| UpdateAuditEvent::clamp(p, UpdateAuditEvent::MAX_PIN));
    row.force = force;
    row
}

/// A web push the route refused for this target, its row written alone (the
/// one-device route, which answers the refusal at once).
pub(crate) async fn record_web_refusal(state: &FleetState, mut row: UpdateAuditEvent, code: &str) {
    row.refused_code = Some(code.to_string());
    Live::web(state, row.tenant_id).write(&[row]).await;
}

/// One target of a web push, decided: refused, with its row and its result,
/// or to be pushed, with its row, its id and whether it advertises
/// `update-wait`.
pub(crate) enum WebTarget {
    Refused(UpdateAuditEvent, TriggerUpdateResult),
    Push(UpdateAuditEvent, ObjectId, bool),
}

/// A web push the route refused for this target (`code`, with `result`).
pub(crate) fn web_refused(
    mut row: UpdateAuditEvent,
    code: &str,
    result: TriggerUpdateResult,
) -> WebTarget {
    row.refused_code = Some(code.to_string());
    WebTarget::Refused(row, result)
}

/// A web push about to be sent to `target`.
pub(crate) fn web_pending(
    mut row: UpdateAuditEvent,
    push: &Push,
    target: ObjectId,
    caps: &AgentCaps,
) -> WebTarget {
    row.deadline_secs = Some(push.deadline_secs);
    row.push_id = Some(push.push_id.clone());
    WebTarget::Push(row, target, caps.has_rpc(RpcCap::UpdateWait))
}

/// A web route's targets, through the record gate ([`push_all`]): every row
/// in one write before any frame is sent, the frames, then the pushes' rows
/// completed. Each target's result, in order.
pub(crate) async fn push_web(
    state: &FleetState,
    tenant_id: ObjectId,
    targets: Vec<WebTarget>,
    push: &Push,
) -> Vec<TriggerUpdateResult> {
    let mut planned = Vec::with_capacity(targets.len());
    // A refusal's result, or a push's target until its send says.
    let mut slots: Vec<Result<TriggerUpdateResult, ObjectId>> = Vec::with_capacity(targets.len());
    for t in targets {
        match t {
            WebTarget::Refused(row, result) => {
                planned.push(Planned { row, send: None });
                slots.push(Ok(result));
            }
            WebTarget::Push(row, aid, waits_if_delivered) => {
                planned.push(Planned {
                    row,
                    send: Some((aid, waits_if_delivered)),
                });
                slots.push(Err(aid));
            }
        }
    }
    let live = Live::web(state, tenant_id);
    let deliveries = push_all(&live, &live, planned, &push.frame()).await;
    slots
        .into_iter()
        .zip(deliveries)
        .map(|(slot, d)| match slot {
            Ok(result) => result,
            Err(aid) => web_result(push, aid, d.unwrap_or_default()),
        })
        .collect()
}

/// [`push_web`] for the one-device route's one target, about to be pushed.
pub(crate) async fn push_web_one(
    state: &FleetState,
    tenant_id: ObjectId,
    row: UpdateAuditEvent,
    push: &Push,
    target: ObjectId,
    caps: &AgentCaps,
) -> TriggerUpdateResult {
    let one = web_pending(row, push, target, caps);
    push_web(state, tenant_id, vec![one], push)
        .await
        .pop()
        .unwrap_or_else(|| web_result(push, target, Delivery::default()))
}

/// A pushed web target's result, from what its send did: it waits only if
/// it was delivered and the device advertises `update-wait` (equality).
fn web_result(push: &Push, aid: ObjectId, d: Delivery) -> TriggerUpdateResult {
    TriggerUpdateResult {
        agent_id: aid.to_hex(),
        delivered: d.delivered,
        waits: d.waits,
        push_id: d.delivered.then(|| push.push_id.clone()),
        deadline_secs: d.delivered.then_some(push.deadline_secs),
        refused: None,
        refused_code: None,
    }
}

// ────────────────────────────────────────────────────────────────────────────
// The CLI leg (P2)
// ────────────────────────────────────────────────────────────────────────────

/// The answer to a request refused as a whole.
fn refuse(request_id: &str, code: &str, reason: impl Into<String>) -> ServerMsg {
    ServerMsg::UpdateResponse {
        request_id: request_id.to_string(),
        refused: Some(code.to_string()),
        reason: Some(reason.into()),
        results: Vec::new(),
    }
}

/// What every row of one CLI request shares. `request_id` and `pin` are
/// already cut to their bounds.
struct CliRequest<'a> {
    tenant_id: ObjectId,
    origin: ObjectId,
    request_id: &'a str,
    pin: Option<String>,
}

impl CliRequest<'_> {
    /// A row for one named target, before anything is decided about it.
    fn row(&self, caller: Option<ObjectId>, named: &str) -> UpdateAuditEvent {
        let mut row = UpdateAuditEvent::new(self.tenant_id, UpdateAuditEvent::CLI);
        row.caller = caller;
        row.origin_agent_id = Some(self.origin);
        row.request_id = Some(self.request_id.to_string());
        row.target_named = Some(UpdateAuditEvent::clamp_named(named));
        row.pin = self.pin.clone();
        row
    }

    /// The ONE row of a request refused as a whole: it names the request.
    fn whole(&self, caller: Option<ObjectId>, named: &[String], code: &str) -> UpdateAuditEvent {
        let mut row = self.row(caller, "");
        row.target_named = Some(named_summary(named));
        row.refused_code = Some(code.to_string());
        row
    }
}

/// One target's refusal, as its result.
fn refused_result(
    named: &str,
    agent: Option<&Agent>,
    code: &str,
    reason: String,
) -> UpdatePushResult {
    UpdatePushResult {
        target: named.to_string(),
        agent_id: agent.and_then(|a| a.id).map(|i| i.to_hex()),
        name: agent.map(|a| a.name.clone()),
        refused: Some(code.to_string()),
        reason: Some(reason),
        ..Default::default()
    }
}

/// One named target's place in the answer: decided, or a push whose send
/// decides it.
enum Slot {
    Done(UpdatePushResult),
    Pushed {
        named: String,
        aid: ObjectId,
        name: String,
    },
}

/// FR-168 P2 — a device asked to push an update to named devices
/// (`rc:update.request`). Every request is answered: the caller is blocked
/// on [`ServerMsg::UpdateResponse`].
///
/// `tenant_id` and `origin_agent_id` are the authenticated socket's, never
/// the frame's, so cross-tenant is impossible by construction: the targets
/// are resolved within the socket's own org.
pub async fn handle_request(
    state: &FleetState,
    tenant_id: ObjectId,
    origin_agent_id: ObjectId,
    request_id: String,
    targets: Vec<String>,
    pin: Option<String>,
) -> ServerMsg {
    let rc = &state.settings.rc;
    // The request id as every row, log line and the answer keep it: a
    // daemon's are 24 characters, so its waiter still matches.
    let request_id = UpdateAuditEvent::clamp(&request_id, UpdateAuditEvent::MAX_REQUEST_ID);
    // 1. The switch. Off writes no row: the leg does not exist.
    if !rc.update_request {
        return refuse(
            &request_id,
            code::DISABLED,
            "the server's update push from the CLI is off (rc.update_request)",
        );
    }
    let live = Live::cli(state, tenant_id);
    let pin = pin.as_deref().map(str::trim).filter(|p| !p.is_empty());
    // The pin as asked until its gate (3), its release tag after it.
    let mut request = CliRequest {
        tenant_id,
        origin: origin_agent_id,
        request_id: &request_id,
        pin: pin.map(|p| UpdateAuditEvent::clamp(p, UpdateAuditEvent::MAX_PIN)),
    };

    // 2. The rate, charged to every request the switch admits, before
    //    anything in it is read. Its row once a window, however many frames.
    let limiter = &state.update_request_limiter;
    if !limiter.rate.check(origin_agent_id, 1) {
        if limiter.audited.once(origin_agent_id, RATE_AUDIT_MAX_KEYS) {
            live.write(&[request.whole(None, &targets, code::RATE_LIMITED)])
                .await;
        }
        return refuse(
            &request_id,
            code::RATE_LIMITED,
            "one update push per origin per minute: wait, then ask again",
        );
    }

    // 3. The request as sent: its size, then its pin.
    if targets.len() > MAX_TARGETS {
        live.write(&[request.whole(None, &targets, code::TOO_MANY_TARGETS)])
            .await;
        return refuse(
            &request_id,
            code::TOO_MANY_TARGETS,
            format!(
                "{} targets named, at most {MAX_TARGETS} a request",
                targets.len()
            ),
        );
    }
    // The pin in the release grammar, and from here on its release tag: the
    // ordering checks, every row and the frame carry `agent-vN.N.N[-rc.N]`,
    // the tag the device looks the release up by. A bare `0.4.251` sent as
    // asked was delivered, waited, then dropped by the device (FR-168's
    // field read, 2026-12-20).
    let pin = match pin.map(cli_release_tag).transpose() {
        Ok(tag) => tag,
        Err((c, reason)) => {
            live.write(&[request.whole(None, &targets, c)]).await;
            return refuse(&request_id, c, reason);
        }
    };
    request.pin = pin.clone();
    let named = distinct(targets);

    // 4. The origin, LIVE in this org: a removed device has no principal and
    //    no flag, whatever its tombstone says.
    let origin = match state
        .agents
        .find_live_in_tenant(tenant_id, origin_agent_id)
        .await
    {
        Ok(a) => a,
        Err(e) => {
            live.write(&[request.whole(None, &named, code::ORIGIN_NOT_ALLOWED)])
                .await;
            warn!(tenant = %tenant_id, origin = %origin_agent_id, %e,
                "update push (cli): the origin is not a live device of this org");
            return refuse(
                &request_id,
                code::ORIGIN_NOT_ALLOWED,
                "the device you are calling from is not a live device of this organization",
            );
        }
    };
    let owner = origin.owner_user_id;

    // 5. The principal: the origin's owner, a member holding MANAGE_AGENTS
    //    in this org now. A failed read admits nothing.
    let refusal = match state.tenants.get_member_permissions(tenant_id, owner).await {
        Ok(p) if permissions::has(p, permissions::MANAGE_AGENTS) => None,
        Ok(_) => Some("the device's owner does not hold MANAGE_AGENTS in its organization"),
        Err(DaoError::NotAMember) => Some("the device's owner is not a member of its organization"),
        Err(e) => {
            warn!(tenant = %tenant_id, origin = %origin_agent_id, %e,
                "update push (cli): the owner's membership could not be read; refused");
            Some("the device's owner's right could not be read")
        }
    };
    if let Some(reason) = refusal {
        live.write(&[request.whole(Some(owner), &named, code::FORBIDDEN)])
            .await;
        info!(tenant = %tenant_id, origin = %origin_agent_id, owner = %owner, %reason,
            "update push (cli): refused, forbidden");
        return refuse(&request_id, code::FORBIDDEN, reason);
    }

    // 6. The origin's flag.
    if !origin.cli_origin.update_push {
        live.write(&[request.whole(Some(owner), &named, code::ORIGIN_NOT_ALLOWED)])
            .await;
        info!(tenant = %tenant_id, origin = %origin_agent_id, owner = %owner,
            "update push (cli): refused, the origin is not flagged");
        return refuse(
            &request_id,
            code::ORIGIN_NOT_ALLOWED,
            "the device you are calling from may not push updates: an admin turns this on in \
             its device menu (Update push from this device)",
        );
    }

    // 7. Each target: resolved in one pass, decided, then every row written
    //    and every push sent together (`push_all`).
    let deadline = rc
        .update_request_deadline_secs
        .unwrap_or(CLI_PUSH_DEADLINE_SECS);
    let push = Push::with_deadline(pin.clone(), deadline);
    let resolved = resolve_all(&live, &named).await;
    let newest = newest_for_the_held(
        state,
        pin.as_deref(),
        resolved.iter().flatten().map(|a| &a.capabilities),
    )
    .await;
    let mut planned = Vec::with_capacity(named.len());
    let mut slots = Vec::with_capacity(named.len());
    let mut pushed = HashSet::new();
    for (n, found) in named.iter().zip(resolved) {
        let mut row = request.row(Some(owner), n);
        // Not a live device of this org. (A row read back with no id is the
        // same answer, recorded, never a result dropped.)
        let Some((agent, aid)) = found.and_then(|a| a.id.map(|id| (a, id))) else {
            row.refused_code = Some(code::NOT_FOUND.to_string());
            planned.push(Planned { row, send: None });
            slots.push(Slot::Done(refused_result(
                n,
                None,
                code::NOT_FOUND,
                format!(
                    "no device named {:?} in this organization",
                    UpdateAuditEvent::clamp_named(n)
                ),
            )));
            continue;
        };
        // A device named twice (by id and by name) is pushed once.
        if !pushed.insert(aid) {
            continue;
        }
        row.target = Some(aid);
        if let Some((c, reason)) = target_refusal(
            origin_agent_id,
            named.len(),
            &agent,
            pin.as_deref(),
            newest.as_deref(),
            rc.update_wait,
        ) {
            row.refused_code = Some(c.to_string());
            planned.push(Planned { row, send: None });
            slots.push(Slot::Done(refused_result(n, Some(&agent), c, reason)));
            continue;
        }
        row.deadline_secs = Some(push.deadline_secs);
        row.push_id = Some(push.push_id.clone());
        planned.push(Planned {
            row,
            send: Some((aid, agent.capabilities.has_rpc(RpcCap::UpdateWait))),
        });
        slots.push(Slot::Pushed {
            named: n.clone(),
            aid,
            name: agent.name,
        });
    }
    let deliveries = push_all(&live, &live, planned, &push.frame()).await;
    // A target already on the pin is counted apart: it was sent nothing, and
    // nothing refused it.
    let (mut delivered, mut refused, mut up_to_date) = (0usize, 0usize, 0usize);
    let results: Vec<UpdatePushResult> = slots
        .into_iter()
        .zip(deliveries)
        .map(|(slot, d)| match slot {
            Slot::Done(r) => {
                if r.refused.as_deref() == Some(code::UP_TO_DATE) {
                    up_to_date += 1;
                } else {
                    refused += 1;
                }
                r
            }
            Slot::Pushed { named, aid, name } => {
                let d = d.unwrap_or_default();
                if d.delivered {
                    delivered += 1;
                }
                UpdatePushResult {
                    target: named,
                    agent_id: Some(aid.to_hex()),
                    name: Some(name),
                    delivered: d.delivered,
                    not_delivered: d.not_delivered.map(str::to_string),
                    waits: d.waits,
                    push_id: Some(push.push_id.clone()),
                    deadline_secs: Some(push.deadline_secs),
                    refused: None,
                    reason: None,
                }
            }
        })
        .collect();
    info!(
        tenant = %tenant_id, origin = %origin_agent_id, owner = %owner, %request_id,
        requested = named.len(), delivered, refused, up_to_date, pin = ?push.pin,
        deadline_secs = push.deadline_secs, push_id = %push.push_id,
        "update push (cli): operator-triggered agent self-update from a device's root CLI"
    );
    ServerMsg::UpdateResponse {
        request_id,
        refused: None,
        reason: None,
        results,
    }
}

// ────────────────────────────────────────────────────────────────────────────
// Routes
// ────────────────────────────────────────────────────────────────────────────

/// The origin's flags as a client reads them back.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CliOriginView {
    pub update_push: bool,
}

impl From<CliOrigin> for CliOriginView {
    /// Destructured exhaustively, as `ExecPolicyBody`'s projection is: a flag
    /// added to [`CliOrigin`] and forgotten here does not compile.
    fn from(o: CliOrigin) -> Self {
        let CliOrigin { update_push } = o;
        Self { update_push }
    }
}

/// `PUT …/cli-origin`'s body. Absent leaves a flag as stored, so a client
/// that knows one flag never resets another.
#[derive(Debug, Default, Deserialize)]
pub struct CliOriginBody {
    #[serde(default)]
    pub update_push: Option<bool>,
}

/// `PUT /api/tenant/{tenant_id}/agent/{agent_id}/cli-origin` — set or clear
/// the origin's flags. `MANAGE_AGENTS`, decided before the body is read and
/// before the id is (`gate_before_body`); the device is resolved LIVE within
/// the org, so a foreign id is 404.
pub async fn set_cli_origin(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path((tenant_id, agent_id)): Path<(String, String)>,
    body: Result<Json<CliOriginBody>, JsonRejection>,
) -> Result<Json<CliOriginView>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".into()))?;
    require_permission(
        &state,
        tid,
        auth.user_id,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await?;
    let Json(body) = body?;
    let aid = ObjectId::parse_str(&agent_id)
        .map_err(|_| ApiError::BadRequest("Invalid agent_id".into()))?;
    let agent = state.agents.find_live_in_tenant(tid, aid).await?;
    let was = agent.cli_origin;
    let now = CliOrigin {
        update_push: body.update_push.unwrap_or(was.update_push),
    };
    state.agents.update_cli_origin(tid, aid, &now).await?;
    info!(
        tenant = %tid, agent = %aid, admin = %auth.user_id,
        update_push = now.update_push, was = was.update_push,
        "fleet: a device's origin flags updated (FR-168)"
    );
    Ok(Json(now.into()))
}

/// `GET …/update-audit`'s query. Plain fields, no `flatten` (see
/// `agent_exec::AuditQuery` for why).
#[derive(Debug, Deserialize)]
pub struct UpdateAuditQuery {
    #[serde(default = "default_page")]
    pub page: u64,
    #[serde(default = "default_per_page")]
    pub per_page: u64,
    /// One target device.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// One push.
    #[serde(default)]
    pub push_id: Option<String>,
    /// `web` or `cli`.
    #[serde(default)]
    pub road: Option<String>,
    /// One CLI origin.
    #[serde(default)]
    pub origin_agent_id: Option<String>,
}

fn default_page() -> u64 {
    1
}

fn default_per_page() -> u64 {
    25
}

/// One row as the API renders it: hex ids and RFC 3339 times.
#[derive(Debug, Serialize)]
pub struct UpdateAuditRow {
    pub id: String,
    pub road: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_named: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    pub force: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub push_id: Option<String>,
    pub delivered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_delivered: Option<String>,
    pub waits: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused_code: Option<String>,
    pub at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
}

impl From<UpdateAuditEvent> for UpdateAuditRow {
    fn from(e: UpdateAuditEvent) -> Self {
        Self {
            id: e.id.map(|i| i.to_hex()).unwrap_or_default(),
            road: e.road,
            caller: e.caller.map(|i| i.to_hex()),
            origin_agent_id: e.origin_agent_id.map(|i| i.to_hex()),
            request_id: e.request_id,
            target: e.target.map(|i| i.to_hex()),
            target_named: e.target_named,
            pin: e.pin,
            force: e.force,
            deadline_secs: e.deadline_secs,
            push_id: e.push_id,
            delivered: e.delivered,
            not_delivered: e.not_delivered,
            waits: e.waits,
            refused_code: e.refused_code,
            at: e.at.try_to_rfc3339_string().unwrap_or_default(),
            completed_at: e.completed_at.and_then(|t| t.try_to_rfc3339_string().ok()),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct UpdateAuditResponse {
    pub items: Vec<UpdateAuditRow>,
    pub total: u64,
    pub page: u64,
    pub per_page: u64,
}

/// `GET /api/tenant/{tenant_id}/update-audit` — the org's update pushes,
/// newest first, from both roads. `MANAGE_AGENTS`, the right a push needs,
/// decided before the query is read (review r1): `Query<T>` as an extractor
/// answers a query that does not parse 400 before the handler runs, so a
/// caller the gate refuses was told about the query instead.
pub async fn audit(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    q: Result<Query<UpdateAuditQuery>, QueryRejection>,
) -> Result<Json<UpdateAuditResponse>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".into()))?;
    require_permission(
        &state,
        tid,
        auth.user_id,
        permissions::MANAGE_AGENTS,
        "MANAGE_AGENTS",
    )
    .await?;
    let Query(q) = q.map_err(|e| ApiError::BadRequest(e.body_text()))?;
    let oid = |v: &Option<String>, what: &str| -> Result<Option<ObjectId>, ApiError> {
        v.as_deref()
            .map(|s| {
                ObjectId::parse_str(s).map_err(|_| ApiError::BadRequest(format!("Invalid {what}")))
            })
            .transpose()
    };
    let filter = UpdateAuditFilter {
        target: oid(&q.agent_id, "agent_id")?,
        push_id: q.push_id.clone(),
        road: q.road.clone(),
        origin_agent_id: oid(&q.origin_agent_id, "origin_agent_id")?,
    };
    let page = state
        .update_audit
        .list_for_tenant(
            tid,
            &filter,
            &PaginationParams {
                page: q.page,
                per_page: q.per_page,
                before: None,
            },
        )
        .await?;
    Ok(Json(UpdateAuditResponse {
        items: page.items.into_iter().map(Into::into).collect(),
        total: page.total,
        page: page.page,
        per_page: page.per_page,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn caps(rpc: &[&str]) -> AgentCaps {
        AgentCaps {
            rpc: rpc.iter().map(|s| s.to_string()).collect(),
            update_mode: Some("self".into()),
            ..Default::default()
        }
    }

    fn agent(id: ObjectId, version: Option<&str>, rpc: &[&str]) -> Agent {
        let now = bson::DateTime::now();
        let mut a: Agent = bson::from_document(bson::doc! {
            "_id": id,
            "tenant_id": ObjectId::new(),
            "owner_user_id": ObjectId::new(),
            "name": "winhost-a",
            "machine_id": "m",
            "os": "windows",
            "agent_token_hash": "",
            "status": "online",
            "last_seen_at": now,
            "created_at": now,
            "updated_at": now,
            "deleted_at": bson::Bson::Null,
        })
        .expect("a minimal agent row");
        a.agent_version = version.map(str::to_string);
        a.capabilities = caps(rpc);
        a
    }

    /// The pin as the CLI reads it: an unparseable pin, a device with no
    /// version or one that cannot be ordered are `pin_unordered`; an older
    /// pin is `pin_downgrade`; the same or a newer one is not refused (the
    /// same is answered `up_to_date` after this guard, `pin_up_to_date`).
    /// The web route's guard lets the first three through; the CLI's never
    /// does.
    #[test]
    fn the_cli_pin_is_ordered_or_refused_and_never_forced() {
        let c = |pin, reported| cli_pin_refusal(pin, reported).map(|(c, _)| c);
        assert_eq!(c("nightly", Some("0.4.250")), Some(code::PIN_UNORDERED));
        assert_eq!(c("0.4.251", None), Some(code::PIN_UNORDERED));
        assert_eq!(c("0.4.251", Some("dev-build")), Some(code::PIN_UNORDERED));
        assert_eq!(c("0.4.249", Some("0.4.250")), Some(code::PIN_DOWNGRADE));
        assert_eq!(
            c("agent-v0.4.100", Some("0.4.250")),
            Some(code::PIN_DOWNGRADE)
        );
        assert_eq!(c("0.4.250", Some("0.4.250")), None, "not refused");
        assert_eq!(c("agent-v0.4.251", Some("0.4.250")), None);
    }

    /// Review r1 — the CLI's pin is a release tag and nothing else:
    /// `(agent-)?v?N.N.N(-rc.N)?`, ASCII digits, at most 32 characters.
    /// `release_ord` ignores what follows a `-` that is not `rc.N`, strips a
    /// repeated prefix and takes a `+` sign, so each of these ordered as a
    /// release above the device's and went verbatim into the device's
    /// by-tag URL. Each is `pin_unordered` now; the tags still pass.
    #[test]
    fn a_pin_outside_the_release_grammar_is_refused() {
        let c = |pin| cli_pin_refusal(pin, Some("0.4.250")).map(|(c, _)| c);
        for bad in [
            "0.4.251-beta",
            "0.4.251-rc.1-x",
            "0.4.251-rc.1/../../x",
            "0.4.251-",
            "0.4.251-rc.",
            "agent-agent-v0.4.251",
            "vv0.4.251",
            "0.+4.251",
            // 36 characters: past the length bound, digits notwithstanding.
            "0.4.00000000000000000000000000000251",
        ] {
            assert_eq!(c(bad), Some(code::PIN_UNORDERED), "{bad:?}");
        }
        for good in [
            "0.4.251",
            "v0.4.251",
            "agent-0.4.251",
            "agent-v0.4.251",
            "0.4.251-rc.3",
            "agent-v0.4.251-rc.12",
        ] {
            assert_eq!(c(good), None, "{good:?}");
        }
    }

    /// FR-168's field read (2026-12-20) — every pin the grammar accepts goes
    /// out as the tag its release carries, `agent-vN.N.N[-rc.N]`: the device
    /// looks the release up by that exact tag, and dropped a bare `0.4.251`
    /// the leg had delivered. The ordering reads the same release in either
    /// form, a tag already canonical is unchanged, and a pin outside the
    /// grammar, past a `u64` or past the bound as its tag has none.
    #[test]
    fn every_accepted_pin_goes_out_as_its_release_tag() {
        for (pin, tag) in [
            ("0.4.251", "agent-v0.4.251"),
            ("v0.4.251", "agent-v0.4.251"),
            ("agent-0.4.251", "agent-v0.4.251"),
            ("agent-v0.4.251", "agent-v0.4.251"),
            ("0.4.251-rc.3", "agent-v0.4.251-rc.3"),
            ("v0.4.251-rc.3", "agent-v0.4.251-rc.3"),
            ("agent-0.4.251-rc.3", "agent-v0.4.251-rc.3"),
            ("agent-v0.4.251-rc.12", "agent-v0.4.251-rc.12"),
            // Leading zeros: the numbers `release_ord` orders.
            ("0.04.0251", "agent-v0.4.251"),
            ("agent-v0.4.251-rc.007", "agent-v0.4.251-rc.7"),
            // Up to the bound, the tag included.
            (
                "1.2.3-rc.1111111111111111",
                "agent-v1.2.3-rc.1111111111111111",
            ),
        ] {
            assert_eq!(canonical_release_tag(pin).as_deref(), Some(tag), "{pin:?}");
            assert_eq!(
                canonical_release_tag(tag).as_deref(),
                Some(tag),
                "a tag is its own: {tag:?}"
            );
            assert_eq!(
                release_ord(pin),
                release_ord(tag),
                "{pin:?} orders as {tag:?}"
            );
            assert!(tag.len() <= UpdateAuditEvent::MAX_PIN, "{tag:?}");
            assert_eq!(cli_release_tag(pin).as_deref(), Ok(tag), "{pin:?}");
        }
        for bad in [
            "",
            "latest",
            "nightly",
            "0.4",
            "0.4.251.1",
            "0.4.251-beta",
            "0.4.251-rc.",
            "agent-agent-v0.4.251",
            "vv0.4.251",
            " 0.4.251",
            // Past a u64.
            "0.4.99999999999999999999",
            // In the grammar at 28 characters, its tag 35: past the bound.
            "1.1.1-rc.1111111111111111111",
        ] {
            assert_eq!(canonical_release_tag(bad), None, "{bad:?}");
            assert_eq!(
                cli_release_tag(bad).map_err(|(c, _)| c),
                Err(code::PIN_UNORDERED),
                "{bad:?}"
            );
        }
    }

    /// FR-168 (the operator's ruling of 2026-12-21) — a pin the device
    /// already runs, in any spelling the grammar accepts, is answered
    /// `up_to_date` and sent nothing: `--pin 0.4.251` and `--pin v0.4.251`
    /// to a device on 0.4.251 re-installed it twice in the field. A newer
    /// pin is pushed as before, an older one is `pin_downgrade` as before.
    /// The pin is read as the leg reads it, as its release tag.
    #[test]
    fn a_pin_the_device_already_runs_is_up_to_date_and_sends_nothing() {
        let origin = ObjectId::new();
        let on = |version: &str| agent(ObjectId::new(), Some(version), &["update-wait"]);
        let leg = |pin: &str, a: &Agent| {
            let tag = cli_release_tag(pin).expect("a pin in the grammar");
            target_refusal(origin, 1, a, Some(&tag), None, true)
        };
        let current = on("0.4.251");
        for pin in ["0.4.251", "v0.4.251", "agent-0.4.251", "agent-v0.4.251"] {
            let (c, reason) = leg(pin, &current).expect("answered, not pushed");
            assert_eq!(c, code::UP_TO_DATE, "{pin:?}");
            assert!(
                reason.contains("0.4.251") && reason.contains("agent-v0.4.251"),
                "names the version and the pin: {reason}"
            );
            assert!(reason.contains("nothing was sent"), "{reason}");
        }
        assert_eq!(leg("0.4.252", &current), None, "a newer pin is pushed");
        assert_eq!(
            leg("0.4.250", &current).map(|(c, _)| c),
            Some(code::PIN_DOWNGRADE),
            "an older pin is a downgrade, as before"
        );
        // The pure check alone: no version, or one it cannot order, is no
        // answer here (the pin guard has refused it already).
        assert_eq!(pin_up_to_date("agent-v0.4.251", None), None);
        assert_eq!(pin_up_to_date("agent-v0.4.251", Some("dev-build")), None);
        assert_eq!(pin_up_to_date("agent-v0.4.252", Some("0.4.251")), None);
        assert_eq!(
            leg("0.4.251", &agent(ObjectId::new(), None, &["update-wait"])).map(|(c, _)| c),
            Some(code::PIN_UNORDERED),
            "a device with no version is still refused, never up to date"
        );
    }

    /// #5125 — a device that holds a release back is refused only a push that would
    /// bring that one: it names none, and nothing newer is known. The release that
    /// fixes it reaches the device by the same button, and a pin to the held one is
    /// an admin's word that it is to be tried again.
    #[test]
    fn a_held_release_refuses_an_unpinned_push_until_a_newer_one_is_out() {
        let origin = ObjectId::new();
        let mut a = agent(ObjectId::new(), Some("0.4.255"), &["update-wait"]);
        a.capabilities.update_mode = Some("self".into());
        a.capabilities.held_release = serde_json::from_value(serde_json::json!({
            "version": "0.4.256", "cause": "install_failed", "tries": 2,
        }))
        .ok();
        let r = |pin: Option<&str>, newest: Option<&str>| {
            target_refusal(origin, 1, &a, pin, newest, true)
        };
        let (c, reason) = r(None, Some("agent-v0.4.256")).expect("refused");
        assert_eq!(c, "held_back");
        assert!(reason.contains("0.4.256"), "{reason}");
        assert_eq!(r(None, Some("agent-v0.4.257")), None, "a newer one is out");
        assert_eq!(r(None, None), None, "not known here: the device answers");
        assert_eq!(r(Some("agent-v0.4.256"), Some("agent-v0.4.256")), None);
        assert_eq!(r(Some("agent-v0.4.257"), None), None);
    }

    /// #5125 — the refusal's way out works on that device. At the device always; by a pin
    /// from the CLI only where this server would send one: not to a device whose root
    /// helper installs (a Mac, a per-user Linux install), which advertises no
    /// `update-wait`, nor anywhere while the server's update wait is off.
    #[test]
    fn a_held_release_names_the_pin_only_where_it_would_be_sent() {
        let (origin, newest) = (ObjectId::new(), Some("agent-v0.4.256"));
        let holding = |rpc: &[&str]| {
            let mut a = agent(ObjectId::new(), Some("0.4.255"), rpc);
            a.capabilities.held_release = serde_json::from_value(serde_json::json!({
                "version": "0.4.256", "cause": "rolled_back",
            }))
            .ok();
            a
        };
        for (rpc, update_wait, by_pin) in [
            (&["exec", "update-wait"][..], true, true),
            (&["exec", "update-wait"][..], false, false),
            (&["exec"][..], true, false),
        ] {
            let a = holding(rpc);
            let r = |pin| target_refusal(origin, 1, &a, pin, newest, update_wait);
            let (code, said) = r(None).expect("refused");
            assert_eq!(code, "held_back");
            assert!(said.contains("roomlerd self-update --retry-held"), "{said}");
            let named = said.contains("roomler update push <device> --pin 0.4.256");
            assert_eq!(named, by_pin, "{rpc:?} {update_wait}: {said}");
            assert_eq!(r(newest).is_none(), by_pin, "what it says is what is done");
        }
    }

    /// An `-rc.N` pin equals only the same rc: the same rc is `up_to_date`,
    /// a later rc or the final is pushed, an earlier rc is a downgrade, and
    /// an rc pin to the final of its release is a downgrade (the final ranks
    /// above every rc of it).
    #[test]
    fn an_rc_pin_is_up_to_date_only_on_the_same_rc() {
        let origin = ObjectId::new();
        let leg = |pin: &str, version: &str| {
            let a = agent(ObjectId::new(), Some(version), &["update-wait"]);
            let tag = cli_release_tag(pin).expect("a pin in the grammar");
            target_refusal(origin, 1, &a, Some(&tag), None, true).map(|(c, _)| c)
        };
        assert_eq!(leg("0.4.251-rc.2", "0.4.251-rc.2"), Some(code::UP_TO_DATE));
        assert_eq!(
            leg("agent-v0.4.251-rc.02", "0.4.251-rc.2"),
            Some(code::UP_TO_DATE)
        );
        assert_eq!(leg("0.4.251-rc.3", "0.4.251-rc.2"), None, "a later rc");
        assert_eq!(leg("0.4.251", "0.4.251-rc.2"), None, "the final");
        assert_eq!(
            leg("0.4.251-rc.1", "0.4.251-rc.2"),
            Some(code::PIN_DOWNGRADE)
        );
        assert_eq!(leg("0.4.251-rc.2", "0.4.251"), Some(code::PIN_DOWNGRADE));
    }

    /// Where `up_to_date` sits among a target's answers: after the request's
    /// shape (`self_not_alone`) and the pin's refusals, before the device's
    /// own word and the live-work rule, which decide what a push would do,
    /// and nothing is sent to a device that is current. So a device on the
    /// pin with auto-update off, one that cannot wait (a Mac), and any with
    /// the server's wait off are each `up_to_date`; the origin on the pin is
    /// `up_to_date` alone and `self_not_alone` among others.
    #[test]
    fn up_to_date_comes_after_the_pins_refusals_and_before_the_devices_rules() {
        let origin = ObjectId::new();
        let pin = Some("agent-v0.4.251");
        let r = |n, a: &Agent, update_wait| {
            target_refusal(origin, n, a, pin, None, update_wait).map(|(c, _)| c)
        };
        let mut off = agent(ObjectId::new(), Some("0.4.251"), &["update-wait"]);
        off.capabilities.update_mode = Some("off".into());
        assert!(
            device_refusal(&off.capabilities, pin, None).is_some(),
            "the device's own word would refuse a push"
        );
        assert_eq!(r(1, &off, true), Some(code::UP_TO_DATE));
        let mac = agent(ObjectId::new(), Some("0.4.251"), &["exec"]);
        assert_eq!(r(1, &mac, true), Some(code::UP_TO_DATE), "no would_cut");
        let waits = agent(ObjectId::new(), Some("0.4.251"), &["update-wait"]);
        assert_eq!(r(1, &waits, false), Some(code::UP_TO_DATE));
        let me = agent(origin, Some("0.4.251"), &["update-wait"]);
        assert_eq!(r(1, &me, true), Some(code::UP_TO_DATE), "the origin alone");
        assert_eq!(r(2, &me, true), Some(code::SELF_NOT_ALONE));
        // A device behind the pin keeps its rules, as before.
        let mut behind_off = agent(ObjectId::new(), Some("0.4.250"), &["update-wait"]);
        behind_off.capabilities.update_mode = Some("off".into());
        let got = r(1, &behind_off, true);
        assert!(
            got.is_some() && got != Some(code::UP_TO_DATE) && got != Some(code::WOULD_CUT),
            "auto-update off answers its own code: {got:?}"
        );
        let behind_mac = agent(ObjectId::new(), Some("0.4.250"), &["exec"]);
        assert_eq!(r(1, &behind_mac, true), Some(code::WOULD_CUT));
    }

    /// The web road: a pin in the grammar goes out as its release tag (the
    /// field's RED reached a device on either road); any other pin goes out
    /// as asked, as before, for an admin's judgement and `force`.
    #[test]
    fn the_web_road_sends_a_grammar_pin_as_its_release_tag_and_any_other_as_asked() {
        let w = |p: &str| web_pin(Some(p.to_string()));
        assert_eq!(w("0.4.251").as_deref(), Some("agent-v0.4.251"));
        assert_eq!(w("v0.4.251").as_deref(), Some("agent-v0.4.251"));
        assert_eq!(w(" 0.4.251-rc.2 ").as_deref(), Some("agent-v0.4.251-rc.2"));
        assert_eq!(w("agent-v0.4.251").as_deref(), Some("agent-v0.4.251"));
        assert_eq!(w("agent-vNEXT").as_deref(), Some("agent-vNEXT"));
        assert_eq!(w("custom-build").as_deref(), Some("custom-build"));
        assert_eq!(web_pin(None), None);
    }

    /// The live-work rule: only a device that advertises `update-wait`, and
    /// only with `rc.update_wait` on. A Mac, an older agent, a daemon with
    /// `ROOMLERD_UPDATE_DEADLINE=0`: none of them says the verb.
    #[test]
    fn a_push_goes_only_where_it_will_wait() {
        let waits = caps(&["exec", "update-wait"]);
        let cuts = caps(&["exec"]);
        assert_eq!(live_work_refusal(true, &waits), None);
        assert_eq!(
            live_work_refusal(true, &cuts).map(|(c, _)| c),
            Some(code::WOULD_CUT)
        );
        assert_eq!(
            live_work_refusal(false, &waits).map(|(c, _)| c),
            Some(code::WOULD_CUT)
        );
        // Equality, not a prefix.
        assert_eq!(
            live_work_refusal(true, &caps(&["update-wait-v2"])).map(|(c, _)| c),
            Some(code::WOULD_CUT)
        );
    }

    /// One target's refusals in order: the origin only alone, then the pin,
    /// then the device's word, then the live-work rule.
    #[test]
    fn a_targets_refusals_come_in_order() {
        let origin = ObjectId::new();
        let other = ObjectId::new();
        let r = |id, n, pin: Option<&str>, a: &Agent| {
            target_refusal(id, n, a, pin, None, true).map(|(c, _)| c)
        };
        let me = agent(origin, Some("0.4.250"), &["update-wait"]);
        assert_eq!(r(origin, 2, None, &me), Some(code::SELF_NOT_ALONE));
        assert_eq!(r(origin, 1, None, &me), None, "the origin alone is pushed");
        let them = agent(other, Some("0.4.250"), &["update-wait"]);
        assert_eq!(r(origin, 3, None, &them), None);
        assert_eq!(
            r(origin, 3, Some("0.4.2"), &them),
            Some(code::PIN_DOWNGRADE)
        );
        assert_eq!(
            r(origin, 3, Some("latest"), &them),
            Some(code::PIN_UNORDERED)
        );
        let mac = agent(other, Some("0.4.250"), &["exec"]);
        assert_eq!(r(origin, 1, None, &mac), Some(code::WOULD_CUT));
        // FR-67 P7's word comes before the live-work rule, with its own code.
        let mut off = agent(other, Some("0.4.250"), &["update-wait"]);
        off.capabilities.update_mode = Some("off".into());
        let got = r(origin, 1, None, &off);
        assert!(
            got.is_some() && got != Some(code::WOULD_CUT),
            "auto-update off answers its own code: {got:?}"
        );
    }

    #[test]
    fn a_repeated_name_is_named_once() {
        let d = distinct(vec!["a".into(), "b".into(), "a".into()]);
        assert_eq!(d, vec!["a".to_string(), "b".to_string()]);
    }

    /// A request refused as a whole is named on its one row: how many, then
    /// the names as far as the bound reaches, never further.
    #[test]
    fn a_whole_requests_row_names_it_within_the_bound() {
        assert_eq!(named_summary(&[]), "(0 named)");
        assert_eq!(named_summary(&["a".into(), "b".into()]), "(2 named) a, b");
        let many: Vec<String> = (0..1000).map(|i| format!("device-{i}")).collect();
        let s = named_summary(&many);
        assert!(s.starts_with("(1000 named) device-0, device-1, "), "{s}");
        assert!(s.chars().count() <= UpdateAuditEvent::MAX_NAMED + 1, "{s}");
        let huge = vec!["x".repeat(1 << 20)];
        assert!(named_summary(&huge).chars().count() <= UpdateAuditEvent::MAX_NAMED + 1);
    }

    /// What happened, in order, to the fakes below.
    #[derive(Default)]
    struct Trace(Mutex<Vec<String>>);

    impl Trace {
        fn note(&self, s: impl Into<String>) {
            self.0.lock().unwrap().push(s.into());
        }
        fn read(&self) -> Vec<String> {
            self.0.lock().unwrap().clone()
        }
    }

    /// A ledger that notes each write: how many rows, and of those how many
    /// pending; and each completion with its outcome.
    struct FakeLedger<'a>(&'a Trace);
    impl Ledger for FakeLedger<'_> {
        async fn write(&self, rows: &[UpdateAuditEvent]) {
            assert!(rows.iter().all(|r| r.id.is_some()), "ids set first");
            let pending = rows
                .iter()
                .filter(|r| r.not_delivered.as_deref() == Some(UpdateAuditEvent::PENDING))
                .count();
            self.0
                .note(format!("write {} rows, {pending} pending", rows.len()));
        }
        async fn complete(&self, ids: &[ObjectId], d: Delivery) {
            self.0.note(format!(
                "complete {} delivered={} not_delivered={} waits={}",
                ids.len(),
                d.delivered,
                d.not_delivered.unwrap_or("-"),
                d.waits
            ));
        }
    }

    /// A courier whose sockets here hold `here`, and whose other pods hold
    /// `there`.
    struct FakeCourier<'a> {
        trace: &'a Trace,
        here: Vec<ObjectId>,
        there: Vec<ObjectId>,
    }
    impl Courier for FakeCourier<'_> {
        fn send(&self, target: ObjectId, frame: ServerMsg) -> bool {
            assert!(matches!(frame, ServerMsg::UpdateNow { .. }));
            self.trace.note("send");
            self.here.contains(&target)
        }
        async fn on_other_pods(&self, targets: &[ObjectId]) -> HashSet<ObjectId> {
            self.trace
                .note(format!("where are {} undelivered", targets.len()));
            targets
                .iter()
                .filter(|t| self.there.contains(t))
                .copied()
                .collect()
        }
    }

    fn frame() -> ServerMsg {
        Push::with_deadline(None, 25_200).frame()
    }

    fn pushing(target: ObjectId, waits: bool) -> Planned {
        Planned {
            row: UpdateAuditEvent::new(ObjectId::new(), UpdateAuditEvent::CLI),
            send: Some((target, waits)),
        }
    }

    fn refusing() -> Planned {
        let mut row = UpdateAuditEvent::new(ObjectId::new(), UpdateAuditEvent::CLI);
        row.refused_code = Some(code::NOT_FOUND.into());
        Planned { row, send: None }
    }

    /// The record gate, for a whole request: every row in ONE write, the
    /// pushes' pending, BEFORE any frame is sent; ONE read of where the
    /// undelivered devices are; then one completion per outcome.
    #[tokio::test]
    async fn every_row_is_written_before_any_frame_and_completed_per_outcome() {
        let t = Trace::default();
        let (a, b, c, d) = (
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
        );
        let courier = FakeCourier {
            trace: &t,
            here: vec![a, b],
            there: vec![c],
        };
        let got = push_all(
            &FakeLedger(&t),
            &courier,
            vec![
                pushing(a, true),
                refusing(),
                pushing(b, true),
                pushing(c, true),
                pushing(d, false),
            ],
            &frame(),
        )
        .await;
        assert_eq!(
            t.read(),
            vec![
                "write 5 rows, 4 pending".to_string(),
                "send".into(),
                "send".into(),
                "send".into(),
                "send".into(),
                "where are 2 undelivered".into(),
                "complete 2 delivered=true not_delivered=- waits=true".into(),
                "complete 1 delivered=false not_delivered=other_pod waits=false".into(),
                "complete 1 delivered=false not_delivered=offline waits=false".into(),
            ]
        );
        let delivered = Delivery {
            delivered: true,
            not_delivered: None,
            waits: true,
        };
        assert_eq!(got[0], Some(delivered));
        assert_eq!(got[1], None, "a refusal sends nothing");
        assert_eq!(got[2], Some(delivered));
        assert_eq!(got[3].and_then(|d| d.not_delivered), Some(code::OTHER_POD));
        assert_eq!(got[4].and_then(|d| d.not_delivered), Some(code::OFFLINE));
    }

    /// A request of refusals only, or of pushes every socket here took, asks
    /// nothing of the other pods.
    #[tokio::test]
    async fn no_read_of_other_pods_when_nothing_was_missed() {
        let t = Trace::default();
        let a = ObjectId::new();
        let courier = FakeCourier {
            trace: &t,
            here: vec![a],
            there: Vec::new(),
        };
        push_all(
            &FakeLedger(&t),
            &courier,
            vec![refusing(), pushing(a, false)],
            &frame(),
        )
        .await;
        assert_eq!(
            t.read(),
            vec![
                "write 2 rows, 1 pending".to_string(),
                "send".into(),
                "complete 1 delivered=true not_delivered=- waits=false".into(),
            ]
        );
    }

    /// A directory that counts its reads.
    struct FakeDevices {
        rows: Vec<Agent>,
        by_ids: Mutex<usize>,
        listings: Mutex<usize>,
    }
    impl Devices for FakeDevices {
        async fn live_by_ids(&self, ids: &[ObjectId]) -> Vec<Agent> {
            *self.by_ids.lock().unwrap() += 1;
            self.rows
                .iter()
                .filter(|a| a.id.is_some_and(|i| ids.contains(&i)))
                .cloned()
                .collect()
        }
        async fn newest(&self) -> Vec<Agent> {
            *self.listings.lock().unwrap() += 1;
            self.rows.clone()
        }
    }

    /// Review r1 — a request's names resolve as `resolve_exec_target`
    /// resolves one (an id, then an exact, then a case-insensitive name),
    /// with ONE read of the ids and ONE listing however many it names.
    #[tokio::test]
    async fn a_request_reads_its_ids_once_and_lists_once() {
        let (x, y) = (ObjectId::new(), ObjectId::new());
        let mut named_like_an_id = agent(y, Some("0.4.250"), &[]);
        let foreign = ObjectId::new().to_hex();
        named_like_an_id.name = foreign.clone();
        let devices = FakeDevices {
            rows: vec![agent(x, Some("0.4.250"), &[]), named_like_an_id],
            by_ids: Mutex::new(0),
            listings: Mutex::new(0),
        };
        let mut named: Vec<String> = vec![
            x.to_hex(),
            "winhost-a".into(),
            "WINHOST-A".into(),
            foreign.clone(),
        ];
        named.extend((0..996).map(|i| format!("nobody-{i}")));
        let got = resolve_all(&devices, &named).await;
        assert_eq!(*devices.by_ids.lock().unwrap(), 1);
        assert_eq!(*devices.listings.lock().unwrap(), 1);
        let id_of = |i: usize| got[i].as_ref().and_then(|a| a.id);
        assert_eq!(id_of(0), Some(x), "by id");
        assert_eq!(id_of(1), Some(x), "by name");
        assert_eq!(id_of(2), Some(x), "by name, in another case");
        assert_eq!(id_of(3), Some(y), "an id nobody has, then a name");
        assert!(got[4..].iter().all(Option::is_none));

        // Ids alone list nothing.
        let devices = FakeDevices {
            rows: vec![agent(x, Some("0.4.250"), &[])],
            by_ids: Mutex::new(0),
            listings: Mutex::new(0),
        };
        resolve_all(&devices, &[x.to_hex()]).await;
        assert_eq!(*devices.listings.lock().unwrap(), 0);
    }

    /// The CLI's deadline is the periodic budget, never more, never less (D2).
    #[test]
    fn the_cli_deadline_is_the_periodic_budget() {
        assert_eq!(CLI_PUSH_DEADLINE_SECS, 7 * 3600);
        match Push::with_deadline(Some("agent-v0.4.251".into()), CLI_PUSH_DEADLINE_SECS).frame() {
            ServerMsg::UpdateNow {
                pin,
                deadline_secs,
                push_id,
            } => {
                assert_eq!(pin.as_deref(), Some("agent-v0.4.251"));
                assert_eq!(deadline_secs, Some(25_200));
                assert!(push_id.is_some_and(|p| p.len() == 24));
            }
            other => panic!("expected UpdateNow, got {other:?}"),
        }
    }
}
