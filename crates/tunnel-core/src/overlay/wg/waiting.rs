// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3618: what waits for a session with a peer.
//!
//! A packet for a peer without a WireGuard session has to wait for the handshake.
//! boringtun has a queue for that inside the `Tunn`, and the `Tunn` belongs to ONE
//! carrier: when another carrier took the peer over, the queue went with the old one.
//! A daemon that starts holds its peers on the `/derp` floor for the moment that their
//! direct way takes to prove itself, so what an application sent in that moment was
//! lost: the first echo after a restart in 3 of 20 (1.2 s until the next one).
//!
//! So the packets wait with the PEER ([`Waiting`], one a [`SendPeer`], handed on by
//! [`WgDevice::send_install`]), and boringtun's queue stays empty but for its own
//! keepalives. What holds for them:
//!
//! - **They leave as WireGuard data and in no other way.** The one exit is
//!   [`SendPeer::send_waiting`], and it seals each for the session that carries the
//!   peer then.
//! - **Once.** Whoever sends them takes them out first, all in one move.
//! - **In order**, and what is sent meanwhile goes behind them.
//! - **Not many, and not for long**: [`WAITING_MAX`] packets, the later ones are
//!   dropped, as boringtun did; and [`WAITING_FOR`], which is as long as WireGuard tries
//!   for one handshake.
//! - **Only the peer's carrier in use sends them.** A probe's session is one for the
//!   path, and a packet on it tells the peer that this end is there
//!   ([`WgDevice::probe_saw_payload`]).

use super::*;
use std::collections::VecDeque;
use std::sync::Weak;

/// boringtun's own bound for its queue (`MAX_QUEUE_DEPTH`).
const WAITING_MAX: usize = 256;

/// WireGuard's `REKEY_ATTEMPT_TIME`: after it boringtun gives the handshake up, and
/// empties its queue.
const WAITING_FOR: Duration = Duration::from_secs(90);

/// The packets that wait for a session with one peer, the oldest first.
#[derive(Default)]
pub(super) struct Waiting {
    packets: std::sync::Mutex<VecDeque<(Instant, Vec<u8>)>>,
    /// There are some, or the last of them are on their way out.
    any: AtomicBool,
    /// Held by whoever sends them, until the carrier has them all.
    turn: Mutex<()>,
}

impl Waiting {
    pub(super) fn any(&self) -> bool {
        self.any.load(Ordering::Acquire)
    }

    pub(super) fn push(&self, packet: &[u8]) {
        let now = Instant::now();
        let mut q = self.packets.lock().unwrap();
        drop_old(&mut q, now);
        if q.len() < WAITING_MAX {
            q.push_back((now, packet.to_vec()));
        }
        self.any.store(true, Ordering::Release);
    }

    fn take(&self) -> VecDeque<(Instant, Vec<u8>)> {
        let mut q = self.packets.lock().unwrap();
        drop_old(&mut q, Instant::now());
        std::mem::take(&mut *q)
    }

    /// Whoever has the turn is done.
    fn settle(&self) {
        let mut q = self.packets.lock().unwrap();
        drop_old(&mut q, Instant::now());
        self.any.store(!q.is_empty(), Ordering::Release);
    }
}

fn drop_old(q: &mut VecDeque<(Instant, Vec<u8>)>, now: Instant) {
    while q
        .front()
        .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= WAITING_FOR)
    {
        q.pop_front();
    }
}

/// Has `t` a session that takes data? The same look that boringtun's `encapsulate` takes
/// before it queues a packet.
pub(super) fn has_session(t: &Tunn) -> bool {
    t.time_since_last_handshake().is_some()
}

impl SendPeer {
    /// Send what waits, if this session takes data. `true`: some still wait for one.
    pub(super) async fn send_waiting(&self) -> bool {
        let _turn = self.waiting.turn.lock().await;
        let mut sealed = Vec::new();
        {
            let mut t = self.tunn.lock().await;
            if has_session(&t) {
                let mut buf = vec![0u8; WG_BUF];
                for (_, packet) in self.waiting.take() {
                    if let TunnResult::WriteToNetwork(b) = t.encapsulate(&packet, &mut buf) {
                        sealed.push(b.to_vec());
                    }
                }
            }
        }
        // rc.211: the Tunn lock is not held across a carrier send. The turn is, and only
        // what goes to the same peer waits for it.
        for b in sealed {
            if self.carrier.send(&b).await.is_ok() {
                self.stats.tx.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.waiting.settle();
        self.waiting.any()
    }

    /// Send what waits, or ask for the session that it waits for, as boringtun does for its
    /// queue.
    pub(super) async fn let_out(&self) {
        if self.send_waiting().await {
            self.ask(false).await;
        }
    }

    /// A question for the peer, or none while an answer of ours to one of the peer's is on
    /// its way. That answer brings a session. And where both ends asked at once, our own
    /// question is still good and its answer is coming, but boringtun keeps it only until
    /// the next one: with that at each end, each refuses the other's answer, and they ask and
    /// answer for as long as both have something to say.
    pub(super) fn question(&self, t: &mut Tunn, force: bool) -> Option<Vec<u8>> {
        match self.stats.answer_has() {
            Some(_) => None,
            None => question(t, force),
        }
    }

    /// Send [`Self::question`], with rc.211's lock-then-send split.
    pub(super) async fn ask(&self, force: bool) {
        let out = {
            let mut t = self.tunn.lock().await;
            self.question(&mut t, force)
        };
        if let Some(b) = out {
            let _ = self.carrier.send(&b).await;
        }
    }
}

impl PeerStats {
    /// How much of its time the answer still has that this end gave to the peer's last
    /// question: [`ASK_AGAIN_EVERY`], as a question has.
    fn answer_has(&self) -> Option<Duration> {
        let at = self.init_answered_at.load(Ordering::Relaxed);
        let gone = Duration::from_millis(mono_ms_now().saturating_sub(at));
        ASK_AGAIN_EVERY
            .checked_sub(gone)
            .filter(|left| at != 0 && !left.is_zero())
    }
}

impl WgSender {
    pub(super) fn peer(&self, peer_public: &[u8; 32]) -> Option<SendPeer> {
        self.0.read().unwrap().peers.get(peer_public).cloned()
    }

    /// Send `packet` on `sp`, the peer's carrier a moment ago.
    pub(super) async fn send_on(&self, pk: &[u8; 32], sp: SendPeer, packet: &[u8]) -> bool {
        let sent = sp.send(packet).await;
        // The carrier can have been replaced meanwhile, and what waited there been sent
        // before this packet came to it.
        if sp.waiting.any()
            && let Some(now) = self.peer(pk)
            && !Arc::ptr_eq(&now.tunn, &sp.tunn)
        {
            now.let_out().await;
        }
        sent
    }

    /// A handshake step came in from the peer: its carrier in use may have a session now.
    /// If the step was a question, the answer to it can get lost, and nothing has been asked
    /// meanwhile. So this looks once more when the answer has had its time.
    pub(super) fn wake_waiting(&self, peer_public: &[u8; 32]) {
        let (peers, pk) = (Arc::downgrade(&self.0), *peer_public);
        tokio::spawn(async move {
            if let Some(left) = look(&peers, &pk).await {
                tokio::time::sleep(left).await;
                look(&peers, &pk).await;
            }
        });
    }
}

/// Let out what waits for the peer. How long an answer of ours to it is still on its way.
async fn look(peers: &Weak<std::sync::RwLock<SendState>>, pk: &[u8; 32]) -> Option<Duration> {
    let sp = WgSender(peers.upgrade()?).peer(pk)?;
    if sp.waiting.any() {
        sp.let_out().await;
    }
    sp.stats.answer_has()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::WgKeypair;
    use std::sync::atomic::AtomicU8;

    const US: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 1);
    const PEER: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);
    const LIMIT: Duration = Duration::from_secs(30);

    /// A relay that keeps what it is given and brings nothing.
    #[derive(Default)]
    struct Keeps(std::sync::Mutex<Vec<Vec<u8>>>);

    #[async_trait::async_trait]
    impl RelayConn for Keeps {
        async fn send_to(&self, buf: &[u8], _dst: SocketAddr) -> io::Result<usize> {
            self.0.lock().unwrap().push(buf.to_vec());
            Ok(buf.len())
        }
        async fn recv_from(&self, _buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            std::future::pending().await
        }
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(([127, 0, 0, 1], 0).into())
        }
    }

    impl Keeps {
        fn new() -> (Arc<Self>, Arc<Carrier>) {
            let kept = Arc::new(Self::default());
            let carrier = Carrier::relay(kept.clone(), ([127, 0, 0, 1], 11).into());
            (kept, carrier)
        }

        /// The WireGuard message types that it was given, in order: 1 is a question.
        fn types(&self) -> Vec<u8> {
            self.0.lock().unwrap().iter().map(|m| m[0]).collect()
        }
    }

    /// One end of a relay on which each message is `late` on its way, and none waits for
    /// another one. It loses those of its end's whose type is a bit of `loses`.
    struct Far {
        late: Duration,
        loses: AtomicU8,
        gave: Arc<Keeps>,
        out: mpsc::UnboundedSender<(Instant, Vec<u8>)>,
        brings: Mutex<mpsc::UnboundedReceiver<(Instant, Vec<u8>)>>,
    }

    #[async_trait::async_trait]
    impl RelayConn for Far {
        async fn send_to(&self, buf: &[u8], dst: SocketAddr) -> io::Result<usize> {
            if self.loses.load(Ordering::Relaxed) & (1 << buf[0]) == 0 {
                let _ = self.out.send((Instant::now() + self.late, buf.to_vec()));
            }
            self.gave.send_to(buf, dst).await
        }
        async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            let Some((due, m)) = self.brings.lock().await.recv().await else {
                return std::future::pending().await;
            };
            tokio::time::sleep_until(due.into()).await;
            buf[..m.len()].copy_from_slice(&m);
            Ok((m.len(), self.local_addr()?))
        }
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(([127, 0, 0, 1], 11).into())
        }
    }

    impl Far {
        fn both(late: u64) -> [(Arc<Self>, Arc<Carrier>); 2] {
            let (a, b) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
            [(a.0, b.1), (b.0, a.1)].map(|(out, brings)| {
                let far = Arc::new(Self {
                    late: Duration::from_millis(late),
                    loses: AtomicU8::new(0),
                    gave: Arc::default(),
                    out,
                    brings: Mutex::new(brings),
                });
                (
                    far.clone(),
                    Carrier::relay(far, ([127, 0, 0, 1], 11).into()),
                )
            })
        }

        async fn gives(&self, kind: u8) {
            let t0 = Instant::now();
            while !self.gave.types().contains(&kind) {
                assert!(t0.elapsed() < LIMIT, "never a {kind}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    fn packet(n: usize) -> Vec<u8> {
        let mut p = vec![0u8; 20];
        p[0] = 0x45;
        p[12..16].copy_from_slice(&US.octets());
        p[16..20].copy_from_slice(&PEER.octets());
        p.extend(format!("a packet that waits {n}").into_bytes());
        let len = (p.len() as u16).to_be_bytes();
        p[2..4].copy_from_slice(&len);
        p
    }

    async fn sock() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())
    }

    /// This end, on a relay that brings nothing, and the peer, whom a direct way reaches.
    struct Pair {
        us: WgDevice,
        peer: WgDevice,
        pk: [u8; 32],
        our_pk: [u8; 32],
        got: mpsc::Receiver<Vec<u8>>,
        relay: Arc<Keeps>,
        socks: [Arc<UdpSocket>; 2],
    }

    impl Pair {
        async fn new() -> Self {
            let (a, b) = (WgKeypair::generate(), WgKeypair::generate());
            let (mut us, _tun) = WgDevice::new(a.secret.clone());
            let (mut peer, got) = WgDevice::new(b.secret.clone());
            let socks = [sock().await, sock().await];
            us.ensure_direct_demux(socks[0].clone());
            peer.ensure_direct_demux(socks[1].clone());
            let (pk, our_pk) = (b.public.to_bytes(), a.public.to_bytes());
            let (relay, carrier) = Keeps::new();
            us.add_peer(pk, PEER, carrier, false);
            Self {
                us,
                peer,
                pk,
                our_pk,
                got,
                relay,
                socks,
            }
        }

        /// The direct way proves itself on a probe. `ours`: this end asked.
        async fn probe(&mut self, ours: bool) {
            let at = [0, 1].map(|i| self.socks[i].local_addr().unwrap());
            let [s0, s1] = self.socks.clone();
            self.peer
                .add_direct_peer(s1, self.our_pk, US, at[0], false)
                .await;
            self.us
                .start_direct_probe(s0, self.pk, PEER, at[1], ours)
                .await;
            if !ours {
                self.peer.poke_handshake(&self.our_pk);
            }
            let t0 = Instant::now();
            while self.us.probe_handshake_done(&self.pk) != Some(true) {
                assert!(t0.elapsed() < LIMIT, "no handshake");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        async fn says(&self, n: usize) -> bool {
            self.us.send_to_peer(&self.pk, &packet(n)).await
        }

        async fn hears(&mut self, what: std::ops::Range<usize>) {
            for n in what {
                let p = tokio::time::timeout(LIMIT, self.got.recv()).await;
                let p = p.unwrap_or_else(|_| panic!("packet {n} never came"));
                assert_eq!(p.unwrap(), packet(n), "in order, and once");
            }
        }

        async fn hears_no_more(&mut self) {
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(self.got.try_recv().is_err());
        }
    }

    /// What waits on a carrier that brings no session goes out on the one that takes its
    /// place, whichever end asked there: in order, once, and before what comes after it. A
    /// probe sends none of it, and the old carrier was given one question and no packet.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_waits_goes_out_on_the_next_carrier() {
        for ours in [true, false] {
            let mut p = Pair::new().await;
            assert!(p.says(0).await, "a question goes out for it");
            for n in 1..5 {
                assert!(!p.says(n).await, "and one is enough");
            }
            p.probe(ours).await;
            p.hears_no_more().await;
            assert!(p.us.promote_direct_probe(&p.pk));
            assert!(p.says(5).await);
            p.hears(0..6).await;
            p.hears_no_more().await;
            assert_eq!(p.relay.types(), [1], "ours {ours}");
            assert!(!p.us.sender().peer(&p.pk).unwrap().waiting.any());
        }
    }

    /// The outbound task can hold the old carrier while another one takes its place. A
    /// packet that comes to it then finds what waited gone, and goes after it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_packet_that_comes_to_the_old_carrier_late_goes_out_too() {
        let mut p = Pair::new().await;
        p.says(0).await;
        let old = p.us.sender().peer(&p.pk).unwrap();
        p.probe(true).await;
        assert!(p.us.promote_direct_probe(&p.pk));
        p.hears(0..1).await;
        // Whoever let that one out is done, or it would take the next one along.
        p.hears_no_more().await;
        p.us.sender().send_on(&p.pk, old, &packet(1)).await;
        p.hears(1..2).await;
        assert_eq!(p.relay.types(), [1]);
    }

    /// The session comes between the look at what waits and the packet's own turn. It goes
    /// behind what waits all the same.
    #[tokio::test]
    async fn a_session_that_comes_meanwhile_lets_no_packet_overtake() {
        let keys = [WgKeypair::generate(), WgKeypair::generate()];
        let (relay, carrier) = Keeps::new();
        let (mut us, _tun) = WgDevice::new(keys[0].secret.clone());
        let pk = keys[1].public.to_bytes();
        us.add_peer(pk, PEER, carrier, false);
        us.send_to_peer(&pk, &packet(0)).await;
        let sp = us.sender().peer(&pk).unwrap();
        // The lock is given in the order in which it was asked for: the packet's look, the
        // session, and then the packet itself.
        let held = sp.tunn.clone().lock_owned().await;
        let (says, tunn) = (sp.clone(), sp.tunn.clone());
        let says = tokio::spawn(async move { says.send(&packet(10)).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let comes = tokio::spawn(async move { *tunn.lock().await = in_session(&keys[1]) });
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(held);
        comes.await.unwrap();
        assert!(says.await.unwrap(), "it went out");
        let sent = relay.0.lock().unwrap().clone();
        let data = sent.iter().filter(|m| m[0] == 4).map(Vec::len);
        // The one that waited is shorter by a digit.
        let first = packet(0).len() + 32;
        assert_eq!(data.collect::<Vec<_>>(), [first, first + 1]);
    }

    /// The question went out on the carrier that is gone. The next one asks too, once, though
    /// it is not this end's turn. Where nothing waits it does not.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_next_carrier_asks_for_what_waits() {
        for waits in [true, false] {
            let mut p = Pair::new().await;
            if waits {
                p.says(0).await;
            }
            let (next, carrier) = Keeps::new();
            p.us.add_peer(p.pk, PEER, carrier, false);
            p.probe(true).await;
            p.hears_no_more().await;
            let asked = vec![1; usize::from(waits)];
            assert_eq!((p.relay.types(), next.types()), (asked.clone(), asked));
            assert!(p.us.promote_direct_probe(&p.pk));
            p.says(1).await;
            p.hears(usize::from(!waits)..2).await;
        }
    }

    /// A session on the carrier that they wait on lets them out too, and no carrier has to
    /// change for that.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_handshake_on_the_carrier_in_use_lets_them_out() {
        let mut p = Pair::new().await;
        let at = [0, 1].map(|i| p.socks[i].local_addr().unwrap());
        let [s0, s1] = p.socks.clone();
        p.us.add_direct_peer(s0, p.pk, PEER, at[1], false).await;
        assert!(p.says(0).await, "its question meets nobody yet");
        for n in 1..5 {
            p.says(n).await;
        }
        p.peer.add_direct_peer(s1, p.our_pk, US, at[0], true).await;
        p.hears(0..5).await;
        p.hears_no_more().await;
    }

    /// No more than 256 wait, and the later ones are dropped. None waits for longer than
    /// 90 s.
    #[test]
    fn there_is_a_bound_on_how_many_wait_and_for_how_long() {
        let w = Waiting::default();
        (0..WAITING_MAX + 50).for_each(|n| w.push(&packet(n)));
        let first: Vec<_> = w.take().into_iter().map(|(_, p)| p).collect();
        assert_eq!(first, (0..WAITING_MAX).map(packet).collect::<Vec<_>>());
        w.settle();
        assert!(!w.any());

        let age = |by| w.packets.lock().unwrap().iter_mut().for_each(|p| p.0 -= by);
        w.push(&packet(0));
        age(WAITING_FOR / 2);
        w.push(&packet(1));
        age(WAITING_FOR / 2);
        w.push(&packet(2));
        let left: Vec<_> = w.take().into_iter().map(|(_, p)| p).collect();
        assert_eq!(left, [packet(1), packet(2)]);
        w.push(&packet(3));
        age(WAITING_FOR);
        assert!(w.any());
        w.settle();
        assert!(!w.any(), "nothing waits for ever");
    }

    /// They are the peer's. When it is taken out they go with it, and the same peer starts
    /// with none.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_is_taken_out_takes_them_along() {
        let mut p = Pair::new().await;
        p.says(0).await;
        p.us.remove_peer(&p.pk).await;
        p.us.add_peer(p.pk, PEER, Keeps::new().1, false);
        p.probe(true).await;
        assert!(p.us.promote_direct_probe(&p.pk));
        assert!(p.says(1).await);
        p.hears(1..2).await;
        p.hears_no_more().await;
    }

    /// A floor's question goes out again three times, half a second apart, while nothing
    /// answers. An end whose turn it is not asks only for a packet that waits. Nothing goes
    /// out for a floor that has its session, or that another carrier replaced.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_that_nobody_answers_is_asked_again() {
        let asked = async |asks: bool, waits: bool, then: &str| {
            let peer = WgKeypair::generate();
            let (mut us, _tun) = WgDevice::new(WgKeypair::generate().secret);
            let (kept, carrier) = Keeps::new();
            let pk = peer.public.to_bytes();
            us.add_peer(pk, PEER, carrier, asks);
            us.ask_again(&pk, asks);
            if waits {
                us.send_to_peer(&pk, &packet(0)).await;
            }
            if then == "replaced" {
                us.add_peer(pk, PEER, Keeps::new().1, false);
            }
            if then == "answered" {
                let sp = us.sender().peer(&pk).unwrap();
                *sp.tunn.lock().await = in_session(&peer);
            }
            tokio::time::sleep(ASK_AGAIN_EVERY * (ASK_AGAIN_TIMES + 2)).await;
            kept.types()
        };
        let all = tokio::join!(
            asked(true, false, ""),
            asked(false, true, ""),
            asked(false, false, ""),
            asked(true, false, "replaced"),
            asked(true, false, "answered"),
        );
        assert_eq!(all.0, [1; 4], "its turn");
        assert_eq!(all.1, [1; 4], "a packet waits");
        assert_eq!(all.2, [0; 0], "not its turn, and nothing to say");
        assert!(all.3.len() <= 1, "replaced: {:?}", all.3);
        assert!(all.4.len() <= 1, "answered: {:?}", all.4);
    }

    /// Both ends ask in one moment, each for what it has to say, and go on saying more. Each
    /// answers the other one's question and keeps to its own, which is answered too: one
    /// question an end.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_ends_that_ask_at_once_keep_to_their_questions() {
        let keys = [WgKeypair::generate(), WgKeypair::generate()];
        let [a, b] = Far::both(60);
        let mut ends = [(0, &a), (1, &b)].map(|(i, (far, carrier))| {
            let (mut wg, got) = WgDevice::new(keys[i].secret.clone());
            let pk = keys[1 - i].public.to_bytes();
            wg.add_peer(pk, [PEER, US][i], carrier.clone(), false);
            (wg, got, pk, far.clone())
        });
        let says = |i: usize, n: usize| {
            let mut p = packet(n);
            if i == 1 {
                p[12..16].copy_from_slice(&PEER.octets());
                p[16..20].copy_from_slice(&US.octets());
            }
            p
        };
        for n in 0..8 {
            for (i, (wg, _, pk, _)) in ends.iter().enumerate() {
                wg.send_to_peer(pk, &says(i, n)).await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for (i, (_, got, _, far)) in ends.iter_mut().enumerate() {
            for n in 0..8 {
                let p = tokio::time::timeout(LIMIT, got.recv()).await;
                let p = p.unwrap_or_else(|_| panic!("packet {n} never came to {i}"));
                assert_eq!(p.unwrap(), says(1 - i, n), "in order, and once");
            }
            let asked = far.gave.types().iter().filter(|t| **t == 1).count();
            assert_eq!(asked, 1, "end {i}: {:?}", far.gave.types());
        }
    }

    /// The peer asks once and our answer is lost. A packet that comes meanwhile waits for
    /// what the answer brings, and this end asks for it when that had its time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_answer_is_made_up_for_by_a_question() {
        let keys = [WgKeypair::generate(), WgKeypair::generate()];
        let [(far, carrier), (_, back)] = Far::both(5);
        let (mut us, _tun) = WgDevice::new(keys[0].secret.clone());
        let (mut peer, mut got) = WgDevice::new(keys[1].secret.clone());
        let [our_pk, pk] = [0, 1].map(|i| keys[i].public.to_bytes());
        far.loses.store(1 << 2, Ordering::Relaxed);
        us.add_peer(pk, PEER, carrier, false);
        peer.add_peer(our_pk, US, back, true);
        far.gives(2).await;
        far.loses.store(0, Ordering::Relaxed);
        let t0 = Instant::now();
        us.send_to_peer(&pk, &packet(0)).await;
        let p = tokio::time::timeout(LIMIT, got.recv()).await;
        assert_eq!(p.expect("it comes").unwrap(), packet(0));
        // The peer's own second question comes after 5 s.
        assert!(
            t0.elapsed() < Duration::from_millis(2500),
            "{:?}",
            t0.elapsed()
        );
        assert_eq!(far.gave.types()[..2], [2, 1]);
    }

    /// The floor's repeat leaves a question alone, too, while an answer is on its way.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_floor_that_has_just_answered_does_not_ask_again() {
        let keys = [WgKeypair::generate(), WgKeypair::generate()];
        let [(far, carrier), (peers, _)] = Far::both(5);
        let (mut us, _tun) = WgDevice::new(keys[0].secret.clone());
        let pk = keys[1].public.to_bytes();
        us.add_peer(pk, PEER, carrier, true);
        us.ask_again(&pk, true);
        tokio::time::sleep(ASK_AGAIN_EVERY / 2).await;
        let mut peer = Tunn::new(keys[1].secret.clone(), keys[0].public, None, None, 1, None);
        let asks = question(&mut peer, false).unwrap();
        peers
            .send_to(&asks, ([127, 0, 0, 1], 11).into())
            .await
            .unwrap();
        tokio::time::sleep(ASK_AGAIN_EVERY * (ASK_AGAIN_TIMES + 2)).await;
        // 0 a question, 250 ms the answer, nothing at 500, and one each at 1000 and 1500
        assert_eq!(far.gave.types(), [1, 2, 1, 1]);
    }

    /// A `Tunn` with a session that takes data.
    fn in_session(peer: &WgKeypair) -> Tunn {
        let us = WgKeypair::generate();
        let mut a = Tunn::new(us.secret.clone(), peer.public, None, None, 1, None);
        let mut b = Tunn::new(peer.secret.clone(), us.public, None, None, 2, None);
        let (mut x, mut y) = (vec![0u8; WG_BUF], vec![0u8; WG_BUF]);
        let TunnResult::WriteToNetwork(init) = a.format_handshake_initiation(&mut x, false) else {
            panic!("no question")
        };
        let TunnResult::WriteToNetwork(answer) = b.decapsulate(None, init, &mut y) else {
            panic!("no answer")
        };
        let mut z = vec![0u8; WG_BUF];
        a.decapsulate(None, answer, &mut z);
        assert!(has_session(&a));
        a
    }
}
