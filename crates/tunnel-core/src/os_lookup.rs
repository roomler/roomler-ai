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
    use std::time::{Duration, Instant};

    use tokio::sync::watch;

    /// How long a lookup keeps its place. Over UDP the resolver's own schedule ends
    /// each call long before. A question over TCP has no such end: a server that
    /// takes it and never answers holds the call for good.
    const KEPT: Duration = Duration::from_secs(5 * 60);

    /// The names that are being asked, each with when that began and the end of its
    /// [`Place`] to wait for.
    static ASKED: Mutex<BTreeMap<String, Asked>> = Mutex::new(BTreeMap::new());
    type Asked = (Instant, watch::Receiver<()>);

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
            if let Some((_, end)) = asked.get(&self.name)
                && end.same_channel(&self.held.subscribe())
            {
                asked.remove(&self.name);
            }
        }
    }

    async fn place(name: &str, kept: Duration) -> Place {
        loop {
            let mut older = {
                let mut asked = asked();
                match asked.get(name) {
                    Some((since, end)) if since.elapsed() < kept => end.clone(),
                    _ => {
                        let (held, end) = watch::channel(());
                        asked.insert(name.to_string(), (Instant::now(), end));
                        return Place {
                            name: name.to_string(),
                            held,
                        };
                    }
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
        by(&hostport, limit, KEPT, |name| {
            Ok(name.to_socket_addrs()?.collect())
        })
        .await
    }

    /// [`one_at_a_time`] with the OS's part and [`KEPT`] injected (tests).
    pub(super) async fn by(
        hostport: &str,
        limit: Duration,
        kept: Duration,
        ask: impl FnOnce(&str) -> io::Result<Vec<SocketAddr>> + Send + 'static,
    ) -> Option<Vec<SocketAddr>> {
        let answer = async {
            let place = place(hostport, kept).await;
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
        let first = by(name, SHORT, LONG, move |n: &str| {
            let old = old(n);
            call();
            old
        });
        assert_eq!(first.await, None, "nobody answers in time");
        // Checks go on coming round, and none of them asks while the first is out.
        for _ in 0..3 {
            assert_eq!(by(name, SHORT, LONG, answers(2)).await, None);
        }
        assert_eq!(asks.load(Ordering::SeqCst), 1, "one is in flight");
        // Another organisation's check has nothing to do with it.
        let other = by("t5364-two.example:0", LONG, LONG, answers(3));
        assert_eq!(other.await, Some(vec![addr(3)]));

        // A check that came before the first one's end asks when it ends, and says
        // what it was told, not the first one's answer.
        let waits = tokio::spawn(by(name, LONG, LONG, answers(4)));
        tokio::time::sleep(SHORT).await;
        assert_eq!(asks.load(Ordering::SeqCst), 2, "it waits");
        assert!(started.elapsed() < Duration::from_secs(5), "a slow host");
        drop(end);
        assert_eq!(waits.await.unwrap(), Some(vec![addr(4)]));
        assert_eq!(by(name, LONG, LONG, answers(5)).await, Some(vec![addr(5)]));
        assert_eq!(asks.load(Ordering::SeqCst), 4);
    }

    /// A lookup that dies leaves its place free.
    #[cfg(feature = "overlay")]
    #[tokio::test]
    async fn a_lookup_that_dies_is_no_answer_and_frees_its_place() {
        use super::check::by;
        let name = "t5364-dies.example:0";
        let limit = Duration::from_secs(20);
        assert_eq!(by(name, limit, limit, |_| panic!("on purpose")).await, None);
        assert_eq!(by(name, limit, limit, |_| Ok(vec![])).await, Some(vec![]));
    }

    /// A lookup that never returns (a server that takes a question over TCP and says
    /// nothing) does not leave the check without an answer for the life of the daemon.
    #[cfg(feature = "overlay")]
    #[tokio::test]
    async fn a_lookup_that_never_returns_loses_its_place() {
        use super::check::by;
        const SHORT: Duration = Duration::from_millis(100);
        const LONG: Duration = Duration::from_secs(20);
        const NOW: Duration = Duration::ZERO;
        let name = "t5364-never.example:0";
        // A lookup that lasts until its sender goes, and that says when it is over.
        let never = || {
            let (end, ended) = mpsc::channel::<()>();
            let (gone, over) = tokio::sync::oneshot::channel::<()>();
            let ask = move |_: &str| {
                let _gone = gone;
                let _ = ended.recv();
                Ok(vec![])
            };
            (end, over, ask)
        };

        let (end_first, first_over, first) = never();
        assert_eq!(by(name, SHORT, LONG, first).await, None);
        // While it may still end by itself, it is waited for.
        assert_eq!(by(name, SHORT, LONG, |_| Ok(vec![])).await, None);
        // Past its time the OS is asked anew, and its answer counts.
        assert_eq!(by(name, LONG, NOW, |_| Ok(vec![])).await, Some(vec![]));

        // One that lost its place and does end leaves the newer one's alone.
        let (end_second, second_over, second) = never();
        assert_eq!(by(name, SHORT, LONG, second).await, None);
        let (end_third, _, third) = never();
        assert_eq!(by(name, SHORT, NOW, third).await, None);
        drop((end_first, end_second));
        let _ = tokio::join!(first_over, second_over);
        tokio::time::sleep(SHORT).await;
        assert_eq!(by(name, SHORT, LONG, |_| Ok(vec![])).await, None);
        drop(end_third);
        assert_eq!(by(name, LONG, LONG, |_| Ok(vec![])).await, Some(vec![]));
    }
}
