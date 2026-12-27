// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5321 — the server's half-hour DERP pin (P7), through a real server and two real
//! control sockets. The pin ends on both ends once one of them reports that it cannot
//! hold `/derp`, at the other end's next join if it could not be told at once, and none is
//! set while that report stands, which is until that end's `/derp` registers. That
//! registration also brings the pin back, once and for the rest of its time: the end that
//! reported still holds its copy. For a pair that reports nothing, every push is the one it
//! always got.

use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use futures::StreamExt;
use roomler_ai_mod_network::overlay::{PairChurn, arm_grant, churn_note_request, pair_key};
use tokio_tungstenite::tungstenite::Message;

use crate::agent_presence_tests::{connect_agent, enroll};
use crate::fixtures::test_app::TestApp;
use crate::relay_allowance_tests::{
    Ws, join_derp, live_node, net, oid, recv_t, relay_request_reporting, verdict_for,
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
    let tid = oid(&seeded.tenant_id);
    let machines = [format!("{name}-a"), format!("{name}-b")];
    let mut ws: Vec<Ws> = Vec::new();
    let mut tokens = Vec::new();
    for m in &machines {
        let (_, token) = enroll(app, &seeded, m).await;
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

/// `node`'s `/derp` registers, with the key it joined under: `[seed; 32]`.
async fn derp_registers(app: &TestApp, token: &str, node: ObjectId, seed: u8) -> Ws {
    let network = net(app)
        .overlay_nodes
        .base
        .find_by_id(node)
        .await
        .unwrap()
        .network_id;
    let mut derp = open_derp(app, token).await;
    send_registration(&mut derp, [seed; 32]).await;
    wait_derp(app, network, [seed; 32], true).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    derp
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
/// `/derp` is. So that registration brings the pin back to both: by the verdict, which moves
/// a live relay link only once the peer answers over `/derp`, and with no push, which would
/// take that link down. The rest of the pin is what was left of it. It comes back once: a
/// `/derp` that comes and goes does not move the pair to and fro.
#[tokio::test]
async fn a_pin_is_back_on_both_ends_with_the_reporters_derp() {
    let app = TestApp::spawn().await;
    let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, "i5321again").await;
    let was_for = a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;

    let derp_a = derp_registers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert_eq!(at, ["derp"], "the verdict, and no push");
    }
    relay_request_reporting(&mut ws[1], a_id, false).await;
    let (_, left) = pin(&mut ws[1], FIVE_S).await.expect("the pin stands");
    assert!((was_for - 60_000..was_for).contains(&left), "{left}");
    quiet(&mut ws).await;

    // A's /derp goes, and comes back a second time.
    drop(derp_a);
    let network = net(&app)
        .overlay_nodes
        .base
        .find_by_id(a_id)
        .await
        .unwrap()
        .network_id;
    wait_derp(&app, network, [4; 32], false).await;
    a_reports(&mut ws, a_id, b_id).await;
    let _derp_a = derp_registers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert!(at.is_empty(), "once: {at:?}");
    }
    relay_request_reporting(&mut ws[1], a_id, false).await;
    assert!(granted(&mut ws[1], FIVE_S).await, "the pair is on a relay");
}

/// A request for a relay and the registration that brings the pin back cross each other. The
/// request that is first gets its grant, and the verdict comes behind it, so the end does not
/// stay on the relay alone. The one that is second gets the rest of the pin, and no grant.
#[tokio::test]
async fn a_relay_request_crosses_the_registration() {
    let app = TestApp::spawn().await;
    for request_first in [true, false] {
        let name = format!("i5321cross{request_first}");
        let (mut ws, a_id, b_id, tokens) = a_pair_with_tokens(&app, &name).await;
        a_pin_that_a_ended(&app, &mut ws, a_id, b_id).await;
        let _derp_a;
        if request_first {
            relay_request_reporting(&mut ws[0], b_id, true).await;
            relay_request_reporting(&mut ws[1], a_id, false).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            _derp_a = derp_registers(&app, &tokens[0], a_id, 4).await;
        } else {
            _derp_a = derp_registers(&app, &tokens[0], a_id, 4).await;
            relay_request_reporting(&mut ws[1], a_id, false).await;
        }
        for at in both_hear(&mut ws, a_id, b_id).await {
            if request_first {
                assert_eq!(at, ["grant", "derp"]);
            } else {
                assert_eq!(at, ["derp", "pin", "derp"]);
            }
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

    let _derp_a = derp_registers(&app, &tokens[0], a_id, 4).await;
    for (end, about) in [(0, b_id), (1, a_id)] {
        let (peer, left) = pin(&mut ws[end], FIVE_S).await.expect("the pin is back");
        assert_eq!(peer, about.to_hex());
        assert!((was_for - 60_000..was_for).contains(&left), "{left}");
    }
}

/// Neither end may be without `/derp` when the pin comes back. B has reported as well, so A's
/// registration brings nothing back, and B's does. A has restarted in between and holds no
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

    let _derp_a = derp_registers(&app, &tokens[0], a_id, 4).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert!(!at.contains(&"derp".to_string()), "B has none: {at:?}");
    }
    let _derp_b = derp_registers(&app, &tokens[1], b_id, 5).await;
    for at in both_hear(&mut ws, a_id, b_id).await {
        assert_eq!(at, ["derp"]);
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
