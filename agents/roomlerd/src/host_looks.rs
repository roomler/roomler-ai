// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — what the hello asks the operating system, on threads of its own.
//!
//! Two calls that take milliseconds on an idle computer ask a Windows service
//! first: the display list (`CreateDXGIFactory1`) and the interface list
//! (`GetAdaptersAddresses`). On a computer whose processors belonged to other
//! work, that service got no turn, and each call held a runtime thread, and the
//! hello with it, for up to 73 s.
//!
//! So each look runs on a thread of its own, and a hello takes what is there
//! after [`HELLO_WAITS`]: this look's answer, or the last one, or none. The
//! overlay's look at the LAN addresses (`overlay::LAN`) is one too, and
//! nothing waits for that one.
//!
//! - ⚠️ A thread, not `spawn_blocking`: a runtime's shutdown waits for those,
//!   and a look can hang for good.
//! - At most one thread for each look, whatever it does: a reconnect finds a
//!   hung one running and starts no second.
//! - No answer is said as none. The displays become the stub every hello has
//!   without a list, and the routes stay out of the hello, never as an empty or
//!   a shorter list (`ClientMsg::AgentHello::advertised_routes`).

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use roomler_ai_remote_control::models::DisplayInfo;
use tokio::sync::Notify;
use tracing::warn;

use crate::config::AgentConfig;

/// How long a hello waits for its looks, both together. The looks of every
/// computer that has a processor to spare answer within it, and a hello without
/// them costs little: the next one carries them.
const HELLO_WAITS: Duration = Duration::from_secs(2);

/// A look, or a step on the way to the hello, that took longer than this is a
/// line in the log.
const SLOW: Duration = Duration::from_secs(1);

/// A look that no connect waits for is a line in the log once it is out this
/// long: a hung one never ends, and [`SLOW`]'s line comes at the end.
#[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
const OUT_LONG: Duration = Duration::from_secs(10);

/// The two looks a hello needs: the attached displays, and the local subnets
/// it suggests as routes.
pub struct HostLooks {
    displays: Look<Vec<DisplayInfo>>,
    subnets: Look<Vec<String>>,
}

/// This computer's.
pub static HERE: HostLooks = HostLooks::new(
    || Some(crate::displays::enumerate()),
    crate::subnet_detect::detect_local_subnets,
);

impl HostLooks {
    /// `None` from either is a look that failed.
    pub const fn new(
        displays: fn() -> Option<Vec<DisplayInfo>>,
        subnets: fn() -> Option<Vec<String>>,
    ) -> Self {
        Self {
            displays: Look::new("the displays", displays),
            subnets: Look::new("the local subnets", subnets),
        }
    }

    /// Looks ahead of the first hello, which on a busy computer comes long
    /// after the loop's start: it may find these answers where its own looks
    /// are late.
    pub(crate) fn begin(&'static self, cfg: &AgentConfig) {
        self.displays.begin();
        if cfg.advertise_local_subnets {
            self.subnets.begin();
        }
    }

    /// What the hello of `cfg` says of this computer: its displays, and the
    /// routes it offers. `None` for the routes while the subnets are not known.
    pub(crate) async fn for_hello(
        &'static self,
        cfg: &AgentConfig,
    ) -> (Vec<DisplayInfo>, Option<Vec<String>>) {
        let subnets = async {
            if cfg.advertise_local_subnets {
                self.subnets.answer().await
            } else {
                Some(Vec::new())
            }
        };
        let (displays, subnets) = tokio::join!(self.displays.answer(), subnets);
        (
            displays.unwrap_or_else(|| vec![crate::displays::stub_primary()]),
            subnets
                .map(|local| crate::subnet_detect::advertised_routes(&cfg.advertise_routes, local)),
        )
    }
}

/// One question to the operating system.
pub(crate) struct Look<T: 'static> {
    what: &'static str,
    ask: fn() -> Option<T>,
    state: Mutex<State<T>>,
    /// Rung as a look ends.
    ended: Notify,
}

struct State<T> {
    running: bool,
    /// How many looks have ended.
    ended: u64,
    /// The last answer there was: a failed look keeps it.
    last: Option<T>,
    /// The look that ended last had an answer.
    answered: bool,
    /// The running look was said to be late.
    said_late: bool,
}

impl<T: Clone + Send + 'static> Look<T> {
    pub(crate) const fn new(what: &'static str, ask: fn() -> Option<T>) -> Self {
        Self {
            what,
            ask,
            state: Mutex::new(State {
                running: false,
                ended: 0,
                last: None,
                answered: false,
                said_late: false,
            }),
            ended: Notify::const_new(),
        }
    }

    /// Never held across a look.
    fn state(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts a look unless one runs. Returns how many had ended by then.
    fn begin(&'static self) -> u64 {
        let mut state = self.state();
        if !state.running {
            let thread = std::thread::Builder::new().name("host-look".into());
            match thread.spawn(|| self.run()) {
                Ok(_) => (state.running, state.said_late) = (true, false),
                Err(e) => warn!(look = self.what, %e, "no thread to look at this computer"),
            }
        }
        state.ended
    }

    /// [`Self::begin`] for an answer that is read from now on: a look that runs
    /// already may have read before what the caller asks about, so it does not
    /// count.
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    pub(crate) fn begin_anew(&'static self) -> u64 {
        let ran = u64::from(self.state().running);
        self.begin() + ran
    }

    fn run(&self) {
        let began = Instant::now();
        let answer = std::panic::catch_unwind(self.ask).ok().flatten();
        let took = began.elapsed();
        if took > SLOW {
            warn!(
                look = self.what,
                took_ms = took.as_millis() as u64,
                answered = answer.is_some(),
                "a look at this computer took over 1 s (#3471)"
            );
        }
        let mut state = self.state();
        state.running = false;
        state.ended += 1;
        state.answered = answer.is_some();
        if answer.is_some() {
            state.last = answer;
        }
        drop(state);
        self.ended.notify_waiters();
    }

    /// The answer once more looks have ended than `before`, what [`Self::begin`]
    /// or [`Self::begin_anew`] returned: however long that takes. `None` where
    /// the look failed: an older answer says nothing about now.
    async fn after(&'static self, before: u64) -> Option<T> {
        loop {
            // Made before the read: a look that ends in between rings it.
            let ended = self.ended.notified();
            {
                let state = self.state();
                if state.ended > before {
                    return state.last.clone().filter(|_| state.answered);
                }
            }
            // The look that did not count is over: the one that does.
            self.begin();
            ended.await;
        }
    }

    /// [`Self::after`] for a task that no connect waits for. A look that hangs
    /// is one line in the log, however many connects find it.
    #[cfg(any(feature = "overlay-l3", feature = "overlay-netstack"))]
    pub(crate) async fn after_or_say(&'static self, before: u64) -> Option<T> {
        let mut answer = std::pin::pin!(self.after(before));
        if let Ok(answer) = tokio::time::timeout(OUT_LONG, &mut answer).await {
            return answer;
        }
        if !std::mem::replace(&mut self.state().said_late, true) {
            warn!(
                look = self.what,
                waited_ms = OUT_LONG.as_millis() as u64,
                "a look at this computer has not answered; nothing waits for it, and what it \
                 would show is not seen until it does (#3471)"
            );
        }
        answer.await
    }

    /// The answer of a look that ends from now on, or after [`HELLO_WAITS`] the
    /// last one there was.
    async fn answer(&'static self) -> Option<T> {
        let asked = Instant::now();
        let ends = self.after(self.begin());
        let in_time = tokio::time::timeout(HELLO_WAITS, ends).await.is_ok();
        let (last, say) = {
            let mut state = self.state();
            // Once for a look, so a hung one is not a line at every reconnect.
            let say = !in_time && !std::mem::replace(&mut state.said_late, true);
            (state.last.clone(), say)
        };
        if say {
            warn!(
                look = self.what,
                waited_ms = asked.elapsed().as_millis() as u64,
                last_answer = last.is_some(),
                "a look at this computer has not answered; the hello goes out with the last \
                 answer, or with none (#3471)"
            );
        }
        last
    }
}

/// The step in which a hello waits for its looks. They have lines of their own,
/// one for a look, so [`Way`] has none for it.
pub(crate) const LOOKS: &str = "setup.looks";

/// The step from the connect's start to the upgraded socket.
pub(crate) const DIAL: &str = "dial";

/// #3471 — one connection's way to its hello, step by step. A step that took
/// over a second is a line with its name. One that never ends is named by the
/// watchdog, because each step after the first is the stage of the loop's pump.
pub(crate) struct Way {
    pump: &'static str,
    step: &'static str,
    began: Instant,
}

impl Way {
    pub(crate) fn begin(pump: &'static str, step: &'static str) -> Self {
        Self {
            pump,
            step,
            began: Instant::now(),
        }
    }

    /// The step before has ended, and `step` begins.
    pub(crate) fn next(&mut self, step: &'static str) {
        let took = self.began.elapsed();
        let bound = match self.step {
            LOOKS => Duration::MAX,
            // Behind a proxy that inspects TLS a slow dial is the normal case.
            DIAL => Duration::from_secs(10),
            _ => SLOW,
        };
        if took > bound {
            warn!(
                step = self.step,
                took_ms = took.as_millis() as u64,
                "a step on the way to the hello took over 1 s (#3471)"
            );
        }
        crate::watchdog::stage(self.pump, step);
        (self.step, self.began) = (step, Instant::now());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::session_setup_cells::{Conn, Device};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

    /// The hello is out by then: the looks' 2 s, and room for a busy runner.
    const HELLO_BY: Duration = Duration::from_millis(4_500);
    /// A timer beside the hello is never later than this.
    const LATE_BY: Duration = Duration::from_millis(1_500);
    /// The line of a hello that goes out without a look.
    const LATE: &str = "a look at this computer has not answered";
    /// Longer than anything a cell waits for.
    const NEVER: Duration = Duration::from_secs(30);

    fn display(index: u8) -> DisplayInfo {
        DisplayInfo {
            index,
            name: format!("display-{index}"),
            width_px: 2560,
            height_px: 1440,
            scale: 1.0,
            primary: index == 0,
        }
    }

    /// The device's hello on `conn`.
    pub(crate) async fn hello_on(conn: &mut Conn) -> serde_json::Value {
        let line = conn
            .says(&["rc:agent.hello"], Duration::from_secs(20))
            .await
            .expect("the device says hello");
        serde_json::from_str(&line).unwrap()
    }

    /// How late a 20 ms timer woke at worst, on the runtime the loop runs on.
    /// The fixture's runtime has one thread, so a call that holds it holds the
    /// timer too.
    pub(crate) struct TimerBeside(Arc<AtomicU64>);

    impl TimerBeside {
        pub(crate) fn start() -> Self {
            let worst = Arc::new(AtomicU64::new(0));
            let writes = worst.clone();
            tokio::spawn(async move {
                let every = Duration::from_millis(20);
                loop {
                    let at = Instant::now();
                    tokio::time::sleep(every).await;
                    let late = at.elapsed().saturating_sub(every).as_millis() as u64;
                    writes.fetch_max(late, Ordering::Relaxed);
                }
            });
            Self(worst)
        }

        pub(crate) async fn worst(&self) -> Duration {
            // A timer that is due is counted before it is read.
            tokio::time::sleep(Duration::from_millis(50)).await;
            Duration::from_millis(self.0.load(Ordering::Relaxed))
        }
    }

    /// The lines logged on this thread that hold `needle`, while `body` runs.
    /// The fixture's runtime polls the loop on this thread.
    fn lines_with<T>(needle: &str, body: impl FnOnce() -> T) -> (T, Vec<String>) {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone()).finish();
        let out = roomler_log_capture::with_default(subscriber, body);
        let text = log.text();
        let lines = text.lines().filter(|l| l.contains(needle));
        (out, lines.map(str::to_string).collect())
    }

    /// Looks that take 5 s, as on a computer whose services get no processor
    /// time: the hello goes out within its bound, a timer beside it fires on
    /// time, and it says no routes at all rather than the short list. The next
    /// hello carries both answers.
    #[test]
    fn looks_that_take_five_seconds_hold_neither_the_hello_nor_a_timer() {
        fn displays() -> Option<Vec<DisplayInfo>> {
            std::thread::sleep(Duration::from_secs(5));
            Some(vec![display(0), display(1)])
        }
        fn subnets() -> Option<Vec<String>> {
            std::thread::sleep(Duration::from_secs(5));
            Some(vec!["192.0.2.0/24".into()])
        }
        static SLOW: HostLooks = HostLooks::new(displays, subnets);

        let probe = crate::encode::caps::loop_fixture();
        probe.block_on(async {
            let timer = TimerBeside::start();
            let began = Instant::now();
            let (device, mut plane) = Device::start_asking(&SLOW, &["198.51.100.0/24"]).await;
            let mut first = plane.next().await;
            let hello = hello_on(&mut first).await;
            let took = began.elapsed();
            let late = timer.worst().await;
            assert!(
                took < HELLO_BY && late < LATE_BY,
                "the hello went out after {took:?}, and a timer beside it woke {late:?} late"
            );
            assert_eq!(
                hello["displays"].as_array().map(Vec::len),
                Some(1),
                "{hello}"
            );
            assert_eq!(hello.get("advertised_routes"), None, "{hello}");

            tokio::time::sleep(Duration::from_secs(6).saturating_sub(began.elapsed())).await;
            drop(first);
            let mut next = plane.next().await;
            let hello = hello_on(&mut next).await;
            assert_eq!(
                hello["displays"].as_array().map(Vec::len),
                Some(2),
                "the next hello has the late answer: {hello}"
            );
            assert_eq!(
                hello["advertised_routes"],
                serde_json::json!(["198.51.100.0/24", "192.0.2.0/24"]),
            );
            device.stop().await;
        });
    }

    /// Looks that never return: each hello goes out within its bound, a second
    /// connection starts no second look, and the runtime ends without them.
    #[test]
    fn looks_that_never_return_hold_neither_a_hello_nor_the_end() {
        static ASKED: AtomicU32 = AtomicU32::new(0);
        fn hangs<T>() -> Option<T> {
            ASKED.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(NEVER);
            None
        }
        static HUNG: HostLooks = HostLooks::new(hangs, hangs);

        let probe = crate::encode::caps::loop_fixture();
        let body = || {
            probe.block_on(async {
                let timer = TimerBeside::start();
                let (device, mut plane) = Device::start_asking(&HUNG, &[]).await;
                for connection in ["the first", "the second"] {
                    let mut conn = plane.next().await;
                    let dialled = Instant::now();
                    hello_on(&mut conn).await;
                    let took = dialled.elapsed();
                    let late = timer.worst().await;
                    assert!(
                        took < HELLO_BY && late < LATE_BY,
                        "{connection} hello went out after {took:?}, and a timer beside it woke \
                     {late:?} late"
                    );
                }
                assert_eq!(ASKED.load(Ordering::SeqCst), 2, "one thread for each look");
                device.stop().await;
                Instant::now()
            })
        };
        let ((stopped, ended), late) = lines_with(LATE, || (body(), Instant::now()));
        let took = ended - stopped;
        assert!(
            took < Duration::from_secs(1),
            "the runtime's end took {took:?}"
        );
        assert_eq!(late.len(), 2, "one line for each look: {late:?}");
        for look in ["the displays", "the local subnets"] {
            assert!(late.iter().any(|l| l.contains(look)), "{look}: {late:?}");
        }
    }

    /// A look that fails is no list of subnets, and not an empty one; the one
    /// before it stands.
    #[tokio::test]
    async fn a_failed_look_says_no_routes_and_keeps_the_last_answer() {
        static FAILS: AtomicBool = AtomicBool::new(true);
        fn subnets() -> Option<Vec<String>> {
            (!FAILS.load(Ordering::SeqCst)).then(|| vec!["192.0.2.0/24".into()])
        }
        static HOST: HostLooks = HostLooks::new(|| Some(vec![display(0)]), subnets);

        let cfg = crate::config::test_fixture();
        let known = Some(vec!["192.0.2.0/24".to_string()]);
        for (fails, routes) in [(true, None), (false, known.clone()), (true, known)] {
            FAILS.store(fails, Ordering::SeqCst);
            assert_eq!(HOST.for_hello(&cfg).await.1, routes);
        }
    }

    /// With the switch off nothing asks for the subnets, and the config's own
    /// routes are the whole list.
    #[tokio::test]
    async fn without_the_switch_the_configs_routes_are_the_list() {
        static ASKED: AtomicU32 = AtomicU32::new(0);
        fn subnets() -> Option<Vec<String>> {
            ASKED.fetch_add(1, Ordering::SeqCst);
            None
        }
        static HOST: HostLooks = HostLooks::new(|| Some(vec![display(0)]), subnets);

        let mut cfg = crate::config::test_fixture();
        cfg.advertise_local_subnets = false;
        cfg.advertise_routes = vec!["198.51.100.0/24".into()];
        HOST.begin(&cfg);
        assert_eq!(
            HOST.for_hello(&cfg).await.1,
            Some(vec!["198.51.100.0/24".to_string()])
        );
        assert_eq!(ASKED.load(Ordering::SeqCst), 0);
    }

    /// A step, or a look, of over a second is one line with its name; a quick
    /// step, a dial of a second, and the wait for the looks, are none.
    #[test]
    fn what_takes_over_a_second_is_named() {
        static LOOK: Look<()> = Look::new("a-look", || {
            std::thread::sleep(Duration::from_millis(1_050));
            None
        });
        let slow = Duration::from_millis(1_050);
        let ((), said) = lines_with("took over 1 s", || {
            let mut way = Way::begin("a-pump", DIAL);
            std::thread::sleep(slow);
            way.next("setup.keys");
            std::thread::sleep(slow);
            way.next(LOOKS);
            std::thread::sleep(slow);
            way.next("setup");
            LOOK.run();
        });
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said[0].contains("setup.keys"), "{said:?}");
        assert!(said[1].contains("a-look"), "{said:?}");
    }
}
