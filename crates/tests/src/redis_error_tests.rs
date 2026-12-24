// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #4062 — an error from Redis is not an answer. It never ends what another
//! pod serves, never holds a socket's next frame, and never decides how a pod
//! lives that booted during it.

use std::time::{Duration, Instant};

use bson::{doc, oid::ObjectId};
use futures::SinkExt;
use roomler_ai_mod_conference::media_cluster::forward_media_cmd;
use roomler_ai_mod_network::derp_cluster;
use roomler_core::cluster::directory::{derp_key, derpnet_key, media_key};
use serde_json::json;
use tokio_tungstenite::tungstenite::Message;

use crate::cluster_tests::{connect_user_ws_conn, next_frame_of};
use crate::fixtures::redis_blackout::{RedisBlackout, test_redis_url};
use crate::fixtures::test_app::TestApp;

/// A frame that follows one whose write Redis does not answer is served well
/// inside the 3 s that write may take.
const SOON: Duration = Duration::from_millis(1500);

/// A server that reaches Redis through a forwarder the test can silence.
async fn behind_a_forwarder() -> (TestApp, RedisBlackout) {
    let fwd = RedisBlackout::start(&test_redis_url()).await;
    let via = fwd.url_for(&test_redis_url());
    let app = TestApp::spawn_with_settings(move |s| s.redis.url = via).await;
    assert!(app.state.redis_pubsub.is_some(), "through the forwarder");
    (app, fwd)
}

/// Row 2 — a `typing:start` is published to the other pods. While Redis is
/// silent the frame behind it, the page's `ping`, is answered at once.
#[tokio::test]
async fn a_typing_event_does_not_hold_the_sockets_next_frame() {
    let (app, fwd) = behind_a_forwarder().await;
    let t = app.seed_tenant("redis-typing").await;
    let (mut ws, _) = connect_user_ws_conn(&app, &t.admin.access_token).await;
    let text = |v: serde_json::Value| Message::Text(v.to_string().into());
    // The socket's own setup asks Redis too, before its read loop starts.
    ws.send(text(json!({ "type": "ping" }))).await.unwrap();
    next_frame_of(&mut ws, "pong").await;

    fwd.swallow();
    let sent = Instant::now();
    for kind in ["typing:start", "typing:stop"] {
        let frame = json!({ "type": kind, "data": { "room_id": t.rooms[0].id } });
        ws.send(text(frame)).await.unwrap();
    }
    ws.send(text(json!({ "type": "ping" }))).await.unwrap();
    next_frame_of(&mut ws, "pong").await;
    let took = sent.elapsed();
    assert!(
        took < SOON,
        "the ping behind two typing events waited {took:?}"
    );
}

/// Row 2 — typing events still reach the other pod, in the order they came.
#[tokio::test]
async fn typing_events_reach_the_other_pod_in_order() {
    let (here, there) = TestApp::spawn_pair(|_| {}).await;
    let t = here.seed_tenant("redis-typing-order").await;
    let room = &t.rooms[0].id;
    for who in [&t.admin, &t.member] {
        let join = format!("/api/tenant/{}/room/{room}/join", t.tenant_id);
        here.auth_post(&join, &who.access_token)
            .send()
            .await
            .unwrap();
    }
    let (mut typist, _) = connect_user_ws_conn(&here, &t.admin.access_token).await;
    let (mut reader, _) = connect_user_ws_conn(&there, &t.member.access_token).await;
    // Both subscribers listen before anything is published.
    for app in [&here, &there] {
        let alive = &app.state.redis_sub_alive;
        while !alive.load(std::sync::atomic::Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    for _ in 0..5 {
        for kind in ["typing:start", "typing:stop"] {
            let frame = json!({ "type": kind, "data": { "room_id": room } });
            let frame = Message::Text(frame.to_string().into());
            typist.send(frame).await.unwrap();
        }
    }
    let mut got = Vec::new();
    while got.len() < 10 {
        use futures::StreamExt;
        let next = tokio::time::timeout(Duration::from_secs(5), reader.next()).await;
        let Ok(Some(Ok(frame))) = next else {
            panic!("only {got:?} arrived");
        };
        let frame: serde_json::Value =
            serde_json::from_str(frame.to_text().unwrap_or("")).unwrap_or_default();
        if let Some(kind) = frame["type"].as_str().filter(|k| k.starts_with("typing:")) {
            got.push(kind.to_string());
        }
    }
    let want: Vec<&str> = ["typing:start", "typing:stop"].repeat(5);
    assert_eq!(got, want);
}

/// Row 2 — an agent's heartbeat refreshes its presence record. While Redis is
/// silent the heartbeat behind it is handled at once.
#[tokio::test]
async fn a_heartbeat_does_not_hold_the_devices_next_frame() {
    let (app, fwd) = behind_a_forwarder().await;
    let t = app.seed_tenant("redis-heartbeat").await;
    let (agent, token) = crate::agent_presence_tests::enroll(&app, &t, "mach-redis-hb").await;
    let mut ws = crate::agent_presence_tests::connect_agent(&app, &token).await;
    let agents = app.db.collection::<bson::Document>("agents");
    let agent = doc! { "_id": ObjectId::parse_str(&agent).unwrap() };
    let companion = || async {
        let row = agents.find_one(agent.clone()).await.unwrap().unwrap();
        row.get_str("companion_version").unwrap_or("").to_string()
    };
    let beat = |version: &str| {
        let frame = json!({ "t": "rc:agent.heartbeat", "rss_mb": 1, "cpu_pct": 0.0,
            "active_sessions": 0, "companion_version": version });
        Message::Text(frame.to_string().into())
    };
    ws.send(beat("0.0.1")).await.unwrap();
    while companion().await != "0.0.1" {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    fwd.swallow();
    let sent = Instant::now();
    for version in ["0.0.2", "0.0.3", "0.0.4"] {
        ws.send(beat(version)).await.unwrap();
    }
    while companion().await != "0.0.4" {
        assert!(
            sent.elapsed() < Duration::from_secs(20),
            "the third heartbeat was never handled"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let took = sent.elapsed();
    assert!(took < SOON, "two heartbeats held the third for {took:?}");
}

/// Row 4 — a media command whose publish Redis did not confirm says nothing
/// about the pod that serves the room: its claim stays, and the person is not
/// told that the conference moved. Redis answers the next command, which is
/// when the claim used to be deleted.
#[tokio::test]
async fn a_lost_publish_does_not_take_the_room_from_the_pod_that_serves_it() {
    let (app, fwd) = behind_a_forwarder().await;
    let t = app.seed_tenant("redis-media").await;
    let (mut ws, conn) = connect_user_ws_conn(&app, &t.admin.access_token).await;
    let uid = ObjectId::parse_str(&t.admin.id).unwrap();
    let dir = app.state.cluster_directory.clone().unwrap();
    let state = &app.state.modules.conference.clone().unwrap();
    let redis = app.state.redis_pubsub.clone().unwrap().connection();

    for msg_type in ["media:consume", "media:join"] {
        let room = ObjectId::new().to_hex();
        let key = media_key(&room);
        let now = bson::DateTime::now().timestamp_millis();
        let claim = format!("other-pod/0/media/{now}");
        dir.claim_nx(&key, &claim, 60).await.unwrap();
        let data = json!({ "room_id": room });

        // The publish's reply is late; a reply the pod's own heartbeat took
        // instead leaves the count as it was, and the command runs again.
        let mut told = None;
        for _ in 0..5 {
            let before = redis.timeouts();
            fwd.delay_next_reply(Duration::from_millis(3400));
            forward_media_cmd(state, "other-pod", &uid, &conn, msg_type, Some(&data)).await;
            let frame = next_frame_of(&mut ws, "media:error").await;
            if redis.timeouts() > before {
                told = frame["data"]["message"].as_str().map(str::to_string);
                break;
            }
            dir.claim_nx(&key, &claim, 60).await.unwrap();
        }
        let told = told.expect("the publish never timed out");
        let kept = dir.get(&key).await.unwrap();
        assert_eq!(kept, Some(claim.clone()), "{msg_type}: the claim is gone");
        assert!(
            !told.contains("moved") && !told.contains("unreachable"),
            "{msg_type}: {told}"
        );
        dir.release(&key, &claim).await.unwrap();
    }
}

/// Row 10 — after an outage longer than the records' TTL a sweep runs before
/// the heartbeat has set them again. It keeps the members this pod serves.
#[tokio::test]
async fn a_sweep_keeps_a_live_node_whose_record_lapsed() {
    let app = TestApp::spawn().await;
    let Some(dir) = app.state.cluster_directory.clone() else {
        return;
    };
    let state = app.state.network();
    let network = ObjectId::new();
    let index = derpnet_key(&network.to_hex());
    let mut sockets = Vec::new();
    let mut members = Vec::new();
    for n in [1_u8, 2] {
        let mut pk = [n; 32];
        pk[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        let (tx, rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        state.derp_registry.insert((network, pk), tx);
        sockets.push(rx);
        derp_cluster::on_derp_register(state, network, &pk, ObjectId::new()).await;
        members.push(derp_cluster::pk_hex(&pk));
    }
    // A node nobody serves any more, whose record lapsed too.
    dir.set_add(&index, "gone").await.unwrap();
    // The registrations' own sweeps are over.
    tokio::time::sleep(Duration::from_millis(500)).await;
    dir.set_add(&index, "gone").await.unwrap();
    for m in &members {
        let key = derp_key(&network.to_hex(), m);
        let raw = dir.get(&key).await.unwrap().expect("registered");
        assert!(dir.release(&key, &raw).await.unwrap());
    }

    derp_cluster::converge_network(state, network).await;
    let mut left = dir.set_members(&index).await.unwrap();
    left.sort();
    members.sort();
    assert_eq!(left, members, "the live nodes stay, the gone one goes");
}

/// Row 10 — a sweep on the other pod dropped the member of a node this pod
/// serves. The next heartbeat writes the record and the member again, and
/// writes neither once a later registration holds the record.
#[tokio::test]
async fn a_heartbeat_brings_a_dropped_member_back() {
    let app = TestApp::spawn().await;
    let Some(dir) = app.state.cluster_directory.clone() else {
        return;
    };
    let mut pk = [7_u8; 32];
    pk[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    let network = ObjectId::new();
    let index = derpnet_key(&network.to_hex());
    let member = derp_cluster::pk_hex(&pk);
    let key = derp_key(&network.to_hex(), &member);
    let mine = dir.owner_token("mine");

    derp_cluster::beat_registration(&dir, network, &pk, &mine)
        .await
        .unwrap();
    assert_eq!(dir.get(&key).await.unwrap(), Some(mine.clone()));
    let members = dir.set_members(&index).await.unwrap();
    assert_eq!(members, std::slice::from_ref(&member));

    dir.set_remove(&index, &member).await.unwrap();
    dir.claim_lww(&key, "other-pod/0/later/1").await.unwrap();
    derp_cluster::beat_registration(&dir, network, &pk, &mine)
        .await
        .unwrap();
    let left = dir.set_members(&index).await.unwrap();
    assert!(left.is_empty(), "a displaced registration wrote {left:?}");
}

/// Row 13 — a pod that boots while Redis refuses, or says nothing, is up at
/// once and not ready, and is ready soon after Redis answers. No restart. Its
/// database knows of a Redis: a pod before it had an answer.
#[tokio::test]
async fn a_pod_that_boots_without_redis_has_it_once_it_answers() {
    for refuses in [true, false] {
        // One a round: a test app takes its database with it.
        let before = TestApp::spawn().await;
        assert!(before.state.redis_pubsub.is_some(), "this cell needs Redis");
        let database = before.db.name().to_string();
        let fwd = RedisBlackout::start(&test_redis_url()).await;
        let via = fwd.url_for(&test_redis_url());
        if refuses {
            fwd.refuse().await;
        } else {
            fwd.swallow();
        }
        let boot = TestApp::spawn_with_settings(move |s| {
            s.redis.url = via;
            s.database.name = database;
        });
        let Ok(app) = tokio::time::timeout(Duration::from_secs(30), boot).await else {
            panic!("refuses: {refuses}: the pod is still not up after 30 s");
        };
        let ready = || async {
            let answer = app.client.get(app.url("/health/ready")).send().await;
            answer.unwrap().status().as_u16()
        };
        assert_eq!(
            ready().await,
            503,
            "refuses: {refuses}: ready without Redis"
        );

        if refuses {
            fwd.listen_again();
        } else {
            fwd.pass();
        }
        let back = Instant::now();
        while ready().await != 200 {
            assert!(
                back.elapsed() < Duration::from_secs(45),
                "refuses: {refuses}: Redis answers and the pod is still not ready"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        eprintln!(
            "refuses: {refuses}: ready {:?} after Redis answered",
            back.elapsed()
        );
        let redis = app.state.redis_pubsub.clone().expect("the pod has Redis");
        let key = format!("roomler:test:4062:{}", uuid::Uuid::new_v4().simple());
        redis.kv_set_ex(&key, "v", 30).await.unwrap();
        assert_eq!(redis.kv_get(&key).await.unwrap().as_deref(), Some("v"));
    }
}

/// A server that has no Redis (one pod, the default URL, nothing behind it)
/// runs the jobs that pods share by itself, and serves what a server without
/// one serves. No Redis ever answered a server on its database, so there is no
/// outage to wait out, and no other pod that could run them.
#[tokio::test]
async fn a_server_whose_redis_never_answered_runs_the_shared_jobs_itself() {
    let nobody = RedisBlackout::start(&test_redis_url()).await;
    let url = nobody.url_for(&test_redis_url());
    nobody.refuse().await;
    let app = TestApp::spawn_with_settings(move |s| {
        s.redis.url = url;
        s.redis.connection_timeout_ms = 1000;
    })
    .await;
    let ran = roomler_ai_mod_network::relay_allowance::run_job_once(
        app.state.network(),
        bson::DateTime::now(),
    )
    .await;
    assert!(ran.is_some(), "a job the pods share did not run");
    assert!(
        app.state.redis_pubsub.is_none() && app.state.cluster_directory.is_none(),
        "a Redis nobody ever saw is taken for one that is away"
    );
}

/// Row 2 — the queue of events published behind a read loop is bounded, and an
/// event that waited longer than it is news is not sent when Redis answers
/// again: the room would see people type who stopped long ago.
#[tokio::test]
async fn what_an_outage_held_too_long_is_not_published() {
    use roomler_core::ws::{redis_pubsub::RedisPubSub, sub_probe::ProbeSettings};
    let origin = || format!("queue-test/{}", uuid::Uuid::new_v4().simple());
    let fwd = RedisBlackout::start(&test_redis_url()).await;
    let ps = RedisPubSub::new(&fwd.url_for(&test_redis_url()), origin())
        .await
        .expect("this cell needs Redis");
    let direct = RedisPubSub::new(&test_redis_url(), origin()).await.unwrap();
    let (tx, mut rx) = tokio::sync::broadcast::channel::<String>(4096);
    let alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    RedisPubSub::subscribe_with_reconnect(
        test_redis_url(),
        tx,
        alive.clone(),
        direct.connection(),
        ProbeSettings::OFF,
    );
    while !alive.load(std::sync::atomic::Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let run = uuid::Uuid::new_v4().to_string();
    let event = |n: u32| json!({ "queue_test": run, "n": n }).to_string();

    fwd.swallow();
    let taken = (0..300).filter(|n| ps.publish_behind(event(*n))).count();
    assert!((256..300).contains(&taken), "the queue took {taken}");
    tokio::time::sleep(Duration::from_secs(6)).await;
    fwd.pass();
    let back = Instant::now();
    while ps.ping().await.is_err() || !ps.publish_behind(event(1000)) {
        assert!(
            back.elapsed() < Duration::from_secs(30),
            "Redis is not back"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let mut heard = Vec::new();
    while heard.last() != Some(&1000) {
        let next = tokio::time::timeout(Duration::from_secs(15), rx.recv()).await;
        let frame = next.unwrap_or_else(|_| panic!("the new event never came: {heard:?}"));
        let frame: serde_json::Value = serde_json::from_str(&frame.unwrap()).unwrap_or_default();
        if frame["queue_test"] == run.as_str() {
            heard.push(frame["n"].as_u64().unwrap());
        }
    }
    assert_eq!(heard, [1000], "events of the outage were sent after it");
}

/// Row 2 — a device that goes while Redis is silent is gone at once: its last
/// heartbeat's refresh is ended with the connection, and does not hold its
/// teardown for the 3 s the write may take.
#[tokio::test]
async fn a_refresh_under_way_does_not_hold_the_devices_teardown() {
    let (app, fwd) = behind_a_forwarder().await;
    let t = app.seed_tenant("redis-teardown").await;
    let (agent, token) = crate::agent_presence_tests::enroll(&app, &t, "mach-redis-td").await;
    let mut ws = crate::agent_presence_tests::connect_agent(&app, &token).await;
    let id = ObjectId::parse_str(&agent).unwrap();
    let hub = &app.state.fleet().rc_hub;
    let redis = app.state.redis_pubsub.clone().unwrap().connection();
    while !hub.is_agent_online(id) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    fwd.swallow();
    let beat = json!({ "t": "rc:agent.heartbeat", "rss_mb": 1, "cpu_pct": 0.0,
        "active_sessions": 0, "companion_version": "0.0.9" });
    ws.send(Message::Text(beat.to_string().into()))
        .await
        .unwrap();
    let agents = app.db.collection::<bson::Document>("agents");
    let beaten = doc! { "_id": id, "companion_version": "0.0.9" };
    while agents.find_one(beaten.clone()).await.unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The refresh is the handler's last step.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(redis.timeouts(), 0, "too slow a machine for this cell");

    let closed = Instant::now();
    ws.close(None).await.unwrap();
    while hub.is_agent_online(id) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let took = closed.elapsed();
    assert!(took < SOON, "its teardown waited {took:?} for the refresh");
}
