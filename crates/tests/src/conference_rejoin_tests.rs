// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5041 — a call follows its page's socket. A page whose socket came back
//! under a new connection enters the call again on it (`ui/src/stores/
//! conference.ts` `rejoin`): `call/start`, `call/join` naming the new
//! connection, then `media:join` naming the connection it replaces. These
//! hold the server's half of that:
//!
//! - a start of a call already in progress tells no one: the room hears
//!   "a call started" once, from the start that began it;
//! - the join ends the replaced connection's media at once, and only when
//!   that connection is the caller's own seat in this room.

use crate::fixtures::test_app::TestApp;
use bson::{Document, doc, oid::ObjectId};
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A user socket, and the connection id the server gave it.
async fn connect(app: &TestApp, token: &str) -> (WsStream, String) {
    let url = format!("ws://{}/ws?token={}", app.addr, token);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("WS connect failed");
    let first = ws.next().await.expect("no frame").expect("ws error");
    let parsed: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
    assert_eq!(parsed["type"], "connected");
    let id = parsed["connection_id"]
        .as_str()
        .expect("connected frame carries connection_id")
        .to_string();
    (ws, id)
}

/// The next frame of type `ty`, skipping the others. A `media:error` while
/// waiting for something else fails the test with its message.
async fn next_of(ws: &mut WsStream, ty: &str, secs: u64) -> Value {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = tokio::time::timeout(remaining, ws.next())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {ty}"))
            .expect("ws stream ended")
            .expect("ws frame error");
        let Ok(v) = serde_json::from_str::<Value>(msg.to_text().unwrap_or_default()) else {
            continue;
        };
        if v["type"] == ty {
            return v;
        }
        assert_ne!(v["type"], "media:error", "waiting for {ty}: {v}");
    }
}

/// Every frame up to and including the first of type `until`.
async fn frames_until(ws: &mut WsStream, until: &str, secs: u64) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut seen = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let msg = tokio::time::timeout(remaining, ws.next())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {until}; saw {seen:?}"))
            .expect("ws stream ended")
            .expect("ws frame error");
        let Ok(v) = serde_json::from_str::<Value>(msg.to_text().unwrap_or_default()) else {
            continue;
        };
        let last = v["type"] == until;
        seen.push(v);
        if last {
            return seen;
        }
    }
}

async fn send(ws: &mut WsStream, ty: &str, data: Value) {
    let frame = serde_json::json!({ "type": ty, "data": data });
    ws.send(Message::Text(serde_json::to_string(&frame).unwrap().into()))
        .await
        .unwrap();
}

/// `POST …/call/<action>`, with the connection the session is for.
async fn call(
    app: &TestApp,
    tenant_id: &str,
    room_id: &str,
    token: &str,
    action: &str,
    connection_id: Option<&str>,
) {
    let req = app.auth_post(
        &format!("/api/tenant/{tenant_id}/room/{room_id}/call/{action}"),
        token,
    );
    let req = match connection_id {
        Some(cid) => req.json(&serde_json::json!({ "connection_id": cid })),
        None => req,
    };
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "call/{action}");
}

/// `media:join` on this socket, naming the connection it replaces when given,
/// up to the transports.
async fn media_join(ws: &mut WsStream, room_id: &str, replaces: Option<&str>) {
    let mut data = serde_json::json!({ "room_id": room_id });
    if let Some(old) = replaces {
        data["replaces"] = Value::from(old);
    }
    send(ws, "media:join", data).await;
    next_of(ws, "media:router_capabilities", 10).await;
    next_of(ws, "media:transport_created", 10).await;
}

/// Whether this socket's connection holds a seat in the room's media. A
/// `media:produce` with no kind is answered "Invalid kind" by a seated
/// connection, and "Not a participant of this call" by any other: the seat
/// check runs first (`media_gate.rs`).
async fn seated(ws: &mut WsStream, room_id: &str) -> bool {
    send(
        ws,
        "media:produce",
        serde_json::json!({ "room_id": room_id }),
    )
    .await;
    let err = next_of(ws, "media:error", 5).await;
    match err["data"]["message"].as_str() {
        Some("Invalid kind") => true,
        Some("Not a participant of this call") => false,
        _ => panic!("unexpected answer to the seat probe: {err}"),
    }
}

/// The notifications of type `call` in this person's bell.
async fn call_bells(app: &TestApp, token: &str) -> usize {
    let json: Value = app
        .auth_get("/api/notification", token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    json["items"]
        .as_array()
        .expect("items")
        .iter()
        .filter(|n| n["notification_type"] == "call")
        .count()
}

/// M1 — `call/start` on a call already in progress changes nothing for the
/// room. Only the start that flips the room to `in_progress` tells the
/// members: the `room:call_started` snackbar on their pages, a bell row, and a
/// web push to the ones offline. A page that rejoins after its socket came
/// back starts the call again (a roll needs it: the new pod's boot ends every
/// call), and so does every person's own Join. Neither is a call starting.
#[tokio::test]
async fn a_start_of_a_call_in_progress_tells_no_one() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("rejoin1").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    // The member is a member of the room, so its call's notices are theirs.
    let resp = app
        .auth_post(&format!("/api/tenant/{tid}/room/{rid}/join"), member)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "room join");
    let (mut page, _) = connect(&app, member).await;

    // The start that begins the call tells the room.
    call(&app, tid, rid, admin, "start", None).await;
    let started = next_of(&mut page, "room:call_started", 5).await;
    assert_eq!(started["data"]["room_id"], rid.as_str(), "{started}");

    // The caller's page starts it again (a rejoin), and the member starts it
    // too, as their own Join does.
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, member, "start", None).await;

    // A join's count update marks the end: what the starts sent, the page
    // has by then (one socket delivers in order).
    call(&app, tid, rid, admin, "join", None).await;
    let frames = frames_until(&mut page, "room:call_updated", 5).await;
    let again: Vec<&Value> = frames
        .iter()
        .filter(|f| f["type"] == "room:call_started")
        .collect();
    assert!(
        again.is_empty(),
        "a start of a call in progress told the room it started: {again:?}"
    );

    // One bell for the member, from the start that began the call, and none
    // for the caller, whom the member's start would have rung.
    assert_eq!(call_bells(&app, member).await, 1, "the member's call bells");
    assert_eq!(call_bells(&app, admin).await, 0, "the caller's call bells");
}

/// m1 — a page whose socket came back under a new connection joins the
/// call's media naming the connection it replaces. The server ends that
/// connection's media at once, as its own `media:leave` would, and not when
/// its socket's close arrives, which on a half-open socket is the 90 s
/// receive deadline. Until then the others saw a frozen tile of this person
/// beside the live one, and the page was sent its own old producers.
#[tokio::test]
async fn a_join_that_names_its_pages_old_connection_ends_that_connections_media_at_once() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("rejoin2").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    call(&app, tid, rid, admin, "start", None).await;

    // The person's page, in the call on its first socket.
    let (mut old, c1) = connect(&app, admin).await;
    call(&app, tid, rid, admin, "join", Some(&c1)).await;
    media_join(&mut old, rid, None).await;
    // Someone else in the call.
    let (mut other, cm) = connect(&app, member).await;
    call(&app, tid, rid, member, "join", Some(&cm)).await;
    media_join(&mut other, rid, None).await;

    // The page's socket came back under a new connection. The server has not
    // seen the old one close: it is still open here.
    let (mut new, c2) = connect(&app, admin).await;
    call(&app, tid, rid, admin, "join", Some(&c2)).await;
    media_join(&mut new, rid, Some(&c1)).await;

    let left = next_of(&mut other, "media:peer_left", 5).await;
    assert_eq!(left["data"]["connection_id"], c1.as_str(), "{left}");
    assert!(
        !seated(&mut old, rid).await,
        "the replaced connection still holds its seat"
    );
    assert!(
        seated(&mut new, rid).await,
        "the joining connection lost its seat"
    );
    assert!(
        seated(&mut other, rid).await,
        "the other person lost their seat"
    );
    drop(old);
}

/// m1 — the connection a join names is ended only when it is the caller's
/// own seat in the room joined. Another person's connection, the caller's
/// seat in another room, an id that names no one, and the joining connection
/// itself are all left as they are: a join ends nobody else's media, and none
/// of the caller's other devices but the one it names.
#[tokio::test]
async fn a_join_ends_no_connection_but_the_callers_own_in_this_room() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("rejoin3").await;
    let tid = &tenant.tenant_id;
    let (room, elsewhere) = (&tenant.rooms[0].id, &tenant.rooms[1].id);
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    call(&app, tid, room, admin, "start", None).await;
    call(&app, tid, elsewhere, admin, "start", None).await;

    // The caller's first device, and another person, in the call.
    let (mut device, c1) = connect(&app, admin).await;
    call(&app, tid, room, admin, "join", Some(&c1)).await;
    media_join(&mut device, room, None).await;
    let (mut other, cm) = connect(&app, member).await;
    call(&app, tid, room, member, "join", Some(&cm)).await;
    media_join(&mut other, room, None).await;

    // Another person's connection.
    let (mut b, c2) = connect(&app, admin).await;
    call(&app, tid, room, admin, "join", Some(&c2)).await;
    media_join(&mut b, room, Some(&cm)).await;
    assert!(
        seated(&mut other, room).await,
        "another person's seat was ended"
    );

    // An id that names no one.
    let (mut c, c3) = connect(&app, admin).await;
    call(&app, tid, room, admin, "join", Some(&c3)).await;
    media_join(&mut c, room, Some("no-such-connection")).await;

    // The joining connection itself.
    let (mut d, c4) = connect(&app, admin).await;
    call(&app, tid, room, admin, "join", Some(&c4)).await;
    media_join(&mut d, room, Some(&c4)).await;
    assert!(
        seated(&mut d, room).await,
        "a join ended its own connection"
    );

    // The caller's seat in another room.
    let (mut e, c5) = connect(&app, admin).await;
    call(&app, tid, elsewhere, admin, "join", Some(&c5)).await;
    media_join(&mut e, elsewhere, Some(&c1)).await;

    assert!(
        seated(&mut device, room).await,
        "the caller's first device lost its seat"
    );
    assert!(
        seated(&mut other, room).await,
        "another person lost their seat"
    );
    assert!(seated(&mut b, room).await);
    assert!(seated(&mut c, room).await);
    assert!(seated(&mut e, elsewhere).await);
}

// ── #5048: a call left in progress with nobody in it ────────────
//
// A start that finds the room's call in progress, held by nobody for a minute
// (`call::ORPHANED_AFTER`), ends it and begins a new one, so the room hears
// "a call started" once. A pod roll's rejoin must never be taken for that:
// its pages come back within seconds, and the guard is the three roll cases.

/// The conference module, as the pod serving the call holds it.
fn conference(app: &TestApp) -> &roomler_ai_mod_conference::ConferenceState {
    app.state
        .modules
        .conference
        .as_ref()
        .expect("the conference module is mounted in tests")
}

fn oid(hex: &str) -> ObjectId {
    ObjectId::parse_str(hex).expect("an object id")
}

/// `ms` milliseconds ago, as the store keeps a time.
fn ago(ms: i64) -> bson::DateTime {
    bson::DateTime::from_millis(bson::DateTime::now().timestamp_millis() - ms)
}

const AN_HOUR: i64 = 3_600_000;

/// The person joins the room, so its call's notices are theirs.
async fn room_join(app: &TestApp, tenant_id: &str, room_id: &str, token: &str) {
    let resp = app
        .auth_post(
            &format!("/api/tenant/{tenant_id}/room/{room_id}/join"),
            token,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "room join");
}

async fn room_doc(app: &TestApp, room_id: &str) -> Document {
    app.state
        .db
        .collection::<Document>("rooms")
        .find_one(doc! { "_id": oid(room_id) })
        .await
        .unwrap()
        .expect("the room")
}

async fn call_record(app: &TestApp, call_id: ObjectId) -> Document {
    app.state
        .db
        .collection::<Document>("call_sessions")
        .find_one(doc! { "_id": call_id })
        .await
        .unwrap()
        .expect("the call's stats record")
}

/// The room's call began an hour ago.
async fn began_an_hour_ago(app: &TestApp, room_id: &str) {
    app.state
        .db
        .collection::<Document>("rooms")
        .update_one(
            doc! { "_id": oid(room_id) },
            doc! { "$set": { "actual_start_time": ago(AN_HOUR) } },
        )
        .await
        .unwrap();
}

/// How many `room:call_started` this socket hears up to its `updates`-th
/// `room:call_updated`. A join's count update marks the end: what a start
/// before it sent, the socket has by then (one socket delivers in order).
async fn starts_heard(ws: &mut WsStream, updates: usize) -> usize {
    let mut started = 0;
    for _ in 0..updates {
        started += frames_until(ws, "room:call_updated", 5)
            .await
            .iter()
            .filter(|f| f["type"] == "room:call_started")
            .count();
    }
    started
}

/// AC1 — a start whose join never came leaves the call in progress with
/// nobody in it. An hour later, the next start ends that call and begins a
/// new one: the room hears "a call started" once, and every member but the
/// one starting gets one bell. Before #5048 the start found the call in
/// progress and began it again in silence (#5047 tells the room only on the
/// transition). The orphan's records close: its stats record as `orphaned`,
/// and the room holds the new call.
#[tokio::test]
async fn a_start_ends_a_call_nobody_joined_and_tells_the_room_once() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("orphan1").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&app, tid, rid, member).await;
    let (mut page, _) = connect(&app, admin).await;

    // The admin starts a call, and their join never comes.
    call(&app, tid, rid, admin, "start", None).await;
    next_of(&mut page, "room:call_started", 5).await;
    let orphan = room_doc(&app, rid)
        .await
        .get_object_id("current_call_id")
        .expect("the call's id");
    began_an_hour_ago(&app, rid).await;

    // An hour later the member joins: a start, then the join. The admin
    // follows, starting the call again first as every Join does.
    call(&app, tid, rid, member, "start", None).await;
    call(&app, tid, rid, member, "join", None).await;
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", None).await;

    assert_eq!(
        starts_heard(&mut page, 2).await,
        1,
        "the room heard the call that replaced the orphan start once"
    );
    assert_eq!(call_bells(&app, admin).await, 1, "the admin's call bells");
    assert_eq!(call_bells(&app, member).await, 1, "the member's call bells");

    let room = room_doc(&app, rid).await;
    assert_eq!(room.get_str("conference_status").unwrap(), "in_progress");
    let current = room.get_object_id("current_call_id").expect("a call");
    assert_ne!(current, orphan, "the new call kept the orphan's id");
    let ended = call_record(&app, orphan).await;
    assert_eq!(ended.get_str("end_reason").unwrap(), "orphaned", "{ended}");
    assert!(ended.get_datetime("ended_at").is_ok(), "{ended}");
    let live = call_record(&app, current).await;
    assert_eq!(live.get("ended_at"), Some(&bson::Bson::Null), "{live}");
}

/// AC1 — the same for a call whose last person left an hour ago while the
/// server could not end it: the leave closed their session and the count
/// (`RoomDao::leave_participant`), and the end after it never ran (the pod
/// went between the two). The next start ends it and tells the room once.
#[tokio::test]
async fn a_start_ends_a_call_its_last_person_left_long_ago_and_tells_the_room_once() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("orphan2").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&app, tid, rid, member).await;
    let (mut page, _) = connect(&app, member).await;

    call(&app, tid, rid, admin, "start", None).await;
    next_of(&mut page, "room:call_started", 5).await;
    call(&app, tid, rid, admin, "join", None).await;
    next_of(&mut page, "room:call_updated", 5).await;
    // The leave runs, the end does not.
    let left = conference(&app)
        .rooms
        .leave_participant(oid(rid), oid(&tenant.admin.id), None)
        .await
        .unwrap();
    assert!(left.was_last_session);
    // All of it an hour ago: the start, and the session's close.
    began_an_hour_ago(&app, rid).await;
    app.state
        .db
        .collection::<Document>("room_members")
        .update_many(
            doc! { "room_id": oid(rid), "sessions.0": { "$exists": true } },
            doc! { "$set": {
                "sessions.$[].joined_at": ago(2 * AN_HOUR),
                "sessions.$[].left_at": ago(AN_HOUR),
            } },
        )
        .await
        .unwrap();
    let room = room_doc(&app, rid).await;
    assert_eq!(room.get_str("conference_status").unwrap(), "in_progress");

    call(&app, tid, rid, member, "start", None).await;
    call(&app, tid, rid, member, "join", None).await;

    assert_eq!(
        starts_heard(&mut page, 1).await,
        1,
        "the room heard it once"
    );
    assert_eq!(call_bells(&app, admin).await, 1, "the admin's call bells");
    assert_eq!(call_bells(&app, member).await, 1, "the member's call bells");
}

/// A call in progress that began an hour ago, with the admin and the member
/// in it, each on a page whose socket is open: the sockets, and their
/// connection ids.
async fn an_hour_long_call(
    app: &TestApp,
    tid: &str,
    rid: &str,
    admin: &str,
    member: &str,
) -> ((WsStream, String), (WsStream, String)) {
    room_join(app, tid, rid, member).await;
    let (a, ca) = connect(app, admin).await;
    let (mut m, cm) = connect(app, member).await;
    call(app, tid, rid, admin, "start", None).await;
    next_of(&mut m, "room:call_started", 5).await;
    call(app, tid, rid, admin, "join", Some(&ca)).await;
    call(app, tid, rid, member, "join", Some(&cm)).await;
    began_an_hour_ago(app, rid).await;
    ((a, ca), (m, cm))
}

/// Both pages come back on new sockets and join again, at once: each page's
/// `call/start` goes out before either page's `call/join`
/// (`ui/src/stores/conference.ts` `rejoinOnce`). Answers how many
/// `room:call_started` each new socket heard.
async fn both_pages_rejoin(
    app: &TestApp,
    tid: &str,
    rid: &str,
    admin: &str,
    member: &str,
) -> (usize, usize) {
    let (mut a, ca) = connect(app, admin).await;
    let (mut m, cm) = connect(app, member).await;
    call(app, tid, rid, admin, "start", None).await;
    call(app, tid, rid, member, "start", None).await;
    call(app, tid, rid, admin, "join", Some(&ca)).await;
    call(app, tid, rid, member, "join", Some(&cm)).await;
    (starts_heard(&mut a, 2).await, starts_heard(&mut m, 2).await)
}

/// AC2 — a pod roll as the dying pod leaves it. It exits without ending its
/// user sockets (`crates/api/src/main.rs`, the graceful shutdown), so the
/// server never runs their close: every session stays open, the count stays
/// up and the call in progress. Both pages come back and join again: no one
/// hears a call start, and no one gets a bell.
#[tokio::test]
async fn a_roll_that_left_the_sessions_open_tells_no_one() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("orphan3").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    // The old sockets stay open here: the server never saw them close.
    let (old_a, old_m) = an_hour_long_call(&app, tid, rid, admin, member).await;

    let heard = both_pages_rejoin(&app, tid, rid, admin, member).await;
    assert_eq!(
        heard,
        (0, 0),
        "a roll's rejoin told the room a call started"
    );
    assert_eq!(call_bells(&app, member).await, 1, "the member's call bells");
    assert_eq!(call_bells(&app, admin).await, 0, "the admin's call bells");
    drop((old_a, old_m));
}

/// AC2 — a pod roll once a new pod has booted. Its start leaves a call whose
/// people are on a living pod (#5328; it used to end every call in progress).
/// Both pages come back and join again: no one hears a call start.
#[tokio::test]
async fn a_roll_after_a_pods_start_tells_no_one() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("orphan4").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    let (old_a, old_m) = an_hour_long_call(&app, tid, rid, admin, member).await;
    roomler_ai_mod_conference::maintenance::stale_call_reset(conference(&app))
        .await
        .unwrap();

    let heard = both_pages_rejoin(&app, tid, rid, admin, member).await;
    assert_eq!(
        heard,
        (0, 0),
        "a roll's rejoin told the room a call started"
    );
    assert_eq!(call_bells(&app, member).await, 1, "the member's call bells");
    assert_eq!(call_bells(&app, admin).await, 0, "the admin's call bells");
    drop((old_a, old_m));
}

/// AC2 — the call ended while its pages were away: every pod was gone for
/// over a minute, and the sweep ended it. The first page back starts the call
/// again and tells the room, as since #5047. The second page's start finds
/// that call just begun, nobody joined yet: no orphan, so it tells no one. A
/// window of 0 would end the call there and tell the room twice.
#[tokio::test]
async fn a_rejoin_of_a_call_that_ended_meanwhile_tells_the_room_once() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("orphan4b").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    let ((old_a, ca), (old_m, cm)) = an_hour_long_call(&app, tid, rid, admin, member).await;
    let rooms = &conference(&app).rooms;
    for (person, connection) in [(&tenant.admin.id, &ca), (&tenant.member.id, &cm)] {
        rooms
            .leave_participant(oid(rid), oid(person), Some(connection))
            .await
            .unwrap();
    }
    rooms.end_call(oid(rid)).await.unwrap();

    let heard = both_pages_rejoin(&app, tid, rid, admin, member).await;
    assert_eq!(heard, (1, 1), "the room was told other than once");
    assert_eq!(call_bells(&app, member).await, 2, "the member's call bells");
    assert_eq!(call_bells(&app, admin).await, 0, "the admin's call bells");
    drop((old_a, old_m));
}

/// AC2 — a roll whose sessions closed while the call stayed in progress: the
/// leaves ran and the end did not (a pod gone between
/// `RoomDao::leave_participant` and `settle_call_after_departure`). The call
/// began an hour ago, but the room went empty only now. The pages come back
/// within the window: no one hears a call start. A window measured from the
/// call's start would end it here, and ring the whole room on a roll.
#[tokio::test]
async fn a_rejoin_within_the_window_of_the_last_leave_tells_no_one() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("orphan5").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    let ((old_a, ca), (old_m, cm)) = an_hour_long_call(&app, tid, rid, admin, member).await;
    let rooms = &conference(&app).rooms;
    rooms
        .leave_participant(oid(rid), oid(&tenant.admin.id), Some(&ca))
        .await
        .unwrap();
    rooms
        .leave_participant(oid(rid), oid(&tenant.member.id), Some(&cm))
        .await
        .unwrap();
    let room = room_doc(&app, rid).await;
    assert_eq!(room.get_str("conference_status").unwrap(), "in_progress");
    // An `$inc` may have widened the count to Int64: compare the number.
    let count = match room.get("participant_count") {
        Some(bson::Bson::Int32(n)) => i64::from(*n),
        Some(bson::Bson::Int64(n)) => *n,
        other => panic!("participant_count: {other:?}"),
    };
    assert_eq!(count, 0, "the leaves left someone counted");

    let heard = both_pages_rejoin(&app, tid, rid, admin, member).await;
    assert_eq!(
        heard,
        (0, 0),
        "a roll's rejoin told the room a call started"
    );
    assert_eq!(call_bells(&app, member).await, 1, "the member's call bells");
    assert_eq!(call_bells(&app, admin).await, 0, "the admin's call bells");
    drop((old_a, old_m));
}

/// #5056 item 2 — a call in progress whose count reads 0 while a session in
/// it is open is no orphan: a join opens its session before it raises the
/// count (`RoomDao::join_participant`), and a start that races the boot
/// reset's two writes leaves the same state. A start between the two must not
/// end the call the person is entering. Without the orphan filter's
/// open-session branch the start ends it and rings the room.
#[tokio::test]
async fn a_start_while_a_session_is_open_and_not_counted_yet_leaves_the_call() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("orphan6").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&app, tid, rid, member).await;
    call(&app, tid, rid, admin, "start", None).await;
    let (_page, id) = connect(&app, member).await;
    call(&app, tid, rid, member, "join", Some(&id)).await;
    began_an_hour_ago(&app, rid).await;
    // The join's session is written, its count is not.
    app.state
        .db
        .collection::<Document>("rooms")
        .update_one(
            doc! { "_id": oid(rid) },
            doc! { "$set": { "participant_count": 0 } },
        )
        .await
        .unwrap();
    let entered = room_doc(&app, rid)
        .await
        .get_object_id("current_call_id")
        .expect("the call's id");

    call(&app, tid, rid, admin, "start", None).await;

    let room = room_doc(&app, rid).await;
    assert_eq!(room.get_str("conference_status").unwrap(), "in_progress");
    assert_eq!(
        room.get_object_id("current_call_id"),
        Ok(entered),
        "the start ended a call with a session open in it"
    );
    assert_eq!(call_bells(&app, member).await, 1, "the member's call bells");
}

/// #5056 item 3 — three pages start the same orphaned call at once. One of
/// them ends it and one begins the next: the room hears "a call started"
/// once, everyone but the caller gets one bell, and of the call records one
/// more reads `orphaned` and exactly one is open. Three rounds, each on the
/// orphan the round before it left.
#[tokio::test]
async fn three_starts_at_once_of_an_orphan_begin_one_call() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("orphan7").await;
    let tid = &tenant.tenant_id;
    let rid = &tenant.rooms[0].id;
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&app, tid, rid, member).await;
    let (mut page, id) = connect(&app, member).await;
    call(&app, tid, rid, admin, "start", None).await;
    next_of(&mut page, "room:call_started", 5).await;
    let records = app.state.db.collection::<Document>("call_sessions");

    for round in 1..=3 {
        began_an_hour_ago(&app, rid).await;
        tokio::join!(
            call(&app, tid, rid, admin, "start", None),
            call(&app, tid, rid, admin, "start", None),
            call(&app, tid, rid, admin, "start", None),
        );
        // A join and its leave: the join's count update marks the end of what
        // the starts sent, and the leave ends nothing, as a call its last
        // person leaves would (the session is closed in the store alone).
        call(&app, tid, rid, member, "join", Some(&id)).await;
        assert_eq!(
            starts_heard(&mut page, 1).await,
            1,
            "round {round}: the room heard other than one start"
        );
        conference(&app)
            .rooms
            .leave_participant(oid(rid), oid(&tenant.member.id), Some(&id))
            .await
            .unwrap();
        app.state
            .db
            .collection::<Document>("room_members")
            .update_many(
                doc! { "room_id": oid(rid), "sessions.0": { "$exists": true } },
                doc! { "$set": {
                    "sessions.$[].joined_at": ago(2 * AN_HOUR),
                    "sessions.$[].left_at": ago(AN_HOUR),
                } },
            )
            .await
            .unwrap();
        assert_eq!(
            call_bells(&app, member).await,
            1 + round,
            "round {round}: the member's call bells"
        );
        let orphaned = records
            .count_documents(doc! { "end_reason": "orphaned" })
            .await
            .unwrap();
        assert_eq!(orphaned, round as u64, "round {round}: orphaned records");
        let open = records
            .count_documents(doc! { "ended_at": bson::Bson::Null })
            .await
            .unwrap();
        assert_eq!(open, 1, "round {round}: open records");
    }
    assert_eq!(call_bells(&app, admin).await, 0, "the caller's call bells");
}
