// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — the route guard's pass: one at a time on an adapter, where nothing else
//! waits for it, and mute once its overlay has ended.
//!
//! A pass asks the system about its routes and its adapters and puts back what is
//! missing (`runtime::route_guard::run_defense_wave`). On Windows each of these steps is
//! a call that returns when Windows answers. On a PC with no processor time to spare
//! some of them wait for a service of Windows that gets none either, for as long as
//! 15.9 s. The pass was a task of the runtime then, and a call that waits holds the
//! runtime's thread. It held more than that one: the thread that takes a beat is the one
//! that waited for the timers and the sockets, and tokio wakes no other to do it when it
//! has a single task to run. So the whole daemon stood still, with three threads idle.
//!
//! - **On Windows a pass runs on the blocking pool.** Its steps await nothing there. On
//!   Linux and macOS each of them runs a program, or a lookup, on that pool already, and
//!   the pass stays a task.
//! - **It begins behind the loop**: a task hands it to the pool, and that task runs once
//!   the overlay's loop waits again, behind all that the loop does in the same go. The
//!   hand-over takes 0.1 ms. ⚠️ On a full processor the pool's thread is itself kept
//!   waiting now and then: 3 of 174 passes began 6 to 11 s late in the lab. A waiting
//!   thread of a higher priority was no better. A task begins at once there, and takes
//!   every timer with it when a call hangs.
//! - **One at a time on an adapter** ([`Slot`]). A beat that finds one out begins none,
//!   and neither does the next overlay on the same adapter: a call that never returns
//!   costs one thread, not one a beat or one a reconnect.
//! - **A change of the network that finds one out is owed a pass** ([`Passes::owed`]) on
//!   Windows. The loop hears of the change while the pass waits. When it stood still
//!   with everything else, it heard of it afterwards, and its pass followed at once.
//!   On every OS so is an overlay whose adapter still has the last one's pass out: its
//!   own first pass follows that one, and not a beat later.
//! - **A pass writes nothing after the end of its overlay** ([`may_write`], asked again
//!   before each write). The end sets it however it comes, and waits for nobody. A write
//!   that Windows already has is not called back. The daemon's stop gives the pass its
//!   3 s with everything else on the pool, before it takes the routes out.
//! - **A step that took a second or more is one line in the log**, with the call it
//!   waited in. At most one such pass in [`SAID_EVERY`] is a WARN, which counts the ones
//!   before it. The others are at DEBUG.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tracing::{debug, warn};

/// A step that takes this long is said.
const SLOW: Duration = Duration::from_secs(1);
/// A pass that is out this long when a beat comes is said before it is back.
const LONG_OUT: Duration = Duration::from_secs(10);
/// The time between two passes that are said at WARN.
const SAID_EVERY: Duration = Duration::from_secs(600);
/// Whether a pass has steps that hold the thread they run on.
const HOLDS_ITS_THREAD: bool = cfg!(windows);

fn locked<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What a pass spent its time on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spent {
    step: &'static str,
    took: Duration,
    /// The longest of the step's calls to the system, and how long it took.
    call: Option<Call>,
}

/// A pass that is out. The locks are held for a line or two, never across a call.
struct Out {
    began: Instant,
    /// Its overlay has ended.
    over: Arc<AtomicBool>,
    at: Mutex<At>,
}

#[derive(Default)]
struct At {
    step: Option<(&'static str, Instant)>,
    call: Option<(&'static str, Instant)>,
    longest_call: Option<Call>,
    longest_step: Option<Spent>,
}

impl At {
    /// The step it is in, as if it and its call ended now.
    fn step_now(&self) -> Option<Spent> {
        let (step, began) = self.step?;
        let call = self.call.map(|(call, began)| (call, began.elapsed()));
        Some(Spent {
            step,
            took: began.elapsed(),
            call: longer(call, self.longest_call),
        })
    }

    /// The longest of its steps, the one it is in with them.
    fn longest(&self) -> Option<Spent> {
        let now = self.step_now();
        match (self.longest_step, now) {
            (Some(before), Some(now)) if before.took >= now.took => Some(before),
            (before, now) => now.or(before),
        }
    }
}

/// A call to the system, and how long it took.
type Call = (&'static str, Duration);

fn longer(a: Option<Call>, b: Option<Call>) -> Option<Call> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if b.1 > a.1 { b } else { a }),
        (a, b) => a.or(b),
    }
}

tokio::task_local! {
    /// The pass this code is part of.
    static HERE: Arc<Out>;
}

/// The next step of the pass this runs in is `step`. False once its overlay has ended:
/// it is over then, and nothing more of it is done. True outside of a pass.
pub(crate) fn goes_on(step: &'static str) -> bool {
    HERE.try_with(|pass| {
        let mut at = locked(&pass.at);
        at.longest_step = at.longest();
        (at.step, at.longest_call) = (Some((step, Instant::now())), None);
        !pass.over.load(Ordering::Acquire)
    })
    .unwrap_or(true)
}

/// Whether this may still change something on the system. Asked right before each write:
/// a pass whose overlay ended while it waited for an answer writes nothing. Always true
/// outside of a pass.
pub(crate) fn may_write() -> bool {
    HERE.try_with(|pass| !pass.over.load(Ordering::Acquire))
        .unwrap_or(true)
}

/// `call` to the system, called `name`, timed for the pass it is part of.
#[cfg(any(windows, test))]
pub(crate) fn asks<R>(name: &'static str, call: impl FnOnce() -> R) -> R {
    let Ok(pass) = HERE.try_with(Clone::clone) else {
        return call();
    };
    let began = Instant::now();
    locked(&pass.at).call = Some((name, began));
    let answer = call();
    let mut at = locked(&pass.at);
    at.call = None;
    at.longest_call = longer(Some((name, began.elapsed())), at.longest_call);
    answer
}

/// `tokio::task::spawn_blocking` for a step that reads and then writes: [`may_write`]
/// answers there for the pass it is part of.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn blocking<R: Send + 'static>(
    work: impl FnOnce() -> R + Send + 'static,
) -> tokio::task::JoinHandle<R> {
    match HERE.try_with(Clone::clone) {
        Ok(pass) => tokio::task::spawn_blocking(move || HERE.sync_scope(pass, work)),
        Err(_) => tokio::task::spawn_blocking(work),
    }
}

/// The place of an adapter's one pass. It outlives the overlay that made it.
#[derive(Default)]
struct Slot {
    state: Mutex<State>,
    /// Rung when a pass is back and a change is owed one.
    back: Notify,
}

#[derive(Default)]
struct State {
    out: Option<Arc<Out>>,
    owed: bool,
    said: Said,
}

/// Which slow passes have been told.
#[derive(Default)]
struct Said {
    at: Option<Instant>,
    /// Slow passes since then that were not, and the longest step of them.
    untold: u32,
    longest_untold: Duration,
    /// The pass that is out was said to be.
    this_one: bool,
}

impl Said {
    /// Whether the pass that is out, slow for `took`, is told at WARN: with how many
    /// before it were not, and the longest step of those. The end of one that was told
    /// while it was out is told too.
    fn tells(&mut self, now: Instant, took: Duration, back: bool) -> Option<(u32, Duration)> {
        let quiet = self
            .at
            .is_some_and(|at| now.saturating_duration_since(at) < SAID_EVERY);
        if quiet && !self.this_one {
            if back {
                self.untold += 1;
                self.longest_untold = self.longest_untold.max(took);
            }
            return None;
        }
        self.at = Some(now);
        self.this_one = !back;
        Some((
            std::mem::take(&mut self.untold),
            std::mem::take(&mut self.longest_untold),
        ))
    }
}

/// The slots of the adapters that have a name. There is one an organisation.
static SLOTS: Mutex<BTreeMap<String, Arc<Slot>>> = Mutex::new(BTreeMap::new());

/// One overlay's passes. Dropping it is the end of that overlay, however it ends.
pub(crate) struct Passes {
    slot: Arc<Slot>,
    over: Arc<AtomicBool>,
    holds_its_thread: bool,
}

impl Passes {
    /// For the adapter called `name`, or one that has none.
    pub(crate) fn on(name: Option<String>) -> Self {
        Self::with(name, HOLDS_ITS_THREAD)
    }

    fn with(name: Option<String>, holds_its_thread: bool) -> Self {
        let slot = match name {
            Some(name) => locked(&SLOTS).entry(name).or_default().clone(),
            None => Arc::default(),
        };
        Self {
            slot,
            over: Arc::default(),
            holds_its_thread,
        }
    }

    /// The next pass, unless one is out on this adapter. `for_a_change`: it is for a
    /// change of the network, which [`Self::owed`] comes back to on Windows. It comes
    /// back to any that an earlier overlay's pass was in the way of.
    pub(crate) fn begin(&self, for_a_change: bool) -> Option<Turn> {
        let mut state = locked(&self.slot.state);
        if let Some(out) = state.out.clone() {
            let of_an_earlier_overlay = !Arc::ptr_eq(&out.over, &self.over);
            state.owed |= of_an_earlier_overlay || (for_a_change && self.holds_its_thread);
            let line = it_is_out(&mut state.said, &out);
            drop(state);
            line.into_iter().for_each(|say| say());
            return None;
        }
        let out = Arc::new(Out {
            began: Instant::now(),
            over: self.over.clone(),
            at: Mutex::default(),
        });
        state.out = Some(out.clone());
        drop(state);
        Some(Turn {
            back: Back {
                slot: self.slot.clone(),
                out,
            },
            holds_its_thread: self.holds_its_thread,
        })
    }

    /// The pass that was out is back, and another is owed.
    pub(crate) async fn owed(&self) {
        self.slot.back.notified().await;
    }

    /// The overlay ends: from here on its pass writes nothing.
    pub(crate) fn over(&self) {
        self.over.store(true, Ordering::Release);
    }
}

impl Drop for Passes {
    fn drop(&mut self) {
        self.over();
    }
}

/// The turn of one pass.
pub(crate) struct Turn {
    back: Back,
    holds_its_thread: bool,
}

impl Turn {
    /// Runs `steps`, and nobody waits for it. ⚠️ It stays a task that hands it over, so
    /// that it begins behind what the caller does before it waits.
    pub(crate) fn run(self, steps: impl Future<Output = ()> + Send + 'static) {
        let Self {
            back,
            holds_its_thread,
        } = self;
        let steps = HERE.scope(back.out.clone(), steps);
        tokio::spawn(async move {
            if !holds_its_thread {
                steps.await;
                drop(back);
                return;
            }
            let runtime = tokio::runtime::Handle::current();
            drop(tokio::task::spawn_blocking(move || {
                runtime.block_on(steps);
                drop(back);
            }));
        });
    }
}

/// A pass is back when this is dropped, also one that panicked or never began.
struct Back {
    slot: Arc<Slot>,
    out: Arc<Out>,
}

impl Drop for Back {
    fn drop(&mut self) {
        let mut state = locked(&self.slot.state);
        state.out = None;
        let owed = std::mem::take(&mut state.owed);
        let line = it_is_back(&mut state.said, &self.out);
        drop(state);
        if owed {
            self.slot.back.notify_one();
        }
        line.into_iter().for_each(|say| say());
    }
}

/// The line that says so, if it is told. ⚠️ Made under the slot's lock and written
/// without it: the loop takes that lock on each beat, and a thread that writes a log on
/// a full processor can be a while.
fn it_is_out(said: &mut Said, out: &Out) -> Option<impl FnOnce() + use<>> {
    let out_for = out.began.elapsed();
    if out_for < LONG_OUT || said.this_one {
        return None;
    }
    let spent = locked(&out.at).step_now()?;
    let (untold, longest) = said.tells(Instant::now(), out_for, false)?;
    Some(move || {
        warn!(
            out_ms = out_for.as_millis() as u64,
            step = spent.step,
            call = spent.call.map_or("-", |(call, _)| call),
            untold,
            longest_untold_ms = longest.as_millis() as u64,
            "overlay: the route guard's pass is not back yet; the next one waits for it, and \
             nothing else does (#3471)"
        );
    })
}

/// The line about the step it waited on, if that is worth one. ⚠️ As [`it_is_out`].
fn it_is_back(said: &mut Said, out: &Out) -> Option<impl FnOnce() + use<>> {
    let was_said = said.this_one;
    let spent = locked(&out.at)
        .longest()
        .filter(|spent| spent.took >= SLOW || was_said)?;
    let told = said.tells(Instant::now(), spent.took, true);
    let took_ms = out.began.elapsed().as_millis() as u64;
    Some(move || {
        let step = spent.step;
        let step_ms = spent.took.as_millis() as u64;
        let (call, call_ms) = spent
            .call
            .map_or(("-", 0), |(call, took)| (call, took.as_millis() as u64));
        match told {
            Some((untold, longest)) => warn!(
                took_ms,
                step,
                step_ms,
                call,
                call_ms,
                untold,
                longest_untold_ms = longest.as_millis() as u64,
                "overlay: the route guard's pass waited on this step; nothing waited for the \
                 pass (#3471)"
            ),
            None => debug!(
                took_ms,
                step, step_ms, call, call_ms, "overlay: the route guard's pass waited on this step"
            ),
        }
    })
}

/// `work` in a pass whose overlay has ended, for the cells with a real interface. They
/// stand in the daemon's crate.
#[cfg(feature = "test-fixtures")]
pub async fn in_an_ended_pass<R>(work: impl Future<Output = R>) -> R {
    let pass = Out {
        began: Instant::now(),
        over: Arc::new(true.into()),
        at: Mutex::default(),
    };
    HERE.scope(Arc::new(pass), work).await
}

#[cfg(test)]
pub(crate) mod tests;
