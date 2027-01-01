// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — a question to the operating system, asked where no thread of a runtime
//! waits for the answer.
//!
//! Some calls that take a millisecond on an idle computer ask a service of Windows
//! first: the list of the network adapters (`GetAdaptersAddresses`, which `if_addrs`
//! makes) and the list of the displays (`CreateDXGIFactory1`). On a computer whose
//! processors belong to other work that service gets no turn, and the call takes 4 to
//! 73 s. A runtime's thread that makes it can hold every timer and every socket of the
//! daemon for as long, not only the task it runs (`overlay::route_pass`).
//!
//! - **On a thread of its own**, and the caller awaits. ⚠️ Not `spawn_blocking`: a
//!   runtime's shutdown waits for those, and a call can hang for good.
//! - **One thread for a question, however many ask it.** Callers of one moment share
//!   the answer, and a call that never returns has cost one thread.
//! - **An answer from before a change is none** ([`Look::settled`]). Whoever hears of a
//!   change says so ([`Look::changed`]), and a call that was out by then may have read
//!   before it. Its answer does not count for anyone who asks afterwards.
//! - **No answer is said as none**, never as an empty one.

use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tracing::warn;

/// A look that took longer than this is a line in the log.
const SLOW: Duration = Duration::from_secs(1);

/// A look is a line in the log once it is out this long: a hung one never ends, and
/// [`SLOW`]'s line comes at the end.
const OUT_LONG: Duration = Duration::from_secs(10);

/// How often [`Look::settled`] asks where each look saw a change come before its end.
/// A computer whose adapters change every few seconds, and answer slower than that,
/// would otherwise never be answered.
const ASKS_AT_MOST: u32 = 3;

/// One question to the operating system.
pub struct Look<T: 'static> {
    what: &'static str,
    ask: fn() -> Option<T>,
    on_a_thread: bool,
    /// How many changes of what it asks about were heard of ([`Self::changed`]).
    changes: AtomicU64,
    state: Mutex<State<T>>,
    /// Rung as a look ends.
    ended: Notify,
}

struct State<T> {
    /// The look that runs: how many changes there had been as it began.
    runs: Option<u64>,
    /// How many looks have ended.
    ended: u64,
    /// The last answer there was: a failed look keeps it.
    last: Option<Answer<T>>,
    /// The look that ended last had an answer.
    answered: bool,
    /// The running look was said to be late.
    said_late: bool,
}

/// What a look found, and when it began to look.
#[derive(Debug, Clone)]
pub struct Answer<T> {
    says: T,
    /// How many changes there had been.
    changes: u64,
    began: Instant,
}

impl<T> Deref for Answer<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.says
    }
}

impl<T: Clone + Send + 'static> Look<T> {
    /// `ask`, on a thread of its own. `None` from it is a look that failed.
    pub const fn new(what: &'static str, ask: fn() -> Option<T>) -> Self {
        Self {
            what,
            ask,
            on_a_thread: true,
            changes: AtomicU64::new(0),
            state: Mutex::new(State {
                runs: None,
                ended: 0,
                last: None,
                answered: false,
                said_late: false,
            }),
            ended: Notify::const_new(),
        }
    }

    /// Where the question waits for nobody (`on` false) it is asked in place: a look
    /// has ended when it has begun.
    pub const fn on_a_thread(mut self, on: bool) -> Self {
        self.on_a_thread = on;
        self
    }

    /// Never held across a look.
    fn state(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Something that a look reads has changed: what runs by now may have read before
    /// it. Takes no lock, for the system's own callbacks.
    pub fn changed(&self) {
        self.changes.fetch_add(1, Ordering::SeqCst);
    }

    fn changes(&self) -> u64 {
        self.changes.load(Ordering::SeqCst)
    }

    /// Starts a look unless one runs. Returns how many looks have to have ended
    /// before ([`Self::after`]) for the caller's answer: the one that runs is his where
    /// `counts` says so of the changes there had been as it began.
    fn join(&'static self, counts: impl FnOnce(u64) -> bool) -> u64 {
        let mut state = self.state();
        let ended = state.ended;
        if let Some(as_of) = state.runs {
            return ended + u64::from(!counts(as_of));
        }
        (state.runs, state.said_late) = (Some(self.changes()), false);
        drop(state);
        if !self.on_a_thread {
            self.run();
            return ended;
        }
        let thread = std::thread::Builder::new().name("host-look".into());
        if let Err(e) = thread.spawn(|| self.run()) {
            warn!(look = self.what, %e, "no thread to look at this computer");
            self.ends(None);
        }
        ended
    }

    /// Starts a look unless one runs, which then counts. Returns how many had ended
    /// by then.
    pub fn begin(&'static self) -> u64 {
        self.join(|_| true)
    }

    /// [`Self::begin`] for an answer that is read from now on: a look that runs already
    /// may have read before what the caller asks about, so it does not count.
    pub fn begin_anew(&'static self) -> u64 {
        self.join(|_| false)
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
        self.ends(answer.map(|says| (says, began)));
    }

    fn ends(&self, answer: Option<(T, Instant)>) {
        let mut state = self.state();
        let changes = state.runs.take().unwrap_or_default();
        state.ended += 1;
        state.answered = answer.is_some();
        if let Some((says, began)) = answer {
            state.last = Some(Answer {
                says,
                changes,
                began,
            });
        }
        drop(state);
        self.ended.notify_waiters();
    }

    /// The answer once more looks have ended than `before`, what [`Self::begin`] or
    /// [`Self::begin_anew`] returned: however long that takes. `None` where the look
    /// failed: an older answer says nothing about now.
    pub async fn after(&'static self, before: u64) -> Option<Answer<T>> {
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

    /// [`Self::after`] for one who can wait for long. A look that hangs is one line in
    /// the log, however many wait for it.
    pub async fn after_or_say(&'static self, before: u64) -> Option<Answer<T>> {
        let mut answer = std::pin::pin!(self.after(before));
        if let Ok(answer) = tokio::time::timeout(OUT_LONG, &mut answer).await {
            return answer;
        }
        if !std::mem::replace(&mut self.state().said_late, true) {
            warn!(
                look = self.what,
                waited_ms = OUT_LONG.as_millis() as u64,
                "a look at this computer has not answered; what it would show is not seen \
                 until it does (#3471)"
            );
        }
        answer.await
    }

    /// What this computer says now: the answer of a look that began after the last
    /// change that was heard of. One that runs already counts if it did. Where a change
    /// comes while it is out it is asked again, [`ASKS_AT_MOST`] times in all: the last
    /// answer is then the caller's, who asks [`Self::outdated`] about it. `None` where
    /// the look failed.
    pub async fn settled(&'static self) -> Option<Answer<T>> {
        for _ in 1..ASKS_AT_MOST {
            let answer = self.once_settled().await?;
            if !self.outdated(&answer) {
                return Some(answer);
            }
        }
        self.once_settled().await
    }

    async fn once_settled(&'static self) -> Option<Answer<T>> {
        let now = self.changes();
        self.after_or_say(self.join(|as_of| as_of >= now)).await
    }

    /// A change was heard of since the look behind `answer` began.
    pub fn outdated(&self, answer: &Answer<T>) -> bool {
        answer.changes != self.changes()
    }

    /// `answer` can be used once more: no change was heard of since, and another look
    /// may take long. Where a look waits for nobody the caller takes another.
    pub fn stands(&self, answer: &Answer<T>) -> bool {
        self.on_a_thread && !self.outdated(answer)
    }

    /// An answer for one who cannot wait: the last one, not older than `at_most` and
    /// from after the last change. Without one a look begins, and `None` is said unless
    /// it has ended already.
    pub fn at_hand(&'static self, at_most: Duration) -> Option<Answer<T>> {
        let there = || {
            let state = self.state();
            let last = state.last.clone().filter(|_| state.answered);
            last.filter(|a| !self.outdated(a) && a.began.elapsed() <= at_most)
        };
        there().or_else(|| {
            self.begin();
            there()
        })
    }

    /// The answer of a look that ends from now on, or after `wait` the last one there
    /// was.
    pub async fn within(&'static self, wait: Duration) -> Option<T> {
        let asked = Instant::now();
        let ends = self.after(self.begin());
        let in_time = tokio::time::timeout(wait, ends).await.is_ok();
        let (last, say) = {
            let mut state = self.state();
            // Once for a look, so a hung one is not a line at every reconnect.
            let say = !in_time && !std::mem::replace(&mut state.said_late, true);
            (state.last.clone().map(|a| a.says), say)
        };
        if say {
            warn!(
                look = self.what,
                waited_ms = asked.elapsed().as_millis() as u64,
                last_answer = last.is_some(),
                "a look at this computer has not answered; its caller goes on with the last \
                 answer, or with none (#3471)"
            );
        }
        last
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    use super::*;

    const SOON: Duration = Duration::from_secs(5);

    /// A question whose answers come from the test, in order: `None` is a failed look.
    /// `$asked` counts the questions.
    macro_rules! asks_the_test {
        ($look:ident, $asked:ident, $says:ident) => {
            static $asked: AtomicUsize = AtomicUsize::new(0);
            static ANSWERS: Mutex<Option<mpsc::Receiver<Option<u32>>>> = Mutex::new(None);
            static $look: Look<u32> = Look::new("a-look", || {
                $asked.fetch_add(1, Ordering::SeqCst);
                let answers = ANSWERS.lock().unwrap();
                answers.as_ref().unwrap().recv().ok().flatten()
            });
            let ($says, answers) = mpsc::channel();
            *ANSWERS.lock().unwrap() = Some(answers);
        };
    }

    async fn until(there: impl Fn() -> bool) {
        let soon = tokio::time::timeout(SOON, async {
            while !there() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        soon.await.expect("not in time");
    }

    fn said(answer: Option<Answer<u32>>) -> Option<u32> {
        answer.map(|a| *a)
    }

    /// Callers of one moment have one question, and one answer. One that comes later
    /// has another.
    #[tokio::test]
    async fn callers_of_one_moment_share_a_question() {
        asks_the_test!(LOOK, ASKED, says);
        let asks = futures::future::join_all((0..8).map(|_| LOOK.settled()));
        let answers = async {
            until(|| ASKED.load(Ordering::SeqCst) == 1).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            says.send(Some(1)).unwrap();
        };
        let (all, ()) = tokio::time::timeout(SOON, async { tokio::join!(asks, answers) })
            .await
            .unwrap();
        assert!(all.into_iter().all(|a| said(a) == Some(1)));
        assert_eq!(ASKED.load(Ordering::SeqCst), 1);

        says.send(Some(2)).unwrap();
        assert_eq!(said(LOOK.settled().await), Some(2));
        assert_eq!(ASKED.load(Ordering::SeqCst), 2);
    }

    /// Whoever asks after a change is not given what was read before it, and nor is one
    /// who asked before it.
    #[tokio::test]
    async fn an_answer_from_before_a_change_is_none() {
        asks_the_test!(LOOK, ASKED, says);
        let early = tokio::spawn(LOOK.settled());
        until(|| ASKED.load(Ordering::SeqCst) == 1).await;
        LOOK.changed();
        let late = tokio::spawn(LOOK.settled());
        tokio::time::sleep(Duration::from_millis(100)).await;
        says.send(Some(1)).unwrap();
        until(|| ASKED.load(Ordering::SeqCst) == 2).await;
        assert!(!early.is_finished() && !late.is_finished());
        assert!(
            LOOK.at_hand(SOON).is_none(),
            "it was read before the change"
        );

        says.send(Some(2)).unwrap();
        assert_eq!(said(early.await.unwrap()), Some(2));
        assert_eq!(said(late.await.unwrap()), Some(2));
        assert_eq!(ASKED.load(Ordering::SeqCst), 2);
        assert_eq!(said(LOOK.at_hand(SOON)), Some(2));
    }

    /// Where every look sees a change the caller has the third answer, and is told that
    /// it is from before one.
    #[tokio::test]
    async fn a_network_that_never_rests_is_still_answered() {
        asks_the_test!(LOOK, ASKED, says);
        let asks = tokio::spawn(LOOK.settled());
        for n in 1..=ASKS_AT_MOST {
            until(|| ASKED.load(Ordering::SeqCst) == n as usize).await;
            LOOK.changed();
            says.send(Some(n)).unwrap();
        }
        let answer = tokio::time::timeout(SOON, asks).await.unwrap().unwrap();
        let answer = answer.expect("the last answer");
        assert_eq!(*answer, ASKS_AT_MOST);
        assert!(LOOK.outdated(&answer));
        assert_eq!(ASKED.load(Ordering::SeqCst), ASKS_AT_MOST as usize);
    }

    /// One who cannot wait has what is there: nothing while the first look is out, then
    /// the answer until it is too old or a change came. Asking begins the next look.
    #[tokio::test]
    async fn at_hand_is_young_and_waits_for_nothing() {
        asks_the_test!(LOOK, ASKED, says);
        assert!(LOOK.at_hand(SOON).is_none());
        until(|| ASKED.load(Ordering::SeqCst) == 1).await;
        says.send(Some(1)).unwrap();
        until(|| LOOK.at_hand(SOON).is_some()).await;
        assert_eq!(ASKED.load(Ordering::SeqCst), 1);

        assert!(LOOK.at_hand(Duration::ZERO).is_none(), "too old");
        until(|| ASKED.load(Ordering::SeqCst) == 2).await;
        LOOK.changed();
        assert!(LOOK.at_hand(SOON).is_none(), "from before the change");
        says.send(Some(2)).unwrap();
    }

    /// A look that failed is no answer to what is asked now, and does not take away the
    /// last one there was.
    #[tokio::test]
    async fn a_failed_look_is_none() {
        asks_the_test!(LOOK, ASKED, says);
        says.send(Some(1)).unwrap();
        assert_eq!(said(LOOK.settled().await), Some(1));
        says.send(None).unwrap();
        assert!(LOOK.settled().await.is_none());
        assert!(LOOK.at_hand(SOON).is_none());
        until(|| ASKED.load(Ordering::SeqCst) == 3).await;
        assert_eq!(LOOK.within(Duration::from_millis(50)).await, Some(1));
        says.send(Some(4)).unwrap();
        assert_eq!(LOOK.within(SOON).await, Some(4));
    }

    /// In place there is nothing to wait for, and a panic in the question is a look that
    /// failed.
    #[tokio::test(start_paused = true)]
    async fn in_place_it_has_ended_when_it_has_begun() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        static LOOK: Look<usize> = Look::new("a-look", || {
            let call = CALLS.fetch_add(1, Ordering::SeqCst);
            assert_ne!(call, 1, "the second one");
            Some(call)
        })
        .on_a_thread(false);
        let began = tokio::time::Instant::now();
        assert_eq!(LOOK.settled().await.map(|a| *a), Some(0));
        assert!(LOOK.settled().await.is_none());
        assert_eq!(LOOK.settled().await.map(|a| *a), Some(2));
        assert_eq!(began.elapsed(), Duration::ZERO);
    }
}
