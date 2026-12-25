// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5125 — a device that leaves one release alone, seen from the server: its install
//! failed there twice, or the device rolled back from it.
//!
//! The device says so in its caps (`held_release`) and in its answer to a push
//! (`held_back`). The server rolls apart from the devices, so a device from before the
//! word and one that has it are both here, on raw sockets that say what each says.

use serde_json::{Value, json};

use crate::fixtures::test_app::TestApp;
use crate::push_deadline_tests::{beat, caps, connect, device, push};
use crate::tunnel_tests::{enroll_agent, read_until, wait_agent_online};

const UPDATE: &str = "rc:agent.update";

/// What a device of 0.4.255 reports after an install of 0.4.256 that failed: the words
/// a server knew before the held release.
fn report() -> Value {
    let answered = json!({
        "push_id": "6750a1b2c3d4e5f6a7b8c9d0", "state": "held_back", "version": "0.4.256",
    });
    let mut caps = caps(&["exec", "update-wait"], Some(answered));
    caps["last_install"] = json!({
        "status": "InstallerFailed", "expected_version": "agent-v0.4.256",
        "started_unix": 1_796_000_000u64, "finished_unix": 1_796_000_060u64,
    });
    caps["crash_health"] = json!({
        "state": "ok", "crashes": 0, "window_secs": 600, "last_known_good": "0.4.255",
    });
    caps
}

/// [`report`], from a device that holds 0.4.256 back.
fn holding() -> Value {
    let mut caps = report();
    caps["held_release"] = json!({
        "version": "0.4.256", "cause": "install_failed", "tries": 2,
        "since_unix": 1_796_000_060u64,
    });
    caps
}

/// The words of `said` that the device's row does not show as they were said, once the
/// row is online.
async fn lost(
    app: &TestApp,
    t: &crate::fixtures::seed::SeededTenant,
    id: &str,
    said: &Value,
) -> Vec<String> {
    let mut lost = Vec::new();
    // A beat's caps reach the row a moment after the frame: 5 s at most.
    for _ in 0..25 {
        let (status, row) = device(app, t, id).await;
        assert_eq!(status, 200, "{row}");
        let shown = &row["capabilities"];
        lost = said
            .as_object()
            .unwrap()
            .iter()
            .filter(|(word, value)| shown[word.as_str()] != **value)
            .map(|(word, _)| word.clone())
            .collect();
        if lost.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    lost
}

/// The word reaches the row with the hello, costs none of the words beside it, and goes
/// with the first beat that no longer says it.
#[tokio::test]
async fn the_held_release_reaches_the_row_and_costs_no_other_word() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("i5125-word").await;
    let (id, token) = enroll_agent(&app, &t, "i5125-word", "Held Box").await;
    let mut ws = connect(&app, &token, "Held Box", holding()).await;
    wait_agent_online(&app, &t, &id).await;
    assert_eq!(lost(&app, &t, &id, &holding()).await, [""; 0]);

    let mut cleared = report();
    cleared["held_release"] = Value::Null;
    beat(&mut ws, report()).await;
    assert_eq!(lost(&app, &t, &id, &cleared).await, [""; 0]);
}

/// A push that names no release is refused while the held one is the newest, with the
/// reason and its own code, on one device and in a bulk. A push that names it passes,
/// and so does any push once a newer release is out: the release that fixes it reaches
/// the device by the same button. A device from before the word beside it, on the same
/// server, takes every push as it did.
#[tokio::test]
async fn a_held_release_refuses_an_unpinned_push_until_a_newer_one_is_out() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("i5125-push").await;
    let (held, token) = enroll_agent(&app, &t, "i5125-held", "Held Box").await;
    let mut held_ws = connect(&app, &token, "Held Box", holding()).await;
    let (older, token) = enroll_agent(&app, &t, "i5125-older", "Older Box").await;
    let mut older_ws = connect(&app, &token, "Older Box", report()).await;
    wait_agent_online(&app, &t, &held).await;
    wait_agent_online(&app, &t, &older).await;

    let newest = |tag: &str| {
        let releases = json!([{ "tag_name": tag }, { "tag_name": "setup-v9.9.9" }]);
        let cache = app.state.fleet().releases_cache.clone();
        async move { cache.store(serde_json::from_value(releases).unwrap()).await }
    };
    let (one, all) = (format!("{held}/update"), "update");
    let codes = |answer: &Value| {
        let of = |id: &str| {
            let rows = answer["results"].as_array().expect("results");
            let row = rows.iter().find(|r| r["agent_id"] == id).expect("a row");
            (row["delivered"].clone(), row["refused_code"].clone())
        };
        [of(&held), of(&older)]
    };
    let sent = (json!(true), Value::Null);

    newest("agent-v0.4.256").await;
    let (status, answer) = push(&app, &t, &one, json!({})).await;
    assert_eq!(status, 409, "{answer}");
    let said = answer.to_string();
    assert!(said.contains("holds 0.4.256 back"), "{said}");
    // The way out is at the device: no push from the page or this route names a version for
    // the admin, and the CLI may be off here.
    assert!(said.contains("roomlerd self-update --retry-held"), "{said}");
    assert!(!said.contains("--pin"), "{said}");
    let (status, answer) = push(&app, &t, all, json!({})).await;
    assert_eq!(status, 200, "{answer}");
    let refused = (json!(false), json!("held_back"));
    assert_eq!(codes(&answer), [refused, sent.clone()], "{answer}");
    let frame = read_until(&mut older_ws, UPDATE).await.expect("pushed");
    assert_eq!(frame["pin"], Value::Null, "{frame}");

    // Named, it is an admin's word that this release is to be tried there again. It is
    // also the first frame the held device gets: the refused ones never left.
    let (status, answer) = push(&app, &t, &one, json!({ "pin": "agent-v0.4.256" })).await;
    assert_eq!(status, 200, "{answer}");
    let frame = read_until(&mut held_ws, UPDATE).await.expect("pushed");
    assert_eq!(frame["pin"], "agent-v0.4.256", "{frame}");

    newest("agent-v0.4.257").await;
    let (status, answer) = push(&app, &t, all, json!({})).await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(codes(&answer), [sent.clone(), sent], "{answer}");
    for ws in [&mut held_ws, &mut older_ws] {
        assert!(read_until(ws, UPDATE).await.is_some(), "pushed");
    }
}
