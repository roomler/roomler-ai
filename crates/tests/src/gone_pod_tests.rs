// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5056, #5059 — what a pod that is gone leaves behind: the analytics rows
//! of its sockets, and the call sessions of the people on them. A pod's exit
//! closes neither. Another pod ends them, at its own boot and each minute,
//! once the pod's process is known to be gone (`roomler_core::cluster::
//! process`): it stopped, or neither the database nor Redis has heard it.
//!
//! The boot is run the way a second pod of a roll runs it: without the
//! startup lease, which the first one took (`run_startup_jobs(false)`). The
//! last part (#5328) runs it with the lease, as a pod does that starts alone.

use bson::{Bson, DateTime, Document, doc, oid::ObjectId};
use futures::StreamExt;
use roomler_ai_mod_conference::maintenance;
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

use crate::cluster_tests::{conf, next_media_msg, send_media};
use crate::fixtures::redis_blackout::RedisBlackout;
use crate::fixtures::test_app::TestApp;

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;

/// The processes these cells stand in for: an epoch is 8 hex digits, and a
/// connection id begins with its process's.
const GONE: &str = "dead0001";
const SLOW: &str = "510e0002";

fn oid(hex: &str) -> ObjectId {
    ObjectId::parse_str(hex).expect("an object id")
}

/// `ms` milliseconds ago, as the store keeps a time.
fn ago(ms: i64) -> DateTime {
    DateTime::from_millis(DateTime::now().timestamp_millis() - ms)
}

/// A connection id of the process `epoch`, `n` apart from its others.
fn connection_of(epoch: &str, n: u32) -> String {
    format!("{epoch}-4c1e-4f7a-9f00-{n:012x}")
}

/// The record a process of `pod` keeps of itself, as it was `last_seen`. One
/// silent for over a minute was found so by a pod that asked it a minute ago,
/// and has not answered.
async fn process(app: &TestApp, pod: &str, epoch: &str, began: DateTime, last_seen: DateTime) {
    let mut record = doc! {
        "_id": epoch,
        "pod": pod,
        "started_at": began,
        "seen_at": last_seen,
    };
    if last_seen < ago(MINUTE) {
        record.insert("asked_at", ago(MINUTE));
    }
    app.db
        .collection::<Document>("pod_processes")
        .insert_one(record)
        .await
        .unwrap();
}

/// An analytics row of a socket on `pod`, open. `epoch` is `None` for one a
/// server from before #5059 wrote.
async fn open_row(app: &TestApp, pod: &str, epoch: Option<&str>, began: DateTime) -> ObjectId {
    let id = ObjectId::new();
    let mut row = doc! {
        "_id": id,
        "user_id": ObjectId::new(),
        "tenant_id": Bson::Null,
        "started_at": began,
        "ended_at": Bson::Null,
        "browser": "Chrome",
        "platform": "Linux",
        "country": "unknown",
        "pod": pod,
    };
    if let Some(epoch) = epoch {
        row.insert("epoch", epoch);
    }
    app.db
        .collection::<Document>("ws_sessions")
        .insert_one(row)
        .await
        .unwrap();
    id
}

async fn row(app: &TestApp, id: ObjectId) -> Document {
    app.db
        .collection::<Document>("ws_sessions")
        .find_one(doc! { "_id": id })
        .await
        .unwrap()
        .expect("the row")
}

fn ended_at(row: &Document) -> Option<i64> {
    row.get_datetime("ended_at")
        .ok()
        .map(|d| d.timestamp_millis())
}

async fn connect(app: &TestApp, token: &str) -> (WsStream, String) {
    let url = format!("ws://{}/ws?token={}", app.addr, token);
    let (mut ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("WS connect failed");
    let first = ws.next().await.expect("no frame").expect("ws error");
    let parsed: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
    assert_eq!(parsed["type"], "connected");
    let id = parsed["connection_id"].as_str().unwrap().to_string();
    (ws, id)
}

/// The types of the `room:*` frames this socket is sent within `ms`.
async fn room_frames(ws: &mut WsStream, ms: u64) -> Vec<String> {
    let until = tokio::time::Instant::now() + std::time::Duration::from_millis(ms);
    let mut seen = Vec::new();
    while let Ok(Some(Ok(msg))) = tokio::time::timeout_at(until, ws.next()).await {
        let Message::Text(text) = msg else { continue };
        let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
            continue;
        };
        if let Some(ty) = v["type"].as_str().filter(|t| t.starts_with("room:")) {
            seen.push(ty.to_string());
        }
    }
    seen
}

async fn call(
    app: &TestApp,
    tid: &str,
    rid: &str,
    token: &str,
    action: &str,
    connection_id: Option<&str>,
) {
    let req = app.auth_post(
        &format!("/api/tenant/{tid}/room/{rid}/call/{action}"),
        token,
    );
    let req = match connection_id {
        Some(cid) => req.json(&serde_json::json!({ "connection_id": cid })),
        None => req,
    };
    let resp = req.send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "call/{action}");
}

async fn room_join(app: &TestApp, tid: &str, rid: &str, token: &str) {
    let resp = app
        .auth_post(&format!("/api/tenant/{tid}/room/{rid}/join"), token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "room join");
}

/// The room's call: its status, and how many people it counts.
async fn room_call(app: &TestApp, rid: &str) -> (String, i64) {
    let room = app
        .db
        .collection::<Document>("rooms")
        .find_one(doc! { "_id": oid(rid) })
        .await
        .unwrap()
        .expect("the room");
    let count = match room.get("participant_count") {
        Some(Bson::Int32(n)) => i64::from(*n),
        Some(Bson::Int64(n)) => *n,
        other => panic!("participant_count: {other:?}"),
    };
    (
        room.get_str("conference_status").unwrap_or("").to_string(),
        count,
    )
}

/// The call session `connection_id` opened in the room.
async fn session(app: &TestApp, rid: &str, connection_id: &str) -> Document {
    let member = app
        .db
        .collection::<Document>("room_members")
        .find_one(doc! { "room_id": oid(rid), "sessions.connection_id": connection_id })
        .await
        .unwrap()
        .expect("the member");
    member
        .get_array("sessions")
        .unwrap()
        .iter()
        .filter_map(Bson::as_document)
        .find(|s| s.get_str("connection_id") == Ok(connection_id))
        .expect("the session")
        .clone()
}

/// The call began, and every session in it was opened, `ms` ago.
async fn call_began(app: &TestApp, rid: &str, ms: i64) {
    app.db
        .collection::<Document>("rooms")
        .update_one(
            doc! { "_id": oid(rid) },
            doc! { "$set": { "actual_start_time": ago(ms) } },
        )
        .await
        .unwrap();
    app.db
        .collection::<Document>("room_members")
        .update_many(
            doc! { "room_id": oid(rid), "sessions.0": { "$exists": true } },
            doc! { "$set": { "sessions.$[].joined_at": ago(ms) } },
        )
        .await
        .unwrap();
}

// ── #5059: the analytics rows ───────────────────────────────────

/// A pod died with sockets open. The next boot ends their rows, each once,
/// with the pod's last sign of life for an end and never the sweep's clock,
/// and says who ended them. A second run finds nothing left to do.
#[tokio::test]
async fn a_boot_ends_the_rows_of_a_pod_that_is_gone_at_its_last_sign_of_life() {
    let app = TestApp::spawn().await;
    let last_seen = ago(HOUR);
    process(&app, "pod-gone", GONE, ago(5 * HOUR), last_seen).await;
    let early = open_row(&app, "pod-gone", Some(GONE), ago(3 * HOUR)).await;
    let late = open_row(&app, "pod-gone", Some(GONE), ago(HOUR + MINUTE)).await;
    // Written by a task that outlived the last beat: a row never ends before
    // it began.
    let after = open_row(&app, "pod-gone", Some(GONE), ago(HOUR - 5_000)).await;

    app.state.modules.run_startup_jobs(false).await;

    for id in [early, late] {
        let row = row(&app, id).await;
        assert_eq!(
            ended_at(&row),
            Some(last_seen.timestamp_millis()),
            "the row's end is not the pod's last sign of life: {row}"
        );
        assert_eq!(row.get_str("end_source"), Ok("pod_gone"), "{row}");
        let began = row.get_datetime("started_at").unwrap().timestamp_millis();
        let seconds = (last_seen.timestamp_millis() - began) as f64 / 1000.0;
        assert_eq!(row.get_f64("duration_s"), Ok(seconds), "{row}");
    }
    let row_after = row(&app, after).await;
    assert_eq!(
        ended_at(&row_after),
        Some(
            row_after
                .get_datetime("started_at")
                .unwrap()
                .timestamp_millis()
        ),
        "{row_after}"
    );

    let before = row(&app, early).await;
    app.state.modules.run_startup_jobs(false).await;
    assert_eq!(row(&app, early).await, before, "a second run wrote again");
}

/// The pod-alive record of `pod`, as its process `epoch` keeps it.
async fn heard_by_redis(app: &TestApp, pod: &str, epoch: &str) {
    let directory = app
        .state
        .cluster_directory
        .as_ref()
        .expect("these cells need Redis");
    directory
        .claim_lww(
            &roomler_ai_api::cluster::directory::pod_alive_key(pod),
            &format!("{pod}/{epoch}"),
        )
        .await
        .unwrap();
}

async fn not_heard_by_redis(app: &TestApp, pod: &str, epoch: &str) {
    let directory = app.state.cluster_directory.as_ref().unwrap();
    directory
        .release(
            &roomler_ai_api::cluster::directory::pod_alive_key(pod),
            &format!("{pod}/{epoch}"),
        )
        .await
        .unwrap();
}

/// A name no other test's Redis record has.
fn a_pod(name: &str) -> String {
    format!("{name}-{}", uuid::Uuid::new_v4().simple())
}

/// A pod that is alive keeps its rows, whichever of its two signs of life
/// comes: a beat in the database, or, for a pod whose writes to it wait, the
/// record Redis holds. Once neither does, its rows end.
#[tokio::test]
async fn a_pod_that_either_store_hears_keeps_its_rows() {
    let app = TestApp::spawn().await;
    let (fresh, slow) = (a_pod("pod-fresh"), a_pod("pod-slow"));
    process(&app, &fresh, GONE, ago(5 * HOUR), ago(MINUTE)).await;
    let beating = open_row(&app, &fresh, Some(GONE), ago(3 * HOUR)).await;
    process(&app, &slow, SLOW, ago(5 * HOUR), ago(HOUR)).await;
    heard_by_redis(&app, &slow, SLOW).await;
    let waiting = open_row(&app, &slow, Some(SLOW), ago(3 * HOUR)).await;

    app.state.modules.run_startup_jobs(false).await;
    assert_eq!(ended_at(&row(&app, beating).await), None, "a beat's pod");
    assert_eq!(ended_at(&row(&app, waiting).await), None, "a slow pod");

    // Redis lost it too.
    not_heard_by_redis(&app, &slow, SLOW).await;
    app.state.modules.run_startup_jobs(false).await;
    assert!(
        ended_at(&row(&app, waiting).await).is_some(),
        "a pod neither store hears kept its row"
    );
}

/// A pod id is a node's address, so a pod that restarts takes it over. The
/// process before it is gone, though Redis hears the pod: its record names
/// the new process.
#[tokio::test]
async fn a_restarted_pod_does_not_keep_the_rows_of_the_process_before_it() {
    let app = TestApp::spawn().await;
    let pod = a_pod("pod-again");
    process(&app, &pod, GONE, ago(5 * HOUR), ago(10 * MINUTE)).await;
    process(&app, &pod, SLOW, ago(9 * MINUTE), ago(0)).await;
    heard_by_redis(&app, &pod, SLOW).await;
    let before = open_row(&app, &pod, Some(GONE), ago(3 * HOUR)).await;
    let now = open_row(&app, &pod, Some(SLOW), ago(5 * MINUTE)).await;

    app.state.modules.run_startup_jobs(false).await;

    assert!(ended_at(&row(&app, before).await).is_some());
    assert_eq!(ended_at(&row(&app, now).await), None);
}

/// A Redis that does not answer says nothing about a pod: while it is silent
/// no row ends, however old the pod's last beat. It answers again, and a pod
/// it does not know is gone.
#[tokio::test]
async fn a_redis_that_does_not_answer_ends_no_row() {
    let fwd = RedisBlackout::start(
        &std::env::var("ROOMLER__REDIS__URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string()),
    )
    .await;
    let app = TestApp::spawn_with_settings(|s| s.redis.url = fwd.url_for(&s.redis.url)).await;
    let pod = a_pod("pod-unheard");
    process(&app, &pod, GONE, ago(5 * HOUR), ago(HOUR)).await;
    let id = open_row(&app, &pod, Some(GONE), ago(3 * HOUR)).await;

    fwd.swallow();
    app.state.modules.run_startup_jobs(false).await;
    assert_eq!(
        ended_at(&row(&app, id).await),
        None,
        "a Redis with no answer was taken for a pod that is gone"
    );

    fwd.pass();
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while ended_at(&row(&app, id).await).is_none() {
        assert!(tokio::time::Instant::now() < until, "the row never ended");
        app.state.modules.run_startup_jobs(false).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

/// Rows a server from before #5059 wrote name their pod and no process. One
/// that began before the process now on its pod did, or whose pod nobody
/// hears, has nobody left to end it. Nothing on record says when its socket
/// ended, so it ends where it began and adds no hours. A pod that only Redis
/// hears still runs the old server, mid-roll: its rows are live.
#[tokio::test]
async fn rows_from_before_the_process_was_on_record_end_where_they_began() {
    let app = TestApp::spawn().await;
    let (rolled, old) = (a_pod("pod-rolled"), a_pod("pod-old"));
    process(&app, &rolled, SLOW, ago(HOUR), ago(0)).await;
    let before = open_row(&app, &rolled, None, ago(3 * HOUR)).await;
    let since = open_row(&app, &rolled, None, ago(10 * MINUTE)).await;
    let nobodys = open_row(&app, &a_pod("pod-removed"), None, ago(50 * HOUR)).await;
    heard_by_redis(&app, &old, GONE).await;
    let live = open_row(&app, &old, None, ago(3 * HOUR)).await;

    app.state.modules.run_startup_jobs(false).await;

    for id in [before, nobodys] {
        let row = row(&app, id).await;
        let began = row.get_datetime("started_at").unwrap().timestamp_millis();
        assert_eq!(ended_at(&row), Some(began), "{row}");
        assert_eq!(row.get_str("end_source"), Ok("pod_gone"), "{row}");
    }
    assert_eq!(ended_at(&row(&app, live).await), None);
    assert_eq!(
        ended_at(&row(&app, since).await),
        None,
        "a row that began under the process now on its pod"
    );
}

/// A pod whose row another ended was alive after all. When its socket closes,
/// the row takes that end and nobody's word stands beside it.
#[tokio::test]
async fn a_live_pods_own_close_has_the_last_word() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("goneheal").await;
    let (page, _) = connect(&app, &tenant.admin.access_token).await;
    let rows = app.db.collection::<Document>("ws_sessions");
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while rows.count_documents(doc! {}).await.unwrap() == 0 {
        assert!(tokio::time::Instant::now() < until, "no analytics row");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    rows.update_many(
        doc! {},
        vec![doc! { "$set": {
            "ended_at": "$started_at",
            "duration_s": 0.0,
            "end_source": "pod_gone",
        } }],
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1_200)).await;

    drop(page);

    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let row = rows.find_one(doc! {}).await.unwrap().unwrap();
        if row.get("end_source").is_none() {
            assert!(row.get_f64("duration_s").unwrap() > 1.0, "{row}");
            break;
        }
        assert!(tokio::time::Instant::now() < until, "not corrected: {row}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

// ── #5056: the call sessions ────────────────────────────────────

/// Two people were in a call on a pod that died, and the pod that boots after
/// it holds no startup lease, so nothing resets the call. Their sessions end
/// with the pod's last sign of life, the call with them, and the next start
/// tells the room. Until #5056 the count stayed up for ever and every later
/// start of the call was silent.
#[tokio::test]
async fn a_boot_without_the_lease_ends_a_call_only_a_gone_pod_held() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("gonecall1").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&app, tid, rid, member).await;
    let last_seen = ago(10 * MINUTE);
    process(&app, "pod-gone", GONE, ago(5 * HOUR), last_seen).await;
    let (a, m) = (connection_of(GONE, 1), connection_of(GONE, 2));
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&a)).await;
    call(&app, tid, rid, member, "join", Some(&m)).await;
    call_began(&app, rid, HOUR).await;
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 2));

    app.state.modules.run_startup_jobs(false).await;

    let (mut page, _) = connect(&app, member).await;
    call(&app, tid, rid, admin, "start", None).await;
    assert_eq!(
        room_frames(&mut page, 1_500).await,
        ["room:call_started"],
        "the next call's start did not tell the room"
    );
    for id in [&a, &m] {
        let s = session(&app, rid, id).await;
        assert_eq!(
            s.get_datetime("left_at").ok().map(|d| d.timestamp_millis()),
            Some(last_seen.timestamp_millis()),
            "{s}"
        );
        let seconds = match s.get("duration") {
            Some(Bson::Int64(n)) => *n,
            Some(Bson::Int32(n)) => i64::from(*n),
            other => panic!("duration: {other:?}"),
        };
        assert!((2_990..=3_000).contains(&seconds), "50 minutes: {seconds}");
    }
}

/// One person's page was on a pod that died, and the other's is on a live
/// one. Both live pods sweep at once. The first person leaves the call once,
/// and the call goes on with the other.
#[tokio::test]
async fn two_pods_at_once_end_a_gone_pods_session_once_and_leave_the_call() {
    let (app, other) = TestApp::spawn_pair(|_| {}).await;
    let tenant = app.seed_tenant("gonecall2").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&app, tid, rid, member).await;
    process(&app, "pod-gone", GONE, ago(5 * HOUR), ago(10 * MINUTE)).await;
    let gone = connection_of(GONE, 1);
    let (mut page, live) = connect(&app, member).await;
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&gone)).await;
    call(&app, tid, rid, member, "join", Some(&live)).await;
    call_began(&app, rid, HOUR).await;
    room_frames(&mut page, 500).await;

    tokio::join!(
        app.state.modules.run_startup_jobs(false),
        other.state.modules.run_startup_jobs(false),
    );

    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 1));
    assert!(
        session(&app, rid, &gone)
            .await
            .get_datetime("left_at")
            .is_ok()
    );
    let kept = session(&app, rid, &live).await;
    assert_eq!(kept.get("left_at").unwrap_or(&Bson::Null), &Bson::Null);
    assert_eq!(room_frames(&mut page, 1_000).await, ["room:call_updated"]);
}

/// The person came back on a live pod before the sweep: their old session
/// ends, they stay in the call, and nobody hears of it.
#[tokio::test]
async fn a_person_who_came_back_stays_in_the_call() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("gonecall3").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    process(&app, "pod-gone", GONE, ago(5 * HOUR), ago(10 * MINUTE)).await;
    let gone = connection_of(GONE, 1);
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&gone)).await;
    call_began(&app, rid, HOUR).await;
    let (mut page, live) = connect(&app, admin).await;
    call(&app, tid, rid, admin, "join", Some(&live)).await;
    room_frames(&mut page, 500).await;

    app.state.modules.run_startup_jobs(false).await;

    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 1));
    assert!(
        session(&app, rid, &gone)
            .await
            .get_datetime("left_at")
            .is_ok()
    );
    assert_eq!(room_frames(&mut page, 1_000).await, Vec::<String>::new());
}

/// A pod that stopped in order, as a roll stops it, says so, and its rows end
/// at once. Its call sessions wait a minute: the pages of a roll take seconds
/// to come back and join again, and a call ended under them would put them
/// out of it.
///
/// The socket, its row and its connection id here are the pod's own.
#[tokio::test]
async fn a_pod_that_stopped_ends_its_rows_at_once_and_its_call_after_a_minute() {
    let (app, stopping) = TestApp::spawn_pair(|_| {}).await;
    let tenant = app.seed_tenant("gonecall4").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    // Open for the whole cell: a pod that exits runs no socket's close.
    let (_page, id) = connect(&stopping, admin).await;
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&id)).await;
    let rows = app.db.collection::<Document>("ws_sessions");
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while rows.count_documents(doc! {}).await.unwrap() == 0 {
        assert!(tokio::time::Instant::now() < until, "no analytics row");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    app.state.modules.run_startup_jobs(false).await;
    assert_eq!(
        rows.count_documents(doc! { "ended_at": Bson::Null })
            .await
            .unwrap(),
        1,
        "a running pod's row"
    );

    roomler_ai_api::state::shutdown_cleanup(&stopping.state).await;
    app.state.modules.run_startup_jobs(false).await;
    assert_eq!(
        rows.count_documents(doc! { "ended_at": Bson::Null })
            .await
            .unwrap(),
        0,
        "the stopped pod's row"
    );
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 1));

    // Two minutes on.
    app.db
        .collection::<Document>("pod_processes")
        .update_one(
            doc! { "_id": &stopping.state.pod.epoch },
            doc! { "$set": { "stopped_at": ago(2 * MINUTE) } },
        )
        .await
        .unwrap();
    app.state.modules.run_startup_jobs(false).await;
    assert_eq!(room_call(&app, rid).await, ("ended".to_string(), 0));
}

/// What a connection id says is what the sweep goes by: the process that
/// opened the socket, whichever pod the page's `call/join` reached.
#[tokio::test]
async fn a_sockets_connection_id_and_row_name_the_process_that_holds_it() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("gonecall5").await;
    let epoch = &app.state.pod.epoch;
    let (_page, id) = connect(&app, &tenant.admin.access_token).await;
    assert!(id.starts_with(&format!("{epoch}-")), "{id} of {epoch}");
    assert!(uuid::Uuid::parse_str(&id).is_ok(), "{id}");
    let rows = app.db.collection::<Document>("ws_sessions");
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(row) = rows.find_one(doc! {}).await.unwrap() {
            assert_eq!(row.get_str("epoch"), Ok(epoch.as_str()), "{row}");
            break;
        }
        assert!(tokio::time::Instant::now() < until, "no analytics row");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let record = app
        .db
        .collection::<Document>("pod_processes")
        .find_one(doc! { "_id": epoch })
        .await
        .unwrap()
        .expect("the process's own record");
    assert_eq!(record.get_str("pod"), Ok(app.state.pod.pod_id.as_str()));
}

/// The room's call as a sweep of a pod that stopped under it left it: the
/// session of `connection` is closed at the gone pod's last sign of life, and
/// none of the writes after that one came.
async fn cut_after_the_close(app: &TestApp, rid: &str, connection: &str) {
    let closed = app
        .db
        .collection::<Document>("room_members")
        .update_one(
            doc! { "room_id": oid(rid), "sessions.connection_id": connection },
            doc! { "$set": { "sessions.$.left_at": ago(10 * MINUTE) } },
        )
        .await
        .unwrap();
    assert_eq!(closed.modified_count, 1);
}

async fn count_is(app: &TestApp, rid: &str, count: i32) {
    app.db
        .collection::<Document>("rooms")
        .update_one(
            doc! { "_id": oid(rid) },
            doc! { "$set": { "participant_count": count } },
        )
        .await
        .unwrap();
}

/// A leave is several writes, and a run of the sweep can end between any two
/// of them: its pod stops, or the database refuses one. No session is open
/// then, so nobody is left to leave, and the call stood in progress for good,
/// its count up or down. The next run ends such a call, and tells the room.
#[tokio::test]
async fn a_run_cut_between_its_writes_is_finished_by_the_next() {
    let app = TestApp::spawn().await;
    for (name, count) in [("gonecut1", 1), ("gonecut0", 0)] {
        let tenant = app.seed_tenant(name).await;
        let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
        let admin = &tenant.admin.access_token;
        let gone = connection_of(GONE, 1);
        call(&app, tid, rid, admin, "start", None).await;
        call(&app, tid, rid, admin, "join", Some(&gone)).await;
        call_began(&app, rid, HOUR).await;
        cut_after_the_close(&app, rid, &gone).await;
        count_is(&app, rid, count).await;
        let (mut page, _) = connect(&app, admin).await;

        app.state.modules.run_startup_jobs(false).await;

        assert_eq!(
            room_call(&app, rid).await,
            ("ended".to_string(), 0),
            "a call cut with its count at {count}"
        );
        assert_eq!(room_frames(&mut page, 1_000).await, ["room:call_ended"]);
    }
}

/// What looks like such a call and is none. A leave of a second ago is on its
/// way: its own pod ends the call. And a call begun by a person whose page
/// still asks for the camera has held nobody yet: it goes on, and a count
/// left over from a call before it is put right.
#[tokio::test]
async fn a_leave_under_way_and_a_start_not_yet_joined_are_left_alone() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("gonecut2").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    let here = connection_of(SLOW, 1);
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&here)).await;
    call_began(&app, rid, HOUR).await;
    app.db
        .collection::<Document>("room_members")
        .update_one(
            doc! { "room_id": oid(rid), "sessions.connection_id": &here },
            doc! { "$set": { "sessions.$.left_at": ago(1_000) } },
        )
        .await
        .unwrap();
    app.state.modules.run_startup_jobs(false).await;
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 1));

    let tenant = app.seed_tenant("gonecut3").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    call(&app, tid, rid, admin, "start", None).await;
    call_began(&app, rid, 5 * MINUTE).await;
    count_is(&app, rid, 1).await;
    app.state.modules.run_startup_jobs(false).await;
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 0));
}

/// Two browsers of one person on one pod that is gone: each second of each is
/// booked once, though both sessions end at one time.
#[tokio::test]
async fn two_sessions_of_one_person_are_each_counted_once() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("gonetwice").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    process(&app, "pod-gone", GONE, ago(5 * HOUR), ago(10 * MINUTE)).await;
    call(&app, tid, rid, admin, "start", None).await;
    for n in 1..=2 {
        let id = connection_of(GONE, n);
        call(&app, tid, rid, admin, "join", Some(&id)).await;
    }
    call_began(&app, rid, HOUR).await;

    app.state.modules.run_startup_jobs(false).await;

    assert_eq!(room_call(&app, rid).await, ("ended".to_string(), 0));
    let member = app
        .db
        .collection::<Document>("room_members")
        .find_one(doc! { "room_id": oid(rid), "sessions.0": { "$exists": true } })
        .await
        .unwrap()
        .expect("the member");
    let total = match member.get("total_duration") {
        Some(Bson::Int64(n)) => *n,
        Some(Bson::Int32(n)) => i64::from(*n),
        other => panic!("total_duration: {other:?}"),
    };
    assert!(
        (5_980..=6_000).contains(&total),
        "twice 50 minutes: {total}"
    );
}

/// Both stores were away for longer than a silent pod is waited for, and the
/// pod that looks is the first to reach them again. The other one is alive,
/// its next beat is seconds away, and the person on it stays in their call. A
/// pod found silent is asked first, and its next beat is its answer.
#[tokio::test]
async fn a_live_pod_is_not_gone_right_after_both_stores_were_away() {
    let (app, live) = TestApp::spawn_pair(|_| {}).await;
    let tenant = app.seed_tenant("goneaway").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    let (_page, id) = connect(&live, admin).await;
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&id)).await;
    let epoch = &live.state.pod.epoch;
    let records = app.db.collection::<Document>("pod_processes");
    records
        .update_one(
            doc! { "_id": epoch },
            doc! { "$set": { "seen_at": ago(4 * MINUTE) } },
        )
        .await
        .unwrap();
    not_heard_by_redis(&app, &live.state.pod.pod_id, epoch).await;

    app.state.modules.run_startup_jobs(false).await;
    assert_eq!(
        room_call(&app, rid).await,
        ("in_progress".to_string(), 1),
        "a live person's call was ended"
    );

    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let record = records
            .find_one(doc! { "_id": epoch })
            .await
            .unwrap()
            .unwrap();
        if *record.get_datetime("seen_at").unwrap() > ago(MINUTE) {
            assert!(record.get("asked_at").is_none(), "not answered: {record}");
            break;
        }
        assert!(record.get("asked_at").is_some(), "never asked: {record}");
        assert!(tokio::time::Instant::now() < until, "no beat: {record}");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

// ── #5328: a pod that starts, and the calls that go on ──────────

async fn room(app: &TestApp, rid: &str) -> Document {
    app.db
        .collection::<Document>("rooms")
        .find_one(doc! { "_id": oid(rid) })
        .await
        .unwrap()
        .expect("the room")
}

/// The stats record of the room's only call.
async fn call_record(app: &TestApp, rid: &str) -> Document {
    app.db
        .collection::<Document>("call_sessions")
        .find_one(doc! { "room_id": oid(rid) })
        .await
        .unwrap()
        .expect("the call's record")
}

/// Every session of the room that is still open.
async fn open_sessions(app: &TestApp, rid: &str) -> u64 {
    app.db
        .collection::<Document>("room_members")
        .count_documents(doc! {
            "room_id": oid(rid),
            "sessions": { "$elemMatch": { "left_at": Bson::Null } },
        })
        .await
        .unwrap()
}

/// No pod serves the room's media, and its call goes on in the database.
async fn nobody_serves(app: &TestApp, rid: &str) {
    use roomler_ai_mod_conference::media_cluster::{CloseReason, close_room_everywhere};
    close_room_everywhere(conf(app), &oid(rid), CloseReason::Ended).await;
}

/// The process of `app` began `ms` ago.
async fn process_began(app: &TestApp, ms: i64) {
    app.db
        .collection::<Document>("pod_processes")
        .update_one(
            doc! { "_id": &app.state.pod.epoch },
            doc! { "$set": { "started_at": ago(ms) } },
        )
        .await
        .unwrap();
}

/// Two people are in a call on a pod that never went away, and another pod
/// starts and takes the startup lease. The call goes on: the same call, the
/// same people, nobody hears of it. The start used to end it under them.
#[tokio::test]
async fn a_pod_that_starts_leaves_the_call_of_a_living_pod_alone() {
    let (alive, starting) = TestApp::spawn_pair(|_| {}).await;
    let tenant = alive.seed_tenant("bootlive").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&alive, tid, rid, member).await;
    let (_a, ca) = connect(&alive, admin).await;
    let (mut m, cm) = connect(&alive, member).await;
    call(&alive, tid, rid, admin, "start", None).await;
    call(&alive, tid, rid, admin, "join", Some(&ca)).await;
    call(&alive, tid, rid, member, "join", Some(&cm)).await;
    call_began(&alive, rid, HOUR).await;
    room_frames(&mut m, 500).await;
    let before = room(&alive, rid).await;
    assert!(before.get_object_id("current_call_id").is_ok(), "{before}");

    starting.state.modules.run_startup_jobs(true).await;

    assert_eq!(room(&alive, rid).await, before, "the start wrote the room");
    assert_eq!(room_call(&alive, rid).await, ("in_progress".to_string(), 2));
    assert_eq!(open_sessions(&alive, rid).await, 2, "their call sessions");
    let record = call_record(&alive, rid).await;
    assert_eq!(record.get("ended_at"), Some(&Bson::Null), "{record}");
    let heard = room_frames(&mut m, 1_000).await;
    assert!(heard.is_empty(), "the room heard {heard:?}");
}

/// A pod died ten minutes ago with a call on it. The next start ends the
/// call, and the sessions end when the pod was last alive, not at the
/// start's clock.
#[tokio::test]
async fn a_start_ends_a_dead_pods_call_at_the_pods_last_sign_of_life() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("bootdead").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&app, tid, rid, member).await;
    let last_seen = ago(10 * MINUTE);
    process(&app, &a_pod("pod-dead"), GONE, ago(5 * HOUR), last_seen).await;
    let (a, m) = (connection_of(GONE, 1), connection_of(GONE, 2));
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&a)).await;
    call(&app, tid, rid, member, "join", Some(&m)).await;
    call_began(&app, rid, HOUR).await;

    app.state.modules.run_startup_jobs(true).await;

    assert_eq!(room_call(&app, rid).await, ("ended".to_string(), 0));
    for id in [&a, &m] {
        let s = session(&app, rid, id).await;
        assert_eq!(
            s.get_datetime("left_at").ok().map(|d| d.timestamp_millis()),
            Some(last_seen.timestamp_millis()),
            "{s}"
        );
    }
    let record = call_record(&app, rid).await;
    assert!(record.get_datetime("ended_at").is_ok(), "{record}");
}

/// A pod died seconds before the start: nothing says yet that it is gone, and
/// a call may not end on a guess. The sweep each pod runs every minute ends
/// it, once the pod's silence has lasted three minutes.
#[tokio::test]
async fn a_call_of_a_pod_that_died_seconds_ago_is_ended_by_a_later_sweep() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("bootcrash").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    process(&app, &a_pod("pod-dead"), GONE, ago(5 * HOUR), ago(20_000)).await;
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&connection_of(GONE, 1))).await;
    call_began(&app, rid, HOUR).await;
    nobody_serves(&app, rid).await;

    app.state.modules.run_startup_jobs(true).await;
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 1));

    app.db
        .collection::<Document>("pod_processes")
        .update_one(
            doc! { "_id": GONE },
            doc! { "$set": { "seen_at": ago(4 * MINUTE), "asked_at": ago(MINUTE) } },
        )
        .await
        .unwrap();
    maintenance::sweep_calls(conf(&app)).await.unwrap();
    assert_eq!(room_call(&app, rid).await, ("ended".to_string(), 0));
}

/// The only pod is replaced: it stopped in order, and the next one starts
/// while the pages dial again. They come back to the call they were in, and
/// nobody hears that a call started.
#[tokio::test]
async fn a_roll_of_the_pod_everybody_is_on_keeps_their_call() {
    let (app, stopping) = TestApp::spawn_pair(|_| {}).await;
    let tenant = app.seed_tenant("bootroll").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&app, tid, rid, member).await;
    let (_page, old) = connect(&stopping, admin).await;
    call(&stopping, tid, rid, admin, "start", None).await;
    call(&stopping, tid, rid, admin, "join", Some(&old)).await;
    call_began(&app, rid, HOUR).await;
    let before = room(&app, rid).await.get_object_id("current_call_id").ok();
    assert!(before.is_some());

    roomler_ai_api::state::shutdown_cleanup(&stopping.state).await;
    app.state.modules.run_startup_jobs(true).await;

    let (mut other, _) = connect(&app, member).await;
    let (_page, new) = connect(&app, admin).await;
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&new)).await;
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 1));
    assert_eq!(
        room(&app, rid).await.get_object_id("current_call_id").ok(),
        before,
        "another call"
    );
    let heard = room_frames(&mut other, 1_000).await;
    assert!(
        !heard.contains(&"room:call_started".to_string()),
        "the room heard {heard:?}"
    );
}

/// A session with no connection id (an older client's join) names no
/// process, so it does not end with one. Its call ends when every process
/// that runs began after the session: the socket it belonged to is gone.
/// While one runs that was there before it, the person may be on that one,
/// and for a minute after it stopped they may be on their way back.
#[tokio::test]
async fn a_session_without_a_connection_holds_its_call_while_an_older_pod_runs() {
    let (alive, starting) = TestApp::spawn_pair(|_| {}).await;
    let tenant = alive.seed_tenant("bootunnamed").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    call(&alive, tid, rid, admin, "start", None).await;
    call(&alive, tid, rid, admin, "join", None).await;
    call_began(&alive, rid, HOUR).await;
    nobody_serves(&alive, rid).await;
    // The pod the person was on, for one: it was there before them, and is gone.
    let (began, last_seen) = (ago(5 * HOUR), ago(10 * MINUTE));
    process(&alive, &a_pod("pod-dead"), GONE, began, last_seen).await;

    process_began(&alive, 5 * HOUR).await;
    starting.state.modules.run_startup_jobs(true).await;
    assert_eq!(
        room_call(&alive, rid).await,
        ("in_progress".to_string(), 1),
        "the person may be on the pod that ran all the time"
    );

    // That pod starts anew. A third one, there before them too, stopped a
    // moment ago: whoever was on it is dialing. Two minutes on nobody has.
    process_began(&alive, MINUTE).await;
    process(&alive, &a_pod("pod-went"), SLOW, began, ago(5_000)).await;
    for (stopped, then) in [(5_000, "in_progress"), (2 * MINUTE, "ended")] {
        let at = doc! { "stopped_at": ago(stopped), "seen_at": ago(stopped) };
        alive
            .db
            .collection::<Document>("pod_processes")
            .update_one(doc! { "_id": SLOW }, doc! { "$set": at })
            .await
            .unwrap();
        starting.state.modules.run_startup_jobs(true).await;
        let now = room_call(&alive, rid).await.0;
        assert_eq!(now, then, "the third pod stopped {stopped} ms ago");
    }
    assert_eq!(open_sessions(&alive, rid).await, 0);
    let record = call_record(&alive, rid).await;
    assert_eq!(record.get_str("end_reason"), Ok("stale_reset"), "{record}");
}

/// A call that was started and that nobody joined holds no session. While a
/// pod that may run serves its media the start leaves it. A claim of a
/// process that is gone, or of the one that ran on this very pod before,
/// holds nothing.
#[tokio::test]
async fn a_call_whose_media_a_living_pod_serves_is_left_alone() {
    let (alive, starting) = TestApp::spawn_pair(|_| {}).await;
    let tenant = alive.seed_tenant("bootclaim").await;

    let directory = alive.state.cluster_directory.clone().expect("Redis");
    let (began, last_seen) = (ago(5 * HOUR), ago(10 * MINUTE));
    process(&alive, &a_pod("pod-dead"), GONE, began, last_seen).await;
    let mut rooms = Vec::new();
    for name in ["served", "dead", "mine"] {
        let rid = crate::cluster_tests::start_call_in_new_room(&alive, &tenant, name).await;
        call_began(&alive, &rid, HOUR).await;
        rooms.push(rid);
    }
    let [served, dead, mine] = &rooms[..] else {
        unreachable!()
    };

    for (rid, holder) in [
        (dead, format!("pod-dead/{GONE}")),
        (mine, format!("{}/{SLOW}", starting.state.pod.pod_id)),
    ] {
        nobody_serves(&alive, rid).await;
        let key = roomler_ai_api::cluster::directory::media_key(rid);
        let token = format!("{holder}/media/{}", ago(0).timestamp_millis());
        directory.claim_lww(&key, &token).await.unwrap();
    }

    // Its own, whose claim Redis has lost for the moment.
    let own = crate::cluster_tests::start_call_in_new_room(&starting, &tenant, "own").await;
    call_began(&alive, &own, HOUR).await;
    let key = roomler_ai_api::cluster::directory::media_key(&own);
    let claim = directory.get(&key).await.unwrap().expect("its claim");
    assert!(directory.release(&key, &claim).await.unwrap());

    starting.state.modules.run_startup_jobs(true).await;

    assert_eq!(room_call(&alive, &own).await.0, "in_progress", "its own");
    assert_eq!(room_call(&alive, served).await.0, "in_progress");
    assert_eq!(room_call(&alive, dead).await.0, "ended", "a gone process");
    assert_eq!(room_call(&alive, mine).await.0, "ended", "this pod before");
}

/// Nothing says that the pod serving a call's media is gone, so the call stays.
/// One pod's beats stopped four minutes ago, as a slow database makes them, and
/// nobody has asked it yet. The other claim names a process that is not on
/// record at all.
#[tokio::test]
async fn a_call_stays_while_the_pod_of_its_media_is_only_silent() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("bootquiet").await;
    let directory = app.state.cluster_directory.clone().expect("Redis");
    let quiet = (ago(5 * HOUR), ago(4 * MINUTE));
    process(&app, &a_pod("pod-quiet"), SLOW, quiet.0, quiet.1).await;
    app.db
        .collection::<Document>("pod_processes")
        .update_one(doc! { "_id": SLOW }, doc! { "$unset": { "asked_at": "" } })
        .await
        .unwrap();
    let mut rooms = Vec::new();
    for holder in [format!("pod-quiet/{SLOW}"), "pod-new/0ff0ec04".to_string()] {
        let rid = crate::cluster_tests::start_call_in_new_room(&app, &tenant, &holder).await;
        call_began(&app, &rid, HOUR).await;
        nobody_serves(&app, &rid).await;
        let key = roomler_ai_api::cluster::directory::media_key(&rid);
        let token = format!("{holder}/media/{}", ago(0).timestamp_millis());
        directory.claim_lww(&key, &token).await.unwrap();
        rooms.push((rid, holder));
    }

    app.state.modules.run_startup_jobs(true).await;

    for (rid, holder) in &rooms {
        assert_eq!(room_call(&app, rid).await.0, "in_progress", "{holder}");
    }
}

/// The room hears that a call nobody carries ended, once however often the
/// sweep runs: a page with the call on it takes it off.
#[tokio::test]
async fn the_room_hears_once_that_a_call_nobody_carries_ended() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("boothears").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    room_join(&app, tid, rid, &tenant.member.access_token).await;
    let (mut page, _) = connect(&app, &tenant.member.access_token).await;
    call(&app, tid, rid, &tenant.admin.access_token, "start", None).await;
    call_began(&app, rid, HOUR).await;
    nobody_serves(&app, rid).await;
    assert_eq!(room_frames(&mut page, 500).await, ["room:call_started"]);

    for _ in 0..2 {
        app.state.modules.run_startup_jobs(true).await;
    }
    assert_eq!(room_call(&app, rid).await.0, "ended");
    assert_eq!(room_frames(&mut page, 1_000).await, ["room:call_ended"]);
}

/// The log says which calls this sweep ended, by their rooms' ids: 20 at most,
/// and how many more there were. An id is all it says of a room, so no name of
/// one, nor of a person, gets into the log.
#[tokio::test]
async fn the_log_names_the_rooms_of_the_calls_nobody_carried() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("bootlog").await;
    let mut rooms = Vec::new();
    for n in 0..22 {
        let name = format!("Quarterly {n}");
        let rid = crate::cluster_tests::start_call_in_new_room(&app, &tenant, &name).await;
        call_began(&app, &rid, HOUR).await;
        nobody_serves(&app, &rid).await;
        rooms.push(rid);
    }

    let log = roomler_log_capture::Captured::default();
    let printed = roomler_log_capture::fmt(log.clone()).finish();
    let sweep = maintenance::end_calls_nobody_carries(conf(&app));
    let ended = roomler_log_capture::with_default_async(printed, sweep).await;
    assert_eq!(ended.unwrap(), 22);

    let text = log.saw("calls nobody carries: ended");
    let line = text
        .lines()
        .find(|line| line.contains("calls nobody carries: ended"))
        .unwrap();
    let named = rooms.iter().filter(|rid| line.contains(*rid)).count();
    assert_eq!(named, 20, "the rooms in: {line}");
    assert!(line.contains("ended=22"), "{line}");
    assert!(line.contains("more=2"), "{line}");
    assert!(!line.contains("Quarterly"), "a room's name: {line}");
}

/// A person is back on a new socket after the sweep read who holds the call and
/// before it ends it: Redis takes its time to say who serves the media. The old
/// session, which names no process, still counts them, so the count is as it
/// was read. The call stays.
#[tokio::test]
async fn a_person_who_is_back_while_the_sweep_waits_for_redis_keeps_the_call() {
    let fwd = RedisBlackout::start(&crate::fixtures::redis_blackout::test_redis_url()).await;
    let app = TestApp::spawn_with_settings(|s| s.redis.url = fwd.url_for(&s.redis.url)).await;
    let tenant = app.seed_tenant("bootback").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", None).await;
    call_began(&app, rid, HOUR).await;
    nobody_serves(&app, rid).await;
    let (_page, id) = connect(&app, admin).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let serves = roomler_ai_api::cluster::directory::media_key(rid);
    fwd.delay_reply_to(serves, std::time::Duration::from_millis(1_500));
    let state = conf(&app).clone();
    let sweep = tokio::spawn(async move { maintenance::end_calls_nobody_carries(&state).await });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    assert_eq!(room_call(&app, rid).await.0, "in_progress", "no wait");
    let back = call(&app, tid, rid, admin, "join", Some(&id));
    let (ended, ()) = tokio::join!(sweep, back);

    assert_eq!(ended.unwrap().unwrap(), 0, "ended under the person");
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 1));
    assert_eq!(fwd.delayed(), 1, "the sweep did not wait");
}

/// Redis does not answer, so nothing says who serves a call: a start ends
/// none that may be alive. It is not left there for good: each minute's run
/// asks again, and ends the call once Redis answers. By then this pod may
/// have a person of its own on a session without a connection id, whose call
/// stays.
#[tokio::test]
async fn a_call_a_silent_redis_left_is_ended_by_a_later_run() {
    let fwd = RedisBlackout::start(&crate::fixtures::redis_blackout::test_redis_url()).await;
    let app = TestApp::spawn_with_settings(|s| s.redis.url = fwd.url_for(&s.redis.url)).await;
    let tenant = app.seed_tenant("bootsilent").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    call(&app, tid, rid, admin, "start", None).await;
    call_began(&app, rid, HOUR).await;
    nobody_serves(&app, rid).await;

    fwd.swallow();
    app.state.modules.run_startup_jobs(true).await;
    assert_eq!(room_call(&app, rid).await.0, "in_progress");

    fwd.pass();
    let here = crate::cluster_tests::start_call_in_new_room(&app, &tenant, "Here").await;
    call(&app, tid, &here, admin, "join", None).await;
    call_began(&app, &here, HOUR).await;
    nobody_serves(&app, &here).await;
    process_began(&app, 2 * HOUR).await;
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while room_call(&app, rid).await.0 != "ended" {
        assert!(tokio::time::Instant::now() < until, "the call never ended");
        let _ = maintenance::sweep_calls(conf(&app)).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    maintenance::sweep_calls(conf(&app)).await.unwrap();
    assert_eq!(room_call(&app, &here).await.0, "in_progress");
}

/// The last leaves of a call ran as its pod stopped and the end did not: the
/// room has been empty for seconds, and its pages dial again. The call waits
/// for them. Nobody comes, and a run after the minute ends it.
#[tokio::test]
async fn a_call_that_emptied_seconds_ago_waits_for_its_pages() {
    let app = TestApp::spawn().await;
    let tenant = app.seed_tenant("bootempty").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let admin = &tenant.admin.access_token;
    let id = connection_of(SLOW, 1);
    call(&app, tid, rid, admin, "start", None).await;
    call(&app, tid, rid, admin, "join", Some(&id)).await;
    call_began(&app, rid, HOUR).await;
    nobody_serves(&app, rid).await;
    for (left, then) in [(5_000, "in_progress"), (2 * MINUTE, "ended")] {
        app.db
            .collection::<Document>("room_members")
            .update_one(
                doc! { "room_id": oid(rid), "sessions.connection_id": &id },
                doc! { "$set": { "sessions.$.left_at": ago(left) } },
            )
            .await
            .unwrap();
        app.state.modules.run_startup_jobs(true).await;
        assert_eq!(room_call(&app, rid).await.0, then, "empty for {left} ms");
    }
}

/// The pod that takes the place of `stopped`: same name, same database, a
/// process of its own. It sweeps before it listens, with the lease.
async fn successor(stopped: &TestApp) -> TestApp {
    let (name, pod) = (stopped.db.name().to_string(), &stopped.state.pod.pod_id);
    let next = TestApp::spawn_with_settings(|s| {
        s.database.name = name;
        s.app.pod_id = Some(pod.clone());
    })
    .await;
    next.state.modules.run_startup_jobs(true).await;
    next
}

/// The process of `app` stopped `ms` ago.
async fn stopped_since(app: &TestApp, ms: i64) {
    app.db
        .collection::<Document>("pod_processes")
        .update_one(
            doc! { "_id": &app.state.pod.epoch },
            doc! { "$set": { "stopped_at": ago(ms) } },
        )
        .await
        .unwrap();
}

/// The usual roll: both pods are replaced, one after the other, and the
/// people of each are back within a minute. It is one call throughout, with
/// two people in it, though each has two sessions open until the sweep ends
/// the one of the pod that went.
#[tokio::test]
async fn a_roll_of_both_pods_keeps_the_call_and_counts_nobody_twice() {
    let (old1, old2) = TestApp::spawn_pair(|_| {}).await;
    let tenant = old1.seed_tenant("rollboth").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&old1, tid, rid, member).await;
    let (_a, a1) = connect(&old1, admin).await;
    let (_m, m1) = connect(&old2, member).await;
    call(&old1, tid, rid, admin, "start", None).await;
    call(&old1, tid, rid, admin, "join", Some(&a1)).await;
    call(&old2, tid, rid, member, "join", Some(&m1)).await;
    call_began(&old1, rid, HOUR).await;
    let one_call = room(&old1, rid).await.get_object_id("current_call_id").ok();
    assert!(one_call.is_some());
    let still_that_call = async |app: &TestApp, when: &str| {
        assert_eq!(
            room_call(app, rid).await,
            ("in_progress".to_string(), 2),
            "{when}"
        );
        let now = room(app, rid).await.get_object_id("current_call_id").ok();
        assert_eq!(now, one_call, "{when}: another call");
    };

    roomler_ai_api::state::shutdown_cleanup(&old1.state).await;
    stopped_since(&old1, 50_000).await;
    let new1 = successor(&old1).await;
    still_that_call(&new1, "the first pod started").await;
    let (mut a, a2) = connect(&new1, admin).await;
    call(&new1, tid, rid, admin, "start", None).await;
    call(&new1, tid, rid, admin, "join", Some(&a2)).await;
    still_that_call(&new1, "the first person is back").await;

    roomler_ai_api::state::shutdown_cleanup(&old2.state).await;
    stopped_since(&old2, 50_000).await;
    let new2 = successor(&old2).await;
    still_that_call(&new2, "the second pod started").await;
    let (mut m, m2) = connect(&new2, member).await;
    call(&new2, tid, rid, member, "start", None).await;
    call(&new2, tid, rid, member, "join", Some(&m2)).await;
    still_that_call(&new2, "the second person is back").await;

    stopped_since(&old1, 2 * MINUTE).await;
    stopped_since(&old2, 2 * MINUTE).await;
    let (one, two) = tokio::join!(
        maintenance::sweep_calls(conf(&new1)),
        maintenance::sweep_calls(conf(&new2)),
    );
    one.and(two).unwrap();
    still_that_call(&new1, "the old sessions ended").await;
    for (id, open) in [(&a1, false), (&m1, false), (&a2, true), (&m2, true)] {
        let s = session(&new1, rid, id).await;
        assert_eq!(s.get_datetime("left_at").is_err(), open, "{s}");
    }
    for page in [&mut a, &mut m] {
        let heard = room_frames(page, 1_000).await;
        assert!(
            !heard
                .iter()
                .any(|t| t == "room:call_started" || t == "room:call_ended"),
            "a page heard {heard:?}"
        );
    }
}

/// The pod went and its person does not come back. For the minute until the
/// sweep the call stands in the room list, with them counted. Whoever joins
/// it meanwhile is in a call that works, and stays in it when the sweep takes
/// the other one out.
#[tokio::test]
async fn a_call_nobody_came_back_to_can_be_joined_until_it_ends() {
    let (app, stopping) = TestApp::spawn_pair(|_| {}).await;
    let tenant = app.seed_tenant("rollnobody").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    let (admin, member) = (&tenant.admin.access_token, &tenant.member.access_token);
    room_join(&app, tid, rid, member).await;
    let (_page, gone) = connect(&stopping, admin).await;
    call(&stopping, tid, rid, admin, "start", None).await;
    call(&stopping, tid, rid, admin, "join", Some(&gone)).await;
    call_began(&app, rid, HOUR).await;
    roomler_ai_api::state::shutdown_cleanup(&stopping.state).await;
    let next = successor(&stopping).await;
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 1));

    let (mut page, id) = connect(&app, member).await;
    call(&app, tid, rid, member, "start", None).await;
    call(&app, tid, rid, member, "join", Some(&id)).await;
    send_media(&mut page, "media:join", rid).await;
    for answer in ["media:router_capabilities", "media:transport_created"] {
        assert_eq!(next_media_msg(&mut page).await["type"], answer);
    }
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 2));

    stopped_since(&stopping, 2 * MINUTE).await;
    maintenance::sweep_calls(conf(&next)).await.unwrap();
    assert_eq!(room_call(&app, rid).await, ("in_progress".to_string(), 1));
    assert!(
        session(&app, rid, &id)
            .await
            .get_datetime("left_at")
            .is_err()
    );
    assert_eq!(
        conf(&app).room_manager.get_connection_room(&id),
        Some(oid(rid)),
        "their seat"
    );
}

/// A call that began this moment has nobody in it yet, and its media may not
/// be claimed yet: a start leaves it.
#[tokio::test]
async fn a_call_that_has_just_begun_is_left_alone() {
    let (alive, starting) = TestApp::spawn_pair(|_| {}).await;
    let tenant = alive.seed_tenant("bootyoung").await;
    let (tid, rid) = (&tenant.tenant_id, &tenant.rooms[0].id);
    call(&alive, tid, rid, &tenant.admin.access_token, "start", None).await;
    nobody_serves(&alive, rid).await;

    starting.state.modules.run_startup_jobs(true).await;

    assert_eq!(room_call(&alive, rid).await.0, "in_progress");
}
