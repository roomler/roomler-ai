// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #5132 — a device on which a release is installed while it still runs the one before
//! it, seen from the server: another program had its `roomlerd.exe` open.
//!
//! The device says so in its caps (`held_file`), whether or not anybody pushed, and in
//! its answer to a push (`waits_for_restart`). The server refuses it nothing: the file
//! can be let go at any moment, and only the device can look.

use serde_json::{Value, json};

use crate::fixtures::test_app::TestApp;
use crate::push_deadline_tests::{beat, caps, connect, device, push, word_until};
use crate::tunnel_tests::{enroll_agent, read_until, wait_agent_online};

/// What such a device's row says of the file, once it says `want`.
async fn file_until(
    app: &TestApp,
    t: &crate::fixtures::seed::SeededTenant,
    id: &str,
    want: &Value,
) {
    let mut last = Value::Null;
    // A beat's caps reach the row a moment after the frame: 5 s at most.
    for _ in 0..25 {
        let (status, row) = device(app, t, id).await;
        assert_eq!(status, 200, "{row}");
        last = row["capabilities"]["held_file"].clone();
        if last == *want {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    panic!("the row says {last}, not {want}");
}

/// The word is on the row with the hello, before any push. Every push reaches the
/// device, on one row and in a bulk, and its answer is shown as it said it. Both words
/// go with the first beat after the restart.
#[tokio::test]
async fn a_release_that_waits_for_its_file_is_told_and_refuses_no_push() {
    let app = TestApp::spawn().await;
    let t = app.seed_tenant("i5132").await;
    let (id, token) = enroll_agent(&app, &t, "i5132", "Held Box").await;
    let verbs = ["exec", "update-wait"];
    let file = json!({ "version": "0.4.256", "file": "held" });
    let waiting = |answer: Option<Value>| {
        let mut caps = caps(&verbs, answer);
        caps["held_file"] = file.clone();
        caps
    };
    let mut ws = connect(&app, &token, "Held Box", waiting(None)).await;
    wait_agent_online(&app, &t, &id).await;
    file_until(&app, &t, &id, &file).await;

    let releases = json!([{ "tag_name": "agent-v0.4.256" }]);
    let cache = app.state.fleet().releases_cache.clone();
    cache.store(serde_json::from_value(releases).unwrap()).await;
    let one = format!("{id}/update");
    for (path, body) in [
        (one.as_str(), json!({})),
        (one.as_str(), json!({ "pin": "agent-v0.4.256" })),
        ("update", json!({})),
    ] {
        let (status, sent) = push(&app, &t, path, body).await;
        assert_eq!(status, 200, "{path}: {sent}");
        let frame = read_until(&mut ws, "rc:agent.update").await.expect("sent");
        let answer = json!({
            "push_id": frame["push_id"], "state": "waits_for_restart", "version": "0.4.256",
        });
        assert!(answer["push_id"].is_string(), "{frame}");
        beat(&mut ws, waiting(Some(answer.clone()))).await;
        word_until(&app, &t, &id, &answer).await;
    }

    beat(&mut ws, caps(&verbs, None)).await;
    file_until(&app, &t, &id, &Value::Null).await;
}
