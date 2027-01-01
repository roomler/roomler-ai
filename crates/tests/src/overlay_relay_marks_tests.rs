// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5309 — a relay address reaches the peer it was allocated for, over real agent sockets.
//!
//! A node holds one TURN allocation a peer, and told the server a flat list of them. Every
//! peer was sent the whole list, dialled one of it, and often reached the allocation of
//! another peer, where nobody answers. The node now says whom each address is for. These
//! cells drive the real `rc:overlay.*` messages and read what the OTHER devices are sent.

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::{seed::SeededTenant, test_app::TestApp};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bson::oid::ObjectId;
use futures::{SinkExt, StreamExt};
use roomler_ai_remote_control::models::OverlayNode;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const FOR_B: &str = "203.0.113.7:50001";
const FOR_C: &str = "203.0.113.7:50002";
const WAIT: Duration = Duration::from_secs(10);

/// One device: its socket, its overlay node, and what its peers know it by.
struct Device {
    ws: Ws,
    org: ObjectId,
    agent: ObjectId,
    seed: u8,
    node: String,
    ip: String,
}

impl Device {
    async fn new(app: &TestApp, org: &SeededTenant, seed: u8) -> Self {
        let (agent_id, token) = enroll(app, org, &format!("marks-{seed}")).await;
        let ws = connect_agent(app, &token).await;
        let mut device = Self {
            ws,
            org: ObjectId::parse_str(&org.tenant_id).unwrap(),
            agent: ObjectId::parse_str(&agent_id).unwrap(),
            seed,
            node: String::new(),
            ip: String::new(),
        };
        device.join().await;
        device.node = device.row(app).await.id.unwrap().to_hex();
        device
    }

    async fn row(&self, app: &TestApp) -> OverlayNode {
        let nodes = &app.state.network().overlay_nodes;
        let row = nodes.find_live_by_agent(self.org, self.agent).await;
        row.expect("read").expect("a node")
    }

    async fn send(&mut self, message: Value) {
        self.ws
            .send(Message::Text(message.to_string().into()))
            .await
            .expect("send");
    }

    /// A real join. Returns the full netmap that answers it.
    async fn join(&mut self) -> Value {
        self.ask_to_join().await;
        let deadline = Instant::now() + WAIT;
        let netmap = loop {
            let message = self.next(deadline).await.expect("a netmap answers a join");
            if message["t"] == "rc:overlay.netmap" {
                break message;
            }
        };
        self.ip = netmap["self_ip"].as_str().expect("its address").into();
        netmap
    }

    async fn ask_to_join(&mut self) {
        self.send(self.join_message()).await;
    }

    fn join_message(&self) -> Value {
        json!({
            "t": "rc:overlay.join",
            "wg_public_key": BASE64.encode([self.seed; 32]),
            "mtu": 1280,
            "endpoints": [self.lan()],
        })
    }

    fn lan(&self) -> String {
        format!("192.168.1.{}:41641", self.seed)
    }

    /// Say which relay addresses this node holds, and whom each is for.
    async fn holds(&mut self, relays: &[&str], relay_for: &[(&str, &str)]) {
        let mut candidates = vec![self.lan()];
        candidates.extend(relays.iter().map(|r| r.to_string()));
        let marks: Vec<Value> = relay_for
            .iter()
            .map(|(endpoint, node)| json!({ "endpoint": endpoint, "node_id": node }))
            .collect();
        self.send(json!({
            "t": "rc:overlay.endpoints", "candidates": candidates, "relay_for": marks,
        }))
        .await;
    }

    async fn next(&mut self, deadline: Instant) -> Option<Value> {
        let text = self.next_text(deadline).await?;
        Some(serde_json::from_str(&text).expect("JSON"))
    }

    /// The next message, as it came over the wire.
    async fn next_text(&mut self, deadline: Instant) -> Option<String> {
        loop {
            match timeout_at(deadline, self.ws.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => return Some(text.to_string()),
                Ok(Some(Ok(_))) => {}
                _ => return None,
            }
        }
    }

    /// Read on until a message of kind `t` holds `needle`. That message, word for word.
    async fn reads(&mut self, t: &str, needle: &str) -> String {
        let deadline = Instant::now() + WAIT;
        let kind = format!(r#""t":"{t}""#);
        while let Some(text) = self.next_text(deadline).await {
            if text.contains(&kind) && text.contains(needle) {
                return text;
            }
        }
        panic!("device {} was sent no {t} with {needle}", self.seed);
    }

    /// Read on until a delta says that `of` has exactly `relays` for this device, next to
    /// its LAN address. Returns that delta as text.
    async fn is_told(&mut self, of: &Device, relays: &[&str]) -> String {
        let mut want = vec![of.lan()];
        want.extend(relays.iter().map(|r| r.to_string()));
        let deadline = Instant::now() + WAIT;
        let mut last = None;
        while let Some(message) = self.next(deadline).await {
            if message["t"] != "rc:overlay.netmap_delta" {
                continue;
            }
            if let Some(got) = addresses(&message["upserts"], &of.ip) {
                if got == want {
                    return message.to_string();
                }
                last = Some(got);
            }
        }
        panic!(
            "device {} was never told {want:?} of device {}, last {last:?}",
            self.seed, of.seed
        );
    }
}

/// The addresses a list of peers holds for the peer at `ip`.
fn addresses(peers: &Value, ip: &str) -> Option<Vec<String>> {
    let row = peers.as_array()?.iter().find(|p| p["overlay_ip"] == ip)?;
    let list = row["endpoints"].as_array().expect("endpoints");
    Some(
        list.iter()
            .map(|e| e.as_str().unwrap().to_string())
            .collect(),
    )
}

/// Each peer is sent its own relay address and not the other's: in the delta that carries
/// the news, and in the full netmap of a device that joins afterwards. Nothing a peer is sent
/// says that something was left out. Then the marks alone change: the address is the other
/// peer's now, and both of them hear it.
#[tokio::test]
async fn a_peer_is_told_the_relay_address_that_is_for_it() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("marks-own").await;
    let mut a = Device::new(&app, &org, 1).await;
    let mut b = Device::new(&app, &org, 2).await;
    let mut c = Device::new(&app, &org, 3).await;

    a.holds(&[FOR_B, FOR_C], &[(FOR_B, &b.node), (FOR_C, &c.node)])
        .await;
    let to_b = b.is_told(&a, &[FOR_B]).await;
    let to_c = c.is_told(&a, &[FOR_C]).await;
    for (text, hidden, other) in [(&to_b, FOR_C, &c.node), (&to_c, FOR_B, &b.node)] {
        for secret in [hidden, other.as_str(), "relay_for"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }

    let mut d = Device::new(&app, &org, 4).await;
    let to_d = d.join().await;
    assert_eq!(addresses(&to_d["peers"], &a.ip), Some(vec![a.lan()]));
    let to_b = b.join().await;
    assert_eq!(
        addresses(&to_b["peers"], &a.ip),
        Some(vec![a.lan(), FOR_B.to_string()])
    );

    a.holds(&[FOR_B, FOR_C], &[(FOR_B, &c.node), (FOR_C, &c.node)])
        .await;
    b.is_told(&a, &[]).await;
    c.is_told(&a, &[FOR_B, FOR_C]).await;
}

/// What a device's own change brings it, every peer's row anew with the verdict for its link,
/// keeps to whom an address is for as well.
#[tokio::test]
async fn a_devices_own_change_does_not_tell_it_another_peers_address() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("marks-reverse").await;
    let mut a = Device::new(&app, &org, 1).await;
    let mut b = Device::new(&app, &org, 2).await;
    let c = Device::new(&app, &org, 3).await;
    let mut join = b.join_message();
    join["supports_server_relay_strategy"] = json!(true);
    b.send(join).await;
    b.reads("rc:overlay.netmap", &c.node).await;

    a.holds(&[FOR_B, FOR_C], &[(FOR_B, &b.node), (FOR_C, &c.node)])
        .await;
    b.is_told(&a, &[FOR_B]).await;
    b.holds(&["203.0.113.8:50003"], &[]).await;
    let own: Value = serde_json::from_str(&b.is_told(&a, &[FOR_B]).await).unwrap();
    assert_eq!(own["upserts"].as_array().unwrap().len(), 2, "{own}");
}

/// A mark that names a node of another organization, or one that never was, counts for
/// nothing: the address is everybody's, as it always was, and the other organization hears
/// nothing of it.
#[tokio::test]
async fn a_mark_on_a_node_outside_the_organization_counts_for_nothing() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("marks-home").await;
    let foreign = app.seed_tenant("marks-foreign").await;
    let mut a = Device::new(&app, &org, 1).await;
    let mut b = Device::new(&app, &org, 2).await;
    let mut stranger = Device::new(&app, &foreign, 3).await;

    let nobody = ObjectId::new().to_hex();
    a.holds(
        &[FOR_B, FOR_C],
        &[(FOR_B, &stranger.node), (FOR_C, &nobody)],
    )
    .await;
    b.is_told(&a, &[FOR_B, FOR_C]).await;
    let deadline = Instant::now() + Duration::from_secs(1);
    while let Some(message) = stranger.next(deadline).await {
        let text = message.to_string();
        assert!(!text.contains(FOR_B) && !text.contains(&a.node), "{text}");
    }
}

/// A pair's own push asks only for the nodes that its marks name, and hears of those that are
/// live in this network of this organization.
#[tokio::test]
async fn of_the_nodes_that_marks_name_the_live_ones_of_the_network_count() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("marks-named").await;
    let foreign = app.seed_tenant("marks-named-2").await;
    let a = Device::new(&app, &org, 1).await;
    let b = Device::new(&app, &org, 2).await;
    let gone = Device::new(&app, &org, 3).await;
    let stranger = Device::new(&app, &foreign, 4).await;
    let removed = app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", org.tenant_id, gone.agent),
            &org.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert!(removed.status().is_success(), "{}", removed.status());

    let id = |d: &Device| ObjectId::parse_str(&d.node).unwrap();
    let named = vec![id(&b), id(&gone), id(&stranger), ObjectId::new()];
    let nodes = &app.state.network().overlay_nodes;
    let (ours, theirs) = (
        a.row(&app).await.network_id,
        stranger.row(&app).await.network_id,
    );
    for (org, network, live) in [
        (a.org, ours, vec![id(&b)]),
        (stranger.org, theirs, vec![id(&stranger)]),
        (stranger.org, ours, vec![]),
        (a.org, theirs, vec![]),
    ] {
        let read = nodes.list_active_among(org, network, named.clone()).await;
        let ids: Vec<ObjectId> = read.unwrap().iter().filter_map(|n| n.id).collect();
        assert_eq!(ids, live);
    }
}

/// An older node marks nothing, and its list is everybody's as before. A message without
/// marks also takes away the ones of the message before it, and so does a join.
#[tokio::test]
async fn without_marks_the_list_is_everybodys() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("marks-none").await;
    let mut a = Device::new(&app, &org, 1).await;
    let mut b = Device::new(&app, &org, 2).await;
    let mut c = Device::new(&app, &org, 3).await;

    a.holds(&[FOR_B], &[(FOR_B, &b.node)]).await;
    b.is_told(&a, &[FOR_B]).await;
    c.is_told(&a, &[]).await;
    a.send(json!({ "t": "rc:overlay.endpoints", "candidates": [a.lan(), FOR_B] }))
        .await;
    c.is_told(&a, &[FOR_B]).await;

    a.holds(&[FOR_B], &[(FOR_B, &b.node)]).await;
    c.is_told(&a, &[]).await;
    a.join().await;
    let row = a.row(&app).await;
    assert_eq!((row.relay_for, row.endpoints), (vec![], vec![a.lan()]));
}

/// What the server sent before #5309 of a node that holds two relay addresses and a standing
/// one: to a peer that is there, and to one that joins. Taken from a run of this cell on the
/// commit before it. In place of what differs from run to run stand names. One word is newer:
/// since #5321 the server says that it takes `derp_unanswered`.
const DELTA_BEFORE: &str = concat!(
    r#"{"t":"rc:overlay.netmap_delta","epoch":<n>,"upserts":[{"node_id":"<node a>","#,
    r#""overlay_ip":"<ip a>","name":"presence-test-box","#,
    r#""wg_public_key":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=","#,
    r#""endpoints":["192.168.1.1:41641","203.0.113.7:50001","203.0.113.7:50002"],"#,
    r#""lan_endpoints":["192.168.1.1:41641"],"warm_relay_endpoint":"203.0.113.7:50002","#,
    r#""reachable":true,"supports_quic":false,"supports_relay_single":false,"#,
    r#""supports_derp":false,"supports_forced_derp":false,"supports_overlay_echo":false,"#,
    r#""supports_derp_floor":false,"routes":[],"agent_id":"<agent a>"}],"removes":[]}"#,
);
const NETMAP_BEFORE: &str = concat!(
    r#"{"t":"rc:overlay.netmap","self_ip":"<ip b>","network":{"cidr":"100.65.0.0/22","#,
    r#""cidrs":["100.65.0.0/22"],"mtu":1280,"nameservers":[],"#,
    r#""self_name":"presence-test-box-2","takes_derp_unanswered":true},"#,
    r#""peers":[{"node_id":"<node a>","#,
    r#""overlay_ip":"<ip a>","name":"presence-test-box","#,
    r#""wg_public_key":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=","#,
    r#""endpoints":["192.168.1.1:41641","203.0.113.7:50001","203.0.113.7:50002"],"#,
    r#""lan_endpoints":["192.168.1.1:41641"],"warm_relay_endpoint":"203.0.113.7:50002","#,
    r#""reachable":true,"supports_quic":false,"supports_relay_single":false,"#,
    r#""supports_derp":false,"supports_forced_derp":false,"supports_overlay_echo":false,"#,
    r#""supports_derp_floor":false,"routes":[],"agent_id":"<agent a>"}],"epoch":<n>}"#,
);

/// The fleet's agents mark nothing yet. What their peers are sent is, word for word, what
/// it was: no field came, none went, and none moved.
#[tokio::test]
async fn an_agent_that_marks_nothing_is_answered_as_before() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("marks-older").await;
    let mut a = Device::new(&app, &org, 1).await;
    let mut b = Device::new(&app, &org, 2).await;
    let nodes = &app.state.network().overlay_nodes;
    nodes
        .set_warm_relay_for_agent(a.agent, Some(FOR_C))
        .await
        .unwrap();

    a.send(json!({
        "t": "rc:overlay.endpoints", "candidates": [a.lan(), FOR_B, FOR_C],
    }))
    .await;
    let delta = b.reads("rc:overlay.netmap_delta", FOR_B).await;
    b.ask_to_join().await;
    let netmap = b.reads("rc:overlay.netmap", FOR_B).await;
    let got = [&delta, &netmap].map(|text| {
        let mut text = text.clone();
        for (id, name) in [
            (&a.node, "<node a>"),
            (&a.agent.to_hex(), "<agent a>"),
            (&a.ip, "<ip a>"),
            (&b.ip, "<ip b>"),
        ] {
            text = text.replace(id.as_str(), name);
        }
        let (before, epoch) = text.split_once(r#""epoch":"#).expect("an epoch");
        let after = epoch.trim_start_matches(|c: char| c.is_ascii_digit());
        format!(r#"{before}"epoch":<n>{after}"#)
    });
    assert_eq!(got, [DELTA_BEFORE, NETMAP_BEFORE]);
}

/// The standing (warm) allocation has a field of its own in a peer's row, and a peer that
/// finds no address of its own dials that. Once it is lent to one peer, nobody else gets it.
/// And when the peer it was lent to is removed, the mark counts no more.
#[tokio::test]
async fn a_warm_allocation_that_is_lent_is_hidden_until_its_peer_is_gone() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("marks-warm").await;
    let mut a = Device::new(&app, &org, 1).await;
    let b = Device::new(&app, &org, 2).await;
    let mut c = Device::new(&app, &org, 3).await;
    let ip = a.ip.clone();
    let warm = |netmap: &Value| {
        let peers = netmap["peers"].as_array().unwrap();
        let row = peers.iter().find(|p| p["overlay_ip"] == ip.as_str());
        row.expect("a's row")["warm_relay_endpoint"].clone()
    };

    let nodes = &app.state.network().overlay_nodes;
    nodes
        .set_warm_relay_for_agent(a.agent, Some(FOR_B))
        .await
        .unwrap();
    assert_eq!(warm(&c.join().await), FOR_B, "it is nobody's yet");
    let mark = json!({ "endpoint": FOR_B, "node_id": b.node });
    a.send(json!({
        "t": "rc:overlay.endpoints", "candidates": [a.lan(), FOR_B], "relay_for": [mark],
    }))
    .await;
    c.is_told(&a, &[]).await;
    assert_eq!(warm(&c.join().await), Value::Null, "it is lent to b");

    let removed = app
        .auth_delete(
            &format!("/api/tenant/{}/agent/{}", org.tenant_id, b.agent),
            &org.admin.access_token,
        )
        .send()
        .await
        .unwrap();
    assert!(removed.status().is_success(), "{}", removed.status());
    let netmap = c.join().await;
    assert_eq!(warm(&netmap), FOR_B, "b is gone");
    assert_eq!(
        addresses(&netmap["peers"], &a.ip),
        Some(vec![a.lan(), FOR_B.to_string()])
    );
}
