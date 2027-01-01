// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5480: how long a `webrtc-dc-v1` tunnel takes to open when the exit's first
//! packet reaches the client before the exit's address does over signalling.
//! Two peers on [`super::TunnelPeer`]'s own engine, with its own waits, on a virtual
//! network with 20 ms each way. The rule's own cells are in the vendored
//! webrtc-ice, `src/agent/agent_learnt_remote_test.rs`.

use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use webrtc::ice::candidate::CandidateType;

use super::packet_tests::apart;

/// What webrtc-ice waits before it settles for an address that it knows from a
/// packet alone.
const WAIT_FOR_A_LEARNT_ADDRESS: Duration = Duration::from_secs(1);

/// One tunnel opened from nothing, with the exit's candidates kept from the
/// client until the client has learnt the exit's address from a packet. From
/// the answer to the client's pool open.
async fn opened_with_the_packet_first() -> Duration {
    let (router, [client, exit], _path) = apart(usize::MAX).await;
    let mut found = Vec::new();
    for peer in [&client, &exit] {
        let (tx, rx) = mpsc::unbounded_channel();
        peer.on_local_ice_candidate(move |c| {
            let _ = tx.send(c.map(|c| c.to_json().expect("a candidate as JSON")));
            Box::pin(async {})
        });
        found.push(rx);
    }
    let mut exits = found.pop().expect("the exit's");
    let mut clients = found.pop().expect("the client's");
    let offer = client.create_offer().await.expect("offer");
    let answer = exit.accept_offer(&offer.sdp).await.expect("answer");
    let answered = Instant::now();
    client.accept_answer(&answer.sdp).await.expect("answered");
    while let Some(Some(candidate)) = clients.recv().await {
        exit.add_remote_ice_candidate(candidate)
            .await
            .expect("taken");
    }
    let dtls = client.peer_connection().sctp().transport();
    let learnt = async {
        loop {
            let held = dtls.ice_transport().remote_candidates_stats().await;
            if let Some(first) = held.iter().flatten().next() {
                break first.candidate_type;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let learnt = tokio::time::timeout(Duration::from_secs(10), learnt)
        .await
        .expect("the exit's packet reaches the client");
    assert_eq!(learnt, CandidateType::PeerReflexive, "nobody signalled it");
    while let Some(Some(candidate)) = exits.recv().await {
        client
            .add_remote_ice_candidate(candidate)
            .await
            .expect("taken");
    }
    tokio::time::timeout(Duration::from_secs(30), client.wait_pool_open())
        .await
        .expect("the pool opens")
        .expect("pool");
    let took = answered.elapsed();
    // A peer must be closed: dropping it frees nothing.
    for peer in [&client, &exit] {
        let _ = peer.peer_connection().close().await;
    }
    let _ = router.lock().await.stop().await;
    took
}

/// The client waited that second in every such opening. The best of three, so
/// that a busy machine does not fail the cell: with the wait none is under it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_packet_ahead_of_the_exits_address_adds_no_second() {
    let mut took = Vec::new();
    while took.len() < 3 && !took.iter().any(|t| *t < WAIT_FOR_A_LEARNT_ADDRESS) {
        took.push(opened_with_the_packet_first().await);
    }
    println!("from the answer to the open pool: {took:?}");
    assert!(
        took.iter().any(|t| *t < WAIT_FOR_A_LEARNT_ADDRESS),
        "every opening waited {WAIT_FOR_A_LEARNT_ADDRESS:?} for an address it had: {took:?}"
    );
}
