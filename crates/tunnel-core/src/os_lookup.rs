// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5364 — a name asked of the OS resolver on a thread of its own.
//!
//! `getaddrinfo` cannot be ended. A limit around it ends the wait for it, and the
//! call goes on for as long as the resolver's own schedule says (10 s with one
//! silent server on Linux, longer with more). `tokio::net::lookup_host` makes the
//! call on the runtime's blocking pool, and a stop waits for that pool: up to 3 s
//! for a question whose answer nobody reads any more. Nobody waits for a thread of
//! its own, and the process's exit ends it. What is asked is the same.
//!
//! Such a call still costs a thread and a socket while it lasts, so whoever asks
//! again and again keeps to one at a time. The check has [`one_at_a_time`], and the
//! daemon's own names have the rule of [`crate::ctl_dns`].

use std::io;
use std::net::{SocketAddr, ToSocketAddrs};

use tokio::sync::oneshot;

/// `hostport` asked of the OS as `tokio::net::lookup_host` asks it, with the same
/// answer in the same order. No thread is started for an address.
pub(crate) async fn lookup(hostport: String) -> io::Result<Vec<SocketAddr>> {
    if let Ok(address) = hostport.parse() {
        return Ok(vec![address]);
    }
    on_its_own_thread(move || Ok(hostport.to_socket_addrs()?.collect())).await?
}

/// Runs `call` on a thread that a runtime's end does not wait for.
async fn on_its_own_thread<T: Send + 'static>(
    call: impl FnOnce() -> T + Send + 'static,
) -> io::Result<T> {
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("os-lookup".into())
        .spawn(move || {
            let _ = tx.send(call());
        })?;
    rx.await.map_err(io::Error::other)
}

#[cfg(feature = "overlay")]
pub(crate) use check::one_at_a_time;

/// The rule for the daemon's own check of the resolver, which comes round for as
/// long as the daemon runs.
#[cfg(feature = "overlay")]
mod check {
    use std::collections::BTreeMap;
    use std::io;
    use std::net::{SocketAddr, ToSocketAddrs};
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
    /// for any more: it may never end, and its thread is left to it.
    pub(crate) async fn one_at_a_time(
        hostport: String,
        limit: Duration,
    ) -> Option<Vec<SocketAddr>> {
        by(&hostport, limit, |name| {
            Ok(name.to_socket_addrs()?.collect())
        })
        .await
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

    #[cfg(feature = "overlay")]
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
    #[cfg(feature = "overlay")]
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
    #[cfg(feature = "overlay")]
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
        later(KEPT - MINUTE).await;
        assert_eq!(by(name, SHORT, |_| Ok(vec![])).await, None);
        // Then the OS is asked anew. That one hangs too, and is given twice the time.
        later(MINUTE).await;
        let (_end, asked, _over, ask) = never();
        assert_eq!(by(name, SHORT, ask).await, None);
        asked.await.expect("asked anew");
        later(KEPT * 2 - MINUTE).await;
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
}
