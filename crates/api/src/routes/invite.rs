// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
use axum::{
    Json,
    extract::{Path, Query, State, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bson::oid::ObjectId;
use roomler_ai_services::quota;
use serde::{Deserialize, Serialize};

use crate::{
    core_state::Core,
    error::ApiError,
    extractors::auth::{AuthUser, OptionalAuthUser},
};
use roomler_ai_db::models::{
    Invite, NotificationSource, NotificationType, Tenant, role::permissions,
};
use roomler_ai_services::dao::{
    base::{DaoError, PaginationParams},
    invite::{AskOutcome, CreateInviteParams, InviteDao, InviteEnd},
    user::proven_address,
};
use roomler_core::{
    chosen_text::asked_by_writable,
    notify::{NotifyParams, PushTo, notify_users},
};

// ─── Response types ──────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct InviteInfoResponse {
    pub code: String,
    /// Routes are id-based — without this the invite page's "Go to
    /// {tenant}" button had nothing to link to (it built `/tenant/` → 404).
    pub tenant_id: String,
    pub tenant_name: String,
    pub tenant_slug: String,
    pub inviter_name: String,
    pub is_valid: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub already_member: Option<bool>,
    /// #5442 — this signed-in person, who is not a member, can only get in with
    /// a new invitation, and why. Absent for anyone else and while the invite
    /// works. The page decides by this word, never by a sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_again: Option<AskAgain>,
    /// Whether they asked for one within the last 24 hours. Only for a
    /// signed-in person who is not a member.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked: Option<bool>,
}

/// Why an invite needs a new one in its place ([`needs_new_invite`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AskAgain {
    Expired,
    Revoked,
    Exhausted,
    /// The role it gives is gone, or its sender can no longer give it.
    Role,
}

impl From<InviteEnd> for AskAgain {
    fn from(end: InviteEnd) -> Self {
        match end {
            InviteEnd::Expired => AskAgain::Expired,
            InviteEnd::Revoked => AskAgain::Revoked,
            InviteEnd::Exhausted => AskAgain::Exhausted,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AskInviteResponse {
    pub asked: bool,
}

#[derive(Debug, Serialize)]
pub struct InviteResponse {
    pub id: String,
    pub code: String,
    pub tenant_id: String,
    pub inviter_id: String,
    pub target_email: Option<String>,
    pub max_uses: Option<u32>,
    pub use_count: u32,
    pub status: String,
    pub assign_role_ids: Vec<String>,
    pub expires_at: Option<String>,
    pub created_at: String,
    /// True only when THIS request dispatched an invite email — targeted
    /// invite + a configured email backend. Always serialized (a skipped
    /// false would be indistinguishable from an old server), so the UI can
    /// stop claiming "sent" for invites that only ever existed as links.
    /// List responses report false: the flag describes the create, not the row.
    pub email_sent: bool,
}

#[derive(Debug, Serialize)]
pub struct AcceptInviteResponse {
    pub tenant_id: String,
    pub tenant_name: String,
    pub tenant_slug: String,
}

// ─── Request types ──────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct CreateInviteRequest {
    pub target_email: Option<String>,
    pub max_uses: Option<u32>,
    pub expires_in_hours: Option<u64>,
    #[serde(default)]
    pub assign_role_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct AddMemberRequest {
    /// Exactly one of `user_id` / `email` (FR-11 added the email form: the
    /// members page adds a known account directly, no invite round-trip).
    #[serde(default)]
    pub user_id: Option<String>,
    /// Resolved via the users collection's unique, PROVEN email reservation
    /// — only a verified account can hold an address, so adding by email is
    /// adding a verified account. Unknown address → 404 pointing at Invites.
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub role_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct BatchCreateInviteRequest {
    pub invites: Vec<CreateInviteRequest>,
}

#[derive(Debug, Serialize)]
pub struct BatchInviteResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invite: Option<InviteResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_email: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct BatchCreateInviteResponse {
    pub results: Vec<BatchInviteResult>,
    pub created: usize,
    pub failed: usize,
}

// ─── Public handlers ────────────────────────────────────────────

/// GET /api/invite/{code} — public invite info
pub async fn get_invite_info(
    State(state): State<Core>,
    optional_auth: OptionalAuthUser,
    Path(code): Path<String>,
) -> Result<Json<InviteInfoResponse>, ApiError> {
    let invite = state
        .invites
        .find_by_code(&code)
        .await
        .map_err(|_| ApiError::NotFound("Invite not found".to_string()))?;

    let is_valid = state.invites.validate(&invite).is_ok();

    let tenant = state.tenants.base.find_by_id(invite.tenant_id).await?;
    let inviter = state.users.base.find_by_id(invite.inviter_id).await?;

    let already_member = if let Some(auth) = &optional_auth.0 {
        Some(
            state
                .tenants
                .is_member(invite.tenant_id, auth.user_id)
                .await?,
        )
    } else {
        None
    };

    let status = format!("{:?}", invite.status).to_lowercase();

    let (ask_again, asked) = match &optional_auth.0 {
        Some(auth) if already_member == Some(false) => (
            // A hint for the page. A read that fails here must not take the
            // invite away from someone the page would show it to signed out:
            // without the word the page offers what it always did.
            ask_again_for(&state, &invite, &auth.email)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(%e, "invite: could not tell whether it needs a new one");
                    None
                }),
            Some(InviteDao::asked_lately(&invite, auth.user_id)),
        ),
        _ => (None, None),
    };

    Ok(Json(InviteInfoResponse {
        code: invite.code,
        tenant_id: invite.tenant_id.to_hex(),
        tenant_name: tenant.name,
        tenant_slug: tenant.slug,
        inviter_name: inviter.display_name,
        is_valid,
        status,
        already_member,
        ask_again,
        asked,
    }))
}

/// The roles an invite gives at redemption: those it names that are still
/// roles of its org, in its order. An invite that names none gives the org's
/// default role, `member` (`TenantDao::default_role`, by what it was seeded as
/// and never by its name). [`redeem`] reads it, for both redemption paths.
///
/// The default role's added bits are the inviter's to give, and are asked
/// again here (`role::check_grant_default`): the invite names nothing, so the
/// role may have changed since it was sent. Refused with 409, nothing spent.
///
/// An invite whose named roles are ALL gone is refused with 409 rather than
/// turned into another grant: falling back to `member` would give the person a
/// role the inviter did not choose, and joining with no role would leave a
/// member nobody meant to make. Nothing is spent; the inviter sends a new one.
pub(crate) async fn redeemed_role_ids(
    state: &Core,
    invite: &Invite,
) -> Result<Vec<ObjectId>, ApiError> {
    roles_to_give(state, invite)
        .await?
        .map_err(|refusal| ApiError::Conflict(refusal.to_string()))
}

/// Why an invite that still stands gives no role ([`redeemed_role_ids`]).
enum RoleRefusal {
    SenderCannotGive,
    Gone,
}

impl std::fmt::Display for RoleRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RoleRefusal::SenderCannotGive => {
                "This invitation gives a role its sender cannot give: ask an administrator of \
                 the organization for a new invitation"
            }
            RoleRefusal::Gone => {
                "The role this invitation gives no longer exists in the organization: ask for a \
                 new invitation"
            }
        })
    }
}

/// [`redeemed_role_ids`] with its two refusals as values. The outer error is a
/// read that failed, and says nothing about the invite.
async fn roles_to_give(
    state: &Core,
    invite: &Invite,
) -> Result<Result<Vec<ObjectId>, RoleRefusal>, ApiError> {
    if invite.assign_role_ids.is_empty() {
        let default_role = state.tenants.default_role(invite.tenant_id).await?;
        // An inviter who is no longer a member holds nothing. Another failure
        // is an answer nobody gave, and stays an error.
        let held = match state
            .tenants
            .get_member_permissions(invite.tenant_id, invite.inviter_id)
            .await
        {
            Ok(held) => held,
            Err(DaoError::NotAMember) => 0,
            Err(e) => return Err(e.into()),
        };
        if super::role::check_grant_default(held, &default_role).is_err() {
            return Ok(Err(RoleRefusal::SenderCannotGive));
        }
        return Ok(Ok(vec![default_role.id.ok_or_else(|| {
            ApiError::Internal("the default role has no _id".to_string())
        })?]));
    }
    let org = state
        .tenants
        .org_role_ids_among(invite.tenant_id, &invite.assign_role_ids)
        .await?;
    let kept: Vec<ObjectId> = invite
        .assign_role_ids
        .iter()
        .copied()
        .filter(|r| org.contains(r))
        .collect();
    if kept.is_empty() {
        return Ok(Err(RoleRefusal::Gone));
    }
    Ok(Ok(kept))
}

/// #5442 — whether this invite can let nobody in any more, so that only a new
/// one helps, and why. It asks what the two redemption paths ask:
/// [`InviteDao::ended`] and [`roles_to_give`].
///
/// The plan's member limit is not among the reasons: a new invitation would
/// meet the same limit.
async fn needs_new_invite(state: &Core, invite: &Invite) -> Result<Option<AskAgain>, ApiError> {
    if let Some(end) = InviteDao::ended(invite) {
        return Ok(Some(end.into()));
    }
    Ok(roles_to_give(state, invite)
        .await?
        .is_err()
        .then_some(AskAgain::Role))
}

/// [`needs_new_invite`] for the person signed in as `email`: never for an
/// invite sent to someone else, whose sender did not invite them.
async fn ask_again_for(
    state: &Core,
    invite: &Invite,
    email: &str,
) -> Result<Option<AskAgain>, ApiError> {
    if for_another_address(invite, email) {
        return Ok(None);
    }
    needs_new_invite(state, invite).await
}

fn for_another_address(invite: &Invite, email: &str) -> bool {
    invite.target_email.as_deref().is_some_and(|t| t != email)
}

/// What someone signed in as another address than the invite's is told.
fn wrong_address() -> ApiError {
    ApiError::Forbidden("This invite is for a different email address".to_string())
}

/// Let `user_id`, signed in or signing up as `email`, into the org the invite
/// `code` is for, and answer the org. The ONE way an invite becomes a
/// membership: the accept route and a sign-up with a code
/// (`auth::register`) both end here, so a check added to one binds the other.
///
/// ⚠️ The order is the point. Everything that can refuse is asked before
/// anything is written, and the use is claimed BEFORE the membership is: the
/// claim is the one atomic step, so an invite for one person lets in one
/// person however many redeem it at once. A claim whose membership then cannot
/// be written is given back.
pub(crate) async fn redeem(
    state: &Core,
    code: &str,
    user_id: ObjectId,
    email: &str,
) -> Result<Tenant, ApiError> {
    let invite = state.invites.find_by_code(code).await?;
    let invite_id = invite
        .id
        .ok_or_else(|| ApiError::Internal("the invite has no _id".to_string()))?;

    // Validate the invite is still usable
    state
        .invites
        .validate(&invite)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    // Check target_email constraint
    if for_another_address(&invite, email) {
        return Err(wrong_address());
    }

    // Check not already a member
    if state.tenants.is_member(invite.tenant_id, user_id).await? {
        return Err(ApiError::Conflict(
            "Already a member of this tenant".to_string(),
        ));
    }

    // FR-32 P1b — plan `max_members` cap on the redemption path too.
    // `add_member` is the admin route, this is the one an invitee walks, and
    // leaving this open would make the cap a formality any tenant could route
    // around by sending invite links.
    let tenant = state.tenants.base.find_by_id(invite.tenant_id).await?;
    let used = state.tenants.count_members(invite.tenant_id).await?;
    // FR-102 P4 — through core, which also counts the collision per org.
    if let Err(d) = roomler_core::quota::check(state, &tenant, quota::Limit::MaxMembers, used) {
        return Err(ApiError::Forbidden(d.message()));
    }

    let role_ids = redeemed_role_ids(state, &invite).await?;

    state
        .invites
        .increment_use_count(invite_id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    if let Err(e) = state
        .tenants
        .add_member(invite.tenant_id, user_id, role_ids, Some(invite.inviter_id))
        .await
    {
        if let Err(e) = state.invites.release_use(invite_id).await {
            tracing::warn!(invite = %invite_id, %e, "invite: a use that let nobody in stays spent");
        }
        return Err(e.into());
    }
    state.hooks.org_roles_changed(invite.tenant_id).await;

    Ok(tenant)
}

/// POST /api/invite/{code}/accept — accept invite (requires auth)
pub async fn accept_invite(
    State(state): State<Core>,
    auth: AuthUser,
    Path(code): Path<String>,
) -> Result<Json<AcceptInviteResponse>, ApiError> {
    let tenant = redeem(&state, &code, auth.user_id, &auth.email).await?;

    Ok(Json(AcceptInviteResponse {
        tenant_id: tenant.id.unwrap().to_hex(),
        tenant_name: tenant.name,
        tenant_slug: tenant.slug,
    }))
}

/// POST /api/invite/{code}/ask — #5442: ask for a new invitation in place of
/// one that can let nobody in any more. It gives no access: whoever may invite
/// is told, and decides.
///
/// ⚠️ Anyone with an account and the link can call it, so it is held to one
/// notification a person and to `ASKS_MAX` people, an invite and a day, and to
/// `ASKS_PER_PERSON` invites of the org a person and a day. A second request
/// answers as the first did and tells nobody.
pub async fn ask_for_invite(
    State(state): State<Core>,
    auth: AuthUser,
    Path(code): Path<String>,
) -> Result<Response, ApiError> {
    let invite = state.invites.find_by_code(&code).await?;
    if state
        .tenants
        .is_member(invite.tenant_id, auth.user_id)
        .await?
    {
        return Err(ApiError::Conflict(
            "Already a member of this tenant".to_string(),
        ));
    }
    if for_another_address(&invite, &auth.email) {
        return Err(wrong_address());
    }
    let Some(why) = needs_new_invite(&state, &invite).await? else {
        return Err(ApiError::Conflict(
            "This invitation still works: accept it".to_string(),
        ));
    };

    // Every read before the record: one that fails is an error the person can
    // try again after, and not a request nobody heard of for a day.
    let invite_id = invite
        .id
        .ok_or_else(|| ApiError::Internal("the invite has no _id".to_string()))?;
    let (people, params) = request_notice(&state, &invite, invite_id, why, auth.user_id).await?;

    // A task of its own: a person who closes the page the moment they asked
    // drops this handler, and the record would stand with nobody told.
    let outcome = tokio::spawn(async move {
        let outcome = state
            .invites
            .record_ask(params.tenant_id, invite_id, auth.user_id)
            .await?;
        if outcome == AskOutcome::Recorded {
            let told = notify_users(&state, &params, &people, PushTo::Offline).await;
            tracing::info!(
                invite = %invite_id,
                people = people.len(),
                told,
                "invite: a new one was asked for"
            );
            // "Sent" must not stand for a day over a request nobody heard of.
            if told == 0 {
                state.invites.forget_ask(invite_id, auth.user_id).await?;
                return Err(ApiError::Internal(
                    "the request for a new invitation reached nobody".to_string(),
                ));
            }
        }
        Ok::<_, ApiError>(outcome)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("the request for a new invitation: {e}")))??;

    Ok(match outcome {
        AskOutcome::Recorded | AskOutcome::AskedAlready => {
            Json(AskInviteResponse { asked: true }).into_response()
        }
        AskOutcome::TooMany => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({
                "error": "rate_limited",
                "message": "Too many new invitations were asked for today. Try again tomorrow",
            })),
        )
            .into_response(),
    })
}

/// Who hears that `asker` wants a new invitation, and what they read.
///
/// The sender, while they are a member who may invite; otherwise everyone in
/// the org who may. Never the person who asks: a sender who left can open their
/// own link.
async fn request_notice(
    state: &Core,
    invite: &Invite,
    invite_id: ObjectId,
    why: AskAgain,
    asker: ObjectId,
) -> Result<(Vec<ObjectId>, NotifyParams), ApiError> {
    let tenant = state.tenants.base.find_by_id(invite.tenant_id).await?;
    let user = state.users.base.find_by_id(asker).await?;

    let sender_may_invite = match state
        .tenants
        .get_member_permissions(invite.tenant_id, invite.inviter_id)
        .await
    {
        Ok(held) => permissions::has(held, permissions::INVITE_MEMBERS),
        Err(DaoError::NotAMember) => false,
        Err(e) => return Err(e.into()),
    };
    let mut people = if sender_may_invite {
        vec![invite.inviter_id]
    } else {
        state
            .tenants
            .members_with_permission(invite.tenant_id, permissions::INVITE_MEMBERS)
            .await?
    };
    people.retain(|id| *id != asker);

    // ⚠️ The list shows the title alone, so it holds what the reader needs to
    // answer: the whole address and the org. The name in it is a stranger's text:
    // what the server knows comes first, and the name after it, in quotes.
    let who = asked_by_writable(
        proven_address(&user.email, user.is_verified),
        &user.display_name,
    );
    let which = if sender_may_invite {
        format!("Your invitation to {}", tenant.name)
    } else {
        format!(
            "An invitation to {}, whose sender can no longer invite people,",
            tenant.name
        )
    };
    let state_of_it = match why {
        AskAgain::Expired => "has expired",
        AskAgain::Revoked => "was revoked",
        AskAgain::Exhausted => "has been fully used",
        AskAgain::Role => "gives a role that is gone or that its sender cannot give",
    };
    let params = NotifyParams {
        tenant_id: invite.tenant_id,
        notification_type: NotificationType::Invite,
        title: format!("{who} asks for a new invitation to {}", tenant.name),
        body: format!(
            "{which} {state_of_it}. Asking gave them no access. If you know them, send a new \
             invitation from the Invites page."
        ),
        link: format!("/tenant/{}/invites", invite.tenant_id.to_hex()),
        source: NotificationSource {
            entity_type: "invite".to_string(),
            entity_id: invite_id,
            actor_id: Some(asker),
        },
        ws_type_label: "invite",
    };
    Ok((people, params))
}

// ─── Tenant-scoped handlers (require INVITE_MEMBERS) ───────────

/// FR-11 invite-grid params. Flat (never `#[serde(flatten)]` behind axum
/// `Query`); all optional/defaulted — a parameterless request behaves as
/// before.
#[derive(Debug, Deserialize)]
pub struct InviteListQuery {
    #[serde(default = "invite_default_page")]
    pub page: u64,
    #[serde(default = "invite_default_per_page")]
    pub per_page: u64,
    /// Case-insensitive substring over code/target_email.
    pub q: Option<String>,
    /// Exact status filter: active | expired | revoked | exhausted.
    pub status: Option<String>,
    /// `created_at` (default, desc) | `target_email` | `status`. Unknown → 400.
    pub sort: Option<String>,
    /// `asc` | `desc`.
    pub dir: Option<String>,
}
fn invite_default_page() -> u64 {
    1
}
fn invite_default_per_page() -> u64 {
    25
}

/// GET /api/tenant/{tenant_id}/invite — list tenant invites
pub async fn list_invites(
    State(state): State<Core>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    Query(params): Query<InviteListQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let tid = parse_oid(&tenant_id)?;
    require_invite_permission(&state, tid, auth.user_id).await?;

    let sort = params.sort.as_deref();
    if let Some(k) = sort
        && !matches!(k, "created_at" | "target_email" | "status")
    {
        return Err(ApiError::BadRequest(format!("Unknown sort key: {k}")));
    }
    if let Some(s) = params.status.as_deref()
        && !matches!(s, "active" | "expired" | "revoked" | "exhausted")
    {
        return Err(ApiError::BadRequest(format!("Unknown status: {s}")));
    }
    let desc = match params.dir.as_deref() {
        None | Some("asc") => false,
        Some("desc") => true,
        Some(other) => {
            return Err(ApiError::BadRequest(format!("Unknown dir: {other}")));
        }
    };
    let page_params = PaginationParams {
        page: params.page.max(1),
        per_page: params.per_page.clamp(1, 100),
        before: None,
    };
    let result = state
        .invites
        .list_by_tenant(
            tid,
            &page_params,
            params.q.as_deref(),
            params.status.as_deref(),
            sort,
            desc,
        )
        .await?;

    let items: Vec<InviteResponse> = result.items.into_iter().map(invite_to_response).collect();

    Ok(Json(serde_json::json!({
        "items": items,
        "total": result.total,
        "page": result.page,
        "per_page": result.per_page,
        "total_pages": result.total_pages,
    })))
}

/// POST /api/tenant/{tenant_id}/invite — create invite. `INVITE_MEMBERS` is
/// decided before the body is read (#4254): a caller without it gets the
/// gate's answer whatever the body is, and a holder is answered one that does
/// not parse as the `Json` extractor answered it (`ApiError::JsonBody`).
pub async fn create_invite(
    State(state): State<Core>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    body: Result<Json<CreateInviteRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<InviteResponse>), ApiError> {
    let tid = parse_oid(&tenant_id)?;
    let held = require_invite_permission(&state, tid, auth.user_id).await?;
    let Json(body) = body?;

    let assign_role_ids: Vec<ObjectId> = body
        .assign_role_ids
        .iter()
        .map(|s| parse_oid(s))
        .collect::<Result<Vec<_>, _>>()?;

    // An invite is a DEFERRED grant — whatever it carries lands on whoever
    // redeems it. Gate it where the intent is written, because at redemption
    // the actor is the invitee, who is granting themselves nothing.
    super::role::check_grant_invite(&state, tid, held, &assign_role_ids).await?;

    let expires_in_hours = body.expires_in_hours.or(Some(168)); // default 7 days

    let target_email = body.target_email.clone();

    let invite = state
        .invites
        .create(
            tid,
            auth.user_id,
            CreateInviteParams {
                target_email: body.target_email,
                max_uses: body.max_uses,
                expires_in_hours,
                assign_role_ids,
            },
        )
        .await?;

    let email_sent = if target_email.is_some() {
        let ctx = invite_email_ctx(&state, auth.user_id, tid).await;
        spawn_invite_email(&state, &ctx, &invite)
    } else {
        false
    };

    let mut resp = invite_to_response(invite);
    resp.email_sent = email_sent;
    Ok((StatusCode::CREATED, Json(resp)))
}

/// POST /api/tenant/{tenant_id}/invite/batch — create multiple invites.
/// `INVITE_MEMBERS` is decided before the body is read (#4254), as in
/// [`create_invite`].
pub async fn batch_create_invite(
    State(state): State<Core>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    body: Result<Json<BatchCreateInviteRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<BatchCreateInviteResponse>), ApiError> {
    let tid = parse_oid(&tenant_id)?;
    let held = require_invite_permission(&state, tid, auth.user_id).await?;
    let Json(body) = body?;

    if body.invites.is_empty() {
        return Err(ApiError::BadRequest("No invites provided".to_string()));
    }
    if body.invites.len() > 50 {
        return Err(ApiError::BadRequest(
            "Maximum 50 invites per batch".to_string(),
        ));
    }

    let mut results: Vec<BatchInviteResult> = Vec::with_capacity(body.invites.len());
    // Inviter/tenant display strings are per-REQUEST, not per-item — resolved
    // lazily on the first targeted invite so a link-only batch costs nothing.
    let mut email_ctx: Option<InviteEmailCtx> = None;

    for item in body.invites {
        let assign_role_ids: Result<Vec<ObjectId>, _> =
            item.assign_role_ids.iter().map(|s| parse_oid(s)).collect();

        match assign_role_ids {
            Ok(role_ids) => {
                // Same deferred-grant rule as the single-invite route. Reported
                // per item rather than aborting the batch, matching how this
                // endpoint already reports a bad role id.
                if let Err(e) = super::role::check_grant_invite(&state, tid, held, &role_ids).await
                {
                    results.push(BatchInviteResult {
                        invite: None,
                        error: Some(e.to_string()),
                        target_email: item.target_email,
                    });
                    continue;
                }
                let expires_in_hours = item.expires_in_hours.or(Some(168));
                match state
                    .invites
                    .create(
                        tid,
                        auth.user_id,
                        CreateInviteParams {
                            target_email: item.target_email.clone(),
                            max_uses: item.max_uses,
                            expires_in_hours,
                            assign_role_ids: role_ids,
                        },
                    )
                    .await
                {
                    Ok(invite) => {
                        let email_sent = if invite.target_email.is_some() {
                            if email_ctx.is_none() {
                                email_ctx = Some(invite_email_ctx(&state, auth.user_id, tid).await);
                            }
                            spawn_invite_email(&state, email_ctx.as_ref().unwrap(), &invite)
                        } else {
                            false
                        };
                        let mut resp = invite_to_response(invite);
                        resp.email_sent = email_sent;
                        results.push(BatchInviteResult {
                            invite: Some(resp),
                            error: None,
                            target_email: item.target_email,
                        })
                    }
                    Err(e) => results.push(BatchInviteResult {
                        invite: None,
                        error: Some(e.to_string()),
                        target_email: item.target_email,
                    }),
                }
            }
            Err(e) => results.push(BatchInviteResult {
                invite: None,
                error: Some(e.to_string()),
                target_email: item.target_email,
            }),
        }
    }

    let created = results.iter().filter(|r| r.invite.is_some()).count();
    let failed = results.iter().filter(|r| r.error.is_some()).count();

    Ok((
        StatusCode::CREATED,
        Json(BatchCreateInviteResponse {
            results,
            created,
            failed,
        }),
    ))
}

/// DELETE /api/tenant/{tenant_id}/invite/{invite_id} — revoke invite
pub async fn revoke_invite(
    State(state): State<Core>,
    auth: AuthUser,
    Path((tenant_id, invite_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let tid = parse_oid(&tenant_id)?;
    let iid = parse_oid(&invite_id)?;
    require_invite_permission(&state, tid, auth.user_id).await?;

    state.invites.revoke(iid, tid).await?;

    Ok(Json(serde_json::json!({ "revoked": true })))
}

/// POST /api/tenant/{tenant_id}/member — direct add member.
/// `INVITE_MEMBERS` is decided before the body is read (#4254), as in
/// [`create_invite`].
pub async fn add_member(
    State(state): State<Core>,
    auth: AuthUser,
    Path(tenant_id): Path<String>,
    body: Result<Json<AddMemberRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let tid = parse_oid(&tenant_id)?;
    let held = require_invite_permission(&state, tid, auth.user_id).await?;
    let Json(body) = body?;

    let user_id = match (&body.user_id, &body.email) {
        (Some(uid), None) => parse_oid(uid)?,
        (None, Some(email)) => {
            // Normalized like the auth flows normalize at signup, so the
            // lookup matches how the reservation was written.
            let email = email.trim().to_lowercase();
            let user = state.users.find_by_email(&email).await.map_err(|_| {
                ApiError::NotFound(
                    "No account with that email address — use Invites to bring them in".to_string(),
                )
            })?;
            user.id
                .ok_or_else(|| ApiError::Internal("user missing _id".to_string()))?
        }
        _ => {
            return Err(ApiError::BadRequest(
                "Provide exactly one of user_id or email".to_string(),
            ));
        }
    };

    // Check not already a member
    if state.tenants.is_member(tid, user_id).await? {
        return Err(ApiError::Conflict("User is already a member".to_string()));
    }

    // FR-32 P1b — plan `max_members` cap. Checked AFTER the already-a-member
    // test, so only a NEW seat consumes one; mirrors the device cap's "only NEW
    // rows consume a slot". Established since FR-115 D2
    // (`Limit::is_established`): refused in every `plan_enforcement` mode,
    // `warn` included.
    {
        let tenant = state.tenants.base.find_by_id(tid).await?;
        let used = state.tenants.count_members(tid).await?;
        // FR-102 P4 — through core, which also counts the collision per org.
        if let Err(d) = roomler_core::quota::check(&state, &tenant, quota::Limit::MaxMembers, used)
        {
            return Err(ApiError::Forbidden(d.message()));
        }
    }

    let role_ids: Vec<ObjectId> = if body.role_ids.is_empty() {
        let default_role = state.tenants.default_role(tid).await?;
        vec![default_role.id.unwrap()]
    } else {
        body.role_ids
            .iter()
            .map(|s| parse_oid(s))
            .collect::<Result<Vec<_>, _>>()?
    };

    // Adding a member WITH roles is a grant, and this route is behind
    // `INVITE_MEMBERS` — a much weaker bit than `MANAGE_ROLES`. Without this
    // check the role guard is trivially bypassed: invite a fresh account
    // carrying the `owner` role and log in as it.
    super::role::check_grant_roles(&state, tid, held, &role_ids).await?;

    let member = state
        .tenants
        .add_member(tid, user_id, role_ids, Some(auth.user_id))
        .await?;
    state.hooks.org_roles_changed(tid).await;

    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "id": member.id.unwrap().to_hex(),
            "user_id": member.user_id.to_hex(),
            "tenant_id": member.tenant_id.to_hex(),
        })),
    ))
}

// ─── Helpers ────────────────────────────────────────────────────

/// Display strings the invite email needs, resolved once per request — the
/// batch route reuses one lookup across up to 50 sends.
struct InviteEmailCtx {
    inviter_name: String,
    tenant_name: String,
}

async fn invite_email_ctx(state: &Core, inviter_id: ObjectId, tid: ObjectId) -> InviteEmailCtx {
    let inviter_name = state
        .users
        .base
        .find_by_id(inviter_id)
        .await
        .ok()
        .map(|u| u.display_name)
        .unwrap_or_default();
    let tenant_name = state
        .tenants
        .base
        .find_by_id(tid)
        .await
        .ok()
        .map(|t| t.name)
        .unwrap_or_default();
    InviteEmailCtx {
        inviter_name,
        tenant_name,
    }
}

/// Fire-and-forget invite email. Returns whether a send was actually
/// dispatched. Shared by the single and batch create routes so the two can't
/// drift again — the batch route shipped for months sending nothing while its
/// dialog said "N invites sent".
fn spawn_invite_email(state: &Core, ctx: &InviteEmailCtx, invite: &Invite) -> bool {
    let Some(email_addr) = invite.target_email.clone() else {
        return false;
    };
    let Some(email_svc) = state.email.clone() else {
        // A targeted invite with no email backend used to vanish silently —
        // the id (never the code: the code IS the access grant) gives the
        // operator something to grep for.
        tracing::warn!(
            invite_id = %invite.id.map(|i| i.to_hex()).unwrap_or_default(),
            "invite targets an email address but no email backend is configured — nothing sent"
        );
        return false;
    };
    // The link must land on the SPA origin — every other user-facing mail
    // builds from frontend_url (oauth.base_url is the API origin in dev).
    let invite_url = format!("{}/invite/{}", state.settings.app.frontend_url, invite.code);
    let inviter_name = ctx.inviter_name.clone();
    let tenant_name = ctx.tenant_name.clone();
    tokio::spawn(async move {
        if let Err(e) = email_svc
            .send_invite(&email_addr, &inviter_name, &tenant_name, &invite_url)
            .await
        {
            tracing::warn!(%e, "Failed to send invite email");
        }
    });
    true
}

fn parse_oid(s: &str) -> Result<ObjectId, ApiError> {
    ObjectId::parse_str(s).map_err(|_| ApiError::BadRequest(format!("Invalid ObjectId: {}", s)))
}

/// Returns the caller's own combined mask, so the callers can pass it to
/// `role::check_grant_roles` without a second lookup.
async fn require_invite_permission(
    state: &Core,
    tenant_id: ObjectId,
    user_id: ObjectId,
) -> Result<u64, ApiError> {
    let perms = state
        .tenants
        .get_member_permissions(tenant_id, user_id)
        .await?;
    if !permissions::has(perms, permissions::INVITE_MEMBERS) {
        return Err(ApiError::Forbidden(
            "Missing INVITE_MEMBERS permission".to_string(),
        ));
    }
    Ok(perms)
}

fn invite_to_response(invite: Invite) -> InviteResponse {
    InviteResponse {
        id: invite.id.unwrap().to_hex(),
        code: invite.code,
        tenant_id: invite.tenant_id.to_hex(),
        inviter_id: invite.inviter_id.to_hex(),
        target_email: invite.target_email,
        max_uses: invite.max_uses,
        use_count: invite.use_count,
        status: format!("{:?}", invite.status).to_lowercase(),
        assign_role_ids: invite
            .assign_role_ids
            .iter()
            .map(|id| id.to_hex())
            .collect(),
        expires_at: invite
            .expires_at
            .map(|d| d.try_to_rfc3339_string().unwrap_or_default()),
        created_at: invite
            .created_at
            .try_to_rfc3339_string()
            .unwrap_or_default(),
        email_sent: false,
    }
}
