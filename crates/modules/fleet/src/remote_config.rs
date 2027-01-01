// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! `PUT /api/tenant/{tenant_id}/agent/{agent_id}/desired-config` — record the
//! device config an operator wants, for the agent to reconcile when it next
//! connects, and nudge it now if it is connected. Step 2 of
//! `docs/remote-config.md`.
//!
//! This route writes an INTENT, never a fact. The device is free to ignore it
//! (and does, unless it has opted in via `remote_config_enabled`), so nothing
//! here may be read back as "this device has exec on".

use axum::{
    Json,
    extract::{Path, State},
};
use bson::{DateTime, oid::ObjectId};
use roomler_ai_db::models::role::permissions;
use roomler_ai_remote_control::models::{
    DesiredConfig, RpcCap, parse_pushed_tribool, pushed_tribool_wire,
};
use roomler_ai_services::dao::{agent::DesiredConfigWrite, base::DaoError};
use serde::{Deserialize, Serialize};

use roomler_core::{ApiError, extractors::auth::AuthUser};

use crate::FleetState;

#[derive(Debug, Deserialize)]
pub struct DesiredConfigBody {
    #[serde(default)]
    pub exec_enabled: Option<bool>,
    #[serde(default)]
    pub ssh_enabled: Option<bool>,
    #[serde(default)]
    pub ssh_authorized_keys: Option<Vec<String>>,
    #[serde(default)]
    pub ssh_account_mode: Option<String>,
    #[serde(default)]
    pub ssh_port: Option<u16>,
    #[serde(default)]
    pub encoder_cells_deny: Option<String>,
    #[serde(default)]
    pub fps_deny: Option<String>,
    /// FR-130 P1b — `on`, `off`, or blank (back to the device's default).
    #[serde(default)]
    pub color_description: Option<String>,
    /// FR-132 P1 — `name:gpu` entries, `none`, or blank (clear the device's
    /// key). Passed on unread, as the two denylists above are.
    #[serde(default)]
    pub zero_copy_deny: Option<String>,
    /// FR-135 §7.1 — media path names a session must run on their old code,
    /// `none`, or blank (clear the device's key). Passed on unread, as the
    /// denylists are: the device ignores a name its build does not know.
    #[serde(default)]
    pub rc_media_legacy: Option<String>,
    /// FR-167 D23 — media path names whose new code a session runs early,
    /// `none`, or blank (clear the device's key), in `rc_media_legacy`'s
    /// shape. A list that ADDS a name to the stored one needs `ADMINISTRATOR`
    /// and a device that advertised `media-canary` ([`decide`],
    /// [`media_canary_supported`]); anything else `MANAGE_AGENTS` alone.
    #[serde(default)]
    pub rc_media_canary: Option<String>,
    /// #4947 — the IPv6 host switch: `on`, `off`, or blank (back to the
    /// device's default), read as `color_description` is.
    #[serde(default)]
    pub ice_host_ipv6: Option<String>,
    /// Every other key in the body, kept only to be refused if it is a device
    /// owner's ([`names_a_device_owned_key`], [`DeviceSwitch::named_in`]).
    /// Dropped silently, such a key would answer 200 as if the push had taken.
    /// Never stored or logged.
    #[serde(flatten)]
    pub rest: std::collections::BTreeMap<String, serde_json::Value>,
}

/// ⚠️ `desired` is the SAME projection the listing returns
/// ([`DesiredConfigView`]), not the stored model.
///
/// Returning the model here shipped `{"$oid": …}` / `{"$date": …}` extended
/// JSON — measured against prod on 2026-08-24 — while `GET …/agent` returned
/// hex + RFC3339 for the identical object. The client keeps the WRITE's answer
/// in its store, so its `updated_at` was an object where its own type said
/// string. A write and a read must not describe one object two ways.
///
/// [`DesiredConfigView`]: crate::agent::DesiredConfigView
#[derive(Debug, Serialize)]
pub struct DesiredConfigResponse {
    pub revision: u64,
    pub desired: crate::agent::DesiredConfigView,
}

/// FR-167 D23 — the audit word of an allowed request that another write beat
/// to the store ([`AgentDao::set_desired_config`] is a compare-and-swap on the
/// revision the route read). Not a [`ConfigDenyReason`]: no rule refused it,
/// and the same request sent again is decided against what the other write
/// stored. Answered 409 ([`STALE_REVISION_MESSAGE`]).
///
/// [`AgentDao::set_desired_config`]: roomler_ai_services::dao::agent::AgentDao::set_desired_config
pub const STALE_REVISION: &str = "stale_revision";

/// The audit word of an allowed request whose device was removed between the
/// route's read and its write. Answered 404, as a removed device is.
pub const DEVICE_REMOVED: &str = "device_removed";

/// #4991 (P5) — the audit word of an allowed request whose store failed with a
/// database error. Answered 500, as before the word. Whether it was stored is
/// not known: a write whose answer was lost can have landed, and the device's
/// stored revision says so.
pub const STORE_FAILED: &str = "store_failed";

/// The 409's words. The dialog shows them and reloads the device's row.
pub const STALE_REVISION_MESSAGE: &str = "Another change to this device's configuration was \
     stored while yours was on its way, so yours was not stored. Look at the device's \
     configuration again and save once more";

/// Why a desired-config write was refused. Enumerated rather than stringly
/// typed for the same reason `SshDenyReason` is: every arm has to be auditable,
/// and a refusal nobody can query is a refusal nobody will notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDenyReason {
    /// Not a member, or missing `MANAGE_AGENTS`.
    NotDeviceAdmin,
    /// Asked to change exec without holding `EXEC_DEVICE`.
    CannotGrantExec,
    /// Asked to change SSH without holding `SSH_DEVICE`.
    CannotGrantSsh,
    /// FR-52 — the body names an `external_*` key, which no server may push.
    DeviceOwnedKey,
    /// FR-135 §7.1, FR-138 — the body names one of the device's own switches,
    /// which no server may push. All share one code; the words name the key.
    DeviceOwnedSwitch(DeviceSwitch),
    /// FR-167 D23 — asked to ADD an `rc_media_canary` entry without holding
    /// `ADMINISTRATOR`. Taking entries away needs `MANAGE_AGENTS` alone.
    CannotAddMediaCanary,
    /// FR-167 D23 — asked to ADD an `rc_media_canary` entry for a device
    /// whose last hello did not advertise `media-canary`: its daemon would
    /// drop the field unread and report the push applied.
    MediaCanaryUnsupported,
}

/// A switch that is the device's own: each turns new code on, which is the
/// device's decision or a release's, so no server may push it. A body naming
/// one is refused by the switch's WHOLE name ([`DeviceSwitch::named_in`]).
///
/// FR-167 D23 took `rc_media_canary` off this list: the body has a field for
/// it ([`DesiredConfigBody::rc_media_canary`]), and an added entry is
/// [`decide`]'s, behind `ADMINISTRATOR`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceSwitch {
    /// FR-138 — `rc_sessions_survive_reattach`, a live session kept through
    /// the loss of the control socket. The server stages the fleet through
    /// its resume scope instead.
    SessionsSurviveReattach,
    /// FR-158 P3a — `tunnel_sessions_survive_reattach`, a live tunnel session
    /// kept through the loss of the control socket. The server stages the
    /// fleet through the same resume scope.
    TunnelSessionsSurviveReattach,
}

impl DeviceSwitch {
    const ALL: [Self; 2] = [
        Self::SessionsSurviveReattach,
        Self::TunnelSessionsSurviveReattach,
    ];

    /// The switch's key in the device's config.
    pub fn key(self) -> &'static str {
        match self {
            Self::SessionsSurviveReattach => "rc_sessions_survive_reattach",
            Self::TunnelSessionsSurviveReattach => "tunnel_sessions_survive_reattach",
        }
    }

    /// The switch a body names, by equality: a key that only starts like one,
    /// or that one only starts like, is not it.
    fn named_in(rest: &std::collections::BTreeMap<String, serde_json::Value>) -> Option<Self> {
        Self::ALL.into_iter().find(|s| rest.contains_key(s.key()))
    }
}

impl ConfigDenyReason {
    pub fn wire(self) -> &'static str {
        match self {
            Self::NotDeviceAdmin => "not_device_admin",
            Self::CannotGrantExec => "cannot_grant_exec",
            Self::CannotGrantSsh => "cannot_grant_ssh",
            Self::DeviceOwnedKey => "device_owned_key",
            Self::DeviceOwnedSwitch(_) => "device_owned_switch",
            Self::CannotAddMediaCanary => "cannot_add_media_canary",
            Self::MediaCanaryUnsupported => "media_canary_unsupported",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::NotDeviceAdmin => "Missing MANAGE_AGENTS permission",
            Self::CannotGrantExec => {
                "Enabling exec on a device requires EXEC_DEVICE — you cannot open a door you \
                 cannot walk through"
            }
            Self::CannotGrantSsh => {
                "Changing SSH access on a device requires SSH_DEVICE — you cannot open a door \
                 you cannot walk through"
            }
            Self::DeviceOwnedKey => {
                "External access is the device owner's to set, on the device: no server can \
                 push an external_* key"
            }
            Self::DeviceOwnedSwitch(DeviceSwitch::SessionsSurviveReattach) => {
                "rc_sessions_survive_reattach keeps a live remote session through the loss \
                 of the device's control socket, which is the device's decision or a \
                 release's: no server can push it"
            }
            Self::DeviceOwnedSwitch(DeviceSwitch::TunnelSessionsSurviveReattach) => {
                "tunnel_sessions_survive_reattach keeps a device's live tunnel sessions \
                 through the loss of its control socket, which is the device's decision or \
                 a release's: no server can push it"
            }
            Self::CannotAddMediaCanary => {
                "Adding an rc_media_canary entry turns a media path's new code on in a SYSTEM \
                 or root process before its field proof, and requires ADMINISTRATOR. Taking \
                 entries away (a shorter list, none, or a clear) needs MANAGE_AGENTS alone"
            }
            Self::MediaCanaryUnsupported => {
                "This device's roomlerd is too old to take a pushed rc_media_canary: it would \
                 ignore the entry and report the push applied, and it has no crash guard. \
                 Update the device first; taking entries away works on any version"
            }
        }
    }
}

/// The whole policy, as one pure function so it can be tested without a
/// database and so every refusal has exactly one place to come from.
///
/// `MANAGE_AGENTS` alone is NOT enough. Enabling exec or SSH on a device is
/// *granting a power*, and #600/#605 established the rule that governs
/// granting: **you cannot grant a permission you do not hold.** An admin who
/// lacks `EXEC_DEVICE` must not be able to open exec on a fleet device for
/// somebody else — that is the same escalation those PRs closed, one level of
/// indirection away.
///
/// Both bits are deliberately absent from `DEFAULT_ADMIN`, which is what makes
/// this a real constraint rather than a formality. `ADMINISTRATOR` bypasses, as
/// everywhere else.
pub fn decide(
    caller_permissions: u64,
    current: &DesiredConfig,
    requested: &DesiredConfig,
) -> Result<(), ConfigDenyReason> {
    if !permissions::has(caller_permissions, permissions::MANAGE_AGENTS) {
        return Err(ConfigDenyReason::NotDeviceAdmin);
    }
    // An UNCHANGED family is not a grant, and #600's `check_grant` says so in
    // the same words: it gates `requested & !current & !held` — only bits being
    // ADDED. Without this carve-out the two grant bits stop composing, which is
    // the whole reason they are separate: on a device where one admin manages
    // exec, an `SSH_DEVICE`-only admin cannot edit SSH at all, because the
    // request necessarily re-states the exec field it must not drop. (Omitting
    // it is not an option — an absent key means UNMANAGED, so a partial body
    // would silently delete the other admin's setting.)
    //
    // Deliberately equality, not an escalation analysis. "Is `["A"]` → `["A",
    // "B"]` a grant?" has an obvious answer and "is `console_user` → `daemon`?"
    // does too, but the general form is a per-field judgement call and getting
    // one wrong opens a hole. Byte-identical is unambiguous, and it is exactly
    // the case that was blocked.
    if !requested.same_exec_as(current)
        && requested.touches_exec()
        && !permissions::has(caller_permissions, permissions::EXEC_DEVICE)
    {
        return Err(ConfigDenyReason::CannotGrantExec);
    }
    if !requested.same_ssh_as(current)
        && requested.touches_ssh()
        && !permissions::has(caller_permissions, permissions::SSH_DEVICE)
    {
        return Err(ConfigDenyReason::CannotGrantSsh);
    }
    // FR-167 D23 — an ADDED `rc_media_canary` entry turns a media path's new
    // code on in a SYSTEM or root process before its field proof: the half of
    // FR-132 decision 1 to narrow, so `ADMINISTRATOR` alone may push it. Its
    // worst case is a path that crashes a daemon nothing restarts, which then
    // leaves the control plane until a person reaches it. A shorter list,
    // `none`, a clear and not managed only take new code away, and the same
    // names add nothing: `MANAGE_AGENTS` is enough for those, as for
    // `rc_media_legacy`. Against the STORED list, as sets of whole names
    // (`DesiredConfig::adds_media_canary`), so from not managed every name is
    // an add.
    //
    // ⚠️ `ADMINISTRATOR`, not a new bit: the key is temporary (FR-167 AC16),
    // a bit stored in role masks is never reused, and `ADMINISTRATOR` already
    // sits outside every managed role below it. Never `MANAGE_AGENTS` "for
    // symmetry" with the legacy list: that would hand code no field has
    // proven, run as SYSTEM or root, to every `DEFAULT_ADMIN` row.
    if requested.adds_media_canary(current)
        && !permissions::has(caller_permissions, permissions::ADMINISTRATOR)
    {
        return Err(ConfigDenyReason::CannotAddMediaCanary);
    }
    Ok(())
}

/// FR-167 D23 — the device half of an added `rc_media_canary` entry: the
/// device's last hello must have advertised `media-canary`
/// (`RpcCap::MediaCanary`), as FR-52's `decide_approval` reads its own verb.
///
/// A daemon without the verb drops the unknown field (its `DesiredConfig`
/// denies no unknown field) and reports the push `applied`: a canary the
/// dialog shows on and no session runs, on a device with no crash guard. Only
/// an ADD is refused. A take-away still passes (ruling (f)), but on such a
/// daemon the key does nothing in EITHER direction: an entry in its file (set
/// there by hand, or by a push before a rollback to an older agent) keeps
/// running, and the kill there is `rc_media_legacy`. The view says so with
/// its `ignored` note (`agent::remote_config_view`, review F3), so the 200
/// never reads as a kill that took.
///
/// Read from the row's last hello, all the server knows: an offline device
/// that advertised it takes the add at its next connect.
pub fn media_canary_supported(
    current: &DesiredConfig,
    requested: &DesiredConfig,
    device_advertises: bool,
) -> Result<(), ConfigDenyReason> {
    if requested.adds_media_canary(current) && !device_advertises {
        return Err(ConfigDenyReason::MediaCanaryUnsupported);
    }
    Ok(())
}

/// The route's whole verdict, in the order it asks: the caller's bits
/// ([`decide`]), then a key or switch the body names that is the device's own,
/// then the device half of an added canary entry ([`media_canary_supported`]).
/// One function, so a unit test reads the order the route runs; the route
/// records whatever it answers at its one audit call site.
///
/// The device's build is asked LAST: a caller the bits refuse learns nothing
/// about it here.
fn route_verdict(
    perms: u64,
    current: &DesiredConfig,
    requested: &DesiredConfig,
    rest: &std::collections::BTreeMap<String, serde_json::Value>,
    device_advertises_media_canary: bool,
) -> Result<(), ConfigDenyReason> {
    decide(perms, current, requested)
        .and_then(|()| {
            if names_a_device_owned_key(rest) {
                Err(ConfigDenyReason::DeviceOwnedKey)
            } else if let Some(switch) = DeviceSwitch::named_in(rest) {
                // FR-138, FR-158 — by WHOLE name: a key that only starts like
                // a switch is not it, and a 200 would say a push took that
                // never will.
                Err(ConfigDenyReason::DeviceOwnedSwitch(switch))
            } else {
                Ok(())
            }
        })
        .and_then(|()| media_canary_supported(current, requested, device_advertises_media_canary))
}

/// FR-52 — does a desired-config body name an `external_*` key?
///
/// [`DesiredConfig`] cannot hold one (`no_external_key_is_server_pushable_via_desired_config`),
/// so nothing here could reach a device either way. This is the honest answer
/// to whoever asked: gate 3 is the device owner's opt-in, and a 200 would say a
/// push took that never will. The prefix, not a list: the key that matters is
/// the one added after this was written.
fn names_a_device_owned_key(rest: &std::collections::BTreeMap<String, serde_json::Value>) -> bool {
    rest.keys().any(|k| k.starts_with("external_"))
}

/// FR-130 P1b — a pushed tribool, spelled the one way the device and the
/// dialog read it (`on`, `off`, or blank to clear the device's key), or a 400
/// naming the key. The words `roomler config set` takes are accepted too.
///
/// Unlike the two denylists, which the server passes on unread, a tribool has
/// three meaningful values and nothing else: there is no entry for a device
/// to skip while it applies the rest of the value.
fn pushed_tribool(key: &str, v: &str) -> Result<String, ApiError> {
    parse_pushed_tribool(v)
        .map(|b| pushed_tribool_wire(b).to_string())
        .map_err(|e| ApiError::BadRequest(format!("{key}: {e}")))
}

/// FR-132 P1b — tell a connected device about a save now, with the frame the
/// connect path sends, so a kill switch does not wait for the socket to drop.
///
/// Called after the document is stored, which is what makes a miss harmless: a
/// device that connects at any point after that reads this revision. Best
/// effort for the same reason. Reconcile-on-connect is still what a device
/// converges by, so a lost nudge costs only the wait for it, and nothing here
/// changes what the device will accept: gate 4 is its own to keep, and the
/// report still comes back over its socket.
///
/// Local first; the ctrl lane covers a device homed on another pod, as for a
/// cross-org join. Only "not on this pod" goes that way: a connection that
/// does not read the frame says so here as it does on every connect.
async fn nudge_connected_device(
    state: &FleetState,
    tenant_id: ObjectId,
    agent_id: ObjectId,
    desired: &DesiredConfig,
) {
    // The connect path's rule: a cleared form is nothing to reconcile.
    if desired.is_empty() {
        return;
    }
    match state
        .rc_hub
        .push_desired_config(agent_id, tenant_id, desired.clone())
    {
        Err(roomler_ai_remote_control::error::Error::AgentOffline(_)) => {
            let desired = match serde_json::to_value(desired) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(%e, "desired config did not serialise for the ctrl lane");
                    return;
                }
            };
            crate::ctrl::publish_rc_ctrl(
                state,
                "config_push",
                serde_json::json!({
                    "agent_id": agent_id.to_hex(),
                    "tenant_id": tenant_id.to_hex(),
                    "desired": desired,
                }),
            )
            .await;
        }
        Err(e) => {
            tracing::info!(agent = %agent_id, %e, "desired config not pushed on save");
        }
        Ok(()) => {}
    }
}

pub async fn set_desired_config(
    State(state): State<FleetState>,
    auth: AuthUser,
    Path((tenant_id, agent_id)): Path<(String, String)>,
    Json(body): Json<DesiredConfigBody>,
) -> Result<Json<DesiredConfigResponse>, ApiError> {
    let tid = ObjectId::parse_str(&tenant_id)
        .map_err(|_| ApiError::BadRequest("Invalid tenant_id".to_string()))?;
    let aid = ObjectId::parse_str(&agent_id)
        .map_err(|_| ApiError::BadRequest("Invalid agent_id".to_string()))?;
    // FR-130 P1b — a word no device can read is a malformed body, refused
    // before anything is decided, as a mistyped field is. Recorded, it would
    // leave the device's key as it is, and the device would report the push
    // applied.
    let color_description = body
        .color_description
        .as_deref()
        .map(|v| pushed_tribool("color_description", v))
        .transpose()?;
    // #4947 — the IPv6 host switch, the same kind of word, refused the same way.
    let ice_host_ipv6 = body
        .ice_host_ipv6
        .as_deref()
        .map(|v| pushed_tribool("ice_host_ipv6", v))
        .transpose()?;
    // FR-135 §7.1 — the same for the media-path list's SHAPE: a typo would be
    // written, reported applied, and read by the device as no entry at all.
    // The names are the device build's own, so a later phase's name passes.
    if let Some(v) = body.rc_media_legacy.as_deref() {
        roomler_ai_remote_control::models::check_media_path_list(v)
            .map_err(|e| ApiError::BadRequest(format!("rc_media_legacy: {e}")))?;
    }
    // FR-167 D23 — the canary list takes the same shape, checked the same way.
    if let Some(v) = body.rc_media_canary.as_deref() {
        roomler_ai_remote_control::models::check_media_path_list(v)
            .map_err(|e| ApiError::BadRequest(format!("rc_media_canary: {e}")))?;
    }

    // Membership first: `get_member_permissions` is the membership check too,
    // so a non-member never reaches the policy below.
    let perms = state
        .tenants
        .get_member_permissions(tid, auth.user_id)
        .await?;

    // Tenant-scoped, so an agent id from another org is a 404 rather than a
    // cross-tenant read — and LIVE, so a removed device's tombstone cannot
    // keep taking configuration intents nothing will ever reconcile (#1821).
    // On the primary: the verdict is decided on this read and the write below
    // is a compare-and-swap on its revision (FR-167 D23), so a lagging
    // secondary would only turn a good request into a 409.
    let agent = state
        .agents
        .find_live_in_tenant_on_the_primary(tid, aid)
        .await?;

    let requested = DesiredConfig {
        exec_enabled: body.exec_enabled,
        ssh_enabled: body.ssh_enabled,
        ssh_authorized_keys: body.ssh_authorized_keys,
        ssh_account_mode: body.ssh_account_mode,
        ssh_port: body.ssh_port,
        encoder_cells_deny: body.encoder_cells_deny,
        fps_deny: body.fps_deny,
        color_description,
        zero_copy_deny: body.zero_copy_deny,
        rc_media_legacy: body.rc_media_legacy,
        rc_media_canary: body.rc_media_canary,
        ice_host_ipv6,
        revision: agent.desired_config.revision + 1,
        updated_by: Some(auth.user_id),
        updated_at: Some(DateTime::now()),
    };

    // ONE call site records both arms. `decide` returning a Result rather than
    // a bool is what makes "a new refusal that forgets to audit itself"
    // unrepresentable — the same shape as `agent_ssh::dispatch`.
    let verdict = route_verdict(
        perms,
        &agent.desired_config,
        &requested,
        &body.rest,
        agent.capabilities.has_rpc(RpcCap::MediaCanary),
    );

    // FR-167 D23 — an allowed request is WRITTEN before it is audited, as a
    // compare-and-swap on the revision the verdict was decided on, so the
    // audit row says what happened to it: stored (no word), lost to a write
    // that landed between the read and this one (`stale_revision`, 409), aimed
    // at a device removed meanwhile (`device_removed`, 404), or failed in the
    // database (`store_failed`, 500): that error is answered after the audit
    // call, never before it (#4991, P5). Without the swap, two requests that
    // read one revision both landed: a device admin's re-statement of a canary
    // entry could be stored over an ADMINISTRATOR's `none`, and the kill's
    // nudge was skipped as a revision already sent.
    let write = match verdict {
        Ok(()) => Some(
            state
                .agents
                .set_desired_config(tid, aid, agent.desired_config.revision, &requested)
                .await,
        ),
        Err(_) => None,
    };
    let audit_word = match (&verdict, &write) {
        (Err(reason), _) => Some(reason.wire()),
        (Ok(()), Some(Err(_))) => Some(STORE_FAILED),
        (Ok(()), Some(Ok(DesiredConfigWrite::Stale))) => Some(STALE_REVISION),
        (Ok(()), Some(Ok(DesiredConfigWrite::Gone))) => Some(DEVICE_REMOVED),
        (Ok(()), Some(Ok(DesiredConfigWrite::Stored)) | None) => None,
    };
    if let Err(e) = state
        .config_audit
        .record(tid, aid, auth.user_id, &requested, audit_word)
        .await
    {
        // Best-effort, exactly like ssh_audit: an audit insert must never be
        // what stops a legitimate config change.
        tracing::warn!(%e, "config audit write failed");
    }

    if let Err(reason) = verdict {
        if reason == ConfigDenyReason::DeviceOwnedKey {
            tracing::warn!(
                tenant = %tenant_id, agent = %agent_id, admin = %auth.user_id,
                "desired-config: an external_* key was pushed — refused, it is the device's"
            );
        }
        if let ConfigDenyReason::DeviceOwnedSwitch(switch) = reason {
            tracing::warn!(
                tenant = %tenant_id, agent = %agent_id, admin = %auth.user_id,
                "desired-config: {} was pushed — refused, it is the device's",
                switch.key()
            );
        }
        return Err(ApiError::Forbidden(reason.message().to_string()));
    }

    match write.transpose()? {
        Some(DesiredConfigWrite::Stored) => {}
        Some(DesiredConfigWrite::Stale) => {
            tracing::info!(
                tenant = %tenant_id, agent = %agent_id, admin = %auth.user_id,
                revision = agent.desired_config.revision,
                "desired-config: another write landed after this request's read — 409"
            );
            return Err(ApiError::Conflict(STALE_REVISION_MESSAGE.to_string()));
        }
        // The removal won the race with the lookup above, and nothing was
        // stored.
        Some(DesiredConfigWrite::Gone) | None => return Err(DaoError::NotFound.into()),
    }
    nudge_connected_device(&state, tid, aid, &requested).await;

    Ok(Json(DesiredConfigResponse {
        revision: requested.revision,
        desired: requested.into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use permissions::*;

    fn exec_req() -> DesiredConfig {
        DesiredConfig {
            exec_enabled: Some(true),
            ..Default::default()
        }
    }
    fn ssh_req() -> DesiredConfig {
        DesiredConfig {
            ssh_enabled: Some(true),
            ..Default::default()
        }
    }

    #[test]
    fn a_non_device_admin_is_refused_before_anything_else() {
        assert_eq!(
            decide(DEFAULT_MEMBER, &DesiredConfig::default(), &exec_req()),
            Err(ConfigDenyReason::NotDeviceAdmin)
        );
        // Even an empty request: managing a device's desired config at all is
        // a MANAGE_AGENTS action.
        assert_eq!(
            decide(0, &DesiredConfig::default(), &DesiredConfig::default()),
            Err(ConfigDenyReason::NotDeviceAdmin)
        );
    }

    #[test]
    fn manage_agents_alone_cannot_open_exec_or_ssh() {
        // The whole point. `DEFAULT_ADMIN` carries MANAGE_AGENTS but neither
        // grant bit — so a default admin may rename a device and may not open
        // a root shell on it.
        assert_eq!(
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &exec_req()),
            Err(ConfigDenyReason::CannotGrantExec)
        );
        assert_eq!(
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &ssh_req()),
            Err(ConfigDenyReason::CannotGrantSsh)
        );
    }

    #[test]
    fn holding_the_matching_grant_is_enough() {
        decide(
            DEFAULT_ADMIN | EXEC_DEVICE,
            &DesiredConfig::default(),
            &exec_req(),
        )
        .unwrap();
        decide(
            DEFAULT_ADMIN | SSH_DEVICE,
            &DesiredConfig::default(),
            &ssh_req(),
        )
        .unwrap();
        decide(ADMINISTRATOR, &DesiredConfig::default(), &exec_req()).unwrap();
        decide(ADMINISTRATOR, &DesiredConfig::default(), &ssh_req()).unwrap();
    }

    #[test]
    fn the_grants_do_not_substitute_for_each_other() {
        // EXEC_DEVICE and SSH_DEVICE are separate bits precisely because an
        // SSH session is strictly more than a bounded command.
        assert_eq!(
            decide(
                DEFAULT_ADMIN | EXEC_DEVICE,
                &DesiredConfig::default(),
                &ssh_req()
            ),
            Err(ConfigDenyReason::CannotGrantSsh)
        );
        assert_eq!(
            decide(
                DEFAULT_ADMIN | SSH_DEVICE,
                &DesiredConfig::default(),
                &exec_req()
            ),
            Err(ConfigDenyReason::CannotGrantExec)
        );
    }

    #[test]
    fn every_ssh_key_counts_as_granting_ssh() {
        // Not just `ssh_enabled`: authorized keys decide WHO may connect and
        // `ssh_account_mode` decides what a key-list session may RUN. Handing
        // either out is granting SSH.
        for req in [
            DesiredConfig {
                ssh_authorized_keys: Some(vec!["ssh-ed25519 AAAA…".into()]),
                ..Default::default()
            },
            DesiredConfig {
                ssh_account_mode: Some("daemon".into()),
                ..Default::default()
            },
            DesiredConfig {
                ssh_port: Some(2222),
                ..Default::default()
            },
        ] {
            assert_eq!(
                decide(DEFAULT_ADMIN, &DesiredConfig::default(), &req),
                Err(ConfigDenyReason::CannotGrantSsh),
                "{req:?} must require SSH_DEVICE"
            );
        }
    }

    #[test]
    fn an_untouched_surface_needs_only_manage_agents() {
        // Clearing the form is a legitimate MANAGE_AGENTS action and must not
        // demand grant bits the caller never uses.
        decide(
            DEFAULT_ADMIN,
            &DesiredConfig::default(),
            &DesiredConfig::default(),
        )
        .unwrap();
        assert!(DesiredConfig::default().is_empty());
    }

    /// The WRITE must describe an object the same way the READ does.
    ///
    /// Caught in prod on 2026-08-24: `PUT …/desired-config` answered
    /// `"updated_by":{"$oid":…}` / `"updated_at":{"$date":{"$numberLong":…}}`
    /// while `GET …/agent` returned hex + RFC3339 for the identical object.
    /// The client keeps the write's answer in its store, so its `updated_at`
    /// was an object where its own type said string — the same extended-JSON
    /// trap `SshAuditRow` / `ExecAuditRow` were created to avoid, re-opened by
    /// a response type nobody projected.
    #[test]
    fn the_put_response_is_the_same_shape_the_listing_returns() {
        let requested = DesiredConfig {
            exec_enabled: Some(true),
            // FR-130 P1b — a clear, which must reach the client as `""`: an
            // absent key would read as "not managed", a different request.
            color_description: Some(String::new()),
            revision: 1,
            updated_by: Some(bson::oid::ObjectId::new()),
            updated_at: Some(DateTime::now()),
            ..Default::default()
        };
        let body = DesiredConfigResponse {
            revision: requested.revision,
            desired: requested.into(),
        };
        let json = serde_json::to_string(&body).unwrap();
        assert!(
            !json.contains("$oid") && !json.contains("$date"),
            "extended JSON leaked into the write response: {json}"
        );
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(
            v["desired"]["updated_by"]
                .as_str()
                .is_some_and(|s| s.len() == 24),
            "updated_by must be a 24-char hex id: {json}"
        );
        assert!(
            v["desired"]["updated_at"]
                .as_str()
                .is_some_and(|s| s.contains('T') && s.ends_with('Z')),
            "updated_at must be an RFC3339 string: {json}"
        );
        assert_eq!(
            v["desired"]["color_description"].as_str(),
            Some(""),
            "a clear must stay a clear in the projection: {json}"
        );
    }

    #[test]
    fn the_opt_in_is_not_expressible_here() {
        // `DesiredConfig` has no `remote_config_enabled` field, so the server
        // cannot ask for it. This test exists to fail loudly if someone adds
        // one: serialising a request must never mention it.
        let json = serde_json::to_string(&exec_req()).unwrap();
        assert!(
            !json.contains("remote_config"),
            "the device opt-in must not be server-settable: {json}"
        );
    }

    /// The two grant bits have to COMPOSE, or making them separate was
    /// pointless.
    ///
    /// The PUT replaces the whole `DesiredConfig`, so an SSH admin editing a
    /// device where somebody else manages exec must re-state the exec field —
    /// omitting it means UNMANAGED, which would silently delete the other
    /// admin's setting. Gating on any *mention* therefore locked them out of
    /// the device entirely. Re-stating a value unchanged grants nothing, which
    /// is the same rule `check_grant` applies to role masks: only bits being
    /// ADDED count.
    #[test]
    fn re_stating_another_admins_setting_unchanged_is_not_granting_it() {
        let current = DesiredConfig {
            exec_enabled: Some(true),
            ..Default::default()
        };
        // An SSH_DEVICE-only admin turns SSH on, carrying exec through as-is.
        let requested = DesiredConfig {
            exec_enabled: Some(true),
            ssh_enabled: Some(true),
            ..Default::default()
        };
        decide(DEFAULT_ADMIN | SSH_DEVICE, &current, &requested).unwrap();
    }

    /// …and the carve-out is EQUALITY, nothing looser. The moment the value
    /// actually moves, the bit is required again — including the case that
    /// matters most, flipping exec from off to on.
    #[test]
    fn changing_the_value_still_needs_the_bit() {
        let off = DesiredConfig {
            exec_enabled: Some(false),
            ..Default::default()
        };
        let on = DesiredConfig {
            exec_enabled: Some(true),
            ..Default::default()
        };
        assert_eq!(
            decide(DEFAULT_ADMIN | SSH_DEVICE, &off, &on),
            Err(ConfigDenyReason::CannotGrantExec)
        );
        // Adding a key to an existing list is a change, so it needs SSH_DEVICE
        // even though `ssh_enabled` itself did not move.
        let one_key = DesiredConfig {
            ssh_enabled: Some(true),
            ssh_authorized_keys: Some(vec!["ssh-ed25519 AAAA…A".into()]),
            ..Default::default()
        };
        let two_keys = DesiredConfig {
            ssh_enabled: Some(true),
            ssh_authorized_keys: Some(vec![
                "ssh-ed25519 AAAA…A".into(),
                "ssh-ed25519 AAAA…B".into(),
            ]),
            ..Default::default()
        };
        assert_eq!(
            decide(DEFAULT_ADMIN | EXEC_DEVICE, &one_key, &two_keys),
            Err(ConfigDenyReason::CannotGrantSsh)
        );
        // The whole SSH family counts, not just the key list: an account-mode
        // change on an otherwise-identical request is still an SSH change.
        let daemon = DesiredConfig {
            ssh_account_mode: Some("daemon".into()),
            ..one_key.clone()
        };
        assert_eq!(
            decide(DEFAULT_ADMIN | EXEC_DEVICE, &one_key, &daemon),
            Err(ConfigDenyReason::CannotGrantSsh)
        );
    }

    /// Unmanaging a key is not a grant — it stops asking, and the device keeps
    /// whatever it already has. "Stop managing this device" must not require
    /// bits the caller only needed in order to open something.
    #[test]
    fn clearing_the_form_never_needs_a_grant_bit() {
        let current = DesiredConfig {
            exec_enabled: Some(true),
            ssh_enabled: Some(true),
            ssh_authorized_keys: Some(vec!["ssh-ed25519 AAAA…A".into()]),
            ..Default::default()
        };
        decide(DEFAULT_ADMIN, &current, &DesiredConfig::default()).unwrap();
    }

    /// FR-77 P3 — the cell denylist is the matrix's kill switch, not a
    /// security gate: it only ever REMOVES cells, so a device admin without
    /// either grant bit may push it, and pushing it grants nothing.
    #[test]
    fn the_encoder_denylist_needs_only_manage_agents() {
        let deny = DesiredConfig {
            encoder_cells_deny: Some("hevc_qsv:yuv444,vp9_qsv:yuv444".into()),
            ..Default::default()
        };
        decide(DEFAULT_ADMIN, &DesiredConfig::default(), &deny)
            .expect("MANAGE_AGENTS alone may set the denylist");
        assert!(!deny.touches_exec() && !deny.touches_ssh());
        assert!(!deny.is_empty(), "a denylist-only request is a request");
        assert_eq!(
            decide(0, &DesiredConfig::default(), &deny),
            Err(ConfigDenyReason::NotDeviceAdmin)
        );
    }

    /// FR-119 P2b — the frame-rate denylist is a kill switch the same way:
    /// it only ever REMOVES rates, so `MANAGE_AGENTS` alone may push it.
    #[test]
    fn the_frame_rate_denylist_needs_only_manage_agents() {
        let deny = DesiredConfig {
            fps_deny: Some("hevc_qsv:120,*:144".into()),
            ..Default::default()
        };
        decide(DEFAULT_ADMIN, &DesiredConfig::default(), &deny)
            .expect("MANAGE_AGENTS alone may set the frame-rate denylist");
        assert!(!deny.touches_exec() && !deny.touches_ssh());
        assert!(!deny.is_empty(), "a denylist-only request is a request");
        assert_eq!(
            decide(0, &DesiredConfig::default(), &deny),
            Err(ConfigDenyReason::NotDeviceAdmin)
        );
    }

    /// FR-132 P1 — the GPU-input denylist is FR-118's kill switch, the same
    /// way: it only ever REMOVES a GPU form a device would otherwise open, so
    /// `MANAGE_AGENTS` alone may push it, a clear included, and nothing less
    /// may push any of it.
    #[test]
    fn the_gpu_input_denylist_needs_only_manage_agents() {
        for value in ["hevc_qsv:gpu,av1_nvenc:gpu", "none", ""] {
            let deny = DesiredConfig {
                zero_copy_deny: Some(value.into()),
                ..Default::default()
            };
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &deny)
                .unwrap_or_else(|e| panic!("MANAGE_AGENTS alone may push {value:?}: {e:?}"));
            assert!(!deny.touches_exec() && !deny.touches_ssh(), "{value:?}");
            assert!(
                !deny.is_empty(),
                "{value:?}: a denylist-only request is a request"
            );
            for short in [0, DEFAULT_MEMBER] {
                assert_eq!(
                    decide(short, &DesiredConfig::default(), &deny),
                    Err(ConfigDenyReason::NotDeviceAdmin),
                    "{value:?}"
                );
            }
        }
    }

    /// FR-135 §7.1 — `rc_media_legacy` is every FR-135 phase's kill switch: it
    /// only ever sends a session back to code the device already ran, so
    /// `MANAGE_AGENTS` alone may push it, a clear included, and nothing less may
    /// push any of it. `rc_media_canary`'s added entries are `ADMINISTRATOR`'s
    /// (FR-167 D23, the tests below).
    #[test]
    fn the_media_legacy_list_needs_only_manage_agents() {
        for value in ["media_plan,stats", "none", ""] {
            let push = DesiredConfig {
                rc_media_legacy: Some(value.into()),
                ..Default::default()
            };
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &push)
                .unwrap_or_else(|e| panic!("MANAGE_AGENTS alone may push {value:?}: {e:?}"));
            assert!(!push.touches_exec() && !push.touches_ssh(), "{value:?}");
            assert!(!push.is_empty(), "{value:?}: a clear is a request too");
            for short in [0, DEFAULT_MEMBER] {
                assert_eq!(
                    decide(short, &DesiredConfig::default(), &push),
                    Err(ConfigDenyReason::NotDeviceAdmin),
                    "{value:?}"
                );
            }
        }
    }

    /// An `rc_media_canary` request, every other key not managed.
    fn canary(v: Option<&str>) -> DesiredConfig {
        DesiredConfig {
            rc_media_canary: v.map(str::to_owned),
            ..Default::default()
        }
    }

    /// Every caller below `ADMINISTRATOR` that holds `MANAGE_AGENTS`: a
    /// default admin, one given every grant bit, and every bit there is but
    /// `ADMINISTRATOR`. None of them may add a canary entry.
    const DEVICE_ADMINS_BELOW_ADMINISTRATOR: [u64; 3] = [
        DEFAULT_ADMIN,
        DEFAULT_ADMIN | EXEC_DEVICE | SSH_DEVICE | RECORD_REMOTE_SCREEN,
        ALL & !ADMINISTRATOR,
    ];

    /// FR-167 D23, the ADD row — a request that names an entry the STORED
    /// list lacks needs `ADMINISTRATOR`, and no other bit stands in for it:
    /// not `MANAGE_AGENTS`, not the exec, SSH or recording grant, not all of
    /// them at once. An add from not managed (every name), from `none`, from a
    /// blank, a longer list, a swap, and a name this build may not know (the
    /// device's build decides what a name is; the server counts names).
    /// Below `MANAGE_AGENTS` the first refusal is still the first.
    #[test]
    fn adding_a_media_canary_entry_needs_administrator() {
        for (stored, asked) in [
            (None, "capture_wait"),
            (None, "capture_wait,stats"),
            (Some("none"), "capture_wait"),
            (Some(""), "capture_wait"),
            (Some("stats"), "stats,capture_wait"),
            (Some("stats"), "capture_wait"),
            (Some("stats"), " stats , capture_wait , none "),
            (Some("capture_wait"), "capture_wait,a_later_phase"),
        ] {
            let current = canary(stored);
            let requested = canary(Some(asked));
            assert!(
                requested.adds_media_canary(&current),
                "{stored:?} -> {asked:?} is an add"
            );
            for caller in DEVICE_ADMINS_BELOW_ADMINISTRATOR {
                assert_eq!(
                    decide(caller, &current, &requested),
                    Err(ConfigDenyReason::CannotAddMediaCanary),
                    "{caller:#x}: {stored:?} -> {asked:?}"
                );
            }
            for caller in [ADMINISTRATOR, ALL] {
                decide(caller, &current, &requested).unwrap_or_else(|e| {
                    panic!("{caller:#x} may add: {stored:?} -> {asked:?}: {e:?}")
                });
            }
            for caller in [0, DEFAULT_MEMBER] {
                assert_eq!(
                    decide(caller, &current, &requested),
                    Err(ConfigDenyReason::NotDeviceAdmin),
                    "{caller:#x}: {stored:?} -> {asked:?}"
                );
            }
        }
    }

    /// FR-167 D23, the TAKE-AWAY row — a shorter list, `none`, a clear and
    /// not managed only take new code away, so `MANAGE_AGENTS` alone may push
    /// them, as it may `rc_media_legacy`, and on a device whose agent is too
    /// old to take a canary at all. Below `MANAGE_AGENTS`, still refused:
    /// managing a device's config is a device admin's, the kill included.
    #[test]
    fn taking_media_canary_entries_away_needs_only_manage_agents() {
        let stored = canary(Some("capture_wait,stats"));
        for asked in [
            Some("stats"),
            Some("capture_wait"),
            Some(" stats , none "),
            Some("none"),
            Some(""),
            None,
        ] {
            let requested = canary(asked);
            assert!(!requested.adds_media_canary(&stored), "{asked:?}");
            for caller in DEVICE_ADMINS_BELOW_ADMINISTRATOR {
                route_verdict(caller, &stored, &requested, &Default::default(), false)
                    .unwrap_or_else(|e| {
                        panic!("{caller:#x} may take away, on an old agent: {asked:?}: {e:?}")
                    });
            }
            for caller in [0, DEFAULT_MEMBER] {
                assert_eq!(
                    decide(caller, &stored, &requested),
                    Err(ConfigDenyReason::NotDeviceAdmin),
                    "{caller:#x}: {asked:?}"
                );
            }
        }
    }

    /// FR-167 D23, the UNCHANGED row — the stored names again, however they
    /// are spelled (order, spacing, a repeat, a stray `none`), need nothing
    /// beyond the write's own bit: an admin saving the dialog for another key
    /// re-sends another admin's list, and it is not theirs to grant.
    #[test]
    fn the_stored_media_canary_names_again_need_nothing_extra() {
        let stored = canary(Some("capture_wait,stats"));
        for asked in [
            "capture_wait,stats",
            "stats,capture_wait",
            " stats ,  capture_wait ",
            "stats,stats,capture_wait",
            "capture_wait,stats,none",
        ] {
            let requested = canary(Some(asked));
            assert!(!requested.adds_media_canary(&stored), "{asked:?}");
            route_verdict(
                DEFAULT_ADMIN,
                &stored,
                &requested,
                &Default::default(),
                false,
            )
            .unwrap_or_else(|e| panic!("{asked:?}: {e:?}"));
        }
        // …with another key changed in the same save.
        let mut requested = stored.clone();
        requested.rc_media_legacy = Some("media_plan".into());
        decide(DEFAULT_ADMIN, &stored, &requested).unwrap();
    }

    /// FR-167 D23, the DEVICE row — an add for a device whose last hello did
    /// not advertise `media-canary` is refused, `ADMINISTRATOR` included: its
    /// agent would drop the field unread and report the push applied. The
    /// caller's bits are asked first, so a device admin is told about the
    /// bit, never about the device's build. A take-away needs no verb.
    #[test]
    fn an_added_media_canary_entry_needs_a_device_that_advertised_the_verb() {
        let rest = std::collections::BTreeMap::new();
        let unmanaged = DesiredConfig::default();
        let add = canary(Some("capture_wait"));
        for caller in [ADMINISTRATOR, ALL] {
            assert_eq!(
                route_verdict(caller, &unmanaged, &add, &rest, false),
                Err(ConfigDenyReason::MediaCanaryUnsupported),
                "{caller:#x}"
            );
            route_verdict(caller, &unmanaged, &add, &rest, true).unwrap();
        }
        for caller in DEVICE_ADMINS_BELOW_ADMINISTRATOR {
            for advertises in [false, true] {
                assert_eq!(
                    route_verdict(caller, &unmanaged, &add, &rest, advertises),
                    Err(ConfigDenyReason::CannotAddMediaCanary),
                    "{caller:#x} {advertises}"
                );
            }
        }
        let kill = canary(Some("none"));
        route_verdict(DEFAULT_ADMIN, &add, &kill, &rest, false).unwrap();
    }

    /// FR-167 D23 (d) — `none` and not managed are two requests and stay two:
    /// `none` is managed with no entries, stored and shown and sent as
    /// `none`; not managed is absent from all three. Neither names an entry,
    /// so from either every name is an add.
    #[test]
    fn none_and_not_managed_stay_two_requests() {
        let none = canary(Some("none"));
        let unmanaged = canary(None);
        assert!(!none.is_empty(), "`none` is a request");
        assert!(unmanaged.is_empty(), "not managed is no request");
        let stored = serde_json::to_value(&none).unwrap();
        assert_eq!(stored["rc_media_canary"], serde_json::json!("none"));
        assert!(
            serde_json::to_value(&unmanaged)
                .unwrap()
                .get("rc_media_canary")
                .is_none()
        );
        let shown =
            serde_json::to_value(crate::agent::DesiredConfigView::from(none.clone())).unwrap();
        assert_eq!(shown["rc_media_canary"], serde_json::json!("none"));
        let shown =
            serde_json::to_value(crate::agent::DesiredConfigView::from(unmanaged.clone())).unwrap();
        assert!(shown.get("rc_media_canary").is_none(), "{shown}");
        for from in [&none, &unmanaged] {
            assert!(canary(Some("capture_wait")).adds_media_canary(from));
        }
    }

    /// FR-167 D23 — the canary list is a field of the body now, never left in
    /// its unknown keys, and so never refused as the device's own switch.
    /// The two refusals it can draw have words of their own, each naming its
    /// way forward.
    #[test]
    fn the_media_canary_list_is_a_field_with_refusals_of_its_own() {
        let body: DesiredConfigBody =
            serde_json::from_value(serde_json::json!({ "rc_media_canary": "capture_wait" }))
                .unwrap();
        assert_eq!(body.rc_media_canary.as_deref(), Some("capture_wait"));
        assert!(body.rest.is_empty(), "{:?}", body.rest);
        let refusals = [
            (
                ConfigDenyReason::CannotAddMediaCanary,
                "cannot_add_media_canary",
                ["ADMINISTRATOR", "MANAGE_AGENTS"],
            ),
            (
                ConfigDenyReason::MediaCanaryUnsupported,
                "media_canary_unsupported",
                ["Update the device", "taking entries away"],
            ),
        ];
        for (reason, wire, words) in refusals {
            assert_eq!(reason.wire(), wire);
            for word in words {
                assert!(reason.message().contains(word), "{wire}: {word}");
            }
        }
    }

    /// FR-135 §7.1, FR-138, FR-158 — a body naming one of the device's own
    /// switches is refused by the switch's WHOLE name, under the one code
    /// `device_owned_switch`, in words that name that switch and no other. A
    /// key that only starts like a switch, or that one only starts like, is
    /// not it: `ssh` is a prefix of `ssh-consent`, and the two differ. Nor is
    /// R3's `tunnel_peers_survive_reattach`, a different switch.
    #[test]
    fn a_device_switch_is_refused_by_its_whole_name() {
        let body = |key: &str| {
            std::collections::BTreeMap::from([(key.to_owned(), serde_json::json!(true))])
        };
        for switch in DeviceSwitch::ALL {
            assert_eq!(DeviceSwitch::named_in(&body(switch.key())), Some(switch));
            let reason = ConfigDenyReason::DeviceOwnedSwitch(switch);
            assert_eq!(reason.wire(), "device_owned_switch");
            let words = reason.message();
            assert!(words.starts_with(switch.key()), "{words}");
            for other in DeviceSwitch::ALL.into_iter().filter(|o| *o != switch) {
                assert!(!words.contains(other.key()), "{words}");
            }
        }
        for near in [
            "rc_sessions_survive_reattach_v2",
            "rc_sessions_survive",
            "x_rc_sessions_survive_reattach",
            // FR-167 D23 — no longer a switch: a field of the body.
            "rc_media_canary",
            "rc_media_canary_x",
            "rc_media",
            "tunnel_sessions_survive_reattach_v2",
            "tunnel_sessions_survive",
            "tunnel_peers_survive_reattach",
        ] {
            assert_eq!(DeviceSwitch::named_in(&body(near)), None, "{near}");
        }
    }

    /// FR-130 P1b — the colour-description switch is no gate either: `off`
    /// only removes metadata from the stream, and `on` or a clear writes what
    /// the built-in default writes. So `MANAGE_AGENTS` alone may push any of
    /// the three, a clear included, and nothing less may push any.
    #[test]
    fn the_colour_description_switch_needs_only_manage_agents() {
        for word in ["off", "on", ""] {
            let push = DesiredConfig {
                color_description: Some(word.into()),
                ..Default::default()
            };
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &push)
                .unwrap_or_else(|e| panic!("MANAGE_AGENTS alone may push {word:?}: {e:?}"));
            assert!(!push.touches_exec() && !push.touches_ssh(), "{word:?}");
            assert!(!push.is_empty(), "{word:?}: a clear is a request too");
            for short in [0, DEFAULT_MEMBER] {
                assert_eq!(
                    decide(short, &DesiredConfig::default(), &push),
                    Err(ConfigDenyReason::NotDeviceAdmin),
                    "{word:?}"
                );
            }
        }
    }

    /// FR-130 P1b — the route stores the one spelling the device and the
    /// dialog read, takes the words `roomler config set` takes, and refuses
    /// a word no device could read, naming the key.
    #[test]
    fn a_pushed_tribool_is_stored_in_one_spelling_or_refused() {
        for (given, stored) in [
            ("off", "off"),
            (" OFF ", "off"),
            ("false", "off"),
            ("0", "off"),
            ("on", "on"),
            ("True", "on"),
            ("1", "on"),
            ("yes", "on"),
            ("", ""),
            ("  ", ""),
        ] {
            match pushed_tribool("color_description", given) {
                Ok(s) => assert_eq!(s, stored, "{given:?}"),
                Err(e) => panic!("{given:?} must be stored as {stored:?}: {e}"),
            }
        }
        for unread in ["maybe", "default", "2", "o n"] {
            match pushed_tribool("color_description", unread) {
                Err(ApiError::BadRequest(m)) => {
                    assert!(m.starts_with("color_description: "), "{unread:?}: {m}")
                }
                Err(other) => panic!("{unread:?} must be a 400, got {other}"),
                Ok(s) => panic!("{unread:?} must be refused, got {s:?}"),
            }
        }
    }

    /// #4947 — the IPv6 host switch is no gate either. `off` takes away only
    /// the device's host candidates on its IPv6 addresses, and its IPv4 host,
    /// server-reflexive and relay candidates stay as they were; `on` and a
    /// clear ask for the built-in default (on). So `MANAGE_AGENTS` alone may
    /// push any of the three, a clear included, and nothing less may push
    /// any. Read from JSON, as the route reads a body.
    #[test]
    fn the_ipv6_host_switch_needs_only_manage_agents() {
        for word in ["off", "on", ""] {
            let push: DesiredConfig =
                serde_json::from_value(serde_json::json!({ "ice_host_ipv6": word }))
                    .expect("a document");
            assert!(!push.is_empty(), "{word:?}: a clear is a request too");
            decide(DEFAULT_ADMIN, &DesiredConfig::default(), &push)
                .unwrap_or_else(|e| panic!("MANAGE_AGENTS alone may push {word:?}: {e:?}"));
            for short in [0, DEFAULT_MEMBER] {
                assert_eq!(
                    decide(short, &DesiredConfig::default(), &push),
                    Err(ConfigDenyReason::NotDeviceAdmin),
                    "{word:?}"
                );
            }
        }
    }

    /// #4947 — a body naming the IPv6 host switch is read by a field of its
    /// own. Before, it fell into `rest` with the body's other unknown keys and
    /// was dropped unread, so a push answered 200 having changed nothing. No
    /// device switch is named like it, so the route never refuses it as the
    /// device's own, and the write's answer, the listing's projection, shows
    /// it as the route stored it.
    #[test]
    fn a_body_naming_the_ipv6_host_switch_is_read_and_shown() {
        let body: DesiredConfigBody =
            serde_json::from_value(serde_json::json!({ "ice_host_ipv6": "off" })).expect("a body");
        let unread: Vec<&String> = body.rest.keys().collect();
        assert!(
            unread.is_empty(),
            "a field of the body takes it: {unread:?}"
        );
        assert!(
            DeviceSwitch::ALL.iter().all(|s| s.key() != "ice_host_ipv6"),
            "no device switch is the IPv6 host switch"
        );

        let stored: DesiredConfig = serde_json::from_value(serde_json::json!({
            "ice_host_ipv6": "off",
            "revision": 4,
        }))
        .expect("a stored document");
        let answer = serde_json::to_value(DesiredConfigResponse {
            revision: stored.revision,
            desired: stored.into(),
        })
        .expect("serialises");
        assert_eq!(
            answer["desired"]["ice_host_ipv6"],
            serde_json::json!("off"),
            "{answer}"
        );
    }
}

/// FR-148 P0 step 4b-7 — `path_probe`, the open-time train's switch, is the
/// device's own, as `path_model`, `inflight_budget` and `video_deadline` are.
#[cfg(test)]
mod path_probe_tests {
    use super::*;

    /// The body has no field for it, so a push naming it lands in `rest`,
    /// which the route reads only for a device-owned refusal: it is no
    /// `external_*` key and no `DeviceSwitch`, so it is dropped unread with
    /// the body's other unknown keys, as its siblings are. And
    /// `DesiredConfig`, what the route stores and a device reconciles, cannot
    /// hold it: read with it and written back, it carries none.
    #[test]
    fn desired_config_carries_no_path_probe() {
        let body: DesiredConfigBody = serde_json::from_value(serde_json::json!({
            "exec_enabled": true,
            "path_probe": "open",
        }))
        .expect("a body");
        assert_eq!(body.exec_enabled, Some(true));
        assert_eq!(
            body.rest.get("path_probe"),
            Some(&serde_json::json!("open")),
            "no field of the body takes it"
        );
        assert!(!names_a_device_owned_key(&body.rest));
        assert_eq!(DeviceSwitch::named_in(&body.rest), None);
        let stored: DesiredConfig = serde_json::from_value(serde_json::json!({
            "exec_enabled": true,
            "path_probe": "open",
            "revision": 1,
        }))
        .expect("a desired config");
        let json = serde_json::to_value(&stored).expect("serialises");
        let keys: Vec<&str> = json
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert!(keys.contains(&"exec_enabled"), "{keys:?}");
        assert!(!keys.contains(&"path_probe"), "{keys:?}");
    }
}
