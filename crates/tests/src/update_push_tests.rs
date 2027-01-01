// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! FR-168 Part A — `roomler update push`, the CLI leg of the update push, and
//! the record both roads leave (`update_audit`).
//!
//! The origin here is a raw device socket that sends `rc:update.request` as
//! its daemon would for its root CLI, and reads `rc:update.response`. The
//! targets are raw sockets too: what the server sends them is read off the
//! wire, and nothing acts on it.

use std::time::Duration;

use bson::{Document, doc, oid::ObjectId};
use futures::SinkExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::fixtures::{seed::SeededTenant, test_app::TestApp};
use crate::push_deadline_tests::{AgentWs, beat, caps, connect};
use crate::tunnel_tests::{enroll_agent, read_until, wait_agent_offline, wait_agent_online};

const UPDATE: &str = "rc:agent.update";
const RESPONSE: &str = "rc:update.response";

/// The leg on, and a window short enough that one test may ask many times.
async fn leg_on() -> TestApp {
    TestApp::spawn_with_settings(|s| {
        s.rc.update_request = true;
        s.rc.update_request_window = Some(Duration::from_millis(1));
    })
    .await
}

/// A device enrolled in `t` and online, its hello announcing `rpc`.
async fn device_up(
    app: &TestApp,
    t: &SeededTenant,
    machine: &str,
    rpc: &[&str],
) -> (String, AgentWs) {
    let (id, token) = enroll_agent(app, t, machine, machine).await;
    let ws = connect(app, &token, machine, caps(rpc, None)).await;
    wait_agent_online(app, t, &id).await;
    (id, ws)
}

/// The origin's `rc:update.request`, sent and not waited on.
async fn send_request(ws: &mut AgentWs, request_id: &str, targets: Value, pin: Option<&str>) {
    let frame = json!({
        "t": "rc:update.request",
        "request_id": request_id,
        "targets": targets,
        "pin": pin,
    });
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

/// The origin asks, as its daemon does for `roomler update push`, and reads
/// the answer. A pause first, so the 1 ms window has always passed.
async fn ask(ws: &mut AgentWs, targets: Value, pin: Option<&str>) -> Value {
    tokio::time::sleep(Duration::from_millis(5)).await;
    let request_id = ObjectId::new().to_hex();
    send_request(ws, &request_id, targets, pin).await;
    let answer = read_until(ws, RESPONSE).await.expect("the server answered");
    assert_eq!(answer["request_id"], request_id.as_str(), "{answer}");
    answer
}

/// The one result of an answer with one target.
fn only(answer: &Value) -> Value {
    let results = answer["results"].as_array().expect("results");
    assert_eq!(results.len(), 1, "{answer}");
    results[0].clone()
}

/// `PUT …/cli-origin` as `token`, with a raw body.
async fn put_flag(app: &TestApp, tid: &str, aid: &str, token: &str, body: &str) -> (u16, Value) {
    let resp = app
        .auth_put(&format!("/api/tenant/{tid}/agent/{aid}/cli-origin"), token)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

/// The admin flags (or unflags) the device.
async fn flag(app: &TestApp, t: &SeededTenant, aid: &str, on: bool) {
    let body = json!({ "update_push": on }).to_string();
    let (status, r) = put_flag(app, &t.tenant_id, aid, &t.admin.access_token, &body).await;
    assert_eq!(status, 200, "{r}");
    assert_eq!(r["update_push"], on, "{r}");
}

/// `GET …/update-audit?{query}` as the admin.
async fn audit(app: &TestApp, t: &SeededTenant, query: &str) -> Value {
    let resp = app
        .auth_get(
            &format!("/api/tenant/{}/update-audit?{query}", t.tenant_id),
            &t.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    resp.json().await.unwrap()
}

/// The rows of `audit`, newest first.
fn items_of(page: &Value) -> Vec<Value> {
    page["items"].as_array().expect("items").clone()
}

/// The row for `target` (a hex id) among `rows`.
fn row_of(rows: &[Value], target: &str) -> Value {
    rows.iter()
        .find(|r| r["target"] == target)
        .cloned()
        .unwrap_or_else(|| panic!("no row for {target}: {rows:?}"))
}

/// A frame of `t` that arrives within 2 s, or `None`.
async fn frame_within(ws: &mut AgentWs, t: &str) -> Option<Value> {
    use futures::StreamExt;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(v) = serde_json::from_str::<Value>(&text)
                    && v["t"] == t
                {
                    return Some(v);
                }
            }
            Ok(Some(Ok(_))) | Err(_) => continue,
            Ok(Some(Err(_))) | Ok(None) => return None,
        }
    }
    None
}

/// AC2's cells on the seam: a flagged origin pushes a waiting device by id
/// and by name, with the periodic budget (7 h) and one push id; a device
/// that would be cut is refused and sent nothing; a name nobody has is
/// `not_found`. Each target leaves one row, the push's completed.
#[tokio::test]
async fn a_flagged_origin_pushes_only_where_the_push_will_wait() {
    let app = leg_on().await;
    let t = app.seed_tenant("fr168-push").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-origin", &["exec"]).await;
    let (waits, mut waits_ws) = device_up(&app, &t, "fr168-waits", &["update-wait"]).await;
    let (named, mut named_ws) = device_up(&app, &t, "fr168-named", &["update-wait"]).await;
    let (cuts, mut cuts_ws) = device_up(&app, &t, "fr168-cuts", &["exec"]).await;
    flag(&app, &t, &origin, true).await;

    // The flag reads back on the device.
    let dev: Value = app
        .auth_get(
            &format!("/api/tenant/{}/agent/{origin}", t.tenant_id),
            &t.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(dev["cli_origin"]["update_push"], true, "{dev}");

    let answer = ask(
        &mut origin_ws,
        json!([waits, "fr168-named", cuts, "fr168-nobody"]),
        None,
    )
    .await;
    assert_eq!(answer["refused"], Value::Null, "{answer}");
    let results = answer["results"].as_array().expect("results").clone();
    assert_eq!(results.len(), 4, "{answer}");
    let (w, n, c, nobody) = (&results[0], &results[1], &results[2], &results[3]);
    assert_eq!(w["delivered"], true, "{w}");
    assert_eq!(w["waits"], true, "{w}");
    assert_eq!(
        w["deadline_secs"], 25_200,
        "the periodic budget, always: {w}"
    );
    assert_eq!(n["agent_id"], named.as_str(), "resolved by name: {n}");
    assert_eq!(n["delivered"], true, "{n}");
    assert_eq!(w["push_id"], n["push_id"], "one request, one push id");
    assert_eq!(c["refused"], "would_cut", "{c}");
    assert_eq!(c["delivered"], false, "{c}");
    assert_eq!(nobody["refused"], "not_found", "{nobody}");

    for ws in [&mut waits_ws, &mut named_ws] {
        let frame = read_until(ws, UPDATE).await.expect("pushed");
        assert_eq!(frame["deadline_secs"], 25_200, "{frame}");
        assert_eq!(frame["push_id"], w["push_id"], "{frame}");
        assert_eq!(frame["pin"], Value::Null, "{frame}");
    }
    assert!(
        frame_within(&mut cuts_ws, UPDATE).await.is_none(),
        "a device that would be cut is sent nothing"
    );

    // One row a target, the push's completed.
    let page = audit(&app, &t, "road=cli").await;
    let rows = items_of(&page);
    assert_eq!(rows.len(), 4, "{page}");
    let pushed = row_of(&rows, &waits);
    assert_eq!(pushed["road"], "cli", "{pushed}");
    assert_eq!(pushed["origin_agent_id"], origin.as_str(), "{pushed}");
    assert_eq!(pushed["caller"], t.admin.id.as_str(), "the owner: {pushed}");
    assert_eq!(pushed["delivered"], true, "{pushed}");
    assert_eq!(pushed["waits"], true, "{pushed}");
    assert!(pushed.get("not_delivered").is_none(), "completed: {pushed}");
    assert!(pushed["completed_at"].is_string(), "{pushed}");
    assert_eq!(pushed["push_id"], w["push_id"], "{pushed}");
    assert_eq!(pushed["deadline_secs"], 25_200, "{pushed}");
    assert_eq!(row_of(&rows, &cuts)["refused_code"], "would_cut");
    let missing = rows
        .iter()
        .find(|r| r["target_named"] == "fr168-nobody")
        .expect("the unresolved name's row");
    assert_eq!(missing["refused_code"], "not_found", "{missing}");
    assert!(missing.get("target").is_none(), "{missing}");

    // The filters.
    let one = audit(&app, &t, &format!("agent_id={named}")).await;
    assert_eq!(items_of(&one).len(), 1, "{one}");
    let by_push = audit(
        &app,
        &t,
        &format!("push_id={}", w["push_id"].as_str().unwrap()),
    )
    .await;
    assert_eq!(items_of(&by_push).len(), 2, "{by_push}");
}

/// The gates, each answered with its code and a row: an unflagged origin;
/// a foreign device; the origin among others; a downgrade and an unordered
/// pin; an owner without MANAGE_AGENTS; too many targets.
#[tokio::test]
async fn the_cli_leg_refuses_with_its_codes() {
    let app = leg_on().await;
    let t = app.seed_tenant("fr168-gates").await;
    let other = app.seed_tenant("fr168-other").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-g-origin", &["update-wait"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-g-peer", &["update-wait"]).await;
    let (foreign, _foreign_ws) = device_up(&app, &other, "fr168-g-foreign", &["update-wait"]).await;

    // Unflagged: the request is refused, a row a named target.
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    assert_eq!(a["refused"], "origin_not_allowed", "{a}");
    assert_eq!(a["results"], json!([]), "{a}");
    // A request refused as a whole resolves no target: its one row names the
    // request, how many it named and what.
    let page = audit(&app, &t, "road=cli").await;
    let named = &items_of(&page)[0];
    assert_eq!(
        named["target_named"],
        format!("(1 named) {peer}").as_str(),
        "{page}"
    );
    assert_eq!(named["refused_code"], "origin_not_allowed", "{page}");
    assert!(named.get("target").is_none(), "{page}");
    assert!(frame_within(&mut peer_ws, UPDATE).await.is_none());

    flag(&app, &t, &origin, true).await;

    // A device of another org, by its id and by its name, exact or in
    // another case: not found here.
    let a = ask(&mut origin_ws, json!([foreign]), None).await;
    assert_eq!(only(&a)["refused"], "not_found", "{a}");
    let a = ask(&mut origin_ws, json!(["fr168-g-foreign"]), None).await;
    assert_eq!(only(&a)["refused"], "not_found", "{a}");
    let a = ask(&mut origin_ws, json!(["FR168-G-FOREIGN"]), None).await;
    assert_eq!(only(&a)["refused"], "not_found", "{a}");

    // The origin with another target: refused for itself, the other pushed.
    let a = ask(&mut origin_ws, json!([origin, peer]), None).await;
    let results = a["results"].as_array().unwrap();
    assert_eq!(results[0]["refused"], "self_not_alone", "{a}");
    assert_eq!(results[1]["delivered"], true, "{a}");
    read_until(&mut peer_ws, UPDATE).await.expect("pushed");

    // The pin: older than the device is a downgrade, never forced; one
    // outside the release grammar is refused for the whole request, before
    // any target is read.
    let a = ask(&mut origin_ws, json!([peer]), Some("0.0.1")).await;
    assert_eq!(only(&a)["refused"], "pin_downgrade", "{a}");
    let a = ask(&mut origin_ws, json!([peer]), Some("latest-build")).await;
    assert_eq!(a["refused"], "pin_unordered", "{a}");
    assert!(frame_within(&mut peer_ws, UPDATE).await.is_none());

    // Too many targets.
    let many: Vec<String> = (0..1001).map(|i| format!("d{i}")).collect();
    let a = ask(&mut origin_ws, json!(many), None).await;
    assert_eq!(a["refused"], "too_many_targets", "{a}");

    // The owner is a member without MANAGE_AGENTS: forbidden, read now.
    let tid = ObjectId::parse_str(&t.tenant_id).unwrap();
    let oid = ObjectId::parse_str(&origin).unwrap();
    let member = ObjectId::parse_str(&t.member.id).unwrap();
    app.db
        .collection::<Document>("agents")
        .update_one(
            doc! { "_id": oid, "tenant_id": tid },
            doc! { "$set": { "owner_user_id": member } },
        )
        .await
        .unwrap();
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    assert_eq!(a["refused"], "forbidden", "{a}");
    let page = audit(&app, &t, "road=cli").await;
    let newest = &items_of(&page)[0];
    assert_eq!(newest["refused_code"], "forbidden", "{page}");
    assert_eq!(
        newest["target_named"],
        format!("(1 named) {peer}").as_str(),
        "{page}"
    );
    assert_eq!(newest["caller"], t.member.id.as_str(), "{newest}");
}

/// Review r1 — a request refused as a whole writes ONE row naming the
/// request, however many targets it named: the targets were never resolved,
/// so a row each held only the caller's strings, up to 1,000 of them for
/// one frame of any enrolled device. The refusals the origin's own state
/// decides: unflagged; an owner who is no longer a member of the org
/// (FR-163: no principal); a removed origin (no principal at all).
#[tokio::test]
async fn a_request_refused_as_a_whole_writes_one_row() {
    let app = leg_on().await;
    let t = app.seed_tenant("fr168-whole").await;
    let other = app.seed_tenant("fr168-whole-other").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-w-origin", &["exec"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-w-peer", &["update-wait"]).await;

    // Unflagged, five named: one row.
    let a = ask(&mut origin_ws, json!([peer, "a", "b", "c", "d"]), None).await;
    assert_eq!(a["refused"], "origin_not_allowed", "{a}");
    let page = audit(&app, &t, "road=cli").await;
    assert_eq!(page["total"], 1, "{page}");
    let row = &items_of(&page)[0];
    assert_eq!(
        row["target_named"],
        format!("(5 named) {peer}, a, b, c, d").as_str(),
        "{row}"
    );
    assert!(row.get("target").is_none(), "{row}");

    // The owner no longer a member of the org: forbidden, one row, the
    // owner as its caller.
    flag(&app, &t, &origin, true).await;
    let tid = ObjectId::parse_str(&t.tenant_id).unwrap();
    let oid = ObjectId::parse_str(&origin).unwrap();
    let outsider = ObjectId::parse_str(&other.admin.id).unwrap();
    app.db
        .collection::<Document>("agents")
        .update_one(
            doc! { "_id": oid, "tenant_id": tid },
            doc! { "$set": { "owner_user_id": outsider } },
        )
        .await
        .unwrap();
    let a = ask(&mut origin_ws, json!([peer, "a"]), None).await;
    assert_eq!(a["refused"], "forbidden", "{a}");
    let page = audit(&app, &t, "road=cli").await;
    assert_eq!(page["total"], 2, "{page}");
    let row = &items_of(&page)[0];
    assert_eq!(row["refused_code"], "forbidden", "{row}");
    assert_eq!(row["caller"], other.admin.id.as_str(), "{row}");

    // A removed origin whose socket is still up: no principal, one row with
    // no caller.
    app.db
        .collection::<Document>("agents")
        .update_one(
            doc! { "_id": oid, "tenant_id": tid },
            doc! { "$set": { "deleted_at": bson::DateTime::now() } },
        )
        .await
        .unwrap();
    let a = ask(&mut origin_ws, json!([peer, "a", "b"]), None).await;
    assert_eq!(a["refused"], "origin_not_allowed", "{a}");
    let page = audit(&app, &t, "road=cli").await;
    assert_eq!(page["total"], 3, "{page}");
    let row = &items_of(&page)[0];
    assert_eq!(row["refused_code"], "origin_not_allowed", "{row}");
    assert!(row.get("caller").is_none(), "{row}");
    assert!(frame_within(&mut peer_ws, UPDATE).await.is_none());
}

/// Review r1 — a burst of frames the rate refuses writes ONE
/// `rate_limited` row for the window, not one a frame: every inbound frame
/// is a task of its own, and each refused one wrote a row before.
#[tokio::test]
async fn a_burst_of_refused_frames_writes_one_row_a_window() {
    let app = TestApp::spawn_with_settings(|s| s.rc.update_request = true).await;
    let t = app.seed_tenant("fr168-burst").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-b-origin", &["exec"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-b-peer", &["update-wait"]).await;
    flag(&app, &t, &origin, true).await;
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    assert_eq!(only(&a)["delivered"], true, "{a}");
    read_until(&mut peer_ws, UPDATE).await.expect("pushed");

    const BURST: usize = 12;
    for _ in 0..BURST {
        let id = ObjectId::new().to_hex();
        send_request(&mut origin_ws, &id, json!([peer, "a", "b"]), None).await;
    }
    for _ in 0..BURST {
        let a = read_until(&mut origin_ws, RESPONSE)
            .await
            .expect("answered");
        assert_eq!(a["refused"], "rate_limited", "{a}");
    }
    let page = audit(&app, &t, "road=cli").await;
    let limited = items_of(&page)
        .iter()
        .filter(|r| r["refused_code"] == "rate_limited")
        .count();
    assert_eq!(limited, 1, "{page}");
    assert_eq!(page["total"], 2, "the push's row and one refusal: {page}");
    assert!(frame_within(&mut peer_ws, UPDATE).await.is_none());
}

/// Review r1 — nothing a frame carries reaches a row, a log line or the
/// answer unbounded: the request id is kept to 64 characters; a pin outside
/// the release grammar (`(agent-)?v?N.N.N(-rc.N)?`, at most 32 characters)
/// is refused as a whole, nothing is sent, and its row keeps at most 32
/// characters of it. Before, `release_ord` ordered `0.4.251-<anything>` as
/// 0.4.251 and the leg pushed it verbatim.
#[tokio::test]
async fn a_request_writes_nothing_unbounded() {
    let app = leg_on().await;
    let t = app.seed_tenant("fr168-bound").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-u-origin", &["exec"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-u-peer", &["update-wait"]).await;
    flag(&app, &t, &origin, true).await;
    let newest = |page: &Value| items_of(page)[0].clone();
    let chars = |v: &Value| v.as_str().map_or(0, |s| s.chars().count());

    // An over-long request id.
    tokio::time::sleep(Duration::from_millis(5)).await;
    send_request(&mut origin_ws, &"r".repeat(10_000), json!([peer]), None).await;
    let a = read_until(&mut origin_ws, RESPONSE)
        .await
        .expect("answered");
    assert_eq!(only(&a)["delivered"], true, "{}", a["results"]);
    assert!(chars(&a["request_id"]) <= 65, "the answer's id is bounded");
    read_until(&mut peer_ws, UPDATE).await.expect("pushed");
    let row = newest(&audit(&app, &t, "road=cli").await);
    assert!(chars(&row["request_id"]) <= 65, "the row's id is bounded");

    // A long pin that orders as 0.4.251 to `release_ord`.
    let long = format!("0.4.251-{}", "x".repeat(5_000));
    let a = ask(&mut origin_ws, json!([peer]), Some(&long)).await;
    assert_eq!(a["refused"], "pin_unordered", "{}", a["results"]);
    assert!(frame_within(&mut peer_ws, UPDATE).await.is_none());
    let row = newest(&audit(&app, &t, "road=cli").await);
    assert_eq!(row["refused_code"], "pin_unordered", "{row}");
    assert!(chars(&row["pin"]) <= 33, "the row's pin is bounded");

    // A short one with a suffix that is not `-rc.N`.
    let a = ask(&mut origin_ws, json!([peer]), Some("0.4.251-beta")).await;
    assert_eq!(a["refused"], "pin_unordered", "{a}");
    assert!(frame_within(&mut peer_ws, UPDATE).await.is_none());

    // A release tag passes, as typed.
    let a = ask(&mut origin_ws, json!([peer]), Some("agent-v0.4.251")).await;
    assert_eq!(only(&a)["delivered"], true, "{a}");
    let frame = read_until(&mut peer_ws, UPDATE).await.expect("pushed");
    assert_eq!(frame["pin"], "agent-v0.4.251", "{frame}");
}

/// FR-168's field read (2026-12-20), the RED: `--pin 0.4.251`, the CLI
/// help's own example, passed the grammar and went out as asked; the device
/// waited, then dropped it, because it looks a release up by its exact tag
/// and every agent release is tagged `agent-vN.N.N`. Every form the grammar
/// accepts now reaches the target, and the row, as the release tag, and a
/// refusal after the pin's gate records the tag too.
#[tokio::test]
async fn a_bare_version_pin_goes_out_as_its_release_tag() {
    let app = leg_on().await;
    let t = app.seed_tenant("fr168-tag").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-t-origin", &["exec"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-t-peer", &["update-wait"]).await;
    flag(&app, &t, &origin, true).await;

    for (asked, tag) in [
        ("0.4.251", "agent-v0.4.251"),
        ("v0.4.251", "agent-v0.4.251"),
        ("agent-0.4.251", "agent-v0.4.251"),
        ("agent-v0.4.251", "agent-v0.4.251"),
        ("0.4.251-rc.2", "agent-v0.4.251-rc.2"),
    ] {
        let a = ask(&mut origin_ws, json!([peer]), Some(asked)).await;
        let r = only(&a);
        assert_eq!(r["delivered"], true, "{asked}: {a}");
        assert_eq!(r["waits"], true, "{asked}: {a}");
        let frame = read_until(&mut peer_ws, UPDATE).await.expect("pushed");
        assert_eq!(frame["pin"], tag, "{asked}: {frame}");
        assert_eq!(frame["push_id"], r["push_id"], "{asked}: {frame}");
        let page = audit(
            &app,
            &t,
            &format!("push_id={}", r["push_id"].as_str().expect("a push id")),
        )
        .await;
        let row = &items_of(&page)[0];
        assert_eq!(row["pin"], tag, "{asked}: the row as the frame: {row}");
        assert_eq!(row["target"], peer.as_str(), "{row}");
        assert_eq!(row["delivered"], true, "{row}");
    }

    // A downgrade is decided on the tag, and its row keeps the tag.
    let a = ask(&mut origin_ws, json!([peer]), Some("0.0.1")).await;
    assert_eq!(only(&a)["refused"], "pin_downgrade", "{a}");
    assert!(frame_within(&mut peer_ws, UPDATE).await.is_none());
    let page = audit(&app, &t, "road=cli").await;
    let newest = &items_of(&page)[0];
    assert_eq!(newest["refused_code"], "pin_downgrade", "{newest}");
    assert_eq!(newest["pin"], "agent-v0.0.1", "{newest}");
}

/// FR-168 (the operator's ruling of 2026-12-21) — a pin the target already
/// runs is answered `up_to_date`, in every spelling the grammar accepts, and
/// no frame reaches the target's socket. In the field, `--pin 0.4.251` and
/// `--pin v0.4.251` to a device on 0.4.251 were delivered and re-installed
/// it, a restart each. The row is decided when written: `refused_code:
/// up_to_date`, not delivered, never pending, no push id and no deadline.
/// A newer pin, and no pin, still push the same device as before.
#[tokio::test]
async fn a_pin_the_target_already_runs_is_up_to_date_and_sends_nothing() {
    let app = leg_on().await;
    let t = app.seed_tenant("fr168-utd").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-u-origin", &["exec"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-u-peer", &["update-wait"]).await;
    flag(&app, &t, &origin, true).await;

    // Every device of this harness says `agent_version: 0.4.243` in its hello.
    for asked in ["0.4.243", "v0.4.243", "agent-0.4.243", "agent-v0.4.243"] {
        let a = ask(&mut origin_ws, json!([peer]), Some(asked)).await;
        assert!(
            a["refused"].is_null(),
            "{asked}: not refused as a whole: {a}"
        );
        let r = only(&a);
        assert_eq!(r["refused"], "up_to_date", "{asked}: {a}");
        assert_eq!(r["agent_id"], peer.as_str(), "{asked}: {a}");
        assert_eq!(r["delivered"], false, "{asked}: {a}");
        assert_eq!(r["waits"], false, "{asked}: {a}");
        for absent in ["not_delivered", "push_id", "deadline_secs"] {
            assert!(r.get(absent).is_none(), "{asked}: {absent}: {a}");
        }
        let reason = r["reason"].as_str().expect("a reason");
        assert!(
            reason.contains("0.4.243") && reason.contains("nothing was sent"),
            "{asked}: {reason}"
        );
        assert!(
            frame_within(&mut peer_ws, UPDATE).await.is_none(),
            "{asked}: no frame reaches the target"
        );
        let page = audit(&app, &t, &format!("agent_id={peer}")).await;
        let row = &items_of(&page)[0];
        assert_eq!(row["road"], "cli", "{asked}: {row}");
        assert_eq!(row["refused_code"], "up_to_date", "{asked}: {row}");
        assert_eq!(row["pin"], "agent-v0.4.243", "{asked}: {row}");
        assert_eq!(row["delivered"], false, "{asked}: {row}");
        for absent in ["not_delivered", "push_id", "deadline_secs"] {
            assert!(
                row.get(absent).is_none(),
                "{asked}: {absent}, never pending: {row}"
            );
        }
    }
    // Four requests, four rows for the device, each up to date.
    let page = audit(&app, &t, &format!("agent_id={peer}")).await;
    assert_eq!(page["total"], 4, "{page}");

    // A newer pin is pushed as before, as its release tag.
    let a = ask(&mut origin_ws, json!([peer]), Some("0.4.244")).await;
    let r = only(&a);
    assert_eq!(r["delivered"], true, "{a}");
    assert!(r.get("refused").is_none(), "{a}");
    let frame = read_until(&mut peer_ws, UPDATE).await.expect("pushed");
    assert_eq!(frame["pin"], "agent-v0.4.244", "{frame}");
    assert_eq!(frame["push_id"], r["push_id"], "{frame}");

    // No pin: unchanged, pushed; the device answers for itself.
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    assert_eq!(only(&a)["delivered"], true, "{a}");
    let frame = read_until(&mut peer_ws, UPDATE).await.expect("pushed");
    assert!(frame["pin"].is_null(), "{frame}");
}

/// FR-168 — the web road too: the one-device route and the fleet route send
/// a pin in the release grammar as its release tag, and their rows keep the
/// same; a pin outside the grammar still goes out as asked, for an admin's
/// judgement, as before.
#[tokio::test]
async fn the_web_routes_send_a_bare_version_pin_as_its_release_tag() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("fr168-web-tag").await;
    let (a_id, mut a_ws) = device_up(&app, &t, "fr168-wt-a", &["update-wait"]).await;
    let post = |path: String, body: Value| {
        let app = &app;
        let t = &t;
        async move {
            let resp = app
                .auth_post(
                    &format!("/api/tenant/{}/agent/{path}", t.tenant_id),
                    &t.admin.access_token,
                )
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or(Value::Null))
        }
    };
    let row_of_push = |push_id: Value| {
        let app = &app;
        let t = &t;
        async move {
            let page = audit(
                app,
                t,
                &format!("push_id={}", push_id.as_str().expect("a push id")),
            )
            .await;
            items_of(&page)[0].clone()
        }
    };

    // The one-device route.
    let (status, r) = post(format!("{a_id}/update"), json!({ "pin": "0.4.251" })).await;
    assert_eq!(status, 200, "{r}");
    let frame = read_until(&mut a_ws, UPDATE).await.expect("pushed");
    assert_eq!(frame["pin"], "agent-v0.4.251", "{frame}");
    let row = row_of_push(r["push_id"].clone()).await;
    assert_eq!(row["pin"], "agent-v0.4.251", "{row}");
    assert_eq!(row["road"], "web", "{row}");

    // The fleet route.
    let (status, bulk) = post(
        "update".into(),
        json!({ "agent_ids": [a_id], "pin": "v0.4.251-rc.3" }),
    )
    .await;
    assert_eq!(status, 200, "{bulk}");
    let frame = read_until(&mut a_ws, UPDATE).await.expect("pushed");
    assert_eq!(frame["pin"], "agent-v0.4.251-rc.3", "{frame}");
    let row = row_of_push(bulk["results"][0]["push_id"].clone()).await;
    assert_eq!(row["pin"], "agent-v0.4.251-rc.3", "{row}");

    // Outside the grammar: as asked, as before.
    let (status, r) = post(format!("{a_id}/update"), json!({ "pin": "agent-vNEXT" })).await;
    assert_eq!(status, 200, "{r}");
    let frame = read_until(&mut a_ws, UPDATE).await.expect("pushed");
    assert_eq!(frame["pin"], "agent-vNEXT", "{frame}");
}

/// The rate is kept per origin: two flagged origins each get their request
/// in one window, and each is refused its second.
#[tokio::test]
async fn the_rate_is_kept_per_origin() {
    let app = TestApp::spawn_with_settings(|s| s.rc.update_request = true).await;
    let t = app.seed_tenant("fr168-two").await;
    let (one, mut one_ws) = device_up(&app, &t, "fr168-2-one", &["exec"]).await;
    let (two, mut two_ws) = device_up(&app, &t, "fr168-2-two", &["exec"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-2-peer", &["update-wait"]).await;
    flag(&app, &t, &one, true).await;
    flag(&app, &t, &two, true).await;
    for ws in [&mut one_ws, &mut two_ws] {
        let a = ask(ws, json!([peer]), None).await;
        assert_eq!(only(&a)["delivered"], true, "{a}");
        read_until(&mut peer_ws, UPDATE).await.expect("pushed");
    }
    for ws in [&mut one_ws, &mut two_ws] {
        let a = ask(ws, json!([peer]), None).await;
        assert_eq!(a["refused"], "rate_limited", "{a}");
    }
}

/// A removed device that enrolls again is a new device (#3627): its origin
/// flag is off, whatever the removed row said.
#[tokio::test]
async fn a_removed_device_enrolled_again_starts_unflagged() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("fr168-revive").await;
    let (id, ws) = device_up(&app, &t, "fr168-revive-dev", &["exec"]).await;
    flag(&app, &t, &id, true).await;
    let resp = app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{id}", t.tenant_id),
            &t.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    drop(ws);
    let (again, _token) = enroll_agent(&app, &t, "fr168-revive-dev", "fr168-revive-dev").await;
    assert_eq!(again, id, "the same row, revived");
    let dev: Value = app
        .auth_get(
            &format!("/api/tenant/{}/agent/{id}", t.tenant_id),
            &t.admin.access_token,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // The flag reads back absent while every flag is off.
    assert_ne!(dev["cli_origin"]["update_push"], true, "{dev}");
    assert!(dev.get("cli_origin").is_none(), "{dev}");
}

/// The switch is off by default: the leg answers `disabled` and writes no
/// row, whatever the origin's flag.
#[tokio::test]
async fn off_by_default_the_leg_answers_disabled_and_writes_nothing() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("fr168-off").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-o-origin", &["update-wait"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-o-peer", &["update-wait"]).await;
    flag(&app, &t, &origin, true).await;
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    assert_eq!(a["refused"], "disabled", "{a}");
    assert!(frame_within(&mut peer_ws, UPDATE).await.is_none());
    let page = audit(&app, &t, "").await;
    assert_eq!(page["total"], 0, "{page}");
}

/// With `rc.update_wait` off no push would wait, so every target is
/// `would_cut`, its verb notwithstanding.
#[tokio::test]
async fn with_the_wait_off_every_target_would_be_cut() {
    let app = TestApp::spawn_with_settings(|s| {
        s.rc.update_request = true;
        s.rc.update_wait = false;
    })
    .await;
    let t = app.seed_tenant("fr168-nowait").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-w-origin", &["exec"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-w-peer", &["update-wait"]).await;
    flag(&app, &t, &origin, true).await;
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    assert_eq!(only(&a)["refused"], "would_cut", "{a}");
    assert!(frame_within(&mut peer_ws, UPDATE).await.is_none());
}

/// One request per origin per minute, at the default window; the refusal is
/// a row of its own.
#[tokio::test]
async fn one_request_per_origin_per_minute() {
    let app = TestApp::spawn_with_settings(|s| s.rc.update_request = true).await;
    let t = app.seed_tenant("fr168-rate").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-r-origin", &["exec"]).await;
    let (peer, mut peer_ws) = device_up(&app, &t, "fr168-r-peer", &["update-wait"]).await;
    flag(&app, &t, &origin, true).await;
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    assert_eq!(only(&a)["delivered"], true, "{a}");
    read_until(&mut peer_ws, UPDATE).await.expect("pushed");
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    assert_eq!(a["refused"], "rate_limited", "{a}");
    let page = audit(&app, &t, "road=cli").await;
    assert_eq!(items_of(&page)[0]["refused_code"], "rate_limited", "{page}");
    assert_eq!(page["total"], 2, "{page}");
}

/// A target with no socket: not delivered, and the row and the answer say
/// `offline`.
#[tokio::test]
async fn an_offline_target_is_not_delivered_and_says_so() {
    let app = leg_on().await;
    let t = app.seed_tenant("fr168-offline").await;
    let (origin, mut origin_ws) = device_up(&app, &t, "fr168-f-origin", &["exec"]).await;
    let (peer, peer_ws) = device_up(&app, &t, "fr168-f-peer", &["update-wait"]).await;
    flag(&app, &t, &origin, true).await;
    drop(peer_ws);
    wait_agent_offline(&app, &t, &peer).await;
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    let r = only(&a);
    assert_eq!(r["delivered"], false, "{a}");
    assert_eq!(r["not_delivered"], "offline", "{a}");
    assert_eq!(r["waits"], false, "{a}");
    let page = audit(&app, &t, &format!("agent_id={peer}")).await;
    let row = &items_of(&page)[0];
    assert_eq!(row["not_delivered"], "offline", "{row}");
    assert!(row["completed_at"].is_string(), "{row}");
}

/// P1 — the web routes leave rows too, refusals included, with the admin as
/// the caller; with `rc.update_audit` off neither road writes one.
#[tokio::test]
async fn the_web_routes_leave_rows_and_the_audit_switch_silences_both_roads() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("fr168-web").await;
    let (a_id, mut a_ws) = device_up(&app, &t, "fr168-web-a", &["update-wait"]).await;
    let (b_id, mut b_ws) = device_up(&app, &t, "fr168-web-b", &["exec"]).await;
    let post = |path: String, body: Value| {
        let app = &app;
        let t = &t;
        async move {
            let resp = app
                .auth_post(
                    &format!("/api/tenant/{}/agent/{path}", t.tenant_id),
                    &t.admin.access_token,
                )
                .json(&body)
                .send()
                .await
                .unwrap();
            let status = resp.status().as_u16();
            (status, resp.json::<Value>().await.unwrap_or(Value::Null))
        }
    };

    let (status, r) = post(format!("{a_id}/update"), json!({})).await;
    assert_eq!(status, 200, "{r}");
    read_until(&mut a_ws, UPDATE).await.expect("pushed");
    let (status, _) = post(format!("{a_id}/update"), json!({ "pin": "0.0.1" })).await;
    assert_eq!(status, 409, "a downgrade without force");
    let (status, bulk) = post(
        "update".into(),
        json!({ "agent_ids": [a_id, b_id], "deadline_secs": 600 }),
    )
    .await;
    assert_eq!(status, 200, "{bulk}");
    read_until(&mut a_ws, UPDATE).await.expect("pushed");
    read_until(&mut b_ws, UPDATE).await.expect("pushed");

    let page = audit(&app, &t, "road=web").await;
    let rows = items_of(&page);
    assert_eq!(rows.len(), 4, "{page}");
    for r in &rows {
        assert_eq!(r["caller"], t.admin.id.as_str(), "{r}");
        assert!(r.get("origin_agent_id").is_none(), "{r}");
    }
    // Newest first: the bulk's two, the refusal, the single push.
    let single = &rows[3];
    assert_eq!(single["target"], a_id.as_str(), "{single}");
    assert_eq!(single["push_id"], r["push_id"], "{single}");
    assert_eq!(single["deadline_secs"], 900, "{single}");
    assert_eq!(single["delivered"], true, "{single}");
    assert_eq!(single["waits"], true, "{single}");
    assert_eq!(rows[2]["refused_code"], "pin_downgrade", "{}", rows[2]);
    // The pin as the route read it: its release tag (FR-168's field read).
    assert_eq!(rows[2]["pin"], "agent-v0.0.1", "{}", rows[2]);
    assert_eq!(row_of(&rows[..2], &b_id)["waits"], false);

    // The audit switch off: both roads push, and neither writes.
    let quiet = TestApp::spawn_with_settings(|s| {
        s.rc.update_audit = false;
        s.rc.update_request = true;
    })
    .await;
    let t = quiet.seed_tenant("fr168-quiet").await;
    let (origin, mut origin_ws) = device_up(&quiet, &t, "fr168-q-origin", &["exec"]).await;
    let (peer, mut peer_ws) = device_up(&quiet, &t, "fr168-q-peer", &["update-wait"]).await;
    flag(&quiet, &t, &origin, true).await;
    let a = ask(&mut origin_ws, json!([peer]), None).await;
    assert_eq!(only(&a)["delivered"], true, "{a}");
    read_until(&mut peer_ws, UPDATE).await.expect("pushed");
    let resp = quiet
        .auth_post(
            &format!("/api/tenant/{}/agent/{peer}/update", t.tenant_id),
            &t.admin.access_token,
        )
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let page = audit(&quiet, &t, "").await;
    assert_eq!(page["total"], 0, "{page}");
}

/// The flag's route: MANAGE_AGENTS decided before the body and the id are
/// read; a foreign device is 404; absent leaves the flag as stored. The
/// audit's read asks the same right.
#[tokio::test]
async fn the_flag_route_decides_its_gate_first_and_stays_in_the_org() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("fr168-flag").await;
    let other = app.seed_tenant("fr168-flag-other").await;
    let (id, _ws) = device_up(&app, &t, "fr168-flag-dev", &["exec"]).await;
    let (foreign, _fws) = device_up(&app, &other, "fr168-flag-foreign", &["exec"]).await;
    let tid = &t.tenant_id;

    // A member without the right: 403 for a good body, a broken body and a
    // broken id alike.
    for (aid, body) in [
        (id.as_str(), r#"{"update_push":true}"#),
        (id.as_str(), "{not json"),
        ("not-an-id", r#"{"update_push":true}"#),
    ] {
        let (status, r) = put_flag(&app, tid, aid, &t.member.access_token, body).await;
        assert_eq!(status, 403, "{aid} {body}: {r}");
    }
    // The audit's read: the member is refused whatever the query says, the
    // query a holder sent is read after the gate (review r1: `Query<T>`
    // answered a broken query 400 before the gate ran).
    let read = |query: &'static str, token: String| {
        let app = &app;
        async move {
            app.auth_get(&format!("/api/tenant/{tid}/update-audit{query}"), &token)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    assert_eq!(read("", t.member.access_token.clone()).await, 403);
    assert_eq!(
        read("?page=not-a-number", t.member.access_token.clone()).await,
        403
    );
    assert_eq!(
        read("?page=not-a-number", t.admin.access_token.clone()).await,
        400
    );

    // Another org's admin: our device under their org is not found, and our
    // org's route refuses them.
    let body = r#"{"update_push":true}"#;
    let (status, r) = put_flag(&app, &other.tenant_id, &id, &other.admin.access_token, body).await;
    assert_eq!(status, 404, "{r}");
    let (status, r) = put_flag(&app, tid, &id, &other.admin.access_token, body).await;
    assert_eq!(status, 403, "{r}");

    // The admin: a broken body is the client's error; a foreign device is
    // not found here.
    let (status, _) = put_flag(&app, tid, &id, &t.admin.access_token, "{not json").await;
    assert!((400..500).contains(&status) && status != 403, "{status}");
    let (status, _) = put_flag(
        &app,
        tid,
        &foreign,
        &t.admin.access_token,
        r#"{"update_push":true}"#,
    )
    .await;
    assert_eq!(status, 404, "another org's device");

    // Set, then an empty body leaves it, then clear.
    flag(&app, &t, &id, true).await;
    let (status, r) = put_flag(&app, tid, &id, &t.admin.access_token, "{}").await;
    assert_eq!((status, r["update_push"].clone()), (200, json!(true)));
    flag(&app, &t, &id, false).await;
}

/// AC3's cell on the seam: the origin pushes itself, alone, and reads its own
/// word from the device list, which carries words only to a flagged origin.
#[tokio::test]
async fn the_origin_pushes_itself_alone_and_reads_its_word() {
    let app = TestApp::spawn_with_settings(|s| {
        s.rc.update_request = true;
        s.rc.update_request_window = Some(Duration::from_millis(1));
        s.rc.update_request_deadline_secs = Some(3);
    })
    .await;
    let t = app.seed_tenant("fr168-self").await;
    let (origin, token) = enroll_agent(&app, &t, "fr168-s-origin", "fr168-s-origin").await;
    let mut ws = connect(&app, &token, "fr168-s-origin", caps(&["update-wait"], None)).await;
    wait_agent_online(&app, &t, &origin).await;

    let devices = |token: String| {
        let app = &app;
        async move {
            let resp = app
                .auth_get("/api/agent/self/devices", &token)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 200);
            let page: Value = resp.json().await.unwrap();
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["is_self"] == true)
                .cloned()
                .expect("the self row")
        }
    };

    // Unflagged: its own word is not carried, even when it has one.
    let waiting = |push_id: &str| {
        json!({
            "push_id": push_id,
            "state": "waiting",
            "waits_for": ["1 remote-control session(s)"],
            "until_unix": 1_796_000_900u64,
            "version": "0.4.251",
        })
    };
    beat(&mut ws, caps(&["update-wait"], Some(waiting("p0")))).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let row = devices(token.clone()).await;
    assert!(row.get("update_wait").is_none(), "unflagged: {row}");

    flag(&app, &t, &origin, true).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let request_id = ObjectId::new().to_hex();
    ws.send(Message::Text(
        json!({
            "t": "rc:update.request",
            "request_id": request_id,
            "targets": [origin],
        })
        .to_string()
        .into(),
    ))
    .await
    .unwrap();
    let frame = read_until(&mut ws, UPDATE).await.expect("pushed itself");
    assert_eq!(frame["deadline_secs"], 3, "{frame}");
    let answer = read_until(&mut ws, RESPONSE).await.expect("answered");
    let r = only(&answer);
    assert_eq!(r["delivered"], true, "{answer}");
    assert_eq!(r["waits"], true, "{answer}");
    let push_id = frame["push_id"].as_str().unwrap().to_string();
    assert_eq!(r["push_id"], push_id.as_str());

    // Its word reaches its own row in the device list. Until then the row carries the
    // older one of above, now that the origin is flagged.
    beat(&mut ws, caps(&["update-wait"], Some(waiting(&push_id)))).await;
    let mut seen = Value::Null;
    for _ in 0..25 {
        seen = devices(token.clone()).await;
        if seen["update_wait"]["push_id"] == push_id.as_str() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(seen["update_wait"]["push_id"], push_id.as_str(), "{seen}");
    assert_eq!(seen["update_wait"]["state"], "waiting", "{seen}");
}
