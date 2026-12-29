//! roomler (#5424): loss recovery by time, on an association alone and on its
//! timers. What a lossy path makes of it whole is the agent's `loss_recovery`
//! cells.

use super::*;

const MS: Duration = Duration::from_millis(1);

struct NoConn;

#[async_trait]
impl Conn for NoConn {
    async fn connect(&self, _: std::net::SocketAddr) -> std::result::Result<(), util::Error> {
        Ok(())
    }
    async fn recv(&self, _: &mut [u8]) -> std::result::Result<usize, util::Error> {
        Ok(0)
    }
    async fn recv_from(
        &self,
        _: &mut [u8],
    ) -> std::result::Result<(usize, std::net::SocketAddr), util::Error> {
        Err(util::Error::Other("no peer".into()))
    }
    async fn send(&self, b: &[u8]) -> std::result::Result<usize, util::Error> {
        Ok(b.len())
    }
    async fn send_to(
        &self,
        b: &[u8],
        _: std::net::SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        Ok(b.len())
    }
    fn local_addr(&self) -> std::result::Result<std::net::SocketAddr, util::Error> {
        Err(util::Error::Other("no address".into()))
    }
    fn remote_addr(&self) -> Option<std::net::SocketAddr> {
        None
    }
    async fn close(&self) -> std::result::Result<(), util::Error> {
        Ok(())
    }
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// An established association whose first chunk will be `first`, with a wide
/// window and no timer of its own.
fn association(first: u32, on: bool) -> AssociationInternal {
    let mut a = AssociationInternal::new(
        Config {
            net_conn: Arc::new(NoConn),
            max_receive_buffer_size: 0,
            max_message_size: 0,
            max_packet_size: 1_188,
            loss_recovery: on,
            name: "recovery".to_owned(),
        },
        broadcast::channel(1).0,
        mpsc::channel(1).0,
        mpsc::channel(1).0,
        Arc::new(mpsc::channel(1).0),
    );
    a.set_state(AssociationState::Established);
    a.my_next_tsn = first;
    a.cumulative_tsn_ack_point = first.wrapping_sub(1);
    a.advanced_peer_tsn_ack_point = first.wrapping_sub(1);
    a.min_tsn2measure_rtt = first;
    (a.cwnd, a.ssthresh, a.rwnd) = (100_000, 100_000, 1 << 20);
    a
}

/// Queues `n` messages of `len` bytes and sends them. What left.
async fn send(a: &mut AssociationInternal, n: usize, len: usize) -> Vec<Sent> {
    for _ in 0..n {
        a.pending_queue
            .push(ChunkPayloadData {
                beginning_fragment: true,
                ending_fragment: true,
                user_data: Bytes::from(vec![0; len]),
                ..Default::default()
            })
            .await;
    }
    gather(a).await
}

/// A chunk that left: its TSN, its transmissions, and whether it asked for its
/// SACK.
type Sent = (u32, u32, bool);

async fn gather(a: &mut AssociationInternal) -> Vec<Sent> {
    let (packets, _) = a.gather_outbound().await;
    packets
        .iter()
        .flat_map(|p| p.chunks.iter())
        .filter_map(|c| c.as_any().downcast_ref::<ChunkPayloadData>())
        .map(|c| (c.tsn, c.nsent, c.immediate_sack))
        .collect()
}

fn tsns(sent: &[Sent]) -> Vec<u32> {
    sent.iter().map(|s| s.0).collect()
}

async fn sack(
    a: &mut AssociationInternal,
    cumulative: u32,
    gaps: &[(u16, u16)],
    twice: &[u32],
) -> Result<()> {
    a.handle_sack(&ChunkSelectiveAck {
        cumulative_tsn_ack: cumulative,
        advertised_receiver_window_credit: 1 << 20,
        gap_ack_blocks: gaps
            .iter()
            .map(|&(start, end)| crate::chunk::chunk_selective_ack::GapAckBlock { start, end })
            .collect(),
        duplicate_tsn: twice.to_vec(),
    })
    .await?;
    Ok(())
}

async fn pass(by: Duration) {
    tokio::time::advance(by).await;
}

/// A chunk is lost once one sent later came and a quarter of the round trip
/// has passed, and its copy likewise: neither waits for three reports.
#[tokio::test(start_paused = true)]
async fn test_recovery_finds_a_loss_and_its_lost_copy_by_time() -> Result<()> {
    // Over the TSN's wrap in a build that has no overflow checks, as the
    // released one: upstream counts TSNs with `+`, which a debug build stops.
    let first = if cfg!(debug_assertions) {
        10
    } else {
        u32::MAX - 1
    };
    let last = first.wrapping_add(3);
    let mut a = association(first, true);
    send(&mut a, 3, 1_000).await;
    pass(40 * MS).await;
    // The first is missing; the round trip is 40 ms, its quarter 10.
    sack(&mut a, first.wrapping_sub(1), &[(2, 3)], &[]).await?;
    assert_eq!(gather(&mut a).await, []);
    assert_eq!(a.recovery_wake(), Some(Instant::now() + 10 * MS));
    pass(10 * MS).await;
    let cwnd = a.cwnd;
    assert_eq!(gather(&mut a).await, [(first, 2, true)]);
    assert_eq!((a.cwnd, a.in_fast_recovery), (cwnd / 2, true));

    // The copy is lost too: a later one's answer says so, and the window is
    // cut once more, a round trip after the first cut.
    pass(MS).await;
    assert_eq!(tsns(&send(&mut a, 1, 1_000).await), [last]);
    pass(40 * MS).await;
    sack(&mut a, first.wrapping_sub(1), &[(2, 4)], &[]).await?;
    assert_eq!(gather(&mut a).await, [(first, 3, true)]);
    assert_eq!(a.cwnd, cwnd / 4);
    let g = a.gauge_reader().peek();
    assert_eq!((g.lost_by_time, g.lost_again, g.t3_expiries), (2, 1, 0));

    // It comes: the recovery is over, and nothing is left to wait for.
    pass(40 * MS).await;
    sack(&mut a, last, &[], &[]).await?;
    assert!(!a.in_fast_recovery);
    assert_eq!(gather(&mut a).await, []);
    assert_eq!(a.recovery_wake(), None);
    Ok(())
}

/// Chunks lost together cut the window once, whenever each is found.
#[tokio::test(start_paused = true)]
async fn test_recovery_cuts_once_for_what_left_before_the_cut() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 6, 1_000).await;
    let cwnd = a.cwnd;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(2, 4)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [10]);
    pass(MS).await;
    sack(&mut a, 9, &[(2, 4), (6, 6)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [14]);
    assert_eq!(a.cwnd, cwnd / 2);
    Ok(())
}

/// The probe: armed by a loss alone, one packet, at twice the wait each time,
/// never past T3-rtx's second, and gone a minute after the loss.
#[tokio::test(start_paused = true)]
async fn test_recovery_probes_only_after_a_loss_and_not_for_ever() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 1, 1_000).await;
    pass(20 * MS).await;
    sack(&mut a, 10, &[], &[]).await?;
    send(&mut a, 2, 1_000).await;
    assert_eq!(a.recovery_wake(), None, "no loss yet");

    // A loss, repaired.
    send(&mut a, 3, 1_000).await;
    pass(20 * MS).await;
    sack(&mut a, 10, &[(2, 5)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [11]);
    pass(20 * MS).await;
    sack(&mut a, 15, &[], &[]).await?;

    // Two chunks nothing follows: the highest goes again.
    send(&mut a, 2, 1_000).await;
    let mut waits = Vec::new();
    while let Some(at) = a.recovery_wake() {
        waits.push((at - Instant::now()).as_millis());
        tokio::time::advance(at - Instant::now()).await;
        let sent = tsns(&gather(&mut a).await);
        assert_eq!(sent, [17], "after {waits:?} ms");
    }
    assert!(
        waits.windows(2).all(|w| w[1].abs_diff(2 * w[0]) <= 1),
        "{waits:?}"
    );
    assert!(
        waits.last().is_some_and(|&w| (500..1_000).contains(&w)),
        "{waits:?}"
    );
    assert_eq!(a.gauge_reader().peek().probes, waits.len() as u64);

    // A minute later a tail is T3-rtx's again.
    sack(&mut a, 17, &[], &[17]).await?;
    pass(61 * Duration::from_secs(1)).await;
    send(&mut a, 1, 1_000).await;
    assert_eq!(a.recovery_wake(), None);
    Ok(())
}

/// An association that `lose`s one of its chunks and repairs it, so its probe
/// is armed: chunks 10 to 13 went, and a round trip is 20 ms.
async fn after_a_loss() -> Result<AssociationInternal> {
    let mut a = association(10, true);
    send(&mut a, 4, 1_000).await;
    pass(20 * MS).await;
    sack(&mut a, 9, &[(2, 4)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [10]);
    pass(20 * MS).await;
    sack(&mut a, 13, &[], &[]).await?;
    assert_eq!(a.recovery_wake(), None);
    Ok(a)
}

async fn to_the_wake(a: &AssociationInternal) {
    let at = a.recovery_wake().expect("a wake");
    tokio::time::advance(at - Instant::now()).await;
}

/// A probe's copy that repaired a loss cuts the window; one the peer reports
/// twice does not, and widens the reordering window instead.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_probe_cuts_the_window_only_where_it_repaired_a_loss() -> Result<()> {
    for lost in [true, false] {
        let mut a = after_a_loss().await?;
        let cwnd = a.cwnd;
        send(&mut a, 1, 1_000).await;
        to_the_wake(&a).await;
        assert_eq!(tsns(&gather(&mut a).await), [14]);
        pass(5 * MS).await;
        sack(&mut a, 14, &[], if lost { &[] } else { &[14] }).await?;
        assert_eq!(a.cwnd, cwnd, "nothing newer yet");
        send(&mut a, 1, 1_000).await;
        pass(20 * MS).await;
        sack(&mut a, 15, &[], &[]).await?;
        assert_eq!(a.cwnd < cwnd, lost);
        assert_eq!(a.recovery.wider, u32::from(!lost));
        assert_eq!(a.gauge_reader().peek().reported_twice, u64::from(!lost));
    }
    Ok(())
}

/// A probe sends new data where some waits, one chunk past the window; with
/// the peer's window shut, what is out goes again; with nothing to send again,
/// no timer is left.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_probe_with_no_room_and_with_nothing_to_send() -> Result<()> {
    let mut a = after_a_loss().await?;
    (a.cwnd, a.ssthresh) = (4_752, 4_752);
    let sent = send(&mut a, 6, 1_000).await;
    assert_eq!(tsns(&sent), [14, 15, 16, 17], "the window takes four");
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [18], "one new chunk");
    a.rwnd = 0;
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [18], "nothing new past rwnd");

    let mut a = after_a_loss().await?;
    send(&mut a, 1, 1_000).await;
    let c = a.inflight_queue.get_mut(14).expect("out");
    c.set_abandoned(true);
    c.set_all_inflight();
    to_the_wake(&a).await;
    assert_eq!(gather(&mut a).await, []);
    assert_eq!(a.recovery_wake(), None, "an abandoned tail leaves no timer");
    Ok(())
}

/// A stream reset beside a probe takes neither the probe nor its timer, and a
/// shutdown that waits for the last chunk is not left to T3-rtx.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_probe_outlasts_a_stream_reset_and_serves_a_shutdown() -> Result<()> {
    let mut a = after_a_loss().await?;
    a.create_stream(0, false);
    send(&mut a, 1, 1_000).await;
    let reset = ChunkPayloadData {
        beginning_fragment: true,
        ending_fragment: true,
        ..Default::default()
    };
    a.pending_queue.push(reset).await;
    let (packets, _) = a.gather_outbound().await;
    assert_eq!(packets.len(), 1, "the reset");
    a.set_state(AssociationState::ShutdownPending);
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [14]);
    pass(20 * MS).await;
    sack(&mut a, 14, &[], &[]).await?;
    let _ = gather(&mut a).await;
    assert_eq!(a.get_state(), AssociationState::ShutdownSent);
    assert_eq!(a.recovery_wake(), None);
    assert_eq!(gather(&mut a).await, []);
    Ok(())
}

/// The I bit: every packet of a small window, and of a large one only the
/// burst's last four.
#[tokio::test(start_paused = true)]
async fn test_recovery_asks_for_a_sack_in_a_small_window_and_at_a_burst_s_end() {
    let mut a = association(10, true);
    a.cwnd = 5_000;
    assert!(send(&mut a, 4, 1_000).await.iter().all(|s| s.2));
    let mut a = association(10, true);
    let asked = send(&mut a, 20, 1_160).await;
    let asked: Vec<u32> = asked.iter().filter(|s| s.2).map(|s| s.0).collect();
    assert_eq!(asked, [25, 26, 27, 28, 29]);
    let mut a = association(10, false);
    a.cwnd = 5_000;
    assert!(send(&mut a, 4, 1_000).await.iter().all(|s| !s.2));
}

/// What came twice is reported, and acknowledged at once; at most so many. Off
/// it is not, as upstream.
#[tokio::test(start_paused = true)]
async fn test_recovery_reports_what_came_twice() -> Result<()> {
    for on in [true, false] {
        let mut a = association(10, on);
        a.peer_last_tsn = 99;
        assert!(a.create_stream(0, false).is_some());
        let data = ChunkPayloadData {
            tsn: 100,
            beginning_fragment: true,
            ending_fragment: true,
            user_data: Bytes::from_static(b"once"),
            ..Default::default()
        };
        a.handle_data(&data).await?;
        for k in 0..30 {
            a.ack_state = AckState::Idle;
            a.handle_chunk_start();
            a.handle_data(&data).await?;
            a.handle_chunk_end();
            assert_eq!(a.ack_state == AckState::Immediate, on, "{k}");
        }
        let sack = a.create_selective_ack_chunk().await;
        assert_eq!(
            sack.duplicate_tsn.len(),
            if on { MOST_DUPLICATES } else { 0 }
        );
    }
    Ok(())
}

/// The handshake's round trip sets the first timeout: when its packet went
/// once and the trip was short; and the first DATA sample replaces it.
#[tokio::test(start_paused = true)]
async fn test_recovery_takes_the_first_timeout_from_the_handshake() -> Result<()> {
    for (on, times, rtt, rto) in [
        (true, 1, 20 * MS, RTO_MIN),
        (true, 1, 900 * MS, 2_700),
        (true, 1, 1_100 * MS, RTO_INITIAL),
        (true, 2, 20 * MS, RTO_INITIAL),
        (false, 1, 20 * MS, RTO_INITIAL),
    ] {
        let mut a = association(10, on);
        for _ in 0..times {
            a.recovery.on_handshake_sent();
        }
        pass(rtt).await;
        a.on_handshake_answered();
        assert_eq!(a.rto_mgr.get_rto(), rto, "{on} {times} {rtt:?}");
        send(&mut a, 1, 100).await;
        pass(30 * MS).await;
        sack(&mut a, 10, &[], &[]).await?;
        assert_eq!((a.rto_mgr.srtt, a.rto_mgr.get_rto()), (30, RTO_MIN));
    }
    Ok(())
}

/// An association with its T3-rtx timer alone.
async fn timed(on: bool) -> Arc<Mutex<AssociationInternal>> {
    let a = Arc::new(Mutex::new(association(10, on)));
    let t3 = RtxTimer::new(Arc::downgrade(&a), RtxTimerId::T3RTX, NO_MAX_RETRANS);
    let mut ai = a.lock().await;
    ai.t3rtx = Some(t3);
    ai.rto_mgr.rto = RTO_MIN;
    drop(ai);
    a
}

fn expiries(a: &AssociationInternal) -> u64 {
    a.gauge_reader().peek().t3_expiries
}

/// RFC 9260 §7.2.4: a copy of the first chunk out gives T3-rtx its whole wait
/// again, so on a long round trip the copy's answer comes before it.
#[tokio::test(start_paused = true)]
async fn test_recovery_t3_waits_for_the_copy_of_the_first_chunk() -> Result<()> {
    let a = timed(true).await;
    send(&mut *a.lock().await, 4, 1_000).await;
    tokio::time::sleep(600 * MS).await;
    {
        let mut a = a.lock().await;
        sack(&mut a, 9, &[(2, 4)], &[]).await?;
        assert_eq!(tsns(&gather(&mut a).await), [10]);
    }
    // 1.2 s after the first copy left, 0.6 s after the second.
    tokio::time::sleep(600 * MS).await;
    assert_eq!(expiries(&*a.lock().await), 0);
    sack(&mut *a.lock().await, 13, &[], &[]).await?;
    tokio::time::sleep(5_000 * MS).await;
    assert_eq!(expiries(&*a.lock().await), 0);
    Ok(())
}

/// Its own copies keep the timer's doubled wait: 1 s, then 2.
#[tokio::test(start_paused = true)]
async fn test_recovery_t3_backs_off_over_its_own_copies() {
    let a = timed(true).await;
    send(&mut *a.lock().await, 1, 1_000).await;
    let mut seen = Vec::new();
    for _ in 0..35 {
        tokio::time::sleep(100 * MS).await;
        let mut a = a.lock().await;
        gather(&mut a).await;
        seen.push(expiries(&a));
    }
    assert_eq!(
        (seen[8], seen[11], seen[28], seen[31]),
        (0, 1, 1, 2),
        "{seen:?}"
    );
}

/// An expiry that waited for the lock while a SACK stopped its timer does
/// nothing; off, it runs, as upstream's.
#[tokio::test(start_paused = true)]
async fn test_recovery_drops_an_expiry_its_stop_overtook() -> Result<()> {
    for on in [true, false] {
        let a = timed(on).await;
        send(&mut *a.lock().await, 1, 1_000).await;
        let mut held = a.lock().await;
        // The timer fires, and its task waits for the lock.
        tokio::time::sleep(1_010 * MS).await;
        sack(&mut held, 10, &[], &[]).await?;
        drop(held);
        tokio::time::sleep(10 * MS).await;
        assert_eq!(expiries(&*a.lock().await), u64::from(!on));
    }
    Ok(())
}
