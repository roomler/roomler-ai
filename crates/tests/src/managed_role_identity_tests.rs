// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! A managed role is the row it was seeded as, whatever it is called.
//!
//! Two things are decided by which managed role a row is: what an invite that
//! names no role gives, and the mask the boot reconcile raises a row to. So:
//! - a managed or default role keeps its name, whoever asks;
//! - an invite that names no role gives the seeded default role, whatever
//!   the org's rows are called;
//! - the reconcile gives a row nothing for a name it was not seeded with;
//! - a bit the org added to its default role is granted only by an inviter
//!   who holds it.
//!
//! Positive control: a custom role is still renamed, a managed role still
//! takes the edits it took, and a plain invite still makes a plain member.

use bson::{doc, oid::ObjectId};
use roomler_ai_db::models::role::{ManagedRole, RoleReconcileEvent, permissions};
use serde_json::{Value, json};

use crate::fixtures::seed::{SeededTenant, SeededUser};
use crate::fixtures::test_app::TestApp;
use crate::tunnel_policy_permission_tests::{call, person_with_role};

fn org(seeded: &SeededTenant, tail: &str) -> String {
    format!("/api/tenant/{}{tail}", seeded.tenant_id)
}

async fn role_named(app: &TestApp, seeded: &SeededTenant, name: &str) -> bson::Document {
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    app.db
        .collection::<bson::Document>("roles")
        .find_one(doc! { "tenant_id": tid, "name": name })
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("no `{name}` role"))
}

async fn role_id(app: &TestApp, seeded: &SeededTenant, name: &str) -> String {
    let row = role_named(app, seeded, name).await;
    row.get_object_id("_id").unwrap().to_hex()
}

/// The mask of one role row, by its id.
async fn mask_of(app: &TestApp, role: &str) -> u64 {
    let row = app
        .db
        .collection::<bson::Document>("roles")
        .find_one(doc! { "_id": ObjectId::parse_str(role).unwrap() })
        .await
        .unwrap()
        .unwrap();
    row.get_i64("permissions").unwrap() as u64
}

/// Write to a role's row directly, as no route does.
async fn set_row(app: &TestApp, role: &str, set: bson::Document) {
    let done = app
        .db
        .collection::<bson::Document>("roles")
        .update_one(
            doc! { "_id": ObjectId::parse_str(role).unwrap() },
            doc! { "$set": set },
        )
        .await
        .unwrap();
    assert_eq!(done.matched_count, 1);
}

async fn outsider(app: &TestApp, seeded: &SeededTenant, tag: &str) -> SeededUser {
    let slug = &seeded.tenant_slug;
    app.register_user(
        &format!("{tag}@{slug}.test"),
        &format!("{slug}_{tag}"),
        tag,
        "Person123!",
        None,
        None,
    )
    .await
}

/// `inviter` sends an invite that names no role and `joiner` redeems it; the
/// joiner's mask in the org.
async fn join_by_plain_invite(
    app: &TestApp,
    seeded: &SeededTenant,
    inviter: &SeededUser,
    joiner: &SeededUser,
) -> u64 {
    let (status, invite) = call(
        app,
        "POST",
        &org(seeded, "/invite"),
        &inviter.access_token,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 201, "a plain invite: {invite}");
    let code = invite["code"].as_str().unwrap();
    let (status, body) = call(
        app,
        "POST",
        &format!("/api/invite/{code}/accept"),
        &joiner.access_token,
        None,
    )
    .await;
    assert_eq!(status, 200, "the invite is redeemed: {body}");
    app.state
        .tenants
        .get_member_permissions(
            ObjectId::parse_str(&seeded.tenant_id).unwrap(),
            ObjectId::parse_str(&joiner.id).unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn a_managed_role_keeps_its_name_whoever_asks() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("mrname").await;
    let admin = person_with_role(&app, &seeded, "deputy", "admin").await;

    for (who, token) in [
        ("an admin", &admin.access_token),
        ("the owner", &seeded.admin.access_token),
    ] {
        for name in ["owner", "admin", "moderator", "member", "guest"] {
            let id = role_id(&app, &seeded, name).await;
            // With another edit in the same body: nothing of it is written.
            let (status, body) = call(
                &app,
                "PUT",
                &org(&seeded, &format!("/role/{id}")),
                token,
                Some(json!({ "name": format!("{name}-old"), "position": 77 })),
            )
            .await;
            assert_eq!(status, 403, "{who} renames `{name}`: {body}");
            let row = role_named(&app, &seeded, name).await;
            assert_ne!(row.get_i64("position").ok(), Some(77), "{who}, `{name}`");
        }
    }

    // An editor sends the whole role back: the same name is no rename.
    let member = role_id(&app, &seeded, "member").await;
    let (status, body) = call(
        &app,
        "PUT",
        &org(&seeded, &format!("/role/{member}")),
        &admin.access_token,
        Some(json!({ "name": "member", "description": "Everyone" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let row = role_named(&app, &seeded, "member").await;
    assert_eq!(row.get_str("description").unwrap(), "Everyone");

    // And a role the org made is renamed as before.
    let (status, role) = call(
        &app,
        "POST",
        &org(&seeded, "/role"),
        &admin.access_token,
        Some(json!({ "name": "greeter", "permissions": permissions::SEND_MESSAGES })),
    )
    .await;
    assert_eq!(status, 200, "{role}");
    let greeter = role["id"].as_str().unwrap();
    let (status, body) = call(
        &app,
        "PUT",
        &org(&seeded, &format!("/role/{greeter}")),
        &admin.access_token,
        Some(json!({ "name": "host" })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(role_id(&app, &seeded, "host").await, greeter);

    // But never to a system role's name, nor made with one, also where the
    // org's own row does not carry it any more.
    let guest = role_id(&app, &seeded, "guest").await;
    set_row(&app, &guest, doc! { "name": "visitor" }).await;
    for (method, path) in [
        ("PUT", org(&seeded, &format!("/role/{greeter}"))),
        ("POST", org(&seeded, "/role")),
    ] {
        let (status, body) = call(
            &app,
            method,
            &path,
            &seeded.admin.access_token,
            Some(json!({ "name": "guest" })),
        )
        .await;
        assert_eq!(status, 409, "{method}: {body}");
    }
    assert_eq!(role_id(&app, &seeded, "host").await, greeter);
}

#[tokio::test]
async fn an_invite_that_names_no_role_gives_the_seeded_default_whatever_the_names_say() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("mrinvite").await;
    let admin = person_with_role(&app, &seeded, "deputy", "admin").await;

    let first = outsider(&app, &seeded, "first").await;
    assert_eq!(
        join_by_plain_invite(&app, &seeded, &admin, &first).await,
        permissions::DEFAULT_MEMBER
    );

    // Rows that are not called what they were seeded as.
    let (owner, member) = (
        role_id(&app, &seeded, "owner").await,
        role_id(&app, &seeded, "member").await,
    );
    set_row(&app, &member, doc! { "name": "member-old" }).await;
    set_row(&app, &owner, doc! { "name": "member" }).await;

    let second = outsider(&app, &seeded, "second").await;
    assert_eq!(
        join_by_plain_invite(&app, &seeded, &admin, &second).await,
        permissions::DEFAULT_MEMBER,
        "an invite that names no role gives the seeded default role"
    );

    // The direct add falls back to the same role.
    let third = outsider(&app, &seeded, "third").await;
    let (status, body) = call(
        &app,
        "POST",
        &org(&seeded, "/member"),
        &admin.access_token,
        Some(json!({ "user_id": third.id })),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let mask = app
        .state
        .tenants
        .get_member_permissions(
            ObjectId::parse_str(&seeded.tenant_id).unwrap(),
            ObjectId::parse_str(&third.id).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mask, permissions::DEFAULT_MEMBER);
}

#[tokio::test]
async fn the_reconcile_gives_a_row_nothing_for_a_name_it_was_not_seeded_with() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("mrrecon").await;
    let other = app.seed_tenant("mrrecon2").await;

    let (owner, admin) = (
        role_id(&app, &seeded, "owner").await,
        role_id(&app, &seeded, "admin").await,
    );
    set_row(&app, &owner, doc! { "name": "owner-old" }).await;
    set_row(&app, &admin, doc! { "name": "owner" }).await;

    // Another org's own `owner` row at the very same stored mask, and owed
    // the same bits: the write must tell the two apart, not only the report.
    let real = role_id(&app, &other, "owner").await;
    set_row(
        &app,
        &real,
        doc! { "permissions": permissions::DEFAULT_ADMIN as i64 },
    )
    .await;

    app.state.tenants.reconcile_managed_roles().await.unwrap();

    assert_eq!(
        mask_of(&app, &admin).await,
        ManagedRole::by_name("admin").unwrap().permissions,
        "a row seeded as `admin` keeps the mask of its own definition"
    );
    assert_eq!(
        mask_of(&app, &real).await,
        permissions::ALL,
        "a real `owner` row still reaches its definition"
    );
}

#[tokio::test]
async fn the_reconcile_tells_admin_and_moderator_apart_by_their_seeding() {
    let app = TestApp::spawn().await;
    let swapped = app.seed_tenant("mrswap").await;
    let fine = app.seed_tenant("mrfine").await;
    let def = |name: &str| ManagedRole::by_name(name).unwrap().permissions;

    // The two rows change names with each other: the flags cannot tell.
    let (admin, moderator) = (
        role_id(&app, &swapped, "admin").await,
        role_id(&app, &swapped, "moderator").await,
    );
    set_row(&app, &admin, doc! { "name": "was-admin" }).await;
    set_row(&app, &moderator, doc! { "name": "admin" }).await;
    set_row(&app, &admin, doc! { "name": "moderator" }).await;

    // Nothing is written, so nothing is reported or recorded as granted.
    let groups = app.state.tenants.reconcile_managed_roles().await.unwrap();
    for g in &groups {
        assert_eq!(g.gained(), 0, "`{}` at {:#x}", g.name, g.stored);
    }
    let audit = app
        .db
        .collection::<bson::Document>(RoleReconcileEvent::COLLECTION);
    assert_eq!(audit.count_documents(doc! {}).await.unwrap(), 0);

    // An org as it was seeded, whose `admin` stands at the same stored mask
    // and is owed the same bits.
    let real = role_id(&app, &fine, "admin").await;
    set_row(&app, &real, doc! { "permissions": def("moderator") as i64 }).await;

    app.state.tenants.reconcile_managed_roles().await.unwrap();

    assert_eq!(mask_of(&app, &moderator).await, def("moderator"));
    assert_eq!(mask_of(&app, &admin).await, def("admin"));
    assert_eq!(
        mask_of(&app, &real).await,
        def("moderator") | def("admin"),
        "an `admin` row that is as it was seeded still reaches its definition"
    );
    let row = audit
        .find_one(doc! { "role": "admin" })
        .await
        .unwrap()
        .expect("the grant left no record");
    assert_eq!(
        row.get_i64("rows").unwrap(),
        1,
        "only the row it was given to"
    );
}

#[tokio::test]
async fn a_reserved_bit_on_the_default_role_stops_no_invite() {
    // What the reconcile of an earlier definition left on stored rows. It
    // grants nothing, so an inviter who lacks it still invites.
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("mrreserved").await;
    let admin = person_with_role(&app, &seeded, "deputy", "admin").await;
    let member = role_id(&app, &seeded, "member").await;
    let stored = permissions::DEFAULT_MEMBER | permissions::KNOWHOW_VIEW;
    set_row(&app, &member, doc! { "permissions": stored as i64 }).await;

    let joiner = outsider(&app, &seeded, "joiner").await;
    assert_eq!(
        join_by_plain_invite(&app, &seeded, &admin, &joiner).await,
        stored
    );
}

#[tokio::test]
async fn a_bit_the_org_added_to_its_default_role_is_granted_only_by_a_holder() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("mrbit").await;
    let admin = person_with_role(&app, &seeded, "deputy", "admin").await;

    // Sent while the default role was as seeded, redeemed after it was not.
    let (status, earlier) = call(
        &app,
        "POST",
        &org(&seeded, "/invite"),
        &admin.access_token,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 201, "{earlier}");

    let member = role_id(&app, &seeded, "member").await;
    let (status, body) = call(
        &app,
        "PUT",
        &org(&seeded, &format!("/role/{member}")),
        &seeded.admin.access_token,
        Some(json!({ "permissions": permissions::DEFAULT_MEMBER | permissions::EXEC_DEVICE })),
    )
    .await;
    assert_eq!(status, 200, "the owner adds a bit to `member`: {body}");

    let (status, body) = call(
        &app,
        "POST",
        &org(&seeded, "/invite"),
        &admin.access_token,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("EXEC_DEVICE"),
        "{body}"
    );
    let (status, body): (u16, Value) = call(
        &app,
        "POST",
        &org(&seeded, "/invite/batch"),
        &admin.access_token,
        Some(json!({ "invites": [{}] })),
    )
    .await;
    assert_eq!((status, body["failed"].as_u64()), (201, Some(1)), "{body}");

    let joiner = outsider(&app, &seeded, "joiner").await;
    let code = earlier["code"].as_str().unwrap();
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/invite/{code}/accept"),
        &joiner.access_token,
        None,
    )
    .await;
    assert_eq!(status, 409, "the earlier invite: {body}");

    // The owner holds it, so the owner's plain invite works.
    assert_eq!(
        join_by_plain_invite(&app, &seeded, &seeded.admin, &joiner).await,
        permissions::DEFAULT_MEMBER | permissions::EXEC_DEVICE
    );
}
