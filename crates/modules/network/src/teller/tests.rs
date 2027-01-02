// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! The teller with a network that is a number: a change adds one, a reading
//! takes the number after its wait, and what is told is the number that was
//! read. The clock is paused, so every wait here is exact and takes no time.

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicIsize, AtomicUsize};

/// What a step of a pass does in place of its work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    Fail,
    /// It finds a row that this server does not know.
    OddRow,
    /// It finds that the network's own row is away.
    NoNetwork,
    Panic,
    Hang,
}

/// What a step does the next times, by network. After that it does its work.
type Plan = Mutex<HashMap<Net, VecDeque<Does>>>;

fn reading(shared: &Shared) -> &Plan {
    &shared.reading
}

fn telling(shared: &Shared) -> &Plan {
    &shared.telling
}

#[derive(Default)]
struct Numbers {
    /// The network as the database has it.
    is: u64,
    /// The numbers told, each with the time and what was news.
    told: Vec<(Instant, u64, News)>,
    /// Who has left, as told without a reading: whom, and of whom.
    early: Vec<(HashSet<ObjectId>, HashSet<ObjectId>)>,
}

#[derive(Default)]
struct Shared {
    nets: Mutex<HashMap<Net, Numbers>>,
    reading: Plan,
    telling: Plan,
    /// The devices that every reading finds.
    devices: Mutex<HashMap<ObjectId, NodeRef>>,
    /// The access rules that no reading can read.
    odd_rules: Mutex<Vec<OddRow>>,
    /// Whose queue is full, for so many passes.
    full: Mutex<HashMap<ObjectId, u32>>,
    /// Every socket is gone.
    away: AtomicBool,
    /// The copy of the probe that panics, counted down.
    panics_at_copy: AtomicIsize,
    at_once: AtomicUsize,
    most_at_once: AtomicUsize,
}

struct Probe {
    shared: Arc<Shared>,
    a_reading_takes: Duration,
    /// Sockets here.
    here: usize,
}

impl Clone for Probe {
    fn clone(&self) -> Self {
        let left = self.shared.panics_at_copy.fetch_sub(1, Ordering::SeqCst);
        assert_ne!(left, 1, "as the test has it");
        Self {
            shared: self.shared.clone(),
            a_reading_takes: self.a_reading_takes,
            here: self.here,
        }
    }
}

impl Probe {
    fn new(a_reading_takes: Duration) -> Self {
        Self {
            shared: Arc::default(),
            a_reading_takes,
            here: 1,
        }
    }

    /// Change the network, and hand it in as a producer does: the write first.
    fn change(&self, teller: &Teller, net: Net) -> u64 {
        let is = {
            let mut nets = held(&self.shared.nets);
            let net = nets.entry(net).or_default();
            net.is += 1;
            net.is
        };
        teller.hand_in(self, net, |news| {
            news.changed.insert(node(is));
        });
        is
    }

    fn told(&self, net: Net) -> Vec<(Instant, u64, News)> {
        let nets = held(&self.shared.nets);
        nets.get(&net).map(|n| n.told.clone()).unwrap_or_default()
    }

    fn numbers(&self, net: Net) -> Vec<u64> {
        self.told(net).into_iter().map(|(_, is, _)| is).collect()
    }

    fn will(&self, step: fn(&Shared) -> &Plan, net: Net, does: &[Does]) {
        let mut plan = held(step(&self.shared));
        plan.entry(net).or_default().extend(does);
    }
}

async fn does(step: &Plan, net: Net) -> Option<Does> {
    let next = held(step).get_mut(&net).and_then(VecDeque::pop_front);
    match next {
        Some(Does::Panic) => panic!("as the test has it"),
        Some(Does::Hang) => std::future::pending().await,
        fails => fails,
    }
}

struct Running<'a>(&'a Shared);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.at_once.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Work for Probe {
    type Reading = u64;

    async fn read(&self, net: Net, _lists: bool) -> Result<u64, Unread> {
        let shared = &*self.shared;
        let now = shared.at_once.fetch_add(1, Ordering::SeqCst) + 1;
        let _running = Running(shared);
        shared.most_at_once.fetch_max(now, Ordering::SeqCst);
        // What the reading has is from here on: a write that comes later may or
        // may not be in it.
        let is = held(&shared.nets).entry(net).or_default().is;
        sleep(self.a_reading_takes).await;
        match does(&shared.reading, net).await {
            None => Ok(is),
            Some(Does::OddRow) => Err(Unread::OddRow {
                collection: "overlay_policies".into(),
                row: Some(node(5)),
                why: "as the test has it".into(),
            }),
            Some(Does::NoNetwork) => Err(DaoError::NotFound.into()),
            Some(_) => Err(DaoError::Validation("as the test has it".into()).into()),
        }
    }

    async fn tell(&self, is: u64, job: &Job) -> Told {
        let failed = does(&self.shared.telling, job.net).await;
        assert_eq!(failed, None, "telling does not fail, it panics or hangs");
        let away = self.shared.away.load(Ordering::SeqCst);
        let mut told = Told {
            here: if away { 0 } else { self.here },
            devices: held(&self.shared.devices).clone(),
            odd_rules: held(&self.shared.odd_rules).clone(),
            ..Told::default()
        };
        let mut full = held(&self.shared.full);
        full.retain(|id, passes| {
            if *passes > 0 {
                *passes -= 1;
                told.behind.insert(*id, Behind::default());
            }
            *passes > 0
        });
        job.turn.push(|| {
            for id in &job.news.joined {
                job.turn.note_listed(*id);
            }
            let mut nets = held(&self.shared.nets);
            let net = nets.entry(job.net).or_default();
            net.told.push((Instant::now(), is, job.news.clone()));
        });
        told
    }

    fn tell_gone(&self, job: &Job) {
        let gone = job.news.gone.iter().filter(|(_, gone)| !gone.said);
        let gone: HashSet<ObjectId> = gone.map(|(id, _)| *id).collect();
        if !gone.is_empty() {
            let whom = job.devices.keys().copied().collect();
            let mut nets = held(&self.shared.nets);
            nets.entry(job.net).or_default().early.push((whom, gone));
        }
    }
}

fn net() -> Net {
    Net {
        tenant_id: ObjectId::new(),
        network_id: ObjectId::new(),
    }
}

fn node(n: u64) -> ObjectId {
    let mut bytes = [0; 12];
    bytes[4..].copy_from_slice(&n.to_be_bytes());
    ObjectId::from_bytes(bytes)
}

fn teller() -> Teller {
    Teller::new(None)
}

const MS: Duration = Duration::from_millis(1);

/// A quiet network waits for nothing but its reading.
#[tokio::test(start_paused = true)]
async fn a_quiet_network_is_told_at_once() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(5 * MS);
    for _ in 0..3 {
        let began = Instant::now();
        probe.change(&teller, net);
        assert!(teller.settled(&probe, net).await);
        let last = probe.told(net).pop().unwrap();
        assert_eq!(last.0 - began, 5 * MS);
        sleep(MS * 200).await;
    }
    assert_eq!(probe.numbers(net), [1, 2, 3]);
}

/// Two passes of one network start 100 ms apart, and what changes meanwhile
/// goes out together.
#[tokio::test(start_paused = true)]
async fn many_changes_at_once_go_out_in_two_passes() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(5 * MS);
    let began = Instant::now();
    for _ in 0..50 {
        probe.change(&teller, net);
        sleep(MS).await;
    }
    assert!(teller.settled(&probe, net).await);
    let told = probe.told(net);
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[1].1, 50);
    assert_eq!(told[1].0 - began, 105 * MS);
    let news: usize = told.iter().map(|(_, _, news)| news.changed.len()).sum();
    assert_eq!(news, 50, "each change is told once");
}

/// Whatever is handed in, and whenever, is told from a reading that began after
/// it was written, and no reading is told behind a later one.
#[tokio::test(start_paused = true)]
async fn a_change_is_told_from_a_reading_that_has_it() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(37 * MS);
    let mut wrote = HashMap::new();
    for step in 0..200u64 {
        let is = probe.change(&teller, net);
        wrote.insert(node(is), is);
        sleep(MS * (step * 7919 % 61) as u32).await;
    }
    assert!(teller.settled(&probe, net).await);
    let mut last = 0;
    for (_, read, news) in probe.told(net) {
        assert!(read >= last, "{read} behind {last}");
        last = read;
        for id in &news.changed {
            assert!(
                read >= wrote[id],
                "told at {read} what was written at {}",
                wrote[id]
            );
            wrote.remove(&id.clone()).unwrap();
        }
    }
    assert_eq!(last, 200);
    assert!(wrote.is_empty(), "not told: {wrote:?}");
}

/// A reading that fails tells nobody, and everything it took is told once the
/// network can be read again: after 1, 2 and 4 seconds here. Who has left is
/// said at once, and once.
#[tokio::test(start_paused = true)]
async fn a_reading_that_fails_is_made_again() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    probe.will(reading, net, &[Does::Fail; 3]);
    let began = Instant::now();
    probe.change(&teller, net);
    teller.hand_in(&probe, net, |news| {
        news.gone.insert(node(100), Gone::default());
        news.joined.insert(node(101));
    });
    sleep(Duration::from_secs(3)).await;
    probe.change(&teller, net);
    assert!(probe.told(net).is_empty());
    sleep(Duration::from_secs(10)).await;
    let told = probe.told(net);
    assert_eq!(told.len(), 1, "{told:?}");
    let (at, is, news) = &told[0];
    assert_eq!(*at - began, Duration::from_secs(7) + 4 * MS);
    assert_eq!((*is, news.changed.len()), (2, 2));
    assert!(news.gone.contains_key(&node(100)) && news.joined.contains(&node(101)));
    assert_eq!(held(&probe.shared.nets)[&net].early.len(), 1);
}

/// Who leaves while a network cannot be read is told at once: neither the wait
/// for the next try nor a reading that hangs is ahead of it.
#[tokio::test(start_paused = true)]
async fn who_leaves_a_network_that_cannot_be_read_is_told_at_once() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    probe.will(reading, net, &[Does::Fail; 5]);
    probe.will(reading, net, &[Does::Hang]);
    probe.change(&teller, net);
    // The fifth try failed after 15 s, and the next one is 16 s away.
    sleep(Duration::from_secs(16)).await;
    let early = || held(&probe.shared.nets)[&net].early.len();
    assert_eq!(early(), 0);
    teller.hand_in(&probe, net, |news| {
        news.gone.insert(node(100), Gone::default());
    });
    sleep(MS).await;
    assert_eq!(early(), 1);
    // The sixth is over 10 s later, and then comes the longest wait.
    sleep(Duration::from_secs(39)).await;
    assert!(probe.told(net).is_empty());
    sleep(Duration::from_secs(2)).await;
    let told = probe.told(net);
    assert_eq!((told.len(), early()), (1, 1), "{told:?}");
    assert!(told[0].2.gone.contains_key(&node(100)));
}

/// A network whose own row is away has nothing to read. Who leaves it is told all
/// the same, once, to the devices of the last reading that have not left either.
#[tokio::test(start_paused = true)]
async fn who_leaves_a_network_that_is_not_there_is_told_to_its_devices() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    for n in 1..=3 {
        let device = NodeRef::Agent { agent_id: node(n) };
        held(&probe.shared.devices).insert(node(n), device);
    }
    probe.change(&teller, net);
    assert!(teller.settled(&probe, net).await);
    // The first is said when a reading has failed, and not again after the next.
    probe.will(reading, net, &[Does::Fail]);
    probe.will(reading, net, &[Does::NoNetwork; 3]);
    for n in 1..=3 {
        teller.hand_in(&probe, net, |news| {
            news.gone.insert(node(n), Gone::default());
        });
        assert!(teller.settled(&probe, net).await, "{n}");
    }
    let of = |ns: &[u64]| -> HashSet<ObjectId> { ns.iter().map(|n| node(*n)).collect() };
    assert_eq!(
        held(&probe.shared.nets)[&net].early,
        [
            (of(&[1, 2, 3]), of(&[1])),
            (of(&[2, 3]), of(&[2])),
            (of(&[3]), of(&[3])),
        ]
    );
    assert_eq!(probe.told(net).len(), 1, "what was read, once");
    sleep(MS).await;
    assert!(teller.desks().is_empty(), "nobody is left to tell");
}

/// Passes that panic one after another have their waits between them, also when
/// somebody has left.
#[tokio::test(start_paused = true)]
async fn a_leave_does_not_make_passes_that_panic_a_loop() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    probe.will(telling, net, &[Does::Panic; 3]);
    let began = Instant::now();
    teller.hand_in(&probe, net, |news| {
        news.gone.insert(node(100), Gone::default());
    });
    sleep(Duration::from_secs(10)).await;
    let told = probe.told(net);
    assert_eq!(told.len(), 1, "{told:?}");
    // The second try is there for the leave alone, then 2 s and 4 s.
    assert_eq!(told[0].0 - began, 6_103 * MS);
    assert_eq!(held(&probe.shared.nets)[&net].early.len(), 1);
}

/// No wait grows past half a minute.
#[test]
fn the_waits_double_up_to_half_a_minute() {
    let limits = Limits::for_pool(None);
    let waits: Vec<u64> = (1..=8).map(|n| limits.after(n).as_secs()).collect();
    assert_eq!(waits, [1, 2, 4, 8, 16, 30, 30, 30]);
    assert_eq!(limits.after(u32::MAX), limits.retry_most);
}

/// A reading that never returns is one that failed, after its ten seconds, and
/// holds up no other network.
#[tokio::test(start_paused = true)]
async fn a_reading_that_never_returns_is_given_up() {
    let (teller, stuck, other) = (teller(), net(), net());
    let probe = Probe::new(MS);
    probe.will(reading, stuck, &[Does::Hang]);
    let began = Instant::now();
    probe.change(&teller, stuck);
    sleep(MS).await;
    probe.change(&teller, other);
    assert!(teller.settled(&probe, other).await);
    assert!(began.elapsed() < 10 * MS, "{:?}", began.elapsed());
    sleep(Duration::from_secs(12)).await;
    let told = probe.told(stuck);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].0 - began, Duration::from_secs(11) + MS);
}

/// A panic in either step of a pass costs that pass: the next one tells what it
/// took.
#[tokio::test(start_paused = true)]
async fn a_pass_that_panics_is_made_again() {
    for step in [reading as fn(&Shared) -> &Plan, telling] {
        let (teller, net) = (teller(), net());
        let probe = Probe::new(MS);
        probe.will(step, net, &[Does::Panic, Does::Panic]);
        probe.change(&teller, net);
        assert!(teller.settled(&probe, net).await, "after 1 and 2 seconds");
        assert_eq!(probe.numbers(net), [1]);
        // And the network goes on as any other.
        probe.change(&teller, net);
        assert!(teller.settled(&probe, net).await);
        assert_eq!(probe.numbers(net), [1, 2]);
    }
}

/// A push that never returns: the pass is ended when it has made no step for 15
/// seconds, and the worker starts the next one by itself.
#[tokio::test(start_paused = true)]
async fn a_pass_that_stands_still_is_ended_and_made_again() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    probe.will(telling, net, &[Does::Hang]);
    let began = Instant::now();
    probe.change(&teller, net);
    sleep(Duration::from_secs(40)).await;
    let told = probe.told(net);
    assert_eq!(told.len(), 1, "{told:?}");
    // Two looks 15 seconds apart, the wait of a second, the reading.
    assert_eq!(told[0].0 - began, Duration::from_secs(31) + MS);
}

/// A pass whose turn was taken from it pushes nothing more. While a push runs,
/// the turn cannot be taken, so nobody pushes beside it.
#[test]
fn a_turn_that_is_over_pushes_nothing() {
    let turn = Turn::default();
    assert_eq!(turn.push(|| 1), Some(1));
    turn.push(|| assert!(!turn.end(), "a push runs"));
    assert_eq!(turn.steps(), 2);
    assert!(turn.end());
    assert_eq!(turn.push(|| 1), None);
    assert_eq!(turn.steps(), 2, "a push that was refused is no step");
}

/// A worker that panics outside of its pass: what it had taken is put back, and
/// another one tells it.
#[tokio::test(start_paused = true)]
async fn a_worker_that_panics_is_replaced() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    // The worker copies the work for its pass, after it has taken the news: the
    // third copy, behind the one of the hand-in and the worker's own.
    probe.shared.panics_at_copy.store(3, Ordering::SeqCst);
    let began = Instant::now();
    probe.change(&teller, net);
    assert!(teller.settled(&probe, net).await);
    let told = probe.told(net);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!((told[0].1, told[0].2.changed.len()), (1, 1));
    assert_eq!(told[0].0 - began, Duration::from_secs(1) + MS);
}

/// A server that ends drops its workers, whatever they hold, and none of them
/// starts another.
#[test]
fn a_server_that_ends_starts_no_worker() {
    let (teller, probe) = (teller(), Probe::new(3_600 * 1_000 * MS));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let nets: Vec<Net> = (0..20).map(|_| net()).collect();
    runtime.block_on(async {
        for net in &nets {
            probe.change(&teller, *net);
        }
        sleep(50 * MS).await;
    });
    drop(runtime);
    for net in &nets {
        assert!(probe.told(*net).is_empty());
    }
}

/// A hundred networks wake at once and each reading takes a second. Of the
/// driver's 10 connections the readings use 4, two for each, and a network that
/// waits 49 seconds for its place has its ten seconds from there.
#[tokio::test(start_paused = true)]
async fn a_hundred_networks_at_once_share_half_the_pool() {
    let teller = teller();
    let probe = Probe::new(Duration::from_secs(1));
    let nets: Vec<Net> = (0..100).map(|_| net()).collect();
    let began = Instant::now();
    for net in &nets {
        probe.change(&teller, *net);
    }
    sleep(Duration::from_secs(60)).await;
    let mut last = Duration::ZERO;
    for net in &nets {
        let told = probe.told(*net);
        assert_eq!(told.len(), 1, "told once, and no reading of its failed");
        last = last.max(told[0].0 - began);
    }
    assert_eq!(probe.shared.most_at_once.load(Ordering::SeqCst), 2);
    assert_eq!(last, Duration::from_secs(50));
}

/// Never more than half the pool, and always one reading.
#[test]
fn the_readings_use_at_most_half_the_pool() {
    for (pool, readings) in [
        (None, 2),
        (Some(2), 1),
        (Some(1), 1),
        (Some(20), 5),
        (Some(100), 25),
    ] {
        assert_eq!(Limits::for_pool(pool).readings, readings, "{pool:?}");
    }
}

/// A caller goes on after five seconds, told or not. With nothing to tell it
/// does not wait.
#[tokio::test(start_paused = true)]
async fn a_caller_does_not_wait_for_longer_than_five_seconds() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    let began = Instant::now();
    assert!(teller.settled(&probe, net).await);
    assert_eq!(began.elapsed(), Duration::ZERO);
    probe.will(reading, net, &[Does::Hang]);
    probe.change(&teller, net);
    assert!(!teller.settled(&probe, net).await);
    assert_eq!(began.elapsed(), Duration::from_secs(5));
    sleep(Duration::from_secs(10)).await;
    assert_eq!(probe.numbers(net), [1], "it is told all the same");
}

/// A caller that comes while a pass runs waits for what it handed in, which is
/// the next one's.
#[tokio::test(start_paused = true)]
async fn a_caller_waits_for_its_own_change() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(20 * MS);
    probe.change(&teller, net);
    sleep(10 * MS).await;
    let its_own = probe.change(&teller, net);
    assert!(teller.settled(&probe, net).await);
    assert_eq!(probe.numbers(net).pop(), Some(its_own));
}

/// A device whose queue is full is told again by itself, after 1 and 2 seconds
/// here, and at the next change if one comes first.
#[tokio::test(start_paused = true)]
async fn who_is_behind_is_told_again() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    held(&probe.shared.full).insert(node(7), 2);
    let began = Instant::now();
    probe.change(&teller, net);
    sleep(Duration::from_secs(20)).await;
    let told = |from: Instant| -> Vec<Duration> {
        let told = probe.told(net).into_iter();
        told.filter(|(at, ..)| *at >= from)
            .map(|(at, ..)| at - from)
            .collect()
    };
    let secs = Duration::from_secs;
    assert_eq!(told(began), [MS, secs(1) + 2 * MS, secs(3) + 3 * MS]);

    held(&probe.shared.full).insert(node(7), 1);
    let began = Instant::now();
    probe.change(&teller, net);
    sleep(500 * MS).await;
    probe.change(&teller, net);
    sleep(Duration::from_secs(20)).await;
    assert_eq!(
        told(began),
        [MS, 501 * MS],
        "with the change, and no third time"
    );
}

/// A device that got its full list in a pass that was not finished does not get
/// it again; everybody hears again what changed.
#[tokio::test(start_paused = true)]
async fn a_list_that_went_out_is_not_sent_again() {
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    teller.desks().entry(net).or_default().busy = true;
    teller.hand_in(&probe, net, |news| {
        news.joined.extend([node(1), node(2)]);
        news.changed.extend([node(1), node(2)]);
    });
    let taken = teller.take(net);
    taken.job.turn.note_listed(node(1));
    teller.put_back(net, taken);
    let again = teller.take(net);
    let News {
        joined, changed, ..
    } = &again.job.news;
    assert_eq!(joined.iter().collect::<Vec<_>>(), [&node(2)]);
    assert_eq!(changed.len(), 2);
}

/// A network with nobody here is forgotten, and one with devices here is read
/// again when events may have been missed.
#[tokio::test(start_paused = true)]
async fn after_missed_events_each_network_with_devices_here_is_told() {
    let teller = teller();
    let probe = Probe::new(MS);
    let nobody = Probe {
        here: 0,
        ..probe.clone()
    };
    let (here, not_here) = (net(), net());
    probe.change(&teller, here);
    nobody.change(&teller, not_here);
    sleep(Duration::from_secs(1)).await;
    assert_eq!(teller.desks().keys().collect::<Vec<_>>(), [&here]);
    teller.tell_all(&probe);
    sleep(Duration::from_secs(1)).await;
    let told = probe.told(here);
    assert_eq!(told.len(), 2);
    assert!(told[1].2.everything && told[1].2.rules);
    assert_eq!(probe.told(not_here).len(), 1);
}

/// Who misses events again and again, ten times a second here, has every network
/// told everything once in ten seconds, and once more behind the last.
#[tokio::test(start_paused = true)]
async fn events_missed_again_and_again_are_read_every_ten_seconds() {
    let teller = teller();
    let probe = Probe::new(MS);
    let nets = [net(), net()];
    for net in nets {
        probe.change(&teller, net);
    }
    let secs = Duration::from_secs;
    sleep(secs(1)).await;
    let began = Instant::now();
    for _ in 0..250 {
        teller.tell_all(&probe);
        sleep(100 * MS).await;
    }
    sleep(secs(60)).await;
    for net in nets {
        let told = probe.told(net).into_iter();
        let everything = told.filter(|(_, _, news)| news.everything);
        let at: Vec<Duration> = everything.map(|(at, ..)| at - began).collect();
        assert_eq!(at, [0, 10, 20, 30].map(|s| secs(s) + MS));
    }
}

/// What is missed in the ten seconds is read as they end, also in a network that
/// has come meanwhile. After a quiet time a miss is read at once.
#[tokio::test(start_paused = true)]
async fn an_event_missed_in_the_pause_is_read_at_its_end() {
    let teller = teller();
    let probe = Probe::new(MS);
    let (one, later) = (net(), net());
    let secs = Duration::from_secs;
    let told_everything = |net: Net| -> Vec<(Instant, u64)> {
        let told = probe.told(net).into_iter();
        told.filter(|(_, _, news)| news.everything)
            .map(|(at, is, _)| (at, is))
            .collect()
    };
    // Another server's change, whose event does not come.
    let changes_elsewhere = |net: Net| held(&probe.shared.nets).get_mut(&net).unwrap().is += 1;
    probe.change(&teller, one);
    sleep(secs(1)).await;
    let began = Instant::now();
    teller.tell_all(&probe);
    sleep(secs(3)).await;
    probe.change(&teller, later);
    sleep(secs(1)).await;
    changes_elsewhere(one);
    changes_elsewhere(later);
    teller.tell_all(&probe);
    sleep(secs(5)).await;
    assert_eq!(told_everything(one), [(began + MS, 1)], "not yet");
    assert!(told_everything(later).is_empty());
    sleep(secs(2)).await;
    let end = began + secs(10) + MS;
    assert_eq!(told_everything(one), [(began + MS, 1), (end, 2)]);
    assert_eq!(told_everything(later), [(end, 2)]);

    sleep(secs(20)).await;
    let began = Instant::now();
    teller.tell_all(&probe);
    sleep(secs(1)).await;
    assert_eq!(told_everything(one).last(), Some(&(began + MS, 2)));
    assert_eq!(told_everything(one).len(), 3);
}

/// The lines with an alert that `captured` has, by the alert's name.
fn alerts(captured: &roomler_log_capture::Captured) -> Vec<(String, String)> {
    let text = captured.text();
    let named = |line: &str| {
        let name = line.split_once("alert=")?.1;
        let name = name.trim_start_matches('"');
        let name = name.split(['"', ' ']).next()?;
        Some((name.to_string(), line.to_string()))
    };
    text.lines().filter_map(named).collect()
}

fn capture() -> (roomler_log_capture::Captured, roomler_log_capture::Scope) {
    let captured = roomler_log_capture::Captured::default();
    let to = roomler_log_capture::fmt(captured.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG);
    (captured, roomler_log_capture::set_default(to.finish()))
}

/// A row that this server does not know keeps its network waiting for as long
/// as it is there. That is an alert as it begins, one every ten minutes, and one
/// as it is over, and the ones between them name the row.
#[tokio::test(start_paused = true)]
async fn a_network_that_waits_long_is_an_alert_every_ten_minutes() {
    let (captured, _scope) = capture();
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    // 1, 2, 4, 8, 16 and then every 30 seconds: 25 minutes and a little.
    probe.will(reading, net, &[Does::OddRow; 54]);
    probe.change(&teller, net);
    sleep(Duration::from_secs(1_560)).await;
    assert_eq!(probe.numbers(net), [1]);
    let alerts = alerts(&captured);
    let names: Vec<&str> = alerts.iter().map(|(name, _)| name.as_str()).collect();
    let (not, again) = ("overlay_not_told", "overlay_told_again");
    assert_eq!(names, [not, not, not, again], "{alerts:?}");
    let row = node(5).to_hex();
    for (_, line) in &alerts[..3] {
        assert!(line.contains(&format!("row={row}")), "{line}");
        assert!(line.contains("a row of overlay_policies"), "{line}");
    }
    let each = captured.text().matches("are still not told").count();
    assert_eq!(each, 51, "every other try is a line without an alert");
}

const SKIPPED: &str = "overlay_rule_skipped";
const SKIP_ENDED: &str = "overlay_rule_skip_ended";

fn odd_rule(n: u64) -> OddRow {
    OddRow {
        row: Some(node(n)),
        why: format!("as the test has {n}"),
    }
}

/// The alerts about access rules, each with the number of its row.
fn rule_alerts(captured: &roomler_log_capture::Captured) -> Vec<(String, u64)> {
    let of = |line: &str| (1..10).find(|n| line.contains(&format!("row={}", node(*n).to_hex())));
    let about_rules = alerts(captured).into_iter();
    about_rules
        .filter(|(name, _)| name.starts_with("overlay_rule"))
        .map(|(name, line)| (name, of(&line).expect("the alert names its row")))
        .collect()
}

/// An access rule that cannot be read is an alert as that begins, one every ten
/// minutes however often its network is told, and one as it is over. Each rule
/// has its own, and everything that changes is told meanwhile.
#[tokio::test(start_paused = true)]
async fn a_skipped_rule_is_an_alert_every_ten_minutes_in_a_busy_network() {
    let (captured, _scope) = capture();
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    let set = |rules: &[u64]| {
        *held(&probe.shared.odd_rules) = rules.iter().map(|n| odd_rule(*n)).collect();
    };
    let busy = async |seconds: u64| {
        let mut is = 0;
        for _ in 0..seconds {
            is = probe.change(&teller, net);
            sleep(Duration::from_secs(1)).await;
        }
        assert_eq!(probe.numbers(net).last(), Some(&is), "all of it is told");
    };
    busy(3).await;
    assert!(alerts(&captured).is_empty());
    set(&[5]);
    busy(1_500).await;
    let five = (SKIPPED.to_string(), 5);
    assert_eq!(rule_alerts(&captured), vec![five.clone(); 3]);
    assert!(alerts(&captured)[0].1.contains("as the test has 5"));
    // Another one beside it, with a time of its own.
    set(&[5, 6]);
    busy(1).await;
    assert_eq!(rule_alerts(&captured)[3..], [(SKIPPED.to_string(), 6)]);
    set(&[6]);
    busy(2).await;
    assert_eq!(rule_alerts(&captured)[4..], [(SKIP_ENDED.to_string(), 5)]);
    set(&[]);
    busy(1_500).await;
    assert_eq!(rule_alerts(&captured)[5..], [(SKIP_ENDED.to_string(), 6)]);
    assert_eq!(alerts(&captured).len(), 6, "and no other alert");
}

/// Nobody hands in that such a rule was repaired. So a quiet network is read
/// again every ten minutes while it is there, which is when its alert comes
/// again and its end is seen, and not once more after that. A caller does not
/// wait for the next look.
#[tokio::test(start_paused = true)]
async fn a_quiet_network_is_read_again_for_a_skipped_rule() {
    let (captured, _scope) = capture();
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    let minutes = |n: u64| Duration::from_secs(60 * n);
    *held(&probe.shared.odd_rules) = vec![odd_rule(5)];
    let began = Instant::now();
    probe.change(&teller, net);
    sleep(minutes(5)).await;
    let asked = Instant::now();
    assert!(teller.settled(&probe, net).await);
    assert_eq!(asked.elapsed(), Duration::ZERO);
    sleep(minutes(20)).await;
    let told = probe.told(net);
    let at: Vec<u64> = told.iter().map(|t| (t.0 - began).as_secs() / 60).collect();
    assert_eq!(at, [0, 10, 20]);
    assert!(told[1].2.is_empty() && told[2].2.is_empty(), "{told:?}");
    let five = (SKIPPED.to_string(), 5);
    assert_eq!(rule_alerts(&captured), vec![five; 3]);

    held(&probe.shared.odd_rules).clear();
    sleep(minutes(6)).await;
    assert_eq!(rule_alerts(&captured)[3..], [(SKIP_ENDED.to_string(), 5)]);
    sleep(minutes(60)).await;
    assert_eq!(probe.told(net).len(), 4);
    assert!(!teller.desks()[&net].busy);
}

/// A look that fails is made again like every other reading, a second later and
/// then up to half a minute apart, and not at once.
#[tokio::test(start_paused = true)]
async fn a_look_at_a_skipped_rule_that_fails_is_made_again() {
    let (captured, _scope) = capture();
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    *held(&probe.shared.odd_rules) = vec![odd_rule(5)];
    let began = Instant::now();
    probe.change(&teller, net);
    sleep(Duration::from_secs(1)).await;
    probe.will(reading, net, &[Does::Fail; 3]);
    sleep(Duration::from_secs(620)).await;
    let told = probe.told(net);
    assert_eq!(told.len(), 2, "{told:?}");
    assert_eq!(told[1].0 - began, Duration::from_secs(607) + 5 * MS);
    let names: Vec<String> = alerts(&captured)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let (not, again) = ("overlay_not_told", "overlay_told_again");
    assert_eq!(names, [SKIPPED, not, SKIPPED, again]);
}

/// A pod with no device of the network neither says it nor looks again. A
/// device that comes and goes does not repeat the alert, and the pod still
/// knows when it is over.
#[tokio::test(start_paused = true)]
async fn a_skipped_rule_is_said_where_a_device_is() {
    let (captured, _scope) = capture();
    let (teller, net) = (teller(), net());
    let probe = Probe::new(MS);
    let away = |away: bool| probe.shared.away.store(away, Ordering::SeqCst);
    let minutes = |n: u64| sleep(Duration::from_secs(60 * n));
    *held(&probe.shared.odd_rules) = vec![odd_rule(5)];
    away(true);
    probe.change(&teller, net);
    minutes(30).await;
    assert_eq!(probe.told(net).len(), 1);
    assert!(alerts(&captured).is_empty());
    for _ in 0..3 {
        away(false);
        probe.change(&teller, net);
        minutes(1).await;
        away(true);
        probe.change(&teller, net);
        minutes(1).await;
    }
    assert_eq!(rule_alerts(&captured), [(SKIPPED.to_string(), 5)]);
    assert_eq!(probe.told(net).len(), 7);
    held(&probe.shared.odd_rules).clear();
    probe.change(&teller, net);
    minutes(1).await;
    assert_eq!(rule_alerts(&captured)[1..], [(SKIP_ENDED.to_string(), 5)]);
    assert!(teller.desks().is_empty(), "nobody here and nothing to note");
}
