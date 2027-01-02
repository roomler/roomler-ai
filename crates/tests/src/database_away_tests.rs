// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5600 — a server whose database does not answer still answers its devices.
//!
//! A device asks its server every 25 s whether it is there (a WebSocket ping) and ends
//! the connection after the second question that had no answer for 20 s. The server's
//! answer comes from the loop that reads the device's messages, so whatever that loop
//! waits for, the device waits for too. These cells hold every command to the database
//! ([`MongoStall::hold_all`]), and ask as a device does, at a shorter beat.

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::{mongo_stall::MongoStall, test_app::TestApp};
use crate::overlay_reading_tests::{brings, join, says_an_address};
use bson::{Document, doc, oid::ObjectId};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout_at};
use tokio_tungstenite::tungstenite::Message;

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// How long the database stays away. Longer than the server's own receive deadline in
/// these cells ([`RX_DEADLINE_SECS`]) and than twice [`ANSWER_WITHIN`].
const AWAY: Duration = Duration::from_secs(12);
const ASK_EVERY: Duration = Duration::from_secs(1);
/// The bar of #5600.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);
/// The server ends a connection that has brought nothing for this long.
const RX_DEADLINE_SECS: u64 = 6;
const WAIT: Duration = Duration::from_secs(20);

/// One device on a server whose database a cell can hold.
struct Cell {
    app: TestApp,
    stall: MongoStall,
    agent: ObjectId,
    ws: Ws,
}

impl Cell {
    async fn with_a_device(name: &str) -> Self {
        let mut stall = None;
        let app = TestApp::spawn_with_settings(|s| {
            let forwarder = MongoStall::start(&s.database.url);
            s.database.url = forwarder.url_for(&s.database.url);
            s.rc.ws_rx_deadline_secs = RX_DEADLINE_SECS;
            s.rc.ws_liveness_tick_secs = 1;
            stall = Some(forwarder);
        })
        .await;
        let org = app.seed_tenant(name).await;
        let (agent, token) = enroll(&app, &org, &format!("mach-{name}")).await;
        let ws = connect_agent(&app, &token).await;
        let agent = ObjectId::parse_str(&agent).unwrap();
        let mut cell = Self {
            app,
            stall: stall.expect("the forwarder"),
            agent,
            ws,
        };
        // The connection is up, and its first beat is written.
        cell.send(beat("first")).await;
        cell.row_says("first").await;
        cell
    }

    async fn send(&mut self, message: Value) {
        let message = Message::Text(message.to_string().into());
        self.ws.send(message).await.expect("send");
    }

    /// Ask every second for `long`, and say what came of each question: how long its
    /// answer took, or that none came while the cell asked and [`ANSWER_WITHIN`] after.
    async fn asks_for(&mut self, long: Duration) -> BTreeMap<u32, Option<Duration>> {
        let from = Instant::now();
        let mut asked: BTreeMap<u32, (Instant, Option<Duration>)> = BTreeMap::new();
        let mut next = from;
        let end = from + long + ANSWER_WITHIN;
        while Instant::now() < end && asked.len() < 1000 {
            if Instant::now() >= next && next < from + long {
                let n = asked.len() as u32;
                let question = Message::Ping(n.to_be_bytes().to_vec().into());
                // A connection that the server ended takes no question.
                if self.ws.send(question).await.is_err() {
                    break;
                }
                asked.insert(n, (Instant::now(), None));
                next += ASK_EVERY;
            }
            if next >= from + long && asked.values().all(|(_, answer)| answer.is_some()) {
                break;
            }
            let until = if next < from + long { next } else { end };
            match timeout_at(until, self.ws.next()).await {
                Ok(Some(Ok(Message::Pong(n)))) => {
                    let n = u32::from_be_bytes(n.as_ref().try_into().expect("our question"));
                    let (at, answer) = asked.get_mut(&n).expect("a question of ours");
                    answer.get_or_insert(at.elapsed());
                }
                Ok(Some(Ok(_))) | Err(_) => {}
                Ok(Some(Err(_)) | None) => break,
            }
        }
        let took = asked.into_iter().map(|(n, (_, answer))| (n, answer));
        took.collect()
    }

    fn agents(&self) -> mongodb::Collection<Document> {
        // Through the forwarder, as the server's own: what it holds, it holds here too.
        self.app.db.collection::<Document>("agents")
    }

    async fn row(&self) -> Document {
        let row = self.agents().find_one(doc! { "_id": self.agent }).await;
        row.unwrap().expect("the device's row")
    }

    /// Wait until the row has the beat that named itself `companion`.
    async fn row_says(&self, companion: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let row = self.row().await;
            if row.get_str("companion_version") == Ok(companion) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the beat {companion:?} was never written; the row has {:?}",
                row.get_str("companion_version")
            );
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// Wait until the forwarder holds `n` commands.
    async fn holds(&self, n: u64) {
        let deadline = Instant::now() + WAIT;
        while self.stall.waiting() < n {
            assert!(Instant::now() < deadline, "the command never came");
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// The database is back: the same connection still carries the device's word.
    async fn goes_on(&mut self) {
        self.stall.release();
        let answers = self.asks_for(Duration::from_secs(2)).await;
        every_question_answered(&answers, 2);
        self.send(beat("after")).await;
        self.row_says("after").await;
        assert!(
            self.app.state.fleet().rc_hub.is_agent_online(self.agent),
            "the server holds the connection"
        );
    }
}

/// A heartbeat that the device's row can be asked for.
fn beat(companion: &str) -> Value {
    json!({
        "t": "rc:agent.heartbeat", "rss_mb": 1, "cpu_pct": 0.0, "active_sessions": 0,
        "companion_version": companion,
    })
}

fn every_question_answered(answers: &BTreeMap<u32, Option<Duration>>, at_least: usize) {
    assert!(
        answers.len() >= at_least
            && answers
                .values()
                .all(|took| took.is_some_and(|took| took < ANSWER_WITHIN)),
        "each of at least {at_least} questions is answered within {ANSWER_WITHIN:?}: {answers:?}"
    );
}

/// The heartbeat comes every 30 s, so every outage of the database meets one.
#[tokio::test]
async fn a_device_has_its_answers_while_its_heartbeat_waits_for_the_database() {
    let mut cell = Cell::with_a_device("away-beat").await;
    cell.stall.hold_all();
    cell.send(beat("away")).await;
    cell.holds(1).await;
    let answers = cell.asks_for(AWAY).await;
    every_question_answered(&answers, 11);
    cell.goes_on().await;
}

/// What a device says with each heartbeat while somebody looks at its screen.
#[tokio::test]
async fn a_device_has_its_answers_while_a_sessions_numbers_wait_for_the_database() {
    let mut cell = Cell::with_a_device("away-stats").await;
    cell.stall.hold_all();
    cell.send(json!({
        "t": "rc:session.stats", "session_id": ObjectId::new().to_hex(),
        "bytes_sent": 1, "bytes_recv": 1, "fps": 30.0, "rtt_ms": 5.0,
        "keyframe_requests": 0, "input_events": 0,
    }))
    .await;
    cell.holds(1).await;
    let answers = cell.asks_for(AWAY).await;
    every_question_answered(&answers, 11);
    cell.goes_on().await;
}

/// What a device says about its network, every 20 minutes and after each change.
#[tokio::test]
async fn a_device_has_its_answers_while_its_address_waits_for_the_database() {
    let mut cell = Cell::with_a_device("away-address").await;
    cell.stall.hold_all();
    cell.send(json!({ "t": "rc:overlay.srflx", "candidates": ["198.51.100.2:41641"] }))
        .await;
    cell.holds(1).await;
    let answers = cell.asks_for(AWAY).await;
    every_question_answered(&answers, 11);
    cell.goes_on().await;
}

/// The beats are written one after the other, in the order the device said them, and none
/// of them is left out.
#[tokio::test]
async fn beats_that_waited_are_written_one_at_a_time_and_in_their_order() {
    let mut cell = Cell::with_a_device("away-order").await;
    let before = cell.stall.sent("findAndModify");
    cell.stall.hold("findAndModify", "agents");
    cell.send(beat("one")).await;
    cell.holds(1).await;
    let mut announces = beat("two");
    announces["caps"] = json!({
        "hw_encoders": ["openh264"], "codecs": ["h264", "h265"], "has_input_permission": true,
        "supports_clipboard": true, "supports_file_transfer": true,
        "max_simultaneous_sessions": 1,
    });
    cell.send(announces).await;
    cell.send(beat("three")).await;
    cell.send(beat("four")).await;
    // All of them have been read, and still one is at the database.
    let answers = cell.asks_for(Duration::from_secs(2)).await;
    every_question_answered(&answers, 2);
    assert_eq!(cell.stall.waiting(), 1, "one write of the device's beats");
    assert_eq!(cell.stall.sent("findAndModify"), before + 1);

    cell.stall.release();
    cell.row_says("four").await;
    assert_eq!(cell.stall.sent("findAndModify"), before + 4, "each beat");
    let row = cell.row().await;
    let codecs = row.get_document("capabilities").unwrap();
    let codecs = codecs.get_array("codecs").unwrap();
    assert_eq!(codecs.len(), 2, "the capabilities of the second beat");
}

/// What was read before the connection ended is still handled, and the leave comes after
/// it: a beat at the database as its connection ends says "here".
#[tokio::test]
async fn what_waited_as_a_connection_ended_is_written_before_its_leave() {
    let mut cell = Cell::with_a_device("away-leave").await;
    cell.stall.hold("findAndModify", "agents");
    cell.send(beat("under way")).await;
    cell.holds(1).await;
    cell.send(beat("waits")).await;
    cell.ws.close(None).await.expect("close");
    // Time for a leave that does not wait for the beats.
    sleep(Duration::from_secs(3)).await;
    cell.stall.release();
    let deadline = Instant::now() + WAIT;
    while cell.row().await.get_str("status") != Ok("offline") {
        assert!(Instant::now() < deadline, "the leave was never written");
        sleep(Duration::from_millis(20)).await;
    }
    sleep(Duration::from_secs(1)).await;
    let row = cell.row().await;
    assert_eq!(
        row.get_str("status"),
        Ok("offline"),
        "nothing came after it"
    );
    assert_eq!(row.get_str("companion_version"), Ok("waits"));
}

/// More than the server takes in ahead: it reads no further until there is room, and
/// loses nothing.
#[tokio::test]
async fn a_device_that_says_more_than_may_wait_loses_none_of_it() {
    let mut cell = Cell::with_a_device("away-bound").await;
    let before = cell.stall.sent("findAndModify");
    cell.stall.hold("findAndModify", "agents");
    for n in 0..400 {
        cell.send(beat(&format!("n{n}"))).await;
    }
    cell.holds(1).await;
    // Longer than the receive deadline: a server that does not read is no reason to
    // end the connection.
    sleep(Duration::from_secs(RX_DEADLINE_SECS + 3)).await;
    assert_eq!(cell.stall.waiting(), 1);
    cell.stall.release();
    cell.row_says("n399").await;
    assert_eq!(cell.stall.sent("findAndModify"), before + 400);
    cell.goes_on().await;
}

/// After an outage nobody hears that a device went away which was connected all the time.
/// The other servers know it by its record in Redis, and the heartbeat that renews the
/// record does not wait for the database to do so.
#[tokio::test]
async fn a_connected_device_is_not_called_away_after_an_outage() {
    let stalls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (app, other) = TestApp::spawn_pair({
        let stalls = stalls.clone();
        move |s| {
            let forwarder = MongoStall::start(&s.database.url);
            s.database.url = forwarder.url_for(&s.database.url);
            stalls.lock().unwrap().push(forwarder);
        }
    })
    .await;
    let stall = stalls.lock().unwrap().remove(0);
    let org = app.seed_tenant("away-sweep").await;
    let (agent, token) = enroll(&app, &org, "mach-away-sweep").await;
    let ws = connect_agent(&app, &token).await;
    let agent = ObjectId::parse_str(&agent).unwrap();
    let mut cell = Cell {
        app,
        stall,
        agent,
        ws,
    };
    cell.send(beat("first")).await;
    cell.row_says("first").await;

    // The outage is over when the record has run out: another word stands for that.
    cell.stall.hold_all();
    let hex = [agent.to_hex()];
    let redis = cell.app.state.redis_pubsub.clone().unwrap();
    redis.agent_presence_set(&hex[0], "ran out").await.unwrap();
    cell.send(beat("away")).await;
    cell.holds(1).await;
    let deadline = Instant::now() + ANSWER_WITHIN;
    loop {
        let record = redis.agent_presence_get_many(&hex).await.unwrap().remove(0);
        if record.is_some_and(|token| token != "ran out") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the record was not renewed while the database was away"
        );
        sleep(Duration::from_millis(50)).await;
    }
    // The row is as old as the outage, and the other server looks first.
    let old = bson::DateTime::from_millis(bson::DateTime::now().timestamp_millis() - 130_000);
    let aged = doc! { "$set": { "last_seen_at": old } };
    let agents = other.db.collection::<Document>("agents");
    let row = doc! { "_id": agent };
    agents.update_one(row.clone(), aged).await.unwrap();
    roomler_ai_mod_fleet::presence::run_presence_sweep(other.state.fleet()).await;
    let row = agents.find_one(row).await.unwrap().expect("its row");
    assert_eq!(row.get_str("last_presence"), Ok("online"));
    assert_eq!(row.get_str("status"), Ok("online"));
    cell.goes_on().await;
}

/// Nor do its peers hear it, on whichever server they are: who is told that a device is
/// away stops dialing it, and hears of its next heartbeat from nobody.
#[tokio::test]
async fn a_peer_on_the_other_server_is_not_told_that_a_connected_device_is_away() {
    let (app, other) = TestApp::spawn_pair(|_| {}).await;
    let org = app.seed_tenant("away-peer").await;
    let mut sockets = Vec::new();
    for (server, seed) in [(&app, 0x31), (&other, 0x32)] {
        let (agent, token) = enroll(server, &org, &format!("mach-away-peer-{seed}")).await;
        let mut ws = connect_agent(server, &token).await;
        join(&mut ws, seed).await;
        assert!(!brings(&mut ws).await.is_empty(), "a list answers the join");
        sockets.push((ObjectId::parse_str(&agent).unwrap(), ws));
    }
    let told = |about: Vec<Value>| -> Vec<bool> {
        let rows = about
            .into_iter()
            .flat_map(|m| m["upserts"].as_array().cloned());
        let rows = rows.flatten();
        rows.map(|row| row["reachable"] == true).collect()
    };

    // The first device's row is as old as an outage makes it; its server holds it.
    let old = bson::DateTime::from_millis(bson::DateTime::now().timestamp_millis() - 130_000);
    let agents = app.db.collection::<Document>("agents");
    let aged = doc! { "$set": { "last_seen_at": old } };
    let row = doc! { "_id": sockets[0].0 };
    agents.update_one(row, aged).await.unwrap();
    let (_, peer) = &mut sockets[1];
    says_an_address(peer, "198.51.100.2:41641").await;
    assert_eq!(told(brings(peer).await), [true], "it is connected");

    // Once nobody holds it, the row decides.
    let redis = app.state.redis_pubsub.clone().unwrap();
    let (id, ws) = sockets.remove(0);
    let hex = [id.to_hex()];
    drop(ws);
    while redis.agent_presence_get_many(&hex).await.unwrap()[0].is_some() {
        sleep(Duration::from_millis(20)).await;
    }
    let (_, peer) = &mut sockets[0];
    says_an_address(peer, "198.51.100.3:41641").await;
    // Two words can say it: the leave that the first device's server announces (#5600),
    // and the rows that come back with the peer's own address.
    let said = told(brings(peer).await);
    assert!(!said.is_empty(), "nobody said that it has left");
    assert!(said.iter().all(|there| !there), "it has left: {said:?}");
}
