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
pub(crate) fn association(first: u32, on: bool) -> AssociationInternal {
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
pub(crate) async fn send(a: &mut AssociationInternal, n: usize, len: usize) -> Vec<Sent> {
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
pub(crate) type Sent = (u32, u32, bool);

/// A chunk leaves before its writer has counted it: the count wraps, and the
/// send goes on.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_chunk_taken_before_it_is_counted() {
    let mut a = association(1, true);
    a.cwnd = 4_000;
    a.pending_queue.uncount(500);
    assert_eq!(send(&mut a, 1, 1_000).await.len(), 1);
}

/// As a probe lets one new chunk pass a full window.
pub(crate) fn let_one_pass(a: &mut AssociationInternal) {
    a.recovery.one_new = true;
}

pub(crate) async fn gather(a: &mut AssociationInternal) -> Vec<Sent> {
    let (packets, _) = a.gather_outbound().await;
    packets
        .iter()
        .flat_map(|p| p.chunks.iter())
        .filter_map(|c| c.as_any().downcast_ref::<ChunkPayloadData>())
        .map(|c| (c.tsn, c.nsent, c.immediate_sack))
        .collect()
}

pub(crate) fn tsns(sent: &[Sent]) -> Vec<u32> {
    sent.iter().map(|s| s.0).collect()
}

pub(crate) async fn sack(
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

pub(crate) async fn pass(by: Duration) {
    tokio::time::advance(by).await;
}

/// A chunk is lost once one sent later came and a quarter of the round trip
/// has passed, and its copy likewise: neither waits for three reports.
#[tokio::test(start_paused = true)]
async fn test_recovery_finds_a_loss_and_its_lost_copy_by_time() -> Result<()> {
    // Over the TSN's wrap in a build that has no overflow checks, as the
    // released one and `cargo test --release`: upstream counts TSNs with `+`,
    // which a debug build, CI's lane among them, stops.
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
/// never past T3-rtx's second.
#[tokio::test(start_paused = true)]
async fn test_recovery_probes_only_after_a_loss_and_not_past_t3() -> Result<()> {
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

/// Chunks `first` to `first + 5` went and a round trip is 40 ms; the first and
/// the fifth were found lost, the window was cut once, and their copies left.
async fn after_a_cut(first: u32) -> Result<AssociationInternal> {
    let mut a = association(first, true);
    send(&mut a, 6, 1_000).await;
    pass(40 * MS).await;
    let before = first.wrapping_sub(1);
    sack(&mut a, before, &[(2, 4), (6, 6)], &[]).await?;
    let fifth = first.wrapping_add(4);
    assert_eq!(tsns(&gather(&mut a).await), [first, fifth]);
    assert_eq!((a.cwnd, a.ssthresh), (50_000, 50_000));
    assert!(a.in_fast_recovery);
    Ok(a)
}

/// The window, the threshold, and the cuts taken back.
fn windows(a: &AssociationInternal) -> (u32, u32, u64) {
    let taken_back = a.gauge_reader().peek().cuts_taken_back;
    (a.cwnd, a.ssthresh, taken_back)
}

/// Every copy came as one too many, so nothing was lost: the cut is taken
/// back whole, over the TSN's wrap too, and the losses count no longer.
#[tokio::test(start_paused = true)]
async fn test_undo_every_copy_reported_twice_gives_the_window_back() -> Result<()> {
    let first = if cfg!(debug_assertions) {
        10
    } else {
        u32::MAX - 2
    };
    let (fifth, last) = (first.wrapping_add(4), first.wrapping_add(5));
    let mut a = after_a_cut(first).await?;
    pass(5 * MS).await;
    sack(&mut a, first.wrapping_add(3), &[(2, 2)], &[]).await?;
    pass(35 * MS).await;
    sack(&mut a, first.wrapping_add(3), &[(2, 2)], &[first]).await?;
    assert_eq!(windows(&a), (50_000, 50_000, 0), "one copy is still out");
    sack(&mut a, last, &[], &[fifth]).await?;
    assert_eq!(windows(&a), (100_000, 100_000, 1));
    assert!(!a.in_fast_recovery && a.recovery.cut_at.is_none());
    let g = a.gauge_reader().peek();
    assert_eq!((g.lost_by_time, g.fast_retransmits), (2, 0));

    // The next cut is a recovery's first again.
    send(&mut a, 4, 1_000).await;
    pass(80 * MS).await;
    sack(&mut a, last, &[(2, 4)], &[]).await?;
    to_the_wake(&a).await;
    assert_eq!(gather(&mut a).await.len(), 1);
    assert_eq!(windows(&a), (50_000, 50_000, 1));
    Ok(())
}

/// The recovery ends with its cut, though chunks that left before the cut are
/// still out: the window grows again, and the next loss is a new one.
#[tokio::test(start_paused = true)]
async fn test_undo_ends_the_recovery() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 8, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(2, 4)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [10]);
    assert!(a.in_fast_recovery);
    pass(MS).await;
    sack(&mut a, 13, &[], &[]).await?;
    assert!(a.in_fast_recovery, "17 is out");
    sack(&mut a, 13, &[], &[10]).await?;
    assert_eq!(windows(&a), (100_000, 100_000, 1));
    assert!(!a.in_fast_recovery);
    Ok(())
}

/// A copy nobody reports repaired a loss: the cut stands, whatever else is
/// reported, and however often.
#[tokio::test(start_paused = true)]
async fn test_undo_one_copy_of_two_reported_leaves_the_cut() -> Result<()> {
    let mut a = after_a_cut(10).await?;
    pass(40 * MS).await;
    sack(&mut a, 15, &[], &[10, 10, 77]).await?;
    assert_eq!(windows(&a), (50_000, 50_000, 0));
    assert_eq!(a.gauge_reader().peek().fast_retransmits, 2);
    Ok(())
}

/// A probe's copy still unanswered as the window is cut is one of that cut's:
/// where it repaired a loss, the cut stands, though the other loss was false.
#[tokio::test(start_paused = true)]
async fn test_undo_waits_for_a_probe_s_copy_too() -> Result<()> {
    for lost in [true, false] {
        // A first loss proves false, so nothing of it is kept.
        let mut a = after_a_cut(10).await?;
        pass(40 * MS).await;
        sack(&mut a, 15, &[], &[10, 14]).await?;
        assert!(a.recovery.undo.is_none());
        send(&mut a, 2, 1_000).await; // 16 and 17, a burst's end
        to_the_wake(&a).await;
        assert_eq!(tsns(&gather(&mut a).await), [17], "the probe");
        pass(40 * MS).await;
        sack(&mut a, 15, &[(2, 2)], &[]).await?;
        to_the_wake(&a).await;
        assert_eq!(tsns(&gather(&mut a).await), [16]);
        assert_eq!(windows(&a), (50_000, 50_000, 1));
        pass(40 * MS).await;
        let reports: &[u32] = if lost { &[16] } else { &[16, 17] };
        sack(&mut a, 17, &[], reports).await?;
        let whole = (100_000, 100_000, 2);
        assert_eq!(windows(&a), if lost { (50_000, 50_000, 1) } else { whole });
    }
    Ok(())
}

/// The late packet itself ends the recovery, a round trip before its copy's
/// report: that report still gives the window back, and lowers none that grew
/// meanwhile.
#[tokio::test(start_paused = true)]
async fn test_undo_a_report_after_the_recovery_ended_gives_the_window_back() -> Result<()> {
    for grown in [60_000, 130_000] {
        let mut a = after_a_cut(10).await?;
        pass(MS).await;
        sack(&mut a, 15, &[], &[]).await?;
        assert!(!a.in_fast_recovery);
        assert_eq!(windows(&a), (50_000, 50_000, 0));
        a.cwnd = grown;
        pass(39 * MS).await;
        sack(&mut a, 15, &[], &[10, 14]).await?;
        assert_eq!(windows(&a), (grown.max(100_000), 100_000, 1));
    }
    Ok(())
}

/// T3-rtx, a probe that repaired a loss, and a write of the windows from
/// outside each set a window of their own: no report takes that back.
#[tokio::test(start_paused = true)]
async fn test_undo_ends_with_t3_a_probe_s_loss_and_a_write_from_outside() -> Result<()> {
    let mut a = after_a_cut(10).await?;
    a.on_retransmission_timeout(RtxTimerId::T3RTX, 1).await;
    let cut = (a.mtu, 25_000, 0);
    assert_eq!(windows(&a), cut);
    assert_eq!(tsns(&gather(&mut a).await), [10]);
    sack(&mut a, 15, &[], &[10, 14, 10]).await?;
    assert_eq!(windows(&a), cut);

    let mut a = after_a_cut(10).await?;
    a.recovery.probed = Some((14, 15));
    send(&mut a, 1, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 16, &[], &[10]).await?;
    sack(&mut a, 16, &[], &[14]).await?;
    assert_eq!(windows(&a).2, 0);

    let mut a = after_a_cut(10).await?;
    a.write_cwnd(20_000);
    sack(&mut a, 15, &[], &[10, 14]).await?;
    assert_eq!(windows(&a), (20_000, 50_000, 0));

    let mut a = after_a_cut(10).await?;
    a.write_windows(&super::super::super::windows::Windows {
        cwnd: 20_000,
        ssthresh: 30_000,
        partial_bytes_acked: 0,
    });
    sack(&mut a, 15, &[], &[10, 14]).await?;
    assert_eq!(windows(&a), (20_000, 30_000, 0));
    Ok(())
}

/// A second cut in one recovery: with every loss of both false, the window
/// goes back to where it stood before the first. A copy that was lost itself
/// makes two of one chunk, and one report of two proves nothing.
#[tokio::test(start_paused = true)]
async fn test_undo_over_a_second_cut_takes_both_or_neither() -> Result<()> {
    for lost_again in [false, true] {
        let mut a = after_a_cut(10).await?;
        send(&mut a, 3, 1_000).await; // 16 to 18
        pass(45 * MS).await;
        // 10 is owed still, and later chunks came: its copy is lost too. Or it
        // came, and 16 is found lost, which left after the first cut.
        let (cumulative, gaps, second) = if lost_again {
            (9, [(2, 9)], 10)
        } else {
            (15, [(2, 3)], 16)
        };
        sack(&mut a, cumulative, &gaps, &[14]).await?;
        pass(21 * MS).await; // The window is a half by now: 14 was late.
        assert_eq!(tsns(&gather(&mut a).await), [second], "{lost_again}");
        assert_eq!(windows(&a), (25_000, 25_000, 0));
        pass(40 * MS).await;
        let reports = if lost_again { [10, 14] } else { [10, 16] };
        sack(&mut a, 18, &[], &reports).await?;
        let whole = (100_000, 100_000, 1);
        let cut = (25_000, 25_000, 0);
        assert_eq!(windows(&a), if lost_again { cut } else { whole });
    }
    Ok(())
}

/// A recovery that starts while the reports of the one before may still come
/// belongs to it; a later one stands alone, whatever the first one lost.
#[tokio::test(start_paused = true)]
async fn test_undo_a_recovery_close_behind_another_is_one_with_it() -> Result<()> {
    // 50 and 109 ms after the last copy left, at a round trip of 41.
    for (gap, cwnd) in [(MS, 100_000), (60 * MS, 50_000)] {
        let mut a = after_a_cut(10).await?;
        pass(MS).await;
        sack(&mut a, 15, &[], &[]).await?;
        assert!(!a.in_fast_recovery);
        pass(gap).await;
        send(&mut a, 4, 1_000).await; // 16 to 19
        pass(48 * MS).await;
        sack(&mut a, 15, &[(2, 4)], &[]).await?;
        assert_eq!(tsns(&gather(&mut a).await), [16]);
        assert_eq!(windows(&a), (25_000, 25_000, 0));
        pass(40 * MS).await;
        // 10 and 14 only in the first turn: in the second they never come.
        sack(&mut a, 19, &[], &[16]).await?;
        if cwnd == 100_000 {
            assert_eq!(windows(&a), (25_000, 25_000, 0));
            sack(&mut a, 19, &[], &[10, 14]).await?;
        }
        assert_eq!(windows(&a), (cwnd, cwnd, 1), "{gap:?}");
    }
    Ok(())
}

/// A loss still waiting to be sent again is not judged yet, and one whose
/// first send came while its copy waited was false.
#[tokio::test(start_paused = true)]
async fn test_undo_waits_for_a_loss_not_sent_again_yet() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 6, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(2, 4), (6, 6)], &[]).await?;
    assert_eq!(a.inflight_queue.n_marked_bytes(), 2_000);
    assert_eq!(windows(&a), (50_000, 50_000, 0));
    sack(&mut a, 9, &[(2, 6)], &[]).await?;
    assert_eq!(a.inflight_queue.n_marked_bytes(), 1_000);
    assert_eq!(windows(&a), (50_000, 50_000, 0), "10 waits");
    sack(&mut a, 15, &[], &[]).await?;
    assert_eq!(windows(&a), (100_000, 100_000, 1));
    assert_eq!(gather(&mut a).await, []);
    Ok(())
}

/// The copies a cut waits for are counted: with too many it stands.
#[tokio::test(start_paused = true)]
async fn test_undo_waits_for_so_many_copies_and_no_more() -> Result<()> {
    for lost in [MOST_COPIES as u32, MOST_COPIES as u32 + 1] {
        let mut a = association(10, true);
        (a.cwnd, a.ssthresh) = (400_000, 400_000);
        send(&mut a, lost as usize + 3, 1_000).await;
        pass(40 * MS).await;
        let above = (lost + 1) as u16;
        sack(&mut a, 9, &[(above, above + 2)], &[]).await?;
        while !gather(&mut a).await.is_empty() {}
        let kept = a.recovery.undo.as_ref().map(|u| u.copies.len());
        assert_eq!(kept, (lost as usize == MOST_COPIES).then_some(MOST_COPIES));
        let twice: Vec<u32> = (10..10 + lost).collect();
        sack(&mut a, 12 + lost, &[], &twice).await?;
        assert_eq!(windows(&a).2, u64::from(kept.is_some()));
    }
    // Those from before the cut are among them.
    for before in [MOST_COPIES as u32, MOST_COPIES as u32 + 1] {
        let mut a = association(10, true);
        (a.cwnd, a.ssthresh) = (400_000, 400_000);
        send(&mut a, before as usize + 4, 1_000).await;
        for tsn in 11..11 + before {
            a.inflight_queue.get_mut(tsn).expect("out").nsent = 2;
        }
        pass(40 * MS).await;
        let above = (before + 2) as u16;
        sack(&mut a, 9, &[(2, above + 2)], &[]).await?;
        assert_eq!(windows(&a).0, 200_000);
        let kept = a.recovery.undo.as_ref().map(|u| u.copies.len());
        assert_eq!(kept, (before as usize == MOST_COPIES).then_some(MOST_COPIES));
    }
    Ok(())
}

/// Queues one chunk of each length on `stream`, and sends what fits.
async fn send_on(a: &mut AssociationInternal, stream: u16, lens: &[usize]) -> Vec<Sent> {
    for &len in lens {
        a.pending_queue
            .push(ChunkPayloadData {
                stream_identifier: stream,
                unordered: true,
                beginning_fragment: true,
                ending_fragment: true,
                user_data: Bytes::from(vec![0; len]),
                ..Default::default()
            })
            .await;
    }
    gather(a).await
}

/// The loss counts the rate's readers take, and the losses found.
fn losses(a: &AssociationInternal) -> (u64, u64, u64) {
    let g = a.gauge_reader().peek();
    (g.fast_retransmits, g.t3_expiries, g.lost_by_time)
}

/// What is sent again fits what the window leaves beside the packets on their
/// way: those marked, acknowledged or given up are no part of it. One packet
/// passes a window that is full.
#[tokio::test(start_paused = true)]
async fn test_recovery_sends_again_what_the_window_leaves() -> Result<()> {
    // Three lost of eight, two on their way: 4,752 leaves room for two.
    let mut a = association(10, true);
    a.cwnd = 8_000;
    send(&mut a, 8, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(4, 6)], &[]).await?;
    assert_eq!(a.cwnd, 4_752);
    assert_eq!(tsns(&gather(&mut a).await), [10, 11]);
    assert_eq!(gather(&mut a).await, []);

    // One lost of nine, five on their way.
    let mut a = association(10, true);
    a.cwnd = 9_000;
    send(&mut a, 9, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(2, 4)], &[]).await?;
    assert_eq!(a.cwnd, 4_752);
    assert_eq!(tsns(&gather(&mut a).await), [10]);

    // The peer's window is shut: a packet at a time, whatever ours leaves.
    let mut a = association(10, true);
    send(&mut a, 8, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(4, 6)], &[]).await?;
    a.rwnd = 0;
    for tsn in 10..13 {
        assert_eq!(tsns(&gather(&mut a).await), [tsn]);
    }
    Ok(())
}

/// After an outage a reliable chunk goes again at T3-rtx, and what is behind
/// it as the window grows, though the flight that a deadline stream gave up is
/// still out: no FORWARD TSN passes the reliable chunk, so nothing else would
/// ever end it.
#[tokio::test(start_paused = true)]
async fn test_recovery_t3_sends_what_a_given_up_flight_is_behind() -> Result<()> {
    for on in [false, true] {
        let mut a = association(10, on);
        a.use_forward_tsn = true;
        a.create_stream(0, false);
        let video = a.create_stream(2, false).expect("a stream");
        video.set_reliability_params(true, ReliabilityType::Rexmit, 0);
        assert!(a.mark_deadline_stream(2));
        send(&mut a, 2, 1_000).await;
        let given_up = send_on(&mut a, 2, &[1_000; 4]).await;
        assert_eq!(tsns(&given_up), [12, 13, 14, 15]);
        for n in 1..=5 {
            pass(1_000 * MS).await;
            a.on_retransmission_timeout(RtxTimerId::T3RTX, n).await;
            assert_eq!(tsns(&gather(&mut a).await), [10], "{on}, expiry {n}");
        }
        pass(40 * MS).await;
        sack(&mut a, 10, &[], &[]).await?;
        assert_eq!(tsns(&gather(&mut a).await), [11], "{on}");
    }
    Ok(())
}

/// A deadline message only partly out as T3-rtx expires is neither marked nor
/// passed before its rest is out, so its bytes stay on their way: the packet
/// that an expiry is owed goes past them.
#[tokio::test(start_paused = true)]
async fn test_recovery_t3_sends_its_packet_past_a_message_partly_out() -> Result<()> {
    for on in [false, true] {
        let mut a = association(10, on);
        a.use_forward_tsn = true;
        a.create_stream(0, false);
        let video = a.create_stream(2, false).expect("a stream");
        video.set_reliability_params(true, ReliabilityType::Rexmit, 0);
        assert!(a.mark_deadline_stream(2));
        send(&mut a, 1, 1_000).await;
        a.cwnd = 2_000;
        let mut c = ChunkPayloadData {
            stream_identifier: 2,
            unordered: true,
            beginning_fragment: true,
            user_data: Bytes::from(vec![0; 1_000]),
            ..Default::default()
        };
        a.pending_queue.push(c.clone()).await;
        (c.beginning_fragment, c.ending_fragment) = (false, true);
        a.pending_queue.push(c).await;
        assert_eq!(tsns(&gather(&mut a).await), [11]);
        a.on_retransmission_timeout(RtxTimerId::T3RTX, 1).await;
        assert_eq!(tsns(&gather(&mut a).await), [10], "{on}");
    }
    Ok(())
}

/// Once the path was seen to reorder, three chunks above a hole no longer
/// close the reordering window.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_path_that_reordered_gets_its_window() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 2, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(2, 2)], &[]).await?;
    assert_eq!(gather(&mut a).await, []);
    pass(MS).await;
    sack(&mut a, 11, &[], &[]).await?; // 10 was only late.
    send(&mut a, 4, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 11, &[(2, 4)], &[]).await?;
    assert_eq!(gather(&mut a).await, []);
    assert_eq!(a.recovery_wake(), Some(Instant::now() + 10 * MS));
    pass(10 * MS).await;
    assert_eq!(tsns(&gather(&mut a).await), [12]);
    Ok(())
}

/// Each round trip with a report of a chunk received twice widens the
/// reordering window by a part, to one round trip at most, for 16 recoveries.
#[tokio::test(start_paused = true)]
async fn test_recovery_widens_its_window_and_narrows_it_again() -> Result<()> {
    let mut a = association(10, true);
    let mut parts = Vec::new();
    for tsn in 10..16 {
        send(&mut a, 1, 1_000).await;
        pass(40 * MS).await;
        sack(&mut a, tsn, &[], &[tsn, tsn]).await?;
        parts.push(a.recovery.window(false, 0).as_millis());
    }
    assert_eq!(parts, [20, 30, 40, 40, 40, 40]);
    for n in 1..=KEPT {
        let last = a.my_next_tsn.wrapping_sub(1);
        send(&mut a, 4, 1_000).await;
        pass(40 * MS).await;
        sack(&mut a, last, &[(2, 4)], &[]).await?;
        assert_eq!(tsns(&gather(&mut a).await), [last + 1]);
        pass(40 * MS).await;
        sack(&mut a, last + 4, &[], &[]).await?;
        assert_eq!(a.recovery.wider > 0, n < KEPT, "after {n} losses");
    }
    Ok(())
}

/// A copy acknowledged sooner than any round trip was answered by its first
/// send: it is no measure of how long the chunks before it have been out.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_copy_answered_too_soon_shows_no_loss() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 4, 1_000).await;
    pass(30 * MS).await;
    send(&mut a, 1, 1_000).await; // 14, whose answer is due at 70 ms.
    pass(10 * MS).await;
    sack(&mut a, 9, &[(2, 4)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [10]);
    pass(MS).await;
    sack(&mut a, 13, &[], &[]).await?;
    pass(20 * MS).await;
    assert_eq!(gather(&mut a).await, []);
    assert_eq!(losses(&a).2, 1);
    Ok(())
}

/// The least round trip is of the last 30 to 60 s, so a longer path gets its
/// wider window.
#[tokio::test(start_paused = true)]
async fn test_recovery_forgets_an_old_least_round_trip() -> Result<()> {
    let mut a = association(10, true);
    let mut least = Vec::new();
    for (tsn, rtt) in (10..).zip([40, 100, 100, 100, 100]) {
        send(&mut a, 1, 1_000).await;
        pass(rtt * MS).await;
        sack(&mut a, tsn, &[], &[]).await?;
        least.push(a.recovery.least_rtt().as_millis());
        pass(25_000 * MS).await;
    }
    assert_eq!(least, [40, 40, 40, 40, 100]);
    Ok(())
}

/// A lone packet that asked for no SACK waits out the peer's delay as well.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_probe_waits_out_a_delayed_sack() -> Result<()> {
    let mut a = after_a_loss().await?;
    let asked = a.recovery.probe_wait(true);
    assert_eq!(asked, a.recovery.probe_wait(false));
    a.recovery.asked = false;
    assert_eq!(a.recovery.probe_wait(true), asked.map(|w| w + 200 * MS));
    assert_eq!(a.recovery.probe_wait(false), asked);
    Ok(())
}

/// Where a SACK shows a hole, a probe sends its first chunk, not the last out.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_probe_fills_a_hole_first() -> Result<()> {
    let mut a = after_a_loss().await?;
    send(&mut a, 3, 1_000).await; // 14 to 16: only 15 comes.
    pass(20 * MS).await;
    sack(&mut a, 13, &[(2, 2)], &[]).await?;
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [14]);
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [14], "the probe");
    assert_eq!(a.gauge_reader().peek().probes, 1);
    Ok(())
}

/// A loss arms the probe for a minute and no longer, on a round trip that
/// stays short, so that no other rule ends it.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_loss_arms_the_probe_for_a_minute() -> Result<()> {
    for (after, armed) in [(59_000, true), (61_000, false)] {
        let mut a = after_a_loss().await?;
        pass(after * MS).await;
        send(&mut a, 1, 1_000).await;
        assert_eq!(a.recovery_wake().is_some(), armed, "{after} ms");
    }
    Ok(())
}

/// A cut takes the threshold to four packets at least, and the window, where
/// it is under that already, nowhere.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_cut_never_raises_the_window() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 4, 1_000).await;
    a.cwnd = 2_000;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(2, 4)], &[]).await?;
    assert_eq!((a.cwnd, a.ssthresh), (2_000, 4_752));
    Ok(())
}

/// A loss that a probe repaired counts once and cuts the window once, with
/// what is lost beside it; and one that T3-rtx took over is T3-rtx's.
#[tokio::test(start_paused = true)]
async fn test_recovery_a_probe_s_loss_counts_and_cuts_once() -> Result<()> {
    // The last of a burst, alone.
    let mut a = after_a_loss().await?;
    let cwnd = a.cwnd;
    send(&mut a, 1, 1_000).await;
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [14]);
    pass(20 * MS).await;
    sack(&mut a, 14, &[], &[]).await?;
    send(&mut a, 1, 1_000).await;
    pass(20 * MS).await;
    sack(&mut a, 15, &[], &[]).await?;
    assert_eq!((a.cwnd, losses(&a)), (cwnd / 2, (2, 0, 2)));

    // The last two: the probe's copy of 15 shows that 14 is lost too.
    let mut a = after_a_loss().await?;
    send(&mut a, 2, 1_000).await;
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [15]);
    pass(20 * MS).await;
    sack(&mut a, 13, &[(2, 2)], &[]).await?;
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [14]);
    pass(20 * MS).await;
    // 14 was only late, and 15 was not: the cut stands.
    sack(&mut a, 15, &[], &[14]).await?;
    send(&mut a, 1, 1_000).await;
    pass(20 * MS).await;
    sack(&mut a, 16, &[], &[]).await?;
    assert_eq!((a.cwnd, losses(&a)), (cwnd / 2, (2, 0, 2)));

    // T3-rtx expires before the probe's copy is answered.
    let mut a = after_a_loss().await?;
    send(&mut a, 1, 1_000).await;
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [14]);
    a.on_retransmission_timeout(RtxTimerId::T3RTX, 1).await;
    assert_eq!(tsns(&gather(&mut a).await), [14]);
    pass(20 * MS).await;
    sack(&mut a, 14, &[], &[]).await?;
    send(&mut a, 1, 1_000).await;
    pass(20 * MS).await;
    sack(&mut a, 15, &[], &[]).await?;
    assert_eq!(losses(&a), (1, 1, 1));
    Ok(())
}

/// Three small chunks that overtake one in a single packet close the
/// reordering window, as three packets would (RFC 8985 counts packets). The
/// loss proves false, and its cut is taken back.
#[tokio::test(start_paused = true)]
async fn test_undo_small_chunks_that_overtake_one_cost_no_window() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 1, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 10, &[], &[]).await?;
    send(&mut a, 1, 1_160).await;
    assert_eq!(send_on(&mut a, 0, &[60; 3]).await.len(), 3);
    pass(40 * MS).await;
    sack(&mut a, 10, &[(2, 4)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [11]);
    assert_eq!(windows(&a), (50_000, 50_000, 0));
    pass(MS).await;
    sack(&mut a, 14, &[], &[]).await?;
    pass(39 * MS).await;
    sack(&mut a, 14, &[], &[11]).await?;
    assert_eq!(windows(&a), (100_000, 100_000, 1));
    Ok(())
}

/// A path that sends packets twice by itself, as the reports of chunks that
/// went once show: a copy's report says nothing of its first send there.
#[tokio::test(start_paused = true)]
async fn test_undo_not_on_a_path_that_duplicates() -> Result<()> {
    let mut a = after_a_cut(10).await?;
    pass(MS).await;
    sack(&mut a, 9, &[(2, 4), (6, 6)], &[11, 12]).await?;
    pass(39 * MS).await;
    sack(&mut a, 15, &[], &[10, 14]).await?;
    assert_eq!(windows(&a), (50_000, 50_000, 0));
    Ok(())
}

/// A message with a bound on its copies is given up as one of its chunks goes
/// again, and FORWARD TSN passes the rest. The peer may never have had them,
/// so their losses were real: whether no copy left, or one that came after the
/// FORWARD TSN and so counts as received twice.
#[tokio::test(start_paused = true)]
async fn test_undo_not_where_a_lost_chunk_was_given_up() -> Result<()> {
    for copied in [false, true] {
        let mut a = association(10, true);
        a.use_forward_tsn = true;
        a.create_stream(0, false);
        let bounded = a.create_stream(2, false).expect("a stream");
        bounded.set_reliability_params(true, ReliabilityType::Rexmit, 2);
        a.cwnd = 9_000;
        let whole = ChunkPayloadData {
            stream_identifier: 2,
            unordered: true,
            beginning_fragment: true,
            user_data: Bytes::from(vec![0; 1_000]),
            ..Default::default()
        };
        let mut rest = whole.clone();
        (rest.beginning_fragment, rest.ending_fragment) = (false, true);
        a.pending_queue.push(whole).await; // 10
        a.pending_queue.push(rest).await; // 11
        assert_eq!(send(&mut a, 7, 1_000).await.len(), 9);
        pass(40 * MS).await;
        sack(&mut a, 9, &[(3, 5)], &[]).await?;
        assert_eq!(tsns(&gather(&mut a).await), [10], "the window takes one");
        assert_eq!((a.cwnd, a.inflight_queue.n_marked_bytes()), (4_752, 1_000));

        // 10 was only late; 11 never came, and the message is given up.
        pass(5 * MS).await;
        let gaps = [(2, if copied { 8 } else { 4 })];
        sack(&mut a, 10, &gaps, &[10]).await?;
        assert_eq!(a.advanced_peer_tsn_ack_point, 11);
        let again = tsns(&gather(&mut a).await);
        assert_eq!(again, if copied { vec![11] } else { vec![] });
        pass(40 * MS).await;
        sack(&mut a, 18, &[], if copied { &[11] } else { &[] }).await?;
        assert_eq!(windows(&a), (4_752, 4_752, 0), "{copied}");
    }
    Ok(())
}

/// A chunk that went again before the cut, while nothing was kept, and is lost
/// once more has two copies: one report leaves the other a real loss.
#[tokio::test(start_paused = true)]
async fn test_undo_counts_a_copy_from_before_its_cut() -> Result<()> {
    for dropped in [true, false] {
        // A probe repairs 14: that cut stands, and nothing of it is kept.
        let mut a = after_a_loss().await?;
        pass(500 * MS).await;
        send(&mut a, 1, 1_000).await;
        to_the_wake(&a).await;
        assert_eq!(tsns(&gather(&mut a).await), [14]);
        pass(5 * MS).await;
        send(&mut a, 4, 1_000).await; // 15 to 18
        pass(20 * MS).await;
        sack(&mut a, 15, &[(2, 3)], &[]).await?;
        assert_eq!(windows(&a), (25_000, 25_000, 0));
        // 16 left before that cut, so it goes again without one of its own.
        to_the_wake(&a).await;
        assert_eq!(tsns(&gather(&mut a).await), [16]);
        assert!(a.recovery.undo.is_none());
        // Its copy is found lost: a cut, and a third send.
        pass(MS).await;
        send(&mut a, 4, 1_000).await; // 19 to 22
        pass(20 * MS).await;
        sack(&mut a, 15, &[(2, 7)], &[]).await?;
        assert_eq!(tsns(&gather(&mut a).await), [16]);
        assert_eq!(windows(&a), (12_500, 12_500, 0));
        pass(20 * MS).await;
        let reports: &[u32] = if dropped { &[16] } else { &[16, 16] };
        sack(&mut a, 22, &[], reports).await?;
        let whole = (25_000, 25_000, 1);
        assert_eq!(
            windows(&a),
            if dropped { (12_500, 12_500, 0) } else { whole }
        );
    }
    Ok(())
}

/// `after_a_cut`'s losses prove false, so no cut stands and none is kept, and
/// the probe is armed: chunks 10 to 15 went.
async fn after_a_false_loss() -> Result<AssociationInternal> {
    let mut a = after_a_cut(10).await?;
    pass(40 * MS).await;
    sack(&mut a, 15, &[], &[10, 14]).await?;
    assert_eq!(windows(&a), (100_000, 100_000, 1));
    assert!(a.recovery.undo.is_none());
    Ok(a)
}

/// A probe's packet of two small chunks: a cut while it is unanswered is for
/// both, and one of them reported leaves the other a real loss.
#[tokio::test(start_paused = true)]
async fn test_undo_waits_for_every_chunk_of_a_probe() -> Result<()> {
    for lost in [true, false] {
        let mut a = after_a_false_loss().await?;
        send(&mut a, 1, 1_000).await; // 16
        send(&mut a, 2, 100).await;
        to_the_wake(&a).await;
        assert_eq!(tsns(&gather(&mut a).await), [17, 18], "the probe");
        pass(40 * MS).await;
        sack(&mut a, 15, &[(2, 3)], &[]).await?;
        to_the_wake(&a).await;
        assert_eq!(tsns(&gather(&mut a).await), [16]);
        assert_eq!(windows(&a), (50_000, 50_000, 1));
        pass(40 * MS).await;
        let reports: &[u32] = if lost { &[16, 18] } else { &[16, 17, 18] };
        sack(&mut a, 18, &[], reports).await?;
        let whole = (100_000, 100_000, 2);
        assert_eq!(windows(&a), if lost { (50_000, 50_000, 1) } else { whole });
    }
    Ok(())
}

/// The cumulative point passed a probe's chunks before anything newer showed
/// what the probe was for, and a cut in between is for its loss too. The queue
/// holds them no more.
#[tokio::test(start_paused = true)]
async fn test_undo_not_beside_a_probe_whose_chunks_left_the_queue() -> Result<()> {
    for probe in [&[1_000][..], &[100, 100]] {
        let mut a = after_a_false_loss().await?;
        let last = 15 + probe.len() as u32;
        send_on(&mut a, 0, probe).await; // All lost.
        to_the_wake(&a).await;
        assert_eq!(gather(&mut a).await.len(), probe.len(), "the probe");
        send(&mut a, 4, 1_000).await;
        pass(40 * MS).await;
        sack(&mut a, last, &[(2, 4)], &[]).await?;
        assert_eq!(tsns(&gather(&mut a).await), [last + 1]);
        assert_eq!(windows(&a), (50_000, 50_000, 1));
        pass(40 * MS).await;
        // The chunk behind the probe was only late, and of two in the probe
        // the last.
        let reports = [last + 1, last];
        let reports = if probe.len() == 1 {
            &reports[..1]
        } else {
            &reports
        };
        sack(&mut a, last + 4, &[], reports).await?;
        assert_eq!(windows(&a), (50_000, 50_000, 1), "{probe:?}");
    }
    Ok(())
}

/// The chunk that went again was acknowledged above a hole before the
/// cumulative point passed it. Its message was given up all the same, and the
/// chunk FORWARD TSN passed may never have come.
#[tokio::test(start_paused = true)]
async fn test_undo_not_where_a_chunk_given_up_came_above_a_hole() -> Result<()> {
    let mut a = association(10, true);
    a.use_forward_tsn = true;
    a.create_stream(0, false);
    let bounded = a.create_stream(2, false).expect("a stream");
    bounded.set_reliability_params(true, ReliabilityType::Rexmit, 2);
    a.cwnd = 10_600;
    send(&mut a, 1, 1_000).await; // 10
    let whole = ChunkPayloadData {
        stream_identifier: 2,
        unordered: true,
        beginning_fragment: true,
        user_data: Bytes::from(vec![0; 100]),
        ..Default::default()
    };
    let mut rest = whole.clone();
    (rest.beginning_fragment, rest.ending_fragment) = (false, true);
    rest.user_data = Bytes::from(vec![0; 1_160]);
    a.pending_queue.push(whole).await; // 11
    a.pending_queue.push(rest).await; // 12, which never comes
    send(&mut a, 7, 1_000).await;
    assert_eq!(tsns(&send(&mut a, 1, 200).await), [20]);
    pass(40 * MS).await;
    sack(&mut a, 9, &[(4, 6)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [10, 11], "no room for 12");
    pass(2 * MS).await;
    sack(&mut a, 9, &[(2, 2), (4, 6)], &[]).await?; // 11 was late,
    assert_eq!(gather(&mut a).await, []);
    pass(2 * MS).await;
    sack(&mut a, 11, &[(2, 4)], &[]).await?; // and so was 10.
    assert_eq!(gather(&mut a).await, []);
    assert_eq!(a.advanced_peer_tsn_ack_point, 12);
    pass(36 * MS).await;
    sack(&mut a, 20, &[], &[10, 11]).await?;
    assert_eq!(windows(&a), (5_300, 5_300, 0));
    Ok(())
}

/// A stream that sends nothing twice gives each message up as it leaves. That
/// one of them is passed says nothing of a loss, acknowledged above a hole
/// first or not: the cut beside it is taken back.
#[tokio::test(start_paused = true)]
async fn test_undo_outlasts_a_message_that_never_goes_again() -> Result<()> {
    let mut a = association(10, true);
    a.use_forward_tsn = true;
    a.create_stream(0, false);
    let once = a.create_stream(2, false).expect("a stream");
    once.set_reliability_params(true, ReliabilityType::Rexmit, 0);
    send(&mut a, 1, 1_000).await; // 10
    send_on(&mut a, 2, &[1_000]).await; // 11
    send(&mut a, 2, 1_000).await; // 12 and 13
    assert_eq!(tsns(&send_on(&mut a, 2, &[1_000]).await), [14]);
    assert!(a.inflight_queue.get(14).is_some_and(|c| c.abandoned()));
    pass(40 * MS).await;
    sack(&mut a, 9, &[(2, 4)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [10]);
    assert_eq!(windows(&a), (50_000, 50_000, 0));
    pass(MS).await;
    sack(&mut a, 14, &[], &[]).await?;
    pass(39 * MS).await;
    sack(&mut a, 14, &[], &[10]).await?;
    assert_eq!(windows(&a), (100_000, 100_000, 1));
    Ok(())
}

/// A chunk found lost behind the cut that left before it cuts nothing, and is
/// one of that cut's: proven false, its loss leaves the count too.
#[tokio::test(start_paused = true)]
async fn test_undo_takes_a_loss_without_a_cut_out_of_the_count() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 6, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(2, 4)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [10]);
    pass(MS).await;
    sack(&mut a, 9, &[(2, 4), (6, 6)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [14]);
    assert_eq!((windows(&a), losses(&a)), ((50_000, 50_000, 0), (2, 0, 2)));
    pass(40 * MS).await;
    sack(&mut a, 15, &[], &[10, 14]).await?;
    assert_eq!((windows(&a), losses(&a)), ((100_000, 100_000, 1), (0, 0, 2)));
    Ok(())
}

/// The round trips in which a next recovery is one with this one count from
/// the last copy, whose report is the last to come, and not from the cut.
#[tokio::test(start_paused = true)]
async fn test_undo_waits_from_its_last_copy() -> Result<()> {
    let mut a = association(10, true);
    send(&mut a, 6, 1_000).await;
    pass(40 * MS).await;
    sack(&mut a, 9, &[(2, 4)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [10]);
    pass(60 * MS).await;
    sack(&mut a, 9, &[(2, 4), (6, 6)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [14], "60 ms after the cut");
    pass(MS).await;
    sack(&mut a, 15, &[], &[]).await?;
    assert!(!a.in_fast_recovery);
    send(&mut a, 4, 1_000).await; // 16 to 19
    pass(50 * MS).await;
    sack(&mut a, 15, &[(2, 4)], &[]).await?;
    assert_eq!(tsns(&gather(&mut a).await), [16], "111 ms after the cut");
    assert_eq!(windows(&a), (25_000, 25_000, 0));
    assert!(2.0 * a.recovery.srtt < 111.0);
    pass(40 * MS).await;
    sack(&mut a, 19, &[], &[10, 14, 16]).await?;
    assert_eq!(windows(&a), (100_000, 100_000, 1));
    Ok(())
}

/// One SACK clears the last copy of a cut and shows a new loss. The false
/// recovery's cuts go first, both of them, and the new loss has a cut of its
/// own from the whole window, which stands.
#[tokio::test(start_paused = true)]
async fn test_undo_comes_before_the_loss_the_same_sack_shows() -> Result<()> {
    let mut a = after_a_cut(10).await?;
    send(&mut a, 3, 1_000).await; // 16 to 18
    pass(45 * MS).await;
    sack(&mut a, 15, &[(2, 3)], &[14]).await?;
    to_the_wake(&a).await;
    assert_eq!(tsns(&gather(&mut a).await), [16]);
    assert_eq!(windows(&a), (25_000, 25_000, 0));
    send(&mut a, 4, 1_000).await; // 19 to 22
    pass(40 * MS).await;
    sack(&mut a, 18, &[(2, 4)], &[10, 16]).await?;
    assert_eq!(windows(&a), (50_000, 50_000, 1));
    assert_eq!(tsns(&gather(&mut a).await), [19]);
    pass(40 * MS).await;
    sack(&mut a, 22, &[], &[]).await?;
    assert_eq!(windows(&a), (50_000, 50_000, 1));
    Ok(())
}
