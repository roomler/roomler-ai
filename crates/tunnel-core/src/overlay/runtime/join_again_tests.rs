// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5582 — whole runtimes whose server does not take their join. The clock is tokio's
//! paused one: a wait of minutes takes none, and its length is read to the millisecond.

use tokio::time::Instant as Clock;

use super::join_again::{LOUD_AGAIN, NO_ANSWER, SAID_AFTER, SLOWEST};
use super::tests::{IdleTun, net, peer, test_relay_bq};
use super::*;
use crate::env;
use crate::localapi::JoinRefusalStatus;
use crate::overlay::said::{Lines, Said};
use OverlayJoinRefusal::*;

/// Longer than the longest wait there is, by far.
const A_DAY: Duration = Duration::from_secs(24 * 3600);

struct NoLinks;

#[async_trait]
impl LinkFactory for NoLinks {
    async fn build_carrier(&self, _peer: &PeerConfig) -> Option<Arc<Carrier>> {
        None
    }
}

/// One node, its server's end of the connection, and what `roomler status` reads.
struct Node {
    events: mpsc::Sender<OverlayEvent>,
    connection: mpsc::Receiver<ClientMsg>,
    view: watch::Receiver<OverlayView>,
    task: tokio::task::JoinHandle<()>,
}

impl Node {
    fn start() -> Self {
        let (outbound, connection) = mpsc::channel(64);
        let (events, for_it) = mpsc::channel(64);
        let (tx, view) = watch::channel(OverlayView::default());
        let tun: TunFactory = Box::new(|_, _, _| Ok(Arc::new(IdleTun) as Arc<dyn TunIo>));
        let keys = WgKeypair::generate();
        let runtime = OverlayRuntime::new(keys, outbound, Arc::new(NoLinks), tun, 1280);
        let task = tokio::spawn(runtime.with_peer_view(tx).run(for_it, vec![]));
        Self {
            events,
            connection,
            view,
            task,
        }
    }

    async fn says(&self, event: OverlayEvent) {
        self.events.send(event).await.expect("the runtime ended");
    }

    async fn refuses(&self, reason: OverlayJoinRefusal) {
        let detail = "the words of the server".to_string();
        self.says(OverlayEvent::JoinRefused { reason, detail })
            .await;
    }

    async fn takes(&self) {
        self.says(OverlayEvent::Netmap {
            self_ip: "192.0.2.1".into(),
            network: net(),
            peers: vec![],
        })
        .await;
    }

    /// The seconds until its next join on this connection. `None`: there is none in a day,
    /// or the connection is over.
    async fn joins_after(&mut self) -> Option<f64> {
        let began = Clock::now();
        let next = async {
            loop {
                if let ClientMsg::OverlayJoin { .. } = self.connection.recv().await? {
                    return Some(());
                }
            }
        };
        tokio::time::timeout(A_DAY, next).await.ok()??;
        Some(began.elapsed().as_secs_f64())
    }

    /// The server drops the connection, and the daemon has the next one.
    async fn has_a_new_connection(&mut self) {
        let (outbound, connection) = mpsc::channel(64);
        self.connection = connection;
        self.says(OverlayEvent::Reattach { outbound }).await;
    }

    async fn status(&mut self, as_it_is: impl FnMut(&OverlayView) -> bool) -> OverlayView {
        let read = tokio::time::timeout(Duration::from_secs(1), self.view.wait_for(as_it_is));
        read.await
            .expect("the status is another one")
            .unwrap()
            .clone()
    }

    async fn refusal(&mut self) -> Option<JoinRefusalStatus> {
        // What was said to it is read by then.
        tokio::time::sleep(Duration::from_millis(1)).await;
        self.view.borrow().join_refusal.clone()
    }
}

#[track_caller]
fn within(secs: Option<f64>, (from, to): (u32, u32)) {
    let secs = secs.expect("no join goes out again");
    let (from, to) = (f64::from(from) - 0.01, f64::from(to) + 0.01);
    assert!((from..=to).contains(&secs), "{secs} s, not {from} to {to}");
}

/// On the connection that stands, and on that one alone: refused twice, then taken. The
/// mesh is up and the refusal is gone, and nothing is asked for after it.
#[tokio::test(start_paused = true)]
async fn a_join_refused_twice_goes_out_twice_and_the_mesh_is_up() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let mut node = Node::start();
    within(node.joins_after().await, (0, 0));
    for wait in [(5, 15), (10, 30)] {
        node.refuses(StoreUnavailable).await;
        let said = node.refusal().await.expect("nothing is said of it");
        assert_eq!(said.reason, "store_unavailable");
        assert_eq!(said.detail, "the words of the server");
        assert!(said.retryable && said.next_try_unix.is_some(), "{said:?}");
        within(node.joins_after().await, wait);
    }
    node.takes().await;
    let up = node.status(|v| v.self_ip.is_some()).await;
    assert_eq!(up.join_refusal, None, "the refusal is over");
    assert_eq!(node.joins_after().await, None, "it is in the network");
    assert!(!node.task.is_finished());
}

/// The distances grow to their last one and stay there, however often the server says it.
#[tokio::test(start_paused = true)]
async fn a_server_that_goes_on_refusing_is_asked_at_growing_distances() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let mut node = Node::start();
    within(node.joins_after().await, (0, 0));
    let first = [(5, 15), (10, 30), (20, 60)];
    for wait in first.into_iter().chain([(60, 120); 20]) {
        node.refuses(StoreUnavailable).await;
        within(node.joins_after().await, wait);
    }
}

/// A refusal that another join cannot end: none goes out, on this connection. The next one
/// brings its own, as it always did.
#[tokio::test(start_paused = true)]
async fn a_refusal_that_is_for_good_is_not_asked_again() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    for reason in [AddressSpaceExhausted, KeyRetired, Unknown] {
        let mut node = Node::start();
        within(node.joins_after().await, (0, 0));
        node.refuses(reason).await;
        let said = node.refusal().await.expect("nothing is said of it");
        assert!(!said.retryable && said.next_try_unix.is_none(), "{said:?}");
        assert_eq!(node.joins_after().await, None, "{reason:?}");
        assert_eq!(node.refusal().await, Some(said), "a day later too");
        node.has_a_new_connection().await;
        within(node.joins_after().await, (0, 0));
    }
}

/// `network_unavailable` of a server up to 0.4.273 can be a database that is away, and of a
/// newer one a record that somebody has to repair: asked again, and seldom from the first.
#[tokio::test(start_paused = true)]
async fn a_network_that_is_not_available_is_asked_for_seldom() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let mut node = Node::start();
    within(node.joins_after().await, (0, 0));
    for _ in 0..10 {
        node.refuses(NetworkUnavailable).await;
        within(node.joins_after().await, SLOWEST);
    }
}

/// The server of 0.4.273 whose database is away says nothing at all. So does one to a
/// device whose key another live device holds, for good.
#[tokio::test(start_paused = true)]
async fn a_join_that_nobody_answers_goes_out_again() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let mut node = Node::start();
    within(node.joins_after().await, (0, 0));
    assert_eq!(node.refusal().await, None, "it may still come");
    // Said after 15 s, with the time of the next one, which goes out no earlier for it.
    tokio::time::sleep(SAID_AFTER - Duration::from_millis(10)).await;
    assert_eq!(node.refusal().await, None, "it may still come");
    tokio::time::sleep(Duration::from_millis(10)).await;
    let said = node.refusal().await.expect("nothing is said of it");
    assert_eq!(said.reason, NO_ANSWER);
    let next = said.next_try_unix.expect("it does not say when") - said.at_unix;
    assert!((60 - 15 - 1..=90).contains(&next), "{said:?}");
    within(node.joins_after().await, (60 - 15, 90 - 15));
    for wait in [(90, 180)].into_iter().chain([SLOWEST; 20]) {
        within(node.joins_after().await, wait);
        let said = node.refusal().await.expect("nothing is said of it");
        assert_eq!(said.reason, NO_ANSWER);
        assert!(said.next_try_unix.is_some(), "{said:?}");
    }
    node.takes().await;
    let up = node.status(|v| v.self_ip.is_some()).await;
    assert_eq!(up.join_refusal, None);
    assert_eq!(node.joins_after().await, None, "it is in the network");
}

/// An answer that comes after 14 s: nothing is ever said, in the status or in the log, and
/// from then on nothing wakes the runtime.
#[tokio::test(start_paused = true)]
async fn a_join_that_is_answered_late_is_not_spoken_of() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let (lines, _said) = Lines::start();
    let mut node = Node::start();
    let mut view = node.view.clone();
    let ever = tokio::spawn(async move {
        let refused = view.wait_for(|v| v.join_refusal.is_some());
        refused.await.is_ok()
    });
    within(node.joins_after().await, (0, 0));
    tokio::time::sleep(Duration::from_secs(14)).await;
    node.takes().await;
    node.status(|v| v.self_ip.is_some()).await;
    assert_eq!(node.joins_after().await, None, "it is in the network");
    assert!(!ever.is_finished(), "it was said");
    for words in ["has not answered our join", "the server took the join"] {
        assert!(lines.with(words).is_empty(), "{words}");
    }
    assert!(
        !lines.with("rc:overlay.join sent").is_empty(),
        "the log was read"
    );

    let mut join = JoinAgain::from_env();
    assert_eq!(due_after(&join).await, None, "before the first join");
    join.sent(true);
    within(due_after(&join).await, (15, 15));
    join.connected_anew();
    assert_eq!(due_after(&join).await, None, "it has its netmap");
}

/// A refusal that comes later than the word that there is no answer takes its place, and a
/// netmap takes it away at once.
#[tokio::test(start_paused = true)]
async fn what_the_server_says_late_takes_the_place_of_no_answer() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let mut node = Node::start();
    within(node.joins_after().await, (0, 0));
    // As of a server whose database driver waits for 30 s.
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(node.refusal().await.expect("said").reason, NO_ANSWER);
    node.refuses(StoreUnavailable).await;
    assert_eq!(
        node.refusal().await.expect("said").reason,
        "store_unavailable"
    );
    within(node.joins_after().await, (5, 15));
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(node.refusal().await.expect("said").reason, NO_ANSWER);
    node.takes().await;
    let up = node.status(|v| v.self_ip.is_some()).await;
    assert_eq!(up.join_refusal, None);
}

/// A connection that ended has nobody who could answer, so nothing is said of its join. The
/// time begins when the join goes out on the next one.
#[tokio::test(start_paused = true)]
async fn no_answer_is_said_of_a_connection_that_stands() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let (lines, _said) = Lines::start();
    let mut node = Node::start();
    within(node.joins_after().await, (0, 0));
    tokio::time::sleep(Duration::from_secs(10)).await;
    node.connection.close();
    while node.connection.recv().await.is_some() {}
    tokio::time::sleep(A_DAY).await;
    assert_eq!(node.refusal().await, None, "the connection is away");
    assert!(lines.with("has not answered our join").is_empty());
    node.has_a_new_connection().await;
    within(node.joins_after().await, (0, 0));
    tokio::time::sleep(SAID_AFTER - Duration::from_millis(10)).await;
    assert_eq!(node.refusal().await, None, "15 s from this join");
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(node.refusal().await.expect("said").reason, NO_ANSWER);
    // An answer that was slow: the line goes, and the log has neither.
    node.takes().await;
    let up = node.status(|v| v.self_ip.is_some()).await;
    assert_eq!(up.join_refusal, None);
    for words in ["has not answered our join", "the server took the join"] {
        assert!(lines.with(words).is_empty(), "{words}");
    }
}

/// The connection ends between the refusal and the next join: nothing goes out on the next
/// one but its own join, and its count is a new one.
#[tokio::test(start_paused = true)]
async fn a_connection_that_ends_takes_its_next_join_with_it() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let mut node = Node::start();
    within(node.joins_after().await, (0, 0));
    for wait in [(5, 15), (10, 30)] {
        node.refuses(StoreUnavailable).await;
        within(node.joins_after().await, wait);
    }
    // A wait of 20 to 60 s begins, and the next connection comes before it is over.
    node.refuses(StoreUnavailable).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    node.has_a_new_connection().await;
    within(node.joins_after().await, (0, 0));
    assert!(node.refusal().await.is_some(), "until a netmap comes");
    // Nothing of the last connection's: the next is this one's own, for no answer came.
    within(node.joins_after().await, (60, 90));
    node.refuses(StoreUnavailable).await;
    within(node.joins_after().await, (10, 30));

    // And where no new one comes: the time passes, and nothing is asked for any more.
    node.refuses(StoreUnavailable).await;
    node.connection.close();
    while node.connection.recv().await.is_some() {}
    tokio::time::sleep(A_DAY).await;
    let said = node.refusal().await.expect("it is not in the network");
    assert_eq!(
        said.next_try_unix, None,
        "nothing is due without a connection"
    );
    node.has_a_new_connection().await;
    within(node.joins_after().await, (0, 0));
}

/// A device that is in the network joins again on a new connection, and that join is
/// refused or not answered: its peers see it as gone until one is taken. Its mesh runs on.
#[tokio::test(start_paused = true)]
async fn a_device_of_the_mesh_asks_again_too() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let mut node = Node::start();
    within(node.joins_after().await, (0, 0));
    node.takes().await;
    node.status(|v| v.self_ip.is_some()).await;

    node.has_a_new_connection().await;
    within(node.joins_after().await, (0, 0));
    node.refuses(StoreUnavailable).await;
    let said = node.refusal().await.expect("nothing is said of it");
    assert_eq!(said.reason, "store_unavailable");
    assert!(node.view.borrow().self_ip.is_some(), "the mesh runs on");
    within(node.joins_after().await, (5, 15));
    within(node.joins_after().await, (90, 180));
    assert_eq!(node.refusal().await.expect("said").reason, NO_ANSWER);
    // The status is made anew every few seconds, and says it still.
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(node.refusal().await.expect("said").reason, NO_ANSWER);
    node.takes().await;
    node.status(|v| v.join_refusal.is_none()).await;
    assert_eq!(node.joins_after().await, None, "it is in the network");
    assert!(!node.task.is_finished());
}

/// `ROOMLERD_OVERLAY_JOIN_AGAIN=0`: as before #5582. The refusal is said, and nothing goes
/// out again before the next connection.
#[tokio::test(start_paused = true)]
async fn switched_off_no_join_goes_out_again() {
    let _off = env::switched(&[("OVERLAY_JOIN_AGAIN", "0")]);
    let mut node = Node::start();
    within(node.joins_after().await, (0, 0));
    assert_eq!(node.joins_after().await, None, "no answer");
    assert_eq!(node.refusal().await, None, "and nothing is said of it");
    node.refuses(StoreUnavailable).await;
    let said = node.refusal().await.expect("nothing is said of it");
    assert!(said.retryable && said.next_try_unix.is_none(), "{said:?}");
    assert_eq!(node.joins_after().await, None, "a refusal");
    node.has_a_new_connection().await;
    within(node.joins_after().await, (0, 0));
}

/// What a peer makes of it when a device of the mesh joins twice and the server takes both:
/// the second join wipes the public address on the device's row until the next frame writes
/// it again, and the peer is told of both. Its LAN address is never away: the join itself
/// carries it. A pair that runs on the public one keeps its carrier, dials nothing and asks
/// for no relay, as at each new connection of a device, which has always done this.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_join_moves_no_pair_that_runs() {
    let keys = WgKeypair::generate();
    let (outbound, mut said) = mpsc::channel(16);
    let tun: TunFactory = Box::new(|_, _, _| Ok(Arc::new(IdleTun) as Arc<dyn TunIo>));
    let rt = OverlayRuntime::new_relay(keys.clone(), outbound, tun, 1280);
    let (mut wg, _tun_rx) = WgDevice::new(keys.secret.clone());
    let tun: Arc<dyn TunIo> = Arc::new(IdleTun);
    // Every datagram goes from loopback to an address that is not there.
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let ctx = DirectCtx {
        socks: vec![],
        my_ips: vec![],
        wide_lans: vec![],
        endpoints: vec![],
        public_sock: None,
        punch: Some(("203.0.113.9:5555".into(), sock)),
        my_nat: None,
    };
    let runs = NetmapPeer {
        srflx_endpoints: vec!["198.51.100.34:4444".into()],
        lan_endpoints: vec!["192.0.2.3:1000".into()],
        ..peer(&WgKeypair::generate(), "192.0.2.7")
    };
    let wiped = NetmapPeer {
        srflx_endpoints: vec![],
        ..runs.clone()
    };
    let (mut by_node, mut probes, mut relay) = (HashMap::new(), HashMap::new(), None);
    let mut seen = Vec::new();
    let mut old = runs.clone();
    for (now, what) in [
        (&runs, "installed"),
        (&wiped, "wiped"),
        (&runs, "there again"),
    ] {
        rt.peer_moved(&mut wg, &mut probes, &old, now).await;
        rt.install_peers(
            &mut wg,
            &mut by_node,
            &mut relay,
            &tun,
            std::slice::from_ref(now),
            Some(&ctx),
            &mut probes,
            &mut test_relay_bq(),
            "delta",
        )
        .await;
        let on = &by_node[&now.node_id];
        assert_eq!((on.is_direct, on.tier), (true, DirectTier::Srflx), "{what}");
        assert!(probes.is_empty() && wg.probe_count() == 0, "{what}: a dial");
        assert!(said.try_recv().is_err(), "{what}: it asked the server");
        seen.push((on.since, on.carrier_dst));
        old = now.clone();
    }
    assert_eq!(seen[0], seen[1], "the carrier is another one");
    assert_eq!(seen[1], seen[2], "the carrier is another one");
}

/// The seconds until the next join is due. `None`: none is in a day.
async fn due_after(join: &JoinAgain) -> Option<f64> {
    let began = Clock::now();
    tokio::time::timeout(A_DAY, join.due()).await.ok()?;
    Some(began.elapsed().as_secs_f64())
}

/// Devices that were refused in the same second do not come back in the same second.
#[tokio::test(start_paused = true)]
async fn the_next_join_is_at_a_random_point_of_its_range() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let mut join = JoinAgain::from_env();
    let mut waits = Vec::new();
    for _ in 0..200 {
        join.connected_anew();
        join.sent(true);
        join.refused(OverlayJoinRefusal::StoreUnavailable, String::new());
        waits.push(due_after(&join).await.expect("nothing is due"));
    }
    for wait in &waits {
        within(Some(*wait), (5, 15));
    }
    let early = waits.iter().filter(|w| **w < 10.0).count();
    assert!(
        (40..=160).contains(&early),
        "{early} of 200 in the first half"
    );
}

/// The answer to a join whose successor is out already asks for nothing: what comes of the
/// later one decides.
#[tokio::test(start_paused = true)]
async fn a_refusal_while_a_later_join_is_out_sends_no_third() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let mut join = JoinAgain::from_env();
    join.sent(true);
    join.sent(true);
    join.refused(OverlayJoinRefusal::StoreUnavailable, String::new());
    // The word that it has no answer, and then the next join.
    within(due_after(&join).await, (15, 15));
    join.has_no_answer();
    within(due_after(&join).await, (60 - 15, 90 - 15));
}

/// Of a server that says nothing for good (an organisation that was archived, a key that
/// another live device holds) the log has the first three and then one an hour, and the
/// rest for who looks closer.
#[tokio::test(start_paused = true)]
async fn a_silence_for_good_is_in_the_log_once_an_hour() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let (lines, _said) = Lines::start();
    let mut node = Node::start();
    let (began, mut joins) = (Clock::now(), 0);
    while began.elapsed() < Duration::from_secs(12 * 3600) {
        node.joins_after().await.expect("no join goes out again");
        joins += 1;
    }
    let all = lines.with("the server has not answered our join");
    assert_eq!(all.len(), joins - 1, "one for each that got no answer");
    let loud = loud_ones(&all, tracing::Level::WARN);
    assert_eq!(loud[..3], [1, 2, 3]);
    assert!((12..=15).contains(&loud.len()), "{loud:?} of {joins}");
}

/// And of a refusal that is the same each time. Another reason has a count of its own, and
/// a netmap ends them all.
#[tokio::test(start_paused = true)]
async fn the_same_refusal_is_in_the_log_once_an_hour() {
    let _on = env::switched(&[("OVERLAY_JOIN_AGAIN", "1")]);
    let (lines, _said) = Lines::start();
    let mut node = Node::start();
    let loud = || loud_ones(&lines.with("REFUSED our join"), tracing::Level::ERROR);
    within(node.joins_after().await, (0, 0));
    for _ in 0..10 {
        node.refuses(NetworkUnavailable).await;
        within(node.joins_after().await, SLOWEST);
    }
    assert_eq!(loud(), [1, 2, 3], "10 within the hour");
    node.refuses(StoreUnavailable).await;
    node.joins_after().await;
    assert_eq!(loud(), [1, 2, 3, 1], "another reason");
    // Less than an hour after its third one, for a new connection clears nothing.
    node.has_a_new_connection().await;
    node.joins_after().await;
    node.refuses(NetworkUnavailable).await;
    node.joins_after().await;
    assert_eq!(loud(), [1, 2, 3, 1], "the 11th");
    tokio::time::sleep(LOUD_AGAIN).await;
    node.refuses(NetworkUnavailable).await;
    node.refusal().await;
    assert_eq!(loud(), [1, 2, 3, 1, 12], "an hour later");
    node.takes().await;
    node.status(|v| v.self_ip.is_some()).await;
    node.refuses(NetworkUnavailable).await;
    node.refusal().await;
    assert_eq!(loud(), [1, 2, 3, 1, 12, 1], "after a netmap");
    assert_eq!(
        lines.with("REFUSED our join").len(),
        14,
        "the others are there"
    );
}

/// The counts that the lines at `level` carry. Each other line is at DEBUG.
fn loud_ones(lines: &[Said], level: tracing::Level) -> Vec<u32> {
    let (loud, rest): (Vec<_>, Vec<_>) = lines.iter().partition(|s| s.level == level);
    assert!(rest.iter().all(|s| s.level == tracing::Level::DEBUG));
    let count = |s: &&Said| {
        let (_, after) = s.text.split_once("times=").expect("no count");
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().expect("no count")
    };
    loud.iter().map(count).collect()
}
