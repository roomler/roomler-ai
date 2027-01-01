// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5321 — whole runtimes whose server holds a pair on a `/derp` that nobody answers on:
//! which of the server's messages say that it takes the word for that, and what the loop
//! does with its answer. The computer has no card, so nothing leaves it. Its peer can dial a
//! relay address: a pair in which neither can belongs on `/derp` without a pin as well.

use super::own_addresses_tests::on_loopback;
use super::tests::{IdleTun, net, test_netmap_peer};
use super::*;
use crate::look::Look;
use tokio::net::TcpListener;

/// Longer than two ticks of 5 s on a busy runner.
const LONG: Duration = Duration::from_secs(40);

static NO_CARD: Look<Arc<Adapters>> = Look::new("the network adapters", || {
    Some(Arc::new(Adapters {
        lan: vec![],
        prefixes: vec![],
        own: Default::default(),
    }))
});

/// A node with one peer, and its server.
struct Node {
    events: mpsc::Sender<OverlayEvent>,
    said: mpsc::Receiver<ClientMsg>,
    peer: NetmapPeer,
    _runtime: crate::driver::AbortOnDrop<()>,
}

impl Node {
    fn start() -> Self {
        let (out, said) = mpsc::channel(1024);
        let tun: TunFactory = Box::new(|_, _, _| Ok(Arc::new(IdleTun) as Arc<dyn TunIo>));
        let own = WgKeypair::generate();
        // Its frames go nowhere.
        let (mux, mut frames) = DerpMux::new(own.public.to_bytes());
        tokio::spawn(async move { while frames.recv().await.is_some() {} });
        let mut runtime = OverlayRuntime::new_relay(own, out, tun, 1280);
        runtime.adapters = &NO_CARD;
        runtime.relay_try.derp_mute = Duration::from_millis(100);
        let runtime = runtime.with_derp_mux_factory(Some(Box::new(move || mux)));
        let (events, for_it) = mpsc::channel(16);
        let task = tokio::spawn(runtime.run(for_it, vec![]));
        let ip = Ipv4Addr::new(198, 51, 100, 2);
        Self {
            events,
            said,
            peer: NetmapPeer {
                srflx_endpoints: vec!["192.0.2.7:7".into()],
                supports_relay_single: true,
                ..test_netmap_peer(ObjectId::new(), ip, &WgKeypair::generate())
            },
            _runtime: crate::driver::AbortOnDrop::new(task),
        }
    }

    async fn hears(&self, event: OverlayEvent) {
        self.events.send(event).await.unwrap();
    }

    /// The whole netmap, of a server that takes the word or of one that does not.
    async fn netmap(&self, takes: bool) {
        self.hears(OverlayEvent::Netmap {
            self_ip: "198.51.100.1".into(),
            network: OverlayNetworkInfo {
                cidr: "198.51.100.0/24".into(),
                takes_derp_unanswered: takes,
                ..net()
            },
            peers: vec![self.peer.clone()],
        })
        .await;
    }

    async fn pin(&self, ttl_ms: u64) {
        self.hears(OverlayEvent::ForceDerp {
            peer_node_id: self.peer.node_id,
            ttl_ms,
            derp_url: None,
        })
        .await;
    }

    /// Does it ask for a relay within that time, and say that the peer does not answer?
    async fn says_it(&mut self, within: Duration) -> bool {
        let word = async {
            while let Some(m) = self.said.recv().await {
                if let ClientMsg::OverlayRelayRequest {
                    derp_unanswered: true,
                    ..
                } = m
                {
                    return true;
                }
            }
            false
        };
        tokio::time::timeout(within, word).await.unwrap_or(false)
    }
}

fn run(cell: impl Future<Output = ()>) {
    let _switches = on_loopback();
    let on = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    on.block_on(cell);
    on.shutdown_timeout(Duration::from_secs(5));
}

/// A delta has no word on the server, and so takes none back. The server ends the pin in
/// answer to another end's word as well: that undoes nothing of what this node asked for,
/// and it takes the relay that it is granted.
#[test]
fn a_delta_leaves_the_servers_word_and_the_end_of_a_pin_the_relay() {
    run(async {
        let mut node = Node::start();
        node.netmap(true).await;
        let delta = OverlayEvent::NetmapDelta {
            upserts: vec![node.peer.clone()],
            removes: vec![],
        };
        node.hears(delta).await;
        node.pin(1_800_000).await;
        assert!(node.says_it(LONG).await);

        node.pin(0).await;
        // Over TLS, to a worker the grant names: that binds no UDP socket, which would be
        // on every address and raise a firewall prompt on Windows (#4500).
        let coturn = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = coturn.local_addr().unwrap().port();
        node.hears(OverlayEvent::RelayGrant {
            peer_node_id: node.peer.node_id,
            ice_servers: vec![IceServer {
                urls: vec![format!(
                    "turns:relay.invalid:{port}?transport=tcp&pin=127.0.0.1"
                )],
                username: Some("u".into()),
                credential: Some("c".into()),
            }],
            pair_key: "pair".into(),
        })
        .await;
        let asked = tokio::time::timeout(LONG, coturn.accept()).await;
        assert!(asked.is_ok(), "the grant was for nobody");
    });
}

/// The server is rolled back while the pair is pinned. The node joins it, and from the
/// whole netmap on it says nothing, for as long as the older server is there.
#[test]
fn a_netmap_without_the_word_ends_it() {
    run(async {
        let mut node = Node::start();
        node.netmap(true).await;
        let (outbound, said) = mpsc::channel(1024);
        node.hears(OverlayEvent::Reattach { outbound }).await;
        node.said = said;
        node.netmap(false).await;
        node.pin(1_800_000).await;
        assert!(!node.says_it(Duration::from_secs(13)).await);
        node.netmap(true).await;
        assert!(node.says_it(LONG).await, "the newer one is back");
    });
}
