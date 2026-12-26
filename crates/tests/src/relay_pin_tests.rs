// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5321 — the server's half-hour DERP pin (P7), through a real server and two real
//! control sockets. The pin ends on both ends once one of them reports that it cannot
//! hold `/derp`, and none is set while that report stands. For a pair that reports
//! nothing, every push is the one it always got.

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

const FIVE_S: Duration = Duration::from_secs(5);
const HALF_AN_HOUR_MS: u64 = 1_800_000;

/// Two nodes of one org, joined and quiet: their sockets and their node ids.
async fn a_pair(app: &TestApp, name: &str) -> (Vec<Ws>, ObjectId, ObjectId) {
    let seeded = app.seed_tenant(name).await;
    let tid = oid(&seeded.tenant_id);
    let machines = [format!("{name}-a"), format!("{name}-b")];
    let mut ws: Vec<Ws> = Vec::new();
    for m in &machines {
        let (_, token) = enroll(app, &seeded, m).await;
        ws.push(connect_agent(app, &token).await);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    join_derp(&mut ws[0], 4, true).await;
    join_derp(&mut ws[1], 5, true).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let a = live_node(app, tid, &machines[0]).await.id.unwrap();
    let b = live_node(app, tid, &machines[1]).await.id.unwrap();
    quiet(&mut ws).await;
    (ws, a, b)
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

/// The pins and grants that reach this end within `wait`, in their order.
async fn pins_and_grants(ws: &mut Ws, wait: Duration) -> Vec<String> {
    let mut heard = Vec::new();
    let _ = tokio::time::timeout(wait, async {
        while let Some(Ok(m)) = ws.next().await {
            let Message::Text(txt) = m else { continue };
            let v: serde_json::Value = serde_json::from_str(&txt).unwrap();
            let t = v["t"].as_str().unwrap_or_default();
            if ["rc:overlay.force_derp", "rc:overlay.relay_grant"].contains(&t) {
                heard.push(t.to_string());
            }
        }
    })
    .await;
    heard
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
