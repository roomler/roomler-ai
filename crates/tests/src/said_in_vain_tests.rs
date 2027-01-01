// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5600 — what a device says while the database is away is lost, and most of it the
//! device says once. Its server ends the connection for it once the database answers
//! again, so that the next connection says everything anew: not for a fault of the
//! device's own, not where the device said it again itself, not while somebody works on
//! the device, and not time after time.
//!
//! Each cell drives one device on a real server, whose database goes away for the driver
//! ([`MongoStall::go_away`]). The wait is 1 to 2.25 s here (`rc.said_in_vain_secs`).

use crate::fixtures::{mongo_stall::MongoStall, seed::SeededTenant, test_app::TestApp};
use crate::rc_resume_claim_tests::{
    RESUME, WINDOW, WITHIN, Ws, answer_for, enroll, hello, next_of, open, registered, scope_all,
    wait_row,
};
use crate::rc_resume_rejoin_tests::{live_session, send};
use crate::tunnel_resume_tests::open_live;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use bson::{Document, doc, oid::ObjectId};
use futures::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::tungstenite::Message;

/// The longest wait after the database is back, the driver's own look for it included.
const SOON: Duration = Duration::from_secs(8);
/// Well past it, and past one more look at what lives on a connection (5 s).
const LONG: Duration = Duration::from_secs(12);

struct Cell {
    app: TestApp,
    org: SeededTenant,
    stall: MongoStall,
    agent: ObjectId,
    token: String,
    ws: Ws,
}

impl Cell {
    /// A device that has joined its network, on a server with this session window.
    async fn joined(name: &str, window: u64) -> Self {
        let mut stall = None;
        let app = TestApp::spawn_with_settings(|s| {
            let forwarder = MongoStall::start(&s.database.url);
            let url = forwarder.url_for(&s.database.url);
            s.database.url = format!("{url}&serverSelectionTimeoutMS=300");
            s.rc.said_in_vain_secs = 1;
            s.rc.session_resume_secs = window;
            stall = Some(forwarder);
        })
        .await;
        if window > 0 {
            scope_all(&app).await;
        }
        let org = app.seed_tenant(name).await;
        let (agent, token) = enroll(&app, &org, &format!("mach-{name}")).await;
        let ws = hello(&app, &token, &[RESUME], &[]).await;
        registered(&app, agent).await;
        let mut cell = Self {
            app,
            org,
            stall: stall.expect("the forwarder"),
            agent,
            token,
            ws,
        };
        cell.joins().await.expect("a list answers the join");
        cell
    }

    /// Says its join, and what answers it: `Ok` a list, `Err` a refusal's reason.
    async fn joins(&mut self) -> Result<(), String> {
        let join = json!({
            "t": "rc:overlay.join", "wg_public_key": B64.encode([0x56; 32]), "mtu": 1280,
            "endpoints": ["192.0.2.56:51820"], "supports_join_refusal": true,
        });
        send(&mut self.ws, join).await;
        let end = Instant::now() + WITHIN;
        while let Ok(Some(Ok(message))) = timeout(end - Instant::now(), self.ws.next()).await {
            let Message::Text(text) = message else {
                continue;
            };
            let said: Value = serde_json::from_str(&text).expect("JSON");
            match said["t"].as_str().unwrap_or_default() {
                "rc:overlay.netmap" => return Ok(()),
                "rc:overlay.join_refused" => {
                    return Err(said["reason"].as_str().expect("a reason").to_string());
                }
                _ => {}
            }
        }
        panic!("nothing answered the join");
    }

    async fn says_its_relayed_address(&mut self) {
        let said = json!({ "t": "rc:overlay.endpoints", "candidates": ["198.51.100.7:50007"] });
        send(&mut self.ws, said).await;
    }

    async fn node(&self) -> Document {
        let nodes = self.app.db.collection::<Document>("overlay_nodes");
        let node = nodes.find_one(doc! { "node_ref.id": self.agent }).await;
        node.unwrap().expect("the device's node")
    }

    /// The database is away while `said` is said, and back once it was handled.
    async fn the_address_is_lost(&mut self) {
        self.stall.go_away();
        self.says_its_relayed_address().await;
        // The refusal says that the address before it was handled.
        assert_eq!(self.joins().await, Err("store_unavailable".to_string()));
        self.stall.come_back();
    }

    /// Goes on with its heartbeats for `long`, and says when its connection ended.
    async fn ends_within(&mut self, long: Duration) -> Option<Duration> {
        let from = Instant::now();
        while from.elapsed() < long {
            let beat = json!({
                "t": "rc:agent.heartbeat", "rss_mb": 1, "cpu_pct": 0.0, "active_sessions": 0,
            });
            let beat = Message::Text(beat.to_string().into());
            if futures::SinkExt::send(&mut self.ws, beat).await.is_err() {
                return Some(from.elapsed());
            }
            let next = Instant::now() + Duration::from_millis(300);
            while let Ok(read) = tokio::time::timeout_at(next, self.ws.next()).await {
                match read {
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return Some(from.elapsed()),
                    Some(Ok(_)) => {}
                }
            }
        }
        None
    }

    /// Another device of the org, with a tunnel to this one, as a standing forward has.
    async fn has_a_forward(&mut self) -> Ws {
        let (from, token) = enroll(&self.app, &self.org, "mach-forward").await;
        let mut client = hello(&self.app, &token, &[], &[]).await;
        registered(&self.app, from).await;
        self.forwards(&mut client).await;
        client
    }

    async fn forwards(&mut self, client: &mut Ws) {
        let to = self.agent.to_hex();
        open_live(client, &mut self.ws, &to, &["quic-v1"]).await;
    }

    async fn connects_again(&mut self, kept: &[ObjectId]) {
        self.ws = hello(&self.app, &self.token, &[RESUME], kept).await;
        registered(&self.app, self.agent).await;
    }
}

#[tokio::test]
async fn a_device_whose_join_the_outage_took_is_back_in_its_network() {
    let mut cell = Cell::joined("vain-join", 0).await;
    cell.stall.go_away();
    assert_eq!(cell.joins().await, Err("store_unavailable".to_string()));
    let early = cell.ends_within(Duration::from_secs(4)).await;
    assert_eq!(early, None, "nobody is cut while the database is away");
    cell.stall.come_back();
    let ended = cell.ends_within(SOON).await;
    let ended = ended.expect("its connection is ended, so that it joins again");
    assert!(ended >= Duration::from_secs(1), "{ended:?}");
    cell.connects_again(&[]).await;
    assert_eq!(cell.joins().await, Ok(()));
    assert_eq!(cell.ends_within(LONG).await, None, "and it stays");
}

#[tokio::test]
async fn an_address_that_the_outage_took_is_said_again() {
    let mut cell = Cell::joined("vain-address", 0).await;
    cell.stall.go_away();
    cell.says_its_relayed_address().await;
    assert_eq!(cell.ends_within(Duration::from_secs(2)).await, None);
    cell.stall.come_back();
    assert!(
        cell.ends_within(SOON).await.is_some(),
        "nobody else repairs it"
    );
    let node = cell.node().await;
    assert!(
        !node.to_string().contains("198.51.100.7"),
        "it was lost: {node}"
    );
}

#[tokio::test]
async fn a_fault_of_its_own_row_ends_no_connection() {
    let mut cell = Cell::joined("vain-own", 0).await;
    let networks = cell.app.db.collection::<Document>("overlay_networks");
    let org = ObjectId::parse_str(&cell.org.tenant_id).unwrap();
    let broken = doc! { "$set": { "cidr": 7 } };
    let hit = networks.update_one(doc! { "tenant_id": org }, broken).await;
    assert_eq!(hit.unwrap().modified_count, 1);
    assert_eq!(cell.joins().await, Err("network_unavailable".to_string()));
    assert_eq!(cell.ends_within(LONG).await, None);
}

#[tokio::test]
async fn a_device_that_joins_again_by_itself_is_not_cut() {
    let mut cell = Cell::joined("vain-again", 0).await;
    cell.the_address_is_lost().await;
    // As a daemon with #5613 does: its join, and behind it its addresses.
    let end = Instant::now() + WITHIN;
    while cell.joins().await.is_err() {
        assert!(Instant::now() < end, "the database is back");
    }
    cell.says_its_relayed_address().await;
    assert_eq!(cell.ends_within(LONG).await, None);
    assert!(cell.node().await.to_string().contains("198.51.100.7"));
}

#[tokio::test]
async fn a_database_that_comes_and_goes_ends_a_connection_once() {
    let mut cell = Cell::joined("vain-flaps", 0).await;
    let (from, mut ends) = (Instant::now(), 0);
    while from.elapsed() < Duration::from_secs(40) {
        cell.stall.go_away();
        cell.says_its_relayed_address().await;
        sleep(Duration::from_millis(400)).await;
        cell.stall.come_back();
        if cell.ends_within(Duration::from_secs(4)).await.is_some() {
            ends += 1;
            cell.connects_again(&[]).await;
        }
    }
    assert_eq!(ends, 1);
}

/// A step-down of the database ends nobody's work: until #5600 it ended no connection.
#[tokio::test]
async fn a_session_goes_on_and_the_end_waits_for_it() {
    let mut cell = Cell::joined("vain-session", 0).await;
    let person = cell.org.admin.access_token.clone();
    let (mut viewer, sid, _) = live_session(&cell.app, &person, cell.agent, &mut cell.ws).await;
    cell.the_address_is_lost().await;
    assert_eq!(cell.ends_within(LONG).await, None, "somebody works on it");
    let hub = &cell.app.state.fleet().rc_hub;
    assert!(hub.session_snapshot(sid).is_some(), "the session lives");

    let hang_up =
        json!({ "t": "rc:terminate", "session_id": sid.to_hex(), "reason": "controller_hangup" });
    send(&mut viewer, hang_up).await;
    let heard = next_of(&mut cell.ws, "rc:terminate", WITHIN).await;
    heard.expect("the device hears the person's end, not ours");
    assert!(
        cell.ends_within(LONG).await.is_some(),
        "nothing lives on it"
    );
    cell.connects_again(&[]).await;
    assert_eq!(cell.joins().await, Ok(()));
}

/// Where the server keeps the session for the device's next connection, nobody waits.
#[tokio::test]
async fn a_session_that_is_kept_is_claimed_back_after_the_end() {
    let mut cell = Cell::joined("vain-kept", WINDOW).await;
    let person = cell.org.admin.access_token.clone();
    let (_viewer, sid, _) = live_session(&cell.app, &person, cell.agent, &mut cell.ws).await;
    // A claim is decided on this row, and its write would be lost as well.
    wait_row(&cell.app, sid, "the session goes live", open).await;
    cell.the_address_is_lost().await;
    assert!(cell.ends_within(SOON).await.is_some());
    cell.connects_again(&[sid]).await;
    let answer = answer_for(&mut cell.ws, sid, WITHIN).await;
    let answer = answer.expect("an answer");
    assert_eq!(answer["t"], "rc:session.resumed", "{answer}");
    assert_eq!(cell.joins().await, Ok(()));
}

/// A forward that is always open does not keep a device out of its network: 5 min after
/// the end was due it ends with the connection (20 s here), and is dialled again.
#[tokio::test]
async fn a_standing_forward_puts_the_end_off_for_a_while_where_the_join_is_lost() {
    let mut cell = Cell::joined("vain-forward-join", 0).await;
    let mut client = cell.has_a_forward().await;
    cell.stall.go_away();
    assert_eq!(cell.joins().await, Err("store_unavailable".to_string()));
    cell.stall.come_back();
    let early = cell.ends_within(Duration::from_secs(18)).await;
    assert_eq!(early, None, "the forward has its while");
    let ended = cell.ends_within(Duration::from_secs(15)).await;
    assert!(ended.is_some(), "the device is still out of its network");
    let told = next_of(&mut client, "rc:tunnel.terminate", WITHIN).await;
    told.expect("the forward's end is told, so that it dials again");
    cell.connects_again(&[]).await;
    assert_eq!(cell.joins().await, Ok(()));
    cell.forwards(&mut client).await;
}

#[tokio::test]
async fn a_standing_forward_is_not_ended_for_a_lost_address() {
    let mut cell = Cell::joined("vain-forward-address", 0).await;
    let _client = cell.has_a_forward().await;
    cell.stall.go_away();
    cell.says_its_relayed_address().await;
    assert_eq!(cell.ends_within(Duration::from_secs(2)).await, None);
    cell.stall.come_back();
    assert_eq!(cell.ends_within(Duration::from_secs(40)).await, None);
    let node = cell.node().await;
    assert!(
        !node.to_string().contains("198.51.100.7"),
        "it was lost: {node}"
    );
}
