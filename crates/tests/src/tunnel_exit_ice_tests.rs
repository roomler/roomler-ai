// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5578 — the exit of a `webrtc-dc-v1` session gets the session's ICE servers.
//!
//! The opener gets them in `rc:tunnel.opened`. Its exit gets the same servers,
//! with an account of its own at the relay, in the session's first
//! `rc:tunnel.sdp.offer`, where the org's tunnel policies admit the opener
//! toward it, and the offer goes out without them otherwise. Here over real
//! sockets: a device and a tunnel client open, and the frames are read where the
//! exit reads them.

use crate::fixtures::seed::SeededTenant;
use crate::fixtures::test_app::TestApp;
use crate::tunnel_policy_permission_tests::{Ws, connect_tunnel_client, owner_creates, send};
use crate::tunnel_tests::{
    connect_agent_ws, enroll_agent, enroll_tunnel_client_with_token, read_until, wait_agent_online,
};
use bson::{DateTime, doc, oid::ObjectId};
use roomler_ai_remote_control::{models::TunnelPolicy, turn_creds::TurnConfig};
use serde_json::{Value, json};

/// A relay configured, with a secret made at runtime.
fn relay_on(s: &mut roomler_ai_config::Settings) {
    s.turn.url = Some("turn:relay.example:3478".into());
    s.turn.shared_secret = Some(ObjectId::new().to_hex());
}

/// A device of `org`, connected: its id and its socket.
async fn device(app: &TestApp, org: &SeededTenant, machine: &str) -> (String, Ws) {
    let (id, token) = enroll_agent(app, org, machine, machine).await;
    let ws = connect_agent_ws(app, &token, machine).await;
    wait_agent_online(app, org, &id).await;
    (id, ws)
}

/// A device of `org` that opens tunnels, its hello said.
async fn opener(app: &TestApp, org: &SeededTenant, machine: &str) -> Ws {
    let (_, mut ws) = device(app, org, machine).await;
    send(&mut ws, hello()).await;
    ws
}

fn hello() -> Value {
    json!({
        "t": "rc:tunnel.hello", "role": "client", "version": "0.3.0",
        "supported_transports": ["webrtc-dc-v1"],
    })
}

/// A policy of `org` that lets everybody reach one port at `targets`; its id.
async fn one_port(app: &TestApp, org: &SeededTenant, targets: Value) -> String {
    let body = json!({
        "name": "one port",
        "subjects": [{ "kind": "all_users" }],
        "targets": targets,
        "allowlist": [{
            "host_pattern": { "kind": "exact", "value": "db" },
            "port_range": { "low": 5432, "high": 5432 }
        }],
    });
    owner_creates(app, org, body).await
}

fn at(exit: &str) -> Value {
    json!([{ "kind": "agent_id", "id": exit }])
}

/// Open a session to `exit`; the `rc:tunnel.opened` its opener gets.
async fn open(ws: &mut Ws, exit: &str) -> Value {
    send(
        ws,
        json!({ "t": "rc:tunnel.open", "agent_id": exit, "transport": "webrtc-dc-v1" }),
    )
    .await;
    read_until(ws, "rc:tunnel.opened").await.expect("opened")
}

fn offer(session: &Value, sdp: &str) -> Value {
    json!({ "t": "rc:tunnel.sdp.offer", "session_id": session, "sdp": sdp })
}

/// The next offer `exit` hears, which must be `sdp`'s: the ICE servers in it,
/// `None` when the frame has no field for them.
async fn heard(exit: &mut Ws, sdp: &str) -> Option<Value> {
    let heard = read_until(exit, "rc:tunnel.sdp.offer")
        .await
        .unwrap_or_else(|| panic!("the exit hears the offer {sdp:?}"));
    assert_eq!(heard["sdp"], sdp, "{heard}");
    heard.get("ice_servers").cloned()
}

/// The account in a list of ICE servers: its name without the time it ends, and
/// that time. Its password is the one that belongs to the name, as the relay
/// finds it from its secret.
fn account(app: &TestApp, list: &Value) -> (String, u64) {
    let name = list[1]["username"].as_str().expect("a relay's account");
    let (ends, who) = name.split_once(':').expect("<time>:<who>");
    let ends: u64 = ends.parse().expect("the time it ends");
    let relay = TurnConfig {
        urls: vec![],
        workers: vec![],
        shared_secret: app.settings.turn.shared_secret.clone().expect("a secret"),
        ttl_secs: 0,
    };
    // The signer takes a lifetime and reads the clock itself: asked again where
    // the second turned in between.
    let signed = loop {
        let now = DateTime::now().timestamp_millis() as u64 / 1000;
        let made = relay.issue_with_ttl(who, (ends - now) as u32);
        if made.username.as_deref() == Some(name) {
            break made.credential;
        }
    };
    assert_eq!(list[1]["credential"].as_str(), signed.as_deref(), "{name}");
    (who.to_string(), ends)
}

/// `list` without its accounts: the servers alone.
fn servers(list: &Value) -> Vec<Value> {
    let list = list.as_array().expect("a list");
    list.iter().map(|s| s["urls"].clone()).collect()
}

/// Both kinds of opener, a device and a tunnel client: with the first offer the
/// exit gets the servers its opener got, and an account of its own. Each account
/// has its own password, both are charged to the org and end at the same time,
/// and the exit's name has nothing of the session in it. A second offer of the
/// session carries none.
#[tokio::test]
async fn the_first_offer_brings_the_exit_an_account_of_its_own_and_a_second_one_none() {
    let app = TestApp::spawn_with_settings(relay_on).await;
    let org = app.seed_tenant("t5578-list").await;
    let (exit_id, mut exit) = device(&app, &org, "mach-5578-exit").await;
    one_port(&app, &org, at(&exit_id)).await;
    let from_a_device = opener(&app, &org, "mach-5578-opener").await;
    let (_, token) = enroll_tunnel_client_with_token(&app, &org, "mach-5578-cli", "cli").await;
    let mut from_a_client = connect_tunnel_client(&app, &token).await;
    send(&mut from_a_client, hello()).await;

    for (who, mut ws) in [("device", from_a_device), ("client", from_a_client)] {
        let opened = open(&mut ws, &exit_id).await;
        let session = opened["session_id"].as_str().unwrap();
        send(&mut ws, offer(&opened["session_id"], "first")).await;
        let list = heard(&mut exit, "first").await.expect("a list");
        assert_eq!(servers(&list), servers(&opened["ice_servers"]), "{who}");

        let (openers, openers_end) = account(&app, &opened["ice_servers"]);
        let (exits, exits_end) = account(&app, &list);
        let charged = format!(":org-{}", org.tenant_id);
        assert_eq!(openers, format!("{session}{charged}"), "{who}");
        let own = exits.strip_suffix(&charged).expect("charged to the org");
        assert!(ObjectId::parse_str(own).is_ok(), "{exits}");
        assert_ne!(own, session, "{who}: an account each");
        assert!(exits_end.abs_diff(openers_end) <= 1, "{who}: one lifetime");

        send(&mut ws, offer(&opened["session_id"], "second")).await;
        assert_eq!(heard(&mut exit, "second").await, None, "{who}");
    }
}

/// With no relay configured the exit gets what its opener gets then: the STUN
/// server alone.
#[tokio::test]
async fn without_a_relay_the_exit_gets_the_stun_server_alone() {
    let app = TestApp::spawn().await;
    let org = app.seed_tenant("t5578-stun").await;
    let (exit_id, mut exit) = device(&app, &org, "mach-5578-stun-exit").await;
    one_port(&app, &org, json!([{ "kind": "all_agents" }])).await;
    let mut ws = opener(&app, &org, "mach-5578-stun-opener").await;
    let opened = open(&mut ws, &exit_id).await;
    send(&mut ws, offer(&opened["session_id"], "first")).await;
    let list = heard(&mut exit, "first").await.expect("a list");
    assert_eq!(list, opened["ice_servers"]);
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    assert!(
        list[0]["urls"][0].as_str().unwrap().starts_with("stun:"),
        "{list:?}"
    );
}

/// The list goes to the exit where a live policy of its own org admits the
/// opener toward it, one port being enough, and the offer goes out without the
/// list in every other case: no policy, one of another exit, one of another org,
/// a deleted one, and policies that cannot be read.
#[tokio::test]
async fn the_offer_goes_out_without_the_list_where_no_policy_admits_its_opener() {
    let app = TestApp::spawn_with_settings(relay_on).await;
    let org = app.seed_tenant("t5578-policy").await;
    let other_org = app.seed_tenant("t5578-other").await;
    let (exit_id, mut exit) = device(&app, &org, "mach-5578-p-exit").await;
    let (elsewhere, _elsewhere) = device(&app, &org, "mach-5578-p-elsewhere").await;
    let mut ws = opener(&app, &org, "mach-5578-p-opener").await;
    let rows = app
        .db
        .collection::<bson::Document>(TunnelPolicy::COLLECTION);

    let mut got = Vec::new();
    let mut this_exits = String::new();
    for case in [
        "none",
        "another exit's",
        "another org's",
        "this exit's",
        "a deleted one",
        "unreadable",
    ] {
        match case {
            "another exit's" => drop(one_port(&app, &org, at(&elsewhere)).await),
            "another org's" => {
                drop(one_port(&app, &other_org, json!([{ "kind": "all_agents" }])).await)
            }
            "this exit's" => this_exits = one_port(&app, &org, at(&exit_id)).await,
            "a deleted one" => {
                let gone = rows
                    .update_one(
                        doc! { "_id": ObjectId::parse_str(&this_exits).unwrap() },
                        doc! { "$set": { "deleted_at": DateTime::now() } },
                    )
                    .await
                    .unwrap();
                assert_eq!(gone.modified_count, 1, "the policy of this exit is deleted");
            }
            "unreadable" => {
                drop(one_port(&app, &org, at(&exit_id)).await);
                let tenant = ObjectId::parse_str(&org.tenant_id).unwrap();
                rows.insert_one(doc! { "tenant_id": tenant, "deleted_at": null, "name": 5 })
                    .await
                    .unwrap();
            }
            _ => {}
        }
        let opened = open(&mut ws, &exit_id).await;
        send(&mut ws, offer(&opened["session_id"], case)).await;
        got.push((case, heard(&mut exit, case).await.is_some()));
    }
    assert_eq!(
        got,
        [
            ("none", false),
            ("another exit's", false),
            ("another org's", false),
            ("this exit's", true),
            ("a deleted one", false),
            ("unreadable", false),
        ],
        "(the policy, whether the exit got the list)"
    );
}

/// An offer that names a session its sender does not hold reaches no exit, and
/// takes nothing from that session: its own opener's offer still brings the list.
#[tokio::test]
async fn an_offer_for_anothers_session_reaches_no_exit_and_takes_nothing() {
    let app = TestApp::spawn_with_settings(relay_on).await;
    let org = app.seed_tenant("t5578-foreign").await;
    let (exit_id, mut exit) = device(&app, &org, "mach-5578-f-exit").await;
    one_port(&app, &org, json!([{ "kind": "all_agents" }])).await;
    let mut ws = opener(&app, &org, "mach-5578-f-opener").await;
    let mut another = opener(&app, &org, "mach-5578-f-another").await;
    let opened = open(&mut ws, &exit_id).await;
    // The sender's own open after it says that its offer has been read.
    send(&mut another, offer(&opened["session_id"], "foreign")).await;
    open(&mut another, &exit_id).await;
    send(&mut ws, offer(&opened["session_id"], "own")).await;
    let list = heard(&mut exit, "own").await.expect("a list");
    assert_eq!(servers(&list), servers(&opened["ice_servers"]));
}
