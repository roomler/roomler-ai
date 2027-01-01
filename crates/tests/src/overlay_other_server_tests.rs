// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5600 — what a device does is heard on every server, not only on its own.
//!
//! Two servers with one database and one Redis, and the devices of one organisation on
//! both. Each server tells the devices it holds, and until #5600 a join or a leave was
//! told by one of them alone: the devices of the other went on with the list they had,
//! for up to 20 minutes.

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::{mongo_stall::MongoStall, seed::SeededTenant, test_app::TestApp};
use crate::overlay_reading_tests::{Ws, join, says_an_address};
use bson::oid::ObjectId;
use futures::StreamExt;
use roomler_ai_remote_control::models::{AgentStatus, OverlayNode};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout_at};
use tokio_tungstenite::tungstenite::Message;

/// The bar of #5600.
const HEARD_WITHIN: Duration = Duration::from_secs(5);
const WAIT: Duration = Duration::from_secs(20);

/// Two servers, and in front of each one's database a forwarder that counts.
async fn two_servers(announce: [bool; 2]) -> ([TestApp; 2], [MongoStall; 2]) {
    let stalls = Arc::new(Mutex::new(Vec::new()));
    let (first, second) = TestApp::spawn_pair({
        let stalls = stalls.clone();
        move |s| {
            let forwarder = MongoStall::start(&s.database.url);
            s.database.url = forwarder.url_for(&s.database.url);
            // Many devices enrol from one address.
            s.app.rate_limit_per_sec = 1_000;
            s.app.rate_limit_burst = 10_000;
            let mut stalls = stalls.lock().unwrap();
            s.overlay.announce = announce[stalls.len()];
            stalls.push(forwarder);
        }
    })
    .await;
    let mut stalls = std::mem::take(&mut *stalls.lock().unwrap()).into_iter();
    let stalls = [stalls.next().unwrap(), stalls.next().unwrap()];
    // A server reads the networks of its devices once as its subscription starts
    // (`teller::spawn_catch_up`). Whoever joins before that is heard of by it.
    sleep(Duration::from_secs(2)).await;
    ([first, second], stalls)
}

/// A device, and what its server has told it about the others.
struct Device {
    org: ObjectId,
    agent: ObjectId,
    token: String,
    seed: u8,
    ws: Option<Ws>,
    /// Whether each of its peers is there, by node id.
    peers: BTreeMap<String, bool>,
}

impl Device {
    async fn enrolled(app: &TestApp, org: &SeededTenant, seed: u8) -> Self {
        let (agent, token) = enroll(app, org, &format!("other-server-{seed}")).await;
        Self {
            org: ObjectId::parse_str(&org.tenant_id).unwrap(),
            agent: ObjectId::parse_str(&agent).unwrap(),
            token,
            seed,
            ws: None,
            peers: BTreeMap::new(),
        }
    }

    /// Connect to `app` and join, and take the list that answers.
    async fn joins(&mut self, app: &TestApp) {
        let mut ws = connect_agent(app, &self.token).await;
        join(&mut ws, self.seed).await;
        self.ws = Some(ws);
        let deadline = Instant::now() + WAIT;
        while self.hears_by(deadline).await.as_deref() != Some("rc:overlay.netmap") {
            assert!(Instant::now() < deadline, "no list answers the join");
        }
    }

    /// The next message about the others, if one comes until `by`: its name.
    async fn hears_by(&mut self, by: Instant) -> Option<String> {
        loop {
            let ws = self.ws.as_mut().expect("connected");
            let message = match timeout_at(by, ws.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => text,
                Ok(Some(Ok(_))) => continue,
                Ok(other) => panic!("the connection ended: {other:?}"),
                Err(_) => return None,
            };
            let message: Value = serde_json::from_str(&message).expect("JSON");
            let name = message["t"].as_str().unwrap_or_default();
            let rows = match name {
                "rc:overlay.netmap" => {
                    self.peers.clear();
                    &message["peers"]
                }
                "rc:overlay.netmap_delta" => &message["upserts"],
                _ => continue,
            };
            for row in rows.as_array().into_iter().flatten() {
                let id = row["node_id"].as_str().expect("a node id").to_string();
                self.peers.insert(id, row["reachable"] == true);
            }
            for gone in message["removes"].as_array().into_iter().flatten() {
                self.peers.remove(gone.as_str().expect("a node id"));
            }
            return Some(name.to_string());
        }
    }

    /// Whether it has `node` as `there` within [`HEARD_WITHIN`].
    async fn has(&mut self, node: &OverlayNode, there: bool) -> bool {
        let id = node.id.unwrap().to_hex();
        let by = Instant::now() + HEARD_WITHIN;
        loop {
            if self.peers.get(&id) == Some(&there) {
                return true;
            }
            if self.hears_by(by).await.is_none() {
                return false;
            }
        }
    }

    /// Everything that comes within `long`: how many messages about the others.
    async fn hears_for(&mut self, long: Duration) -> usize {
        let by = Instant::now() + long;
        let mut heard = 0;
        while self.hears_by(by).await.is_some() {
            heard += 1;
        }
        heard
    }

    async fn node(&self, app: &TestApp) -> OverlayNode {
        let nodes = &app.state.network().overlay_nodes;
        let node = nodes.find_live_by_agent(self.org, self.agent).await;
        node.unwrap().expect("it has joined")
    }

    /// The connection ends, and its server has written that.
    async fn leaves(&mut self, app: &TestApp) {
        self.ws = None;
        let deadline = Instant::now() + WAIT;
        while self.node(app).await.status != AgentStatus::Offline {
            assert!(Instant::now() < deadline, "the leave was never written");
            sleep(Duration::from_millis(20)).await;
        }
    }
}

/// A device that is new to the organisation, one that leaves, and one that comes back.
#[tokio::test]
async fn a_join_and_a_leave_are_heard_on_the_other_server() {
    let ([one, two], _stalls) = two_servers([true, true]).await;
    let org = one.seed_tenant("heard").await;
    let mut a = Device::enrolled(&one, &org, 0x41).await;
    let mut b = Device::enrolled(&one, &org, 0x42).await;
    b.joins(&two).await;
    assert!(b.peers.is_empty());

    a.joins(&one).await;
    let node = a.node(&one).await;
    assert!(b.has(&node, true).await, "a device that joins");

    a.leaves(&one).await;
    assert!(b.has(&node, false).await, "a device that leaves");

    a.joins(&one).await;
    assert!(b.has(&node, true).await, "a device that comes back");
}

/// Its address comes after the join, and a peer cannot dial it without.
#[tokio::test]
async fn an_address_is_heard_on_the_other_server() {
    let ([one, two], _stalls) = two_servers([true, true]).await;
    let org = one.seed_tenant("heard-address").await;
    let mut a = Device::enrolled(&one, &org, 0x43).await;
    let mut b = Device::enrolled(&one, &org, 0x44).await;
    a.joins(&one).await;
    b.joins(&two).await;
    b.hears_for(Duration::from_secs(2)).await;

    says_an_address(a.ws.as_mut().unwrap(), "198.51.100.4:41641").await;
    let by = Instant::now() + HEARD_WITHIN;
    let heard = b.hears_by(by).await;
    assert_eq!(heard.as_deref(), Some("rc:overlay.netmap_delta"));
}

/// Many that come at once cost the other server a few readings, and a server that holds
/// no device of theirs none.
#[tokio::test]
async fn many_that_join_at_once_are_a_few_readings_on_the_other_server() {
    const MANY: u8 = 40;
    let ([one, two], [_first, stall]) = two_servers([true, true]).await;
    let org = one.seed_tenant("heard-many").await;
    let elsewhere = one.seed_tenant("heard-elsewhere").await;
    let mut b = Device::enrolled(&one, &org, 0xF0).await;
    b.joins(&two).await;
    let (mut many, mut others) = (Vec::new(), Vec::new());
    for seed in 1..=MANY {
        let mut device = Device::enrolled(&one, &org, seed).await;
        device.ws = Some(connect_agent(&one, &device.token).await);
        many.push(device);
    }
    for seed in 1..=3 {
        let mut device = Device::enrolled(&one, &elsewhere, 0x80 + seed).await;
        device.ws = Some(connect_agent(&one, &device.token).await);
        others.push(device);
    }
    b.hears_for(Duration::from_secs(2)).await;

    // The two servers of a cell share the sweeps and the like, whose reads count too.
    let quiet = stall.sent("find");
    sleep(HEARD_WITHIN).await;
    let quiet = stall.sent("find") - quiet;

    let before = stall.sent("find");
    for device in &mut others {
        join(device.ws.as_mut().unwrap(), device.seed).await;
    }
    sleep(HEARD_WITHIN).await;
    let of_others = stall.sent("find") - before;
    assert!(
        of_others <= quiet + 1,
        "{of_others} reads for a network that no device here is in, {quiet} in quiet"
    );

    let before = stall.sent("find");
    for device in &mut many {
        join(device.ws.as_mut().unwrap(), device.seed).await;
    }
    for device in &many {
        let deadline = Instant::now() + WAIT;
        let nodes = &one.state.network().overlay_nodes;
        let node = loop {
            let node = nodes.find_live_by_agent(device.org, device.agent).await;
            if let Some(node) = node.unwrap() {
                break node;
            }
            assert!(Instant::now() < deadline, "its join was never written");
            sleep(Duration::from_millis(20)).await;
        };
        assert!(b.has(&node, true).await, "the device {}", device.seed);
    }
    sleep(Duration::from_secs(1)).await;
    let reads = stall.sent("find") - before;
    println!("{MANY} joins: {reads} reads on the other server, {quiet} in 5 s of quiet");
    // A reading is three queries here, and one for each join would be 120.
    assert!(reads <= 45, "{reads} reads for {MANY} joins");
}

/// The switch turns off what a server announces, and what it hears.
#[tokio::test]
async fn with_the_switch_off_a_server_announces_nothing_and_hears_nothing() {
    for announce in [[false, true], [true, false]] {
        let ([one, two], _stalls) = two_servers(announce).await;
        let org = one.seed_tenant("heard-off").await;
        let mut a = Device::enrolled(&one, &org, 0x45).await;
        let mut b = Device::enrolled(&one, &org, 0x46).await;
        b.joins(&two).await;
        a.joins(&one).await;
        let heard = b.hears_for(Duration::from_secs(3)).await;
        assert_eq!(heard, 0, "announced, heard: {announce:?}");
    }
}

/// A device that is connected to the other server by now has not left: its older
/// connection ends late, as after a change of its network.
#[tokio::test]
async fn a_late_end_of_an_older_connection_leaves_the_device_there() {
    let ([one, two], _stalls) = two_servers([true, true]).await;
    let org = one.seed_tenant("heard-late").await;
    let mut a = Device::enrolled(&one, &org, 0x47).await;
    let mut b = Device::enrolled(&one, &org, 0x48).await;
    b.joins(&one).await;
    a.joins(&one).await;
    let node = a.node(&one).await;
    assert!(b.has(&node, true).await);

    let older = a.ws.take();
    a.joins(&two).await;
    drop(older);
    while one.state.fleet().rc_hub.is_agent_online(a.agent) {
        sleep(Duration::from_millis(20)).await;
    }
    // Time for the leave, and for the devices to hear of it.
    b.hears_for(Duration::from_secs(3)).await;
    assert_eq!(a.node(&one).await.status, AgentStatus::Online);
    let id = node.id.unwrap().to_hex();
    assert_eq!(b.peers.get(&id), Some(&true), "its peer still dials it");

    // And when it does leave there, everybody hears that.
    a.leaves(&two).await;
    assert!(b.has(&node, false).await);
}
