// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5321 — the server's half-hour DERP pin (P7), through a real server and two real
//! control sockets. The pin ends on both ends once one of them reports that it cannot
//! hold `/derp`, at the other end's next join if it could not be told at once, and none is
//! set while that report stands, which is until that end's `/derp` registers. Once that
//! `/derp` has answered, the pin is back as well, once and for the rest of its time: the end
//! that reported still holds its copy. The word that the other end does not answer over
//! `/derp` ends the pin as well, and for good. For a pair that says nothing, every push is the
//! one it always got. And whatever an end is sent, the last word on a pair is the verdict that
//! stands.

use std::time::{Duration, Instant};

use bson::{doc, oid::ObjectId};
use futures::{SinkExt, StreamExt};
use roomler_ai_mod_network::overlay::{
    PairChurn, arm_grant, churn_note_request, pair_key, release_overlay_node, server_relay_verdict,
};
use roomler_ai_remote_control::models::NodeRef;
use tokio_tungstenite::tungstenite::Message;

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::{mongo_stall::MongoStall, seed::SeededTenant, test_app::TestApp};
use crate::overlay_join_order_tests::heartbeats_were_three_minutes_ago;
use crate::peer_relay_mint_tests::Rig;
use crate::relay_allowance_tests::{
    Ws, join_derp, join_derp_saying, live_node, net, oid, recv_t, relay_request_reporting,
    relay_request_unanswered, send_join, send_srflx, verdict_for,
};
use crate::token_rotation_tests::{open_derp, send_registration, wait_derp};

const FIVE_S: Duration = Duration::from_secs(5);
const HALF_AN_HOUR_MS: u64 = 1_800_000;

/// Two nodes of one org, joined and quiet: their sockets and their node ids.
async fn a_pair(app: &TestApp, name: &str) -> (Vec<Ws>, ObjectId, ObjectId) {
    let (ws, a, b, _) = a_pair_with_tokens(app, name).await;
    (ws, a, b)
}

/// [`a_pair`], with the device tokens its two sockets were opened with.
async fn a_pair_with_tokens(
    app: &TestApp,
    name: &str,
) -> (Vec<Ws>, ObjectId, ObjectId, Vec<String>) {
    a_pair_whose_second(app, name, true).await
}

/// [`a_pair_with_tokens`], whose second end reads the server's verdict, or is too old to.
async fn a_pair_whose_second(
    app: &TestApp,
    name: &str,
    reads_verdicts: bool,
) -> (Vec<Ws>, ObjectId, ObjectId, Vec<String>) {
    let seeded = app.seed_tenant(name).await;
    a_pair_in(app, &seeded, name, reads_verdicts).await
}

/// [`a_pair_whose_second`], in an org that the cell has more to do with.
async fn a_pair_in(
    app: &TestApp,
    seeded: &SeededTenant,
    name: &str,
    reads_verdicts: bool,
) -> (Vec<Ws>, ObjectId, ObjectId, Vec<String>) {
    let tid = oid(&seeded.tenant_id);
    let machines = [format!("{name}-a"), format!("{name}-b")];
    let mut ws: Vec<Ws> = Vec::new();
    let mut tokens = Vec::new();
    for m in &machines {
        let (_, token) = enroll(app, seeded, m).await;
        ws.push(connect_agent(app, &token).await);
        tokens.push(token);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    join_derp(&mut ws[0], 4, true).await;
    join_derp(&mut ws[1], 5, reads_verdicts).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let a = live_node(app, tid, &machines[0]).await.id.unwrap();
    let b = live_node(app, tid, &machines[1]).await.id.unwrap();
    quiet(&mut ws).await;
    (ws, a, b, tokens)
}

async fn network_of(app: &TestApp, node: ObjectId) -> ObjectId {
    let nodes = &net(app).overlay_nodes;
    nodes.base.find_by_id(node).await.unwrap().network_id
}

/// `node`'s `/derp` registers, with the key it joined under: `[seed; 32]`.
async fn derp_registers(app: &TestApp, token: &str, node: ObjectId, seed: u8) -> Ws {
    let network = network_of(app, node).await;
    let mut derp = open_derp(app, token).await;
    send_registration(&mut derp, [seed; 32]).await;
    wait_derp(app, network, [seed; 32], true).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    derp
}

/// [`derp_registers`], and that `/derp` carries: it answers.
async fn derp_answers(app: &TestApp, token: &str, node: ObjectId, seed: u8) -> Ws {
    let mut derp = derp_registers(app, token, node, seed).await;
    answer(&mut derp).await;
    derp
}

/// The node answers the server's Ping, as every agent does at once. To read the Ping puts
/// the Pong in the queue, and the flush sends it.
async fn answer(derp: &mut Ws) {
    loop {
        match tokio::time::timeout(FIVE_S, derp.next()).await {
            Ok(Some(Ok(Message::Ping(_)))) => break,
            Ok(Some(Ok(_))) => {}
            other => panic!("no Ping from the server: {other:?}"),
        }
    }
    derp.flush().await.expect("the Pong goes out");
}

/// Read both sockets empty.
async fn quiet(ws: &mut [Ws]) {
    for w in ws {
        recv_t(w, "drain", Duration::from_millis(500)).await;
    }
}

/// The pair has asked again `cycles` times after a grant, 30 s apart, and holds a grant
/// now: what the server has on record after as many dead relay links.
fn after_dead_links(app: &TestApp, a: ObjectId, b: ObjectId, cycles: u64) {
    let mut pc = PairChurn::default();
    let from = Instant::now() - Duration::from_secs(30 * (cycles + 1));
    for i in 0..cycles {
        arm_grant(&mut pc, from + Duration::from_secs(30 * i));
        churn_note_request(&mut pc, from + Duration::from_secs(30 * i + 29));
    }
    arm_grant(&mut pc, from + Duration::from_secs(30 * cycles));
    net(app).relay_pair_churn.insert(pair_key(a, b), pc);
}

/// The pair is pinned, and `left` is left of its half hour.
fn pinned_with(app: &TestApp, a: ObjectId, b: ObjectId, left: Duration) {
    let mut pc = PairChurn::default();
    let since = Instant::now() + left - Duration::from_millis(HALF_AN_HOUR_MS);
    for links_to_come in (0..3).rev() {
        let died = since - Duration::from_secs(30 * links_to_come);
        arm_grant(&mut pc, died - Duration::from_secs(20));
        let pins = churn_note_request(&mut pc, died);
        assert_eq!(pins, links_to_come == 0);
    }
    net(app).relay_pair_churn.insert(pair_key(a, b), pc);
}

/// The next pin that reaches this end: about whom, and for how long.
async fn pin(ws: &mut Ws, wait: Duration) -> Option<(String, u64)> {
    let m = recv_t(ws, "rc:overlay.force_derp", wait).await?;
    Some((
        m["peer_node_id"].as_str().unwrap().to_string(),
        m["ttl_ms"].as_u64().unwrap(),
    ))
}

async fn granted(ws: &mut Ws, wait: Duration) -> bool {
    recv_t(ws, "rc:overlay.relay_grant", wait).await.is_some()
}

/// The next pin or grant that reaches this end, whichever comes first.
async fn next_pin_or_grant(ws: &mut Ws, wait: Duration) -> Option<String> {
    tokio::time::timeout(wait, async {
        while let Some(Ok(m)) = ws.next().await {
            let Message::Text(txt) = m else { continue };
            let v: serde_json::Value = serde_json::from_str(&txt).unwrap();
            let t = v["t"].as_str().unwrap_or_default();
            if ["rc:overlay.force_derp", "rc:overlay.relay_grant"].contains(&t) {
                return Some(t.to_string());
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

/// The pins and grants that reach this end within `wait`, in their order.
async fn pins_and_grants(ws: &mut Ws, wait: Duration) -> Vec<String> {
    let mut heard = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        match next_pin_or_grant(ws, left).await {
            Some(t) => heard.push(t),
            None => return heard,
        }
    }
}

/// A pinned pair, and one end finds that its `/derp` is gone. It is granted a relay, as
/// before, and now the other end hears of it too: its verdict, and a pin of no length.
/// While the report stands nothing pins the pair again; once it is taken back, the third
/// dead link does, as ever.
#[tokio::test]
async fn a_pin_ends_on_both_ends_when_one_cannot_hold_derp() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id) = a_pair(&app, "i5321pin").await;

    // The third dead link pins the pair, on both ends and for the same time.
    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[0], b_id, false).await;
    let (_, for_a) = pin(&mut ws[0], FIVE_S).await.expect("the asking end");
    let (_, for_b) = pin(&mut ws[1], FIVE_S).await.expect("the other end");
    assert_eq!(for_a, for_b);
    assert!(for_a > HALF_AN_HOUR_MS - 60_000, "{for_a}");
    quiet(&mut ws).await;

    // A cannot hold /derp.
    relay_request_reporting(&mut ws[0], b_id, true).await;
    let verdict = verdict_for(&mut ws[1], a_id, FIVE_S).await;
    assert!(
        verdict
            .as_deref()
            .is_some_and(|v| v.starts_with("single-relay")),
        "the other end's row leaves DERP first: {verdict:?}"
    );
    assert_eq!(
        pin(&mut ws[1], FIVE_S).await,
        Some((a_id.to_hex(), 0)),
        "then its own copy of the pin ends"
    );
    assert_eq!(
        pins_and_grants(&mut ws[0], Duration::from_secs(2)).await,
        ["rc:overlay.relay_grant"],
        "the reporting end gets its relay, and no push that would take its request's place"
    );

    // Two dead links more, and the third request comes from the end whose /derp works.
    after_dead_links(&app, a_id, b_id, 2);
    quiet(&mut ws).await;
    relay_request_reporting(&mut ws[1], a_id, false).await;
    assert!(granted(&mut ws[1], FIVE_S).await, "no new pin: a relay");
    assert_eq!(pin(&mut ws[0], Duration::from_secs(1)).await, None);

    // A's /derp is back, and says so with its next request.
    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[0], b_id, false).await;
    assert!(pin(&mut ws[0], FIVE_S).await.is_some());
    assert!(pin(&mut ws[1], FIVE_S).await.is_some());
}

/// The end that asks for a relay has just spoken, so its peer is not told that it is away,
/// however old its last heartbeat is: that peer is to meet it on the relay.
#[tokio::test]
async fn an_end_that_asks_for_a_relay_is_told_as_there() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id) = a_pair(&app, "i5585asks").await;
    let mut agents = Vec::new();
    for id in [a_id, b_id] {
        let node = net(&app).overlay_nodes.base.find_by_id(id).await.unwrap();
        let NodeRef::Agent { agent_id } = node.node_ref else {
            panic!("a device")
        };
        agents.push(agent_id);
    }
    heartbeats_were_three_minutes_ago(&app, &agents).await;

    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[0], b_id, false).await;
    for (at, peer) in [(1, a_id), (0, b_id)] {
        let delta = recv_t(&mut ws[at], "rc:overlay.netmap_delta", FIVE_S).await;
        let delta = delta.expect("the pair's new verdict");
        let rows = delta["upserts"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{delta}");
        assert_eq!(rows[0]["node_id"], peer.to_hex(), "{delta}");
        assert_eq!(rows[0]["relay_strategy"], "derp", "{delta}");
        assert_eq!(rows[0]["reachable"], true, "{delta}");
    }
}

/// A report ends when the node's `/derp` is back, without a word from the node: one that
/// dials asks for no relay while its `/derp` works, so it never takes the report back. The
/// pair, whose relay links go on dying, is pinned with the third as if nothing had been said.
#[tokio::test]
async fn a_report_ends_when_the_nodes_derp_registers() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321back").await;

    // A says once that it cannot hold /derp. B's third dead link does not pin the pair.
    relay_request_reporting(&mut ws[0], b_id, true).await;
    assert!(granted(&mut ws[0], FIVE_S).await);
    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[1], a_id, false).await;
    assert!(granted(&mut ws[1], FIVE_S).await, "the report stands");

    // A's /derp registers, and A asks for nothing.
    let _derp = derp_registers(&app, &tokens[0], a_id, 4).await;
    after_dead_links(&app, a_id, b_id, 2);
    quiet(&mut ws).await;
    relay_request_reporting(&mut ws[1], a_id, false).await;
    assert!(pin(&mut ws[1], FIVE_S).await.is_some(), "the asking end");
    assert!(
        pin(&mut ws[0], FIVE_S).await.is_some(),
        "the end that is back"
    );
}

/// The two travel on two sockets, so a report can come in behind the registration it was
/// sent before. The request it came with is answered by it: a relay, and no pin. It is not
/// kept, since nothing would take it back: the next third dead link pins the pair.
#[tokio::test]
async fn a_report_behind_the_registration_is_not_kept() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321late").await;

    let _derp = derp_registers(&app, &tokens[0], a_id, 4).await;
    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[0], b_id, true).await;
    assert!(granted(&mut ws[0], FIVE_S).await, "the request has its say");

    after_dead_links(&app, a_id, b_id, 2);
    quiet(&mut ws).await;
    relay_request_reporting(&mut ws[1], a_id, false).await;
    assert!(pin(&mut ws[1], FIVE_S).await.is_some(), "the asking end");
    assert!(
        pin(&mut ws[0], FIVE_S).await.is_some(),
        "the end that is back"
    );
}

/// The other end's socket is gone when the pin ends, and its own copy of the pin outlives
/// that socket: it hears of the end at its next join, once. A push of no length takes down
/// the relay link that the end may have built since, so no later join repeats it.
#[tokio::test]
async fn the_end_of_a_pin_is_told_at_the_next_join() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321join").await;
    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[0], b_id, false).await;
    assert!(pin(&mut ws[1], FIVE_S).await.is_some());

    let mut b = ws.pop().unwrap();
    b.close(None).await.unwrap();
    drop(b);
    tokio::time::sleep(Duration::from_millis(500)).await;
    quiet(&mut ws).await;
    relay_request_reporting(&mut ws[0], b_id, true).await;
    assert!(granted(&mut ws[0], FIVE_S).await, "the pin ended");

    let mut b = connect_agent(&app, &tokens[1]).await;
    join_derp(&mut b, 5, true).await;
    assert_eq!(pin(&mut b, FIVE_S).await, Some((a_id.to_hex(), 0)));

    // Neither end hears it again: not B, and not A, which reported it.
    let two_s = Duration::from_secs(2);
    let mut b = connect_agent(&app, &tokens[1]).await;
    join_derp(&mut b, 5, true).await;
    assert_eq!(pin(&mut b, two_s).await, None, "told once");
    let mut a = connect_agent(&app, &tokens[0]).await;
    join_derp(&mut a, 4, true).await;
    assert_eq!(pin(&mut a, two_s).await, None, "the end that reported");
}

/// An end that was told at once asks for a relay, which it does not do while it holds a
/// pin. So the server knows that it heard, and its next join says nothing.
#[tokio::test]
async fn an_end_that_asks_for_a_relay_has_heard() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321heard").await;
    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[0], b_id, false).await;
    assert!(pin(&mut ws[1], FIVE_S).await.is_some());
    relay_request_reporting(&mut ws[0], b_id, true).await;
    assert_eq!(pin(&mut ws[1], FIVE_S).await, Some((a_id.to_hex(), 0)));
    relay_request_reporting(&mut ws[1], a_id, false).await;
    assert!(granted(&mut ws[1], FIVE_S).await);

    let mut b = connect_agent(&app, &tokens[1]).await;
    join_derp(&mut b, 5, true).await;
    assert_eq!(pin(&mut b, Duration::from_secs(2)).await, None);
}

/// While a report stands the server bounds no asking: every third dead link of the other
/// end gets a relay, twenty in a row here, and never a pin. The bound is the asking end's
/// own hold from its third dead link on (`relay_death_backoff` in the client's crate).
#[tokio::test]
async fn a_pair_with_a_standing_report_is_granted_relays_and_no_pin() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id) = a_pair(&app, "i5321asks").await;
    relay_request_reporting(&mut ws[0], b_id, true).await;
    assert!(granted(&mut ws[0], FIVE_S).await);

    for ask in 0..20 {
        after_dead_links(&app, a_id, b_id, 2);
        relay_request_reporting(&mut ws[1], a_id, false).await;
        assert_eq!(
            next_pin_or_grant(&mut ws[1], FIVE_S).await.as_deref(),
            Some("rc:overlay.relay_grant"),
            "ask {ask}"
        );
    }
    for w in &mut ws {
        let after = pins_and_grants(w, Duration::from_secs(1)).await;
        assert!(after.is_empty(), "nothing else reached an end: {after:?}");
    }
}

/// The pair is pinned, and A's report has just ended the pin on both ends. Returns how long
/// the pin was for.
async fn a_pin_that_a_ended(app: &TestApp, ws: &mut [Ws], a_id: ObjectId, b_id: ObjectId) -> u64 {
    after_dead_links(app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[0], b_id, false).await;
    let (_, ttl_ms) = pin(&mut ws[1], FIVE_S).await.expect("pinned");
    quiet(ws).await;
    a_reports(ws, a_id, b_id).await;
    ttl_ms
}

/// A reports, and the pin that stands ends: A is granted a relay and B hears of the end.
async fn a_reports(ws: &mut [Ws], a_id: ObjectId, b_id: ObjectId) {
    relay_request_reporting(&mut ws[0], b_id, true).await;
    assert!(granted(&mut ws[0], FIVE_S).await, "a relay for A");
    assert_eq!(pin(&mut ws[1], FIVE_S).await, Some((a_id.to_hex(), 0)));
    quiet(ws).await;
}

/// What this end hears of `peer` within `wait`, in its order: a grant, the end of a pin, a
/// pin with time left, a verdict.
async fn heard(ws: &mut Ws, peer: ObjectId, wait: Duration) -> Vec<String> {
    let mut heard = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    while let Ok(Some(Ok(m))) = tokio::time::timeout_at(deadline, ws.next()).await {
        let Message::Text(txt) = m else { continue };
        let v: serde_json::Value = serde_json::from_str(&txt).unwrap();
        let about = |v: &serde_json::Value| v == &serde_json::Value::String(peer.to_hex());
        match v["t"].as_str().unwrap_or_default() {
            "rc:overlay.relay_grant" if about(&v["peer_node_id"]) => heard.push("grant".into()),
            "rc:overlay.force_derp" if about(&v["peer_node_id"]) => {
                let left = v["ttl_ms"].as_u64().unwrap();
                heard.push(if left == 0 { "pin ends" } else { "pin" }.into());
            }
            "rc:overlay.netmap_delta" => {
                let rows = v["upserts"].as_array().into_iter().flatten();
                for row in rows.filter(|row| about(&row["node_id"])) {
                    heard.push(row["relay_strategy"].as_str().unwrap_or("none").into());
                }
            }
            _ => {}
        }
    }
    heard
}

/// What each end hears of the other one within two seconds, A first.
async fn both_hear(ws: &mut [Ws], a_id: ObjectId, b_id: ObjectId) -> [Vec<String>; 2] {
    let two_s = Duration::from_secs(2);
    let at_a = heard(&mut ws[0], b_id, two_s).await;
    [at_a, heard(&mut ws[1], a_id, two_s).await]
}

/// The end whose report ended the pin still holds its copy, and is back on it when its
/// `/derp` is. So that `/derp` brings the pin back to both: by the verdict, which moves a
/// live relay link only once the peer answers over `/derp`, and with no push, which would
/// take that link down. The rest of the pin is what was left of it. It comes back once: a
/// `/derp` that comes and goes does not move the pair to and fro.
#[tokio::test]
async fn a_pin_is_back_on_both_ends_with_the_reporters_derp() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321again").await;
    let was_for = a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;

    let derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert_eq!(at, ["derp"], "the verdict, and no push");
    }
    relay_request_reporting(&mut ws[1], a_id, false).await;
    let (_, left) = pin(&mut ws[1], FIVE_S).await.expect("the pin stands");
    assert!((was_for - 60_000..was_for).contains(&left), "{left}");
    quiet(&mut ws).await;

    // A's /derp goes, and comes back a second time.
    drop(derp_a);
    wait_derp(&app, network_of(&app, a_id).await, [4; 32], false).await;
    a_reports(&mut ws, a_id, b_id).await;
    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert!(at.is_empty(), "once: {at:?}");
    }
    relay_request_reporting(&mut ws[1], a_id, false).await;
    assert!(granted(&mut ws[1], FIVE_S).await, "the pair is on a relay");
}

/// A request for a relay and the `/derp` that brings the pin back cross each other. The
/// request that is first gets its grant, and the verdict comes behind it, so the end does not
/// stay on the relay alone. The one that is second gets the rest of the pin, and no grant.
#[tokio::test]
async fn a_relay_request_crosses_the_registration() {
    let app = TestApp::spawn().await;
    for request_first in [true, false] {
        let name = format!("i5321cross{request_first}");
        let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, &name).await;
        a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;
        if request_first {
            relay_request_reporting(&mut ws[0], b_id, true).await;
            relay_request_reporting(&mut ws[1], a_id, false).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
        if !request_first {
            // B is the second of the two to be told.
            let at_b = verdict_for(&mut ws[1], a_id, FIVE_S).await;
            assert_eq!(at_b.as_deref(), Some("derp"));
            relay_request_reporting(&mut ws[1], a_id, false).await;
        }
        let [at_a, at_b] = both_hear(&mut ws, a_id, b_id).await;
        if request_first {
            assert_eq!(at_a, ["grant", "derp"]);
            assert_eq!(at_b, ["grant", "derp"]);
        } else {
            assert_eq!(at_a, ["derp", "pin", "derp"]);
            assert_eq!(at_b, ["pin", "derp"]);
        }
    }
}

/// An end that does not read the server's verdict can only be told by a push, and then the
/// pair gets no verdict at all. Both ends get one, with the rest of the pin.
#[tokio::test]
async fn an_older_end_gets_the_pin_back_by_a_push() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_whose_second(&app, "i5321older", false).await;
    let was_for = a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;

    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    for (end, about) in [(0, b_id), (1, a_id)] {
        let (peer, left) = pin(&mut ws[end], FIVE_S).await.expect("the pin is back");
        assert_eq!(peer, about.to_hex());
        assert!((was_for - 60_000..was_for).contains(&left), "{left}");
    }
}

/// An older end that joins again gets no verdict with its netmap, so its join tells it of the
/// pin that is back, as of any other pin.
#[tokio::test]
async fn an_older_end_hears_of_the_pin_that_is_back_at_its_join() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_whose_second(&app, "i5321oldjoin", false).await;
    let was_for = a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;
    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    assert!(pin(&mut ws[1], FIVE_S).await.is_some(), "the pin is back");

    ws[1] = connect_agent(&app, &tokens[1]).await;
    join_derp(&mut ws[1], 5, false).await;
    let (peer, left) = pin(&mut ws[1], FIVE_S).await.expect("told at its join");
    assert_eq!(peer, a_id.to_hex());
    assert!((was_for - 60_000..was_for).contains(&left), "{left}");
}

/// An end joins again whenever its control socket comes back, and keeps its relay link. While
/// a pin that came back runs, that link may be alive and nobody has seen `/derp` carry the
/// pair. So the join of either end pushes nothing. Its netmap has the DERP verdict, which is
/// all that an end which restarted needs.
#[tokio::test]
async fn a_join_inside_a_pin_that_is_back_gets_no_push() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321rejoin").await;
    a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;
    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert_eq!(at, ["derp"], "the pin is back");
    }

    for (end, about, seed) in [(0, b_id, 4), (1, a_id, 5)] {
        ws[end] = connect_agent(&app, &tokens[end]).await;
        let netmap = join_derp(&mut ws[end], seed, true).await;
        let peers = netmap["peers"].as_array().unwrap();
        let row = peers.iter().find(|p| p["node_id"] == about.to_hex());
        assert_eq!(row.unwrap()["relay_strategy"], "derp", "end {end}");
        let pushed = pin(&mut ws[end], Duration::from_secs(2)).await;
        assert_eq!(pushed, None, "end {end}");
    }
}

/// The twin: a pin that has stood since the third dead link is pushed at a join, as it always
/// was, to either end and for the time that it has left.
#[tokio::test]
async fn a_join_inside_an_ordinary_pin_is_told_of_it() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321ordinary").await;
    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[0], b_id, false).await;
    let (_, was_for) = pin(&mut ws[1], FIVE_S).await.expect("pinned");
    quiet(&mut ws).await;

    for (end, about, seed) in [(0, b_id, 4), (1, a_id, 5)] {
        ws[end] = connect_agent(&app, &tokens[end]).await;
        join_derp(&mut ws[end], seed, true).await;
        let (peer, left) = pin(&mut ws[end], FIVE_S).await.expect("the pin");
        assert_eq!(peer, about.to_hex());
        assert!((was_for - 60_000..was_for).contains(&left), "{left}");
    }
}

/// A `/derp` can register and carry nothing. What it sends by itself says nothing of the way
/// back, a Pong that nobody asked for included, so the pin stays ended until it answers the
/// server's Ping.
#[tokio::test]
async fn a_derp_that_does_not_answer_brings_no_pin_back() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321mute").await;
    a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;

    let mut derp_a = derp_registers(&app, &tokens[0], a_id, 4).await;
    for sent in [
        Message::Binary(vec![9; 40].into()),
        Message::Ping(Vec::new().into()),
        Message::Pong(Vec::new().into()),
    ] {
        derp_a.send(sent).await.unwrap();
    }
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert!(at.is_empty(), "it has not answered: {at:?}");
    }
    answer(&mut derp_a).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert_eq!(at, ["derp"], "now it has");
    }
}

/// The verdict that brings the pin back goes with it. Nothing else happens to the pair, and
/// both ends hear of the tier that is their own once the half hour is over. Two seconds behind
/// its end, since an end counts its copy of the pin from when that arrived.
#[tokio::test]
async fn the_verdict_of_a_pin_that_is_back_ends_with_the_pin() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321over").await;
    let fifteen_s = Duration::from_secs(15);
    let over = Instant::now() + fifteen_s;
    pinned_with(&app, a_id, b_id, fifteen_s);
    a_reports(&mut ws, a_id, b_id).await;
    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert_eq!(at, ["derp"], "the pin is back");
    }

    let twenty_s = Duration::from_secs(20);
    for (end, about) in [(0, b_id), (1, a_id)] {
        let verdict = verdict_for(&mut ws[end], about, twenty_s).await;
        assert!(
            verdict
                .as_deref()
                .is_some_and(|v| v.starts_with("single-relay")),
            "end {end}, once the pin is over: {verdict:?}"
        );
        let behind = over.elapsed();
        assert!(
            behind >= Duration::from_secs(2),
            "end {end} may still hold its copy of the pin: {behind:?}"
        );
    }
}

/// A pair on an org relay has a link that the verdict names, and only a push could bring the
/// pin back over it, by taking that link down. So the pair keeps its link, and hears nothing.
#[tokio::test]
async fn a_pair_on_an_org_relay_gets_no_pin_back() {
    let mut rig = Rig::up("i5321org", true, Some(true)).await;
    rig.arm().await;
    let Rig { app, a_token, .. } = rig;
    let (a_id, b_id) = (oid(&rig.a_node), oid(&rig.b_node));
    let (mut ws, _relay) = (vec![rig.a, rig.b], rig.r);
    // Both ends ride DERP as well, under the keys that they joined with.
    for (end, seed) in [(0, 1), (1, 2)] {
        let rides_one = serde_json::json!({ "supports_org_relay": true, "org_primary": true });
        join_derp_saying(&mut ws[end], seed, true, rides_one).await;
    }
    quiet(&mut ws).await;

    a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;
    let session = || net(&app).org_relay.active_session(&pair_key(a_id, b_id));
    assert!(session().is_some(), "the pair is on an org relay");
    let _derp_a = derp_answers(&app, &a_token, a_id, 1).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert!(at.is_empty(), "{at:?}");
    }
    assert!(session().is_some());
}

/// The other end has been released since the pin ended. The end whose `/derp` is back was
/// told to drop it, and hears no more of it.
#[tokio::test]
async fn a_pin_with_a_released_peer_does_not_come_back() {
    let app = TestApp::spawn().await;
    let name = "i5321gone";
    let seeded = app.seed_tenant(name).await;
    let (mut ws, a_id, b_id, tokens) = a_pair_in(&app, &seeded, name, true).await;
    a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;
    let b = live_node(&app, oid(&seeded.tenant_id), &format!("{name}-b")).await;
    let released = release_overlay_node(net(&app), &b, "test").await;
    assert!(released.is_some());
    quiet(&mut ws).await;

    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    let at_a = heard(&mut ws[0], b_id, Duration::from_secs(3)).await;
    assert!(at_a.is_empty(), "{at_a:?}");
}

/// A pin is its pair's. When a third node of the org has a `/derp` that answers, nobody hears
/// of a pin, and the pair's one return is still to come: with the `/derp` of the end that
/// reported.
#[tokio::test]
async fn a_third_nodes_derp_leaves_the_pair_alone() {
    let app = TestApp::spawn().await;
    let name = "i5321third";
    let seeded = app.seed_tenant(name).await;
    let (mut ws, a_id, b_id, tokens) = a_pair_in(&app, &seeded, name, true).await;
    let machine = format!("{name}-c");
    let (_, token) = enroll(&app, &seeded, &machine).await;
    let mut third = connect_agent(&app, &token).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    join_derp(&mut third, 6, true).await;
    let c = live_node(&app, oid(&seeded.tenant_id), &machine).await;
    a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;

    let _derp_c = derp_answers(&app, &token, c.id.unwrap(), 6).await;
    for node in ws.iter_mut().chain([&mut third]) {
        let pushed = pins_and_grants(node, Duration::from_secs(2)).await;
        assert!(pushed.is_empty(), "{pushed:?}");
    }
    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert_eq!(at, ["derp"]);
    }
}

/// Neither end may be without `/derp` when the pin comes back. B has reported as well, so A's
/// `/derp` brings nothing back, and B's does. A has restarted in between and holds no
/// copy any more: it hears of the pin all the same.
#[tokio::test]
async fn a_pin_is_back_only_once_both_ends_hold_derp() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321two").await;
    a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;
    relay_request_reporting(&mut ws[1], a_id, true).await;
    assert!(granted(&mut ws[1], FIVE_S).await);
    ws[0] = connect_agent(&app, &tokens[0]).await;
    join_derp(&mut ws[0], 4, true).await;
    quiet(&mut ws).await;

    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert!(!at.contains(&"derp".to_string()), "B has none: {at:?}");
    }
    let _derp_b = derp_answers(&app, &tokens[1], b_id, 5).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert_eq!(at, ["derp"]);
    }
}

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

/// The server has come to the read that is held.
async fn has_come_to_it(stall: &MongoStall) {
    for _ in 0..100 {
        if stall.waiting() > 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nobody reads what is held");
}

/// The verdict on each of `peers` in every netmap and delta that reaches this end within
/// `wait` and has a row for one of them: an agent goes by the one that came last. Empty for a
/// peer that has no row in it.
async fn verdicts<const N: usize>(
    ws: &mut Ws,
    peers: [ObjectId; N],
    wait: Duration,
) -> Vec<[String; N]> {
    let mut all = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    while let Ok(Some(Ok(m))) = tokio::time::timeout_at(deadline, ws.next()).await {
        let Message::Text(txt) = m else { continue };
        let v: serde_json::Value = serde_json::from_str(&txt).unwrap();
        let rows = match v["t"].as_str().unwrap_or_default() {
            "rc:overlay.netmap" => &v["peers"],
            "rc:overlay.netmap_delta" => &v["upserts"],
            _ => continue,
        };
        let on = |peer: ObjectId| {
            let mut rows = rows.as_array().into_iter().flatten();
            let row = rows.find(|row| row["node_id"] == peer.to_hex());
            row.map(|row| row["relay_strategy"].as_str().unwrap_or("none").into())
                .unwrap_or_default()
        };
        let here = peers.map(on);
        if here.iter().any(|verdict: &String| !verdict.is_empty()) {
            all.push(here);
        }
    }
    all
}

/// Four nodes of one org, A to D in the order they joined. A's report has ended the pin of A
/// and B. The pin of B and C stands.
struct TwoPins {
    app: TestApp,
    stall: MongoStall,
    ws: Vec<Ws>,
    ids: Vec<ObjectId>,
    tokens: Vec<String>,
    org: ObjectId,
}

impl TwoPins {
    async fn up(name: &str) -> Self {
        let (app, stall) = on_a_database_that_waits().await;
        let seeded = app.seed_tenant(name).await;
        let (mut ws, a, b, mut tokens) = a_pair_in(&app, &seeded, name, true).await;
        let mut ids = vec![a, b];
        for (node, seed) in [("c", 6), ("d", 7)] {
            let machine = format!("{name}-{node}");
            let (_, token) = enroll(&app, &seeded, &machine).await;
            let mut socket = connect_agent(&app, &token).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            join_derp(&mut socket, seed, true).await;
            let row = live_node(&app, oid(&seeded.tenant_id), &machine).await;
            ids.push(row.id.unwrap());
            ws.push(socket);
            tokens.push(token);
        }
        a_pin_that_a_ended(&app, &mut ws, a, b).await;
        after_dead_links(&app, b, ids[2], 2);
        relay_request_reporting(&mut ws[2], b, false).await;
        assert!(pin(&mut ws[1], FIVE_S).await.is_some(), "B and C");
        quiet(&mut ws).await;
        Self {
            app,
            stall,
            ws,
            ids,
            tokens,
            org: oid(&seeded.tenant_id),
        }
    }

    /// The server reads the network for B, and waits at a read that the cell holds. Now the
    /// pin of A and B comes back and the one of B and C ends, on the server alone: what it has
    /// to say of them comes behind this reading. The rows that are made from the reading say
    /// what stands when they go out, and the ones behind them do not take it back.
    async fn the_rows_for_b_say_what_stands(mut self) {
        let [a, b, c] = [self.ids[0], self.ids[1], self.ids[2]];
        has_come_to_it(&self.stall).await;
        let _derp_a = derp_answers(&self.app, &self.tokens[0], a, 4).await;
        relay_request_reporting(&mut self.ws[2], b, true).await;
        self.the_server_has(b, a, "derp").await;
        self.the_server_has(b, c, "single-relay").await;
        assert!(self.stall.waiting() > 0, "the reading still waits");

        self.stall.release();
        let three_s = Duration::from_secs(3);
        let told = verdicts(&mut self.ws[1], [a, c], three_s).await;
        assert!(!told.is_empty(), "B got no row of either");
        for [on_a, on_c] in &told {
            assert!(
                (on_a.is_empty() || on_a == "derp")
                    && (on_c.is_empty() || on_c.starts_with("single-relay")),
                "B's words on A and C, in their order: {told:?}"
            );
        }
        let first = &told[0];
        assert!(first.iter().all(|v| !v.is_empty()), "{told:?}");
    }

    /// The verdict of a pair, as the server would stamp it now, begins with `verdict`.
    async fn the_server_has(&self, to: ObjectId, about: ObjectId, verdict: &str) {
        let nodes = &net(&self.app).overlay_nodes;
        let to = nodes.base.find_by_id(to).await.unwrap();
        let about = nodes.base.find_by_id(about).await.unwrap();
        for _ in 0..60 {
            let now = server_relay_verdict(net(&self.app), &to, &about);
            let now = serde_json::to_value(now).unwrap();
            if now.as_str().is_some_and(|now| now.starts_with(verdict)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the server's verdict is not {verdict}");
    }
}

/// Reads lie between the rows of a joining node's netmap and its way out. The last of them,
/// the network's address blocks, waits here.
#[tokio::test]
async fn a_netmap_goes_out_with_the_verdicts_that_stand() {
    let mut pins = TwoPins::up("i5321netmap").await;
    pins.ws[1] = connect_agent(&pins.app, &pins.tokens[1]).await;
    pins.stall.hold("find", "overlay_blocks");
    send_join(&mut pins.ws[1], 5, true, serde_json::json!({})).await;
    pins.the_rows_for_b_say_what_stands().await;
}

/// A node whose own row changed gets its peers' rows back in one message, made from one
/// reading of the network. The part of it that says who is there waits here.
#[tokio::test]
async fn the_rows_of_a_change_go_back_with_the_verdicts_that_stand() {
    let mut pins = TwoPins::up("i5321change").await;
    let network = network_of(&pins.app, pins.ids[1]).await;
    let nodes = net(&pins.app).network_reads.nodes(pins.org, network).await;
    let devices = nodes.unwrap().into_iter().map(|n| match n.node_ref {
        NodeRef::Agent { agent_id } => agent_id,
        other => panic!("{other:?}"),
    });
    let all = doc! { "_id": { "$in": devices.collect::<Vec<_>>() } };
    pins.stall.hold_where("find", "agents", all);
    send_srflx(&mut pins.ws[1], 5).await;
    pins.the_rows_for_b_say_what_stands().await;
}

/// The pin comes back on a task that outlives the socket whose answer began it. A `/derp`
/// that is gone again by the time the pair's rows are read brings none back, and that was not
/// the pin's one return: the next `/derp` that answers is.
#[tokio::test]
async fn a_derp_that_is_gone_again_brings_no_pin_back() {
    let (app, stall) = on_a_database_that_waits().await;
    let name = "i5321gone2";
    let seeded = app.seed_tenant(name).await;
    let (mut ws, a_id, b_id, tokens) = a_pair_in(&app, &seeded, name, true).await;
    a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;

    let both = doc! { "_id": { "$in": [a_id, b_id] } };
    stall.hold_where("find", "overlay_nodes", both);
    let derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    has_come_to_it(&stall).await;
    drop(derp_a);
    wait_derp(&app, network_of(&app, a_id).await, [4; 32], false).await;
    stall.release();
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert!(at.is_empty(), "the /derp is gone: {at:?}");
    }

    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert_eq!(at, ["derp"], "it is back to stay");
    }
}

/// A report can come in behind the registration it was sent before. That `/derp` is up, so
/// the report ends no pin: the request it came with is answered by the rest of the pin, which
/// takes the slot of that request at the asking end, and the other end keeps its own.
#[tokio::test]
async fn a_report_behind_the_registration_ends_no_pin() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321behind").await;
    let _derp_a = derp_registers(&app, &tokens[0], a_id, 4).await;
    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[1], a_id, false).await;
    let (_, was_for) = pin(&mut ws[1], FIVE_S).await.expect("pinned");
    quiet(&mut ws).await;

    relay_request_reporting(&mut ws[0], b_id, true).await;
    let two_s = Duration::from_secs(2);
    for (end, about) in [(0, b_id), (1, a_id)] {
        let (peer, left) = pin(&mut ws[end], two_s).await.expect("the rest of the pin");
        assert_eq!(peer, about.to_hex());
        assert!((was_for - 60_000..was_for).contains(&left), "{left}");
    }
    assert!(!granted(&mut ws[0], Duration::from_secs(1)).await);
}

/// The server holds the pair on `/derp`, and A gets no answer there. Its word ends the pin: A
/// has its own tier again and a relay, and B hears both, as with a report. B says it a moment
/// later and gets its relay too. But A's own `/derp` is up, and neither end holds a copy of
/// the pin any more. So no `/derp` that registers brings it back, and no join speaks of it.
#[tokio::test]
async fn a_word_that_nobody_answers_ends_the_pin_for_good() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321word").await;
    after_dead_links(&app, a_id, b_id, 2);
    relay_request_reporting(&mut ws[0], b_id, false).await;
    assert!(pin(&mut ws[1], FIVE_S).await.is_some(), "pinned");
    quiet(&mut ws).await;

    relay_request_unanswered(&mut ws[0], b_id).await;
    let [at_a, at_b] = both_hear(&mut ws, a_id, b_id).await;
    assert_eq!(at_a, ["single-relay-anchor", "grant"]);
    assert_eq!(at_b, ["single-relay-dialer", "pin ends"]);
    relay_request_unanswered(&mut ws[1], a_id).await;
    let [at_a, at_b] = both_hear(&mut ws, a_id, b_id).await;
    assert!(at_a.is_empty(), "{at_a:?}");
    assert_eq!(at_b, ["grant"]);

    let _derp_a = derp_answers(&app, &tokens[0], a_id, 4).await;
    let _derp_b = derp_answers(&app, &tokens[1], b_id, 5).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert!(at.is_empty(), "the pin is over: {at:?}");
    }
    for (end, about, seed) in [(0, b_id, 4), (1, a_id, 5)] {
        ws[end] = connect_agent(&app, &tokens[end]).await;
        let netmap = join_derp(&mut ws[end], seed, true).await;
        assert_eq!(netmap["network"]["takes_derp_unanswered"], true);
        let peers = netmap["peers"].as_array().unwrap();
        let row = peers.iter().find(|p| p["node_id"] == about.to_hex());
        assert_ne!(row.unwrap()["relay_strategy"], "derp", "end {end}");
        let pushed = pin(&mut ws[end], Duration::from_secs(2)).await;
        assert_eq!(pushed, None, "end {end}");
    }
}

/// A request with that word is no dead link: a pair with two of them is not pinned by it. But
/// the word is taken eight times in ten minutes, whichever end says it. The ninth request is
/// one like any other, and so the third dead link pins the pair. That pin stands, whatever
/// either end says of it.
#[tokio::test]
async fn the_word_is_no_dead_link_and_is_taken_only_so_often() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id) = a_pair(&app, "i5321often").await;
    after_dead_links(&app, a_id, b_id, 2);
    let about = [b_id, a_id];
    for word in 0..8 {
        let end = word % 2;
        relay_request_unanswered(&mut ws[end], about[end]).await;
        assert_eq!(
            next_pin_or_grant(&mut ws[end], FIVE_S).await.as_deref(),
            Some("rc:overlay.relay_grant"),
            "word {word}"
        );
    }
    for end in 0..2 {
        quiet(&mut ws).await;
        relay_request_unanswered(&mut ws[end], about[end]).await;
        for at in both_hear(&mut ws, a_id, b_id).await {
            assert_eq!(at, ["pin", "derp"], "end {end} asks");
        }
    }
}

/// A pair that reports nothing, which is every pair whose `/derp` works, gets what it
/// got before: a grant for each of the first dead links, the pin with the third, the rest
/// of that pin when an end asks during it, and never one of no length.
#[tokio::test]
async fn a_pair_that_reports_nothing_is_pinned_as_before() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id) = a_pair(&app, "i5321same").await;
    let a_moment = Duration::from_secs(1);

    for dead_links in 0..2 {
        after_dead_links(&app, a_id, b_id, dead_links);
        relay_request_reporting(&mut ws[0], b_id, false).await;
        assert!(granted(&mut ws[0], FIVE_S).await, "{dead_links}");
        assert_eq!(pin(&mut ws[1], a_moment).await, None, "{dead_links}");
    }

    after_dead_links(&app, a_id, b_id, 2);
    for asks in 0..2 {
        quiet(&mut ws).await;
        relay_request_reporting(&mut ws[asks], [b_id, a_id][asks], false).await;
        for (end, about) in [(0, b_id), (1, a_id)] {
            let (peer, ttl_ms) = pin(&mut ws[end], FIVE_S).await.expect("pinned");
            assert_eq!(peer, about.to_hex());
            assert!(
                (HALF_AN_HOUR_MS - 60_000..=HALF_AN_HOUR_MS).contains(&ttl_ms),
                "{ttl_ms}"
            );
        }
        assert!(!granted(&mut ws[asks], a_moment).await, "and no relay");
    }
}
