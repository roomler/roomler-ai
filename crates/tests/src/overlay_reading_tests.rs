// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! What one change in an overlay network costs the database. A join and a change of address
//! are told to every other device, and each of those messages is shaped for the device that
//! gets it. The database is asked for the whole network at once, so that the number of
//! queries does not grow with the number of devices.

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::{mongo_stall::MongoStall, seed::SeededTenant, test_app::TestApp};
use crate::overlay_fan_log_tests::offline_nodes;
use crate::session_media_plan_tests::Logged;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use bson::{DateTime, Document, doc, oid::ObjectId};
use futures::{SinkExt, StreamExt};
use roomler_ai_mod_network::network_view::NetworkView;
use roomler_ai_remote_control::models::NodeRef;
use roomler_ai_services::dao::network_reads::Unread;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;

pub(crate) type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(crate) async fn on_a_counted_database() -> (TestApp, MongoStall) {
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
pub(crate) async fn enforces(app: &TestApp, org: &SeededTenant, sources: Value) {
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

pub(crate) async fn join(ws: &mut Ws, seed: u8) {
    let join = json!({
        "t": "rc:overlay.join", "wg_public_key": B64.encode([seed; 32]), "mtu": 1280,
        "endpoints": [format!("192.0.2.{seed}:51820")],
        // So that a change of its own row brings it its peers' rows back.
        "supports_server_relay_strategy": true,
    });
    send(ws, join).await;
}

pub(crate) async fn says_an_address(ws: &mut Ws, address: &str) {
    send(
        ws,
        json!({ "t": "rc:overlay.srflx", "candidates": [address] }),
    )
    .await;
}

/// What the socket brings about the network until it is quiet for a second.
pub(crate) async fn brings(ws: &mut Ws) -> Vec<Value> {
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

/// An org of 200 devices in which one says a new address every 30 ms: another one hears of
/// each of them, or of a later one, within half a second. The best of three tries counts, for
/// a runner that has other things to do.
#[tokio::test]
async fn a_change_in_a_large_busy_network_is_told_within_half_a_second() {
    const CHANGES: usize = 30;
    let app = TestApp::spawn_with_settings(|s| {
        s.app.rate_limit_per_sec = 10_000;
        s.app.rate_limit_burst = 100_000;
        s.app.auth_rate_limit_per_min = 100_000;
        s.app.auth_rate_limit_burst = 100_000;
    })
    .await;
    let org = app.seed_tenant("reading-large").await;
    app.set_plan(&org.tenant_id, "business").await;
    let mut sockets = Vec::new();
    for seed in [1u8, 2] {
        let (_, token) = enroll(&app, &org, &format!("reading-large-{seed}")).await;
        let mut ws = connect_agent(&app, &token).await;
        join(&mut ws, seed).await;
        brings(&mut ws).await;
        sockets.push(ws);
    }
    let own = &org.admin.id;
    enforces(&app, &org, json!([{ "kind": "user_id", "id": own }])).await;
    offline_nodes(&app, &org, "reading-large", 0..198).await;
    let [a, b] = &mut sockets[..] else {
        unreachable!()
    };
    let mut best = Duration::MAX;
    for round in 0..3 {
        brings(a).await;
        let port = |i: usize| 42_000 + round * CHANGES + i;
        let said = async {
            let mut said = Vec::new();
            for i in 0..CHANGES {
                said.push(Instant::now());
                says_an_address(b, &format!("198.51.100.7:{}", port(i))).await;
                sleep(Duration::from_millis(30)).await;
            }
            said
        };
        let heard = async {
            let mut heard = Vec::new();
            while heard.len() < CHANGES {
                let next = timeout(Duration::from_secs(20), a.next());
                let Ok(Some(Ok(Message::Text(text)))) = next.await else {
                    continue;
                };
                let v: Value = serde_json::from_str(&text).unwrap();
                let row = &v["upserts"][0]["srflx_endpoints"][0];
                let Some(last) = row.as_str().and_then(|a| a.rsplit_once(':')) else {
                    continue;
                };
                let last: usize = last.1.parse().unwrap();
                while heard.len() < CHANGES && port(heard.len()) <= last {
                    heard.push(Instant::now());
                }
            }
            heard
        };
        let (said, heard) = tokio::join!(said, heard);
        let took = said.iter().zip(&heard).map(|(said, heard)| *heard - *said);
        best = best.min(took.max().unwrap());
    }
    eprintln!("READING-RESULT 200 devices, a change every 30 ms: the slowest took {best:?}");
    assert!(best < Duration::from_millis(500), "{best:?}");
}

/// While the ACL is on, a network that could not be read whole is told to nobody: with no
/// owner known, a rule that names one would match no device, and every peer would go. The
/// server reads it again by itself, and tells then what it could not.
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
    let mut told = Vec::new();
    for _ in 0..5 {
        told.append(&mut brings(a).await);
    }
    assert!(stall.lost_all(), "the two readings were lost");
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0]["removes"], json!([]));
    assert_eq!(
        told[0]["upserts"][0]["srflx_endpoints"],
        json!(["198.51.100.3:41641"])
    );
}

/// A row that the whole network depends on, and that this server does not know: nobody is told
/// anything from what else there is. The alert names the collection and the row, a device that
/// asks for its list learns neither, and when the row is whole again the devices are told by
/// themselves.
#[tokio::test]
async fn a_row_that_everything_depends_on_is_named_and_waited_for() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("reading-odd").await;
    enforces(&app, &org, json!([{ "kind": "all_nodes" }])).await;
    let mut sockets = Vec::new();
    let mut tokens = Vec::new();
    for seed in [1u8, 2] {
        let (_, token) = enroll(&app, &org, &format!("reading-odd-{seed}")).await;
        let mut ws = connect_agent(&app, &token).await;
        join(&mut ws, seed).await;
        brings(&mut ws).await;
        sockets.push(ws);
        tokens.push(token);
    }
    let [a, b] = &mut sockets[..] else {
        unreachable!()
    };
    brings(a).await;
    let tenant = ObjectId::parse_str(&org.tenant_id).unwrap();
    let state = app.state.network();
    let row = async |name: &str| {
        let of = doc! { "tenant_id": tenant };
        let rows = app.db.collection::<Document>(name);
        rows.find_one(of).await.unwrap().expect("the row")
    };
    let set = async |name: &str, row: &Document, to: Document| {
        let rows = app.db.collection::<Document>(name);
        let of = doc! { "_id": row.get_object_id("_id").unwrap() };
        rows.replace_one(of, to).await.unwrap();
    };
    let network = row("overlay_networks").await.get_object_id("_id").unwrap();
    for (name, field) in [
        ("overlay_networks", "acl_mode"),
        ("overlay_nodes", "overlay_ip"),
    ] {
        let whole = row(name).await;
        let mut odd = whole.clone();
        odd.insert(field, 7);
        set(name, &whole, odd).await;
        let read = NetworkView::read(state, tenant, network, false).await;
        let id = whole.get_object_id("_id").unwrap();
        assert!(
            matches!(&read, Err(Unread::OddRow { collection, row, .. })
                if collection == name && *row == Some(id)),
            "{name}: {:?}",
            read.err()
        );
        set(name, &whole, whole.clone()).await;
        let read = NetworkView::read(state, tenant, network, false).await;
        assert!(read.is_ok(), "{name}: {:?}", read.err());
    }

    // The row of a third device, which is not here.
    let away = offline_nodes(&app, &org, "reading-odd", 0..1).await;
    let away = doc! { "_id": away[0].id.unwrap() };
    let nodes = app.db.collection::<Document>("overlay_nodes");
    let whole = nodes.find_one(away).await.unwrap().expect("its row");
    let logged = Logged::default();
    let _log = logged.install_debug();
    let mut odd = whole.clone();
    odd.insert("overlay_ip", 7);
    set("overlay_nodes", &whole, odd).await;
    says_an_address(b, "198.51.100.6:41641").await;
    let told = brings(a).await;
    assert!(told.is_empty(), "{told:?}");
    let alerts = |name: &str| -> Vec<String> {
        let text = logged.text();
        let lines = text.lines().filter(|l| l.contains(&format!("\"{name}\"")));
        lines.map(str::to_string).collect()
    };
    let not_told = alerts("overlay_not_told");
    let id = whole.get_object_id("_id").unwrap().to_hex();
    assert_eq!(not_told.len(), 1, "{not_told:?}");
    assert!(
        not_told[0].contains("overlay_nodes") && not_told[0].contains(&id),
        "{not_told:?}"
    );

    let read = NetworkView::read(state, tenant, network, false).await;
    let Err(Unread::OddRow { why, .. }) = read else {
        panic!("the row was read")
    };
    let list = app.auth_get("/api/agent/self/devices", &tokens[0]);
    let answer = list.send().await.unwrap();
    assert_eq!(answer.status().as_u16(), 500);
    let body = answer.text().await.unwrap();
    for detail in ["overlay_nodes", &id, &why] {
        assert!(!body.contains(detail), "{detail} in {body}");
    }
    let text = logged.text();
    let mut lines = text.lines();
    assert!(
        lines.any(|l| l.contains("could not be read for a caller") && l.contains(&id)),
        "the log has it"
    );

    set("overlay_nodes", &whole, whole.clone()).await;
    let mut told = Vec::new();
    for _ in 0..10 {
        told.append(&mut brings(a).await);
    }
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        told[0]["upserts"][0]["srflx_endpoints"],
        json!(["198.51.100.6:41641"])
    );
    assert_eq!(alerts("overlay_told_again").len(), 1);
}

/// A row behind a device that is not in a form this server knows (a newer server may have
/// written it) is that one device's affair: with the ACL on, it matches the rules for every
/// device and no other, and what the others are told stays whole. One row of each kind.
#[tokio::test]
async fn a_row_that_cannot_be_read_is_the_affair_of_its_own_device() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("reading-row").await;
    let id = |hex: &str| ObjectId::parse_str(hex).unwrap();
    let (tenant, admin, member) = (id(&org.tenant_id), id(&org.admin.id), id(&org.member.id));
    let rows = |name: &str| app.db.collection::<Document>(name);
    let change = async |name: &str, of: Document, to: Document| {
        let done = rows(name)
            .update_one(of, doc! { "$set": to })
            .await
            .unwrap();
        assert_eq!(done.matched_count, 1, "{name}");
    };
    let role = ObjectId::new();
    let now = DateTime::now();
    let held = doc! {
        "_id": role, "tenant_id": tenant, "name": "reading-row", "description": null,
        "color": null, "permissions": 0_i64, "created_at": now, "updated_at": now,
    };
    rows("roles").insert_one(held).await.unwrap();
    enforces(
        &app,
        &org,
        json!([{ "kind": "user_id", "id": org.admin.id }, { "kind": "role_id", "id": role.to_hex() }]),
    )
    .await;

    // Three devices of the admin's that are here, the third with the row that breaks.
    let mut sockets = Vec::new();
    let mut agents = Vec::new();
    for seed in [1u8, 2, 3] {
        let (agent, token) = enroll(&app, &org, &format!("reading-row-{seed}")).await;
        agents.push(id(&agent));
        let mut ws = connect_agent(&app, &token).await;
        join(&mut ws, seed).await;
        brings(&mut ws).await;
        sockets.push(ws);
    }
    // A device of the member's, who has the role, and a tunnel client of the admin's.
    let more = offline_nodes(&app, &org, "reading-row", 0..2).await;
    let NodeRef::Agent {
        agent_id: of_the_member,
    } = more[0].node_ref
    else {
        unreachable!()
    };
    let (its_own, its_member) = (
        doc! { "_id": of_the_member },
        doc! { "tenant_id": tenant, "user_id": member },
    );
    change("agents", its_own, doc! { "owner_user_id": member }).await;
    change(
        "tenant_members",
        its_member.clone(),
        doc! { "role_ids": [role] },
    )
    .await;
    let client = ObjectId::new();
    let row = doc! { "_id": client, "tenant_id": tenant, "owner_user_id": admin };
    rows("tunnel_clients").insert_one(row).await.unwrap();
    let as_client = NodeRef::TunnelClient {
        tunnel_client_id: client,
    };
    let as_client = doc! { "node_ref": bson::to_bson(&as_client).unwrap() };
    change(
        "overlay_nodes",
        doc! { "_id": more[1].id.unwrap() },
        as_client,
    )
    .await;

    let state = app.state.network();
    let network = more[0].network_id;
    // Which of these devices sees the first one, and which of them it sees.
    let seen = async || {
        let view = NetworkView::read(state, tenant, network, false)
            .await
            .expect("a reading");
        let node = |agent: ObjectId| {
            let of = NodeRef::Agent { agent_id: agent };
            view.nodes()
                .iter()
                .find(|n| n.node_ref == of)
                .expect("its node")
        };
        let first = node(agents[0]);
        let member_s = view.node(more[0].id.unwrap()).unwrap();
        let client_s = view.node(more[1].id.unwrap()).unwrap();
        [node(agents[1]), node(agents[2]), member_s, client_s].map(|n| {
            let sees = view.row(n, first, true).is_some();
            (sees, view.row(first, n, true).is_some())
        })
    };
    assert_eq!(seen().await, [(true, true); 4], "every row can be read");

    let broken = doc! { "_id": agents[2] };
    change(
        "agents",
        broken,
        doc! { "owner_user_id": "of a newer form" },
    )
    .await;
    change(
        "tenant_members",
        its_member,
        doc! { "role_ids": "of a newer form" },
    )
    .await;
    let broken = doc! { "_id": client };
    change("tunnel_clients", broken, doc! { "owner_user_id": 7 }).await;
    // And a role's row of which only the id can be read stays the role it is.
    change(
        "roles",
        doc! { "_id": role },
        doc! { "name": 7, "permissions": "many" },
    )
    .await;
    assert_eq!(
        seen().await,
        [(true, true), (false, true), (false, true), (false, true)],
        "who sees the first device, and whom it sees"
    );

    // The same on the wire: the second device hears of the first one's address, and the one
    // whose row broke is told that it may not see it.
    let [a, b, c] = &mut sockets[..] else {
        unreachable!()
    };
    brings(b).await;
    brings(c).await;
    says_an_address(a, "198.51.100.5:41641").await;
    let (to_b, to_c) = (brings(b).await, brings(c).await);
    assert_eq!(to_b.len(), 1, "{to_b:?}");
    assert_eq!(to_b[0]["removes"], json!([]));
    assert_eq!(
        to_b[0]["upserts"][0]["srflx_endpoints"],
        json!(["198.51.100.5:41641"])
    );
    assert_eq!(to_c.len(), 1, "{to_c:?}");
    assert_eq!(to_c[0]["upserts"], json!([]));
    assert_eq!(to_c[0]["removes"].as_array().map(Vec::len), Some(1));
}
