// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D23 — who may push `rc_media_canary`, through the real route, the
//! real role table and the real audit. One test per row of the matrix:
//!
//! | The request, against the STORED list | Needs | Refusal |
//! |---|---|---|
//! | adds a name (from not managed: every name) | `ADMINISTRATOR` | 403 `cannot_add_media_canary` |
//! | adds a name, device's hello lacks `media-canary` | the verb as well | 403 `media_canary_unsupported` |
//! | a shorter list, `none`, a clear, not managed | `MANAGE_AGENTS` alone, any agent version | — |
//! | the same names | nothing extra | — |
//!
//! The device admin here is the seeded member given the seeded `admin` role:
//! `MANAGE_AGENTS` and no grant bit (`make_member_a_device_admin` proves it
//! by an exec refusal), and no `ADMINISTRATOR`. The org's owner holds every
//! bit. A device's hello is the row's `capabilities.rpc`: set in the
//! database where no agent runs, sent by a real agent of this build where one
//! does.
//!
//! And two rows that need a real agent: one that has not opted in refuses,
//! and the crash guard holds an entry a previous run died under, which the
//! row reads as `held` until the list stops naming it. The guard's own
//! cases (a crash, an OS restart, a clean stop, a displaced peer) are
//! `roomlerd::canary_guard`'s unit tests.

use bson::{Document, doc, oid::ObjectId};
use serde_json::{Value, json};
use std::time::Duration;

use crate::agent_tests::{
    agent_row, enrol_via_agent_lib, make_member_a_device_admin, put_json,
    spawn_agent_signaling_guarded, spawn_agent_signaling_on,
};
use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;

/// Until the connected agent's hello, as the row keeps it, says `media-canary`.
async fn wait_for_the_verb(app: &TestApp, seeded: &SeededTenant, aid: &str) {
    for _ in 0..100 {
        let row = agent_row(app, seeded, aid).await;
        if row["capabilities"]["rpc"]
            .as_array()
            .is_some_and(|v| v.iter().any(|v| v == "media-canary"))
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("an agent of this build advertises media-canary");
}

/// The row's `remote_config` once the device has answered `revision`.
async fn answered(app: &TestApp, seeded: &SeededTenant, aid: &str, revision: u64) -> Value {
    let mut row = Value::Null;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        row = agent_row(app, seeded, aid).await;
        if row["remote_config"]["report"]["revision"].as_u64() == Some(revision) {
            break;
        }
    }
    row["remote_config"].clone()
}

/// A device enrolled and never connected, with the desired-config route.
async fn device(app: &TestApp, seeded: &SeededTenant, machine: &str) -> (String, String) {
    let cfg = enrol_via_agent_lib(app, seeded, machine, machine).await;
    let desired = format!(
        "/api/tenant/{}/agent/{}/desired-config",
        seeded.tenant_id, cfg.agent_id
    );
    (cfg.agent_id, desired)
}

/// The device's last hello, as the row keeps it.
async fn hello_says(app: &TestApp, aid: &str, verbs: &[&str]) {
    app.db
        .collection::<Document>("agents")
        .update_one(
            doc! { "_id": ObjectId::parse_str(aid).unwrap() },
            doc! { "$set": { "capabilities.rpc": verbs.to_vec() } },
        )
        .await
        .expect("the row's verbs are set");
}

/// A hello of this build, and one from before D23.
const WITH_VERB: &[&str] = &["config", "config-report", "media-plan", "media-canary"];
const WITHOUT_VERB: &[&str] = &["config", "config-report", "media-plan"];

/// Every audit row on the record for this device, oldest first: its refusal
/// word, or `None` for a request let through.
async fn audit_rows(app: &TestApp, aid: &str) -> Vec<Option<String>> {
    use futures::TryStreamExt;
    app.db
        .collection::<Document>("config_audit")
        .find(doc! { "agent_id": ObjectId::parse_str(aid).unwrap() })
        .sort(doc! { "at": 1, "_id": 1 })
        .await
        .unwrap()
        .try_collect::<Vec<Document>>()
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.get_str("denied").ok().map(str::to_owned))
        .collect()
}

/// The refusal words on the record for this device, oldest first.
async fn refusals(app: &TestApp, aid: &str) -> Vec<String> {
    audit_rows(app, aid).await.into_iter().flatten().collect()
}

/// One request's audit (review F10): exactly one row more than the `before`
/// rows read just ahead of it, with `word`. A refusal audited twice, or not
/// at all, fails here, where a read of the newest row alone would pass.
async fn audited_once(app: &TestApp, aid: &str, before: usize, word: Option<&str>, what: &str) {
    let rows = audit_rows(app, aid).await;
    assert_eq!(
        rows.len(),
        before + 1,
        "{what}: one row a request: {rows:?}"
    );
    assert_eq!(rows[before].as_deref(), word, "{what}: {rows:?}");
}

/// The stored request's revision and canary list.
async fn stored(app: &TestApp, seeded: &SeededTenant, aid: &str) -> (Option<u64>, Value) {
    let row = agent_row(app, seeded, aid).await;
    let desired = &row["remote_config"]["desired"];
    (
        desired["revision"].as_u64(),
        desired
            .get("rc_media_canary")
            .cloned()
            .unwrap_or(Value::Null),
    )
}

/// Row 1 — an ADD needs `ADMINISTRATOR`. A device admin (`MANAGE_AGENTS`,
/// no grant bit) is refused 403 `cannot_add_media_canary`, on the record,
/// with nothing stored: an add from not managed, from `none`, a longer list
/// and a swap. The owner's same requests are 200. The device advertised the
/// verb throughout, so each refusal is the bit's.
#[tokio::test]
async fn an_add_without_administrator_is_refused_cannot_add_media_canary() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canaryadd").await;
    let (aid, desired) = device(&app, &seeded, "mach-canaryadd").await;
    hello_says(&app, &aid, WITH_VERB).await;
    make_member_a_device_admin(&app, &seeded, &desired).await;
    let (owner, admin) = (
        seeded.admin.access_token.clone(),
        seeded.member.access_token.clone(),
    );

    // (stored by the owner first, the device admin's add)
    for (before, add) in [
        (None, "capture_wait"),
        (Some("none"), "capture_wait"),
        (Some("capture_wait"), "capture_wait,copy_readback"),
        (Some("capture_wait"), "copy_readback"),
    ] {
        if let Some(before) = before {
            let (s, body) =
                put_json(&app, &desired, &owner, json!({ "rc_media_canary": before })).await;
            assert_eq!(s, 200, "the owner stores {before:?}: {body}");
        } else {
            let (s, body) = put_json(&app, &desired, &owner, json!({ "fps_deny": "none" })).await;
            assert_eq!(s, 200, "the owner leaves the list unmanaged: {body}");
        }
        let was = stored(&app, &seeded, &aid).await;
        let rows = audit_rows(&app, &aid).await.len();
        let (s, body) = put_json(&app, &desired, &admin, json!({ "rc_media_canary": add })).await;
        assert_eq!(s, 403, "{before:?} -> {add:?}: {body}");
        let words = body["message"].as_str().unwrap_or_default();
        assert!(words.contains("ADMINISTRATOR"), "{body}");
        audited_once(
            &app,
            &aid,
            rows,
            Some("cannot_add_media_canary"),
            &format!("{before:?} -> {add:?}"),
        )
        .await;
        assert_eq!(stored(&app, &seeded, &aid).await, was, "nothing stored");
    }
    let (s, body) = put_json(
        &app,
        &desired,
        &owner,
        json!({ "rc_media_canary": "copy_readback" }),
    )
    .await;
    assert_eq!(s, 200, "the owner holds ADMINISTRATOR: {body}");
    assert_eq!(body["desired"]["rc_media_canary"], json!("copy_readback"));
}

/// Row 2 — an ADD to a device whose last hello lacks `media-canary` is
/// refused 403 `media_canary_unsupported`, the owner included: its agent
/// would drop the field unread and report the push applied. Once its hello
/// says the verb, the same add is 200. And a device admin is told about the
/// bit, never about the device's build: the bit is asked first.
#[tokio::test]
async fn an_add_to_a_device_whose_hello_lacks_the_verb_is_refused_media_canary_unsupported() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canaryverb").await;
    let (aid, desired) = device(&app, &seeded, "mach-canaryverb").await;
    let owner = seeded.admin.access_token.clone();
    make_member_a_device_admin(&app, &seeded, &desired).await;

    for verbs in [
        &[][..],
        WITHOUT_VERB,
        &["media-canary-v2", "media-plan"][..],
    ] {
        hello_says(&app, &aid, verbs).await;
        let rows = audit_rows(&app, &aid).await.len();
        let (s, body) = put_json(
            &app,
            &desired,
            &owner,
            json!({ "rc_media_canary": "capture_wait" }),
        )
        .await;
        assert_eq!(s, 403, "{verbs:?}: {body}");
        assert!(
            body["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Update the device"),
            "{body}"
        );
        audited_once(
            &app,
            &aid,
            rows,
            Some("media_canary_unsupported"),
            &format!("{verbs:?}: a longer verb that starts like it is not it"),
        )
        .await;
        let rows = audit_rows(&app, &aid).await.len();
        let (s, _) = put_json(
            &app,
            &desired,
            &seeded.member.access_token,
            json!({ "rc_media_canary": "capture_wait" }),
        )
        .await;
        assert_eq!(s, 403);
        audited_once(
            &app,
            &aid,
            rows,
            Some("cannot_add_media_canary"),
            "the bit first",
        )
        .await;
    }
    assert_eq!(stored(&app, &seeded, &aid).await, (None, Value::Null));

    hello_says(&app, &aid, WITH_VERB).await;
    let (s, body) = put_json(
        &app,
        &desired,
        &owner,
        json!({ "rc_media_canary": "capture_wait" }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
}

/// Row 3 — taking entries away needs `MANAGE_AGENTS` alone, whatever the
/// device's hello says (ruling (f)): a shorter list, `none`, a clear and not
/// managed, each 200 for a device admin, here on a device whose hello lacks
/// the verb. Such an agent drops the key unread, so there the list does
/// nothing in EITHER direction: the device's view carries the `ignored` note
/// whenever the request manages the key, and the kill on that agent is
/// `rc_media_legacy` (review F3). Below `MANAGE_AGENTS` even a take-away is
/// refused.
#[tokio::test]
async fn taking_entries_away_needs_only_manage_agents_on_an_old_agent_too() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canarykill").await;
    let (aid, desired) = device(&app, &seeded, "mach-canarykill").await;
    let owner = seeded.admin.access_token.clone();
    hello_says(&app, &aid, WITH_VERB).await;
    let (s, body) = put_json(
        &app,
        &desired,
        &owner,
        json!({ "rc_media_canary": "capture_wait,copy_readback" }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    // The device went back to an agent from before D23.
    hello_says(&app, &aid, WITHOUT_VERB).await;

    // A plain member: not a device admin, so not even the kill.
    let (s, _) = put_json(
        &app,
        &desired,
        &seeded.member.access_token,
        json!({ "rc_media_canary": "none" }),
    )
    .await;
    assert_eq!(s, 403, "managing a device's config is a device admin's");

    make_member_a_device_admin(&app, &seeded, &desired).await;
    let admin = seeded.member.access_token.clone();
    for (body, want) in [
        (
            json!({ "rc_media_canary": "copy_readback" }),
            json!("copy_readback"),
        ),
        (json!({ "rc_media_canary": "none" }), json!("none")),
        (json!({ "rc_media_canary": "" }), json!("")),
        (json!({ "fps_deny": "none" }), Value::Null),
    ] {
        let (s, answer) = put_json(&app, &desired, &admin, body.clone()).await;
        assert_eq!(s, 200, "{body}: {answer}");
        assert_eq!(
            answer["desired"]
                .get("rc_media_canary")
                .cloned()
                .unwrap_or(Value::Null),
            want,
            "{body}"
        );
        // The 200 never reads as a kill that took: the agent ignores the key.
        let view = agent_row(&app, &seeded, &aid).await["remote_config"].clone();
        let note = view.get("ignored").cloned().unwrap_or(Value::Null);
        if want.is_null() {
            assert!(note.is_null(), "not managed: nothing to note: {view}");
        } else {
            assert_eq!(note, json!(["rc_media_canary"]), "{body}: {view}");
        }
    }
    assert!(
        !refusals(&app, &aid)
            .await
            .iter()
            .any(|r| r.contains("media_canary")),
        "no take-away was refused"
    );
}

/// Row 4 — the stored names again, in any order or spacing, need nothing
/// beyond `MANAGE_AGENTS`: a device admin's save for another key re-sends
/// the owner's list, and it is not theirs to grant.
#[tokio::test]
async fn the_stored_names_again_need_nothing_extra() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canarysame").await;
    let (aid, desired) = device(&app, &seeded, "mach-canarysame").await;
    hello_says(&app, &aid, WITH_VERB).await;
    let (s, body) = put_json(
        &app,
        &desired,
        &seeded.admin.access_token,
        json!({ "rc_media_canary": "capture_wait,copy_readback" }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    make_member_a_device_admin(&app, &seeded, &desired).await;
    for body in [
        json!({ "rc_media_canary": "copy_readback, capture_wait" }),
        json!({ "rc_media_canary": "capture_wait,copy_readback", "fps_deny": "none" }),
        json!({ "rc_media_canary": " capture_wait ,copy_readback,capture_wait" }),
    ] {
        let (s, answer) = put_json(&app, &desired, &seeded.member.access_token, body.clone()).await;
        assert_eq!(s, 200, "{body}: {answer}");
    }
}

/// Row 5, the hub's (d) — `none` and not managed are two requests on the
/// wire, in the store and in the listing, and from not managed every name is
/// an add: a device admin's list after an unmanaged one is refused, the
/// owner's stored.
#[tokio::test]
async fn none_and_not_managed_stay_two_requests_and_from_not_managed_every_name_is_an_add() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canarynone").await;
    let (aid, desired) = device(&app, &seeded, "mach-canarynone").await;
    hello_says(&app, &aid, WITH_VERB).await;
    let owner = seeded.admin.access_token.clone();
    let (s, _) = put_json(&app, &desired, &owner, json!({ "rc_media_canary": "none" })).await;
    assert_eq!(s, 200);
    assert_eq!(stored(&app, &seeded, &aid).await.1, json!("none"));
    let raw = app
        .db
        .collection::<Document>("agents")
        .find_one(doc! { "_id": ObjectId::parse_str(&aid).unwrap() })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        raw.get_document("desired_config")
            .unwrap()
            .get_str("rc_media_canary")
            .ok(),
        Some("none"),
        "{raw:?}"
    );

    make_member_a_device_admin(&app, &seeded, &desired).await;
    let admin = seeded.member.access_token.clone();
    let (s, _) = put_json(&app, &desired, &admin, json!({ "fps_deny": "none" })).await;
    assert_eq!(s, 200);
    assert_eq!(
        stored(&app, &seeded, &aid).await.1,
        Value::Null,
        "not managed: absent"
    );

    let (s, body) = put_json(
        &app,
        &desired,
        &admin,
        json!({ "rc_media_canary": "capture_wait" }),
    )
    .await;
    assert_eq!(s, 403, "{body}");
    let (s, body) = put_json(
        &app,
        &desired,
        &owner,
        json!({ "rc_media_canary": "capture_wait" }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
}

/// Review F2 — the store is a compare-and-swap on the revision the route
/// read, so two requests that read one revision cannot both land. Without it,
/// a device admin's re-statement of an entry, decided against the list before
/// an ADMINISTRATOR's `none`, was stored over that kill. Through the DAO,
/// because a race through the route cannot be made deterministic: the route
/// answers the loser 409 and audits it `stale_revision`
/// (`fleet::remote_config::set_desired_config`).
#[tokio::test]
async fn the_store_is_a_compare_and_swap_on_the_revision_read() {
    use roomler_ai_remote_control::models::DesiredConfig;
    use roomler_ai_services::dao::agent::DesiredConfigWrite::{Stale, Stored};
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canarycas").await;
    let (aid, desired) = device(&app, &seeded, "mach-canarycas").await;
    hello_says(&app, &aid, WITH_VERB).await;
    let owner = seeded.admin.access_token.clone();
    let (s, body) = put_json(
        &app,
        &desired,
        &owner,
        json!({ "rc_media_canary": "capture_wait" }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let rev = stored(&app, &seeded, &aid).await.0.expect("a revision");

    let agents = &app.state.fleet().agents;
    let tid = ObjectId::parse_str(&seeded.tenant_id).unwrap();
    let agent = ObjectId::parse_str(&aid).unwrap();
    let request = |canary: &str, revision: u64| DesiredConfig {
        rc_media_canary: Some(canary.to_owned()),
        revision,
        ..Default::default()
    };

    // Two requests read `rev`. The kill lands first...
    let kill = agents
        .set_desired_config(tid, agent, rev, &request("none", rev + 1))
        .await
        .unwrap();
    assert_eq!(kill, Stored);
    // ...and the re-statement that read the same revision stores nothing.
    let late = agents
        .set_desired_config(tid, agent, rev, &request("capture_wait", rev + 1))
        .await
        .unwrap();
    assert_eq!(late, Stale);
    assert_eq!(
        stored(&app, &seeded, &aid).await,
        (Some(rev + 1), json!("none")),
        "the kill stands"
    );
    // Read again, the same request is a new one, decided on the new revision.
    let again = agents
        .set_desired_config(tid, agent, rev + 1, &request("capture_wait", rev + 2))
        .await
        .unwrap();
    assert_eq!(again, Stored);

    // A row from before the field holds no revision: a read of 0 matches it,
    // once.
    app.db
        .collection::<Document>("agents")
        .update_one(
            doc! { "_id": agent },
            doc! { "$unset": { "desired_config": "" } },
        )
        .await
        .unwrap();
    let first = agents
        .set_desired_config(tid, agent, 0, &request("none", 1))
        .await
        .unwrap();
    assert_eq!(first, Stored);
    let second = agents
        .set_desired_config(tid, agent, 0, &request("capture_wait", 1))
        .await
        .unwrap();
    assert_eq!(second, Stale);
    assert_eq!(stored(&app, &seeded, &aid).await, (Some(1), json!("none")));
}

/// #4991 (P5) — an allowed request whose store fails with a database error
/// leaves its audit row, `store_failed`, and is answered 500 as before. The
/// route returned before its one audit call, so an administrator's push left
/// no trace of who asked for what.
///
/// The error is the database's own: this test's database refuses a row that
/// holds the pushed list (a validator on `agents`, MongoDB's error 121), so
/// the route's real write runs and fails, and its audit is written.
#[tokio::test]
async fn an_allowed_push_whose_store_fails_is_audited_store_failed() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canarystorefail").await;
    let (aid, desired) = device(&app, &seeded, "mach-canarystorefail").await;
    hello_says(&app, &aid, WITH_VERB).await;
    let owner = seeded.admin.access_token.clone();
    let push = |list: &str| json!({ "rc_media_canary": list });
    let (s, body) = put_json(&app, &desired, &owner, push("capture_wait")).await;
    assert_eq!(s, 200, "{body}");
    let before = stored(&app, &seeded, &aid).await;
    audited_once(&app, &aid, 0, None, "the push that is stored").await;

    app.db
        .run_command(doc! {
            "collMod": "agents",
            "validator": { "desired_config.rc_media_canary": { "$ne": "copy_readback" } },
        })
        .await
        .expect("the database refuses the next list");
    let (s, body) = put_json(&app, &desired, &owner, push("copy_readback")).await;
    assert_eq!(s, 500, "{body}");
    assert_eq!(
        stored(&app, &seeded, &aid).await,
        before,
        "nothing was stored"
    );
    audited_once(&app, &aid, 1, Some("store_failed"), "the store failed").await;

    // The same request once the database takes it: stored, and one row more.
    app.db
        .run_command(doc! { "collMod": "agents", "validator": {} })
        .await
        .expect("the database takes it again");
    let (s, body) = put_json(&app, &desired, &owner, push("copy_readback")).await;
    assert_eq!(s, 200, "{body}");
    audited_once(&app, &aid, 2, None, "the same push again").await;
}

/// The device's own gate, which no server can move: an agent of this build
/// advertises `media-canary` in its hello, so the owner's add is accepted at
/// the door, and a device that has not opted in refuses it, `not_opted_in`,
/// and writes nothing.
#[tokio::test]
async fn a_device_that_has_not_opted_in_refuses_a_canary_push_and_writes_nothing() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canaryoptin").await;
    let cfg = enrol_via_agent_lib(&app, &seeded, "mach-canaryoptin", "canary opt-in").await;
    assert!(
        !cfg.remote_config_enabled,
        "a fresh device has not opted in"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    roomlerd::config::save(&path, &cfg).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig = spawn_agent_signaling_on(
        roomlerd::signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
            cfg.agent_token.clone(),
        )),
        cfg.clone(),
        path.clone(),
        stop_rx,
    );
    // The hello of this build says the verb.
    wait_for_the_verb(&app, &seeded, &cfg.agent_id).await;

    let desired = format!(
        "/api/tenant/{}/agent/{}/desired-config",
        seeded.tenant_id, cfg.agent_id
    );
    let (s, body) = put_json(
        &app,
        &desired,
        &seeded.admin.access_token,
        json!({ "rc_media_canary": "capture_wait" }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let revision = body["revision"].as_u64().unwrap();
    let rc = answered(&app, &seeded, &cfg.agent_id, revision).await;
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sig).await;
    assert_eq!(
        rc["report"]["outcome"].as_str(),
        Some("not_opted_in"),
        "{rc}"
    );
    assert_eq!(rc["state"].as_str(), Some("refused"), "{rc}");
    assert_eq!(
        roomlerd::config::load(&path).unwrap().rc_media_canary,
        None,
        "nothing written"
    );
}

/// The crash guard through a real agent, started as `run` starts it. The last
/// run opened a session on `capture_wait` and did not survive it: its record
/// is still open. So this start HOLDS the entry, and the owner's standing push
/// of the same list reads `held` on the row, the entry named
/// `capture_wait:crashed`, never `applied`: the desired config is re-sent at
/// every reconnect, and the hold is what keeps a dropped entry dropped. The
/// kill push lifts it, and the row reads `applied`.
#[tokio::test]
async fn an_entry_the_last_run_died_under_reads_held_until_the_list_stops_naming_it() {
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canaryheld").await;
    let mut cfg = enrol_via_agent_lib(&app, &seeded, "mach-canaryheld", "canary held").await;
    cfg.remote_config_enabled = true;
    cfg.rc_media_canary = Some("capture_wait".into());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    roomlerd::config::save(&path, &cfg).unwrap();
    {
        let last_run =
            roomlerd::canary_guard::CanaryGuard::start(&path, cfg.rc_media_canary.as_deref());
        let mark = last_run
            .open(
                ObjectId::new(),
                &[roomlerd::media_paths::MediaPath::CaptureWait],
            )
            .expect("the record is written");
        // The crash: the process goes with the session open.
        std::mem::forget(mark);
    }

    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig = spawn_agent_signaling_guarded(
        roomlerd::signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
            cfg.agent_token.clone(),
        )),
        cfg.clone(),
        path.clone(),
        stop_rx,
    );
    wait_for_the_verb(&app, &seeded, &cfg.agent_id).await;
    let desired = format!(
        "/api/tenant/{}/agent/{}/desired-config",
        seeded.tenant_id, cfg.agent_id
    );

    let (s, body) = put_json(
        &app,
        &desired,
        &seeded.admin.access_token,
        json!({ "rc_media_canary": "capture_wait" }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let revision = body["revision"].as_u64().unwrap();
    let rc = answered(&app, &seeded, &cfg.agent_id, revision).await;
    assert_eq!(rc["state"].as_str(), Some("held"), "{rc}");
    assert_eq!(
        rc["report"]["held"],
        json!(["capture_wait:crashed"]),
        "{rc}"
    );

    // The kill lifts the hold.
    let (s, body) = put_json(
        &app,
        &desired,
        &seeded.admin.access_token,
        json!({ "rc_media_canary": "none" }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let revision = body["revision"].as_u64().unwrap();
    let rc = answered(&app, &seeded, &cfg.agent_id, revision).await;
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sig).await;
    assert_eq!(rc["state"].as_str(), Some("applied"), "{rc}");
    assert!(rc["report"].get("held").is_none(), "{rc}");
    assert_eq!(
        roomlerd::config::load(&path)
            .unwrap()
            .rc_media_canary
            .as_deref(),
        Some("none")
    );
}

/// The sessions the guard's record holds open now: each one's session id and
/// entries, read from the file as the next start would read it.
fn open_records(record: &std::path::Path) -> Vec<(String, Vec<String>)> {
    let Ok(bytes) = std::fs::read(record) else {
        return Vec::new();
    };
    let v: Value = serde_json::from_slice(&bytes).expect("the record parses");
    v["open"]
        .as_array()
        .map(|open| {
            open.iter()
                .map(|o| {
                    let entries = o["entries"]
                        .as_array()
                        .map(|e| {
                            e.iter()
                                .filter_map(|n| n.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    (o["session"].as_str().unwrap_or("").to_owned(), entries)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Until the record holds `n` sessions open, at most `within`.
async fn records_reach(record: &std::path::Path, n: usize, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if open_records(record).len() == n {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    open_records(record).len() == n
}

/// Review F10 — the crash guard's wiring through a REAL guarded agent and
/// real viewer sessions, where its unit tests drive the guard alone:
///
/// * a live session that runs `capture_wait` has its record open in the file
///   the next start reads, written before its peer was built;
/// * the session ends, and the record goes no sooner than the grace after;
/// * a graceful stop with a session live leaves the record standing through
///   the loop's own end (the media code winds down after it, review F5), and
///   `main`'s step after the runtime's shutdown clears it. This harness has
///   no `main`, so the test takes that step itself
///   (`CanaryGuard::finish_clean_stop`, which `run_end::finish_clean_stop`
///   calls); the next start then holds nothing.
#[tokio::test]
async fn a_live_sessions_record_goes_after_its_end_or_at_a_clean_stop() {
    use crate::session_media_plan_tests::open_viewer;
    use roomlerd::canary_guard::{CanaryGuard, record_path};
    let app = TestApp::spawn().await;
    let seeded = app.seed_tenant("canarywire").await;
    let mut cfg = enrol_via_agent_lib(&app, &seeded, "mach-canarywire", "canary wire").await;
    // The device's own list: no push is needed for a session to run it.
    cfg.rc_media_canary = Some("capture_wait".into());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    roomlerd::config::save(&path, &cfg).unwrap();
    let record = record_path(&path);
    let grace = Duration::from_millis(1500);
    let guard = CanaryGuard::start(&path, cfg.rc_media_canary.as_deref()).with_release_grace(grace);
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let sig = crate::agent_tests::spawn_agent_signaling_with_guard(
        roomlerd::signaling::OrgCtx::primary(roomlerd::token_slot::TokenSlot::new(
            cfg.agent_token.clone(),
        )),
        cfg.clone(),
        path.clone(),
        stop_rx,
        guard.clone(),
    );
    wait_for_the_verb(&app, &seeded, &cfg.agent_id).await;

    // A live session: its record is open, naming the entry it runs.
    let viewer = open_viewer(&app, &seeded, &cfg).await;
    assert!(
        records_reach(&record, 1, Duration::from_secs(5)).await,
        "{:?}",
        open_records(&record)
    );
    assert_eq!(open_records(&record)[0].1, ["capture_wait"]);

    // It ends: the record goes, and never before the grace.
    let ended = tokio::time::Instant::now();
    viewer.hang_up().await;
    assert!(
        records_reach(&record, 0, Duration::from_secs(45)).await,
        "the ended session's record stayed: {:?}",
        open_records(&record)
    );
    assert!(ended.elapsed() >= grace, "released inside the grace");

    // A graceful stop with a session live. The grace is long now, so only
    // the clean stop can clear the record.
    let guard = guard.with_release_grace(Duration::from_secs(3600));
    let viewer = open_viewer(&app, &seeded, &cfg).await;
    assert!(records_reach(&record, 1, Duration::from_secs(5)).await);
    guard.ask_clean_stop();
    let _ = stop_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), sig).await;
    assert_eq!(
        open_records(&record).len(),
        1,
        "the loop's end is no clean stop: the media code winds down after it"
    );
    assert_eq!(guard.finish_clean_stop(true), Some(true));
    assert!(open_records(&record).is_empty());
    viewer.hang_up().await;
    let next = CanaryGuard::start(&path, cfg.rc_media_canary.as_deref());
    assert!(next.held_named(cfg.rc_media_canary.as_deref()).is_empty());
}
