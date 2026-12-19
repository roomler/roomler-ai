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
//!    the switch admits, before the identity gates. The key is the origin
//!    device, which its socket authenticated, so the refusal is attributable,
//!    and no device can grow the log faster than one request a minute.
//! 3. At most [`MAX_TARGETS`] named targets: `too_many_targets`.
//! 4. The origin, LIVE in the socket's org: else `origin_not_allowed`.
//! 5. Its owner a member holding `MANAGE_AGENTS` there, read now: else
//!    `forbidden` (FR-163's rule: an owner who left the org is no principal).
//! 6. The origin's flag: else `origin_not_allowed`.
//! 7. Each target, named, resolved LIVE within the org (`not_found` for a
//!    foreign id); the origin only as the request's sole target
//!    (`self_not_alone`); FR-2's pin guard with no `force` and stricter
//!    (`pin_unordered`); FR-67 P7's device refusal; and the live-work rule:
//!    the push goes only where the device will wait (`rc.update_wait` on and
//!    `update-wait` advertised), else `would_cut`.
//!
//! No permission bit is added (AC7): the right is `MANAGE_AGENTS`, the one
//! the web route asks.
//!
//! ## The record
//!
//! `update_audit` (P1): one row per target per attempt, refusals included,
//! from both roads. The CLI road writes a push's row BEFORE the send, with
//! `not_delivered: pending`, and completes it after ([`push_one`]), so a
//! push that left no row cannot happen even when the pod dies between the
//! two. A request refused as a whole writes a row per named target, except
//! `disabled` (none), `rate_limited` and `too_many_targets` (one each).

use std::time::Duration;

use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
};
use bson::oid::ObjectId;
use roomler_ai_db::models::{UpdateAuditEvent, role::permissions};
use roomler_ai_remote_control::{
    models::{Agent, AgentCaps, CliOrigin, RpcCap, UpdatePushResult},
    signaling::ServerMsg,
};
use roomler_ai_services::dao::{
    base::{DaoError, PaginationParams},
    update_audit::UpdateAuditFilter,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use roomler_core::{ApiError, extractors::auth::AuthUser, guards::require_permission};

use crate::FleetState;
use crate::agent::{PUSH_DEADLINE_MAX_SECS, Push, device_refusal, release_ord};

/// One request per origin per this window (the spec's rate). A test sets
/// `rc.update_request_window`.
pub const REQUEST_WINDOW: Duration = Duration::from_secs(60);

/// The most targets one request may name: the bulk route's page.
pub const MAX_TARGETS: usize = 1000;

/// The CLI leg's deadline: the periodic budget, 7 × 3600 s, always (D2). A
/// CLI push is never harsher than the device's own updater, only sooner when
/// the device is idle. A test sets `rc.update_request_deadline_secs`.
pub const CLI_PUSH_DEADLINE_SECS: u32 = PUSH_DEADLINE_MAX_SECS;

/// The stable codes a caller branches on. A target's refusal from FR-67 P7
/// keeps that refusal's own code (`primary_org`, `auto_update_off`).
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
    /// `not_delivered`: no pod holds the device's socket.
    pub const OFFLINE: &str = "offline";
    /// `not_delivered`: a pod holds it, not the one that answered.
    pub const OTHER_POD: &str = "other_pod";
}

// ────────────────────────────────────────────────────────────────────────────
// The decisions, pure
// ────────────────────────────────────────────────────────────────────────────

/// FR-2's pin guard as the CLI leg reads it: no `force`, and stricter than
/// the web route's [`crate::agent`] `pin_refusal`. A pin [`release_ord`]
/// cannot order, or a device whose reported version it cannot order (or
/// that has reported none), is refused `pin_unordered`: the web route lets
/// an unknown ordering through for an admin's judgement, and a CLI must not,
/// because a daemon that installs in process honours a pin and a Linux
/// package installs over a newer one. An older pin is `pin_downgrade`; the
/// same release is a re-install and allowed.
pub(crate) fn cli_pin_refusal(pin: &str, reported: Option<&str>) -> Option<(&'static str, String)> {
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

/// Every refusal of one resolved target, in order: the origin as one of
/// several targets, the pin, the device's own word (FR-67 P7), and the
/// live-work rule. `None`: push it.
pub(crate) fn target_refusal(
    origin: ObjectId,
    distinct_named: usize,
    agent: &Agent,
    pin: Option<&str>,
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
    {
        return Some(r);
    }
    if let Some(r) = device_refusal(&agent.capabilities) {
        return Some(r);
    }
    live_work_refusal(update_wait, &agent.capabilities)
}

/// The named targets with a repeat dropped (exact strings), in order.
fn distinct(targets: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    targets
        .into_iter()
        .filter(|t| seen.insert(t.clone()))
        .collect()
}

// ────────────────────────────────────────────────────────────────────────────
// The record and the send
// ────────────────────────────────────────────────────────────────────────────

/// Where `update_audit` rows go. Best-effort: a failed write is logged and
/// the push goes on, as for every other audit collection.
pub(crate) trait Ledger {
    /// Write one row; its id, when it was written.
    async fn open(&self, row: &UpdateAuditEvent) -> Option<ObjectId>;
    /// Complete a pending row after its send.
    async fn close(
        &self,
        id: ObjectId,
        delivered: bool,
        not_delivered: Option<&'static str>,
        waits: bool,
    );
    /// The rows of a request refused as a whole.
    async fn refused(&self, rows: &[UpdateAuditEvent]);
}

/// How a frame reaches a device, and where it is when it did not.
pub(crate) trait Courier {
    /// Whether a live socket of the device's on this pod took the frame.
    fn send(&self, target: ObjectId, frame: ServerMsg) -> bool;
    /// For a frame no socket here took: [`code::OTHER_POD`] when another
    /// pod holds the device's presence, else [`code::OFFLINE`].
    async fn whereabouts(&self, target: ObjectId) -> &'static str;
}

/// What one push did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Delivery {
    pub delivered: bool,
    pub not_delivered: Option<&'static str>,
    pub waits: bool,
}

/// One push to one target: the row FIRST, pending; then the send; then the
/// row completed. The order is the point (the spec's record gate): a push
/// that left no row cannot happen, even when the pod dies between the two.
/// `waits_if_delivered`: the device advertises `update-wait`.
pub(crate) async fn push_one<L: Ledger, C: Courier>(
    ledger: &L,
    courier: &C,
    mut row: UpdateAuditEvent,
    target: ObjectId,
    frame: ServerMsg,
    waits_if_delivered: bool,
) -> Delivery {
    row.not_delivered = Some(UpdateAuditEvent::PENDING.to_string());
    let id = ledger.open(&row).await;
    let delivered = courier.send(target, frame);
    let not_delivered = if delivered {
        None
    } else {
        Some(courier.whereabouts(target).await)
    };
    let waits = delivered && waits_if_delivered;
    if let Some(id) = id {
        ledger.close(id, delivered, not_delivered, waits).await;
    }
    Delivery {
        delivered,
        not_delivered,
        waits,
    }
}

/// The ledger and the courier of a running server, for one org.
pub(crate) struct Live<'a> {
    pub state: &'a FleetState,
    pub tenant_id: ObjectId,
}

impl Ledger for Live<'_> {
    async fn open(&self, row: &UpdateAuditEvent) -> Option<ObjectId> {
        if !self.state.settings.rc.update_audit {
            return None;
        }
        match self.state.update_audit.record(row).await {
            Ok(id) => Some(id),
            Err(e) => {
                warn!(tenant = %self.tenant_id, target = ?row.target, road = %row.road, %e,
                    alert = "update_audit_write", "update push: the audit row could not be written; the push goes on");
                None
            }
        }
    }

    async fn close(
        &self,
        id: ObjectId,
        delivered: bool,
        not_delivered: Option<&'static str>,
        waits: bool,
    ) {
        if let Err(e) = self
            .state
            .update_audit
            .complete(id, delivered, not_delivered, waits)
            .await
        {
            warn!(tenant = %self.tenant_id, row = %id, %e,
                alert = "update_audit_write", "update push: the audit row could not be completed");
        }
    }

    async fn refused(&self, rows: &[UpdateAuditEvent]) {
        if !self.state.settings.rc.update_audit {
            return;
        }
        if let Err(e) = self.state.update_audit.record_many(rows).await {
            warn!(tenant = %self.tenant_id, rows = rows.len(), %e,
                alert = "update_audit_write", "update push: the refusal rows could not be written");
        }
    }
}

impl Courier for Live<'_> {
    fn send(&self, target: ObjectId, frame: ServerMsg) -> bool {
        // Tenant-scoped: a device another org borrowed is not reachable from
        // this org's request because both know its id.
        self.state
            .rc_hub
            .send_to_agent_in_tenant(target, self.tenant_id, frame)
            .is_ok()
    }

    async fn whereabouts(&self, target: ObjectId) -> &'static str {
        let Some(redis) = &self.state.redis_pubsub else {
            return code::OFFLINE;
        };
        match tokio::time::timeout(
            Duration::from_millis(200),
            redis.agent_presence_foreign(&target.to_hex()),
        )
        .await
        {
            Ok(Ok(Some(_))) => code::OTHER_POD,
            _ => code::OFFLINE,
        }
    }
}

// ────────────────────────────────────────────────────────────────────────────
// The web road's record (P1)
// ────────────────────────────────────────────────────────────────────────────

/// A web push's row for one target, before anything is decided about it.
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
    row.pin = pin.map(str::to_string);
    row.force = force;
    row
}

/// A web push the route refused for this target, as its row.
pub(crate) async fn record_web_refusal(state: &FleetState, mut row: UpdateAuditEvent, code: &str) {
    row.refused_code = Some(code.to_string());
    let live = Live {
        state,
        tenant_id: row.tenant_id,
    };
    live.open(&row).await;
}

/// A web push about to be sent: its row, pending. The id, when written.
pub(crate) async fn open_web_push(
    state: &FleetState,
    mut row: UpdateAuditEvent,
    push: &Push,
) -> Option<ObjectId> {
    row.deadline_secs = Some(push.deadline_secs);
    row.push_id = Some(push.push_id.clone());
    row.not_delivered = Some(UpdateAuditEvent::PENDING.to_string());
    let live = Live {
        state,
        tenant_id: row.tenant_id,
    };
    live.open(&row).await
}

/// A web push sent: its row completed.
pub(crate) async fn close_web_push(
    state: &FleetState,
    tenant_id: ObjectId,
    id: Option<ObjectId>,
    target: ObjectId,
    delivered: bool,
    waits: bool,
) {
    let Some(id) = id else { return };
    let live = Live { state, tenant_id };
    let not_delivered = if delivered {
        None
    } else {
        Some(live.whereabouts(target).await)
    };
    live.close(id, delivered, not_delivered, waits).await;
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

/// A CLI row for one named target, before anything is decided about it.
fn cli_row(
    tenant_id: ObjectId,
    caller: Option<ObjectId>,
    origin: ObjectId,
    request_id: &str,
    named: &str,
    pin: Option<&str>,
) -> UpdateAuditEvent {
    let mut row = UpdateAuditEvent::new(tenant_id, UpdateAuditEvent::CLI);
    row.caller = caller;
    row.origin_agent_id = Some(origin);
    row.request_id = Some(request_id.to_string());
    row.target_named = Some(UpdateAuditEvent::clamp_named(named));
    row.pin = pin.map(str::to_string);
    row
}

/// Rows for a request refused as a whole, one per named target.
fn refused_rows(
    tenant_id: ObjectId,
    caller: Option<ObjectId>,
    origin: ObjectId,
    request_id: &str,
    named: &[String],
    pin: Option<&str>,
    code: &str,
) -> Vec<UpdateAuditEvent> {
    named
        .iter()
        .map(|n| {
            let mut row = cli_row(tenant_id, caller, origin, request_id, n, pin);
            row.refused_code = Some(code.to_string());
            row
        })
        .collect()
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
    // 1. The switch. Off writes no row: the leg does not exist.
    if !rc.update_request {
        return refuse(
            &request_id,
            code::DISABLED,
            "the server's update push from the CLI is off (rc.update_request)",
        );
    }
    let live = Live { state, tenant_id };
    let pin = pin.map(|p| p.trim().to_string()).filter(|p| !p.is_empty());
    let named = distinct(targets);

    // 2. The rate, charged to every request the switch admits.
    if !state.update_request_limiter.check(origin_agent_id, 1) {
        let mut row = cli_row(
            tenant_id,
            None,
            origin_agent_id,
            &request_id,
            &format!("({} named)", named.len()),
            pin.as_deref(),
        );
        row.refused_code = Some(code::RATE_LIMITED.to_string());
        live.refused(std::slice::from_ref(&row)).await;
        return refuse(
            &request_id,
            code::RATE_LIMITED,
            "one update push per origin per minute: wait, then ask again",
        );
    }

    // 3. The size.
    if named.len() > MAX_TARGETS {
        let mut row = cli_row(
            tenant_id,
            None,
            origin_agent_id,
            &request_id,
            &format!("({} named)", named.len()),
            pin.as_deref(),
        );
        row.refused_code = Some(code::TOO_MANY_TARGETS.to_string());
        live.refused(std::slice::from_ref(&row)).await;
        return refuse(
            &request_id,
            code::TOO_MANY_TARGETS,
            format!(
                "{} targets named, at most {MAX_TARGETS} a request",
                named.len()
            ),
        );
    }

    // 4. The origin, LIVE in this org: a removed device has no principal and
    //    no flag, whatever its tombstone says.
    let origin = match state
        .agents
        .find_live_in_tenant(tenant_id, origin_agent_id)
        .await
    {
        Ok(a) => a,
        Err(e) => {
            live.refused(&refused_rows(
                tenant_id,
                None,
                origin_agent_id,
                &request_id,
                &named,
                pin.as_deref(),
                code::ORIGIN_NOT_ALLOWED,
            ))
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
        live.refused(&refused_rows(
            tenant_id,
            Some(owner),
            origin_agent_id,
            &request_id,
            &named,
            pin.as_deref(),
            code::FORBIDDEN,
        ))
        .await;
        info!(tenant = %tenant_id, origin = %origin_agent_id, owner = %owner, %reason,
            "update push (cli): refused, forbidden");
        return refuse(&request_id, code::FORBIDDEN, reason);
    }

    // 6. The origin's flag.
    if !origin.cli_origin.update_push {
        live.refused(&refused_rows(
            tenant_id,
            Some(owner),
            origin_agent_id,
            &request_id,
            &named,
            pin.as_deref(),
            code::ORIGIN_NOT_ALLOWED,
        ))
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

    // 7. Each target.
    let deadline = rc
        .update_request_deadline_secs
        .unwrap_or(CLI_PUSH_DEADLINE_SECS);
    let push = Push::with_deadline(pin.clone(), deadline);
    let mut results = Vec::with_capacity(named.len());
    let mut pushed = std::collections::HashSet::new();
    let (mut delivered, mut refused) = (0usize, 0usize);
    for n in &named {
        let mut row = cli_row(
            tenant_id,
            Some(owner),
            origin_agent_id,
            &request_id,
            n,
            pin.as_deref(),
        );
        let Some(agent) = crate::socket::resolve_exec_target(state, tenant_id, n).await else {
            row.refused_code = Some(code::NOT_FOUND.to_string());
            live.open(&row).await;
            refused += 1;
            results.push(refused_result(
                n,
                None,
                code::NOT_FOUND,
                format!("no device named {n:?} in this organization"),
            ));
            continue;
        };
        let Some(aid) = agent.id else { continue };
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
            rc.update_wait,
        ) {
            row.refused_code = Some(c.to_string());
            live.open(&row).await;
            refused += 1;
            results.push(refused_result(n, Some(&agent), c, reason));
            continue;
        }
        row.deadline_secs = Some(push.deadline_secs);
        row.push_id = Some(push.push_id.clone());
        let waits_if_delivered = agent.capabilities.has_rpc(RpcCap::UpdateWait);
        let d = push_one(&live, &live, row, aid, push.frame(), waits_if_delivered).await;
        if d.delivered {
            delivered += 1;
        }
        results.push(UpdatePushResult {
            target: n.clone(),
            agent_id: Some(aid.to_hex()),
            name: Some(agent.name.clone()),
            delivered: d.delivered,
            not_delivered: d.not_delivered.map(str::to_string),
            waits: d.waits,
            push_id: Some(push.push_id.clone()),
            deadline_secs: Some(push.deadline_secs),
            refused: None,
            reason: None,
        });
    }
    info!(
        tenant = %tenant_id, origin = %origin_agent_id, owner = %owner, %request_id,
        requested = named.len(), delivered, refused, pin = ?push.pin,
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
/// newest first, from both roads. `MANAGE_AGENTS`, the right a push needs.
pub async fn audit(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    Query(q): Query<UpdateAuditQuery>,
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
    /// pin is `pin_downgrade`; the same or a newer one is allowed. The web
    /// route's guard lets the first three through; the CLI's never does.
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
        assert_eq!(c("0.4.250", Some("0.4.250")), None, "a re-install");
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
            target_refusal(id, n, a, pin, true).map(|(c, _)| c)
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

    struct FakeLedger<'a>(&'a Trace, bool);
    impl Ledger for FakeLedger<'_> {
        async fn open(&self, row: &UpdateAuditEvent) -> Option<ObjectId> {
            self.0.note(format!(
                "open {}",
                row.not_delivered.as_deref().unwrap_or("-")
            ));
            self.1.then(ObjectId::new)
        }
        async fn close(
            &self,
            _id: ObjectId,
            delivered: bool,
            not_delivered: Option<&'static str>,
            waits: bool,
        ) {
            self.0.note(format!(
                "close delivered={delivered} not_delivered={} waits={waits}",
                not_delivered.unwrap_or("-")
            ));
        }
        async fn refused(&self, _rows: &[UpdateAuditEvent]) {}
    }

    struct FakeCourier<'a>(&'a Trace, bool, &'static str);
    impl Courier for FakeCourier<'_> {
        fn send(&self, _target: ObjectId, frame: ServerMsg) -> bool {
            assert!(matches!(frame, ServerMsg::UpdateNow { .. }));
            self.0.note("send");
            self.1
        }
        async fn whereabouts(&self, _target: ObjectId) -> &'static str {
            self.0.note("whereabouts");
            self.2
        }
    }

    fn frame() -> ServerMsg {
        Push::with_deadline(None, 25_200).frame()
    }

    /// The record gate: the row is written, pending, BEFORE the frame is
    /// sent, and completed after it with what the send did.
    #[tokio::test]
    async fn the_row_is_written_pending_before_the_send() {
        let t = Trace::default();
        let row = UpdateAuditEvent::new(ObjectId::new(), UpdateAuditEvent::CLI);
        let d = push_one(
            &FakeLedger(&t, true),
            &FakeCourier(&t, true, code::OFFLINE),
            row,
            ObjectId::new(),
            frame(),
            true,
        )
        .await;
        assert_eq!(
            t.read(),
            vec![
                "open pending".to_string(),
                "send".into(),
                "close delivered=true not_delivered=- waits=true".into(),
            ]
        );
        assert_eq!(
            d,
            Delivery {
                delivered: true,
                not_delivered: None,
                waits: true
            }
        );
    }

    /// A frame no socket here took: where the device is, on the row and in
    /// the answer, and nothing waits.
    #[tokio::test]
    async fn a_push_no_socket_took_says_where_the_device_is() {
        let t = Trace::default();
        let row = UpdateAuditEvent::new(ObjectId::new(), UpdateAuditEvent::CLI);
        let d = push_one(
            &FakeLedger(&t, true),
            &FakeCourier(&t, false, code::OTHER_POD),
            row,
            ObjectId::new(),
            frame(),
            true,
        )
        .await;
        assert_eq!(
            t.read(),
            vec![
                "open pending".to_string(),
                "send".into(),
                "whereabouts".into(),
                "close delivered=false not_delivered=other_pod waits=false".into(),
            ]
        );
        assert_eq!(d.not_delivered, Some(code::OTHER_POD));
        assert!(!d.waits);
    }

    /// A row that could not be written does not stop the push: the push
    /// goes on with its tracing line, as every audit write does.
    #[tokio::test]
    async fn a_failed_row_does_not_stop_the_push() {
        let t = Trace::default();
        let row = UpdateAuditEvent::new(ObjectId::new(), UpdateAuditEvent::CLI);
        let d = push_one(
            &FakeLedger(&t, false),
            &FakeCourier(&t, true, code::OFFLINE),
            row,
            ObjectId::new(),
            frame(),
            false,
        )
        .await;
        assert_eq!(t.read(), vec!["open pending".to_string(), "send".into()]);
        assert!(d.delivered && !d.waits);
    }

    /// The CLI's deadline is the periodic budget, never more, never less (D2).
    #[test]
    fn the_cli_deadline_is_the_periodic_budget() {
        assert_eq!(CLI_PUSH_DEADLINE_SECS, 7 * 3600);
        match Push::with_deadline(Some("0.4.251".into()), CLI_PUSH_DEADLINE_SECS).frame() {
            ServerMsg::UpdateNow {
                pin,
                deadline_secs,
                push_id,
            } => {
                assert_eq!(pin.as_deref(), Some("0.4.251"));
                assert_eq!(deadline_secs, Some(25_200));
                assert!(push_id.is_some_and(|p| p.len() == 24));
            }
            other => panic!("expected UpdateNow, got {other:?}"),
        }
    }
}
