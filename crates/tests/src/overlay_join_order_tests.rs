// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5564 — a device that joins beside another ends with it, whichever of the server's
//! messages was made first.
//!
//! A joining device is sent a full list, which takes several reads of the database, and
//! another device's join or change is told to it with a delta. These cells stop the server
//! between the first of those reads and the list, by holding one of them
//! ([`MongoStall::hold_next_where`]), and let the other device do its part meanwhile. They read what the first device is sent as a device does: a full list replaces
//! what it holds, a delta changes it, and a delta before the first list is dropped.

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::{mongo_stall::MongoStall, seed::SeededTenant, test_app::TestApp};
use crate::overlay_reading_tests::enforces;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bson::{doc, oid::ObjectId};
use futures::{SinkExt, StreamExt};
use roomler_ai_remote_control::models::{AgentStatus, OsKind, OverlayNode};
use roomler_ai_remote_control::signaling::ServerMsg;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const WAIT: Duration = Duration::from_secs(20);
/// How long the server gets to tell the first device about the other one while the first
/// one's list is held. One change to one peer takes a few milliseconds.
const TOLD_WITHIN: Duration = Duration::from_secs(1);
/// A socket that brings nothing for this long has brought everything.
const QUIET: Duration = Duration::from_millis(1500);

/// A server whose reads of the database a cell can hold.
async fn on_a_database_that_waits() -> (TestApp, MongoStall) {
    let mut stall = None;
    let app = TestApp::spawn_with_settings(|s| {
        let forwarder = MongoStall::start(&s.database.url);
        s.database.url = forwarder.url_for(&s.database.url);
        stall = Some(forwarder);
    })
    .await;
    (app, stall.expect("the forwarder"))
}

/// One device: its credentials, its socket while it has one, and what it holds.
struct Device {
    org: ObjectId,
    agent: ObjectId,
    token: String,
    seed: u8,
    ws: Option<Ws>,
    /// The peers it holds, by node id. `None` before its first full list.
    peers: Option<BTreeMap<String, Value>>,
    /// What it was sent, in order, for a cell that fails.
    sent: Vec<String>,
}

impl Device {
    async fn enrolled(app: &TestApp, org: &SeededTenant, seed: u8) -> Self {
        let (agent, token) = enroll(app, org, &format!("join-order-{seed}")).await;
        Self {
            org: ObjectId::parse_str(&org.tenant_id).unwrap(),
            agent: ObjectId::parse_str(&agent).unwrap(),
            token,
            seed,
            ws: None,
            peers: None,
            sent: Vec::new(),
        }
    }

    /// A new control connection. What the device holds stays, as in a daemon that goes on.
    async fn connect(&mut self, app: &TestApp) {
        self.ws = Some(connect_agent(app, &self.token).await);
    }

    /// The connection ends, the server has taken note, and there is a new one.
    async fn connect_again(&mut self, app: &TestApp) {
        self.goes(app).await;
        self.connect(app).await;
    }

    /// The connection ends, and the others have heard of it.
    async fn goes(&mut self, app: &TestApp) {
        self.ws = None;
        self.row_says(app, AgentStatus::Offline).await;
        sleep(TOLD_WITHIN).await;
    }

    async fn send(&mut self, message: Value) {
        let ws = self.ws.as_mut().expect("connected");
        ws.send(Message::Text(message.to_string().into()))
            .await
            .expect("send");
    }

    async fn ask_to_join(&mut self) {
        self.send(json!({
            "t": "rc:overlay.join",
            "wg_public_key": BASE64.encode([self.seed; 32]),
            "mtu": 1280,
            "endpoints": [format!("192.0.2.{}:41641", self.seed)],
        }))
        .await;
    }

    /// Join, and take in everything that comes until the socket is quiet.
    async fn join(&mut self) {
        self.ask_to_join().await;
        self.reads_all().await;
        assert!(self.peers.is_some(), "a list answers the join");
    }

    async fn row(&self, app: &TestApp) -> Option<OverlayNode> {
        let nodes = &app.state.network().overlay_nodes;
        nodes
            .find_live_by_agent(self.org, self.agent)
            .await
            .unwrap()
    }

    /// Wait until the device's node row says `status`.
    async fn row_says(&self, app: &TestApp, status: AgentStatus) -> OverlayNode {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(row) = self.row(app).await.filter(|row| row.status == status) {
                return row;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("device {}: its node never read {status:?}", self.seed);
    }

    /// Take in what the socket brings, until it is quiet for [`QUIET`].
    async fn reads_all(&mut self) {
        self.reads_until_quiet(None).await;
    }

    /// The same, where nothing need come.
    async fn reads_all_there_is(&mut self) {
        self.reads_until_quiet(Some(Instant::now() + QUIET)).await;
    }

    async fn reads_until_quiet(&mut self, mut quiet_at: Option<Instant>) {
        let deadline = Instant::now() + WAIT;
        loop {
            // The first message may take its time; quiet counts from there.
            let until = quiet_at.unwrap_or(deadline).min(deadline);
            let ws = self.ws.as_mut().expect("connected");
            match timeout_at(until, ws.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    let message: Value = serde_json::from_str(&text).expect("JSON");
                    if self.takes(&message) {
                        quiet_at = Some(Instant::now() + QUIET);
                    }
                }
                Ok(Some(Ok(_))) => {}
                _ => return,
            }
        }
    }

    /// One message, as a device takes it. Whether it was about the network's members.
    fn takes(&mut self, message: &Value) -> bool {
        let rows = |of: &Value| -> Vec<(String, Value)> {
            let rows = of.as_array().cloned().unwrap_or_default();
            let id = |row: &Value| row["node_id"].as_str().expect("a node id").to_string();
            rows.into_iter().map(|row| (id(&row), row)).collect()
        };
        let short = |rows: &[(String, Value)]| -> String {
            let one = |(id, row): &(String, Value)| {
                let there = if row["reachable"] == true {
                    ""
                } else {
                    " (away)"
                };
                format!("{}{there}", &id[id.len() - 4..])
            };
            rows.iter().map(one).collect::<Vec<_>>().join(", ")
        };
        match message["t"].as_str().unwrap_or_default() {
            "rc:overlay.netmap" => {
                let list = rows(&message["peers"]);
                self.sent.push(format!("list [{}]", short(&list)));
                self.peers = Some(list.into_iter().collect());
            }
            "rc:overlay.netmap_delta" => {
                let changed = rows(&message["upserts"]);
                self.sent.push(format!("delta [{}]", short(&changed)));
                // Before the first list a device drops it.
                if let Some(peers) = self.peers.as_mut() {
                    for gone in message["removes"].as_array().into_iter().flatten() {
                        peers.remove(gone.as_str().expect("a node id"));
                    }
                    peers.extend(changed);
                }
            }
            _ => return false,
        }
        true
    }

    /// The row this device holds for `node`.
    fn holds(&self, node: &OverlayNode) -> &Value {
        let id = node.id.unwrap().to_hex();
        self.peers
            .as_ref()
            .and_then(|peers| peers.get(&id))
            .unwrap_or_else(|| {
                panic!(
                    "device {} does not have the other device ({}). It was sent: {:?}",
                    self.seed,
                    &id[20..],
                    self.sent
                )
            })
    }

    fn has_it_reachable(&self, node: &OverlayNode) {
        let row = self.holds(node);
        assert_eq!(
            row["reachable"], true,
            "device {} has the other device as away. It was sent: {:?}",
            self.seed, self.sent
        );
    }
}

/// Hold the next read of who of `listed` is there: it comes after the one of the members,
/// and before the list goes out.
fn hold_after_the_list(stall: &MongoStall, listed: &[&Device]) {
    let agents: Vec<ObjectId> = listed.iter().map(|d| d.agent).collect();
    stall.hold_next_where("find", "agents", doc! { "_id": { "$in": agents } });
}

/// The server has come to the read that is held.
async fn has_come_to_it(stall: &MongoStall) {
    timeout(WAIT, async {
        while stall.waiting() == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the read after the list");
}

/// Two devices of one org join for the first time, the second one while the server puts the
/// first one's list together. The first one ends with the second.
#[tokio::test]
async fn a_first_join_ends_with_a_device_that_joined_beside_it() {
    let (app, stall) = on_a_database_that_waits().await;
    let org = app.seed_tenant("join-order-first").await;
    let mut a = Device::enrolled(&app, &org, 1).await;
    let mut b = Device::enrolled(&app, &org, 2).await;
    a.connect(&app).await;
    b.connect(&app).await;

    hold_after_the_list(&stall, &[&a]);
    a.ask_to_join().await;
    has_come_to_it(&stall).await;
    b.ask_to_join().await;
    let b_row = b.row_says(&app, AgentStatus::Online).await;
    sleep(TOLD_WITHIN).await;
    stall.release();

    a.reads_all().await;
    a.has_it_reachable(&b_row);
    b.reads_all().await;
    b.has_it_reachable(&a.row(&app).await.unwrap());
}

/// A device comes back on a new connection and joins again, while the other one, which was
/// away, comes back too. The first one's list was read while the other was away. It ends
/// with the other one there.
#[tokio::test]
async fn a_join_after_a_reconnect_ends_with_a_device_that_came_back_beside_it() {
    let (app, stall) = on_a_database_that_waits().await;
    let org = app.seed_tenant("join-order-again").await;
    let mut a = Device::enrolled(&app, &org, 1).await;
    let mut b = Device::enrolled(&app, &org, 2).await;
    a.connect(&app).await;
    a.join().await;
    b.connect(&app).await;
    b.join().await;
    // The other device goes away, and the first one hears of it.
    b.ws = None;
    let b_row = b.row_says(&app, AgentStatus::Offline).await;
    a.reads_all().await;
    assert_eq!(a.holds(&b_row)["reachable"], false, "{:?}", a.sent);

    a.connect_again(&app).await;
    b.connect(&app).await;
    a.sent.clear();
    hold_after_the_list(&stall, &[&a, &b]);
    a.ask_to_join().await;
    has_come_to_it(&stall).await;
    b.ask_to_join().await;
    b.row_says(&app, AgentStatus::Online).await;
    sleep(TOLD_WITHIN).await;
    stall.release();

    a.reads_all().await;
    a.has_it_reachable(&b_row);
    b.reads_all().await;
    b.has_it_reachable(&a.row(&app).await.unwrap());
}

/// The same for what a device already holds of a peer: the peer says a new address while the
/// first device's list stands ready with the old one. The first device ends with the new one.
#[tokio::test]
async fn a_join_after_a_reconnect_ends_with_the_address_a_peer_said_beside_it() {
    let (app, stall) = on_a_database_that_waits().await;
    let org = app.seed_tenant("join-order-address").await;
    let mut a = Device::enrolled(&app, &org, 1).await;
    let mut b = Device::enrolled(&app, &org, 2).await;
    a.connect(&app).await;
    a.join().await;
    b.connect(&app).await;
    b.join().await;
    let b_row = b.row(&app).await.unwrap();
    a.reads_all().await;

    a.connect_again(&app).await;
    a.sent.clear();
    hold_after_the_list(&stall, &[&a, &b]);
    a.ask_to_join().await;
    has_come_to_it(&stall).await;
    let new = "198.51.100.2:41641";
    b.send(json!({ "t": "rc:overlay.srflx", "candidates": [new] }))
        .await;
    let deadline = Instant::now() + WAIT;
    while b.row(&app).await.unwrap().srflx_endpoints != [new] {
        assert!(Instant::now() < deadline, "the new address is written");
        sleep(Duration::from_millis(20)).await;
    }
    sleep(TOLD_WITHIN).await;
    stall.release();

    a.reads_all().await;
    a.has_it_reachable(&b_row);
    assert_eq!(
        a.holds(&b_row)["srflx_endpoints"],
        json!([new]),
        "the peer's address. It was sent: {:?}",
        a.sent
    );
}

/// A leave can be written after the next join of the same device, by a server that is slower
/// than the device. What the device says of itself puts it right: its row reads that it is
/// there, and so do the lists that are made from it.
#[tokio::test]
async fn a_device_that_speaks_is_there_whatever_a_late_leave_wrote() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("join-order-late").await;
    let mut a = Device::enrolled(&app, &org, 1).await;
    let mut b = Device::enrolled(&app, &org, 2).await;
    a.connect(&app).await;
    a.join().await;
    let addresses = [
        json!({ "t": "rc:overlay.srflx", "candidates": ["198.51.100.2:41641"] }),
        json!({ "t": "rc:overlay.endpoints", "candidates": ["192.0.2.2:41642"] }),
    ];
    for says in addresses {
        b.connect(&app).await;
        b.join().await;
        let row = b.row_says(&app, AgentStatus::Online).await;
        let nodes = &app.state.network().overlay_nodes;
        let late = nodes.mark_status(row.id.unwrap(), AgentStatus::Offline);
        late.await.expect("the late leave");
        b.send(says).await;
        let row = b.row_says(&app, AgentStatus::Online).await;
        a.join().await;
        a.has_it_reachable(&row);
    }
}

/// A heartbeat is a write, so while the database takes none, those of all devices grow old.
/// When everybody is told everything after that, a device that is connected is there all the
/// same. One whose connection went, and whose row does not say so yet, is not.
#[tokio::test]
async fn a_connected_device_with_an_old_heartbeat_is_told_as_there() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("join-order-old-heartbeat").await;
    let mut devices = Vec::new();
    for seed in [1, 2, 3] {
        let mut device = Device::enrolled(&app, &org, seed).await;
        device.connect(&app).await;
        device.join().await;
        devices.push(device);
    }
    let [a, b, c] = &mut devices[..] else {
        unreachable!()
    };
    c.goes(&app).await;
    let (b_row, c_row) = (b.row(&app).await.unwrap(), c.row(&app).await.unwrap());
    let nodes = &app.state.network().overlay_nodes;
    let online = nodes.mark_status(c_row.id.unwrap(), AgentStatus::Online);
    online.await.expect("a row that does not say it yet");
    heartbeats_were_three_minutes_ago(&app, &[a.agent, b.agent, c.agent]).await;
    a.reads_all_there_is().await;
    a.sent.clear();

    roomler_ai_mod_network::teller::events_missed(app.state.network());
    a.reads_all().await;
    a.has_it_reachable(&b_row);
    assert_eq!(a.holds(&c_row)["reachable"], false, "{:?}", a.sent);
}

/// The last heartbeat of each of `agents` that the server has is three minutes old.
pub(crate) async fn heartbeats_were_three_minutes_ago(app: &TestApp, agents: &[ObjectId]) {
    let then = bson::DateTime::now().timestamp_millis() - 180_000;
    let then = doc! { "$set": { "last_seen_at": bson::DateTime::from_millis(then) } };
    let rows = app.db.collection::<bson::Document>("agents");
    let done = rows.update_many(doc! { "_id": { "$in": agents } }, then);
    assert_eq!(done.await.unwrap().matched_count, agents.len() as u64);
}

/// While the org's rules are on, the `/derp` relay asks its table of them for each frame. A
/// device that hears of a new one may send to it at once, so the new one is in the table by
/// then. The first device here is the test itself, at the queue of its socket, so it looks at
/// the table while the server still tells the others.
#[tokio::test]
async fn the_relay_knows_a_device_before_the_others_hear_of_it() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("join-order-relay").await;
    enforces(&app, &org, json!([{ "kind": "all_nodes" }])).await;
    let mut devices = Vec::new();
    for seed in [1, 2, 3] {
        let mut device = Device::enrolled(&app, &org, seed).await;
        device.connect(&app).await;
        device.join().await;
        devices.push(device);
    }
    let [a, b, c] = &mut devices[..] else {
        unreachable!()
    };
    c.goes(&app).await;
    a.goes(&app).await;
    let network = app.state.network();
    let id = c.row(&app).await.unwrap().network_id;
    network.derp_acl.remove(&id);
    let mut queue = a_queue(&app, a).await;
    c.connect(&app).await;
    c.ask_to_join().await;
    while !matches!(
        queue.recv().await,
        Some(ServerMsg::OverlayNetmapDelta { .. })
    ) {}
    let table = network.derp_acl.get(&id).map(|table| table.clone());
    let (a, b, c) = ([a.seed; 32], [b.seed; 32], [c.seed; 32]);
    let knows = |x, y| table.as_ref().is_some_and(|t| t.permits(x, y));
    assert!(knows(&a, &c) && knows(&c, &a) && knows(&b, &c));
}

/// Redis keeps nothing for a server that does not listen. When it hears the others again, it
/// reads the networks of its devices, and they get what changed meanwhile.
#[tokio::test]
async fn what_changed_while_a_server_did_not_hear_the_others_is_told_afterwards() {
    let app = TestApp::spawn().await;
    if app.state.redis_pubsub.is_none() {
        eprintln!("skipping: no Redis available");
        return;
    }
    let org = app.seed_tenant("join-order-heard").await;
    let mut a = Device::enrolled(&app, &org, 1).await;
    let mut b = Device::enrolled(&app, &org, 2).await;
    for device in [&mut a, &mut b] {
        device.connect(&app).await;
        device.join().await;
    }
    a.reads_all_there_is().await;
    let b_row = b.row(&app).await.unwrap();

    let network = app.state.network();
    let hears = &network.redis_sub_alive;
    hears.store(false, Ordering::Relaxed);
    // Another server's change, and its event is lost.
    let id = b_row.id.unwrap();
    let renamed = network.overlay_nodes.set_name(id, "renamed-there").await;
    renamed.expect("the change");
    a.sent.clear();
    a.reads_all_there_is().await;
    assert!(a.sent.is_empty(), "nobody has told it yet: {:?}", a.sent);
    hears.store(true, Ordering::Relaxed);
    a.reads_all().await;
    assert_eq!(a.holds(&b_row)["name"], "renamed-there", "{:?}", a.sent);
}

/// The queue of a device's socket, which the test holds in the socket's place.
async fn a_queue(app: &TestApp, device: &mut Device) -> mpsc::Receiver<ServerMsg> {
    if device.ws.is_some() {
        device.goes(app).await;
    }
    let hub = &app.state.network().fleet.rc_hub;
    let (agent, person) = (device.agent, ObjectId::new());
    hub.register_agent(agent, device.org, person, OsKind::Linux, 1, false, false)
        .2
}

/// [`a_queue`] that takes nothing more.
async fn a_full_queue(app: &TestApp, device: &mut Device) -> mpsc::Receiver<ServerMsg> {
    let queue = a_queue(app, device).await;
    let filler = || ServerMsg::OverlayForceDerp {
        peer_node_id: ObjectId::new(),
        ttl_ms: 0,
        derp_url: None,
    };
    let hub = &app.state.network().fleet.rc_hub;
    while hub.send_to_agent(device.agent, filler()).is_ok() {}
    queue
}

/// Take what the queue has, and whatever comes until a message about the network's members.
/// How many there were before that one.
async fn drains(device: &mut Device, queue: &mut mpsc::Receiver<ServerMsg>) -> usize {
    let mut before = 0;
    loop {
        let message = timeout(WAIT, queue.recv()).await.expect("what it missed");
        let message = serde_json::to_value(message.expect("the queue")).unwrap();
        if device.takes(&message) {
            return before;
        }
        before += 1;
    }
}

/// A device's queue is full while a change is told. Nobody else changes anything, and the
/// device gets what it missed once its queue has room.
#[tokio::test]
async fn a_device_whose_queue_was_full_gets_what_it_missed() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("join-order-full").await;
    let mut devices = Vec::new();
    for seed in [1, 2, 3] {
        let mut device = Device::enrolled(&app, &org, seed).await;
        device.connect(&app).await;
        device.join().await;
        devices.push(device);
    }
    let [a, b, c] = &mut devices[..] else {
        unreachable!()
    };
    a.reads_all_there_is().await;
    let mut queue = a_full_queue(&app, a).await;
    a.sent.clear();
    let new = "198.51.100.2:41641";
    b.send(json!({ "t": "rc:overlay.srflx", "candidates": [new] }))
        .await;
    let deadline = Instant::now() + WAIT;
    while b.row(&app).await.unwrap().srflx_endpoints != [new] {
        assert!(Instant::now() < deadline, "the new address is written");
        sleep(Duration::from_millis(20)).await;
    }
    sleep(TOLD_WITHIN).await;
    let before = drains(a, &mut queue).await;
    assert!(before > 1, "the queue was full of something else");
    let b_row = b.row(&app).await.unwrap();
    assert_eq!(a.holds(&b_row)["srflx_endpoints"], json!([new]));
    a.has_it_reachable(&c.row(&app).await.unwrap());
}
