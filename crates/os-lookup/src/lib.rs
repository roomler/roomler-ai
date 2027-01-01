// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5364, #5385 — a name asked of the OS resolver on a thread of its own.
//!
//! `getaddrinfo` cannot be ended. A limit around it ends the wait for it, and the
//! call goes on for as long as the resolver's own schedule says (10 s with one
//! silent server on Linux, longer with more), or for ever: a server that takes a
//! question over TCP and never answers holds it. `tokio::net::lookup_host`, a connect
//! by name and an HTTP library's own resolver make the call on the runtime's blocking
//! pool, and a stop waits for that pool: up to 3 s for a question whose answer nobody
//! reads any more. Nobody waits for a thread of its own, and the process's exit ends
//! it. What is asked is the same, and so is the answer, in the same order.
//!
//! Such a call still costs a thread and a socket while it lasts, so whoever asks again
//! and again needs a bound on what is left behind. After hours of calls that never end
//! such a bound puts the next question off for minutes, and the resolver can be well
//! again by then: a sign of that makes one question due at once ([`due_by_sign`]).
//!
//! | Who asks | With | The bound |
//! |---|---|---|
//! | the daemon for a name of its own: an HTTP request, a relay, a region | [`lookup_own`] | the first eight of a name at once, then a rule |
//! | somebody else for a name of theirs: a forward's target, a browser's `.local` name | [`lookup_given`] | [`GIVEN_AT_ONCE`] of all such names together |
//! | the daemon's check of its own resolver | [`one_at_a_time`] | one a name |
//! | whoever has a rule of its own: the memory of the server's name (`tunnel_core::ctl_dns`), a session's forwards | [`lookup`], [`on_its_own_thread`] | its own |

use std::io;
use std::net::{SocketAddr, ToSocketAddrs};

use tokio::sync::{Semaphore, oneshot};

/// How many names that others gave are looked up at once: as many as the blocking pool
/// of tokio's runtime has threads, which they were asked on before.
pub const GIVEN_AT_ONCE: usize = 512;

fn ask(hostport: &str) -> io::Result<Vec<SocketAddr>> {
    let found = look_up(hostport)?;
    sign::heard(hostport, &found);
    Ok(found)
}

fn look_up(hostport: &str) -> io::Result<Vec<SocketAddr>> {
    Ok(hostport.to_socket_addrs()?.collect())
}

pub use sign::{due_by_sign, last_sign, network_changed};

/// #5522 — what says that the OS resolver may answer again.
mod sign {
    use std::net::SocketAddr;
    use std::sync::{Mutex, PoisonError};
    use std::time::Duration;

    use tokio::time::Instant;

    /// The youngest lookup beside which a sign has a new one asked.
    pub(super) const AFTER: Duration = Duration::from_secs(5);

    static LAST: Mutex<Option<Instant>> = Mutex::new(None);

    /// When there was last a sign that the OS resolver answers: an answer to any name,
    /// or another network.
    pub fn last_sign() -> Option<Instant> {
        *LAST.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note() {
        *LAST.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    /// The network changed, and the resolver with it, for all that is known here.
    pub fn network_changed() {
        note();
    }

    /// `found` for `hostport`. An address is its own answer, and `localhost` this
    /// computer's, whatever the resolver does. Any other name of the hosts file counts
    /// as a sign too: nothing here tells its answer from the resolver's.
    pub(super) fn heard(hostport: &str, found: &[SocketAddr]) {
        let asked = hostport.parse::<SocketAddr>().is_err();
        if asked && found.iter().any(|a| !a.ip().is_loopback()) {
            note();
        }
    }

    /// Whether a sign makes a new lookup of a name due before its rule does. `newest`:
    /// when its newest one was asked; `by_sign`: how many of those still out were asked
    /// by a sign.
    ///
    /// One a sign, and each that does not end either doubles the wait for the next: 5,
    /// 10, 20 s and so on. So a network that comes and goes all day, or a name that
    /// alone gets no answer, leaves at most 14 more lookups of a name behind in a day,
    /// and 22 in a year.
    pub fn due_by_sign(newest: Instant, by_sign: usize, sign: Option<Instant>) -> bool {
        let wait = AFTER.saturating_mul(1 << by_sign.min(30));
        sign.is_some_and(|at| at > newest) && newest.elapsed() >= wait
    }
}

/// `hostport` asked of the OS as `tokio::net::lookup_host` asks it, with the same
/// answer in the same order. No thread is started for an address. For a caller that
/// has a bound of its own on what it leaves behind.
pub async fn lookup(hostport: String) -> io::Result<Vec<SocketAddr>> {
    if let Ok(address) = hostport.parse() {
        return Ok(vec![address]);
    }
    on_its_own_thread(move || ask(&hostport)).await?
}

/// [`lookup`] of a name that somebody gave the daemon. With [`GIVEN_AT_ONCE`] of them
/// out, the next one waits for the end of another, and its caller's limit goes on.
pub async fn lookup_given(hostport: String) -> io::Result<Vec<SocketAddr>> {
    static PLACES: Semaphore = Semaphore::const_new(GIVEN_AT_ONCE);
    if let Ok(address) = hostport.parse() {
        return Ok(vec![address]);
    }
    let place = PLACES.acquire().await.map_err(io::Error::other)?;
    on_its_own_thread(move || {
        let _place = place;
        ask(&hostport)
    })
    .await?
}

/// Runs `call` on a thread that a runtime's end does not wait for.
pub async fn on_its_own_thread<T: Send + 'static>(
    call: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    let (tx, rx) = oneshot::channel();
    start(move || {
        let _ = tx.send(call());
    })?;
    rx.await.map_err(io::Error::other)
}

fn start(call: impl FnOnce() + Send + 'static) -> io::Result<()> {
    let thread = std::thread::Builder::new().name("os-lookup".into());
    thread.spawn(call).map(drop)
}

pub use own::lookup_own;

/// The rule for the names that are the daemon's own.
mod own {
    use std::collections::BTreeMap;
    use std::io;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    use tokio::sync::watch;
    use tokio::time::Instant;

    /// Fewer than this many lookups of a name out: the next caller asks at once, as
    /// it would without a rule. A resolver that is only silent ends each one after 10
    /// to 30 s and does not get here.
    pub(super) const AT_ONCE: usize = 8;
    /// From then on a lookup is joined for at least this long.
    pub(super) const JOINED: Duration = Duration::from_secs(5);
    /// And a new question is put off for this long at most, as long as fewer than
    /// [`FEW`] lookups of all these names are out.
    pub(super) const AT_MOST: Duration = Duration::from_secs(5 * 60);
    pub(super) const FEW: usize = 96;

    /// How old the newest lookup of a name must be before a new one is asked beside it,
    /// with `of_name` of the name out and `out` of all, and the oldest one of the name
    /// `span` before the newest: a quarter of the time that the name has had no answer
    /// for. With lookups that never end, that adds about 30 a name in a year.
    pub(super) fn fresh_after(of_name: usize, out: usize, span: Duration) -> Duration {
        if of_name < AT_ONCE {
            return Duration::ZERO;
        }
        let at_most = if out < FEW { AT_MOST } else { Duration::MAX };
        (span / 4).min(at_most).max(JOINED)
    }

    /// What a lookup came to, for everybody who waits for it.
    type Answer = Result<Vec<SocketAddr>, Arc<io::Error>>;
    type Outcome = watch::Receiver<Option<Answer>>;

    /// A lookup that has not ended.
    struct Out {
        turn: u64,
        since: Instant,
        /// A sign had it asked, and not the rule, which does not count it.
        by_sign: bool,
        outcome: Outcome,
    }

    fn by_the_rule(out: &[Out]) -> usize {
        out.iter().filter(|o| !o.by_sign).count()
    }

    struct Names {
        /// The oldest lookup of a name first. A name with none has no entry.
        out: BTreeMap<String, Vec<Out>>,
        turns: u64,
    }

    static NAMES: Mutex<Names> = Mutex::new(Names {
        out: BTreeMap::new(),
        turns: 0,
    });

    fn names() -> MutexGuard<'static, Names> {
        NAMES.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A lookup's place among those of its name, held by the thread that asks. It goes
    /// before the answer does ([`Asking::leave`]), and with a call that dies.
    struct Asking {
        name: String,
        turn: u64,
        says: watch::Sender<Option<Answer>>,
    }

    /// A name whose lookups are slow to leave their place (tests).
    #[cfg(test)]
    pub(super) const SLOW: &str = "t5385-slow.example:0";

    impl Asking {
        /// Gives the place up. Nobody joins a lookup that has said its answer: whoever has
        /// that answer and asks again wants a new one.
        fn leave(&self) {
            #[cfg(test)]
            if self.name == SLOW {
                std::thread::sleep(Duration::from_millis(200));
            }
            let mut names = names();
            if let Some(out) = names.out.get_mut(&self.name) {
                out.retain(|o| o.turn != self.turn);
                if out.is_empty() {
                    names.out.remove(&self.name);
                }
            }
        }
    }

    impl Drop for Asking {
        fn drop(&mut self) {
            self.leave();
        }
    }

    /// The lookup of `name` to wait for, and the place of a new one where the rule wants
    /// one asked, or `sign`, the last sign that the resolver answers.
    fn join_or_ask(name: &str, sign: Option<Instant>) -> (Outcome, Option<Asking>) {
        let mut names = names();
        let all = names.out.values().map(|out| by_the_rule(out)).sum();
        let mut by_sign = false;
        if let Some(out) = names.out.get(name)
            && let (Some(oldest), Some(newest)) = (out.first(), out.last())
        {
            let span = newest.since.duration_since(oldest.since);
            let ruled = by_the_rule(out);
            if newest.since.elapsed() < fresh_after(ruled, all, span) {
                by_sign = super::due_by_sign(newest.since, out.len() - ruled, sign);
                if !by_sign {
                    return (newest.outcome.clone(), None);
                }
            }
        }
        names.turns += 1;
        let turn = names.turns;
        let (says, outcome) = watch::channel(None);
        let asked = Out {
            turn,
            since: Instant::now(),
            by_sign,
            outcome: outcome.clone(),
        };
        names.out.entry(name.to_string()).or_default().push(asked);
        let name = name.to_string();
        (outcome, Some(Asking { name, turn, says }))
    }

    /// [`super::lookup`] of a name of the daemon's own. A lookup that never ends keeps
    /// no later one from asking: it is joined for a while once [`AT_ONCE`] of its name
    /// are out, and then the OS is asked anew ([`fresh_after`]), or sooner by a sign that
    /// the resolver answers ([`super::due_by_sign`]).
    pub async fn lookup_own(hostport: String) -> io::Result<Vec<SocketAddr>> {
        if let Ok(address) = hostport.parse() {
            return Ok(vec![address]);
        }
        by_a_sign(&hostport, super::last_sign(), super::ask).await
    }

    /// [`lookup_own`] with the OS's part injected, and no sign that the resolver answers.
    #[cfg(test)]
    pub(super) async fn by(
        name: &str,
        ask: impl FnOnce(&str) -> io::Result<Vec<SocketAddr>> + Send + 'static,
    ) -> io::Result<Vec<SocketAddr>> {
        by_a_sign(name, None, ask).await
    }

    /// [`lookup_own`] with the OS's part and the last sign injected (tests).
    pub(super) async fn by_a_sign(
        name: &str,
        sign: Option<Instant>,
        ask: impl FnOnce(&str) -> io::Result<Vec<SocketAddr>> + Send + 'static,
    ) -> io::Result<Vec<SocketAddr>> {
        let (mut outcome, asking) = join_or_ask(name, sign);
        if let Some(asking) = asking {
            super::start(move || {
                let found = ask(&asking.name).map_err(Arc::new);
                asking.leave();
                asking.says.send_replace(Some(found));
            })?;
        }
        let answer = outcome.wait_for(Option::is_some).await;
        let answer = answer.map_err(io::Error::other)?.clone();
        answer
            .expect("waited for")
            .map_err(|e| io::Error::new(e.kind(), e.to_string()))
    }

    /// How many lookups of `name` are out (tests).
    #[cfg(test)]
    pub(super) fn out(name: &str) -> usize {
        names().out.get(name).map_or(0, Vec::len)
    }
}

pub use check::one_at_a_time;

/// The rule for the daemon's own check of the resolver, which comes round for as
/// long as the daemon runs.
mod check {
    use std::collections::BTreeMap;
    use std::io;
    use std::net::SocketAddr;
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    use tokio::sync::watch;
    use tokio::time::Instant;

    /// How long a lookup keeps its place. Over UDP the resolver's own schedule ends
    /// each call long before. A question over TCP has no such end: a server that
    /// takes it and never answers holds the call for good, and its thread with it.
    /// So the time doubles with each one left behind: eight in a day of that.
    pub(super) const KEPT: Duration = Duration::from_secs(5 * 60);

    /// A lookup in flight: since when, how long it is waited for, and its [`Place`]'s
    /// end.
    struct Asked {
        since: Instant,
        kept: Duration,
        end: watch::Receiver<()>,
    }

    /// The names that are being asked.
    static ASKED: Mutex<BTreeMap<String, Asked>> = Mutex::new(BTreeMap::new());

    fn asked() -> MutexGuard<'static, BTreeMap<String, Asked>> {
        ASKED.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The one place there is to ask for `name`, held by the thread that asks.
    struct Place {
        name: String,
        /// Whoever waits for the place hears this go.
        held: watch::Sender<()>,
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let mut asked = asked();
            // It may be another lookup's by now.
            if let Some(now) = asked.get(&self.name)
                && now.end.same_channel(&self.held.subscribe())
            {
                asked.remove(&self.name);
            }
        }
    }

    async fn place(name: &str) -> Place {
        loop {
            let mut older = {
                let mut asked = asked();
                let older = asked.get(name);
                if let Some(older) = older
                    && older.since.elapsed() < older.kept
                {
                    older.end.clone()
                } else {
                    let kept = older.map_or(KEPT, |older| older.kept * 2);
                    let since = Instant::now();
                    let (held, end) = watch::channel(());
                    let name = name.to_string();
                    asked.insert(name.clone(), Asked { since, kept, end });
                    return Place { name, held };
                }
            };
            // Nothing is ever sent, so this is the older one's end.
            let _ = older.changed().await;
        }
    }

    /// `hostport` asked of the OS, within `limit`: `None` when it has no answer by
    /// then. One lookup a name is in flight at most in this process, also across a
    /// restart of the overlay in it, so a resolver that stays silent for hours holds
    /// one thread and not one for each check. An older one that is still unanswered
    /// is waited for inside `limit`, and then the OS is asked anew: its answer would
    /// be about the resolver as it was. One that is out for [`KEPT`] is not waited
    /// for any more: it may never end, and its thread is left to it. Its answer is no
    /// sign that the network's resolver is well: the daemon's own gives it.
    pub async fn one_at_a_time(hostport: String, limit: Duration) -> Option<Vec<SocketAddr>> {
        by(&hostport, limit, super::look_up).await
    }

    /// [`one_at_a_time`] with the OS's part injected (tests).
    pub(super) async fn by(
        hostport: &str,
        limit: Duration,
        ask: impl FnOnce(&str) -> io::Result<Vec<SocketAddr>> + Send + 'static,
    ) -> Option<Vec<SocketAddr>> {
        let answer = async {
            let place = place(hostport).await;
            super::on_its_own_thread(move || {
                let found = ask(&place.name);
                drop(place);
                found
            })
            .await
        };
        tokio::time::timeout(limit, answer).await.ok()?.ok()?.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// A call that lasts until the returned sender goes, or for 5 s.
    fn silent() -> (mpsc::Sender<()>, impl FnOnce() + Send + 'static) {
        let (end, ended) = mpsc::channel::<()>();
        (end, move || {
            let _ = ended.recv_timeout(Duration::from_secs(5));
        })
    }

    /// The whole of #5364 in one runtime. A plain drop has no budget: it waits for
    /// everything on the blocking pool, however long that takes.
    #[test]
    fn a_runtime_that_ends_does_not_wait_for_a_lookup() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (end, call) = silent();
        let (runs, running) = mpsc::channel();
        rt.spawn(on_its_own_thread(move || {
            runs.send(()).unwrap();
            call();
        }));
        running.recv().unwrap();
        let stop = Instant::now();
        drop(rt);
        let took = stop.elapsed();
        drop(end);
        assert!(took < Duration::from_secs(2), "the drop took {took:?}");
    }

    #[tokio::test]
    async fn a_silent_resolver_holds_one_lookup_and_the_next_check_asks_anew() {
        use super::check::by;
        use std::net::SocketAddr;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};

        const SHORT: Duration = Duration::from_millis(100);
        const LONG: Duration = Duration::from_secs(20);
        let name = "t5364-one.example:0";
        let asks = Arc::new(AtomicU32::new(0));
        let addr = |last: u8| SocketAddr::from(([192, 0, 2, last], 0));
        let answers = |last: u8| {
            let asks = asks.clone();
            move |_: &str| {
                asks.fetch_add(1, Ordering::SeqCst);
                Ok(vec![addr(last)])
            }
        };

        let (end, call) = silent();
        let started = Instant::now();
        let old = answers(1);
        let first = by(name, SHORT, move |n: &str| {
            let old = old(n);
            call();
            old
        });
        assert_eq!(first.await, None, "nobody answers in time");
        // On a busy host its thread starts later than that.
        while asks.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Checks go on coming round, and none of them asks while the first is out.
        for _ in 0..3 {
            assert_eq!(by(name, SHORT, answers(2)).await, None);
        }
        assert_eq!(asks.load(Ordering::SeqCst), 1, "one is in flight");
        // Another organisation's check has nothing to do with it.
        let other = by("t5364-two.example:0", LONG, answers(3));
        assert_eq!(other.await, Some(vec![addr(3)]));

        // A check that came before the first one's end asks when it ends, and says
        // what it was told, not the first one's answer.
        let waits = tokio::spawn(by(name, LONG, answers(4)));
        tokio::time::sleep(SHORT).await;
        assert_eq!(asks.load(Ordering::SeqCst), 2, "it waits");
        assert!(started.elapsed() < Duration::from_secs(5), "a slow host");
        drop(end);
        assert_eq!(waits.await.unwrap(), Some(vec![addr(4)]));
        assert_eq!(by(name, LONG, answers(5)).await, Some(vec![addr(5)]));
        assert_eq!(asks.load(Ordering::SeqCst), 4);
    }

    /// A lookup that dies leaves its place free.
    #[tokio::test]
    async fn a_lookup_that_dies_is_no_answer_and_frees_its_place() {
        use super::check::by;
        let name = "t5364-dies.example:0";
        let limit = Duration::from_secs(20);
        assert_eq!(by(name, limit, |_| panic!("on purpose")).await, None);
        assert_eq!(by(name, limit, |_| Ok(vec![])).await, Some(vec![]));
    }

    /// A lookup that never returns (a server that takes a question over TCP and says
    /// nothing) does not leave the check without an answer for the life of the daemon,
    /// nor a row of threads behind.
    #[tokio::test]
    async fn a_lookup_that_never_returns_loses_its_place() {
        use super::check::{KEPT, by};
        const SHORT: Duration = Duration::from_millis(100);
        const LONG: Duration = Duration::from_secs(20);
        const MINUTE: Duration = Duration::from_secs(60);
        /// The clock goes on, and nobody waits for it.
        async fn later(time: Duration) {
            tokio::time::pause();
            tokio::time::advance(time).await;
            tokio::time::resume();
        }
        let name = "t5364-never.example:0";
        // A lookup that lasts until `end` goes. It says when it is asked and over.
        let never = || {
            let (end, ended) = mpsc::channel::<()>();
            let (began, asked) = oneshot::channel();
            let (gone, over) = oneshot::channel::<()>();
            let ask = move |_: &str| {
                let _gone = gone;
                let _ = began.send(());
                let _ = ended.recv();
                Ok(vec![])
            };
            (end, asked, over, ask)
        };

        let (_end, asked, _over, ask) = never();
        assert_eq!(by(name, SHORT, ask).await, None);
        asked.await.unwrap();
        // While it may still end by itself, it is waited for.
        later(KEPT.saturating_sub(MINUTE)).await;
        assert_eq!(by(name, SHORT, |_| Ok(vec![])).await, None);
        // Then the OS is asked anew. That one hangs too, and is given twice the time.
        later(MINUTE).await;
        let (_end, asked, _over, ask) = never();
        assert_eq!(by(name, SHORT, ask).await, None);
        asked.await.expect("asked anew");
        later((KEPT * 2).saturating_sub(MINUTE)).await;
        assert_eq!(by(name, SHORT, |_| Ok(vec![])).await, None);
        later(MINUTE).await;
        assert_eq!(by(name, LONG, |_| Ok(vec![])).await, Some(vec![]));

        // That one ended by itself, so the next is given the usual time again. Its
        // end, after it lost its place, leaves the newer one's alone.
        let (end, asked, over, ask) = never();
        assert_eq!(by(name, SHORT, ask).await, None);
        asked.await.unwrap();
        later(KEPT).await;
        let (end_newer, asked, _over, ask) = never();
        assert_eq!(by(name, SHORT, ask).await, None);
        asked.await.expect("the usual time");
        drop(end);
        let _ = over.await;
        tokio::time::sleep(SHORT).await;
        assert_eq!(by(name, SHORT, |_| Ok(vec![])).await, None);
        drop(end_newer);
        assert_eq!(by(name, LONG, |_| Ok(vec![])).await, Some(vec![]));
    }

    fn address(last: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, last], 0))
    }

    /// The clock goes on by `time`, and nobody waits for it.
    async fn go_on(time: Duration) {
        tokio::time::pause();
        tokio::time::advance(time).await;
        tokio::time::resume();
    }

    /// #5385 — a name of the daemon's own whose lookups never end: the first ones are
    /// asked at once, each caller its own, and then the newest one is joined. A new one
    /// is still asked, and its answer is had while the old ones hang.
    #[tokio::test]
    async fn a_name_of_our_own_is_asked_anew_beside_lookups_that_never_end() {
        use super::own::{AT_ONCE, JOINED, by, out};
        const SHORT: Duration = Duration::from_millis(100);
        let name = "t5385-own.example:0";
        let ends = all_at_once_never_end(name).await;
        let joins = |_: &str| panic!("asked beside a lookup that is to be joined");
        let joined = tokio::time::timeout(SHORT, by(name, joins));
        assert!(joined.await.is_err());
        assert_eq!(out(name), AT_ONCE);

        // The resolver is well again, and the newest one is old enough.
        go_on(JOINED).await;
        for last in 1..=3 {
            let found = by(name, move |_: &str| Ok(vec![address(last)])).await;
            assert_eq!(found.unwrap(), [address(last)], "asked anew at once");
        }
        assert_eq!(out(name), AT_ONCE, "those that hang are still out");

        // Another name has nothing to do with it, and an end makes room.
        let other = by("t5385-other.example:0", |_: &str| Ok(vec![address(9)])).await;
        assert_eq!(other.unwrap(), [address(9)]);
        drop(ends);
        while out(name) > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// #5385 — a lookup that has said its answer is joined by nobody, however long its
    /// thread takes to end: whoever has the answer and asks again is answered anew.
    #[tokio::test]
    async fn a_lookup_that_has_answered_is_joined_by_nobody() {
        use super::own::{AT_ONCE, JOINED, SLOW, by, out};
        let ends = all_at_once_never_end(SLOW).await;
        go_on(JOINED).await;
        for last in 1..=3 {
            let found = by(SLOW, move |_: &str| Ok(vec![address(last)])).await;
            assert_eq!(found.unwrap(), [address(last)], "an older answer");
            assert_eq!(out(SLOW), AT_ONCE, "it has an answer and is still out");
        }
        drop(ends);
    }

    /// As many lookups of `name` as are asked at once, each for a caller that has given
    /// up. They last until what comes back goes.
    async fn all_at_once_never_end(name: &str) -> Vec<mpsc::Sender<()>> {
        use super::own::{AT_ONCE, by, out};
        let mut ends = Vec::new();
        for n in 1..=AT_ONCE {
            let (end, call) = silent_for_good();
            ends.push(end);
            let asked = by(name, move |_: &str| call());
            let asked = tokio::time::timeout(Duration::from_millis(100), asked);
            assert!(asked.await.is_err(), "nobody answers in time");
            assert_eq!(out(name), n, "each caller has asked");
        }
        ends
    }

    /// A call that lasts until the returned sender goes.
    fn silent_for_good() -> (
        mpsc::Sender<()>,
        impl FnOnce() -> io::Result<Vec<SocketAddr>> + Send + 'static,
    ) {
        let (end, ended) = mpsc::channel::<()>();
        (end, move || {
            let _ = ended.recv();
            Err(io::ErrorKind::TimedOut.into())
        })
    }

    /// Whoever joins a lookup gets its answer, and an error in the OS's words. A lookup
    /// that dies is an error too, and leaves nothing behind.
    #[tokio::test]
    async fn a_joined_lookup_answers_everybody() {
        use super::own::{AT_ONCE, by, out};
        let name = "t5385-joined.example:0";
        let mut ends = Vec::new();
        let mut callers = Vec::new();
        for n in 1..=AT_ONCE + 2 {
            let (end, ended) = mpsc::channel::<io::Result<Vec<SocketAddr>>>();
            ends.push(end);
            callers.push(tokio::spawn(by(name, move |_: &str| ended.recv().unwrap())));
            while out(name) < n.min(AT_ONCE) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(out(name), AT_ONCE);
        let words = "Name or service not known";
        let said = io::Error::new(io::ErrorKind::NotFound, words);
        ends[AT_ONCE - 1].send(Err(said)).unwrap();
        for caller in callers.split_off(AT_ONCE - 1) {
            let failed = caller.await.unwrap().unwrap_err();
            assert_eq!(failed.kind(), io::ErrorKind::NotFound);
            assert_eq!(failed.to_string(), words);
        }
        drop(ends);
        for caller in callers {
            assert!(caller.await.unwrap().is_err(), "its lookup died");
        }
        assert_eq!(out(name), 0);
    }

    /// #5522 — after hours of lookups that never end, the next one of a name is minutes
    /// away. A sign that the resolver answers has one asked at the next request, and
    /// once: the next sign counts after twice the time. The rule goes on beside it.
    #[tokio::test]
    async fn a_sign_that_the_resolver_answers_has_a_name_asked_at_once() {
        use super::own::{AT_MOST, AT_ONCE, by_a_sign, out};
        const SHORT: Duration = Duration::from_millis(100);
        const SECOND: Duration = Duration::from_secs(1);
        let name = "t5385-sign.example:0";
        let mut ends = Vec::new();
        // One more that never ends, wherever the rule or the sign wants one asked.
        let mut asks = async |sign| {
            let before = out(name);
            let (end, call) = silent_for_good();
            ends.push(end);
            let asked = by_a_sign(name, sign, move |_: &str| call());
            let _ = tokio::time::timeout(SHORT, asked).await;
            out(name) > before
        };
        let began = tokio::time::Instant::now();
        for _ in 0..AT_ONCE {
            assert!(asks(None).await);
        }
        go_on(AT_MOST * 4).await;
        assert!(asks(None).await, "the rule");
        go_on(SECOND * 6).await;
        assert!(!asks(None).await, "the rule waits for minutes");
        assert!(!asks(Some(began)).await, "a sign from before the newest");
        let sign = || Some(tokio::time::Instant::now());
        assert!(asks(sign()).await, "a sign");
        for wait in [10, 20, 40] {
            go_on(SECOND * (wait - 2)).await;
            assert!(!asks(sign()).await, "{wait} s are not over");
            go_on(SECOND * 2).await;
            assert!(asks(sign()).await, "the next sign after {wait} s");
        }
        go_on(AT_MOST).await;
        assert!(asks(None).await, "the rule goes on");

        // The resolver is well: who asks at a sign has the answer.
        go_on(SECOND * 80).await;
        let found = by_a_sign(name, sign(), |_: &str| Ok(vec![address(1)])).await;
        assert_eq!(found.unwrap(), [address(1)]);
        drop(ends);
        while out(name) > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// #5522 — an answer is a sign for every other name, and so is another network. One
    /// that this computer gives itself is none.
    #[tokio::test]
    async fn an_answer_and_another_network_are_signs() {
        let signs = |before| last_sign() > before;
        let before = last_sign();
        ask("192.0.2.7:80").unwrap();
        ask("localhost:80").unwrap();
        sign::heard("t5522.example:80", &[]);
        assert!(!signs(before), "no sign");
        sign::heard("t5522.example:80", &[address(1)]);
        assert!(signs(before), "an answer");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let before = last_sign();
        network_changed();
        assert!(signs(before), "another network");
    }

    /// #5385 — what is left behind has a bound: a request every 10 s for a year, of
    /// each of three names, and no lookup ever ends.
    #[test]
    fn lookups_of_our_own_names_that_never_end_stay_few_for_a_year() {
        use super::own::{AT_MOST, FEW, fresh_after};
        const TICK: u64 = 10;
        let mut asked = [vec![], vec![], vec![]];
        let mut longest = 0;
        for now in (0..365 * 86_400).step_by(TICK as usize) {
            for name in 0..asked.len() {
                let all = asked.iter().map(Vec::len).sum();
                let out: &Vec<u64> = &asked[name];
                let (oldest, newest) = (out.first(), out.last());
                let span = newest.unwrap_or(&0) - oldest.unwrap_or(&0);
                let after = fresh_after(out.len(), all, Duration::from_secs(span)).as_secs();
                let age = now - newest.unwrap_or(&0);
                if age < after {
                    continue;
                }
                if all < FEW {
                    longest = longest.max(age);
                }
                asked[name].push(now);
            }
            if now == 86_400 {
                eprintln!("a day: {:?}", asked.each_ref().map(Vec::len));
            }
        }
        let all: usize = asked.iter().map(Vec::len).sum();
        eprintln!("a year: {:?}", asked.each_ref().map(Vec::len));
        assert!((FEW..FEW + 150).contains(&all), "{all} are left behind");
        assert!(longest <= AT_MOST.as_secs() + TICK, "{longest} s apart");
    }

    /// A name that others gave has a place among [`GIVEN_AT_ONCE`] and no more, and an
    /// address needs none and starts no thread.
    #[tokio::test]
    async fn an_address_is_its_own_answer() {
        let v4 = SocketAddr::from(([192, 0, 2, 1], 80));
        for of in [v4, "[2001:db8::1]:443".parse().unwrap()] {
            assert_eq!(lookup(of.to_string()).await.unwrap(), [of]);
            assert_eq!(lookup_own(of.to_string()).await.unwrap(), [of]);
            assert_eq!(lookup_given(of.to_string()).await.unwrap(), [of]);
        }
        assert!(lookup_given("t5385.invalid:80".into()).await.is_err());
        assert!(lookup_own("t5385.invalid:80".into()).await.is_err());
    }
}
