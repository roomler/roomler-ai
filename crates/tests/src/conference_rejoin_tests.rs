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
