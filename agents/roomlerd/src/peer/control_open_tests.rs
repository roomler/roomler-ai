// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5220 — what a session's `control` channel is told once, at its opening,
//! with the opening held back.
//!
//! webrtc-rs hands a channel to `on_data_channel` before the channel is open,
//! and opens it once that callback has returned. A message sent in between is
//! refused (`ErrClosedPipe`), and what is sent once is then lost.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::sync::{Mutex, mpsc};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;

use super::once_control_opens;

/// How long the channel is known to the device and not open yet.
const HELD: Duration = Duration::from_millis(300);

/// The device's end of a viewer's `control` channel, whose opening is held for
/// [`HELD`], and what the viewer hears on it.
struct Held {
    pcs: [Arc<RTCPeerConnection>; 2],
    stash: Arc<Mutex<Option<Arc<RTCDataChannel>>>>,
    /// Whether the stash held the channel while it was not open.
    stashed_early: mpsc::UnboundedReceiver<bool>,
    heard: mpsc::UnboundedReceiver<String>,
}

async fn held_open() -> Held {
    // #4500 — loopback only.
    let pc = || async {
        let pc = crate::test_net::api()
            .new_peer_connection(RTCConfiguration::default())
            .await;
        Arc::new(pc.expect("a peer connection"))
    };
    let (viewer, device) = (pc().await, pc().await);
    let control = viewer.create_data_channel("control", None).await;
    let (heard_tx, heard) = mpsc::unbounded_channel();
    control
        .expect("a data channel")
        .on_message(Box::new(move |msg| {
            let _ = heard_tx.send(String::from_utf8_lossy(&msg.data).into_owned());
            Box::pin(async {})
        }));
    let stash = Arc::new(Mutex::new(None));
    let (early_tx, stashed_early) = mpsc::unbounded_channel();
    let for_device = Arc::clone(&stash);
    device.on_data_channel(Box::new(move |dc| {
        let (stash, early) = (Arc::clone(&for_device), early_tx.clone());
        Box::pin(async move {
            once_control_opens(
                &dc,
                bson::oid::ObjectId::new(),
                Arc::clone(&stash),
                Arc::default(),
            );
            tokio::time::sleep(HELD).await;
            assert_ne!(dc.ready_state(), RTCDataChannelState::Open, "held");
            let _ = early.send(stash.lock().await.is_some());
        })
    }));
    // Every candidate travels in the SDP.
    let offer = viewer.create_offer(None).await.expect("an offer");
    let mut gathered = viewer.gathering_complete_promise().await;
    viewer.set_local_description(offer).await.expect("set");
    let _ = gathered.recv().await;
    let offer = viewer.local_description().await.expect("an offer");
    device.set_remote_description(offer).await.expect("set");
    let answer = device.create_answer(None).await.expect("an answer");
    let mut gathered = device.gathering_complete_promise().await;
    device.set_local_description(answer).await.expect("set");
    let _ = gathered.recv().await;
    let answer = device.local_description().await.expect("an answer");
    viewer.set_remote_description(answer).await.expect("set");
    Held {
        pcs: [viewer, device],
        stash,
        stashed_early,
        heard,
    }
}

/// The viewer hears the session's carrier, which this sends once at the opening,
/// and a state sent once by one who waits for the channel in the stash, as the
/// arbiter does with `rc:control.state`.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_told_once_at_the_opening_waits_for_it() {
    let mut held = held_open().await;
    let stash = Arc::clone(&held.stash);
    let sent = tokio::spawn(async move {
        loop {
            if let Some(dc) = stash.lock().await.clone() {
                return dc.send_text(r#"{"t":"the state"}"#).await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let mut missing = vec!["rc:carrier", "the state"];
    let wait = Duration::from_secs(10);
    while !missing.is_empty() {
        let Ok(Some(text)) = tokio::time::timeout(wait, held.heard.recv()).await else {
            break;
        };
        let frame: Value = serde_json::from_str(&text).expect("JSON");
        missing.retain(|t| frame["t"] != *t);
    }
    let sent = tokio::time::timeout(wait, sent).await;
    let early = held.stashed_early.recv().await;
    for pc in &held.pcs {
        let _ = pc.close().await;
    }
    assert!(
        missing.is_empty(),
        "the viewer never heard {missing:?}; the state's send: {sent:?}"
    );
    assert_eq!(
        early,
        Some(false),
        "no channel in the stash before it is open"
    );
}
