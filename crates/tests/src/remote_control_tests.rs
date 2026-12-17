// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! Integration tests for the remote-control subsystem.
//!
//! These exercise the REST flow (enroll → list → delete), the JWT audience
//! separation (enrollment vs agent tokens), and the WS handshake that marks an
//! agent row `online` after `rc:agent.hello`.
//!
//! Full SDP/ICE round-trip tests belong in a follow-up once the native agent
//! binary exists — here we verify the surface the browser + agent talk to.

use crate::fixtures::mongo_stall::MongoStall;
use crate::fixtures::test_app::TestApp;
use futures::{SinkExt, StreamExt};
use roomler_ai_remote_control::models::Agent;
use serde_json::{Value, json};
use tokio_tungstenite::{connect_async, tungstenite::Message};

// ────────────────────────────────────────────────────────────────────────────
// REST: enrollment flow
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn enroll_token_requires_auth() {
    let app = TestApp::spawn().await;
    let resp = app
        .client
        .post(app.url("/api/tenant/000000000000000000000000/agent/enroll-token"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
}

#[tokio::test]
async fn enroll_agent_full_round_trip() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcflow1").await;

    // 1. Admin issues an enrollment token.
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let et: Value = resp.json().await.unwrap();
    let enrollment_token = et["enrollment_token"].as_str().unwrap().to_string();
    assert_eq!(et["expires_in"].as_u64().unwrap(), 600);
    assert!(!et["jti"].as_str().unwrap().is_empty());

    // 2. Agent exchanges it for a long-lived agent token.
    let resp = app
        .client
        .post(app.url("/api/agent/enroll"))
        .json(&json!({
            "enrollment_token": enrollment_token,
            "machine_id": "mach-rcflow1-A",
            "machine_name": "Casey's Laptop",
            "os": "linux",
            "agent_version": "0.1.0",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let ej: Value = resp.json().await.unwrap();
    let agent_token = ej["agent_token"].as_str().unwrap();
    let agent_id = ej["agent_id"].as_str().unwrap();
    assert_eq!(ej["tenant_id"].as_str().unwrap(), seeded.tenant_id);
    assert!(!agent_token.is_empty());
    assert_eq!(agent_id.len(), 24); // hex ObjectId

    // 3. Re-enrolling the same machine_id returns the same agent row.
    let resp = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    let et2: Value = resp.json().await.unwrap();
    let resp = app
        .client
        .post(app.url("/api/agent/enroll"))
        .json(&json!({
            "enrollment_token": et2["enrollment_token"].as_str().unwrap(),
            "machine_id": "mach-rcflow1-A",
            "machine_name": "Casey's Laptop (reinstall)",
            "os": "linux",
            "agent_version": "0.1.1",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let ej2: Value = resp.json().await.unwrap();
    assert_eq!(ej2["agent_id"].as_str().unwrap(), agent_id);
}

/// Regression: soft-deleting an agent and re-enrolling the same `machine_id`
/// must rehydrate the existing row (clearing `deleted_at`, refreshing name /
/// os / agent_version) instead of failing with E11000 against the unique
/// `(tenant_id, machine_id)` index. Pre-fix, the unfiltered index treated the
/// soft-deleted tombstone as a duplicate and the second enrollment 409'd.
#[tokio::test]
async fn enroll_revives_soft_deleted_agent() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcrevive").await;

    let (first_agent_id, _) = enroll_helper(&app, &seeded, "mach-rcrevive-A", "corp3").await;

    // Admin soft-deletes the agent.
    app.auth_delete(
        &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, first_agent_id),
        &seeded.admin.access_token,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();

    // Re-enroll the same machine with a NEW name — must succeed (200) and
    // return the same _id.
    let et: Value = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = app
        .client
        .post(app.url("/api/agent/enroll"))
        .json(&json!({
            "enrollment_token": et["enrollment_token"].as_str().unwrap(),
            "machine_id": "mach-rcrevive-A",
            "machine_name": "corp3_laptop",
            "os": "windows",
            "agent_version": "0.2.7",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let revived: Value = resp.json().await.unwrap();
    assert_eq!(revived["agent_id"].as_str().unwrap(), first_agent_id);

    // Admin list now shows the revived row with the new name, and the
    // program that enrolled it. #3565: the row's version is its daemon's own,
    // and this device's daemon has not connected, so it has none yet.
    let list: Value = app
        .auth_get(
            &format!("/api/tenant/{}/agent", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"].as_str().unwrap(), first_agent_id);
    assert_eq!(items[0]["name"].as_str().unwrap(), "corp3_laptop");
    assert_eq!(items[0]["agent_version"].as_str().unwrap(), "");
    assert_eq!(
        items[0]["enrolling_program"],
        json!({ "name": "unknown", "version": "0.2.7" }),
        "a request without the field names only its own version"
    );
}

#[tokio::test]
async fn enroll_rejects_bogus_token() {
    let app = TestApp::spawn().await;
    let resp = app
        .client
        .post(app.url("/api/agent/enroll"))
        .json(&json!({
            "enrollment_token": "not-a-jwt",
            "machine_id": "mach-x",
            "machine_name": "x",
            "os": "linux",
            "agent_version": "0.1.0",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
}

#[tokio::test]
async fn agent_token_rejected_on_enroll_endpoint() {
    // The agent token (aud=agent) must not be usable as an enrollment token —
    // verifies JWT audience separation in AuthService.
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcflow2").await;

    // Enroll one agent to obtain a real agent_token.
    let et: Value = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ej: Value = app
        .client
        .post(app.url("/api/agent/enroll"))
        .json(&json!({
            "enrollment_token": et["enrollment_token"].as_str().unwrap(),
            "machine_id": "mach-cross",
            "machine_name": "cross",
            "os": "linux",
            "agent_version": "0.1.0",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let agent_token = ej["agent_token"].as_str().unwrap();

    // Now try to use the agent_token as an enrollment token — must fail.
    let resp = app
        .client
        .post(app.url("/api/agent/enroll"))
        .json(&json!({
            "enrollment_token": agent_token,
            "machine_id": "mach-cross-2",
            "machine_name": "cross2",
            "os": "linux",
            "agent_version": "0.1.0",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 401);
}

// ────────────────────────────────────────────────────────────────────────────
// REST: agent CRUD
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn list_agents_shows_enrolled_agent() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rclist").await;

    let (_, _) = enroll_helper(&app, &seeded, "mach-rclist-A", "laptop").await;

    let resp = app
        .auth_get(
            &format!("/api/tenant/{}/agent", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let json: Value = resp.json().await.unwrap();
    let items = json["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"].as_str().unwrap(), "laptop");
    // No live WS yet → is_online must be false.
    assert!(!items[0]["is_online"].as_bool().unwrap());
}

#[tokio::test]
async fn delete_agent_removes_from_list() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcdel").await;

    let (agent_id, _) = enroll_helper(&app, &seeded, "mach-rcdel-A", "A").await;

    app.auth_delete(
        &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
        &seeded.admin.access_token,
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap();

    let list: Value = app
        .auth_get(
            &format!("/api/tenant/{}/agent", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 0);
}

/// #1821 — removal is FINAL on every per-device route, not only in the
/// listing. `find_by_id_in_tenant` filtered `{_id, tenant_id}` and nothing
/// else, so after `DELETE` the tombstone still answered `GET` with the whole
/// row and took every per-device WRITE — a stale page holding the id kept
/// editing a device that no longer existed. The lookup every per-device route
/// sits on is live-scoped now, and so are the admin setters underneath it.
///
/// Negative control (recorded on the PR): with the `deleted_at` predicate
/// taken back out of the lookup, this fails at "GET of a removed device"
/// with 200; with it taken out of the setters' filter, at "a setter must
/// not land on a tombstone".
#[tokio::test]
async fn a_removed_device_is_a_404_on_every_per_device_route() {
    use bson::{Bson, doc, oid::ObjectId};
    use reqwest::Method;
    use roomler_ai_remote_control::models::{DesiredConfig, ExecAnchor};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcgone").await;
    let admin = seeded.admin.access_token.clone();
    let (agent_id, _) = enroll_helper(&app, &seeded, "mach-rcgone-A", "Gone box").await;
    let base = format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id);
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let aid = ObjectId::parse_str(&agent_id).unwrap();
    let agents = app.db.collection::<bson::Document>("agents");

    // A second org this admin runs: join-org gates on both orgs before it
    // looks at the device, so with no such org it could never reach the lookup.
    let other_org: Value = app
        .auth_post("/api/tenant", &admin)
        .json(&json!({ "name": "Join target", "slug": "rcgone-join-target" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let other_org = other_org["id"]
        .as_str()
        .expect("the second org")
        .to_string();

    // Every per-device route this locks, with a body each accepts: the
    // writes (settings, the policies, the config intent, the update order, the
    // connect code), a session start (exec, ssh), the orders that would have
    // nothing to reach (cancel, key rotation, join-org, un-anchor) and the
    // reads about the device's future (join-targets, connect-code). The audit
    // reads are NOT here: they are asserted below to still answer. The
    // per-person External access route needs a row to answer at all, and has
    // its own lock (`tombstone_tests`).
    let routes: Vec<(&str, Method, String, Value)> = vec![
        (
            "PUT settings",
            Method::PUT,
            base.clone(),
            json!({ "tags": ["after"] }),
        ),
        (
            "PUT exec-policy",
            Method::PUT,
            format!("{base}/exec-policy"),
            json!({}),
        ),
        (
            "PUT ssh-policy",
            Method::PUT,
            format!("{base}/ssh-policy"),
            json!({}),
        ),
        (
            "PUT desired-config",
            Method::PUT,
            format!("{base}/desired-config"),
            json!({}),
        ),
        (
            "PUT peer-relay-policy",
            Method::PUT,
            format!("{base}/peer-relay-policy"),
            json!({}),
        ),
        (
            "POST update",
            Method::POST,
            format!("{base}/update"),
            json!({}),
        ),
        (
            "POST exec",
            Method::POST,
            format!("{base}/exec"),
            json!({ "command": "true" }),
        ),
        (
            "GET join-targets",
            Method::GET,
            format!("{base}/join-targets"),
            Value::Null,
        ),
        (
            "POST join-org",
            Method::POST,
            format!("{base}/join-org"),
            json!({ "target_tenant_id": other_org }),
        ),
        (
            "POST exec cancel",
            Method::POST,
            format!("{base}/exec/not-a-request/cancel"),
            json!({}),
        ),
        (
            "DELETE exec-anchor",
            Method::DELETE,
            format!("{base}/exec-anchor"),
            Value::Null,
        ),
        (
            "POST ssh",
            Method::POST,
            format!("{base}/ssh"),
            json!({ "public_key": "ssh-ed25519 AAAA test" }),
        ),
        (
            "POST overlay-key rotate",
            Method::POST,
            format!("{base}/overlay-key/rotate"),
            json!({}),
        ),
        (
            "PUT external-access-policy",
            Method::PUT,
            format!("{base}/external-access-policy"),
            json!({ "approved": false }),
        ),
        (
            "POST connect-code",
            Method::POST,
            format!("{base}/connect-code"),
            json!({}),
        ),
        (
            "GET connect-code",
            Method::GET,
            format!("{base}/connect-code"),
            Value::Null,
        ),
    ];
    let call = |method: Method, path: &str, body: &Value| {
        let mut req = app
            .client
            .request(method, app.url(path))
            .header("Authorization", format!("Bearer {admin}"));
        if !body.is_null() {
            req = req.json(body);
        }
        req.send()
    };

    // The positive control: for a LIVE device none of these is a 404 — so a
    // 404 after the removal is the lookup's answer, not a route that never
    // existed or a body the parser refused before the lookup ran.
    for (name, method, path, body) in &routes {
        let status = call(method.clone(), path, body)
            .await
            .unwrap()
            .status()
            .as_u16();
        assert_ne!(status, 404, "control: {name} must resolve a live device");
    }
    let resp = app.auth_get(&base, &admin).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "control: GET of a live device");
    // The LAST write before the removal — what the tombstone must still say
    // after every write below it has been refused (the control loop above
    // wrote `after` while the device was live, which is why this comes last).
    let resp = app
        .auth_put(&base, &admin)
        .json(&json!({ "tags": ["before"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        200,
        "control: settings write on a live device"
    );

    // Remove it.
    let resp = app.auth_delete(&base, &admin).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["deleted"], true);

    // The row is a TOMBSTONE, not gone — the case the bug lived in.
    let row = agents
        .find_one(doc! { "_id": aid })
        .await
        .unwrap()
        .expect("a permanent device tombstones in place");
    let removed_at = match row.get("deleted_at") {
        Some(Bson::DateTime(at)) => *at,
        other => panic!("tombstone must carry a removal time, got {other:?}"),
    };

    // GET: 404, exactly like a bogus id.
    let resp = app.auth_get(&base, &admin).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 404, "GET of a removed device");

    // Every other per-device route: 404.
    for (name, method, path, body) in &routes {
        let status = call(method.clone(), path, body)
            .await
            .unwrap()
            .status()
            .as_u16();
        assert_eq!(status, 404, "{name} on a removed device");
    }

    // A removal is not a way to hide what the device did: its history still
    // reads, and these are the readers that stay ANY on purpose. Each answers
    // for the tombstone, and a bogus id still 404s the ones that look at all.
    for reader in [
        format!("{base}/logs"),
        format!("{base}/crash"),
        format!(
            "/api/tenant/{}/recording-activity/{agent_id}",
            seeded.tenant_id
        ),
        format!(
            "/api/tenant/{}/transfer-activity/{agent_id}",
            seeded.tenant_id
        ),
        format!(
            "/api/tenant/{}/privacy-activity/{agent_id}",
            seeded.tenant_id
        ),
    ] {
        let resp = app.auth_get(&reader, &admin).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "{reader} on a removed device");
    }
    let resp = app
        .auth_get(
            &format!(
                "/api/tenant/{}/recording-activity/{}",
                seeded.tenant_id,
                ObjectId::new().to_hex()
            ),
            &admin,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404, "an audit read of a bogus id");

    // …and none of those writes reached the tombstone.
    let row = agents.find_one(doc! { "_id": aid }).await.unwrap().unwrap();
    assert_eq!(
        row.get_array("tags").unwrap(),
        &vec![Bson::String("before".into())],
        "the settings write must not land on the tombstone"
    );

    // The setters are live-scoped on their own, not only behind the routes'
    // lookup ("a gate applies at every entry point, or it is a courtesy"):
    // reached directly, one still refuses the tombstone.
    let fleet = app.state.fleet();
    assert!(
        !fleet
            .agents
            .set_tags(tid, aid, &["dao".into()])
            .await
            .unwrap(),
        "a setter must not land on a tombstone"
    );
    // A tombstone revives whole, so these two would come back with the machine's
    // next enrollment: SYSTEM exec, and a config nobody is still asking for.
    let late_anchor = ExecAnchor {
        anchored_at: bson::DateTime::now(),
        anchored_by: ObjectId::new(),
        anchor_id: "late".into(),
    };
    assert!(
        !fleet
            .agents
            .set_exec_anchor(tid, aid, &late_anchor)
            .await
            .unwrap(),
        "an anchor must not land on a tombstone"
    );
    let late_config = DesiredConfig {
        revision: 99,
        ..Default::default()
    };
    // The revision the tombstone holds, so the tombstone alone refuses it.
    let read = fleet
        .agents
        .find_any_in_tenant(tid, aid)
        .await
        .unwrap()
        .desired_config
        .revision;
    assert_eq!(
        fleet
            .agents
            .set_desired_config(tid, aid, read, &late_config)
            .await
            .unwrap(),
        roomler_ai_services::dao::agent::DesiredConfigWrite::Gone,
        "a desired config must not land on a tombstone"
    );
    // The removal time is written once: a repeat tombstoning is a no-op.
    assert!(!fleet.agents.soft_delete(tid, aid).await.unwrap());
    let row = agents.find_one(doc! { "_id": aid }).await.unwrap().unwrap();
    assert_eq!(row.get_datetime("deleted_at").unwrap(), &removed_at);
    assert_eq!(
        row.get_array("tags").unwrap(),
        &vec![Bson::String("before".into())]
    );
    assert!(
        !row.contains_key("exec_anchor"),
        "the removal ended the anchor and nothing wrote one back"
    );
    assert_ne!(
        fleet
            .agents
            .find_any_in_tenant(tid, aid)
            .await
            .unwrap()
            .desired_config
            .revision,
        99,
        "the late config did not land"
    );

    // A repeat DELETE is a 404 — the same answer the listing gives, and the
    // one that leaves the state alone (re-finding the tombstone would re-run
    // the cascade and re-stamp the removal time).
    let resp = app.auth_delete(&base, &admin).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 404, "a repeat DELETE");

    // The two views agree: gone from the listing too.
    let list: Value = app
        .auth_get(&format!("/api/tenant/{}/agent", seeded.tenant_id), &admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["items"].as_array().unwrap().len(), 0);
}

/// #1821 — the live predicate is `deleted_at: null`, which is null OR
/// ABSENT: a row that never carried the field was never tombstoned, and it is
/// the predicate the listing uses, so the two views agree by construction.
/// The `{ "$type": "null" }` spelling belongs to the partial unique indexes;
/// in this lookup it would 404 a live device whose field is missing, on
/// every per-device route at once. Locked so a later "tidy" cannot do that.
#[tokio::test]
async fn a_live_device_whose_deleted_at_field_is_absent_is_still_live() {
    use bson::{doc, oid::ObjectId};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcabsent").await;
    let admin = &seeded.admin.access_token;
    let (agent_id, _) = enroll_helper(&app, &seeded, "mach-rcabsent-A", "Absent box").await;
    let aid = ObjectId::parse_str(&agent_id).unwrap();
    let base = format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id);

    app.db
        .collection::<bson::Document>("agents")
        .update_one(doc! { "_id": aid }, doc! { "$unset": { "deleted_at": "" } })
        .await
        .unwrap();

    let resp = app.auth_get(&base, admin).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "GET: absent is live");
    let resp = app
        .auth_put(&base, admin)
        .json(&json!({ "tags": ["still-here"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "PUT: absent is live");
    let list: Value = app
        .auth_get(&format!("/api/tenant/{}/agent", seeded.tenant_id), admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        list["items"].as_array().unwrap().len(),
        1,
        "the listing agrees"
    );
}

#[tokio::test]
async fn get_missing_agent_returns_404() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rc404").await;

    let resp = app
        .auth_get(
            &format!(
                "/api/tenant/{}/agent/000000000000000000000000",
                seeded.tenant_id
            ),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 404);
}

#[tokio::test]
async fn turn_credentials_returns_stun_fallback() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcturn").await;

    let resp = app
        .auth_get("/api/turn/credentials", &seeded.admin.access_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let json: Value = resp.json().await.unwrap();
    let servers = json["ice_servers"].as_array().unwrap();
    assert!(!servers.is_empty());
    // Default test settings have no TURN shared_secret → only STUN is returned.
    let first_url = servers[0]["urls"][0].as_str().unwrap();
    assert!(
        first_url.starts_with("stun:"),
        "first ICE server should be STUN; got {first_url}"
    );
}

// ────────────────────────────────────────────────────────────────────────────
// WebSocket: agent handshake marks row online
// ────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn agent_hello_marks_status_online() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcws").await;

    let (agent_id, agent_token) = enroll_helper(&app, &seeded, "mach-rcws-A", "WS laptop").await;

    // Connect WS as agent.
    let ws_url = format!(
        "ws://{}/ws?token={}&role=agent",
        app.addr,
        urlencode(&agent_token)
    );
    let (mut ws, _) = connect_async(&ws_url).await.expect("ws connect");

    // Send rc:agent.hello.
    let hello = json!({
        "t": "rc:agent.hello",
        "machine_name": "WS laptop",
        "os": "linux",
        "agent_version": "0.1.0",
        "displays": [{
            "index": 0,
            "name": "eDP-1",
            "width_px": 1920,
            "height_px": 1080,
            "scale": 1.0,
            "primary": true,
        }],
        "caps": {
            "hw_encoders": ["openh264"],
            "codecs": ["h264"],
            "has_input_permission": true,
            "supports_clipboard": true,
            "supports_file_transfer": true,
            "max_simultaneous_sessions": 2,
        }
    });
    ws.send(Message::Text(hello.to_string().into()))
        .await
        .unwrap();

    // Give the server a moment to process the hello + update Mongo.
    for _ in 0..30 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let resp: Value = app
            .auth_get(
                &format!("/api/tenant/{}/agent/{}", seeded.tenant_id, agent_id),
                &seeded.admin.access_token,
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if resp["status"].as_str() == Some("online") {
            assert!(resp["is_online"].as_bool().unwrap());
            assert_eq!(resp["agent_version"].as_str().unwrap(), "0.1.0");
            // Drain one message just to make sure we can still read — there
            // should be none queued, but the next `next()` may time out which
            // is fine.
            let _ = tokio::time::timeout(std::time::Duration::from_millis(50), ws.next()).await;
            return;
        }
    }
    panic!("agent row never transitioned to online");
}

#[tokio::test]
async fn agent_ws_rejects_user_token() {
    // ?role=agent with a user JWT must be rejected — verifies the WS upgrade
    // honours audience checks rather than accepting any valid JWT.
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcws2").await;

    let ws_url = format!(
        "ws://{}/ws?token={}&role=agent",
        app.addr,
        urlencode(&seeded.admin.access_token)
    );
    let err = connect_async(&ws_url).await;
    assert!(
        err.is_err(),
        "user JWT must not be accepted for agent role; got Ok"
    );
}

// ────────────────────────────────────────────────────────────────────────────
// Phase Y.3: preferred_transport on rc:session.request flows controller → agent
// ────────────────────────────────────────────────────────────────────────────

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The transport the Y.3 cells' viewer prefers, and their device advertises.
const Y3_TRANSPORT: &str = "data-channel-vp9-444";

#[tokio::test]
async fn rc_session_request_forwards_preferred_transport_to_agent() {
    // The browser advertises `preferred_transport: data-channel-vp9-444` on
    // the rc:session.request payload (Phase Y.3 — see
    // ui/src/composables/useRemoteControl.ts). The server's Hub forwards
    // the field verbatim to the agent inside the rc:request envelope so
    // the agent can intersect it with its own AgentCaps.transports and
    // pick a video transport. This test locks the relay path: any
    // future regression that drops the field on the way through will
    // surface here.
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcprefxport").await;

    // Enroll + connect the agent so the Hub knows about it. Caps don't
    // matter for this test — the relay forwards `preferred_transport`
    // unconditionally; intersection happens on the agent side.
    let (agent_id, mut agent_ws) =
        y3_device(&app, &seeded, "mach-rcprefxport-A", "Y.3 agent").await;
    send_frame(&mut agent_ws, y3_hello("Y.3 agent", Some(Y3_TRANSPORT))).await;

    // Kick off the session with the new field set.
    let mut ctrl_ws = ask_for_y3_session(&app, &seeded, &agent_id, Some(Y3_TRANSPORT)).await;

    let v = read_rc_request(&mut agent_ws, &mut ctrl_ws).await;
    // Lock the field name + value: a typo or accidental rename
    // server-side would silently break the agent's negotiation
    // logic.
    assert_eq!(
        v.get("preferred_transport").and_then(|x| x.as_str()),
        Some(Y3_TRANSPORT),
        "rc:request must forward preferred_transport verbatim; got {v}"
    );
}

#[tokio::test]
async fn rc_session_request_omits_preferred_transport_when_unset() {
    // Older browsers (and the default code path) don't include the
    // `preferred_transport` field. The relay must NOT inject a
    // default value — the agent's negotiation logic distinguishes
    // None ("any transport") from Some("webrtc-video") and the wire
    // format uses serde `skip_serializing_if = "Option::is_none"` to
    // express that. Lock the absence on the wire so a future
    // refactor that helpfully fills in defaults regresses here.
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcprefxport2").await;

    let (agent_id, mut agent_ws) =
        y3_device(&app, &seeded, "mach-rcprefxport-B", "Y.3 default agent").await;
    send_frame(&mut agent_ws, y3_hello("Y.3 default agent", None)).await;

    // Same shape as the previous test, sans preferred_transport.
    let mut ctrl_ws = ask_for_y3_session(&app, &seeded, &agent_id, None).await;

    let v = read_rc_request(&mut agent_ws, &mut ctrl_ws).await;
    assert!(
        v.get("preferred_transport").is_none(),
        "rc:request must omit preferred_transport when unset; got {v}"
    );
}

/// #5074 — a session asked for while the pod is still taking the device's
/// hello reaches the device once the pod has registered it.
///
/// The pod registers a device only after it has read the hello and its
/// database calls have returned (`handle_agent_socket`). A request that
/// reaches the hub first is answered `agent_offline` on the controller's
/// socket, which is true at that moment, and nothing reaches the device.
///
/// Here the database holds every `update` on the devices' collection from the
/// moment the device's socket is open until `HELD_FOR` later: the hello's own
/// write, and the upgrade's token stamp if that had not landed yet. The
/// session is asked for meanwhile. That is the race the Y.3 cells can lose on
/// a loaded runner, made certain: `HELD_FOR` is ten times the controller's
/// 200 ms drain. What makes the cell pass is `ask_for_y3_session`'s wait on
/// the hub; without it the request is answered `agent_offline`, and
/// `read_rc_request` fails with that answer.
#[tokio::test]
async fn a_session_request_reaches_a_device_whose_hello_write_is_slow() {
    const HELD_FOR: std::time::Duration = std::time::Duration::from_secs(2);
    // Declared before the app, so it is dropped after it: the app's teardown
    // drops its database through the forwarder. Borrowed below, never moved
    // out, for the same reason.
    let mut forwarder = None;
    let app = TestApp::spawn_with_settings(|s| {
        let started = MongoStall::start(&s.database.url);
        s.database.url = started.url_for(&s.database.url);
        forwarder = Some(started);
    })
    .await;
    let stall = forwarder.as_ref().expect("the forwarder");
    let seeded = app.seed_tenant("rcprefxheld").await;

    let (agent_id, mut agent_ws) =
        y3_device(&app, &seeded, "mach-rcprefxport-held", "Y.3 held agent").await;
    stall.hold("update", Agent::COLLECTION);
    send_frame(
        &mut agent_ws,
        y3_hello("Y.3 held agent", Some(Y3_TRANSPORT)),
    )
    .await;

    let ask = ask_for_y3_session(&app, &seeded, &agent_id, Some(Y3_TRANSPORT));
    let release = async {
        tokio::time::sleep(HELD_FOR).await;
        stall.release();
    };
    let (mut ctrl_ws, ()) = tokio::join!(ask, release);
    assert!(
        stall.held() >= 1,
        "the database held no update on the devices' collection: the cell did not slow the hello"
    );

    let v = read_rc_request(&mut agent_ws, &mut ctrl_ws).await;
    assert_eq!(
        v.get("preferred_transport").and_then(|x| x.as_str()),
        Some(Y3_TRANSPORT),
        "rc:request must forward preferred_transport verbatim; got {v}"
    );
}

/// A Y.3 cell's device: enrolled, its control socket open, and no hello said
/// yet.
async fn y3_device(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    machine_id: &str,
    machine_name: &str,
) -> (String, Ws) {
    let (agent_id, agent_token) = enroll_helper(app, seeded, machine_id, machine_name).await;
    let agent_ws_url = format!(
        "ws://{}/ws?token={}&role=agent",
        app.addr,
        urlencode(&agent_token)
    );
    let (agent_ws, _) = connect_async(&agent_ws_url).await.expect("agent ws");
    (agent_id, agent_ws)
}

/// A Y.3 cell's `rc:agent.hello`: one display, no input, and `transport` in
/// `caps.transports` when one is given (no `transports` field otherwise).
fn y3_hello(machine_name: &str, transport: Option<&str>) -> Value {
    let mut caps = json!({
        "hw_encoders": [],
        "codecs": ["h264"],
        "has_input_permission": false,
        "supports_clipboard": false,
        "supports_file_transfer": false,
        "max_simultaneous_sessions": 1,
    });
    if let Some(transport) = transport {
        caps["transports"] = json!([transport]);
    }
    json!({
        "t": "rc:agent.hello",
        "machine_name": machine_name,
        "os": "linux",
        "agent_version": "0.1.0",
        "displays": [{
            "index": 0, "name": "x", "width_px": 800, "height_px": 600,
            "scale": 1.0, "primary": true,
        }],
        "caps": caps,
    })
}

async fn send_frame(ws: &mut Ws, frame: Value) {
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

/// Ask for a VIEW session to `agent_id` as the tenant's admin, with
/// `preferred_transport` when one is given, on a controller socket of its own
/// (the admin's user JWT, no `role` query parameter), once the pod's hub holds
/// the device. The socket is handed back, and the session lives as long as it
/// does.
///
/// #5074 — the wait is on the hub, not on a frame or the device's row: the
/// pod registers a device only after it has read the hello and its database
/// calls have returned, and the row reads `online` from the hello's write,
/// before the registration. A request that reaches the hub first is answered
/// `agent_offline`, as #4383 found in the resume suites.
async fn ask_for_y3_session(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    agent_id: &str,
    preferred_transport: Option<&str>,
) -> Ws {
    let aid = bson::oid::ObjectId::parse_str(agent_id).expect("the device's id");
    crate::rc_resume_claim_tests::registered(app, aid).await;

    let ctrl_ws_url = format!(
        "ws://{}/ws?token={}",
        app.addr,
        urlencode(&seeded.admin.access_token)
    );
    let (mut ctrl_ws, _) = connect_async(&ctrl_ws_url).await.expect("controller ws");

    // Drain any startup frames the controller WS might emit (e.g.
    // initial presence). Best-effort timeout — many tenants emit
    // nothing.
    let _ = tokio::time::timeout(std::time::Duration::from_millis(200), ctrl_ws.next()).await;

    let mut req = json!({
        "t": "rc:session.request",
        "agent_id": agent_id,
        "permissions": "VIEW",
    });
    if let Some(transport) = preferred_transport {
        req["preferred_transport"] = json!(transport);
    }
    send_frame(&mut ctrl_ws, req).await;
    ctrl_ws
}

/// The first `rc:request` the device reads within 5 s.
///
/// #5074 — the controller's socket is read meanwhile. A request the server
/// refused is answered there (`rc:error`, with `agent_offline` for a device
/// the hub does not hold), and nothing reaches the device. The cell then fails
/// at once with that answer, instead of waiting out the deadline on a socket
/// that will hear nothing. A passed deadline names what the controller was
/// told.
async fn read_rc_request(agent_ws: &mut Ws, ctrl_ws: &mut Ws) -> Value {
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(5));
    tokio::pin!(deadline);
    let mut told = Vec::new();
    loop {
        tokio::select! {
            () = &mut deadline => panic!(
                "agent never received rc:request within 5 s; the controller was told {told:?}"
            ),
            msg = agent_ws.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&text)
                        && v["t"] == "rc:request"
                    {
                        return v;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("the device's socket ended before rc:request: {other:?}"),
            },
            msg = ctrl_ws.next() => match msg {
                Some(Ok(Message::Text(text))) => {
                    let v = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
                    if v["t"] == "rc:error" {
                        panic!("the server refused the session request; the controller was told {v}");
                    }
                    told.push(v["t"].clone());
                }
                Some(Ok(_)) => {}
                other => panic!("the controller's socket ended before rc:request: {other:?}"),
            },
        }
    }
}

/// The agent listing must return the device's stored exec + SSH policies.
///
/// Regression, and the failure mode is worse than a blank field: both policy
/// dialogs PUT the WHOLE shape, and both build their draft as
/// `{...closedDefault, ...(agent.ssh_policy ?? {})}`. With the policies absent
/// from the listing, a dialog reopened after any page load shows the closed
/// default, and the next save REPLACES the stored policy with what is on
/// screen — so an admin who re-enables SSH silently drops an
/// `allowed_user_ids` restriction, widening the device from "these people" to
/// "anyone holding SSH_DEVICE", and resets `account_mode` from whatever was
/// chosen back to the default.
///
/// The hex assertions are load-bearing too: serialising the stored model
/// directly would render `allowed_user_ids` as `[{"$oid": …}]`, which no
/// client here parses (the same reason `SshAuditRow` / `ExecAuditRow` exist).
#[tokio::test]
async fn agent_listing_returns_the_stored_exec_and_ssh_policies() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcpolicy").await;
    let (agent_id, _token) = enroll_helper(&app, &seeded, "mach-rcpolicy-A", "Policy Box").await;
    let admin_id = seeded.admin.id.clone();

    let resp = app
        .auth_put(
            &format!(
                "/api/tenant/{}/agent/{}/exec-policy",
                seeded.tenant_id, agent_id
            ),
            &seeded.admin.access_token,
        )
        .json(&json!({
            "mode": "on",
            "can_originate": true,
            "allowed_user_ids": [admin_id],
            "consent_mode": "auto",
            "shells": ["bash"],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "exec-policy PUT");

    let resp = app
        .auth_put(
            &format!(
                "/api/tenant/{}/agent/{}/ssh-policy",
                seeded.tenant_id, agent_id
            ),
            &seeded.admin.access_token,
        )
        .json(&json!({
            "mode": "on",
            "can_originate": true,
            "allowed_user_ids": [admin_id],
            "account_mode": "daemon",
            // `auto` rather than a prompt policy: a freshly enrolled row has
            // no capabilities yet, and the server rightly refuses a prompt
            // policy an agent would ignore.
            "consent_mode": "auto",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "ssh-policy PUT");

    let listing: Value = app
        .auth_get(
            &format!("/api/tenant/{}/agent", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // ⚠️ The listing is `{"items": [...]}` — an `["agents"]` lookup silently
    // yields null and every assertion below would pass vacuously.
    let row = listing["items"]
        .as_array()
        .expect("listing must have items")
        .iter()
        .find(|a| a["id"].as_str() == Some(agent_id.as_str()))
        .expect("enrolled agent must be listed");

    let exec = &row["exec_policy"];
    assert_eq!(exec["mode"].as_str(), Some("on"), "exec mode: {row}");
    assert_eq!(exec["can_originate"].as_bool(), Some(true));
    assert_eq!(exec["consent_mode"].as_str(), Some("auto"));
    assert_eq!(
        exec["allowed_user_ids"].as_array().map(Vec::as_slice),
        Some([Value::String(admin_id.clone())].as_slice()),
        "allowed_user_ids must be hex strings, not extended JSON: {exec}"
    );
    assert_eq!(
        exec["shells"].as_array().map(Vec::as_slice),
        Some([Value::String("bash".into())].as_slice())
    );

    let ssh = &row["ssh_policy"];
    assert_eq!(ssh["mode"].as_str(), Some("on"), "ssh mode: {row}");
    assert_eq!(ssh["can_originate"].as_bool(), Some(true));
    assert_eq!(ssh["account_mode"].as_str(), Some("daemon"));
    assert_eq!(ssh["consent_mode"].as_str(), Some("auto"));
    assert_eq!(
        ssh["allowed_user_ids"].as_array().map(Vec::as_slice),
        Some([Value::String(admin_id)].as_slice()),
        "allowed_user_ids must be hex strings, not extended JSON: {ssh}"
    );
}

/// A device nobody has configured must report NO policy — not the model's
/// default one.
///
/// This is the counterpart to the test above and it is a security assertion,
/// not tidiness. `SshPolicy::default()` names `account_mode: daemon`
/// (SYSTEM / root), while the dialog's own closed default is `console_user`
/// precisely so that turning SSH on without reading the account selector
/// cannot hand out a root shell. If the listing shipped the model default,
/// the dialog would spread it over its own and pre-select `daemon` for every
/// unconfigured device in the fleet — re-creating the exact hazard the
/// dialog's default exists to remove.
///
/// The stored model genuinely cannot tell "never configured" from "explicitly
/// saved as all-defaults", so absent is the honest answer for that shape.
#[tokio::test]
async fn an_unconfigured_device_reports_no_policy_rather_than_a_root_default() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("rcpolicy2").await;
    let (agent_id, _token) = enroll_helper(&app, &seeded, "mach-rcpolicy-B", "Fresh Box").await;

    let listing: Value = app
        .auth_get(
            &format!("/api/tenant/{}/agent", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = listing["items"]
        .as_array()
        .expect("listing must have items")
        .iter()
        .find(|a| a["id"].as_str() == Some(agent_id.as_str()))
        .expect("enrolled agent must be listed");

    assert!(
        row.get("exec_policy").is_none(),
        "an unconfigured device must not report an exec policy: {row}"
    );
    assert!(
        row.get("ssh_policy").is_none(),
        "an unconfigured device must not report an ssh policy — the model \
         default is `daemon`, and the dialog would pre-select it: {row}"
    );
}

/// #4218 — the two SSH writes decide their bit before they read their body
/// at all: a device's SSH policy (`MANAGE_AGENTS`, before the device is looked
/// up) and the org's SSH switch (`MANAGE_TENANT`, which an org admin does not
/// hold). A member without the bit gets the one 403 `forbidden` for a body
/// that does not even parse, the answer a body the route reads gets, and
/// someone outside the org the one `not_a_member`. While both took `Json<T>`
/// as an extractor, axum answered such a body before the handler ran, with a
/// 400, 415 or 422 decided by the body alone.
#[tokio::test]
async fn the_ssh_writes_decide_the_bit_before_a_body_that_does_not_parse() {
    use crate::tunnel_policy_permission_tests::{
        Gate, GatedWrite, assert_no_problems, gate_problems, person_with_role,
    };

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("sshgate-unparsed").await;
    let other = app.seed_tenant("sshgate-unparsed-b").await;
    let org_admin = person_with_role(&app, &seeded, "orgadmin", "admin").await;
    let device = bson::oid::ObjectId::new().to_hex();
    let policy = GatedWrite {
        method: "PUT",
        path: format!("/api/tenant/{}/agent/{device}/ssh-policy", seeded.tenant_id),
        reads: json!({}),
        refused_field: r#"{"can_originate": 7}"#,
    };
    let switch = GatedWrite {
        method: "PUT",
        path: format!("/api/tenant/{}/ssh-settings", seeded.tenant_id),
        reads: json!({ "remote_ssh_enabled": false }),
        refused_field: r#"{"remote_ssh_enabled": 7}"#,
    };
    let member = &seeded.member.access_token;
    let outsider = &other.admin.access_token;

    let mut wrong = Vec::new();
    for (who, token, gate, write) in [
        (
            "a member without the bit",
            member,
            Gate::Bit("MANAGE_AGENTS"),
            &policy,
        ),
        ("another org's owner", outsider, Gate::NotAMember, &policy),
        (
            "a member without the bit",
            member,
            Gate::Bit("MANAGE_TENANT"),
            &switch,
        ),
        (
            "an org admin",
            &org_admin.access_token,
            Gate::Bit("MANAGE_TENANT"),
            &switch,
        ),
        ("another org's owner", outsider, Gate::NotAMember, &switch),
    ] {
        wrong.extend(gate_problems(&app, who, token, gate, write).await);
    }
    assert_no_problems("answered before the bit", &wrong);
}

/// #4218's control. The owner is answered a body that does not parse exactly
/// as axum's `Json` extractor answers it on both SSH writes, the status and
/// the plain-text words, whether or not the device exists, and the org's SSH
/// switch stays off.
#[tokio::test]
async fn the_ssh_writes_answer_a_holder_a_body_that_does_not_parse_as_the_json_extractor_answers_it()
 {
    use crate::tunnel_policy_permission_tests::{assert_no_problems, holder_problems};
    use roomler_ai_mod_network::routes::agent_ssh::{OrgSshSettings, SshPolicyBody};

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("sshgate-unparsed-holder").await;
    let owner = &seeded.admin.access_token;
    let (enrolled, _token) = enroll_helper(&app, &seeded, "mach-sshgate-holder", "Gate Box").await;
    let switch = format!("/api/tenant/{}/ssh-settings", seeded.tenant_id);

    let mut wrong = Vec::new();
    for device in [enrolled, bson::oid::ObjectId::new().to_hex()] {
        let policy = format!("/api/tenant/{}/agent/{device}/ssh-policy", seeded.tenant_id);
        wrong.extend(
            holder_problems::<SshPolicyBody>(
                &app,
                owner,
                "PUT",
                &policy,
                r#"{"can_originate": 7}"#,
            )
            .await,
        );
    }
    wrong.extend(
        holder_problems::<OrgSshSettings>(
            &app,
            owner,
            "PUT",
            &switch,
            r#"{"remote_ssh_enabled": 7}"#,
        )
        .await,
    );
    assert_no_problems("a holder of the bit", &wrong);

    let settings: Value = app
        .auth_get(&switch, owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(settings["remote_ssh_enabled"], false, "{settings}");
}

// ────────────────────────────────────────────────────────────────────────────
// Helpers
// ────────────────────────────────────────────────────────────────────────────

async fn enroll_helper(
    app: &TestApp,
    seeded: &crate::fixtures::seed::SeededTenant,
    machine_id: &str,
    machine_name: &str,
) -> (String, String) {
    let et: Value = app
        .auth_post(
            &format!("/api/tenant/{}/agent/enroll-token", seeded.tenant_id),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ej: Value = app
        .client
        .post(app.url("/api/agent/enroll"))
        .json(&json!({
            "enrollment_token": et["enrollment_token"].as_str().unwrap(),
            "machine_id": machine_id,
            "machine_name": machine_name,
            "os": "linux",
            "agent_version": "0.1.0",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    (
        ej["agent_id"].as_str().unwrap().to_string(),
        ej["agent_token"].as_str().unwrap().to_string(),
    )
}

fn urlencode(s: &str) -> String {
    // Minimal URL-encoding for the JWT (only `+`, `/`, `=` need escaping).
    s.replace('+', "%2B")
        .replace('/', "%2F")
        .replace('=', "%3D")
}

// ────────────────────────────────────────────────────────────────────────────
// #1630: the session audit trail must read back through the real route
// ────────────────────────────────────────────────────────────────────────────

/// `GET /api/tenant/{tid}/session/{sid}/audit` 500'd on every session in prod
/// (0.4.101): the audit sink writes rows through the driver's typed
/// `insert_many`, whose raw serializer stores `Permissions` as `Int32` bits,
/// and the route reads them back through the typed cursor — where serde's
/// tagged-enum buffering reports the field as human-readable, so the `rc:*`
/// wire rule refused the number. A `to_document`/`from_document` round trip
/// cannot see this (#1166 learned that the hard way), so this test uses the
/// production writer (`AuditSink`) and the production reader (the HTTP route)
/// against a real MongoDB. RED before the `deserialize_stored` opt-ins, with
/// exactly the prod message in the 500 body.
#[tokio::test]
async fn session_audit_reads_back_rows_the_audit_sink_wrote() {
    use bson::oid::ObjectId;
    use roomler_ai_remote_control::audit::AuditSink;
    use roomler_ai_remote_control::models::{AuditKind, EndReason, RemoteAuditEvent};
    use roomler_ai_remote_control::permissions::Permissions;

    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("audit1630").await;
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let uid = ObjectId::parse_str(&seeded.admin.id).unwrap();
    let sid = ObjectId::new();
    let aid = ObjectId::new();

    // The production writer — the sink the Hub records through. Its
    // `SessionRequested` projection also creates the `remote_sessions` row
    // the route's tenant check reads, exactly as in prod.
    let (sink, flusher) = AuditSink::spawn(app.db.clone());
    sink.record(
        sid,
        aid,
        tid,
        AuditKind::SessionRequested {
            controller_user_id: uid,
            controller_name: "audit1630 Admin".into(),
            permissions: Permissions::VIEW | Permissions::INPUT | Permissions::CLIPBOARD,
            record_stripped: None,
            privacy_stripped: None,
            features_stripped: None,
            idle_secs: None,
            idle_enforced: None,
            lock_on_end: None,
            lock_enforced: None,
            external: false,
        },
    );
    sink.record(
        sid,
        aid,
        tid,
        AuditKind::PermissionsChanged {
            permissions: Permissions::VIEW,
        },
    );
    sink.record(
        sid,
        aid,
        tid,
        AuditKind::SessionEnded {
            reason: EndReason::ControllerHangup,
            limit: None,
            attach_seq: None,
            ended_at: None,
            end_source: None,
        },
    );
    // Closing the channel makes the flusher drain and exit: every write
    // above has landed once it joins.
    drop(sink);
    flusher.await.expect("audit flusher");

    // Pin what is actually on disk: the driver's typed insert stores the
    // bits (every `remote_audit` row in prod holds an Int32), while the
    // `to_document` projection stores the names. Both must read, forever.
    let audit_raw = app
        .db
        .collection::<bson::Document>(RemoteAuditEvent::COLLECTION)
        .find_one(bson::doc! { "session_id": sid, "event.kind": "session_requested" })
        .await
        .unwrap()
        .expect("audit row present");
    let stored = audit_raw.get_document("event").unwrap().get("permissions");
    assert_eq!(stored, Some(&bson::Bson::Int32(7)), "audit rows hold bits");
    let session_raw = app
        .db
        .collection::<bson::Document>("remote_sessions")
        .find_one(bson::doc! { "_id": sid })
        .await
        .unwrap()
        .expect("session row projected");
    assert_eq!(
        session_raw.get_str("permissions").ok(),
        Some("VIEW"),
        "session rows hold names (the PermissionsChanged $set landed)"
    );

    // The production reader.
    let resp = app
        .auth_get(
            &format!("/api/tenant/{}/session/{}/audit", seeded.tenant_id, sid),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(
        status, 200,
        "the audit route must read bits-shaped rows: {body}"
    );
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 3, "{body}");
    let by_kind = |kind: &str| -> &Value {
        items
            .iter()
            .find(|i| i["event"]["kind"] == kind)
            .unwrap_or_else(|| panic!("no {kind} in {body}"))
    };
    // The API keeps the name form the browser expects.
    assert_eq!(
        by_kind("session_requested")["event"]["permissions"],
        "VIEW | INPUT | CLIPBOARD"
    );
    assert_eq!(
        by_kind("permissions_changed")["event"]["permissions"],
        "VIEW"
    );
    let _ = by_kind("session_ended");

    // Positive control for the #1166 half: the name-shaped session row the
    // same flush projected (and then `$set` to "VIEW") still reads.
    let resp = app
        .auth_get(
            &format!("/api/tenant/{}/session/{}", seeded.tenant_id, sid),
            &seeded.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let session: Value = resp.json().await.unwrap();
    assert_eq!(session["permissions"], "VIEW");
}
