//! roomler (#5485): the law of the rate limit alone, and what it holds on
//! an association. What it makes of a path is the agent's `limited` cells.

use super::recovery::recovery_test::{
    association, gather, let_one_pass, pass, sack, send, tsns,
};
use super::*;
use crate::queue::pending_queue::PendingQueue;

const MS: Duration = Duration::from_millis(1);
const PACKET: u64 = 1_188;

impl RateLimit {
    /// Limited to `rate` bytes a second from now on, with no history.
    pub(crate) fn start_at(&mut self, rate: u64) {
        let now = Instant::now();
        self.on = true;
        self.run = Some(Run {
            rate,
            tokens: 0,
            at: now,
            held: false,
            wake: None,
            cuts: None,
            in_vain: None,
            past: VecDeque::new(),
            top: None,
            free: 0,
            lost_at: now,
        });
    }
}

/// The law beside a clock of its own.
struct Law {
    l: RateLimit,
    now: Instant,
}

impl Law {
    fn new() -> Self {
        let mut l = RateLimit::new(PACKET as u32);
        l.turn_on();
        Self {
            l,
            now: Instant::now(),
        }
    }

    /// `span` in which `n` chunks were sent, of which `lost` in a thousand
    /// did not arrive, evenly; `waits`: data waited, and then half of them
    /// for the limit.
    fn sends(&mut self, span: Duration, n: u32, lost: u32, waits: bool) -> Option<Change> {
        for i in 0..n {
            self.now += span / n;
            let gone = (i + 1) * lost / 1_000 > i * lost / 1_000;
            self.l.note(self.now, gone);
            let bytes = if gone { 0 } else { PACKET };
            self.l.note_sack(self.now, bytes, waits);
            self.l.seen.held += u32::from(waits && i % 2 == 0);
        }
        self.l.judge(self.now)
    }

    /// `secs` at the rate, data waiting throughout.
    fn full(&mut self, secs: u64, lost: u32) -> Option<Change> {
        let n = self.rate() * secs / PACKET;
        self.sends(Duration::from_secs(secs), n as u32, lost, true)
    }

    fn rate(&self) -> u64 {
        self.l.rate().expect("limited")
    }

    /// Two sights of a tenth lost while data waited.
    fn start(&mut self) -> u64 {
        assert_eq!(self.sends(2_000 * MS, 400, 100, true), None);
        let change = self.sends(2_000 * MS, 400, 100, true);
        assert_eq!(change, Some(Change::Started(0.1)));
        self.rate()
    }
}

/// It takes a twentieth lost of a hundred chunks in 2 s, twice within 10 s,
/// or once much more, while data waits. The first rate is what arrived then.
#[tokio::test(start_paused = true)]
async fn test_limit_starts_at_the_second_sight_of_loss() {
    let rate = Law::new().start();
    // 360 of 1,188 B in 2 s.
    assert!((205_000..=220_000).contains(&rate), "{rate}");
    let once = Law::new().sends(2_000 * MS, 400, 200, true);
    assert_eq!(once, Some(Change::Started(0.2)));

    for (n, lost, waits, apart, why) in [
        (400, 40, true, 0, "four in a hundred"),
        (80, 100, true, 0, "too few"),
        (5_000, 100, true, 0, "a path that carries 20 Mbit/s"),
        (400, 100, false, 0, "nothing waited"),
        (400, 100, true, 11_000, "too far apart"),
    ] {
        let mut a = Law::new();
        for _ in 0..3 {
            assert_eq!(a.sends(2_000 * MS, n, lost, waits), None, "{why}");
            a.now += apart * MS;
            a.l.seen = Seen::from(a.now);
        }
        assert_eq!(a.l.rate(), None, "{why}");
    }
}

/// Without `limit_by_loss` nothing ever starts it.
#[tokio::test(start_paused = true)]
async fn test_limit_stays_off_unasked() {
    let mut a = Law::new();
    a.l.on = false;
    for _ in 0..5 {
        assert_eq!(a.sends(2_000 * MS, 400, 500, true), None);
    }
    assert_eq!(a.l.rate(), None);
}

/// A loss the rate causes: cut to nine tenths of what got through. With none
/// it climbs while data waits, and stays where nothing asked for more.
#[tokio::test(start_paused = true)]
async fn test_limit_cuts_to_what_got_through_and_climbs_while_data_waits() {
    let mut a = Law::new();
    let first = a.start();
    a.full(1, 0);
    let up = a.rate();
    assert!(up > first);
    a.full(1, 250);
    let cut = a.rate();
    let rule = up as f64 * (1.0 - (0.25 - OWN)) * 0.9;
    assert!((cut as f64 - rule).abs() < 0.01 * rule, "{up} to {cut}");
    a.sends(1_000 * MS, 200, 0, false);
    assert_eq!(a.rate(), cut, "nothing waited");

    // The window lets out two thirds of the rate: the cut goes under that.
    let mut a = Law::new();
    a.start();
    for _ in 0..6 {
        a.full(1, 0);
    }
    let up = a.rate();
    assert!(up > 400_000, "{up}");
    for _ in 0..3 {
        a.sends(300 * MS, (up / PACKET * 3 / 20) as u32, 0, true);
    }
    let part = (up / PACKET * 2 / 3) as u32;
    a.sends(1_000 * MS, part, 100, true);
    assert!(a.rate() < up / 3 * 2, "{up} to {}", a.rate());
}

/// Near the rate that last lost it climbs by a fiftieth at a time, past it
/// twice as steep each time, up to a quarter.
#[tokio::test(start_paused = true)]
async fn test_limit_climbs_slowly_near_what_last_lost() {
    let mut a = Law::new();
    a.start();
    a.full(1, 0);
    let top = a.rate();
    a.full(1, 100);
    let mut last = a.rate();
    let mut steps = vec![];
    for _ in 0..60 {
        if last >= 2 * top {
            break;
        }
        a.full(1, 0);
        steps.push((last * 100 / top, a.rate() * 100 / last - 100));
        last = a.rate();
    }
    for &(at, step) in &steps {
        let near = (86..114).contains(&at);
        assert!(step <= if near { 2 } else { 25 }, "{steps:?}");
    }
    assert!(steps.iter().any(|s| s.1 >= 24), "{steps:?}");
}

/// The path loses three in a hundred whatever is sent. After one bad stretch
/// the rate comes back: three in a hundred is the path's own.
#[tokio::test(start_paused = true)]
async fn test_limit_climbs_over_the_path_s_own_loss() {
    let mut a = Law::new();
    let rate = a.start();
    let fast = (0..60).find_map(|_| a.full(1, 30));
    assert_eq!(fast, Some(Change::LetGo(LetGo::Fast)), "from {rate}");
}

/// Sixty chunks of which none was lost say nothing about a loss of a tenth.
#[tokio::test(start_paused = true)]
async fn test_limit_judges_a_cut_over_enough_chunks() {
    let mut a = Law::new();
    let first = a.start();
    a.sends(600 * MS, 60, 0, true);
    assert_eq!(a.rate(), first, "too few to say so");
    a.sends(1_000 * MS, 110, 0, true);
    assert!(a.rate() > first);
}

/// A gross loss is judged at once, not at the end of the period.
#[tokio::test(start_paused = true)]
async fn test_limit_cuts_at_once_for_a_gross_loss() {
    let mut a = Law::new();
    a.start();
    a.full(1, 0);
    let up = a.rate();
    a.sends(100 * MS, 20, 100, true);
    assert_eq!(a.rate(), up);
    a.sends(100 * MS, 20, 500, true);
    assert!(a.rate() < up);
}

/// A path that lets through far less is found by halves, half at a time, and
/// none of those is a cut that cured nothing.
#[tokio::test(start_paused = true)]
async fn test_limit_cuts_at_most_half_at_a_time() {
    let mut a = Law::new();
    a.start();
    for _ in 0..8 {
        a.full(1, 0);
    }
    let up = a.rate();
    assert!(up > 8 * LEAST, "{up}");
    a.sends(400 * MS, 30, 950, true);
    assert_eq!(a.rate(), up / 2, "a twentieth arrives");
    for _ in 0..8 {
        assert_eq!(a.sends(400 * MS, 30, 950, true), None);
        assert!(a.rate() < up, "no cut is given back on the way");
        if a.rate() == LEAST {
            return;
        }
    }
    panic!("{} is not the least", a.rate());
}

/// Nothing arrives for a while, and all does before and after: an outage, which
/// moves nothing. It is judged once enough came after it, and as any loss where
/// that takes a second, where it left at once, or where much is lost beside it.
#[tokio::test(start_paused = true)]
async fn test_limit_takes_an_outage_for_none_of_its_loss() {
    let up = || {
        let mut a = Law::new();
        a.start();
        for _ in 0..8 {
            a.full(1, 0);
        }
        a
    };
    let mut a = up();
    let rate = a.rate();
    for _ in 0..4 {
        a.sends(300 * MS, 30, 0, true);
        let rate = a.rate();
        a.sends(400 * MS, 30, 1_000, true);
        assert_eq!(a.rate(), rate, "nothing says yet what it was");
        a.sends(300 * MS, 30, 0, true);
        assert!(a.rate() >= rate, "{rate} to {}", a.rate());
    }
    assert!(a.rate() > rate, "it climbs on");
    let run = a.l.run.as_ref().unwrap();
    assert!(a.now - run.lost_at > 2_000 * MS, "and is no loss");

    for (span, lost, after, why) in [
        (400, 1_000, (1_200, 10), "too little came in the second after it"),
        (20, 1_000, (300, 30), "a burst that a full queue dropped"),
        (400, 600, (300, 30), "some of it arrived"),
        (400, 1_000, (300, 30), "a tenth is lost beside it"),
    ] {
        let mut a = up();
        let rate = a.rate();
        a.sends(300 * MS, 30, if why.starts_with("a tenth") { 200 } else { 0 }, true);
        a.sends(span * MS, 30, lost, true);
        a.sends(after.0 * MS, after.1, 0, true);
        assert!(a.rate() < rate, "{why}: {rate} to {}", a.rate());
    }
}

/// And outages start nothing, however often they come.
#[tokio::test(start_paused = true)]
async fn test_limit_is_not_started_by_outages() {
    let mut a = Law::new();
    for _ in 0..10 {
        a.sends(800 * MS, 200, 0, true);
        a.sends(400 * MS, 40, 1_000, true);
        a.sends(800 * MS, 200, 0, true);
        assert_eq!(a.l.rate(), None);
    }
}

/// A loss too small for one period to show is loss all the same once ten
/// seconds say so: it does not climb as on a path that loses nothing. What the
/// path loses by itself is none.
#[tokio::test(start_paused = true)]
async fn test_limit_is_not_calm_while_it_loses_a_little_more() {
    for (lost, calm) in [(45, false), (20, true)] {
        let mut a = Law::new();
        a.start();
        a.l.run.as_mut().unwrap().cuts = None;
        let mut most = Duration::ZERO;
        for _ in 0..15 {
            if a.full(1, lost).is_some() {
                break;
            }
            most = most.max(a.now - a.l.run.as_ref().unwrap().lost_at);
            println!("{lost}: {} {most:?}", a.rate());
        }
        assert_eq!(most >= CALM, calm, "{lost} in a thousand: {most:?}");
    }
}

/// The first rate is of what arrives now, not of a load long over.
#[tokio::test(start_paused = true)]
async fn test_limit_forgets_what_arrived_long_ago() {
    let fresh = Law::new().start();
    let mut a = Law::new();
    a.sends(900 * MS, 900, 0, true);
    a.now += 11_000 * MS;
    a.l.see_anew(a.now);
    assert_eq!(a.start(), fresh);
}

/// Ten seconds without loss, and no less, let go at 20 Mbit/s.
#[tokio::test(start_paused = true)]
async fn test_limit_is_calm_before_it_lets_go_at_a_fast_rate() {
    let mut a = Law::new();
    a.start();
    let run = a.l.run.as_mut().unwrap();
    (run.rate, run.cuts, run.lost_at) = (FAST, None, a.now);
    for _ in 0..9 {
        assert_eq!(a.sends(1_000 * MS, 1_000, 0, true), None);
    }
    let gone = (0..2).find_map(|_| a.sends(1_000 * MS, 1_000, 0, true));
    assert_eq!(gone, Some(Change::LetGo(LetGo::Fast)));
}

/// It climbs to half as much again as was asked of the path, and after ten
/// seconds without loss to four times as much.
#[tokio::test(start_paused = true)]
async fn test_limit_climbs_no_further_than_was_asked() {
    let mut a = Law::new();
    a.start();
    let asks = |a: &mut Law, secs| {
        for _ in 0..secs {
            assert_eq!(a.sends(1_000 * MS, 300, 0, true), None);
        }
        a.rate() as f64 / (300.0 * PACKET as f64)
    };
    let soon = asks(&mut a, 8);
    assert!((1.5..1.9).contains(&soon), "{soon}");
    let calm = asks(&mut a, 30);
    assert!((4.0..5.1).contains(&calm), "{calm}");
}

/// The path's own loss is what it lost at a clearly lower rate, in the last
/// minute; with nothing to say so it is taken for a fiftieth.
#[tokio::test(start_paused = true)]
async fn test_limit_reads_the_path_s_own_loss_at_a_lower_rate() {
    let mut a = Law::new();
    a.start();
    let now = a.now;
    let run = a.l.run.as_mut().unwrap();
    let mut lost = |rate, lost| {
        run.rate = rate;
        let mut seen = Seen::from(now);
        (seen.came, seen.lost) = (1_000 - lost, lost);
        run.remember(now, &seen);
    };
    lost(200_000, 60);
    lost(300_000, 300);
    let own = |rate, at| {
        let run = Run { rate, past: run.past.clone(), ..*run };
        run.own(at)
    };
    assert_eq!(own(300_000, now), 0.06);
    assert_eq!(own(220_000, now), OWN, "nothing clearly lower");
    assert_eq!(own(400_000, now), 0.18);
    assert_eq!(own(300_000, now + MEMORY + MS), OWN, "a minute later");
}

/// Cuts that do not halve the loss: three, the start among them, and the limit
/// goes and stays away for a minute.
#[tokio::test(start_paused = true)]
async fn test_limit_goes_where_three_cuts_do_not_help() {
    let mut a = Law::new();
    let mut rates = vec![a.start()];
    let gone = (0..20).find_map(|_| {
        let gone = a.full(1, 100);
        rates.extend(a.l.rate());
        gone
    });
    assert_eq!(gone, Some(Change::LetGo(LetGo::NotOurs)));
    rates.dedup();
    assert_eq!(rates.len(), 3, "the start and two cuts: {rates:?}");
    assert!(!a.l.knows);
    assert_eq!(a.l.rate(), None);
    for _ in 0..29 {
        let seen = a.sends(2_000 * MS, 400, 100, true);
        assert_eq!(seen, None, "it rests");
    }
    let again = (0..3).find_map(|_| a.sends(2_000 * MS, 400, 100, true));
    assert_eq!(again, Some(Change::Started(0.1)));
    // In vain again: two minutes now.
    let gone = (0..20).find_map(|_| a.full(1, 100));
    assert_eq!(gone, Some(Change::LetGo(LetGo::NotOurs)));
    let rests = (1..100).find(|_| a.sends(2_000 * MS, 400, 100, true).is_some());
    assert!((60..=62).contains(&rests.unwrap()), "{rests:?} spans of 2 s");
}

/// The same later on: the rate goes back to what it was before the cuts, and
/// the loss is the path's own from then on.
#[tokio::test(start_paused = true)]
async fn test_limit_gives_a_vain_cut_back() {
    let mut a = Law::new();
    a.start();
    a.full(1, 0);
    let before = a.rate();
    let mut rates = vec![];
    for _ in 0..20 {
        assert_eq!(a.full(1, 100), None);
        rates.push(a.rate());
        if a.rate() >= before {
            break;
        }
    }
    rates.dedup();
    assert_eq!(rates.len(), 4, "three cuts and back: {rates:?}");
    assert_eq!(a.rate(), before);
    a.full(1, 100);
    assert!(a.rate() > before, "it climbs over that loss");
    // Though the path loses nothing for a while at a lower rate, for a minute.
    let run = a.l.run.as_mut().unwrap();
    let mut seen = Seen::from(a.now);
    seen.came = 10_000;
    let rate = std::mem::replace(&mut run.rate, 1_000);
    run.remember(a.now, &seen);
    run.rate = rate;
    assert!((0.09..0.11).contains(&run.own(a.now + 50_000 * MS)));
    assert!(run.own(a.now + 61_000 * MS) < 0.03);
}

/// It lets go at a rate that needs no limit, and a minute after the last loss
/// where little is asked; then one sight of loss starts it again.
#[tokio::test(start_paused = true)]
async fn test_limit_lets_go_and_starts_again_at_first_sight() {
    let mut a = Law::new();
    a.start();
    let fast = (0..60).find_map(|_| a.full(1, 0));
    assert_eq!(fast, Some(Change::LetGo(LetGo::Fast)));
    a.sends(300 * MS, 150, 0, true);
    let again = a.sends(300 * MS, 150, 100, true);
    assert_eq!(again, Some(Change::Started(0.1)));

    let mut a = Law::new();
    a.start();
    let quiet = (1..100).find_map(|s| Some((s, a.sends(1_000 * MS, 60, 0, true)?)));
    let Some((secs, Change::LetGo(LetGo::Quiet))) = quiet else {
        panic!("{quiet:?}");
    };
    assert!((60..70).contains(&secs), "{secs}");
}

/// Two packets at once and the rest at the rate, whatever a pause before; and
/// what a late wake missed is made good, up to 4 ms of it.
#[tokio::test(start_paused = true)]
async fn test_limit_spaces_what_leaves() {
    for (rate, late, burst) in [(350_000, 1, 2), (2_000_000, 3, 7)] {
        let mut l = RateLimit::new(PACKET as u32);
        l.start_at(rate);
        let leave = |l: &mut RateLimit, now: Instant| {
            l.begin(now);
            let mut n = 0;
            while l.lets() {
                l.pay((PACKET - HEADERS) as usize);
                n += 1;
            }
            (n, l.wake().expect("a wake") - now)
        };
        let mut now = Instant::now() + 1_000 * MS;
        let (n, wait) = leave(&mut l, now);
        assert_eq!(n, burst, "after a second's pause");
        let mut sent = 0;
        let start = now;
        let mut due = now + wait;
        while now - start < 1_000 * MS {
            now = due + late * MS; // A timer's tick late.
            let (n, wait) = leave(&mut l, now);
            assert!(n <= burst);
            sent += n * PACKET;
            due = now + wait;
        }
        let most = rate + 10 * PACKET;
        assert!((rate * 97 / 100..=most).contains(&sent), "{sent} B at {rate}");
    }
}

/// On an association: once limited, a repair leaves before new data and both
/// wait for the rate, but T3-rtx's own packet does not.
#[tokio::test(start_paused = true)]
async fn test_limit_holds_repairs_first_and_never_t3() -> Result<()> {
    let mut a = association(1, true);
    a.limit_by_loss();
    a.pending_queue.gauge_reader().let_limit(true);
    assert_eq!(send(&mut a, 6, 1_000).await.len(), 6, "no limit yet");
    a.limit.start_at(100_000);
    pass(15 * MS).await;
    // 1 to 3 are missing, so three repairs are due, and new data waits.
    sack(&mut a, 0, &[(4, 6)], &[]).await?;
    let first = send(&mut a, 3, 1_000).await;
    assert_eq!(tsns(&first), [1, 2], "two packets, repairs");
    assert!(gather(&mut a).await.is_empty(), "the rest waits");
    let wake = a.limit_wake().expect("a wake");
    pass(wake - Instant::now()).await;
    assert_eq!(tsns(&gather(&mut a).await), [3]);
    pass(a.limit_wake().unwrap() - Instant::now()).await;
    assert_eq!(tsns(&gather(&mut a).await), [7], "then new data");
    // T3-rtx expires while the limit holds.
    a.recovery_on_t3();
    a.inflight_queue.mark_all_to_retrasmit();
    assert!(!gather(&mut a).await.is_empty());
    Ok(())
}

/// Nothing is in flight, and what waits is over the rate: it waits all the
/// same, and has its wake.
#[tokio::test(start_paused = true)]
async fn test_limit_holds_the_only_chunk_too() {
    let mut a = association(1, true);
    a.limit.start_at(100_000);
    a.limit.pay(1_000);
    assert!(send(&mut a, 1, 1_000).await.is_empty());
    pass(a.limit_wake().expect("a wake") - Instant::now()).await;
    assert_eq!(tsns(&gather(&mut a).await), [1]);
}

/// A probe's chunk that may pass a full window waits for the rate too, and
/// passes once it may leave: the pass is not spent on the wait.
#[tokio::test(start_paused = true)]
async fn test_limit_keeps_a_probe_s_pass_while_it_holds_it() {
    let mut a = association(1, true);
    assert_eq!(send(&mut a, 4, 1_000).await.len(), 4);
    a.cwnd = 4_000;
    a.limit.start_at(100_000);
    a.limit.pay(1_000);
    let_one_pass(&mut a);
    assert!(send(&mut a, 2, 1_000).await.is_empty(), "the rate holds it");
    assert!(a.may_pass_the_window(), "and it may pass yet");
    pass(a.limit_wake().expect("a wake") - Instant::now()).await;
    assert_eq!(tsns(&gather(&mut a).await), [5]);
    assert!(!a.may_pass_the_window(), "one, and no more");
    pass(1_000 * MS).await;
}

/// On an association, while the rate is limited and only then, a small message
/// passes a large one of another stream.
#[tokio::test(start_paused = true)]
async fn test_limit_lets_small_messages_pass_only_while_it_limits() {
    for limited in [false, true] {
        let mut a = association(1, true);
        for (stream, begins, ends) in [(1, true, false), (1, false, true), (2, true, true)] {
            let c = ChunkPayloadData {
                stream_identifier: stream,
                beginning_fragment: begins,
                ending_fragment: ends,
                user_data: Bytes::from(vec![0; 1_000]),
                ..Default::default()
            };
            a.pending_queue.push(c).await;
        }
        if limited {
            a.limit.start_at(100_000);
            pass(100 * MS).await;
        }
        gather(&mut a).await;
        let first = a.inflight_queue.get(1).unwrap().stream_identifier;
        assert_eq!(first, if limited { 2 } else { 1 });
    }
}

/// What arrived, what was found lost and what came twice reach the law, and
/// what it does reaches the gauges.
#[tokio::test(start_paused = true)]
async fn test_limit_hears_what_the_recovery_finds() -> Result<()> {
    let mut a = association(1, true);
    a.limit_by_loss();
    a.pending_queue.gauge_reader().let_limit(true);
    pass(MS).await;
    send(&mut a, 6, 1_000).await;
    pass(15 * MS).await;
    sack(&mut a, 0, &[(4, 6)], &[]).await?;
    let seen = a.limit.seen;
    assert_eq!((seen.came, seen.lost, seen.bytes), (3, 3, 3_000));
    gather(&mut a).await;
    pass(15 * MS).await;
    sack(&mut a, 6, &[], &[2]).await?;
    let seen = a.limit.seen;
    assert_eq!((seen.came, seen.lost), (6, 2), "one was only late");

    // Sent before the period began: another period's.
    let before = seen.since - MS;
    a.limit.note(before, true);
    assert_eq!(a.limit.seen.lost, 2);

    // And it is judged: a fifth lost of a hundred while data waited.
    send(&mut a, 1, 1_000).await;
    pass(2_000 * MS).await;
    (a.limit.seen.came, a.limit.seen.lost) = (80, 20);
    a.limit.seen.waited = true;
    a.limit.busy = (1_000 * MS, 200_000);
    sack(&mut a, 7, &[], &[]).await?;
    assert_eq!(a.limit.rate(), Some(200_000));
    let gauge = a.pending_queue.gauges().read(false).limit.unwrap();
    assert_eq!((gauge.bps, gauge.starts, gauge.let_go), (1_600_000, 1, None));
    assert!((190..=200).contains(&gauge.start_loss), "{gauge:?}");
    Ok(())
}

/// Until the caller lets it, and once it no longer does, loss starts nothing,
/// and what runs goes.
#[tokio::test(start_paused = true)]
async fn test_limit_runs_only_while_the_caller_lets_it() {
    let mut a = association(1, true);
    a.limit_by_loss();
    let caller = a.pending_queue.gauge_reader();
    for (may, now) in [
        (None, (0, 0, None)),
        (Some(true), (1_600_000, 1, None)),
        (Some(false), (0, 1, Some(LetGo::Held))),
        (Some(true), (1_600_000, 2, Some(LetGo::Held))),
    ] {
        may.inspect(|&may| caller.let_limit(may));
        // A fifth lost of a hundred while data waited.
        pass(2_000 * MS).await;
        a.limit.seen = Seen::from(Instant::now() - 2_000 * MS);
        (a.limit.seen.came, a.limit.seen.lost) = (80, 20);
        a.limit.seen.waited = true;
        a.limit.busy = (1_000 * MS, 200_000);
        (a.limit.knows, a.limit.sighted) = (true, Some(Instant::now()));
        a.judge_the_rate(Instant::now());
        let limit = caller.peek().limit.unwrap();
        assert_eq!((limit.bps, limit.starts, limit.let_go), now, "let {may:?}");
        // What it saw while it was not let starts nothing later.
        let kept = a.limit.knows || a.limit.sighted.is_some() || a.limit.seen.all() > 0;
        assert!(caller.limit_let() || !kept, "let {may:?}");
    }
}

/// Without the recovery nothing says what is lost: it stays off, and the
/// gauges say so.
#[tokio::test(start_paused = true)]
async fn test_limit_needs_the_recovery() {
    let mut a = association(1, false);
    a.limit_by_loss();
    assert!(!a.limit.on);
    assert_eq!(a.pending_queue.gauges().read(false).limit, None);
}

/// Between two messages a small one of another stream goes first, but never
/// before an earlier one of its own stream, nor into a message, and not more
/// than eight in a row.
#[tokio::test(start_paused = true)]
async fn test_limit_lets_a_small_message_pass_a_large_one() {
    let queue = PendingQueue::new();
    let push = |stream: u16, id: u32, of: u32| {
        let queue = &queue;
        async move {
            for i in 0..of {
                let c = ChunkPayloadData {
                    stream_identifier: stream,
                    stream_sequence_number: id as u16,
                    beginning_fragment: i == 0,
                    ending_fragment: i + 1 == of,
                    user_data: Bytes::from_static(b"x"),
                    ..Default::default()
                };
                queue.push(c).await;
            }
        }
    };
    push(1, 1, 3).await;
    push(1, 2, 3).await;
    push(2, 3, 2).await;
    push(2, 4, 1).await;
    push(3, 5, 1).await;
    push(1, 6, 1).await;
    let mut left = vec![];
    while !queue.is_empty() {
        queue.small_one_first();
        let c = queue.peek().unwrap();
        let c = queue.pop(c.beginning_fragment, c.unordered).unwrap();
        left.push(c.stream_sequence_number);
    }
    assert_eq!(left, [5, 1, 1, 1, 2, 2, 2, 6, 3, 3, 4]);

    push(1, 0, 2).await;
    for i in 1..=20 {
        push(2, i, 1).await;
    }
    let ahead = std::iter::from_fn(|| {
        queue.small_one_first();
        let c = queue.peek().unwrap();
        queue.pop(c.beginning_fragment, c.unordered);
        (c.stream_identifier == 2).then_some(())
    });
    assert_eq!(ahead.count(), 8);
    // The large one is under way: nothing comes between its chunks.
    queue.small_one_first();
    assert_eq!(queue.peek().unwrap().stream_identifier, 1);
}
