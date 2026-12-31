// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! A raw carrier and the QUIC handshake behind it, on one relay connection
//! ([`crate::transport::one_reader`]).

use super::*;
use crate::overlay::WgKeypair;
use crate::transport::one_reader::QUIC_WAITS;

type Got = mpsc::UnboundedReceiver<Vec<u8>>;

/// One end of a line that gives each datagram to whoever has waited longest for one, as the
/// `turn` crate's connection does: a channel behind tokio's fair lock.
struct InTurn {
    addr: SocketAddr,
    /// The reads that go on at once, and the most there were.
    reads: AtomicUsize,
    most: AtomicUsize,
    peer: mpsc::UnboundedSender<(Vec<u8>, SocketAddr)>,
    here: Mutex<mpsc::UnboundedReceiver<(Vec<u8>, SocketAddr)>>,
}

#[async_trait::async_trait]
impl RelayConn for InTurn {
    async fn send_to(&self, buf: &[u8], _dst: SocketAddr) -> io::Result<usize> {
        let _ = self.peer.send((buf.to_vec(), self.addr));
        Ok(buf.len())
    }
    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        struct Ends<'a>(&'a AtomicUsize);
        impl Drop for Ends<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let now = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        let _ends = Ends(&self.reads);
        self.most.fetch_max(now, Ordering::SeqCst);
        let mut here = self.here.lock().await;
        let (d, from) = here.recv().await.ok_or(io::ErrorKind::ConnectionAborted)?;
        buf[..d.len()].copy_from_slice(&d);
        Ok((d.len(), from))
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.addr)
    }
}

fn addr(end: u8) -> SocketAddr {
    SocketAddr::from(([198, 51, 100, end], 49_200))
}

/// Both ends of a line.
fn ends() -> (Arc<InTurn>, Arc<InTurn>) {
    let (to_a, at_a) = mpsc::unbounded_channel();
    let (to_b, at_b) = mpsc::unbounded_channel();
    let end = |n, peer, here| {
        Arc::new(InTurn {
            addr: addr(n),
            reads: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            peer,
            here: Mutex::new(here),
        })
    };
    (end(1, to_b, at_a), end(2, to_a, at_b))
}
fn line() -> (Arc<dyn RelayConn>, Arc<dyn RelayConn>) {
    let (a, b) = ends();
    (a, b)
}

/// A raw carrier's receive loop on `conn`, as the device runs one, and what it gets.
fn raw(conn: &Arc<dyn RelayConn>) -> (JoinHandle<()>, Got) {
    let carrier = Carrier::relay(conn.clone(), addr(2));
    let raw_loop = carrier.one_reader().map(OneReader::raw_loop);
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut raw_loop = raw_loop;
        if let Some(it) = &mut raw_loop {
            it.begins().await;
        }
        let mut buf = vec![0u8; WG_BUF];
        while let Ok(n) = carrier.recv(&mut buf).await {
            let _ = tx.send(buf[..n].to_vec());
        }
    });
    (task, rx)
}

/// A QUIC socket's receive loop on its side of `conn`, and what it gets.
fn quic(conn: &Arc<dyn RelayConn>) -> (JoinHandle<()>, Got) {
    reads(for_quic(conn.clone()).0)
}
fn reads(conn: Arc<dyn RelayConn>) -> (JoinHandle<()>, Got) {
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        let mut buf = vec![0u8; WG_BUF];
        while let Ok((n, _)) = conn.recv_from(&mut buf).await {
            let _ = tx.send(buf[..n].to_vec());
        }
    });
    (task, rx)
}

/// A WireGuard initiation's shape, and a QUIC long header's.
fn wg(n: u8) -> Vec<u8> {
    let mut d = vec![n; 148];
    d[..4].copy_from_slice(&[1, 0, 0, 0]);
    d
}
fn quic_packet(n: u8) -> Vec<u8> {
    let mut d = vec![n; 1200];
    d[0] = 0xC0;
    d
}

/// Send them one by one, each once the last was read.
async fn send(from: &Arc<dyn RelayConn>, datagrams: impl IntoIterator<Item = Vec<u8>>) {
    for d in datagrams {
        from.send_to(&d, addr(1)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// All that came, until nothing more does.
async fn all(got: &mut Got) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    while let Ok(Some(d)) = tokio::time::timeout(Duration::from_millis(200), got.recv()).await {
        v.push(d);
    }
    v
}

fn each<T>(n: std::ops::RangeInclusive<u8>, f: impl Fn(u8) -> T) -> Vec<T> {
    n.map(f).collect()
}

/// The fault, and that it is gone: two loops on one connection each get every other
/// datagram, whoever's it is.
#[tokio::test]
async fn each_owner_gets_every_packet_of_its_own() {
    for one_reader in [false, true] {
        let (here, there) = line();
        let conn = if one_reader {
            OneReader::over(here)
        } else {
            here
        };
        let (_r, mut raw_got) = raw(&conn);
        let (_q, mut quic_got) = quic(&conn);
        tokio::time::sleep(Duration::from_millis(20)).await;
        for n in (1..=20).step_by(2) {
            let four = [quic_packet(n), quic_packet(n + 1), wg(n), wg(n + 1)];
            send(&there, four).await;
        }
        let (raw_got, quic_got) = (all(&mut raw_got).await, all(&mut quic_got).await);
        if one_reader {
            assert_eq!(raw_got, each(1..=20, wg), "WireGuard's, in order");
            assert_eq!(quic_got, each(1..=20, quic_packet), "QUIC's, in order");
        } else {
            let lost = raw_got.iter().filter(|d| d[0] == 0xC0).count();
            assert!(lost > 0, "the line does not give its datagrams in turn");
            assert!(quic_got.iter().any(|d| d[0] == 1), "nor to the other one");
        }
    }
}

/// The end that accepts waits for up to 90 s, and nobody may ever dial it. The raw carrier
/// has the pair for all that time.
#[tokio::test]
async fn a_server_that_waits_takes_nothing_from_the_raw_carrier() {
    let (here, there) = line();
    let conn = OneReader::over(here);
    let (_r, mut raw_got) = raw(&conn);
    let wait = Duration::from_secs(2);
    let server = Carrier::quic_relay(conn.clone(), addr(2), true, 1312, wait);
    let server = tokio::spawn(async move { server.await.is_ok() });
    tokio::time::sleep(Duration::from_millis(50)).await;
    send(&there, each(1..=100, wg)).await;
    assert_eq!(all(&mut raw_got).await, each(1..=100, wg));
    assert!(!server.await.unwrap(), "somebody dialled");
    // And on, once it has given up.
    send(&there, each(101..=120, wg)).await;
    assert_eq!(all(&mut raw_got).await, each(101..=120, wg));
}

#[tokio::test]
async fn a_quic_side_that_does_not_read_holds_nobody_up() {
    let (here, there) = line();
    let conn = OneReader::over(here);
    let (_r, mut raw_got) = raw(&conn);
    let (side, full) = for_quic(conn.clone());
    for _ in 0..QUIC_WAITS + 50 {
        there.send_to(&quic_packet(7), addr(1)).await.unwrap();
    }
    send(&there, [wg(1)]).await;
    assert_eq!(all(&mut raw_got).await, [wg(1)]);
    let (_q, mut quic_got) = reads(side);
    assert_eq!(all(&mut quic_got).await.len(), QUIC_WAITS);
    assert_eq!(full.load(Ordering::Relaxed), 50, "counted");
}

/// The QUIC carrier takes the raw one's place: what waited comes first, and a packet of the
/// session that is gone goes to nobody.
#[tokio::test]
async fn the_quic_side_reads_on_when_the_raw_loop_ends() {
    let (here, there) = line();
    let conn = OneReader::over(here);
    let (raw_loop, mut raw_got) = raw(&conn);
    let (side, _) = for_quic(conn.clone());
    send(&there, each(1..=10, quic_packet)).await;
    raw_loop.abort();
    let _ = raw_loop.await;
    send(&there, [wg(1), quic_packet(11), wg(2)]).await;
    let (_q, mut quic_got) = reads(side);
    send(&there, each(12..=20, quic_packet)).await;
    assert_eq!(all(&mut quic_got).await, each(1..=20, quic_packet));
    assert!(all(&mut raw_got).await.is_empty());
}

/// #5312: a relay link is tried beside `/derp`, with no raw carrier on it, and takes its
/// place while the handshake still runs.
#[tokio::test]
async fn a_raw_loop_that_begins_later_is_the_reader() {
    let (here, there) = line();
    let conn = OneReader::over(here);
    let (_q, mut quic_got) = quic(&conn);
    send(&there, [quic_packet(1), wg(9), quic_packet(2)]).await;
    let (_r, mut raw_got) = raw(&conn);
    tokio::time::sleep(Duration::from_millis(20)).await;
    for n in 3..=20 {
        send(&there, [quic_packet(n), wg(n)]).await;
    }
    assert_eq!(all(&mut quic_got).await, each(1..=20, quic_packet));
    assert_eq!(all(&mut raw_got).await, each(3..=20, wg));
}

/// Each attempt of the dialling end asks for a side of its own.
#[tokio::test]
async fn a_newer_quic_side_takes_an_older_ones_place() {
    let (here, there) = line();
    let conn = OneReader::over(here);
    let (_r, _raw_got) = raw(&conn);
    let (old, mut old_got) = quic(&conn);
    let (_q, mut quic_got) = quic(&conn);
    let ended = tokio::time::timeout(Duration::from_secs(10), old).await;
    ended.expect("the older one still waits").unwrap();
    send(&there, each(1..=10, quic_packet)).await;
    assert_eq!(all(&mut quic_got).await, each(1..=10, quic_packet));
    assert!(all(&mut old_got).await.is_empty());
}

/// The one who reads changes, again and again, while datagrams come. None is lost or read
/// twice, and at no moment do two read.
#[tokio::test(flavor = "multi_thread")]
async fn the_reader_changes_without_a_loss() {
    const MS: Duration = Duration::from_millis(1);
    let stream = |there: Arc<InTurn>, datagram: fn(u8) -> Vec<u8>| {
        tokio::spawn(async move {
            for n in 1..=200 {
                there.send_to(&datagram(n), addr(1)).await.unwrap();
                if n % 8 == 0 {
                    tokio::time::sleep(MS).await;
                }
            }
        })
    };
    for _ in 0..20 {
        // Raw loops come and go beside a QUIC side.
        let (here, there) = ends();
        let conn = OneReader::over(here.clone());
        let (_q, mut quic_got) = quic(&conn);
        let sent = stream(there, quic_packet);
        while !sent.is_finished() {
            let (raw_loop, _got) = raw(&conn);
            tokio::time::sleep(3 * MS).await;
            raw_loop.abort();
            tokio::time::sleep(2 * MS).await;
        }
        assert_eq!(all(&mut quic_got).await, each(1..=200, quic_packet));
        assert_eq!(here.most.load(Ordering::SeqCst), 1, "two read at once");

        // QUIC sides come and go beside a raw loop.
        let (here, there) = ends();
        let conn = OneReader::over(here.clone());
        let (_r, mut raw_got) = raw(&conn);
        let sent = stream(there, wg);
        while !sent.is_finished() {
            let (quic_side, _got) = quic(&conn);
            tokio::time::sleep(3 * MS).await;
            quic_side.abort();
            tokio::time::sleep(2 * MS).await;
        }
        assert_eq!(all(&mut raw_got).await, each(1..=200, wg));
        assert_eq!(here.most.load(Ordering::SeqCst), 1, "two read at once");
    }
}

/// A pair that is built anew has a new connection with the same peer, while the old one's
/// handshake may still wait.
#[tokio::test]
async fn two_connections_with_one_peer_share_nothing() {
    let ((old, old_far), (new, new_far)) = (line(), line());
    let (old, new) = (OneReader::over(old), OneReader::over(new));
    let ((_a, mut old_raw), (_b, mut old_quic)) = (raw(&old), quic(&old));
    let ((_c, mut new_raw), (_d, mut new_quic)) = (raw(&new), quic(&new));
    send(&old_far, [wg(1), quic_packet(1)]).await;
    send(&new_far, [wg(2), quic_packet(2)]).await;
    assert_eq!(all(&mut old_raw).await, [wg(1)]);
    assert_eq!(all(&mut old_quic).await, [quic_packet(1)]);
    assert_eq!(all(&mut new_raw).await, [wg(2)]);
    assert_eq!(all(&mut new_quic).await, [quic_packet(2)]);
}

/// The standing allocation goes to the next pair while the session of the one before is
/// still there, or is only then put in. Either way the next one has it whole.
#[tokio::test]
async fn the_newest_link_has_the_raw_packets() {
    for earlier_first in [true, false] {
        let (here, there) = line();
        let earlier = OneReader::over(here);
        let [ka, kb, before] = std::array::from_fn(|_| WgKeypair::generate());
        let ip = |n| Ipv4Addr::new(100, 64, 0, n);
        let (mut dev_a, _tun_a) = WgDevice::new(ka.secret.clone());
        let (mut dev_b, _tun_b) = WgDevice::new(kb.secret.clone());
        let pb = kb.public.to_bytes();

        let settle = || tokio::time::sleep(Duration::from_millis(50));
        let link = |conn: &Arc<dyn RelayConn>| Carrier::relay(conn.clone(), addr(2));
        let before = before.public.to_bytes();
        if earlier_first {
            dev_a.add_peer(before, ip(3), link(&earlier), false);
            settle().await;
        }
        // Made only now: an earlier link's session that comes later is ended by its number,
        // the one that runs already only by the new one's.
        let newest = OneReader::over(earlier.clone());
        dev_a.add_peer(pb, ip(2), link(&newest), false);
        settle().await;
        if !earlier_first {
            dev_a.add_peer(before, ip(3), link(&earlier), false);
            settle().await;
        }
        let far = Carrier::relay(there, addr(1));
        dev_b.add_peer(ka.public.to_bytes(), ip(1), far, true);

        let until = Instant::now() + Duration::from_secs(3);
        while dev_a.peer_handshake_done(&pb) != Some(true) {
            assert!(
                Instant::now() < until,
                "deaf, earlier first: {earlier_first}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// The whole road, as a relayed pair goes it: the raw carrier first, the handshake behind it
/// up at both ends at once, and WireGuard on the QUIC carrier in its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_relayed_pair_goes_from_raw_to_quic() {
    let pair = || async {
        let (a, b) = line();
        let (a, b) = (OneReader::over(a), OneReader::over(b));
        let (ka, kb) = (WgKeypair::generate(), WgKeypair::generate());
        let (pa, pb) = (ka.public.to_bytes(), kb.public.to_bytes());
        let (ip_a, ip_b) = (Ipv4Addr::new(100, 64, 0, 1), Ipv4Addr::new(100, 64, 0, 2));
        let (mut dev_a, _tun_a) = WgDevice::new(ka.secret.clone());
        let (mut dev_b, _tun_b) = WgDevice::new(kb.secret.clone());
        let met = |dev: &WgDevice, pk: &[u8; 32]| dev.peer_handshake_done(pk) == Some(true);
        let limit = Duration::from_secs(8);

        dev_a.add_peer(pb, ip_b, Carrier::relay(a.clone(), addr(2)), true);
        dev_b.add_peer(pa, ip_a, Carrier::relay(b.clone(), addr(1)), false);
        let up = |conn, dst, server| async move {
            let q = Carrier::quic_relay(conn, dst, server, 1312, limit).await;
            (q.expect("the handshake"), Instant::now())
        };
        let ((qa, at_a), (qb, at_b)) = tokio::join!(up(a, addr(2), true), up(b, addr(1), false));
        let apart = at_a.max(at_b) - at_a.min(at_b);
        assert!(apart < Duration::from_secs(1), "{apart:?} apart");
        let until = Instant::now() + limit;
        while !(met(&dev_a, &pb) && met(&dev_b, &pa)) {
            assert!(Instant::now() < until, "the raw carrier did not carry");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        dev_a.add_peer(pb, ip_b, qa, true);
        dev_b.add_peer(pa, ip_a, qb, false);
        let until = Instant::now() + limit;
        while !(met(&dev_a, &pb) && met(&dev_b, &pa)) {
            assert!(Instant::now() < until, "the QUIC carrier did not carry");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    futures::future::join_all((0..20).map(|_| pair())).await;
}
