// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — the route guard's beat, through a whole runtime, over an adapter one of
//! whose steps does not come back. On a Windows PC with no processor time to spare, a
//! call about its routes or its adapters waits for a service of Windows that gets none
//! either.

use std::sync::{Condvar, Mutex, MutexGuard};

use super::tests::{LoopbackLinks, net, peer};
use super::*;

const BEAT: Duration = Duration::from_millis(200);
/// What one beat asks the adapter to do, in its order, for a mesh with one peer that
/// serves one subnet.
const A_BEAT: [&str; 5] = ["peer", "subnet", "self", "floor", "verify"];
/// The step that is held: the guard alone asks for it, and behind it are three more.
const HELD: &str = "subnet";

/// An adapter that writes down the guard's steps, and can keep [`HELD`] from coming
/// back. The step stands on its thread meanwhile, as a call to Windows does.
#[derive(Default)]
struct Adapter {
    name: Option<&'static str>,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    steps: Vec<&'static str>,
    held: bool,
    /// How many of the held step are out, now and at the most.
    out: usize,
    most_out: usize,
}

impl State {
    fn count(&self, step: &str) -> usize {
        self.steps.iter().filter(|s| **s == step).count()
    }
}

impl Adapter {
    fn new(name: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            name,
            ..Self::default()
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn step(&self, step: &'static str) {
        let mut state = self.state();
        state.steps.push(step);
        if step == HELD && state.held {
            state.out += 1;
            state.most_out = state.most_out.max(state.out);
            self.changed.notify_all();
            let long = Duration::from_secs(20);
            state = self
                .changed
                .wait_timeout_while(state, long, |s| s.held)
                .unwrap()
                .0;
            state.out -= 1;
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Waits on the test's own thread, which is none of the runtime's.
    fn until(&self, what: &str, there: impl Fn(&State) -> bool) {
        let (state, waited) = self
            .changed
            .wait_timeout_while(self.state(), Duration::from_secs(10), |s| !there(s))
            .unwrap();
        let steps = state.steps.len();
        assert!(!waited.timed_out(), "{what}: not in 10 s, {steps} steps");
    }

    /// From now on [`HELD`] stays out. Returns once one does.
    fn hold(&self) {
        self.state().held = true;
        self.until("a step that stays out", |s| s.out == 1);
    }

    fn let_go(&self) {
        self.state().held = false;
        self.changed.notify_all();
        self.until("the step comes back", |s| s.out == 0);
    }
}

#[async_trait::async_trait]
impl TunIo for Adapter {
    async fn read_packet(&self) -> std::io::Result<Vec<u8>> {
        std::future::pending().await
    }
    async fn write_packet(&self, _: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
    fn os_name(&self) -> Option<String> {
        self.name.map(str::to_string)
    }
    async fn add_peer_route(&self, _: Ipv4Addr) -> std::io::Result<()> {
        self.step("peer");
        Ok(())
    }
    async fn defend_subnet_route(&self, _: &str) -> std::io::Result<()> {
        self.step("subnet");
        Ok(())
    }
    async fn defend_self_route(&self, _: Ipv4Addr) {
        self.step("self");
    }
    async fn defend_block_floor(&self) {
        self.step("floor");
    }
    async fn verify_peer_path_ownership(&self, _: &[Ipv4Addr]) {
        self.step("verify");
    }
}

fn workers(n: usize) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(n)
        .enable_all()
        .build()
        .unwrap()
}

/// An overlay on `adapter` with one peer that serves one subnet, past its first beat.
struct Overlay {
    events: mpsc::Sender<OverlayEvent>,
    task: tokio::task::JoinHandle<()>,
}

impl Overlay {
    fn start(on: &tokio::runtime::Runtime, adapter: &Arc<Adapter>) -> Self {
        let sock = on.block_on(UdpSocket::bind("127.0.0.1:0")).unwrap();
        let dst = sock.local_addr().unwrap();
        let links = LoopbackLinks {
            sock: Arc::new(sock),
            dst,
        };
        let tun = adapter.clone();
        let tun: TunFactory = Box::new(move |_, _, _| Ok(tun.clone() as Arc<dyn TunIo>));
        let (out, mut said) = mpsc::channel(64);
        on.spawn(async move { while said.recv().await.is_some() {} });
        let own = WgKeypair::generate();
        let mut runtime = OverlayRuntime::new(own, out, Arc::new(links), tun, 1280);
        runtime.test_route_tick = Some(BEAT);

        let (events, for_it) = mpsc::channel(16);
        let task = on.spawn(runtime.run(for_it, vec![]));
        let mut router = peer(&WgKeypair::generate(), "198.51.100.2");
        router.routes = vec!["192.0.2.0/24".into()];
        let netmap = OverlayEvent::Netmap {
            self_ip: "198.51.100.1".into(),
            network: OverlayNetworkInfo {
                cidr: "198.51.100.0/24".into(),
                ..net()
            },
            peers: vec![router],
        };
        events.blocking_send(netmap).unwrap();
        Self { events, task }
    }

    /// The control connection is gone and the overlay ends, or the task that runs it is
    /// given up.
    fn ends(self, on: &tokio::runtime::Runtime, given_up: bool) {
        if given_up {
            self.task.abort();
        }
        drop(self.events);
        let within = Duration::from_secs(10);
        let ended = on.block_on(async { tokio::time::timeout(within, self.task).await });
        assert!(ended.is_ok(), "the overlay did not end");
    }
}

/// A step waits for Windows for a second, and the daemon's timers go on, on a runtime
/// with one thread and on one with four. The four are no help by themselves: the thread
/// that takes a beat is the one that waited for the timers, and where the beat is all
/// there is to do just then, no other is woken to wait for them.
#[cfg(windows)]
#[test]
fn a_beat_that_waits_for_windows_stops_no_timer() {
    let out_for = Duration::from_secs(1);
    // With four threads a timer that is due with the beat saves the others, so that one
    // is seldom due, and there are some beats.
    let cases = [(1, Duration::from_millis(10), 1), (4, out_for / 10, 6)];
    let mut stopped = false;
    for (threads, timer, beats) in cases {
        let on = workers(threads);
        let adapter = Adapter::new(None);
        let overlay = Overlay::start(&on, &adapter);
        adapter.until("a whole beat", |s| s.count("verify") > 1);
        let wakes = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counts = wakes.clone();
        on.spawn(async move {
            loop {
                tokio::time::sleep(timer).await;
                counts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
        let woke = std::iter::repeat_with(|| {
            adapter.hold();
            let before = wakes.load(std::sync::atomic::Ordering::Relaxed);
            std::thread::sleep(out_for);
            let woke = wakes.load(std::sync::atomic::Ordering::Relaxed) - before;
            adapter.let_go();
            woke
        });
        let woke: Vec<_> = woke.take(beats).collect();
        println!("{threads} threads, a timer of {timer:?}: its wakes in each second: {woke:?}");
        let few = (out_for.as_millis() / timer.as_millis() / 5) as u32;
        stopped |= woke.iter().any(|n| *n < few);
        drop(overlay);
        on.shutdown_timeout(Duration::from_secs(5));
    }
    assert!(!stopped, "a timer stopped while a step was out (above)");
}

/// A beat that comes while the one before it is out begins nothing, and what is asked of
/// the adapter afterwards is what every beat asks, in its order.
#[test]
fn no_beat_begins_beside_one_that_is_out() {
    let on = workers(4);
    let adapter = Adapter::new(None);
    let overlay = Overlay::start(&on, &adapter);
    adapter.until("a whole beat", |s| s.count("verify") > 0);
    adapter.hold();
    let before = adapter.state().steps.len();
    std::thread::sleep(BEAT * 5);
    assert_eq!(adapter.state().steps.len(), before, "nothing is begun");
    let beats = adapter.state().count("verify");
    adapter.let_go();
    adapter.until("three beats more", |s| s.count("verify") >= beats + 3);

    let state = adapter.state();
    assert_eq!(state.most_out, 1);
    // The beat that was held began with the last two of what was there before.
    let since: Vec<_> = state.steps[before - 2..].to_vec();
    for beat in since.chunks_exact(A_BEAT.len()).take(3) {
        assert_eq!(beat, A_BEAT, "all of them: {since:?}");
    }
    drop(state);
    drop(overlay);
    on.shutdown_timeout(Duration::from_secs(5));
}

/// The overlay ends while a beat is out. What that beat had still to do is not done any
/// more: it would write routes of an overlay that is no longer there.
#[test]
fn a_beat_that_comes_back_after_the_end_writes_nothing() {
    for given_up in [false, true] {
        let on = workers(4);
        let adapter = Adapter::new(None);
        let overlay = Overlay::start(&on, &adapter);
        adapter.until("a whole beat", |s| s.count("verify") > 0);
        adapter.hold();
        overlay.ends(&on, given_up);
        let before = adapter.state().steps.len();
        adapter.let_go();
        std::thread::sleep(BEAT * 2);
        let late = adapter.state().steps[before..].to_vec();
        assert!(late.is_empty(), "given up: {given_up}, written: {late:?}");
        on.shutdown_timeout(Duration::from_secs(5));
    }
}

/// The control connection comes back while a beat of the overlay before is out. The new
/// one has the same adapter, and its first beat waits for that one to come back.
#[test]
fn the_next_overlay_begins_no_beat_beside_the_last_ones() {
    let on = workers(4);
    let adapter = Adapter::new(Some("roomler-test-3471"));
    let first = Overlay::start(&on, &adapter);
    adapter.until("a whole beat", |s| s.count("verify") > 0);
    adapter.hold();
    first.ends(&on, true);
    let second = Overlay::start(&on, &adapter);
    std::thread::sleep(BEAT * 5);
    let beats = {
        let state = adapter.state();
        assert_eq!(state.most_out, 1, "one beat at a time on an adapter");
        state.count("verify")
    };
    adapter.let_go();
    adapter.until("the second's own", |s| s.count("verify") > beats);
    drop(second);
    on.shutdown_timeout(Duration::from_secs(5));
}
