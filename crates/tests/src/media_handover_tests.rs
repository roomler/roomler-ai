// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5325 — a pod that stops in good order gives the calls it serves away. It
//! releases each room's claim, then tells the people whose socket is on
//! another pod that the room moved, and takes no room back while it ends.
//! The people on its own sockets are told nothing: their socket's end brings
//! their page back.
//!
//! #5410 — a pod that crashes gives nothing away and tells nobody. The last
//! cells hold what the page of a person on another pod counts on when it joins
//! again by itself: an answer well inside the 10 s it waits, though the claim
//! names the dead pod for up to 30 s.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use futures::StreamExt;
use roomler_ai_api::cluster::directory::{
    MEDIA_TTL_SECS, OwnerRecord, OwnershipDirectory, media_key,
};
use roomler_ai_mod_conference::media_cluster;
use roomler_core::Module;

use crate::cluster_tests::{
    UserWs, call_across_pods, conf, connect_user_ws_conn, frames_within, join_call, next_frame_of,
    next_media_msg, oid_of, send_media, start_call_in_new_room,
};
use crate::fixtures::redis_blackout::{RedisBlackout, test_redis_url};
use crate::fixtures::test_app::TestApp;

/// How long a stopping pod gives to its rooms, all of them together, in
/// numbers and not by `media_cluster::HANDOVER_BOUND`: the docs name it.
const BOUND: Duration = Duration::from_secs(2);

/// What SIGTERM runs before the process ends. The app of a cell goes on
/// serving afterwards, as a real pod's listener and sockets do until it exits.
async fn stop(app: &TestApp) {
    roomler_ai_api::state::shutdown_cleanup(&app.state).await;
}

/// The pod whose claim names `room_id`, if any does.
async fn owner_of(dir: &OwnershipDirectory, room_id: &str) -> Option<String> {
    let raw = dir.get(&media_key(room_id)).await.expect("the directory")?;
    Some(OwnerRecord::parse(&raw).expect("an owner record").pod_id)
}

/// How many `media:room_closed` frames for `room_id` are among `frames`.
fn moved(frames: &[serde_json::Value], room_id: &str) -> usize {
    frames
        .iter()
        .filter(|f| f["type"] == "media:room_closed" && f["data"]["room_id"] == room_id)
        .count()
}

/// What the page does on the word: it leaves the media it has and joins on
/// the socket it has.
async fn join_again(ws: &mut UserWs, room_id: &str) {
    send_media(ws, "media:leave", room_id).await;
    send_media(ws, "media:join", room_id).await;
    let caps = next_media_msg(ws).await;
    assert_eq!(caps["type"], "media:router_capabilities", "{caps}");
    let transport = next_media_msg(ws).await;
    assert_eq!(transport["type"], "media:transport_created", "{transport}");
}

/// The pod serving the call stops, the person's socket is on the other one.
/// They hear that the room moved, its claim is gone by then, and their next
/// join opens the room on the pod that stays.
#[tokio::test]
async fn the_person_on_the_other_pod_is_told_and_their_next_join_opens_the_room_there() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    let Some(dir) = app2.state.cluster_directory.clone() else {
        eprintln!("skipping: no Redis available");
        return;
    };
    let (_tenant, room_id, _host, mut member, conn) = call_across_pods(&app1, &app2).await;
    assert_eq!(
        owner_of(&dir, &room_id).await,
        Some(app1.state.pod.pod_id.clone())
    );

    stop(&app1).await;

    let word = next_frame_of(&mut member, "media:room_closed").await;
    assert_eq!(
        word["data"],
        serde_json::json!({ "room_id": room_id, "reason": "rehomed" })
    );
    assert_eq!(
        owner_of(&dir, &room_id).await,
        None,
        "the word came while the claim still named the pod that stops"
    );

    join_again(&mut member, &room_id).await;
    assert_eq!(
        conf(&app2).room_manager.get_connection_room(&conn),
        Some(oid_of(&room_id)),
        "seated on the pod that stays"
    );
    assert_eq!(
        owner_of(&dir, &room_id).await,
        Some(app2.state.pod.pod_id.clone())
    );
}

/// The order, as Redis sees it: the claim's delete, then the word. The word
/// first, a page would join into the pod that ends.
#[tokio::test]
async fn the_claim_goes_before_the_word() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    if app2.state.cluster_directory.is_none() {
        eprintln!("skipping: no Redis available");
        return;
    }
    let (_tenant, room_id, _host, _member, conn) = call_across_pods(&app1, &app2).await;
    let key = media_key(&room_id);

    let mut monitor = redis::Client::open(test_redis_url())
        .expect("the lane's Redis")
        .get_async_monitor()
        .await
        .expect("a connection for MONITOR");
    monitor.monitor().await.expect("MONITOR");
    let mut commands = monitor.into_on_message::<String>();

    stop(&app1).await;

    let (mut order, deadline) = (
        Vec::new(),
        tokio::time::Instant::now() + Duration::from_secs(10),
    );
    while order.len() < 2 {
        let Ok(Some(line)) = tokio::time::timeout_at(deadline, commands.next()).await else {
            break;
        };
        if line.contains(&key) && line.to_ascii_uppercase().contains("\"DEL\"") {
            order.push("the claim's delete");
        }
        if line.contains("\"PUBLISH\"") && line.contains("rehomed") && line.contains(&conn) {
            order.push("the word");
        }
    }
    assert_eq!(order, ["the claim's delete", "the word"]);
}

/// Told once, and only on the other pod. The person whose own socket ends
/// with the pod hears nothing of the room: with the word their page would
/// join on the dying socket, and once more on the next. A claim pass that was
/// under way when the pod began to stop, and finds the room claimed by the
/// other pod, tells nobody again; nor does the hand-over, run once more.
#[tokio::test]
async fn nobody_is_told_twice_and_nobody_on_the_stopping_pods_own_sockets() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    if app2.state.cluster_directory.is_none() {
        eprintln!("skipping: no Redis available");
        return;
    }
    let (_tenant, room_id, mut host, mut member, _conn) = call_across_pods(&app1, &app2).await;

    stop(&app1).await;
    conf(&app1).shutdown().await;
    media_cluster::fold_media_room(
        conf(&app1),
        &oid_of(&room_id),
        "claim held by a foreign pod",
    )
    .await;

    let (host_heard, member_heard) = tokio::join!(
        frames_within(&mut host, 1500),
        frames_within(&mut member, 1500)
    );
    assert_eq!(moved(&member_heard, &room_id), 1, "{member_heard:?}");
    assert_eq!(moved(&host_heard, &room_id), 0, "{host_heard:?}");
}

/// The other pod read the claim just before its release, so the join reaches
/// the pod that stops, over the bus. It seats nobody any more and names no
/// owner, and the pod that asked serves the join itself.
#[tokio::test]
async fn a_join_that_reaches_the_stopping_pod_over_the_bus_is_served_by_the_pod_that_asked() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    let (Some(d1), Some(d2)) = (
        app1.state.cluster_directory.clone(),
        app2.state.cluster_directory.clone(),
    ) else {
        eprintln!("skipping: no Redis available");
        return;
    };
    let (tenant, room_id, _host, _member, conn) = call_across_pods(&app1, &app2).await;
    let rid = oid_of(&room_id);

    stop(&app1).await;
    // As in the moment before the release: the claim still names the pod.
    d1.claim_lww(&media_key(&room_id), &d1.owner_token("media"))
        .await
        .unwrap();

    let served = media_cluster::forward_media_cmd(
        conf(&app2),
        &app1.state.pod.pod_id,
        &oid_of(&tenant.member.id),
        &conn,
        "media:join",
        Some(&serde_json::json!({ "room_id": room_id })),
    )
    .await;

    assert!(served, "the join was given up");
    assert_eq!(
        conf(&app2).room_manager.get_connection_room(&conn),
        Some(rid),
        "seated on the pod that asked"
    );
    assert_eq!(
        owner_of(&d2, &room_id).await,
        Some(app2.state.pod.pod_id.clone())
    );
}

/// Only a pod that stops gives a join back without a name, and only then does
/// the pod that asked take the room. An owner that has lost its claim serves
/// the room it holds, and one that cannot read its claim opens the room
/// itself: were the join given back there, the call would be on two pods.
#[tokio::test]
async fn an_owner_that_goes_on_serves_the_join_though_its_claim_is_gone_or_unreadable() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    let Some(dir) = app1.state.cluster_directory.clone() else {
        eprintln!("skipping: no Redis available");
        return;
    };
    let (tenant, room_id, _host, _member, conn) = call_across_pods(&app1, &app2).await;
    let (rid, key) = (oid_of(&room_id), media_key(&room_id));
    let mut redis = redis::Client::open(test_redis_url())
        .expect("the lane's Redis")
        .get_multiplexed_async_connection()
        .await
        .expect("the lane's Redis");

    for claim in ["gone", "unreadable"] {
        conf(&app1).media_claim_tokens.remove(&rid);
        let _: () = redis::cmd("DEL")
            .arg(&key)
            .query_async(&mut redis)
            .await
            .unwrap();
        if claim == "unreadable" {
            // A list where the claim belongs: reading it is an error. And the
            // pod does not hold the room any more, so it has to ask.
            conf(&app1).room_manager.remove_room(&rid);
            let _: () = redis::cmd("RPUSH")
                .arg(&key)
                .arg("no claim")
                .query_async(&mut redis)
                .await
                .unwrap();
            assert!(dir.get(&key).await.is_err());
        }

        let served = media_cluster::forward_media_cmd(
            conf(&app2),
            &app1.state.pod.pod_id,
            &oid_of(&tenant.member.id),
            &conn,
            "media:join",
            Some(&serde_json::json!({ "room_id": room_id })),
        )
        .await;

        assert!(served, "claim {claim}: the join was given up");
        assert_eq!(
            conf(&app1).room_manager.get_connection_room(&conn),
            Some(rid),
            "claim {claim}: seated on the owner"
        );
        assert!(
            !conf(&app2).room_manager.has_room(&rid),
            "claim {claim}: the call is on two pods"
        );
    }
    let _: () = redis::cmd("DEL")
        .arg(&key)
        .query_async(&mut redis)
        .await
        .unwrap();
}

/// The join was on its way through the pod when that began to stop, and got
/// its seat after the room's people were told. The person is told as well.
#[tokio::test]
async fn a_person_seated_while_the_pod_begins_to_stop_is_told_too() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    if app2.state.cluster_directory.is_none() {
        eprintln!("skipping: no Redis available");
        return;
    }
    let tenant = app1.seed_tenant("lateseat").await;
    let room_id = start_call_in_new_room(&app1, &tenant, "Late seat").await;
    let token = &tenant.member.access_token;
    join_call(&app2, &tenant.tenant_id, &room_id, token).await;
    let (mut member, conn) = connect_user_ws_conn(&app2, token).await;

    let gate = conf(&app1).room_manager.hold_answers("create_transports");
    send_media(&mut member, "media:join", &room_id).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    stop(&app1).await;
    assert_eq!(
        conf(&app1).room_manager.get_connection_room(&conn),
        None,
        "the media worker still owes the seat"
    );
    drop(gate);

    let word = next_frame_of(&mut member, "media:room_closed").await;
    assert_eq!(word["data"]["reason"], "rehomed", "{word}");
    join_again(&mut member, &room_id).await;
    assert_eq!(
        conf(&app2).room_manager.get_connection_room(&conn),
        Some(oid_of(&room_id)),
        "seated on the pod that stays"
    );
}

/// Until its process ends, the pod's sockets, its listener and its loops go
/// on. None of them claims a room any more: such a claim would name a pod
/// that is gone, for up to 30 s.
#[tokio::test]
async fn a_stopping_pod_claims_no_room() {
    let (app1, app2) = TestApp::spawn_pair(|_| {}).await;
    let Some(dir) = app2.state.cluster_directory.clone() else {
        eprintln!("skipping: no Redis available");
        return;
    };
    let (tenant, room_id, mut host, _member, _conn) = call_across_pods(&app1, &app2).await;

    stop(&app1).await;

    // The claim refresh: the room it served has no token any more, which is
    // how a room built without a claim looks.
    media_cluster::refresh_media_claims_once(conf(&app1)).await;
    assert_eq!(owner_of(&dir, &room_id).await, None, "the claim refresh");

    // The front proxy sends an org's requests to one pod, this one: a start.
    let other = start_call_in_new_room(&app1, &tenant, "Started on the pod that stops").await;
    assert_eq!(owner_of(&dir, &other).await, None, "a call's start");

    // A join on a socket of its own, in a room no pod serves.
    let third = start_call_in_new_room(&app2, &tenant, "Served by nobody").await;
    media_cluster::close_room_everywhere(
        conf(&app2),
        &oid_of(&third),
        media_cluster::CloseReason::Ended,
    )
    .await;
    join_call(&app1, &tenant.tenant_id, &third, &tenant.admin.access_token).await;
    send_media(&mut host, "media:join", &third).await;
    let answer = next_media_msg(&mut host).await;
    assert_eq!(answer["type"], "media:error", "{answer}");
    assert_eq!(owner_of(&dir, &third).await, None, "a join on its socket");
}

/// Three calls, each served by `app` under a claim.
async fn three_calls(app: &TestApp) -> Vec<String> {
    let tenant = app.seed_tenant("threecalls").await;
    let mut rooms = Vec::new();
    for name in ["One", "Two", "Three"] {
        let room = start_call_in_new_room(app, &tenant, name).await;
        assert!(
            conf(app).media_claim_tokens.contains_key(&oid_of(&room)),
            "{name} is served under a claim"
        );
        rooms.push(room);
    }
    rooms
}

/// A claim refresh waits for Redis' answer about its first room when the pod
/// begins to stop. The claims are released behind it, and a refresh writes a
/// claim that is gone again: it goes no further.
#[tokio::test]
async fn a_claim_refresh_under_way_when_the_pod_begins_to_stop_brings_no_claim_back() {
    let fwd = RedisBlackout::start(&test_redis_url()).await;
    let app = TestApp::spawn_with_settings(|s| s.redis.url = fwd.url_for(&s.redis.url)).await;
    let dir = app.state.cluster_directory.clone().expect("a directory");
    let rooms = three_calls(&app).await;

    // Which of the three it asks about first is not known, so the bytes are what
    // the three keys have in common.
    fwd.delay_reply_to(media_key(""), Duration::from_millis(800));
    let state = conf(&app).clone();
    let pass = tokio::spawn(async move { media_cluster::refresh_media_claims_once(&state).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    conf(&app).shutdown().await;
    pass.await.unwrap();
    assert_eq!(fwd.delayed(), 1, "the refresh did not wait");

    for room in &rooms {
        assert_eq!(owner_of(&dir, room).await, None);
    }
}

/// A join asks for a room nobody serves, and the pod begins to stop while
/// Redis answers. The claim it wins is given back at once.
#[tokio::test]
async fn a_claim_won_while_the_pod_begins_to_stop_is_given_back() {
    let fwd = RedisBlackout::start(&test_redis_url()).await;
    let app = TestApp::spawn_with_settings(|s| s.redis.url = fwd.url_for(&s.redis.url)).await;
    let dir = app.state.cluster_directory.clone().expect("a directory");
    let room = three_calls(&app).await.remove(0);
    let rid = oid_of(&room);
    // The call goes on in the database, and no pod serves its media.
    media_cluster::close_room_everywhere(conf(&app), &rid, media_cluster::CloseReason::Ended).await;
    assert_eq!(owner_of(&dir, &room).await, None);

    fwd.delay_reply_to(media_key(&room), Duration::from_millis(800));
    let state = conf(&app).clone();
    let join =
        tokio::spawn(async move { media_cluster::resolve_media_route(&state, &rid, true).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    conf(&app).shutdown().await;

    assert_eq!(
        join.await.unwrap(),
        media_cluster::MediaRoute::Local { create: false },
        "the join may not open the room on the pod that stops"
    );
    assert_eq!(fwd.delayed(), 1, "the join did not wait");
    assert_eq!(owner_of(&dir, &room).await, None);
}

/// Two people are told together and join together: both joins read that nobody
/// holds the claim, and one of them wins it. The other one gets a seat too,
/// although the room is not open yet when it learns who won. The order is
/// forced, since on one thread it does not come by itself: Redis' answer is
/// held until both joins have asked, and the winner's router until the other
/// one has its answer.
#[tokio::test]
async fn two_people_who_join_at_once_both_get_a_seat() {
    let fwd = RedisBlackout::start(&test_redis_url()).await;
    let app = TestApp::spawn_with_settings(|s| s.redis.url = fwd.url_for(&s.redis.url)).await;
    let tenant = app.seed_tenant("movedpair").await;
    let room = start_call_in_new_room(&app, &tenant, "Pair").await;
    let mut pages = Vec::new();
    for token in [&tenant.admin.access_token, &tenant.member.access_token] {
        join_call(&app, &tenant.tenant_id, &room, token).await;
        pages.push(connect_user_ws_conn(&app, token).await.0);
    }
    // The call goes on in the database, and no pod serves its media.
    let rid = oid_of(&room);
    media_cluster::close_room_everywhere(conf(&app), &rid, media_cluster::CloseReason::Ended).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let router = conf(&app).room_manager.hold_answers("create_router");
    fwd.delay_reply_to(media_key(&room), Duration::from_millis(400));
    for page in &mut pages {
        send_media(page, "media:join", &room).await;
    }
    let opened = async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        drop(router);
    };
    let answers = futures::future::join_all(pages.iter_mut().map(next_media_msg));
    let ((), answers) = tokio::join!(opened, answers);
    for answer in answers {
        assert_eq!(answer["type"], "media:router_capabilities", "{answer}");
    }
    assert_eq!(fwd.delayed(), 1, "the joins did not wait");
}

/// How long the stop waits with many calls: 200 rooms, each with a person on
/// the other pod.
#[tokio::test]
async fn two_hundred_rooms_are_given_away_within_the_bound() {
    const ROOMS: usize = 200;
    // Two transports a person, each on a port of its own.
    let (app1, app2) = TestApp::spawn_pair(|s| s.mediasoup.rtc_max_port = 41999).await;
    let (Some(d1), Some(d2)) = (
        app1.state.cluster_directory.clone(),
        app2.state.cluster_directory.clone(),
    ) else {
        eprintln!("skipping: no Redis available");
        return;
    };
    let tenant = app1.seed_tenant("manyrooms").await;
    let person = oid_of(&tenant.member.id);
    let (mut ws, conn) = connect_user_ws_conn(&app2, &tenant.member.access_token).await;

    // The rooms have a document, or the reconcile would end their calls.
    let rooms: Vec<ObjectId> = (0..ROOMS).map(|_| ObjectId::new()).collect();
    app1.db
        .collection::<bson::Document>("rooms")
        .insert_many(rooms.iter().map(|rid| {
            bson::doc! { "_id": rid, "tenant_id": oid_of(&tenant.tenant_id), "path": rid.to_hex() }
        }))
        .await
        .unwrap();
    for rid in &rooms {
        let token = d1.owner_token("media");
        d1.claim_nx(&media_key(&rid.to_hex()), &token, MEDIA_TTL_SECS)
            .await
            .unwrap();
        conf(&app1).media_claim_tokens.insert(*rid, token);
        conf(&app1).room_manager.create_room(*rid).await.unwrap();
        conf(&app1)
            .room_manager
            .create_transports(*rid, person, conn.clone(), true)
            .await
            .unwrap();
    }

    let started = Instant::now();
    conf(&app1).shutdown().await;
    let took = started.elapsed();
    eprintln!("5325-RESULT {ROOMS} rooms given away in {took:?}");

    let mut told = HashSet::new();
    while told.len() < ROOMS {
        let word = next_frame_of(&mut ws, "media:room_closed").await;
        assert_eq!(word["data"]["reason"], "rehomed", "{word}");
        told.insert(word["data"]["room_id"].as_str().unwrap().to_string());
    }
    assert_eq!(told, rooms.iter().map(|r| r.to_hex()).collect());
    let keys: Vec<String> = rooms.iter().map(|r| media_key(&r.to_hex())).collect();
    let left = d2.get_many(&keys).await.unwrap();
    assert_eq!(left.iter().flatten().count(), 0, "claims left behind");
    assert!(took < BOUND, "{ROOMS} rooms took {took:?}");
}

/// A Redis that does not answer holds the stop no longer than the bound,
/// however many rooms the pod serves. The claims end by their TTL.
#[tokio::test]
async fn a_redis_that_does_not_answer_holds_the_stop_no_longer_than_the_bound() {
    let fwd = RedisBlackout::start(&test_redis_url()).await;
    let app = TestApp::spawn_with_settings(|s| s.redis.url = fwd.url_for(&s.redis.url)).await;
    three_calls(&app).await;

    fwd.swallow();
    let started = Instant::now();
    conf(&app).shutdown().await;
    let took = started.elapsed();
    eprintln!("5325-RESULT a silent Redis held the stop for {took:?}");
    assert!(
        took < BOUND + Duration::from_secs(1),
        "the stop waited {took:?} for a Redis that does not answer"
    );
}

/// How long the page waits for a join's answer (`waitForMessage`,
/// `ui/src/stores/ws.ts`).
const PAGE_WAITS: Duration = Duration::from_secs(10);

/// A call whose pod is gone without a word, as a killed process is: Redis has
/// closed its subscriptions, and its claim stands. The person's socket is on the
/// other pod, and has heard nothing.
struct AfterACrash {
    app2: TestApp,
    tenant: crate::fixtures::seed::SeededTenant,
    room_id: String,
    member: UserWs,
    conn: String,
    /// What the dead pod leaves behind in this process. Its host's socket too:
    /// were it closed, the app that stands in for the pod would clean up after
    /// it, which a dead one does not.
    _dead: (TestApp, UserWs, RedisBlackout),
}

async fn after_a_crash() -> AfterACrash {
    let fwd = RedisBlackout::start(&test_redis_url()).await;
    let through = fwd.url_for(&test_redis_url());
    let (app1, app2) = TestApp::spawn_pair(move |s| {
        let pod = s.app.pod_id.clone().unwrap_or_default();
        s.redis.url = if pod.starts_with("testpod1-") {
            through.clone()
        } else {
            test_redis_url()
        };
    })
    .await;
    let dir = app2.state.cluster_directory.clone().expect("a directory");
    let (tenant, room_id, host, mut member, conn) = call_across_pods(&app1, &app2).await;

    fwd.refuse().await;

    let heard = frames_within(&mut member, 500).await;
    assert_eq!(moved(&heard, &room_id), 0, "{heard:?}");
    assert_eq!(
        owner_of(&dir, &room_id).await,
        Some(app1.state.pod.pod_id.clone()),
        "the claim of a pod that crashed stands until its time runs out"
    );
    AfterACrash {
        app2,
        tenant,
        room_id,
        member,
        conn,
        _dead: (app1, host, fwd),
    }
}

/// The person's page joins again on the socket it has, as it does once its
/// media connection failed. Its leave waits the bus' 2 s for the dead pod and
/// takes the claim away, and the join behind it opens the room here. The
/// person has one seat in it: the old one went with the pod. The host, whose own
/// socket went as well, comes back on a new one and is the second.
#[tokio::test]
async fn a_page_that_joins_again_after_a_crash_is_served_before_the_dead_pods_claim_runs_out() {
    let AfterACrash {
        app2,
        tenant,
        room_id,
        mut member,
        conn,
        _dead,
    } = after_a_crash().await;
    let (dir, rid) = (
        app2.state.cluster_directory.clone().expect("a directory"),
        oid_of(&room_id),
    );

    let asked = Instant::now();
    send_media(&mut member, "media:leave", &room_id).await;
    send_media(&mut member, "media:join", &room_id).await;
    let told = next_media_msg(&mut member).await;
    assert_eq!(told["type"], "media:error", "{told}");
    assert_eq!(told["data"]["request"], "media:leave", "{told}");
    let caps = next_media_msg(&mut member).await;
    assert_eq!(caps["type"], "media:router_capabilities", "{caps}");
    let transport = next_media_msg(&mut member).await;
    assert_eq!(transport["type"], "media:transport_created", "{transport}");
    let took = asked.elapsed();
    eprintln!("5410-RESULT a leave and a join after a crash took {took:?}");
    assert!(took < PAGE_WAITS, "the page had given up: {took:?}");
    assert_eq!(
        owner_of(&dir, &room_id).await,
        Some(app2.state.pod.pod_id.clone())
    );
    assert_eq!(
        conf(&app2).room_manager.connection_ids(&rid),
        std::slice::from_ref(&conn)
    );

    // The host's own socket went with the pod. Its page dials the pod that is
    // left, and names the connection it had.
    let token = &tenant.admin.access_token;
    join_call(&app2, &tenant.tenant_id, &room_id, token).await;
    let (mut host, host_conn) = connect_user_ws_conn(&app2, token).await;
    send_media(&mut host, "media:join", &room_id).await;
    let caps = next_media_msg(&mut host).await;
    assert_eq!(caps["type"], "media:router_capabilities", "{caps}");
    let seats: HashSet<String> = conf(&app2)
        .room_manager
        .connection_ids(&rid)
        .into_iter()
        .collect();
    assert_eq!(seats, HashSet::from([conn, host_conn]));
}

/// A join with no leave before it, which is how the page's next try and a page
/// on a new socket ask. It waits the join's own 5 s for the dead pod, and is
/// served.
#[tokio::test]
async fn a_join_alone_after_a_crash_is_served_before_the_page_gives_up() {
    let AfterACrash {
        app2,
        room_id,
        mut member,
        conn,
        _dead,
        ..
    } = after_a_crash().await;

    let asked = Instant::now();
    send_media(&mut member, "media:join", &room_id).await;
    let caps = next_media_msg(&mut member).await;
    assert_eq!(caps["type"], "media:router_capabilities", "{caps}");
    let took = asked.elapsed();
    eprintln!("5410-RESULT a join alone after a crash took {took:?}");
    assert!(took < PAGE_WAITS, "the page had given up: {took:?}");
    assert_eq!(
        conf(&app2).room_manager.connection_ids(&oid_of(&room_id)),
        [conn]
    );
}
