// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5302 — a media worker that does not answer, seen from the socket. One
//! connection's messages run one after another, so a request the worker leaves
//! unanswered must end by itself: the page is told which command failed, and
//! what the person sent behind it, a leave above all, is acted on.
//!
//! The cells hold the worker's answers back (`RoomManager::hold_answers`). The
//! worker did what it was asked, so a late answer brings something that must
//! be closed and not recorded; `room_manager.rs`'s own tests read that in the
//! worker, these read what the people in the call see.

use futures::SinkExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::cluster_tests::{
    UserWs, call_across_pods, conf, connect_user_ws_conn, frames_within, next_frame_of,
};
use crate::conference_view_tests::producer_params;
use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;
use roomler_ai_api::cluster::directory::media_key;

/// What the person reads (`media::answer::NotAnswered`).
const NOT_ANSWERED: &str = "The media server did not answer in time — please try again";

async fn send(ws: &mut UserWs, msg_type: &str, data: Value) {
    ws.send(Message::Text(
        json!({ "type": msg_type, "data": data }).to_string().into(),
    ))
    .await
    .unwrap();
}

async fn send_microphone(ws: &mut UserWs, room_id: &str, ssrc: u32) {
    send(
        ws,
        "media:produce",
        json!({
            "room_id": room_id,
            "kind": "audio",
            "rtp_parameters": producer_params("audio", ssrc),
            "source": "audio",
        }),
    )
    .await;
}

/// `media:join`, up to the transports, which it returns.
async fn media_join(ws: &mut UserWs, room_id: &str) -> Value {
    let join = json!({ "room_id": room_id, "caps": ["view"] });
    send(ws, "media:join", join).await;
    next_frame_of(ws, "media:transport_created").await
}

/// The error that ends `command`, in the person's words.
async fn assert_not_answered(ws: &mut UserWs, command: &str) {
    let error = next_frame_of(ws, "media:error").await;
    assert_eq!(error["data"]["request"], command, "{error}");
    assert_eq!(error["data"]["message"], NOT_ANSWERED, "{error}");
}

/// A call on one pod: the admin in its media, and the member's session and
/// socket, with that socket's connection. The member's media is the cell's.
async fn call_with_a_member(app: &TestApp) -> (SeededTenant, UserWs, UserWs, String) {
    let tenant = app.seed_tenant("answer").await;
    let room = tenant.rooms[0].id.clone();
    let post = async |action: &str, token: &str, connection: Option<&str>| {
        let path = format!("/api/tenant/{}/room/{room}/call/{action}", tenant.tenant_id);
        let resp = app
            .auth_post(&path, token)
            .json(&json!({ "connection_id": connection }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200, "call/{action}");
    };
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    post("start", admin, None).await;
    let (mut host, c0) = connect_user_ws_conn(app, admin).await;
    post("join", admin, Some(&c0)).await;
    media_join(&mut host, &room).await;
    let (page, c1) = connect_user_ws_conn(app, member).await;
    post("join", member, Some(&c1)).await;
    (tenant, host, page, c1)
}

/// A call whose router does not come. It has begun all the same, so its
/// members hear of it, as of any other call: the next start finds the call in
/// progress and tells no one. The first join asks for the router again.
#[tokio::test]
async fn a_call_whose_router_does_not_come_is_told_to_its_members() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("router").await;
    let room = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    let post = async |action: &str, token: &str, body: Value| {
        let path = format!("/api/tenant/{}/room/{room}/{action}", tenant.tenant_id);
        app.auth_post(&path, token)
            .json(&body)
            .send()
            .await
            .unwrap()
    };
    // The member is a member of the room, so its call's notices are theirs.
    assert_eq!(post("join", member, json!({})).await.status().as_u16(), 200);
    let (mut page, _) = connect_user_ws_conn(&app, member).await;

    let held = conf(&app).room_manager.hold_answers("create_router");
    let started = post("call/start", admin, json!({})).await;
    let told = next_frame_of(&mut page, "room:call_started").await;
    assert_eq!(told["data"]["room_id"], room.as_str(), "{told}");
    assert_eq!(started.status().as_u16(), 200, "call/start");
    drop(held);

    let (mut host, connection) = connect_user_ws_conn(&app, admin).await;
    let joined = post("call/join", admin, json!({ "connection_id": connection })).await;
    assert_eq!(joined.status().as_u16(), 200, "call/join");
    media_join(&mut host, room).await;
}

/// A join that opens the call's media room, as the first one does on a pod
/// that took the call over, and gets no router: the page is told that its join
/// failed, and the join it sends then opens the room.
#[tokio::test]
async fn a_join_that_gets_no_router_is_told_and_the_next_one_opens_the_room() {
    let app = TestApp::spawn().await;
    let (tenant, _host, mut page, connection) = call_with_a_member(&app).await;
    let room = &tenant.rooms[0].id;
    let rooms = &conf(&app).room_manager;
    rooms.remove_room(&bson::oid::ObjectId::parse_str(room).unwrap());

    let held = rooms.hold_answers("create_router");
    send(&mut page, "media:join", json!({ "room_id": room })).await;
    assert_not_answered(&mut page, "media:join").await;
    assert_eq!(rooms.room_count(), 0, "a room with no router");
    drop(held);

    media_join(&mut page, room).await;
    assert!(
        rooms.get_connection_room(&connection).is_some(),
        "the next join holds no seat"
    );
}

/// The report: a join's first track is not answered, and the person leaves.
/// The page hears that its track failed, and the leave is acted on while the
/// worker is still silent: the other person sees them go. The answer that
/// comes afterwards brings nobody a track, and the next join on the same
/// connection works.
#[tokio::test]
async fn a_leave_behind_a_track_the_worker_does_not_answer_is_acted_on() {
    let app = TestApp::spawn().await;
    let (tenant, mut host, mut page, connection) = call_with_a_member(&app).await;
    let room = &tenant.rooms[0].id;
    media_join(&mut page, room).await;

    let held = conf(&app).room_manager.hold_answers("produce");
    send_microphone(&mut page, room, 7001).await;
    send(&mut page, "media:leave", json!({ "room_id": room })).await;

    assert_not_answered(&mut page, "media:produce").await;
    let left = next_frame_of(&mut host, "media:peer_left").await;
    assert_eq!(left["data"]["connection_id"], connection.as_str(), "{left}");
    assert_eq!(
        conf(&app).room_manager.get_connection_room(&connection),
        None,
        "the person who left still holds a seat"
    );

    drop(held);
    for (who, ws) in [("the page", &mut page), ("the host", &mut host)] {
        let late: Vec<Value> = frames_within(ws, 1_000)
            .await
            .into_iter()
            .filter(|f| f["type"].as_str().is_some_and(|t| t.starts_with("media:")))
            .collect();
        assert!(late.is_empty(), "{who} heard of the late track: {late:?}");
    }

    media_join(&mut page, room).await;
    send_microphone(&mut page, room, 7002).await;
    let produced = next_frame_of(&mut page, "media:produce_result").await;
    let heard = next_frame_of(&mut host, "media:new_producer").await;
    assert_eq!(
        heard["data"]["producer_id"], produced["data"]["id"],
        "{heard}"
    );
}

/// The join itself, unanswered: the page is told that its join failed, which
/// a refused join is not named in, holds no seat, and joins when it asks again.
#[tokio::test]
async fn a_join_the_worker_does_not_answer_is_told_and_the_next_one_works() {
    let app = TestApp::spawn().await;
    let (tenant, _host, mut page, connection) = call_with_a_member(&app).await;
    let room = &tenant.rooms[0].id;

    let held = conf(&app).room_manager.hold_answers("create_transports");
    send(&mut page, "media:join", json!({ "room_id": room })).await;
    assert_not_answered(&mut page, "media:join").await;
    drop(held);
    assert_eq!(
        conf(&app).room_manager.get_connection_room(&connection),
        None,
        "a join that was not answered holds a seat"
    );

    media_join(&mut page, room).await;

    // A join that is refused, not unanswered: its page asks once more.
    let elsewhere = &tenant.rooms[1].id;
    send(&mut page, "media:join", json!({ "room_id": elsewhere })).await;
    let refused = next_frame_of(&mut page, "media:error").await;
    assert!(refused["data"].get("request").is_none(), "{refused}");
}

/// The other commands that wait for the worker are told as well: a transport's
/// connect, a view report, and a pause. The room hears of the pause all the
/// same, since it is what the person did.
#[tokio::test]
async fn a_connect_a_view_and_a_pause_the_worker_does_not_answer_are_told() {
    let app = TestApp::spawn().await;
    let (tenant, mut host, mut page, _) = call_with_a_member(&app).await;
    let room = &tenant.rooms[0].id;
    let made = media_join(&mut page, room).await;
    send_microphone(&mut page, room, 7004).await;
    let track = next_frame_of(&mut page, "media:produce_result").await["data"]["id"].clone();

    let rooms = &conf(&app).room_manager;
    let fingerprint = json!({ "algorithm": "sha-256", "value": vec!["AB"; 32].join(":") });
    for (kind, command, data) in [
        (
            "connect_transport",
            "media:connect_transport",
            json!({
                "room_id": room,
                "transport_id": made["data"]["send_transport"]["id"],
                "dtls_parameters": { "role": "client", "fingerprints": [fingerprint] },
            }),
        ),
        (
            "view",
            "media:view",
            json!({ "room_id": room, "seq": 1, "video": [] }),
        ),
        (
            "producer_pause",
            "media:producer_pause",
            json!({ "room_id": room, "producer_id": track, "paused": true }),
        ),
    ] {
        let _held = rooms.hold_answers(kind);
        send(&mut page, command, data).await;
        assert_not_answered(&mut page, command).await;
    }
    let paused = next_frame_of(&mut host, "media:producer_paused").await;
    assert_eq!(paused["data"]["producer_id"], track, "{paused}");
    assert_eq!(paused["data"]["paused"], true, "{paused}");
}

/// The same track from a socket on the other pod: its pod waits for the pod
/// that serves the call for longer than that pod waits for its worker, so the
/// person hears of the worker, and the serving pod keeps its claim on the
/// call. Without the claim it would fold the call and throw everyone out.
#[tokio::test]
async fn a_forwarded_track_the_worker_does_not_answer_leaves_the_call_where_it_is() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    let Some(dir) = app1.state.cluster_directory.clone() else {
        eprintln!("skipping: no Redis available");
        return;
    };
    let (_tenant, room_id, mut host, mut member, conn) = call_across_pods(&app1, &app2).await;

    let _held = conf(&app1).room_manager.hold_answers("produce");
    send_microphone(&mut member, &room_id, 7003).await;
    assert_not_answered(&mut member, "media:produce").await;
    let claim = dir.get(&media_key(&room_id)).await.unwrap();
    assert!(
        claim.is_some_and(|raw| raw.contains(&app1.state.pod.pod_id)),
        "the pod serving the call lost its claim on it"
    );

    // And the leave behind it reaches the serving pod.
    send(&mut member, "media:leave", json!({ "room_id": room_id })).await;
    let left = next_frame_of(&mut host, "media:peer_left").await;
    assert_eq!(left["data"]["connection_id"], conn.as_str(), "{left}");
}
