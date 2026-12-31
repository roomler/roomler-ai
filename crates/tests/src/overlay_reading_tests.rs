// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! What one change in an overlay network costs the database. A join and a change of address
//! are told to every other device, and each of those messages is shaped for the device that
//! gets it. The database is asked for the whole network at once, so that the number of
//! queries does not grow with the number of devices.

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::{mongo_stall::MongoStall, seed::SeededTenant, test_app::TestApp};
use crate::overlay_fan_log_tests::offline_nodes;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bson::doc;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn on_a_counted_database() -> (TestApp, MongoStall) {
    let mut stall = None;
    let app = TestApp::spawn_with_settings(|s| {
        let forwarder = MongoStall::start(&s.database.url);
        s.database.url = forwarder.url_for(&s.database.url);
        stall = Some(forwarder);
    })
    .await;
    (app, stall.expect("the forwarder"))
}

/// The org's ACL is enforced, with one rule: `sources` may reach everybody.
async fn enforces(app: &TestApp, org: &SeededTenant, sources: Value) {
    let base = format!("/api/tenant/{}/overlay-acl", org.tenant_id);
    let rule = json!({
        "name": "may reach everybody", "enabled": true, "sources": sources,
        "via": [{ "kind": "all_nodes" }], "destinations": [{ "cidr": "0.0.0.0/0" }],
    });
    let token = &org.admin.access_token;
    let made = app.auth_post(&base, token).json(&rule).send().await;
    assert_eq!(made.unwrap().status().as_u16(), 200, "the rule");
    let mode = app
        .auth_put(&format!("{base}/mode"), token)
        .json(&json!({ "mode": "enforce" }));
    assert_eq!(mode.send().await.unwrap().status().as_u16(), 200, "enforce");
}

async fn send(ws: &mut Ws, message: Value) {
    ws.send(Message::Text(message.to_string().into()))
        .await
        .expect("send");
}

async fn join(ws: &mut Ws, seed: u8) {
    let join = json!({
        "t": "rc:overlay.join", "wg_public_key": B64.encode([seed; 32]), "mtu": 1280,
        "endpoints": [format!("192.0.2.{seed}:51820")],
        // So that a change of its own row brings it its peers' rows back.
        "supports_server_relay_strategy": true,
    });
    send(ws, join).await;
}

async fn says_an_address(ws: &mut Ws, address: &str) {
    send(
        ws,
        json!({ "t": "rc:overlay.srflx", "candidates": [address] }),
    )
    .await;
}

/// What the socket brings about the network until it is quiet for a second.
async fn brings(ws: &mut Ws) -> Vec<Value> {
    let mut about = Vec::new();
    while let Ok(Some(Ok(message))) = timeout(Duration::from_secs(1), ws.next()).await {
        let Message::Text(text) = message else {
            continue;
        };
        let v: Value = serde_json::from_str(&text).expect("JSON");
        if v["t"]
            .as_str()
            .unwrap_or_default()
            .starts_with("rc:overlay.netmap")
        {
            about.push(v);
        }
    }
    about
}

/// The queries the server sends from now until it sends no more for half a second.
async fn queries(stall: &MongoStall, from: u64) -> u64 {
    let mut seen = stall.sent("find");
    loop {
        sleep(Duration::from_millis(500)).await;
        let now = stall.sent("find");
        if now == seen {
            return now - from;
        }
        seen = now;
    }
}

/// What a join and then a change of address cost with the devices that are there now.
async fn cost(app: &TestApp, stall: &MongoStall, token: &str) -> [u64; 2] {
    let mut ws = connect_agent(app, token).await;
    queries(stall, 0).await;
    let from = stall.sent("find");
    join(&mut ws, 0x21).await;
    let of_a_join = queries(stall, from).await;
    let from = stall.sent("find");
    says_an_address(&mut ws, "198.51.100.2:41641").await;
    let of_a_change = queries(stall, from).await;
    let about = brings(&mut ws).await;
    assert!(
        about.iter().any(|m| m["t"] == "rc:overlay.netmap"),
        "a list answers the join"
    );
    assert!(
        about.iter().any(|m| m["t"] == "rc:overlay.netmap_delta"),
        "the change brings the peers' rows back"
    );
    [of_a_join, of_a_change]
}

/// Eight devices more cost no query more each: the difference stays under one for each of
/// them, which leaves room for what the server asks by itself meanwhile.
async fn more_devices_cost_no_more(tag: &str, enforced: bool) {
    const MORE: usize = 8;
    let (app, stall) = on_a_counted_database().await;
    let org = app.seed_tenant(tag).await;
    app.set_plan(&org.tenant_id, "business").await;
    let (_, token) = enroll(&app, &org, &format!("{tag}-live")).await;
    if enforced {
        enforces(
            &app,
            &org,
            json!([{ "kind": "user_id", "id": org.admin.id }]),
        )
        .await;
    }
    offline_nodes(&app, &org, tag, 0..2).await;
    let few = cost(&app, &stall, &token).await;
    offline_nodes(&app, &org, tag, 2..2 + MORE).await;
    let many = cost(&app, &stall, &token).await;
    eprintln!("READING-RESULT {tag}: join and change with 2 others {few:?}, with 10 {many:?}");
    for (what, few, many) in [("join", few[0], many[0]), ("change", few[1], many[1])] {
        assert!(few > 0, "{what}: nothing was read, so nothing was counted");
        assert!(
            many < few + MORE as u64,
            "{what}: {few} queries with 2 others, {many} with {}",
            2 + MORE
        );
    }
}

#[tokio::test]
async fn a_change_costs_the_same_queries_in_a_larger_network() {
    more_devices_cost_no_more("reading-off", false).await;
}

#[tokio::test]
async fn a_change_costs_the_same_queries_in_a_larger_network_with_the_acl_on() {
    more_devices_cost_no_more("reading-acl", true).await;
}

/// While the ACL is on, a network that could not be read whole is told to nobody: with no
/// owner known, a rule that names one would match no device, and every peer would go.
#[tokio::test]
async fn a_reading_that_fails_takes_no_device_from_anybody() {
    let (app, stall) = on_a_counted_database().await;
    let org = app.seed_tenant("reading-fails").await;
    enforces(
        &app,
        &org,
        json!([{ "kind": "user_id", "id": org.admin.id }]),
    )
    .await;
    let mut sockets = Vec::new();
    for seed in [1u8, 2] {
        let (_, token) = enroll(&app, &org, &format!("reading-fails-{seed}")).await;
        let mut ws = connect_agent(&app, &token).await;
        join(&mut ws, seed).await;
        brings(&mut ws).await;
        sockets.push(ws);
    }
    let [a, b] = &mut sockets[..] else {
        unreachable!()
    };
    let nodes = app.state.network();
    let tenant = bson::oid::ObjectId::parse_str(&org.tenant_id).unwrap();
    let network = nodes.overlay_networks.get_or_create(tenant).await.unwrap();
    let nodes = nodes
        .overlay_nodes
        .list_active_in_network(tenant, network.id.unwrap())
        .await
        .unwrap();
    let agents: Vec<_> = nodes
        .iter()
        .map(|n| match &n.node_ref {
            roomler_ai_remote_control::models::NodeRef::Agent { agent_id } => *agent_id,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(agents.len(), 2);
    brings(a).await;

    // The driver asks a second time before it gives up.
    let both = doc! { "_id": { "$in": &agents } };
    for _ in 0..2 {
        stall.lose_request_where("find", "agents", both.clone());
    }
    says_an_address(b, "198.51.100.3:41641").await;
    let told = brings(a).await;
    assert!(stall.lost_all(), "the two readings were lost");
    assert!(told.is_empty(), "nothing is told: {told:?}");

    // The next change brings what the lost one would have.
    says_an_address(b, "198.51.100.4:41641").await;
    let told = brings(a).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["removes"], json!([]));
    assert_eq!(
        told[0]["upserts"][0]["srflx_endpoints"],
        json!(["198.51.100.4:41641"])
    );
}
