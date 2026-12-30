// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5363 — what is written on our link, and when, with a systemd-resolved, a clock and
//! interfaces of the test's own. Against the real ones: `super::resolved_tests`.

use super::*;
use crate::start::{STAND_IN, StandIn};

static GATE: PurgeGate = PurgeGate::new();

tokio::task_local! {
    /// The links of the test that runs, in place of this process's.
    pub(super) static THEIRS: &'static Links;
}

/// A test's own links. One that stands in for the system's programs has links of its
/// own as well, with no thread: tests run side by side, and each has a `roomler0`.
pub(super) fn theirs() -> Option<&'static Links> {
    static OF_STAND_INS: Mutex<BTreeMap<usize, &'static Links>> = Mutex::new(BTreeMap::new());
    if let Ok(theirs) = THEIRS.try_with(|links| *links) {
        return Some(theirs);
    }
    let stand_in = STAND_IN.try_with(StandIn::clone).ok()?;
    let its = Arc::as_ptr(&stand_in).cast::<()>().addr();
    // Kept, so no later stand-in gets the same address.
    std::mem::forget(stand_in);
    let new = || &*Box::leak(Box::new(Links::new(&NoInterface, TIMES, false)));
    Some(*lock(&OF_STAND_INS).entry(its).or_insert_with(new))
}

/// The programs are stood in for, and there is no interface.
struct NoInterface;

impl Host for NoInterface {
    fn now(&self) -> Instant {
        Os.now()
    }
    fn index(&self, _link: &str) -> Option<u32> {
        None
    }
    fn settings(&self, _index: u32) -> Option<Vec<u8>> {
        None
    }
    fn resolved(&self, _known: Option<Process>) -> Resolved {
        Resolved::NotSeen
    }
    fn listed(&self, _verb: &str, _index: u32) -> Option<Vec<String>> {
        None
    }
    fn change(&self, args: Vec<String>, gate: &'static PurgeGate) -> Step {
        Os.change(args, gate)
    }
    fn revert(&self, link: &str) {
        Os.revert(link);
    }
    fn again(&self, _args: &[String], _gives_way: &dyn Fn() -> bool) -> Option<bool> {
        None
    }
    fn answers(&self, _want: &Want) -> bool {
        false
    }
    fn keeps(&self) -> bool {
        false
    }
}

/// A host with one link, whose clock moves when the test says so.
struct Fake {
    began: Instant,
    has: Mutex<World>,
}

struct World {
    after: Duration,
    /// The interface that has our name now.
    index: Option<u32>,
    resolved: Resolved,
    /// What systemd-resolved holds for the link: servers and domains.
    link: [Vec<String>; 2],
    /// Our resolver answers.
    answers: bool,
    keeps: bool,
    /// Every write, with the second it came in.
    writes: Vec<(u64, String)>,
    /// How often `resolvectl` was asked what stands.
    asked: usize,
    /// Runs as the first program of a write behind a loss begins.
    amid: Option<Box<dyn FnOnce() + Send>>,
}

const FIRST: Resolved = Resolved::Runs(Process { pid: 7, began: 1 });
const SECOND: Resolved = Resolved::Runs(Process { pid: 8, began: 2 });
const OWN: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 9);
const PUBLIC: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 53);

impl Host for Fake {
    fn now(&self) -> Instant {
        self.began + self.has().after
    }
    fn index(&self, _link: &str) -> Option<u32> {
        self.has().index
    }
    fn settings(&self, _index: u32) -> Option<Vec<u8>> {
        let has = self.has();
        let file = format!("{:?}", has.link).into_bytes();
        has.link.iter().any(|l| !l.is_empty()).then_some(file)
    }
    fn resolved(&self, _known: Option<Process>) -> Resolved {
        self.has().resolved
    }
    fn listed(&self, verb: &str, index: u32) -> Option<Vec<String>> {
        let mut has = self.has();
        assert_eq!(Some(index), has.index, "another link is never asked about");
        assert!(matches!(has.resolved, Resolved::Runs(_)), "it would start");
        has.asked += 1;
        Some(has.link[usize::from(verb == "domain")].clone())
    }
    fn change(&self, args: Vec<String>, _gate: &'static PurgeGate) -> Step {
        self.takes(&args);
        Step::Done
    }
    fn revert(&self, link: &str) {
        self.takes(&resolvectl("revert", link));
    }
    fn again(&self, args: &[String], gives_way: &dyn Fn() -> bool) -> Option<bool> {
        let amid = self.has().amid.take();
        if let Some(amid) = amid {
            amid();
        }
        if gives_way() {
            return None;
        }
        self.takes(args);
        Some(true)
    }
    fn answers(&self, _want: &Want) -> bool {
        self.has().answers
    }
    fn keeps(&self) -> bool {
        self.has().keeps
    }
}

impl Fake {
    fn new() -> &'static Self {
        Box::leak(Box::new(Self {
            began: Instant::now(),
            has: Mutex::new(World {
                after: Duration::ZERO,
                index: Some(5),
                resolved: FIRST,
                link: Default::default(),
                answers: true,
                keeps: true,
                writes: Vec::new(),
                asked: 0,
                amid: None,
            }),
        }))
    }

    fn has(&self) -> MutexGuard<'_, World> {
        lock(&self.has)
    }

    fn takes(&self, args: &[String]) {
        let mut has = self.has();
        match args[1].as_str() {
            "dns" => has.link[0] = args[3..].to_vec(),
            "domain" => has.link[1] = args[3..].to_vec(),
            _ => has.link = Default::default(),
        }
        let at = has.after.as_secs();
        has.writes.push((at, args[1..].join(" ")));
    }

    /// `resolvectl revert`, by somebody else.
    fn taken_away(&self) {
        self.has().link = Default::default();
    }

    /// What was written since the last call.
    fn written(&self) -> Vec<String> {
        let writes = std::mem::take(&mut self.has().writes);
        writes.into_iter().map(|(_, what)| what).collect()
    }

    /// The seconds in which a whole write came, since the last call.
    fn written_at(&self) -> Vec<u64> {
        let writes = std::mem::take(&mut self.has().writes);
        let whole = writes.iter().filter(|(_, what)| what.starts_with("domain"));
        whole.map(|(at, _)| *at).collect()
    }
}

const NOTHING: [&str; 0] = [];
const ZONE: [&str; 2] = ["dns roomler0 100.64.0.9", "domain roomler0 ~one.example"];
/// The same, written again: by the number of the interface.
const ZONE_AGAIN: [&str; 2] = ["dns 5 100.64.0.9", "domain 5 ~one.example"];
const BOTH_AGAIN: [&str; 2] = ["dns 5 100.64.0.9", "domain 5 ~one.example ~."];

/// A daemon on such a host, with the zone steered. The test runs the thread's looks.
struct Rig {
    host: &'static Fake,
    links: &'static Links,
    zone: Option<Zone>,
    runtime: Arc<()>,
    eye: Eye,
    wait: Duration,
}

impl Rig {
    fn new() -> Self {
        Self::with(TIMES, false)
    }

    /// `looks`: with the thread itself.
    fn with(times: Times, looks: bool) -> Self {
        let host = Fake::new();
        let mut rig = Self {
            host,
            links: Box::leak(Box::new(Links::new(host, times, looks))),
            zone: None,
            runtime: Arc::default(),
            eye: Eye::default(),
            wait: Duration::ZERO,
        };
        rig.zone = Some(rig.steer());
        assert_eq!(host.written(), ZONE);
        rig
    }

    fn steer(&self) -> Zone {
        let want = Want::new(OWN, Some("one.example"), false);
        let (step, link, turn) = self.links.write(&GATE, "roomler0", Part::Zone(want));
        assert_eq!(step, Step::Done);
        Zone {
            link,
            turn,
            heard: AtomicU32::new(0),
        }
    }

    fn exit(&self, server: Ipv4Addr, zone: Option<&str>) -> Step {
        let part = Part::Exit(Arc::downgrade(&self.runtime), Want::new(server, zone, true));
        self.links.write(&GATE, "roomler0", part).0
    }

    fn link(&self) -> Arc<Link> {
        lock(&self.links.held)["roomler0"].clone()
    }

    fn standing(&self) -> Standing {
        self.link().standing()
    }

    /// What the status says.
    fn lost(&self) -> Option<&'static str> {
        self.links.lost("roomler0")
    }

    /// Runs the thread's looks for this long. `each` runs before each of them.
    fn run(&mut self, how_long: u64, mut each: impl FnMut(&Fake)) {
        let link = self.link();
        let until = self.host.has().after + Duration::from_secs(how_long);
        loop {
            let at = self.host.has().after + self.wait;
            self.host.has().after = at.min(until);
            if at > until {
                self.wait = at - until;
                return;
            }
            each(self.host);
            match link.step(&mut self.eye, Duration::ZERO) {
                Some(wait) => self.wait = wait,
                None => return,
            }
        }
    }

    fn secs(&mut self, secs: u64) {
        self.run(secs, |_| {});
    }

    /// Somebody takes it away, and the thread has seen that and not acted yet.
    fn loses_it(&mut self) {
        self.host.taken_away();
        for _ in 0..10 {
            self.secs(1);
            if self.standing() == Standing::TakenAway {
                return;
            }
        }
        panic!("not seen: {:?}", self.standing());
    }
}

const HOUR: u64 = 3600;

/// The zone alone, both parts, and an exit where MagicDNS is off: what stood stands
/// again within ten seconds, as one write, and nothing is written while it stands.
#[test]
fn what_was_taken_away_is_written_again_once() {
    let mut rig = Rig::new();
    rig.secs(HOUR);
    assert_eq!(rig.host.written(), NOTHING);
    let asked = rig.host.has().asked;
    assert_eq!(asked, 2, "one look with the program: nothing changed since");

    rig.host.taken_away();
    rig.secs(10);
    assert_eq!(rig.host.written(), ZONE_AGAIN);
    rig.secs(HOUR);
    assert_eq!(rig.host.written(), NOTHING);

    assert_eq!(rig.exit(OWN, Some("one.example")), Step::Done);
    rig.host.written();
    rig.host.taken_away();
    rig.secs(10);
    assert_eq!(rig.host.written(), BOTH_AGAIN);

    // One of the two programs' settings is enough: a domain, or the server alone.
    for half in 0..2 {
        rig.secs(HOUR);
        rig.host.has().link[1 - half].pop();
        rig.secs(10);
        assert_eq!(rig.host.written(), BOTH_AGAIN);
    }

    rig.zone = None;
    assert_eq!(rig.host.written(), ["revert roomler0"]);
    rig.eye = Eye::default();
    assert_eq!(rig.exit(PUBLIC, None), Step::Done);
    rig.host.written();
    rig.host.taken_away();
    rig.secs(10);
    assert_eq!(rig.host.written(), ["dns 5 192.0.2.53", "domain 5 ~."]);
}

/// The waits between writes that do not last, in seconds: doubled up to ten minutes.
const WAITS: [u64; 10] = [4, 8, 16, 32, 64, 128, 256, 512, 600, 600];

/// Somebody who takes it away each time, all day: the writes come ever more rarely, and
/// they do not end. The status says who it is and when the next one comes.
#[test]
fn against_one_that_takes_it_away_each_time_the_wait_grows_to_ten_minutes() {
    let mut rig = Rig::new();
    rig.secs(60);
    let from = rig.host.has().after.as_secs();
    rig.run(60, Fake::taken_away);
    assert_eq!(
        rig.standing(),
        Standing::TakenAway,
        "it may be a passing one"
    );
    rig.run(HOUR - 60, Fake::taken_away);
    let at = rig.host.written_at();
    assert!(at[0] - from <= 10, "{at:?}");
    let waits: Vec<u64> = at.windows(2).map(|two| two[1] - two[0]).collect();
    assert_eq!(waits[..WAITS.len()], WAITS, "{at:?}");
    assert_eq!(rig.standing(), Standing::EachTime);
    let words = rig.lost().unwrap();
    assert!(words.contains("another program"), "{words}");
    assert!(words.contains("within ten minutes"), "{words}");

    rig.run(24 * HOUR, Fake::taken_away);
    let at = rig.host.written_at();
    let waits: Vec<u64> = at.windows(2).map(|two| two[1] - two[0]).collect();
    assert!(waits.iter().all(|wait| *wait == 600), "{waits:?}");
    assert!((143..=145).contains(&at.len()), "{}", at.len());
}

/// It ends, after two minutes or after two days: ours stands ten minutes later at the
/// latest. Losses that come hours after it are written again within seconds, the first
/// and the second.
#[test]
fn once_the_other_one_has_ended_a_loss_is_a_first_one_again() {
    for fight in [120, 9 * HOUR + 900, 48 * HOUR + 2100] {
        let mut rig = Rig::new();
        rig.run(fight, Fake::taken_away);
        rig.host.taken_away();
        rig.secs(610);
        assert_eq!(rig.standing(), Standing::Ours, "after {fight} s");
        rig.secs(3 * HOUR);
        rig.host.written();
        for _ in 0..2 {
            rig.host.taken_away();
            rig.secs(12);
            assert_eq!(rig.host.written(), ZONE_AGAIN, "after {fight} s");
            assert_eq!(rig.standing(), Standing::Ours);
        }
    }
}

/// One that comes back every twelve minutes is no fight, however long it goes on: each
/// loss is over within ten seconds.
#[test]
fn a_loss_every_few_minutes_is_written_again_each_time() {
    let mut rig = Rig::new();
    for n in 0..200 {
        rig.secs(12 * 60 - 10);
        assert_eq!(rig.host.written(), NOTHING, "loss {n}");
        rig.host.taken_away();
        rig.secs(10);
        assert_eq!(rig.host.written(), ZONE_AGAIN, "loss {n}");
    }
    // The settings have stood for ten minutes just now and then, so nobody is accused.
    assert_eq!(rig.standing(), Standing::Ours);
    assert!(rig.eye.pace.tries <= 1);
}

/// Whatever takes it away, and whenever: what was written ten minutes ago or more is
/// written again within ten seconds, nothing waits for longer than that, and there are
/// never forty writes in an hour.
#[test]
fn neither_the_wait_nor_the_writes_are_without_a_bound() {
    for seed in 1..=60u64 {
        let mut rig = Rig::new();
        let mut dice = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut roll = move |sides: usize| {
            dice ^= dice << 13;
            dice ^= dice >> 7;
            dice ^= dice << 17;
            (dice % sides as u64) as usize
        };
        // It strikes at each look for a while, or once, and then it rests.
        let (mut strikes, mut until, mut next) = (Vec::new(), 0, 30);
        rig.run(8 * HOUR, |host| {
            let at = host.has().after.as_secs();
            if at >= until && at >= next {
                until = at + [0, 0, 20, 130, 260, 1100, 4000][roll(7)];
                next = until + [5, 40, 170, 590, 610, 900, 5000][roll(7)];
            } else if at >= until {
                return;
            }
            if host.has().link != <[Vec<String>; 2]>::default() {
                strikes.push(at);
                host.taken_away();
            }
        });
        let writes = rig.host.written_at();
        for strike in &strikes {
            let before = writes.iter().rev().find(|at| *at <= strike);
            let due = before.map_or(0, |at| at + 600).max(*strike) + 10;
            let again = writes.iter().find(|at| *at > strike);
            let ended = again.is_none() && due > 8 * HOUR;
            assert!(
                ended || again.is_some_and(|at| *at <= due),
                "seed {seed}: gone at {strike}, written {before:?}, then {again:?}"
            );
        }
        let most = writes.iter().map(|from| {
            let hour = writes
                .iter()
                .filter(|at| (*from..from + HOUR).contains(*at));
            hour.count()
        });
        let most = most.max().unwrap_or(0);
        assert!((1..40).contains(&most), "seed {seed}: {most} in an hour");
    }
}

/// systemd-resolved is stopped for ten hours: nothing asks it, nothing is written, and
/// no try is used up. Back with nothing kept it is told once, and that is no try.
#[test]
fn a_stop_of_systemd_resolved_is_no_loss() {
    let mut rig = Rig::new();
    rig.secs(60);
    let asked = rig.host.has().asked;
    rig.host.has().resolved = Resolved::NotSeen;
    rig.host.taken_away();
    rig.secs(10 * HOUR);
    assert_eq!(rig.host.written(), NOTHING);
    assert_eq!(rig.host.has().asked, asked, "asking would start it");
    let words = rig.lost();
    assert_eq!(words, Some("systemd-resolved does not answer"));

    rig.host.has().resolved = SECOND;
    rig.secs(60);
    assert_eq!(rig.host.written(), ZONE_AGAIN, "once");
    assert_eq!(rig.standing(), Standing::Ours);
    assert_eq!(rig.eye.pace.tries, 0);

    // A restart between two looks, with nothing kept.
    rig.host.has().resolved = FIRST;
    rig.host.taken_away();
    rig.secs(60);
    assert_eq!(rig.host.written(), ZONE_AGAIN, "once");
    assert_eq!(rig.eye.pace.tries, 0);
    // One that kept what it had is told nothing.
    rig.host.has().resolved = SECOND;
    rig.secs(60);
    assert_eq!(rig.host.written(), NOTHING);

    // A loss behind it has all five.
    rig.run(120, Fake::taken_away);
    assert_eq!(rig.host.written_at().len(), 5);
    // One that is back when those are used up is told once all the same.
    rig.host.has().resolved = FIRST;
    rig.secs(30);
    assert_eq!(rig.host.written(), ZONE_AGAIN);
}

/// What is let go between the loss and the write is not written: the exit's part, the
/// zone's, and the exit's with its runtime.
#[test]
fn what_is_written_again_is_what_is_wanted_then() {
    let mut rig = Rig::new();
    rig.exit(OWN, Some("one.example"));
    rig.secs(60);
    rig.host.written();
    rig.loses_it();
    assert_eq!(rig.links.unsteer(&GATE, "roomler0"), Step::Done);
    rig.secs(60);
    assert_eq!(
        rig.host.written(),
        ZONE,
        "the zone's part, and nothing behind it"
    );

    rig.loses_it();
    let link = rig.link();
    rig.zone = None;
    let next = link.step(&mut rig.eye, Duration::ZERO);
    assert_eq!(next, None, "the thread ends");
    assert_eq!(rig.host.written(), ["revert roomler0"]);
    assert!(lock(&rig.links.held).is_empty());

    // An exit with MagicDNS off, whose runtime ends without a word.
    rig.eye = Eye::default();
    rig.exit(PUBLIC, None);
    rig.secs(60);
    rig.host.written();
    rig.loses_it();
    rig.runtime = Arc::default();
    let link = rig.link();
    assert_eq!(link.step(&mut rig.eye, Duration::ZERO), None);
    assert_eq!(rig.host.written(), NOTHING);
    assert!(lock(&rig.links.held).is_empty());
}

/// The zone goes while its settings are being written again, by the thread itself:
/// that write gives way, and nothing comes behind the revert. A stop does the same.
#[test]
fn a_write_that_is_under_way_gives_way_to_a_revert() {
    let quick = Times {
        look: Duration::from_millis(5),
        settle: Duration::ZERO,
        ..TIMES
    };
    for stops in [false, true] {
        let mut rig = Rig::with(quick, true);
        rig.exit(OWN, Some("one.example"));
        rig.host.written();
        let (began, amid) = std::sync::mpsc::channel();
        let (link, links) = (rig.link(), rig.links);
        rig.host.has().amid = Some(Box::new(move || {
            began.send(()).unwrap();
            // Until the revert, or the stop, asks for its turn.
            let until = Instant::now() + Duration::from_secs(10);
            while link.waiting.load(Ordering::SeqCst) == 0 && !links.stopping() {
                assert!(Instant::now() < until, "nobody came");
                std::thread::yield_now();
            }
        }));
        rig.host.taken_away();
        amid.recv_timeout(Duration::from_secs(10)).unwrap();
        if stops {
            links.stop(Duration::from_secs(5));
            assert!(rig.link().asked.try_lock().is_ok(), "the write has ended");
        }
        rig.zone = None;
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(rig.host.written(), ["revert roomler0"], "{stops}");
        assert_eq!(rig.host.has().link, <[Vec<String>; 2]>::default());
    }
}

/// Our interface was made anew: what is written again follows it.
#[test]
fn a_new_index_of_ours_is_followed() {
    let mut rig = Rig::new();
    rig.secs(60);
    rig.host.has().index = Some(9);
    rig.host.taken_away();
    let new = rig.steer();
    drop(rig.zone.replace(new));
    assert_eq!(rig.host.written(), ZONE, "the old one takes nothing off");
    rig.host.taken_away();
    rig.secs(10);
    let again = rig.host.written();
    assert_eq!(again, ["dns 9 100.64.0.9", "domain 9 ~one.example"]);
}

/// An interface that took our name without us is somebody else's: it is not asked
/// about, not written to, and nothing is taken off it.
#[test]
fn a_link_that_took_our_name_is_left_alone() {
    let mut rig = Rig::new();
    rig.exit(OWN, Some("one.example"));
    rig.secs(60);
    rig.host.written();
    let asked = rig.host.has().asked;
    for index in [None, Some(6)] {
        rig.host.has().index = index;
        rig.host.taken_away();
        rig.secs(2 * HOUR);
        assert_eq!(rig.standing(), Standing::NoLink);
    }
    assert_eq!(rig.links.unsteer(&GATE, "roomler0"), Step::Done);
    rig.zone = None;
    assert_eq!(rig.host.written(), NOTHING);
    assert_eq!(rig.host.has().asked, asked);
}

/// Once a stop has begun nothing is written, by the thread or by the runtime. What
/// takes the settings off still runs.
#[test]
fn nothing_is_written_once_a_stop_has_begun() {
    let mut rig = Rig::new();
    rig.secs(60);
    rig.loses_it();
    rig.links.stop(Duration::ZERO);
    let link = rig.link();
    assert_eq!(link.step(&mut rig.eye, Duration::ZERO), None);
    assert_eq!(rig.exit(OWN, Some("one.example")), Step::Refused);
    assert_eq!(rig.host.written(), NOTHING);
    rig.zone = None;
    assert_eq!(rig.host.written(), ["revert roomler0"]);
}

/// `ROOMLERD_DNS_LINK_KEEP=0`: nothing is written again, and the status says so.
#[test]
fn the_switch_leaves_a_loss_as_it_is() {
    let mut rig = Rig::new();
    rig.host.has().keeps = false;
    rig.host.taken_away();
    rig.secs(2 * HOUR);
    assert_eq!(rig.host.written(), NOTHING);
    let words = rig.lost().unwrap();
    assert!(words.contains("ROOMLERD_DNS_LINK_KEEP=0"), "{words}");
}

/// The OS is not pointed at a resolver of ours that does not answer, and it is once it
/// does. No try is used up on the way.
#[test]
fn a_resolver_that_does_not_answer_is_not_written() {
    let mut rig = Rig::new();
    rig.host.has().answers = false;
    rig.host.taken_away();
    rig.secs(HOUR);
    assert_eq!(rig.host.written(), NOTHING);
    rig.host.has().answers = true;
    rig.secs(10);
    assert_eq!(rig.host.written(), ZONE_AGAIN);
}

/// What somebody added to ours is left there.
#[test]
fn what_somebody_added_is_left_alone() {
    let mut rig = Rig::new();
    rig.host.has().link[0].push("192.0.2.8".into());
    rig.host.has().link[1].push("~more.example".into());
    rig.secs(HOUR);
    assert_eq!(rig.host.written(), NOTHING);
    assert_eq!(rig.standing(), Standing::Ours);
}

/// The holder hears of each turn once, and has no reason to give while ours stands.
#[test]
fn a_loss_and_its_end_are_heard_once_each() {
    let mut rig = Rig::new();
    rig.secs(60);
    let zone = rig.zone.take().unwrap();
    let _ = zone.moved();
    assert_eq!(rig.lost(), None);
    rig.loses_it();
    assert!(
        rig.lost()
            .is_some_and(|why| why.contains("took the DNS settings off"))
    );
    assert!(zone.moved() && !zone.moved());
    rig.secs(10);
    assert_eq!(rig.lost(), None);
    assert!(zone.moved() && !zone.moved());
}

/// The status does not say that ours stands in the seconds before the next look, and it
/// asks no program for that. What the daemon wrote itself is no change.
#[test]
fn the_status_does_not_wait_for_the_next_look() {
    let changes: [fn(&Fake); 4] = [
        Fake::taken_away,
        |host| host.has().link[0].push("192.0.2.8".into()),
        |host| host.has().resolved = SECOND,
        |host| host.has().index = Some(6),
    ];
    for (n, change) in changes.into_iter().enumerate() {
        let mut rig = Rig::new();
        assert_eq!(rig.lost(), None, "{n}: written, and not looked at yet");
        rig.secs(60);
        assert_eq!(rig.lost(), None, "{n}");
        let asked = rig.host.has().asked;
        change(rig.host);
        assert_eq!(rig.standing(), Standing::Ours, "{n}: not looked at yet");
        let words = rig.lost().unwrap_or_default();
        assert!(words.contains("a moment ago"), "{n}: {words}");
        assert_eq!(rig.host.has().asked, asked, "{n}");
        if n < 3 {
            rig.secs(20);
            assert_eq!(rig.lost(), None, "{n}: ours stands");
        }
    }
    let mut rig = Rig::new();
    rig.secs(60);
    rig.exit(OWN, Some("one.example"));
    assert_eq!(rig.lost(), None);
}

#[test]
fn every_standing_is_read_back_as_it_was_set() {
    use Standing::*;
    let all = [Ours, TakenAway, EachTime, LeftAway, NobodyThere, NoLink];
    for one in all {
        assert_eq!(Standing::of(one as u8), one);
        assert_eq!(one.words().is_none(), one == Ours);
    }
}

#[test]
fn what_resolvectl_lists_is_read_over_more_lines() {
    let words = |said| words_after(said).unwrap();
    assert_eq!(words("Link 5 (roomler0): 100.64.0.9\n"), ["100.64.0.9"]);
    let two = "Link 5 (roomler0): ~one.example\n                   ~.\n";
    assert_eq!(words(two), ["~one.example", "~."]);
    assert!(words("Link 5 (roomler0):\n").is_empty());
    assert_eq!(words_after("Failed to resolve interface\n"), None);
}

/// Another beginning under the same number is another process.
#[test]
fn a_process_is_known_by_its_number_and_its_beginning() {
    let me = Process::of(std::process::id() as i32).expect("this process");
    assert_eq!(Process::of(me.pid), Some(me));
    assert!(me.began > 0);
    assert_eq!(Process::of(-1), None);
}
