// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! #3962 — a consent question that no surface on the device could show: the
//! viewer is told at once, and the question keeps its window, through a real
//! server, real WebSockets and a real MongoDB.
//!
//! The device says `rc:consent.no_surface`, and the server relays it to the
//! viewer whose question it is. It is no answer: someone at the device can
//! still approve with `roomlerd consent`, whose `rc:consent` then decides as
//! it always did. Which viewers do not hear it is the hub's
//! (`the_no_surface_notice_is_not_relayed_where_it_would_say_more_than_today`).

use serde_json::json;

use crate::rc_resume_claim_tests::{QUIET, WITHIN, enroll, hello, next_of, one};
use crate::rc_resume_rejoin_tests::{controller, request, send};

/// The viewer hears the notice at once and once, nothing ends, and the answer
/// given at the device afterwards starts the session.
#[tokio::test]
async fn the_viewer_is_told_that_nothing_showed_its_question_and_an_approve_still_counts() {
    let app = one(0).await;
    let seeded = app.seed_tenant("i3962told").await;
    let (agent_id, token) = enroll(&app, &seeded, "i3962-told").await;
    let mut agent = hello(&app, &token, &[], &[]).await;
    let mut ctl = controller(&app, &seeded.admin.access_token).await;
    let created = request(&mut ctl, agent_id, None).await;
    assert_eq!(created["t"], "rc:session.created", "{created}");
    let sid = created["session_id"].clone();
    next_of(&mut agent, "rc:request", WITHIN)
        .await
        .expect("the device is asked");

    let notice = json!({ "t": "rc:consent.no_surface", "session_id": sid });
    send(&mut agent, notice.clone()).await;
    let told = next_of(&mut ctl, "rc:consent.no_surface", WITHIN)
        .await
        .expect("the viewer is told at once");
    assert_eq!(told, notice, "the fact alone");

    send(&mut agent, notice).await;
    assert!(
        next_of(&mut ctl, "rc:consent.no_surface", QUIET)
            .await
            .is_none(),
        "once for a question"
    );

    send(
        &mut agent,
        json!({ "t": "rc:consent", "session_id": sid, "granted": true }),
    )
    .await;
    let ready = next_of(&mut ctl, "rc:ready", WITHIN)
        .await
        .expect("the question stood, and its answer counts");
    assert_eq!(ready["session_id"], sid);
}

/// What a device newer than its server relies on: a message the server does
/// not know is dropped, and the device's socket and its question go on. So the
/// notice needs no capability first. Green before the notice existed, when it
/// was itself such a message.
#[tokio::test]
async fn a_message_the_server_does_not_know_costs_the_device_nothing() {
    let app = one(0).await;
    let seeded = app.seed_tenant("i3962old").await;
    let (agent_id, token) = enroll(&app, &seeded, "i3962-old").await;
    let mut agent = hello(&app, &token, &[], &[]).await;
    let mut ctl = controller(&app, &seeded.admin.access_token).await;
    let created = request(&mut ctl, agent_id, None).await;
    assert_eq!(created["t"], "rc:session.created", "{created}");
    let sid = created["session_id"].clone();
    next_of(&mut agent, "rc:request", WITHIN)
        .await
        .expect("the device is asked");

    send(
        &mut agent,
        json!({ "t": "rc:consent.from_a_newer_device", "session_id": sid }),
    )
    .await;
    send(
        &mut agent,
        json!({ "t": "rc:consent", "session_id": sid, "granted": true }),
    )
    .await;
    assert!(
        next_of(&mut ctl, "rc:ready", WITHIN).await.is_some(),
        "the same socket's next frame is taken, and the question is answered"
    );
}
