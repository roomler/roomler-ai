// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5580 — a device's first join ends with a node, an address and a name of its own,
//! however many devices of the same machine name join beside it, and a join that ends
//! without a node is answered.
//!
//! A join reads its device's row once more after it wrote the node. When that read fails, a
//! device keeps the node it had, and one that is removed meanwhile has none in the end.
//!
//! Every device here is called the same: [`enroll`] gives each one the same machine name.
//! Two devices that a person renames to one name at the same moment are the last cell.

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::{mongo_stall::MongoStall, seed::SeededTenant, test_app::TestApp};
use crate::retired_key_tests::set_mode;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bson::{Bson, Document, doc, oid::ObjectId};
use futures::{SinkExt, StreamExt, future::join_all};
use roomler_ai_config::Settings;
use roomler_ai_remote_control::models::{NodeRef, OverlayNetwork, OverlayNode, overlay_ip};
use roomler_ai_services::dao::overlay_node::NewOverlayNode;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The label of the machine name that every device here has.
const NAME: &str = "presence-test-box";
/// How long a device waits for the answer to its join.
const WAIT: Duration = Duration::from_secs(20);

/// Every device and every account of a cell here comes from one address.
fn many_from_one_address(settings: &mut Settings) {
    let app = &mut settings.app;
    app.rate_limit_per_sec = 1_000;
    app.rate_limit_burst = 10_000;
    app.auth_rate_limit_per_min = 10_000;
    app.auth_rate_limit_burst = 10_000;
}

/// A server whose commands to the database a cell can hold, or lose.
async fn on_a_database_that_waits() -> (TestApp, MongoStall) {
    let mut stall = None;
    let app = TestApp::spawn_with_settings(|s| {
        let forwarder = MongoStall::start(&s.database.url);
        s.database.url = forwarder.url_for(&s.database.url);
        stall = Some(forwarder);
        many_from_one_address(s);
    })
    .await;
    (app, stall.expect("the forwarder"))
}

/// One device, connected, and not in the network yet.
struct Device {
    agent: ObjectId,
    machine: String,
    key: String,
    ws: Ws,
}

impl Device {
    async fn new(app: &TestApp, org: &SeededTenant, seed: u8) -> Self {
        let machine = format!("first-join-{seed}");
        let (agent, token) = enroll(app, org, &machine).await;
        Self {
            agent: ObjectId::parse_str(&agent).unwrap(),
            machine,
            key: BASE64.encode([seed; 32]),
            ws: connect_agent(app, &token).await,
        }
    }

    async fn asks_to_join(&mut self) {
        let join = json!({
            "t": "rc:overlay.join", "wg_public_key": self.key, "mtu": 1280,
            "endpoints": [], "supports_join_refusal": true,
        });
        let join = Message::Text(join.to_string().into());
        self.ws.send(join).await.expect("send");
    }

    /// The network's list or the refusal, whichever comes, with the device's own name and
    /// address beside its kind. `None`: neither came.
    async fn is_answered(&mut self) -> Option<Value> {
        let until = Instant::now() + WAIT;
        while let Ok(Some(Ok(message))) = timeout_at(until, self.ws.next()).await {
            let Message::Text(text) = message else {
                continue;
            };
            let mut message: Value = serde_json::from_str(&text).expect("JSON");
            let kind = message["t"].as_str().unwrap_or_default();
            if ["rc:overlay.netmap", "rc:overlay.join_refused"].contains(&kind) {
                message["self_name"] = message["network"]["self_name"].clone();
                return Some(message);
            }
        }
        None
    }

    async fn joins(&mut self) -> Value {
        self.asks_to_join().await;
        self.is_answered().await.expect("an answer to the join")
    }

    /// Whether anything that comes within two seconds names a node to drop.
    async fn is_told_to_drop_anybody(&mut self) -> bool {
        let until = Instant::now() + Duration::from_secs(2);
        while let Ok(Some(Ok(message))) = timeout_at(until, self.ws.next()).await {
            let Message::Text(text) = message else {
                continue;
            };
            let message: Value = serde_json::from_str(&text).expect("JSON");
            if message["removes"].as_array().is_some_and(|r| !r.is_empty()) {
                return true;
            }
        }
        false
    }
}

fn org_id(org: &SeededTenant) -> ObjectId {
    ObjectId::parse_str(&org.tenant_id).unwrap()
}

async fn network(app: &TestApp, org: &SeededTenant) -> OverlayNetwork {
    let networks = &app.state.network().overlay_networks;
    networks.get_or_create(org_id(org)).await.unwrap()
}

async fn nodes(app: &TestApp, org: &SeededTenant) -> Vec<OverlayNode> {
    let id = network(app, org).await.id.unwrap();
    let nodes = &app.state.network().overlay_nodes;
    nodes.list_active_in_network(org_id(org), id).await.unwrap()
}

/// The address of `ordinal` in the org's network.
async fn address(app: &TestApp, org: &SeededTenant, ordinal: u32) -> String {
    overlay_ip(&network(app, org).await.cidr, ordinal).expect("an address")
}

/// A live node of `machine`, written beside the server's joins.
async fn a_node(app: &TestApp, org: &SeededTenant, machine: &str, name: &str, ordinal: u32) {
    let node = NewOverlayNode {
        tenant_id: org_id(org),
        node_ref: NodeRef::Agent {
            agent_id: ObjectId::new(),
        },
        network_id: network(app, org).await.id.unwrap(),
        machine_id: machine.to_string(),
        name: name.to_string(),
        overlay_ip: address(app, org, ordinal).await,
        wg_public_key: format!("key of {machine}"),
        key_epoch: 0,
        endpoints: vec![],
        supports_quic: false,
        supports_relay_single: false,
        supports_derp: false,
        supports_forced_derp: false,
        supports_server_relay_strategy: false,
        supports_derp_floor: false,
        supports_overlay_echo: false,
        supports_org_relay: false,
        advertised_routes: vec![],
        route_offer_withheld: None,
        exit_serves_v6: None,
    };
    let nodes = &app.state.network().overlay_nodes;
    nodes.create(node).await.expect("the other node");
}

/// The server has come to `n` commands that are held.
async fn come_to_it(stall: &MongoStall, n: u64) {
    timeout(WAIT, async {
        while stall.waiting() < n {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the held commands");
}

/// Everyone was sent a list, has a node, a name and an address of its own, and no address
/// besides was used up. Answers the names.
async fn each_has_a_place(
    app: &TestApp,
    org: &SeededTenant,
    answers: &[Option<Value>],
) -> BTreeSet<String> {
    let all = answers.len();
    let rows = nodes(app, org).await;
    let network = network(app, org).await;
    let names: BTreeSet<String> = rows.iter().map(|n| n.name.clone()).collect();
    let addresses: BTreeSet<&str> = rows.iter().map(|n| n.overlay_ip.as_str()).collect();
    let of_kind = |kind: &str| {
        let is = |a: &&Option<Value>| a.as_ref().is_some_and(|a| a["t"] == kind);
        answers.iter().filter(is).count()
    };
    let reading = format!(
        "{all} devices: {} lists, {} refusals, {} without an answer; {} nodes, {} names, \
         {} addresses, {} addresses used up",
        of_kind("rc:overlay.netmap"),
        of_kind("rc:overlay.join_refused"),
        answers.iter().filter(|a| a.is_none()).count(),
        rows.len(),
        names.len(),
        addresses.len(),
        network.next_host - 1,
    );
    println!("READING {reading}; {names:?}");
    assert_eq!(of_kind("rc:overlay.netmap"), all, "{reading}");
    let counts = [rows.len(), names.len(), addresses.len()];
    assert_eq!(counts, [all; 3], "{reading}");
    assert_eq!(network.next_host as usize - 1, all, "{reading}");
    assert!(network.free_hosts.is_empty(), "{:?}", network.free_hosts);
    // What a device was told is what its row says.
    let told = |field: &str| -> BTreeSet<String> {
        let one = |a: &Option<Value>| a.as_ref().unwrap()[field].as_str().unwrap().to_string();
        answers.iter().map(one).collect()
    };
    assert_eq!(told("self_name"), names);
    assert!(told("self_ip").iter().map(String::as_str).eq(addresses));
    names
}

/// The issue's own case. How the joins mix is left to chance here.
#[tokio::test]
async fn fifty_devices_of_one_name_that_join_at_once_each_have_a_place() {
    let app = TestApp::spawn_with_settings(many_from_one_address).await;
    let org = app.seed_tenant("first-join-fifty").await;
    app.set_plan(&org.tenant_id, "business").await;
    let mut devices = Vec::new();
    for seed in 1..=50 {
        devices.push(Device::new(&app, &org, seed).await);
    }
    for device in &mut devices {
        device.asks_to_join().await;
    }
    let answers = join_all(devices.iter_mut().map(Device::is_answered)).await;
    let names = each_has_a_place(&app, &org, &answers).await;
    assert!(names.contains(NAME), "one of them has the plain name");
    for name in &names {
        let number = name
            .strip_prefix(NAME)
            .expect("the machine's name in front");
        let label = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        assert!(number.chars().all(label) && name.len() <= 63, "{name}");
    }
}

/// Both devices have been told the same free name before either of them has it.
#[tokio::test]
async fn two_devices_told_one_name_each_have_a_place_in_twenty_networks() {
    let (app, stall) = on_a_database_that_waits().await;
    for round in 1..=20 {
        let org = app.seed_tenant(&format!("first-join-two-{round}")).await;
        let mut a = Device::new(&app, &org, 1).await;
        let mut b = Device::new(&app, &org, 2).await;
        stall.hold("insert", "overlay_nodes");
        a.asks_to_join().await;
        b.asks_to_join().await;
        come_to_it(&stall, 2).await;
        stall.release();
        let answers = [a.is_answered().await, b.is_answered().await];
        let names = each_has_a_place(&app, &org, &answers).await;
        // The one that lost it has its own ordinal behind it.
        let lost = nodes(&app, &org).await;
        let lost = lost.iter().find(|n| n.name != NAME).expect("another name");
        let is_its_own = async |ordinal: u32| {
            lost.name == format!("{NAME}-{ordinal}")
                && lost.overlay_ip == address(&app, &org, ordinal).await
        };
        assert!(is_its_own(1).await || is_its_own(2).await, "{names:?}");
    }
}

/// Others take the free name, the one with the device's ordinal and the one after that. It
/// ends with a name nobody else has, and with the address it was given first.
#[tokio::test]
async fn a_device_whose_names_go_to_others_keeps_its_address_and_ends_with_a_name() {
    let (app, stall) = on_a_database_that_waits().await;
    let org = app.seed_tenant("first-join-names").await;
    let mut device = Device::new(&app, &org, 1).await;
    stall.hold_next_where("insert", "overlay_nodes", doc! {});
    device.asks_to_join().await;
    come_to_it(&stall, 1).await;
    for (name, ordinal) in [("", 101), ("-1", 102), ("-n1", 103)] {
        let another = format!("another-{ordinal}");
        a_node(&app, &org, &another, &format!("{NAME}{name}"), ordinal).await;
    }
    stall.release();

    let answer = device.is_answered().await.expect("an answer to the join");
    assert_eq!(answer["t"], "rc:overlay.netmap", "{answer}");
    let name = answer["self_name"].as_str().unwrap();
    assert!(name.starts_with(&format!("{NAME}-1-")), "{name}");
    assert_eq!(answer["self_ip"], json!(address(&app, &org, 1).await));
    assert_eq!(network(&app, &org).await.next_host, 2, "one address");
}

/// A write that is refused for the address costs the address alone: the device has the next
/// one, and the name it asked for.
#[tokio::test]
async fn a_device_whose_address_is_taken_keeps_its_name() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("first-join-address").await;
    let mut device = Device::new(&app, &org, 1).await;
    a_node(&app, &org, "another", "another", 1).await;

    let answer = device.joins().await;
    assert_eq!(answer["t"], "rc:overlay.netmap", "{answer}");
    assert_eq!(answer["self_ip"], json!(address(&app, &org, 2).await));
    assert_eq!(answer["self_name"], NAME);
}

/// The tries are used up: the device is told, and its next join goes on from there.
#[tokio::test]
async fn a_device_that_finds_every_address_taken_is_told() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("first-join-addresses").await;
    let mut device = Device::new(&app, &org, 1).await;
    for i in 1..=6 {
        let another = format!("another-{i}");
        a_node(&app, &org, &another, &another, i).await;
    }
    is_a_retryable_refusal(&device.joins().await);
    let answer = device.joins().await;
    assert_eq!(answer["self_ip"], json!(address(&app, &org, 7).await));
    assert_eq!(answer["self_name"], NAME);
}

/// Two joins of one device: the other one writes the node first. This one takes that node,
/// as every later join does.
#[tokio::test]
async fn a_device_whose_other_join_was_first_has_that_node() {
    let (app, stall) = on_a_database_that_waits().await;
    let org = app.seed_tenant("first-join-twice").await;
    let mut device = Device::new(&app, &org, 1).await;
    stall.hold_next_where("insert", "overlay_nodes", doc! {});
    device.asks_to_join().await;
    come_to_it(&stall, 1).await;
    a_node(&app, &org, &device.machine, "of-the-other-join", 100).await;
    stall.release();

    let answer = device.is_answered().await.expect("an answer to the join");
    assert_eq!(answer["t"], "rc:overlay.netmap", "{answer}");
    assert_eq!(answer["self_ip"], json!(address(&app, &org, 100).await));
    assert_eq!(answer["self_name"], "of-the-other-join");
    let rows = nodes(&app, &org).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].wg_public_key, device.key, "this join's key");
}

/// Two nodes from before nodes had names come back at the same moment.
#[tokio::test]
async fn two_nodes_without_a_name_that_come_back_at_once_each_have_one() {
    let (app, stall) = on_a_database_that_waits().await;
    let org = app.seed_tenant("first-join-nameless").await;
    let mut a = Device::new(&app, &org, 1).await;
    let mut b = Device::new(&app, &org, 2).await;
    a_node(&app, &org, &a.machine, "", 11).await;
    a_node(&app, &org, &b.machine, "", 12).await;
    stall.hold("findAndModify", "overlay_nodes");
    a.asks_to_join().await;
    b.asks_to_join().await;
    come_to_it(&stall, 2).await;
    stall.release();

    let answers = [a.is_answered().await, b.is_answered().await];
    let answers = answers.map(|a| a.expect("an answer to the join"));
    let names = answers.each_ref().map(|a| a["self_name"].clone());
    let one_of = [
        [json!(NAME), json!(format!("{NAME}-12"))],
        [json!(format!("{NAME}-11")), json!(NAME)],
    ];
    assert!(one_of.contains(&names), "{names:?}");
}

/// A refusal for `reason`, with nothing of the database in what the device is sent: not its
/// words or codes, not a collection's name, not where it runs.
fn is_a_refusal(answer: &Value, reason: &str) {
    assert_eq!(answer["t"], "rc:overlay.join_refused", "{answer}");
    let sent = answer.to_string().to_lowercase();
    let its_words = ["mongo", "bson", "e11000", "dup key", "kind:", "labels:"];
    let its_faults = [
        "i/o error",
        "end of file",
        "invalid type",
        "server selection",
    ];
    let its_places = ["overlay_", "agents", "tenants", "127.0.0.1", "localhost"];
    for word in its_words.iter().chain(&its_faults).chain(&its_places) {
        assert!(!sent.contains(word), "{word}: {answer}");
    }
    assert!(answer["detail"].as_str().is_some_and(|d| !d.is_empty()));
    assert_eq!(answer["reason"], reason, "{answer}");
}

/// Refused for a moment's fault of the server.
fn is_a_retryable_refusal(answer: &Value) {
    is_a_refusal(answer, "store_unavailable");
}

/// Each step of a join that the database fails is answered. The next join is whole.
#[tokio::test]
async fn a_join_that_the_database_fails_is_answered() {
    let (app, stall) = on_a_database_that_waits().await;
    let org = app.seed_tenant("first-join-fails").await;
    let mut device = Device::new(&app, &org, 1).await;
    let (agent, tenant) = (device.agent, org_id(&org));
    // What the server reads of a device that has just connected is over.
    sleep(Duration::from_secs(1)).await;
    // The driver asks a second time for a read, and not for a write.
    let read = |collection: &'static str, filter: Document| ("find", collection, filter, 2);
    // The org's first join of all, which writes the network.
    let without_a_network = vec![
        read("agents", doc! { "_id": agent }),
        read("overlay_networks", doc! { "tenant_id": tenant }),
        ("insert", "overlay_networks", doc! {}, 1),
    ];
    let in_the_network = vec![
        read("overlay_nodes", doc! { "wg_public_key": &device.key }),
        read(
            "overlay_nodes",
            doc! { "retired_keys.public_key": &device.key },
        ),
        read("overlay_nodes", doc! { "machine_id": &device.machine }),
        ("insert", "overlay_nodes", doc! {}, 1),
        // The look at the device's row after the write.
        read("agents", doc! { "_id": agent, "tenant_id": tenant }),
    ];
    for steps in [without_a_network, in_the_network] {
        for (command, collection, filter, times) in steps {
            let step = format!("{command} {collection} {filter}");
            println!("STEP {step}");
            for _ in 0..times {
                stall.lose_request_where(command, collection, filter.clone());
            }
            device.asks_to_join().await;
            let answer = device.is_answered().await;
            assert!(stall.lost_all(), "{step}: the server did not come to it");
            is_a_retryable_refusal(&answer.unwrap_or_else(|| panic!("{step}: no answer")));
            let rows = app.db.collection::<Document>("overlay_nodes");
            let live = doc! { "tenant_id": tenant, "deleted_at": null };
            let live = rows.count_documents(live).await.unwrap();
            assert_eq!(live, 0, "{step}: no node");
        }
        // The check for a retired key is one of the steps only where the org has it on. This
        // writes the network too.
        set_mode(&app, &org, "enforce").await;
    }
    assert_eq!(device.joins().await["t"], "rc:overlay.netmap");
    // A later join, which writes the node it has.
    stall.lose_request("findAndModify", "overlay_nodes");
    is_a_retryable_refusal(&device.joins().await);
    assert!(stall.lost_all());
    assert_eq!(device.joins().await["t"], "rc:overlay.netmap");
}

/// The join's look at the device's row behind its write fails. The driver asks a second time
/// for a read.
fn loses_the_look_at(stall: &MongoStall, device: &Device, org: &SeededTenant) {
    let row = doc! { "_id": device.agent, "tenant_id": org_id(org) };
    for _ in 0..2 {
        stall.lose_request_where("find", "agents", row.clone());
    }
}

/// A device that has a node joins again, and the look at its row fails. It keeps the node,
/// with its address and with what an admin gave it; its peer is not told to drop it; and its
/// next join has it.
#[tokio::test]
async fn a_later_join_that_cannot_read_its_device_keeps_the_node() {
    let (app, stall) = on_a_database_that_waits().await;
    let org = app.seed_tenant("first-join-keeps").await;
    let mut device = Device::new(&app, &org, 1).await;
    let mut peer = Device::new(&app, &org, 2).await;
    let first = device.joins().await;
    assert_eq!(first["t"], "rc:overlay.netmap");
    assert_eq!(peer.joins().await["t"], "rc:overlay.netmap");
    let rows = app.db.collection::<Document>("overlay_nodes");
    let its_own = doc! { "node_ref.id": device.agent };
    let given = doc! { "approved_routes": ["192.0.2.0/24"], "is_exit_node": true };
    let done = rows.update_one(its_own.clone(), doc! { "$set": given });
    assert_eq!(done.await.unwrap().matched_count, 1);
    let before = rows.find_one(its_own.clone()).await.unwrap().unwrap();
    // What the server reads of a device that has just connected is over.
    sleep(Duration::from_secs(1)).await;

    loses_the_look_at(&stall, &device, &org);
    is_a_retryable_refusal(&device.joins().await);
    assert!(stall.lost_all());
    let after = rows.find_one(its_own.clone()).await.unwrap().unwrap();
    let kept = [
        "_id",
        "overlay_ip",
        "name",
        "approved_routes",
        "is_exit_node",
        "deleted_at",
    ];
    for field in kept {
        assert_eq!(after.get(field), before.get(field), "{field}");
    }
    let network = network(&app, &org).await;
    assert!(network.free_hosts.is_empty(), "{:?}", network.free_hosts);
    assert!(!peer.is_told_to_drop_anybody().await);

    let again = device.joins().await;
    assert_eq!(again["t"], "rc:overlay.netmap", "{again}");
    assert_eq!(again["self_ip"], first["self_ip"]);
    assert_eq!(rows.count_documents(its_own).await.unwrap(), 1);
}

/// The look succeeds and says that the device's row is removed, or is gone: a node that the
/// device had goes back all the same, and nothing is sent.
#[tokio::test]
async fn a_later_join_of_a_device_that_is_gone_gives_the_node_back() {
    let (app, stall) = on_a_database_that_waits().await;
    let agents = app.db.collection::<Document>("agents");
    for (org, removed) in [("first-join-removed", true), ("first-join-gone", false)] {
        let org = app.seed_tenant(org).await;
        let mut device = Device::new(&app, &org, 1).await;
        assert_eq!(device.joins().await["t"], "rc:overlay.netmap");
        sleep(Duration::from_secs(1)).await;
        let row = doc! { "_id": device.agent, "tenant_id": org_id(&org) };
        stall.hold_next_where("find", "agents", row.clone());
        device.asks_to_join().await;
        come_to_it(&stall, 1).await;
        // The row alone: the removal's own two looks for a node are not here.
        if removed {
            let now = doc! { "$set": { "deleted_at": bson::DateTime::now() } };
            agents.update_one(row, now).await.unwrap();
        } else {
            agents.delete_one(row).await.unwrap();
        }
        stall.release();
        has_no_node(&app, &device).await;
        // The address comes behind the node.
        timeout(WAIT, async {
            while network(&app, &org).await.free_hosts != [1] {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the address is free again");
    }
}

/// Where a join is, while its device is removed.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Crossed {
    /// It found the device's node, and is about to write it.
    BeforeItsWrite,
    /// It wrote the node, and is about to look at the device's row.
    BehindItsWrite,
    /// As the first, with a node that another device of the same machine has.
    AtTheNodeOfAnother,
    /// As the first, and another device of the same machine takes the node before the
    /// removal, which leaves it alone for that.
    AtANodeThatGoesToAnother,
}

/// A device is removed, wholly, while a join of its own is under way, and then the join's look
/// at the device's row fails. In whichever order they cross, the removed device has no node.
#[tokio::test]
async fn a_removed_device_has_no_node_when_its_join_cannot_read_it() {
    use Crossed::*;
    let (app, stall) = on_a_database_that_waits().await;
    let rows = app.db.collection::<Document>("overlay_nodes");
    for (i, crossed) in [
        BeforeItsWrite,
        BehindItsWrite,
        AtTheNodeOfAnother,
        AtANodeThatGoesToAnother,
    ]
    .into_iter()
    .enumerate()
    {
        println!("STEP {crossed:?}");
        let org = app.seed_tenant(&format!("first-join-crossed-{i}")).await;
        let mut device = Device::new(&app, &org, 1).await;
        if crossed == AtTheNodeOfAnother {
            a_node(&app, &org, &device.machine, "of-another", 100).await;
        } else {
            assert_eq!(device.joins().await["t"], "rc:overlay.netmap");
        }
        sleep(Duration::from_secs(1)).await;
        if crossed == BehindItsWrite {
            let row = doc! { "_id": device.agent, "tenant_id": org_id(&org) };
            stall.hold_next_where("find", "agents", row);
        } else {
            stall.hold_next_where("findAndModify", "overlay_nodes", doc! {});
        }
        device.asks_to_join().await;
        come_to_it(&stall, 1).await;
        if crossed == AtANodeThatGoesToAnother {
            let another = NodeRef::TunnelClient {
                tunnel_client_id: ObjectId::new(),
            };
            let another = doc! { "$set": { "node_ref": bson::to_bson(&another).unwrap() } };
            let done = rows.update_one(doc! { "node_ref.id": device.agent }, another);
            assert_eq!(done.await.unwrap().matched_count, 1);
        }

        let path = format!("/api/tenant/{}/agent/{}", org.tenant_id, device.agent);
        let removed = app.auth_delete(&path, &org.admin.access_token);
        assert_eq!(removed.send().await.unwrap().status().as_u16(), 200);
        loses_the_look_at(&stall, &device, &org);
        stall.release();

        // The join wrote its node, if it writes one, before that look.
        timeout(WAIT, async {
            while !stall.lost_all() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the join's look at the device's row");
        has_no_node(&app, &device).await;
    }
}

/// The device ends without a live node.
async fn has_no_node(app: &TestApp, device: &Device) {
    let rows = app.db.collection::<Document>("overlay_nodes");
    let its_own = doc! { "node_ref.id": device.agent, "deleted_at": null };
    let until = Instant::now() + Duration::from_secs(5);
    while rows.count_documents(its_own.clone()).await.unwrap() > 0 {
        assert!(Instant::now() < until, "a removed device has a live node");
        sleep(Duration::from_millis(20)).await;
    }
}

/// A network whose row does not decode is one that no other try can use.
#[tokio::test]
async fn a_device_of_a_network_with_a_broken_record_is_told() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("first-join-broken").await;
    let mut device = Device::new(&app, &org, 1).await;
    let whole = network(&app, &org).await;
    let has_the_cidr = async |cidr: Bson| {
        let rows = app.db.collection::<Document>("overlay_networks");
        let cidr = doc! { "$set": { "cidr": cidr } };
        let done = rows
            .update_one(doc! { "_id": whole.id.unwrap() }, cidr)
            .await;
        assert_eq!(done.unwrap().matched_count, 1);
    };
    has_the_cidr(Bson::Int32(7)).await;
    is_a_refusal(&device.joins().await, "network_unavailable");
    has_the_cidr(Bson::String(whole.cidr.clone())).await;
    assert_eq!(device.joins().await["t"], "rc:overlay.netmap");
}

/// The free name of a rename can go to another device as well. Each of the two then has the
/// label its rename was answered with.
#[tokio::test]
async fn two_devices_renamed_to_one_name_at_once_each_have_a_label() {
    let (app, stall) = on_a_database_that_waits().await;
    let org = app.seed_tenant("first-join-renamed").await;
    let mut a = Device::new(&app, &org, 1).await;
    let mut b = Device::new(&app, &org, 2).await;
    for device in [&mut a, &mut b] {
        assert_eq!(device.joins().await["t"], "rc:overlay.netmap");
    }
    stall.hold("update", "overlay_nodes");
    let renamed = async |device: &Device| -> Value {
        let path = format!("/api/tenant/{}/agent/{}", org.tenant_id, device.agent);
        let put = app.auth_put(&path, &org.admin.access_token);
        let answer = put.json(&json!({ "name": "One Name" })).send().await;
        answer.unwrap().json().await.unwrap()
    };
    let both_told = async {
        come_to_it(&stall, 2).await;
        stall.release();
    };
    let (a, b, ()) = tokio::join!(renamed(&a), renamed(&b), both_told);

    println!("READING {} {}", a["dns_name"], b["dns_name"]);
    let mut labels = BTreeSet::new();
    for answer in [&a, &b] {
        assert_eq!(answer["dns_renamed"], true, "one kept its old label");
        labels.insert(answer["dns_name"].as_str().unwrap().to_string());
    }
    assert!(
        labels.contains("one-name") && labels.len() == 2,
        "{labels:?}"
    );
    let rows = nodes(&app, &org).await;
    let rows: BTreeSet<String> = rows.into_iter().map(|n| n.name).collect();
    assert_eq!(rows, labels);
}
