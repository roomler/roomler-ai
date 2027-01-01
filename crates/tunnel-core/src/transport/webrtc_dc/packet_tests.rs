// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5063, #4961: what a tunnel peer puts on the wire fits the paths a tunnel
//! has to cross. Two peers on [`TunnelPeer`]'s own engine, on a virtual
//! network whose router drops every datagram larger than the path carries, as
//! a path does where no "packet too big" comes back.

use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, mpsc};
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::util::vnet::chunk::Chunk;
use webrtc::util::vnet::net::{Net, NetConfig};
use webrtc::util::vnet::router::{Router, RouterConfig};

use super::*;

/// The largest UDP payload a 1,280 B IPv6 path carries through TURN: 1,280
/// less the IPv6 header (40), UDP (8) and TURN's ChannelData header (4).
const RELAYED_1280: usize = 1_280 - 40 - 8 - 4;
/// The largest UDP payload an IPv6 path of 1,313 B carries: webrtc-sctp's own
/// full packet (1,228) in its DTLS record (37) fits it, and nothing larger.
const FITS_A_FULL_PACKET: usize = 1_228 + 37;
/// How long a cell's messages may take over the 20 ms path.
const BOUND: Duration = Duration::from_secs(10);

/// What the path did with both peers' datagrams.
#[derive(Default)]
pub(super) struct Path {
    dropped: AtomicU64,
    largest_dropped: AtomicUsize,
    largest_passed: AtomicUsize,
}

/// Two tunnel peers on a network whose path drops every UDP payload over
/// `budget`. Neither has heard of the other.
pub(super) async fn apart(budget: usize) -> (Arc<Mutex<Router>>, [TunnelPeer; 2], Arc<Path>) {
    let path = Arc::new(Path::default());
    let router = Arc::new(Mutex::new(
        Router::new(RouterConfig {
            cidr: "1.2.3.0/24".to_owned(),
            min_delay: Duration::from_millis(20),
            ..Default::default()
        })
        .expect("router"),
    ));
    let tap = Arc::clone(&path);
    router
        .lock()
        .await
        .add_chunk_filter(Box::new(move |c: &(dyn Chunk + Send + Sync)| {
            let len = c.user_data().len();
            if len > budget {
                tap.dropped.fetch_add(1, Ordering::SeqCst);
                tap.largest_dropped.fetch_max(len, Ordering::SeqCst);
                return false;
            }
            tap.largest_passed.fetch_max(len, Ordering::SeqCst);
            true
        }))
        .await;
    let mut peers = Vec::new();
    for ip in ["1.2.3.4", "1.2.3.5"] {
        let net = Arc::new(Net::new(Some(NetConfig {
            static_ips: vec![ip.to_owned()],
            ..Default::default()
        })));
        let nic = net.get_nic().expect("nic");
        router
            .lock()
            .await
            .add_net(Arc::clone(&nic))
            .await
            .expect("add");
        nic.lock()
            .await
            .set_router(Arc::clone(&router))
            .await
            .expect("set router");
        // The engine a tunnel peer runs on, moved from loopback, where a
        // test's peer gathers, to the virtual network's one address.
        let mut engine = TunnelPeer::setting_engine(Gather::LoopbackOnly).await;
        let ip: IpAddr = ip.parse().expect("ip");
        engine.set_ip_filter(Box::new(move |a| a == ip));
        engine.set_vnet(Some(net));
        peers.push(TunnelPeer::over(engine, vec![]).await.expect("peer"));
    }
    router.lock().await.start().await.expect("start");
    let peers: [TunnelPeer; 2] = peers.try_into().ok().expect("two peers");
    (router, peers, path)
}

/// The two of [`apart`], joined and with their pools open.
async fn joined(budget: usize) -> (Arc<Mutex<Router>>, [TunnelPeer; 2], Arc<Path>) {
    let (router, peers, path) = apart(budget).await;

    // #5224 — a peer refuses a candidate that comes before its remote
    // description, and each peer has one only: both go over once both
    // descriptions are in place.
    let mut found = Vec::new();
    for peer in &peers {
        let (tx, rx) = mpsc::unbounded_channel();
        peer.on_local_ice_candidate(move |c| {
            let _ = tx.send(c.map(|c| c.to_json().expect("a candidate as JSON")));
            Box::pin(async {})
        });
        found.push(rx);
    }
    let offer = peers[0].create_offer().await.expect("offer");
    let answer = peers[1].accept_offer(&offer.sdp).await.expect("answer");
    peers[0].accept_answer(&answer.sdp).await.expect("answered");
    for (mut found, to) in found.into_iter().zip([1, 0]) {
        // A `None` of the peer's own says that it has gathered them all.
        while let Some(Some(candidate)) = found.recv().await {
            peers[to]
                .add_remote_ice_candidate(candidate)
                .await
                .expect("a candidate is taken");
        }
    }
    for peer in &peers {
        tokio::time::timeout(Duration::from_secs(30), peer.wait_pool_open())
            .await
            .expect("the pool opens: every handshake packet fits the path")
            .expect("pool");
    }
    (router, peers, path)
}

/// Each peer writes `messages` to the other, the lengths in turn over the
/// first two channels of the pool, and waits for the other's. What did not
/// cross, or crossed too large, is the error.
async fn both_ways(budget: usize, messages: &[usize]) -> Result<(), String> {
    let (router, peers, path) = joined(budget).await;
    let sent: usize = messages.iter().sum();
    let mut received = Vec::new();
    for peer in &peers {
        let count = Arc::new(AtomicUsize::new(0));
        for idx in 0..2 {
            let count = Arc::clone(&count);
            peer.dc(idx).expect("a pooled channel").on_message(Box::new(
                move |msg: DataChannelMessage| {
                    count.fetch_add(msg.data.len(), Ordering::SeqCst);
                    Box::pin(async {})
                },
            ));
        }
        received.push(count);
    }
    // On tasks of their own: on a path that carries none of it, a write waits
    // for room for good.
    let writers: Vec<_> = peers
        .iter()
        .map(|peer| {
            let ends = [0, 1].map(|idx| peer.dc(idx).expect("a pooled channel"));
            let messages = messages.to_vec();
            tokio::spawn(async move {
                for (i, len) in messages.iter().enumerate() {
                    ends[i % 2]
                        .send(&Bytes::from(vec![0x4b; *len]))
                        .await
                        .expect("the peer writes");
                }
            })
        })
        .collect();
    let t0 = Instant::now();
    let crossed = || received.iter().all(|r| r.load(Ordering::SeqCst) >= sent);
    while !crossed() && t0.elapsed() < BOUND {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let seen = format!(
        "of {sent} B each way, the peers hold {received:?} after {:?}; the path of {budget} B \
         passed datagrams of up to {} B and dropped {} of up to {} B",
        t0.elapsed(),
        path.largest_passed.load(Ordering::SeqCst),
        path.dropped.load(Ordering::SeqCst),
        path.largest_dropped.load(Ordering::SeqCst),
    );
    let held = crossed() && path.dropped.load(Ordering::SeqCst) == 0;
    for writer in writers {
        writer.abort();
    }
    // A peer must be closed: dropping it frees nothing.
    for peer in &peers {
        let _ = peer.peer_connection().close().await;
    }
    let _ = router.lock().await.stop().await;
    if held { Ok(()) } else { Err(seen) }
}

/// #4961: bulk data, in messages of 100 B to 60 KiB, crosses a 1,280 B IPv6
/// path, relayed as well as direct, and no datagram is larger than it carries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_data_crosses_a_1280_byte_relayed_path() {
    let messages = [
        100,
        1_160,
        1_200,
        4_000,
        16 * 1024,
        60 * 1024,
        333,
        60 * 1024,
    ];
    if let Err(seen) = both_ways(RELAYED_1280, &messages).await {
        panic!("bulk data does not cross: {seen}");
    }
}

/// #5063: small messages bundled behind larger ones cross a path that a full
/// packet of webrtc-sctp's own just fits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bundle_crosses_a_path_that_a_full_packet_just_fits() {
    let messages = [1_150, 50].repeat(40);
    if let Err(seen) = both_ways(FITS_A_FULL_PACKET, &messages).await {
        panic!("a bundle does not cross: {seen}");
    }
}
